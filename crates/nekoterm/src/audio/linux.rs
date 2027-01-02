//! Linux RDP audio playback backend using pure-Rust `pulseaudio` (works with PulseAudio and
//! PipeWire's Pulse socket without linking `libasound`).

use super::{PcmRingBuffer, PlaybackBackend};
use nekoterm_core::remote_desktop::PcmFormat;
use pulseaudio::{AsPlaybackSource, Client, protocol};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

#[cfg_attr(test, allow(dead_code))]
const OPEN_TIMEOUT: Duration = Duration::from_millis(500);
#[cfg_attr(test, allow(dead_code))]
const DELETE_TIMEOUT: Duration = Duration::from_millis(250);
const TARGET_LATENCY_MS: u64 = 80;
const PREBUF_MS: u64 = 40;
const MINREQ_MS: u64 = 20;
const MAXLENGTH_MS: u64 = 200;

/// Run `fut` on a short-lived current-thread Tokio runtime with a strict upper time bound.
/// Returns `true` if `fut` completed before `timeout`, or `false` if it timed out or the runtime
/// could not be created (in both cases `fut` is dropped before returning).
#[cfg_attr(test, allow(dead_code))]
fn block_on_bounded<F: std::future::Future>(timeout: Duration, fut: F) -> bool {
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
    else {
        return false;
    };
    rt.block_on(async move { tokio::time::timeout(timeout, fut).await })
        .is_ok()
}

fn ms_to_aligned_bytes(format: PcmFormat, ms: u64) -> u32 {
    let frame_bytes = u64::from(format.channels.clamp(1, 2)) * 2;
    let bytes_per_sec = u64::from(format.sample_rate).saturating_mul(frame_bytes);
    let raw = bytes_per_sec.saturating_mul(ms) / 1000;
    let aligned = raw.div_ceil(frame_bytes).saturating_mul(frame_bytes);
    u32::try_from(aligned.max(frame_bytes)).unwrap_or(u32::MAX)
}

fn build_stream_params(format: PcmFormat) -> protocol::PlaybackStreamParams {
    let channels = format.channels.clamp(1, 2) as u8;
    let channel_map = if channels == 1 {
        protocol::ChannelMap::mono()
    } else {
        protocol::ChannelMap::stereo()
    };
    let buffer_attr = protocol::stream::BufferAttr {
        max_length: ms_to_aligned_bytes(format, MAXLENGTH_MS),
        target_length: ms_to_aligned_bytes(format, TARGET_LATENCY_MS),
        pre_buffering: ms_to_aligned_bytes(format, PREBUF_MS),
        minimum_request_length: ms_to_aligned_bytes(format, MINREQ_MS),
        ..Default::default()
    };
    let flags = protocol::stream::StreamFlags {
        adjust_latency: true,
        ..Default::default()
    };
    protocol::PlaybackStreamParams {
        sample_spec: protocol::SampleSpec {
            format: protocol::SampleFormat::S16Le,
            channels,
            sample_rate: format.sample_rate,
        },
        channel_map,
        buffer_attr,
        flags,
        cvolume: Some(protocol::ChannelVolume::norm(channels)),
        sink_name: Some(protocol::DEFAULT_SINK.to_owned()),
        ..Default::default()
    }
}

