//! Platform audio playback seam for RDP sound (`rdpsnd`).
//!
//! All platform-specific audio dependencies live behind this module:
//! - Linux: pure-Rust `pulseaudio` (PulseAudio / PipeWire-Pulse socket; no `libasound`).
//! - Windows & macOS: `cpal` (WASAPI / CoreAudio).
//! - Other Unix targets: no-op unavailable stub.

use nekoterm_core::remote_desktop::{AudioSink, PcmFormat};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

#[cfg(target_os = "linux")]
mod linux;

#[cfg(any(target_os = "windows", target_os = "macos"))]
mod cpal_backend;

/// Minimum ring buffer capacity in bytes (at least ~40 ms at 48 kHz mono or ~20 ms stereo).
const MIN_RING_BYTES: usize = 4096;
/// Maximum ring buffer capacity in bytes (500 ms at 48 kHz stereo 16-bit is 96,000 bytes).
const MAX_RING_BYTES: usize = 256 * 1024;
/// Supported PCM sample rate range (matches `rdpsnd` negotiation: 8 kHz to 48 kHz).
const MIN_SAMPLE_RATE: u32 = 8_000;
const MAX_SAMPLE_RATE: u32 = 48_000;

/// Validate a negotiated `PcmFormat` before opening an audio stream.
pub fn validate_pcm_format(format: PcmFormat) -> Result<(), String> {
    if format.bits_per_sample != 16 {
        return Err(format!(
            "unsupported PCM bit depth {} (expected 16-bit)",
            format.bits_per_sample
        ));
    }
    if !(1..=2).contains(&format.channels) {
        return Err(format!(
            "unsupported PCM channel count {} (expected 1 or 2)",
            format.channels
        ));
    }
    if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&format.sample_rate) {
        return Err(format!(
            "unsupported PCM sample rate {} Hz (expected {MIN_SAMPLE_RATE}..={MAX_SAMPLE_RATE} Hz)",
            format.sample_rate
        ));
    }
    Ok(())
}

/// Bounded ring buffer holding up to 500 ms of interleaved signed 16-bit little-endian PCM.
///
/// `push` never blocks: when full it drops the oldest whole frames (`channels * 2` bytes) so
/// stereo left/right channel alignment never slips.
pub struct PcmRingBuffer {
    format: PcmFormat,
    frame_bytes: usize,
    buf: Vec<u8>,
    head: usize,
    len: usize,
}

impl PcmRingBuffer {
    /// Create a ring buffer sized to 500 ms of `format`, clamped to safe bounds and aligned to
    /// whole frames (`channels * 2` bytes).
    pub fn new(format: PcmFormat) -> Self {
        let frame_bytes = Self::frame_bytes_for(format);
        let cap = Self::capacity_for(format, frame_bytes);
        Self {
            format,
            frame_bytes,
            buf: vec![0u8; cap],
            head: 0,
            len: 0,
        }
    }

    fn frame_bytes_for(format: PcmFormat) -> usize {
        let ch = usize::from(format.channels.clamp(1, 2));
        ch.saturating_mul(2)
    }

    fn capacity_for(format: PcmFormat, frame_bytes: usize) -> usize {
        let rate = usize::try_from(format.sample_rate.clamp(MIN_SAMPLE_RATE, MAX_SAMPLE_RATE))
            .unwrap_or(MAX_SAMPLE_RATE as usize);
        // 500 ms = (sample_rate * frame_bytes) / 2.
        let half_sec = rate
            .checked_mul(frame_bytes)
            .map(|bps| bps / 2)
            .unwrap_or(MAX_RING_BYTES);
        let clamped = half_sec.clamp(MIN_RING_BYTES, MAX_RING_BYTES);
        let aligned = clamped - (clamped % frame_bytes);
        aligned.max(frame_bytes)
    }

