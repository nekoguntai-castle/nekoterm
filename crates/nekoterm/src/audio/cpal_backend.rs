//! Windows and macOS RDP audio playback backend using `cpal` (WASAPI / CoreAudio).

#![cfg_attr(test, allow(dead_code))]

use super::{PcmRingBuffer, PlaybackBackend};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{BufferSize, Sample, SampleFormat, SizedSample, Stream, StreamConfig};
use nekoterm_core::remote_desktop::PcmFormat;
use std::sync::{Arc, Mutex};

const SCRATCH_BYTES: usize = 16 * 1024;

/// Stateful resampler/channel adapter that drains signed 16-bit LE PCM from [`PcmRingBuffer`]
/// into whatever sample rate, channel count and sample type the output device negotiated.
struct OutputFeeder {
    ring: Arc<Mutex<PcmRingBuffer>>,
    src_rate: u32,
    src_channels: usize,
    dst_rate: u32,
    dst_channels: usize,
    scratch: Vec<u8>,
    /// Unconsumed source frames decoded to `[left, right]` i16 pairs.
    queued: Vec<[i16; 2]>,
    queued_pos: usize,
    /// Fractional frame position into `queued` when `src_rate != dst_rate`.
    frac_pos: f64,
}

impl OutputFeeder {
    fn new(ring: Arc<Mutex<PcmRingBuffer>>, src_format: PcmFormat, dst_cfg: StreamConfig) -> Self {
        Self {
            ring,
            src_rate: src_format.sample_rate.max(1),
            src_channels: usize::from(src_format.channels.clamp(1, 2)),
            dst_rate: dst_cfg.sample_rate.max(1),
            dst_channels: usize::from(dst_cfg.channels.max(1)),
            scratch: vec![0u8; SCRATCH_BYTES],
            queued: Vec::with_capacity(2048),
            queued_pos: 0,
            frac_pos: 0.0,
        }
    }

    fn refill_frames(&mut self, min_frames: usize) {
        if self.queued_pos > 0 {
            self.queued.drain(..self.queued_pos);
            self.queued_pos = 0;
        }
        let frame_bytes = self.src_channels * 2;
        while self.queued.len() < min_frames {
            let need_frames =
                (min_frames - self.queued.len()).min(self.scratch.len() / frame_bytes);
            if need_frames == 0 {
                break;
            }
            let want_bytes = need_frames * frame_bytes;
            let got = {
                let mut rb = self.ring.lock().unwrap_or_else(|e| e.into_inner());
                rb.pop_into(&mut self.scratch[..want_bytes])
            };
            if got < frame_bytes {
                break;
            }
            for chunk in self.scratch[..got].chunks_exact(frame_bytes) {
                let l = i16::from_le_bytes([chunk[0], chunk[1]]);
                let r = if self.src_channels == 2 {
                    i16::from_le_bytes([chunk[2], chunk[3]])
                } else {
                    l
                };
                self.queued.push([l, r]);
            }
            if got < want_bytes {
                break;
            }
        }
    }

    fn fill<T, F>(&mut self, out: &mut [T], convert: F)
    where
        T: Sample,
        F: Fn(i16) -> T,
    {
        let out_frames = out.len() / self.dst_channels;
        if out_frames == 0 {
            out.fill(T::EQUILIBRIUM);
            return;
        }

        if self.src_rate == self.dst_rate {
            self.refill_frames(out_frames);
            let avail = self.queued.len().saturating_sub(self.queued_pos);
            let frames = out_frames.min(avail);
            for i in 0..frames {
                let [l, r] = self.queued[self.queued_pos + i];
                write_frame(
                    &mut out[i * self.dst_channels..(i + 1) * self.dst_channels],
                    l,
                    r,
                    &convert,
                );
            }
            self.queued_pos += frames;
            if frames < out_frames {
                out[frames * self.dst_channels..].fill(T::EQUILIBRIUM);
            }
            return;
        }

        let step = f64::from(self.src_rate) / f64::from(self.dst_rate);
        let needed = ((out_frames as f64 * step).ceil() as usize).saturating_add(2);
        self.refill_frames(needed);

        let mut produced = 0usize;
        while produced < out_frames {
            let idx = self.queued_pos + (self.frac_pos.floor() as usize);
            let Some(&a) = self.queued.get(idx) else {
                break;
            };
            let b = self.queued.get(idx + 1).copied().unwrap_or(a);
            let t = self.frac_pos - self.frac_pos.floor();
            let l = (f64::from(a[0]) + (f64::from(b[0]) - f64::from(a[0])) * t).round() as i16;
            let r = (f64::from(a[1]) + (f64::from(b[1]) - f64::from(a[1])) * t).round() as i16;
            let base = produced * self.dst_channels;
            write_frame(&mut out[base..base + self.dst_channels], l, r, &convert);
            self.frac_pos += step;
            let whole = self.frac_pos.floor() as usize;
            if whole > 0 {
                self.queued_pos = (self.queued_pos + whole).min(self.queued.len());
                self.frac_pos -= whole as f64;
            }
            produced += 1;
        }
        if produced < out_frames {
            out[produced * self.dst_channels..].fill(T::EQUILIBRIUM);
            self.frac_pos = 0.0;
        }
    }
}