#[cfg_attr(test, allow(dead_code))]
pub(crate) struct LinuxBackend {
    stopped: Arc<AtomicBool>,
    stop_tx: Option<mpsc::SyncSender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl LinuxBackend {
    #[cfg_attr(test, allow(dead_code))]
    pub(crate) fn start(
        format: PcmFormat,
        ring: Arc<Mutex<PcmRingBuffer>>,
    ) -> Result<Self, String> {
        let stopped = Arc::new(AtomicBool::new(false));
        let stopped_worker = Arc::clone(&stopped);
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let (stop_tx, stop_rx) = mpsc::sync_channel::<()>(1);

        let frame_bytes = usize::from(format.channels.clamp(1, 2)) * 2;
        let params = build_stream_params(format);

        let thread = std::thread::Builder::new()
            .name("nekoterm-rdp-audio".into())
            .spawn(move || {
                let client = match Client::from_env(c"nekoterm") {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = ready_tx.send(Err(format!("audio server unavailable: {e}")));
                        return;
                    }
                };

                let stopped_cb = Arc::clone(&stopped_worker);
                let ring_cb = Arc::clone(&ring);
                let source = move |dst: &mut [u8]| -> usize {
                    if stopped_cb.load(Ordering::Acquire) {
                        return 0;
                    }
                    let want = dst.len() - (dst.len() % frame_bytes);
                    if want == 0 {
                        dst.fill(0);
                        return dst.len();
                    }
                    let copied = {
                        let mut rb = ring_cb.lock().unwrap_or_else(|e| e.into_inner());
                        rb.pop_into(&mut dst[..want])
                    };
                    if copied < want {
                        dst[copied..want].fill(0);
                    }
                    want
                };

                let stream = match futures::executor::block_on(
                    client.create_playback_stream(params, source.as_playback_source()),
                ) {
                    Ok(s) => s,
                    Err(e) => {
                        let _ = ready_tx.send(Err(format!("could not open audio stream: {e}")));
                        return;
                    }
                };

                let _ = ready_tx.send(Ok(()));
                // Keep the stream and client alive until stopped or dropped.
                let _ = stop_rx.recv();
                stopped_worker.store(true, Ordering::Release);
                // Explicitly delete the playback stream (bounded to DELETE_TIMEOUT) before
                // dropping `client` so PulseAudio / PipeWire tears down the stream promptly.
                //
                // Upstream `pulseaudio` 0.3.2 reactor note: `ReactorHandle` does not wake its
                // `mio::Poll` loop when `outgoing` disconnects on `drop(client)`. Calling
                // `stream.delete()` first sends `DeletePlaybackStream`, wakes the reactor, and
                // waits for the server ACK before `client` is dropped (if the reactor finishes
                // before `drop(client)`, the upstream thread stays parked until the socket closes).
                let _ = block_on_bounded(DELETE_TIMEOUT, stream.delete());
                drop(client);
            })
            .map_err(|e| format!("could not start audio worker thread: {e}"))?;

        match ready_rx.recv_timeout(OPEN_TIMEOUT) {
            Ok(Ok(())) => Ok(Self {
                stopped,
                stop_tx: Some(stop_tx),
                thread: Some(thread),
            }),
            Ok(Err(e)) => {
                stopped.store(true, Ordering::Release);
                drop(stop_tx);
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                stopped.store(true, Ordering::Release);
                drop(stop_tx);
                // Do not block forever joining if a broken PulseAudio socket stalled on connect.
                Err("timed out connecting to audio server".into())
            }
        }
    }
}

impl PlaybackBackend for LinuxBackend {
    fn stop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        self.stop_tx.take();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for LinuxBackend {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffer_attr_uses_low_latency_frame_aligned_sizes() {
        let fmt = PcmFormat {
            sample_rate: 44_100,
            channels: 2,
            bits_per_sample: 16,
        };
        let p = build_stream_params(fmt);
        let a = p.buffer_attr;
        // 44100 * 4 = 176,400 B/s -> 80 ms = 14,112 B, 40 ms = 7,056 B, 20 ms = 3,528 B, 200 ms = 35,280 B.
        assert_eq!(a.target_length, 14_112);
        assert_eq!(a.pre_buffering, 7_056);
        assert_eq!(a.minimum_request_length, 3_528);
        assert_eq!(a.max_length, 35_280);
        assert_eq!(a.target_length % 4, 0);
        assert_eq!(a.pre_buffering % 4, 0);
        assert_eq!(a.minimum_request_length % 4, 0);
        assert_eq!(a.max_length % 4, 0);
        assert!(p.flags.adjust_latency);
    }

    #[test]
    fn open_and_delete_timeouts_are_short_and_bounded() {
        assert!(OPEN_TIMEOUT <= Duration::from_millis(500));
        assert!(DELETE_TIMEOUT <= Duration::from_millis(250));
        assert!(block_on_bounded(Duration::from_millis(50), async {}));
        assert!(!block_on_bounded(
            Duration::from_millis(20),
            std::future::pending::<()>()
        ));
    }
}