    /// Reconfigure the buffer for a new `PcmFormat`, clearing any queued samples from the old one.
    pub fn reconfigure(&mut self, format: PcmFormat) {
        let frame_bytes = Self::frame_bytes_for(format);
        let cap = Self::capacity_for(format, frame_bytes);
        self.format = format;
        self.frame_bytes = frame_bytes;
        self.buf.clear();
        self.buf.resize(cap, 0);
        self.head = 0;
        self.len = 0;
    }

    #[cfg(test)]
    pub fn format(&self) -> PcmFormat {
        self.format
    }

    #[cfg(test)]
    pub fn frame_bytes(&self) -> usize {
        self.frame_bytes
    }

    #[cfg(test)]
    pub fn capacity(&self) -> usize {
        self.buf.len()
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.len
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Drop all queued audio samples.
    pub fn clear(&mut self) {
        self.head = 0;
        self.len = 0;
    }

    /// Enqueue interleaved 16-bit PCM bytes without blocking.
    ///
    /// Trailing partial-frame bytes are ignored so stereo L/R alignment never slips. When the
    /// buffer is full, the oldest whole frames are dropped to make room. Always returns
    /// `pcm.len()`.
    pub fn push(&mut self, pcm: &[u8]) -> usize {
        if pcm.is_empty() {
            return 0;
        }
        let aligned_len = pcm.len() - (pcm.len() % self.frame_bytes);
        if aligned_len == 0 {
            return pcm.len();
        }
        let data = &pcm[..aligned_len];
        let cap = self.buf.len();
        if cap == 0 {
            return pcm.len();
        }

        if data.len() >= cap {
            // Keep only the newest `cap` bytes (already whole-frame aligned).
            let keep = &data[data.len() - cap..];
            self.buf.copy_from_slice(keep);
            self.head = 0;
            self.len = cap;
            return pcm.len();
        }

        let total = self.len.saturating_add(data.len());
        if total > cap {
            let overflow = total - cap;
            // Drop whole frames from the oldest end of the ring.
            let drop_bytes = overflow.div_ceil(self.frame_bytes) * self.frame_bytes;
            let drop_bytes = drop_bytes.min(self.len);
            self.head = (self.head + drop_bytes) % cap;
            self.len -= drop_bytes;
        }

        let write_pos = (self.head + self.len) % cap;
        let first = data.len().min(cap - write_pos);
        self.buf[write_pos..write_pos + first].copy_from_slice(&data[..first]);
        let rest = data.len() - first;
        if rest > 0 {
            self.buf[..rest].copy_from_slice(&data[first..]);
        }
        self.len += data.len();
        pcm.len()
    }

    /// Drain available whole frames into `dst`, returning the number of bytes written.
    /// The caller is responsible for zero-filling `&mut dst[written..]` on underrun.
    pub fn pop_into(&mut self, dst: &mut [u8]) -> usize {
        if self.len == 0 || dst.is_empty() {
            return 0;
        }
        let cap = self.buf.len();
        let max_aligned = dst.len() - (dst.len() % self.frame_bytes);
        let take = self.len.min(max_aligned);
        if take == 0 {
            return 0;
        }
        let first = take.min(cap - self.head);
        dst[..first].copy_from_slice(&self.buf[self.head..self.head + first]);
        let rest = take - first;
        if rest > 0 {
            dst[first..take].copy_from_slice(&self.buf[..rest]);
        }
        self.head = (self.head + take) % cap;
        self.len -= take;
        take
    }
}

/// Active platform audio stream handle; dropping it stops playback cleanly.
pub(crate) trait PlaybackBackend: Send {
    fn stop(&mut self);
}

type BackendOpener = Box<
    dyn Fn(PcmFormat, Arc<Mutex<PcmRingBuffer>>) -> Result<Box<dyn PlaybackBackend>, String>
        + Send
        + Sync,
>;

type UnavailableCb = Box<dyn FnOnce(String) + Send>;

#[cfg_attr(test, allow(dead_code))]
fn default_backend_opener(
    format: PcmFormat,
    ring: Arc<Mutex<PcmRingBuffer>>,
) -> Result<Box<dyn PlaybackBackend>, String> {
    #[cfg(target_os = "linux")]
    {
        linux::LinuxBackend::start(format, ring).map(|b| Box::new(b) as Box<dyn PlaybackBackend>)
    }
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    {
        cpal_backend::CpalBackend::start(format, ring)
            .map(|b| Box::new(b) as Box<dyn PlaybackBackend>)
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        let _ = (format, ring);
        Err("audio output is not supported on this platform".into())
    }
}

/// Application [`AudioSink`] backed by a bounded 500 ms [`PcmRingBuffer`] and a single OS audio
/// backend behind this seam.
pub struct AppAudioSink {
    ring: Arc<Mutex<PcmRingBuffer>>,
    active: AtomicBool,
    backend: Mutex<Option<Box<dyn PlaybackBackend>>>,
    opener: BackendOpener,
    on_unavailable: Mutex<Option<UnavailableCb>>,
}

impl AppAudioSink {
    /// Create a new audio sink using the platform backend. `on_unavailable` is invoked at most
    /// once if the audio server or output device cannot be opened.
    #[cfg_attr(test, allow(dead_code))]
    pub fn new(on_unavailable: impl FnOnce(String) + Send + 'static) -> Self {
        Self::with_opener(
            Box::new(default_backend_opener),
            Some(Box::new(on_unavailable)),
        )
    }