fn write_frame<T, F>(dst: &mut [T], l: i16, r: i16, convert: &F)
where
    T: Sample,
    F: Fn(i16) -> T,
{
    match dst.len() {
        0 => {}
        1 => {
            let mono = ((i32::from(l) + i32::from(r)) / 2) as i16;
            dst[0] = convert(mono);
        }
        _ => {
            dst[0] = convert(l);
            dst[1] = convert(r);
            for slot in &mut dst[2..] {
                *slot = T::EQUILIBRIUM;
            }
        }
    }
}

fn build_typed_stream<T, F>(
    device: &cpal::Device,
    cfg: StreamConfig,
    src_format: PcmFormat,
    ring: Arc<Mutex<PcmRingBuffer>>,
    convert: F,
) -> Result<Stream, cpal::Error>
where
    T: SizedSample,
    F: Fn(i16) -> T + Send + 'static,
{
    let mut feeder = OutputFeeder::new(ring, src_format, cfg);
    device.build_output_stream(
        cfg,
        move |data: &mut [T], _| feeder.fill(data, &convert),
        |err| eprintln!("nekoterm: RDP audio output error: {err}"),
        None,
    )
}

fn build_stream_for_format(
    device: &cpal::Device,
    sample_format: SampleFormat,
    cfg: StreamConfig,
    src_format: PcmFormat,
    ring: Arc<Mutex<PcmRingBuffer>>,
) -> Result<Stream, String> {
    let res = match sample_format {
        SampleFormat::I16 => build_typed_stream::<i16, _>(device, cfg, src_format, ring, |s| s),
        SampleFormat::F32 => {
            build_typed_stream::<f32, _>(device, cfg, src_format, ring, |s| f32::from(s) / 32768.0)
        }
        SampleFormat::U16 => build_typed_stream::<u16, _>(device, cfg, src_format, ring, |s| {
            (s as u16).wrapping_add(0x8000)
        }),
        other => {
            return Err(format!("unsupported audio output sample format {other:?}"));
        }
    };
    res.map_err(|e| format!("could not build audio output stream: {e}"))
}

pub(crate) struct CpalBackend {
    stream: Option<Stream>,
}

impl CpalBackend {
    pub(crate) fn start(
        format: PcmFormat,
        ring: Arc<Mutex<PcmRingBuffer>>,
    ) -> Result<Self, String> {
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or_else(|| "no default audio output device".to_string())?;
        let default_cfg = device
            .default_output_config()
            .map_err(|e| format!("audio device config unavailable: {e}"))?;
        let sample_format = default_cfg.sample_format();

        let exact_cfg = StreamConfig {
            channels: format.channels,
            sample_rate: format.sample_rate,
            buffer_size: BufferSize::Default,
        };

        let stream =
            build_stream_for_format(&device, sample_format, exact_cfg, format, Arc::clone(&ring))
                .or_else(|_| {
                build_stream_for_format(&device, sample_format, default_cfg.config(), format, ring)
            })?;

        stream
            .play()
            .map_err(|e| format!("could not start audio playback: {e}"))?;

        Ok(Self {
            stream: Some(stream),
        })
    }
}

impl PlaybackBackend for CpalBackend {
    fn stop(&mut self) {
        if let Some(stream) = self.stream.take() {
            let _ = stream.pause();
            drop(stream);
        }
    }
}

impl Drop for CpalBackend {
    fn drop(&mut self) {
        self.stop();
    }
}