    pub(crate) fn with_opener(
        opener: BackendOpener,
        on_unavailable: Option<UnavailableCb>,
    ) -> Self {
        let initial = PcmFormat {
            sample_rate: 44_100,
            channels: 2,
            bits_per_sample: 16,
        };
        Self {
            ring: Arc::new(Mutex::new(PcmRingBuffer::new(initial))),
            active: AtomicBool::new(false),
            backend: Mutex::new(None),
            opener,
            on_unavailable: Mutex::new(on_unavailable),
        }
    }

    fn notify_unavailable_once(&self, reason: &str) {
        let cb = self
            .on_unavailable
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(cb) = cb {
            cb(reason.to_string());
        }
    }
}

impl AudioSink for AppAudioSink {
    fn open(&self, format: PcmFormat) -> Result<(), String> {
        validate_pcm_format(format)?;

        // Stop any previous stream before reconfiguring the ring buffer.
        self.active.store(false, Ordering::Release);
        let old = self
            .backend
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(mut old) = old {
            old.stop();
        }

        {
            let mut ring = self.ring.lock().unwrap_or_else(|e| e.into_inner());
            ring.reconfigure(format);
        }

        match (self.opener)(format, Arc::clone(&self.ring)) {
            Ok(handle) => {
                *self.backend.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
                self.active.store(true, Ordering::Release);
                Ok(())
            }
            Err(err) => {
                self.notify_unavailable_once(&err);
                Err(err)
            }
        }
    }

    fn push(&self, pcm: &[u8]) -> usize {
        if pcm.is_empty() {
            return 0;
        }
        if !self.active.load(Ordering::Acquire) {
            return pcm.len();
        }
        let mut ring = self.ring.lock().unwrap_or_else(|e| e.into_inner());
        ring.push(pcm)
    }

    fn close(&self) {
        self.active.store(false, Ordering::Release);
        let old = self
            .backend
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(mut old) = old {
            old.stop();
        }
        let mut ring = self.ring.lock().unwrap_or_else(|e| e.into_inner());
        ring.clear();
    }
}

impl Drop for AppAudioSink {
    fn drop(&mut self) {
        self.close();
    }
}

/// Open an application audio sink for an RDP session.
#[cfg_attr(test, allow(dead_code))]
pub fn open_sink(on_unavailable: impl FnOnce(String) + Send + 'static) -> Arc<dyn AudioSink> {
    Arc::new(AppAudioSink::new(on_unavailable))
}

/// No-op in-memory audio sink for tests so unit/GPUI tests never touch the OS audio server.
#[cfg(test)]
pub fn open_noop_sink() -> Arc<dyn AudioSink> {
    struct NoopBackend;
    impl PlaybackBackend for NoopBackend {
        fn stop(&mut self) {}
    }
    Arc::new(AppAudioSink::with_opener(
        Box::new(|_, _| Ok(Box::new(NoopBackend))),
        None,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn stereo_44k() -> PcmFormat {
        PcmFormat {
            sample_rate: 44_100,
            channels: 2,
            bits_per_sample: 16,
        }
    }

    fn mono_8k() -> PcmFormat {
        PcmFormat {
            sample_rate: 8_000,
            channels: 1,
            bits_per_sample: 16,
        }
    }

    #[test]
    fn ring_buffer_caps_at_500_ms_and_clamps_bounds() {
        let rb = PcmRingBuffer::new(stereo_44k());
        // 44100 * 2 ch * 2 bytes / 2 = 88,200 bytes.
        assert_eq!(rb.capacity(), 88_200);
        assert_eq!(rb.frame_bytes(), 4);
        assert_eq!(rb.capacity() % rb.frame_bytes(), 0);

        let rb_48k = PcmRingBuffer::new(PcmFormat {
            sample_rate: 48_000,
            channels: 2,
            bits_per_sample: 16,
        });
        assert_eq!(rb_48k.capacity(), 96_000);

        // 8000 * 1 * 2 / 2 = 8000 bytes (above MIN_RING_BYTES = 4096).
        let rb_8k = PcmRingBuffer::new(mono_8k());
        assert_eq!(rb_8k.capacity(), 8_000);
        assert_eq!(rb_8k.frame_bytes(), 2);
    }

    #[test]
    fn ring_buffer_drops_oldest_whole_frames_preserving_stereo_alignment() {
        let mut rb = PcmRingBuffer::new(stereo_44k());
        let cap = rb.capacity();
        let total_frames = cap / 4;

        // Fill the entire 500 ms buffer with tagged stereo frames:
        // L = frame_index as u16, R = !frame_index as u16.
        let mut initial = Vec::with_capacity(cap);
        for i in 0..total_frames {
            let l = (i as u16).to_le_bytes();
            let r = (!(i as u16)).to_le_bytes();
            initial.extend_from_slice(&l);
            initial.extend_from_slice(&r);
        }
        assert_eq!(rb.push(&initial), initial.len());
        assert_eq!(rb.len(), cap);

        // Push 3 more stereo frames plus 2 trailing partial-frame bytes (must not slip L/R).
        let mut extra = Vec::new();
        for i in total_frames..(total_frames + 3) {
            let l = (i as u16).to_le_bytes();
            let r = (!(i as u16)).to_le_bytes();
            extra.extend_from_slice(&l);
            extra.extend_from_slice(&r);
        }
        extra.extend_from_slice(&[0xAA, 0xBB]);
        assert_eq!(rb.push(&extra), extra.len());
        assert_eq!(rb.len(), cap);

        // Pop everything and verify frame 0..2 were dropped and every remaining frame keeps L/R.
        let mut out = vec![0u8; cap];
        assert_eq!(rb.pop_into(&mut out), cap);
        assert!(rb.is_empty());

        for (idx, chunk) in out.as_chunks::<4>().0.iter().enumerate() {
            let expected = (idx + 3) as u16;
            let got_l = u16::from_le_bytes([chunk[0], chunk[1]]);
            let got_r = u16::from_le_bytes([chunk[2], chunk[3]]);
            assert_eq!(got_l, expected, "left channel slipped at frame {idx}");
            assert_eq!(got_r, !expected, "right channel slipped at frame {idx}");
        }
    }

    #[test]
    fn ring_buffer_oversized_single_push_keeps_newest_aligned_frames() {
        let mut rb = PcmRingBuffer::new(stereo_44k());
        let cap = rb.capacity();
        let big_frames = (cap / 4) + 17;
        let mut big = Vec::with_capacity(big_frames * 4);
        for i in 0..big_frames {
            let l = (i as u16).to_le_bytes();
            let r = (!(i as u16)).to_le_bytes();
            big.extend_from_slice(&l);
            big.extend_from_slice(&r);
        }
        assert_eq!(rb.push(&big), big.len());
        assert_eq!(rb.len(), cap);

        let mut first_frame = [0u8; 4];
        assert_eq!(rb.pop_into(&mut first_frame), 4);
        assert_eq!(u16::from_le_bytes([first_frame[0], first_frame[1]]), 17);
        assert_eq!(u16::from_le_bytes([first_frame[2], first_frame[3]]), !17u16);
    }

    #[test]
    fn ring_buffer_pop_partial_and_clear() {
        let mut rb = PcmRingBuffer::new(stereo_44k());
        let samples = [1u8, 2, 3, 4, 5, 6, 7, 8];
        assert_eq!(rb.push(&samples), 8);
        assert_eq!(rb.len(), 8);

        let mut dst = [0xFFu8; 16];
        let got = rb.pop_into(&mut dst);
        assert_eq!(got, 8);
        assert_eq!(&dst[..8], &samples);
        assert!(rb.is_empty());

        rb.push(&samples);
        rb.clear();
        assert!(rb.is_empty());
        assert_eq!(rb.pop_into(&mut dst), 0);
    }

    #[test]
    fn app_audio_sink_invokes_unavailable_callback_at_most_once() {
        let calls = Arc::new(AtomicUsize::new(0));
        let last_msg = Arc::new(Mutex::new(String::new()));
        let calls_c = Arc::clone(&calls);
        let msg_c = Arc::clone(&last_msg);

        let sink = AppAudioSink::with_opener(
            Box::new(|_, _| Err("no pulse socket".into())),
            Some(Box::new(move |msg| {
                calls_c.fetch_add(1, Ordering::SeqCst);
                *msg_c.lock().unwrap() = msg;
            })),
        );

        assert!(sink.open(stereo_44k()).is_err());
        assert!(sink.open(stereo_44k()).is_err());
        assert!(sink.open(mono_8k()).is_err());

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(*last_msg.lock().unwrap(), "no pulse socket");
        // Push while unavailable never blocks and reports accepted length without buffering.
        assert_eq!(sink.push(&[0u8; 16]), 16);
        assert!(sink.ring.lock().unwrap().is_empty());
    }

    #[test]
    fn app_audio_sink_open_close_restarts_and_clears_ring() {
        let stops = Arc::new(AtomicUsize::new(0));
        let stops_c = Arc::clone(&stops);
        struct CountingBackend(Arc<AtomicUsize>);
        impl PlaybackBackend for CountingBackend {
            fn stop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        let sink = AppAudioSink::with_opener(
            Box::new(move |_, _| Ok(Box::new(CountingBackend(Arc::clone(&stops_c))))),
            None,
        );

        sink.open(stereo_44k()).unwrap();
        assert_eq!(sink.push(&[1, 2, 3, 4]), 4);
        assert_eq!(sink.ring.lock().unwrap().len(), 4);

        // Re-opening stops the old backend and clears the ring for the new format.
        sink.open(mono_8k()).unwrap();
        assert_eq!(stops.load(Ordering::SeqCst), 1);
        assert!(sink.ring.lock().unwrap().is_empty());
        assert_eq!(sink.ring.lock().unwrap().format(), mono_8k());

        sink.push(&[9, 10]);
        assert_eq!(sink.ring.lock().unwrap().len(), 2);

        sink.close();
        assert_eq!(stops.load(Ordering::SeqCst), 2);
        assert!(sink.ring.lock().unwrap().is_empty());
    }
}
