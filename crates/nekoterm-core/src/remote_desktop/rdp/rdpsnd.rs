//! Pure-Rust RDP Audio Output Virtual Channel (`RDPSND`, MS-RDPEA) and minimal silent
//! Device Redirection (`RDPDR`, MS-RDPEFS) handshake stub.
//!
//! Safety properties:
//! - Strictly bounded SVC reassembly (`MAX_RDPSND_PDU = 1 MiB`, `MAX_RDPDR_STUB_PDU = 64 KiB`).
//! - Accepts PCM audio only (`WAVE_FORMAT_PCM`, 16-bit signed LE, 1-2 channels, 8-48 kHz);
//!   compressed codecs (AAC, Opus, ADPCM, ALAW, MULAW) are never advertised back to the server.
//! - Confirms every received wave block (`SNDC_WAVECONFIRM`) even when muted, rate-limited,
//!   or when the sink drops overflow.
//! - Rate-limits `AudioSink::open` format switches to at most 4 per rolling 1-second window.
//! - Volume changes (`SNDC_SETVOLUME`) scale PCM samples in software for this stream only;
//!   system volume is never modified.
//! - `SilentRdpdrStub` completes the MS-RDPEFS handshake and announces 0 devices so Windows
//!   servers enable `rdpsnd` without exposing any local device or folder.

use super::cliprdr::{SvcReassembler, chunk_svc_pdu};
use crate::remote_desktop::{AudioSink, PcmFormat};
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Static Virtual Channel name for MS-RDPEA (`rdpsnd`).
pub const RDPSND_CHANNEL_NAME: [u8; 8] = *b"rdpsnd\0\0";
/// `CS_NET` options for `rdpsnd` (`CHANNEL_OPTION_INITIALIZED | CHANNEL_OPTION_ENCRYPT_RDP`).
pub const RDPSND_CHANNEL_OPTIONS: u32 = 0xC000_0000;

/// Static Virtual Channel name for MS-RDPEFS (`rdpdr`).
pub const RDPDR_CHANNEL_NAME: [u8; 8] = *b"rdpdr\0\0\0";
/// `CS_NET` options for `rdpdr` (`CHANNEL_OPTION_INITIALIZED | CHANNEL_OPTION_ENCRYPT_RDP`).
pub const RDPDR_CHANNEL_OPTIONS: u32 = 0xC000_0000;

/// Maximum reassembled `rdpsnd` PDU size (1 MiB).
pub const MAX_RDPSND_PDU: usize = 1024 * 1024;
/// Maximum reassembled `rdpdr` stub PDU size (64 KiB).
pub const MAX_RDPDR_STUB_PDU: usize = 64 * 1024;

/// Maximum number of `AudioSink::open` format changes allowed per rolling 1-second window.
pub const MAX_FORMAT_CHANGES_PER_SEC: usize = 4;

/// Maximum number of `AUDIO_FORMAT` entries parsed from a Server Audio Formats PDU.
const MAX_AUDIO_FORMATS: usize = 128;

// MS-RDPEA message types (SNDPROLOG::msgType)
const SNDC_CLOSE: u8 = 0x01;
const SNDC_WAVE: u8 = 0x02;
const SNDC_SETVOLUME: u8 = 0x03;
const SNDC_SETPITCH: u8 = 0x04;
const SNDC_WAVECONFIRM: u8 = 0x05;
const SNDC_TRAINING: u8 = 0x06;
const SNDC_FORMATS: u8 = 0x07;
const SNDC_QUALITYMODE: u8 = 0x0C;
const SNDC_WAVE2: u8 = 0x0D;

// MS-RDPEA capabilities & constants
const TSSNDCAPS_ALIVE: u32 = 0x0000_0001;
const TSSNDCAPS_VOLUME: u32 = 0x0000_0002;
const RDPSND_CLIENT_VERSION: u16 = 6;
const HIGH_QUALITY: u16 = 0x0002;

// PCM format bounds
const WAVE_FORMAT_PCM: u16 = 0x0001;
const PCM_BITS_PER_SAMPLE: u16 = 16;
const MIN_SAMPLE_RATE: u32 = 8_000;
const MAX_SAMPLE_RATE: u32 = 48_000;

#[derive(Clone, Copy, Debug)]
struct PendingWaveInfo {
    timestamp: u16,
    format_no: u16,
    block_no: u8,
    body_size: u16,
    first4: [u8; 4],
    received_at: Instant,
}

/// Pure-Rust `MS-RDPEA` (`rdpsnd`) state machine.
pub struct RdpsndState {
    reassembler: SvcReassembler,
    sink: Arc<dyn AudioSink>,
    /// `(server_index, PcmFormat)` for each PCM format advertised back to the server.
    /// Per MS-RDPEA §3.2.5.1.1.2, `wFormatNo` indexes directly into this client-advertised list.
    formats: Vec<(usize, PcmFormat)>,
    active_format: Option<PcmFormat>,
    sink_open: bool,
    sink_failed: bool,
    pending_wave: Option<PendingWaveInfo>,
    volume_left: u16,
    volume_right: u16,
    muted: bool,
    format_change_times: VecDeque<Instant>,
}

impl std::fmt::Debug for RdpsndState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RdpsndState")
            .field("formats_len", &self.formats.len())
            .field("active_format", &self.active_format)
            .field("sink_open", &self.sink_open)
            .field("sink_failed", &self.sink_failed)
            .field("has_pending_wave", &self.pending_wave.is_some())
            .field("volume_left", &self.volume_left)
            .field("volume_right", &self.volume_right)
            .field("muted", &self.muted)
            .finish()
    }
}

impl Drop for RdpsndState {
    fn drop(&mut self) {
        self.close();
    }
}

impl RdpsndState {
    pub fn new(sink: Arc<dyn AudioSink>) -> Self {
        Self {
            reassembler: SvcReassembler::new(MAX_RDPSND_PDU),
            sink,
            formats: Vec::new(),
            active_format: None,
            sink_open: false,
            sink_failed: false,
            pending_wave: None,
            volume_left: 0xFFFF,
            volume_right: 0xFFFF,
            muted: false,
            format_change_times: VecDeque::with_capacity(MAX_FORMAT_CHANGES_PER_SEC),
        }
    }

    pub fn set_muted(&mut self, muted: bool) {
        let was_muted = self.muted;
        self.muted = muted;
        if muted {
            // Stop playback and drain any buffered audio immediately on mute.
            self.close();
        } else if was_muted {
            // Explicit unmute allows one retry if the audio sink previously failed to open.
            self.sink_failed = false;
        }
    }

    pub fn is_muted(&self) -> bool {
        self.muted
    }

    /// Close the audio sink and clear active playback state.
    pub fn close(&mut self) {
        self.sink.close();
        self.sink_open = false;
        self.active_format = None;
        self.pending_wave = None;
    }

    /// Negotiated `(server_index, PcmFormat)` table from the latest `SNDC_FORMATS`.
    pub fn negotiated_formats(&self) -> &[(usize, PcmFormat)] {
        &self.formats
    }

    /// Current per-stream `(left, right)` software volume (`0..=0xFFFF`).
    pub fn volume(&self) -> (u16, u16) {
        (self.volume_left, self.volume_right)
    }

    /// Process an incoming MCS payload on the `rdpsnd` Static Virtual Channel.
    pub fn on_svc_pdu(&mut self, svc_pdu: &[u8]) -> Vec<Vec<u8>> {
        self.on_svc_pdu_at(svc_pdu, Instant::now())
    }

    /// Process an incoming `rdpsnd` SVC chunk using an explicit monotonic timestamp (for tests).
    pub fn on_svc_pdu_at(&mut self, svc_pdu: &[u8], now: Instant) -> Vec<Vec<u8>> {
        let Some(pdu) = self.reassembler.push_chunk(svc_pdu) else {
            return Vec::new();
        };

        // If a WaveInfo PDU (`SNDC_WAVE`) arrived immediately before, the next PDU with a
        // 4-byte zero `bPad` header is the companion Wave Data PDU (`SNDWAV`). Otherwise the
        // server moved on (e.g. SNDC_CLOSE or SNDC_FORMATS): discard the stale WaveInfo and
        // process this PDU normally as an SNDPROLOG message.
        if let Some(pending) = self.pending_wave.take()
            && pdu.len() >= 4
            && pdu[0..4] == [0, 0, 0, 0]
        {
            let raw_tail = &pdu[4..];
            let expected_tail = usize::from(pending.body_size).saturating_sub(12);
            let tail = if expected_tail > 0 && expected_tail <= raw_tail.len() {
                &raw_tail[..expected_tail]
            } else {
                raw_tail
            };
            let max_tail = MAX_RDPSND_PDU.saturating_sub(4);
            let tail = &tail[..tail.len().min(max_tail)];
            let mut combined = Vec::with_capacity(4 + tail.len());
            combined.extend_from_slice(&pending.first4);
            combined.extend_from_slice(tail);
            return self.handle_wave_payload(
                pending.timestamp,
                pending.format_no,
                pending.block_no,
                &combined,
                pending.received_at,
                now,
            );
        }

        if pdu.len() < 4 {
            return Vec::new();
        }
        let msg_type = pdu[0];
        let body_size = u16::from_le_bytes([pdu[2], pdu[3]]);
        let body = &pdu[4..];

        match msg_type {
            SNDC_FORMATS => self.handle_server_formats(body),
            SNDC_TRAINING => self.handle_training(body),
            SNDC_WAVE => {
                // WaveInfo PDU: 4-byte header + 12-byte body (wTimeStamp, wFormatNo, cBlockNo,
                // 3-byte bPad, 4-byte first audio data).
                if body.len() >= 12 {
                    let timestamp = u16::from_le_bytes([body[0], body[1]]);
                    let format_no = u16::from_le_bytes([body[2], body[3]]);
                    let block_no = body[4];
                    let first4 = [body[8], body[9], body[10], body[11]];
                    self.pending_wave = Some(PendingWaveInfo {
                        timestamp,
                        format_no,
                        block_no,
                        body_size,
                        first4,
                        received_at: now,
                    });
                }
                Vec::new()
            }
            SNDC_WAVE2 => {
                // Wave2 PDU: 4-byte header + 12-byte fixed fields (wTimeStamp, wFormatNo,
                // cBlockNo, 3-byte bPad, 4-byte dwAudioTimeStamp) + audio data.
                if body.len() < 12 {
                    return Vec::new();
                }
                let timestamp = u16::from_le_bytes([body[0], body[1]]);
                let format_no = u16::from_le_bytes([body[2], body[3]]);
                let block_no = body[4];
                let data_len = usize::from(body_size).saturating_sub(12);
                let raw_pcm = &body[12..];
                let pcm = if data_len > 0 && data_len <= raw_pcm.len() {
                    &raw_pcm[..data_len]
                } else {
                    raw_pcm
                };
                self.handle_wave_payload(timestamp, format_no, block_no, pcm, now, now)
            }
            SNDC_SETVOLUME => {
                if body.len() >= 4 {
                    let vol = u32::from_le_bytes([body[0], body[1], body[2], body[3]]);
                    self.volume_left = (vol & 0xFFFF) as u16;
                    self.volume_right = (vol >> 16) as u16;
                }
                Vec::new()
            }
            SNDC_CLOSE => {
                self.close();
                Vec::new()
            }
            SNDC_SETPITCH => Vec::new(),
            _ => Vec::new(),
        }
    }

    fn handle_server_formats(&mut self, body: &[u8]) -> Vec<Vec<u8>> {
        // Renegotiation: clear stale format list and any half-received WaveInfo.
        self.formats.clear();
        self.pending_wave = None;

        // Server Audio Formats fixed body is 20 bytes before sndFormats.
        if body.len() < 20 {
            if self.sink_open {
                self.close();
            }
            return Vec::new();
        }
        let num_formats = usize::from(u16::from_le_bytes([body[14], body[15]]));
        let server_version = u16::from_le_bytes([body[17], body[18]]);

        let mut pos = 20usize;
        for server_idx in 0..num_formats.min(MAX_AUDIO_FORMATS) {
            let Some(hdr_end) = pos.checked_add(18) else {
                break;
            };
            if hdr_end > body.len() {
                break;
            }
            let format_tag = u16::from_le_bytes([body[pos], body[pos + 1]]);
            let channels = u16::from_le_bytes([body[pos + 2], body[pos + 3]]);
            let sample_rate =
                u32::from_le_bytes([body[pos + 4], body[pos + 5], body[pos + 6], body[pos + 7]]);
            let avg_bytes_per_sec =
                u32::from_le_bytes([body[pos + 8], body[pos + 9], body[pos + 10], body[pos + 11]]);
            let block_align = u16::from_le_bytes([body[pos + 12], body[pos + 13]]);
            let bits_per_sample = u16::from_le_bytes([body[pos + 14], body[pos + 15]]);
            let cb_size = usize::from(u16::from_le_bytes([body[pos + 16], body[pos + 17]]));

            let Some(next_pos) = hdr_end.checked_add(cb_size) else {
                break;
            };
            if next_pos > body.len() {
                break;
            }
            pos = next_pos;

            if is_supported_pcm(
                format_tag,
                channels,
                sample_rate,
                avg_bytes_per_sec,
                block_align,
                bits_per_sample,
            ) {
                self.formats.push((
                    server_idx,
                    PcmFormat {
                        sample_rate,
                        channels,
                        bits_per_sample,
                    },
                ));
            }
        }

        if self.sink_open
            && !self
                .active_format
                .is_some_and(|af| self.formats.iter().any(|&(_, f)| f == af))
        {
            self.close();
        }
        if !self.formats.is_empty() {
            self.sink_failed = false;
        }

        let mut out = Vec::new();
        let formats_pdu = self.encode_client_formats();
        out.extend(chunk_svc_pdu(&formats_pdu, 0));

        if server_version >= RDPSND_CLIENT_VERSION {
            let quality_pdu = Self::encode_quality_mode(HIGH_QUALITY);
            out.extend(chunk_svc_pdu(&quality_pdu, 0));
        }
        out
    }

    fn encode_client_formats(&self) -> Vec<u8> {
        let body_len = 20usize + self.formats.len() * 18;
        let mut pdu = Vec::with_capacity(4 + body_len);
        pdu.push(SNDC_FORMATS);
        pdu.push(0); // bPad
        pdu.extend_from_slice(&(body_len as u16).to_le_bytes());

        let flags = TSSNDCAPS_ALIVE | TSSNDCAPS_VOLUME;
        let volume = (u32::from(self.volume_right) << 16) | u32::from(self.volume_left);
        pdu.extend_from_slice(&flags.to_le_bytes()); // dwFlags
        pdu.extend_from_slice(&volume.to_le_bytes()); // dwVolume
        pdu.extend_from_slice(&0x0001_0000u32.to_le_bytes()); // dwPitch (unused)
        pdu.extend_from_slice(&0u16.to_be_bytes()); // wDGramPort = 0 (no UDP)
        pdu.extend_from_slice(&(self.formats.len() as u16).to_le_bytes()); // wNumberOfFormats
        pdu.push(0); // cLastBlockConfirmed = 0
        pdu.extend_from_slice(&RDPSND_CLIENT_VERSION.to_le_bytes()); // wVersion = 6
        pdu.push(0); // bPad

        for &(_, fmt) in &self.formats {
            let block_align = fmt.channels * 2;
            let avg_bytes_per_sec = fmt.sample_rate * u32::from(block_align);
            pdu.extend_from_slice(&WAVE_FORMAT_PCM.to_le_bytes());
            pdu.extend_from_slice(&fmt.channels.to_le_bytes());
            pdu.extend_from_slice(&fmt.sample_rate.to_le_bytes());
            pdu.extend_from_slice(&avg_bytes_per_sec.to_le_bytes());
            pdu.extend_from_slice(&block_align.to_le_bytes());
            pdu.extend_from_slice(&fmt.bits_per_sample.to_le_bytes());
            pdu.extend_from_slice(&0u16.to_le_bytes()); // cbSize = 0
        }
        pdu
    }

    fn encode_quality_mode(mode: u16) -> [u8; 8] {
        let mut pdu = [0u8; 8];
        pdu[0] = SNDC_QUALITYMODE;
        pdu[1] = 0;
        pdu[2..4].copy_from_slice(&4u16.to_le_bytes());
        pdu[4..6].copy_from_slice(&mode.to_le_bytes());
        pdu[6..8].copy_from_slice(&0u16.to_le_bytes());
        pdu
    }

    fn handle_training(&self, body: &[u8]) -> Vec<Vec<u8>> {
        if body.len() < 4 {
            return Vec::new();
        }
        let timestamp = u16::from_le_bytes([body[0], body[1]]);
        // Per MS-RDPEA §2.2.3.2, echo wPackSize from the server's Training PDU (0 when the
        // server sends no training payload, or the server's pack size for bandwidth probes).
        let pack_size = u16::from_le_bytes([body[2], body[3]]);
        let mut pdu = [0u8; 8];
        pdu[0] = SNDC_TRAINING;
        pdu[1] = 0;
        pdu[2..4].copy_from_slice(&4u16.to_le_bytes());
        pdu[4..6].copy_from_slice(&timestamp.to_le_bytes());
        pdu[6..8].copy_from_slice(&pack_size.to_le_bytes());
        chunk_svc_pdu(&pdu, 0)
    }

    fn handle_wave_payload(
        &mut self,
        timestamp: u16,
        format_no: u16,
        block_no: u8,
        pcm: &[u8],
        received_at: Instant,
        now: Instant,
    ) -> Vec<Vec<u8>> {
        if !self.muted
            && !self.sink_failed
            && let Some(&(_, fmt)) = self.formats.get(usize::from(format_no))
        {
            if !self.sink_open || self.active_format != Some(fmt) {
                self.try_open_format(fmt, now);
            }
            if self.sink_open && self.active_format == Some(fmt) && !pcm.is_empty() {
                let block_align = usize::from(fmt.channels) * 2;
                let aligned_len = pcm.len() - (pcm.len() % block_align);
                if aligned_len > 0 {
                    let slice = &pcm[..aligned_len];
                    if self.volume_left == 0xFFFF && self.volume_right == 0xFFFF {
                        let _ = self.sink.push(slice);
                    } else {
                        let scaled = apply_volume_pcm16(
                            slice,
                            fmt.channels,
                            self.volume_left,
                            self.volume_right,
                        );
                        let _ = self.sink.push(&scaled);
                    }
                }
            }
        }

        // Always confirm every wave block even while muted, rate-limited, or dropping overflow.
        let delay_ms = now
            .saturating_duration_since(received_at)
            .as_millis()
            .min(u16::MAX as u128) as u16;
        let confirm_ts = timestamp.wrapping_add(delay_ms);
        let mut confirm = [0u8; 8];
        confirm[0] = SNDC_WAVECONFIRM;
        confirm[1] = 0;
        confirm[2..4].copy_from_slice(&4u16.to_le_bytes());
        confirm[4..6].copy_from_slice(&confirm_ts.to_le_bytes());
        confirm[6] = block_no;
        confirm[7] = 0;
        chunk_svc_pdu(&confirm, 0)
    }

    fn try_open_format(&mut self, fmt: PcmFormat, now: Instant) {
        if self.sink_failed {
            return;
        }
        while let Some(&oldest) = self.format_change_times.front() {
            if now.saturating_duration_since(oldest) >= Duration::from_secs(1) {
                self.format_change_times.pop_front();
            } else {
                break;
            }
        }
        if self.format_change_times.len() >= MAX_FORMAT_CHANGES_PER_SEC {
            return;
        }
        self.format_change_times.push_back(now);
        match self.sink.open(fmt) {
            Ok(()) => {
                self.active_format = Some(fmt);
                self.sink_open = true;
                self.sink_failed = false;
            }
            Err(_) => {
                self.active_format = None;
                self.sink_open = false;
                self.sink_failed = true;
            }
        }
    }
}

fn is_supported_pcm(
    format_tag: u16,
    channels: u16,
    sample_rate: u32,
    avg_bytes_per_sec: u32,
    block_align: u16,
    bits_per_sample: u16,
) -> bool {
    if format_tag != WAVE_FORMAT_PCM || bits_per_sample != PCM_BITS_PER_SAMPLE {
        return false;
    }
    if !(1..=2).contains(&channels) {
        return false;
    }
    if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&sample_rate) {
        return false;
    }
    let Some(expected_block_align) = channels.checked_mul(2) else {
        return false;
    };
    if block_align != expected_block_align {
        return false;
    }
    let Some(expected_avg_bytes) = sample_rate.checked_mul(u32::from(block_align)) else {
        return false;
    };
    avg_bytes_per_sec == expected_avg_bytes
}

/// Apply per-stream software volume (`0..=0xFFFF`) to 16-bit signed LE PCM samples.
fn apply_volume_pcm16(pcm: &[u8], channels: u16, left: u16, right: u16) -> Vec<u8> {
    let mut out = Vec::with_capacity(pcm.len());
    if channels == 2 {
        for frame in pcm.as_chunks::<4>().0 {
            let l = i16::from_le_bytes([frame[0], frame[1]]);
            let r = i16::from_le_bytes([frame[2], frame[3]]);
            let sl = scale_sample(l, left);
            let sr = scale_sample(r, right);
            out.extend_from_slice(&sl.to_le_bytes());
            out.extend_from_slice(&sr.to_le_bytes());
        }
    } else {
        let mono_vol = ((u32::from(left) + u32::from(right)) / 2) as u16;
        for pair in pcm.as_chunks::<2>().0 {
            let s = i16::from_le_bytes(*pair);
            let scaled = scale_sample(s, mono_vol);
            out.extend_from_slice(&scaled.to_le_bytes());
        }
    }
    out
}

#[inline]
fn scale_sample(sample: i16, vol: u16) -> i16 {
    if vol == 0 {
        return 0;
    }
    if vol == 0xFFFF {
        return sample;
    }
    let scaled = (i64::from(sample) * i64::from(vol)) / 0xFFFF;
    scaled.clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16
}

// ---------------------------------------------------------------------------
// Minimal silent RDPDR (MS-RDPEFS) stub for Windows audio activation
// ---------------------------------------------------------------------------

const RDPDR_CTYP_CORE: u16 = 0x4472;
const PAKID_CORE_SERVER_ANNOUNCE: u16 = 0x496E;
const PAKID_CORE_CLIENTID_CONFIRM: u16 = 0x4343;
const PAKID_CORE_CLIENT_NAME: u16 = 0x434E;
const PAKID_CORE_DEVICELIST_ANNOUNCE: u16 = 0x4441;
const PAKID_CORE_SERVER_CAPABILITY: u16 = 0x5350;
const PAKID_CORE_CLIENT_CAPABILITY: u16 = 0x4350;
const PAKID_CORE_USER_LOGGEDON: u16 = 0x554C;

const CAP_GENERAL_TYPE: u16 = 0x0001;
const GENERAL_CAPABILITY_VERSION_02: u32 = 0x0000_0002;
const RDPDR_VERSION_MAJOR: u16 = 0x0001;
const RDPDR_VERSION_MINOR_V1_2: u16 = 0x0002;
const RDPDR_IO_CODE1_BASE: u32 = 0x0000_3FFF;
const RDPDR_EXTENDED_PDU_ALL: u32 = 0x0000_0007;

/// Minimal MS-RDPEFS (`rdpdr`) handshake responder that announces zero devices.
///
/// Windows RDP servers remain silent on `rdpsnd` unless `rdpdr` is also negotiated and completes
/// its core initialization sequence (MS-RDPEA §6 `<1>`).
#[derive(Debug)]
pub struct SilentRdpdrStub {
    reassembler: SvcReassembler,
    client_id: u32,
}

impl Default for SilentRdpdrStub {
    fn default() -> Self {
        Self::new()
    }
}

impl SilentRdpdrStub {
    pub fn new() -> Self {
        Self {
            reassembler: SvcReassembler::new(MAX_RDPDR_STUB_PDU),
            client_id: 1,
        }
    }

    /// Process an incoming MCS payload on the `rdpdr` Static Virtual Channel.
    pub fn on_svc_pdu(&mut self, svc_pdu: &[u8]) -> Vec<Vec<u8>> {
        let Some(pdu) = self.reassembler.push_chunk(svc_pdu) else {
            return Vec::new();
        };
        if pdu.len() < 4 {
            return Vec::new();
        }
        let component = u16::from_le_bytes([pdu[0], pdu[1]]);
        let packet_id = u16::from_le_bytes([pdu[2], pdu[3]]);
        if component != RDPDR_CTYP_CORE {
            return Vec::new();
        }

        match packet_id {
            PAKID_CORE_SERVER_ANNOUNCE => {
                if pdu.len() < 12 {
                    return Vec::new();
                }
                let server_minor = u16::from_le_bytes([pdu[6], pdu[7]]);
                let server_client_id = u32::from_le_bytes([pdu[8], pdu[9], pdu[10], pdu[11]]);
                self.client_id = if server_minor >= 12 {
                    server_client_id
                } else {
                    server_client_id.max(1)
                };

                let mut out = Vec::new();
                out.extend(chunk_svc_pdu(
                    &Self::encode_client_announce_reply(self.client_id),
                    0,
                ));
                out.extend(chunk_svc_pdu(&Self::encode_client_name("NekoTerm"), 0));
                out
            }
            PAKID_CORE_SERVER_CAPABILITY => {
                chunk_svc_pdu(&Self::encode_client_capability_response(), 0)
            }
            PAKID_CORE_CLIENTID_CONFIRM => {
                // Wait for PAKID_CORE_USER_LOGGEDON; announce no devices before logon.
                Vec::new()
            }
            PAKID_CORE_USER_LOGGEDON => chunk_svc_pdu(&Self::encode_empty_device_list(), 0),
            _ => Vec::new(),
        }
    }

    fn encode_client_announce_reply(client_id: u32) -> [u8; 12] {
        let mut pdu = [0u8; 12];
        pdu[0..2].copy_from_slice(&RDPDR_CTYP_CORE.to_le_bytes());
        pdu[2..4].copy_from_slice(&PAKID_CORE_CLIENTID_CONFIRM.to_le_bytes());
        pdu[4..6].copy_from_slice(&RDPDR_VERSION_MAJOR.to_le_bytes());
        pdu[6..8].copy_from_slice(&RDPDR_VERSION_MINOR_V1_2.to_le_bytes());
        pdu[8..12].copy_from_slice(&client_id.to_le_bytes());
        pdu
    }

    fn encode_client_name(name: &str) -> Vec<u8> {
        let mut utf16 = Vec::with_capacity((name.len() + 1) * 2);
        for u in name.encode_utf16() {
            utf16.extend_from_slice(&u.to_le_bytes());
        }
        utf16.extend_from_slice(&0u16.to_le_bytes()); // NUL terminator

        let mut pdu = Vec::with_capacity(16 + utf16.len());
        pdu.extend_from_slice(&RDPDR_CTYP_CORE.to_le_bytes());
        pdu.extend_from_slice(&PAKID_CORE_CLIENT_NAME.to_le_bytes());
        pdu.extend_from_slice(&1u32.to_le_bytes()); // UnicodeFlag = 1
        pdu.extend_from_slice(&0u32.to_le_bytes()); // CodePage = 0
        pdu.extend_from_slice(&(utf16.len() as u32).to_le_bytes());
        pdu.extend_from_slice(&utf16);
        pdu
    }

    fn encode_client_capability_response() -> Vec<u8> {
        // 4-byte RDPDR_HEADER + 4-byte count/padding + 44-byte GENERAL_CAPS_SET (v2, proto 1.2)
        let mut pdu = Vec::with_capacity(52);
        pdu.extend_from_slice(&RDPDR_CTYP_CORE.to_le_bytes());
        pdu.extend_from_slice(&PAKID_CORE_CLIENT_CAPABILITY.to_le_bytes());
        pdu.extend_from_slice(&1u16.to_le_bytes()); // numCapabilities = 1 (General only)
        pdu.extend_from_slice(&0u16.to_le_bytes()); // Padding

        // CAPABILITY_HEADER (8 bytes)
        pdu.extend_from_slice(&CAP_GENERAL_TYPE.to_le_bytes());
        pdu.extend_from_slice(&44u16.to_le_bytes()); // CapabilityLength = 44
        pdu.extend_from_slice(&GENERAL_CAPABILITY_VERSION_02.to_le_bytes());

        // GENERAL_CAPS_SET body (36 bytes)
        pdu.extend_from_slice(&0u32.to_le_bytes()); // osType
        pdu.extend_from_slice(&0u32.to_le_bytes()); // osVersion
        pdu.extend_from_slice(&RDPDR_VERSION_MAJOR.to_le_bytes());
        pdu.extend_from_slice(&RDPDR_VERSION_MINOR_V1_2.to_le_bytes());
        pdu.extend_from_slice(&RDPDR_IO_CODE1_BASE.to_le_bytes());
        pdu.extend_from_slice(&0u32.to_le_bytes()); // ioCode2
        pdu.extend_from_slice(&RDPDR_EXTENDED_PDU_ALL.to_le_bytes());
        pdu.extend_from_slice(&0u32.to_le_bytes()); // extraFlags1
        pdu.extend_from_slice(&0u32.to_le_bytes()); // extraFlags2
        pdu.extend_from_slice(&0u32.to_le_bytes()); // SpecialTypeDeviceCap = 0
        pdu
    }

    fn encode_empty_device_list() -> [u8; 8] {
        let mut pdu = [0u8; 8];
        pdu[0..2].copy_from_slice(&RDPDR_CTYP_CORE.to_le_bytes());
        pdu[2..4].copy_from_slice(&PAKID_CORE_DEVICELIST_ANNOUNCE.to_le_bytes());
        pdu[4..8].copy_from_slice(&0u32.to_le_bytes()); // DeviceCount = 0
        pdu
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct MockSinkState {
        opened: Vec<PcmFormat>,
        pushed: Vec<Vec<u8>>,
        closed_count: usize,
        max_accept_per_push: Option<usize>,
    }

    struct MockAudioSink {
        state: Mutex<MockSinkState>,
    }

    impl MockAudioSink {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new(MockSinkState::default()),
            })
        }

        fn with_cap(max_accept: usize) -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new(MockSinkState {
                    max_accept_per_push: Some(max_accept),
                    ..Default::default()
                }),
            })
        }
    }

    impl AudioSink for MockAudioSink {
        fn open(&self, format: PcmFormat) -> Result<(), String> {
            self.state.lock().unwrap().opened.push(format);
            Ok(())
        }

        fn push(&self, pcm: &[u8]) -> usize {
            let mut g = self.state.lock().unwrap();
            let take = g
                .max_accept_per_push
                .map_or(pcm.len(), |cap| pcm.len().min(cap));
            g.pushed.push(pcm[..take].to_vec());
            take
        }

        fn close(&self) {
            self.state.lock().unwrap().closed_count += 1;
        }
    }

    fn wrap_svc(pdu: &[u8]) -> Vec<u8> {
        let mut chunks = chunk_svc_pdu(pdu, 0);
        assert_eq!(chunks.len(), 1);
        chunks.pop().unwrap()
    }

    fn unwrap_all_pdus(chunks: &[Vec<u8>]) -> Vec<Vec<u8>> {
        let mut r = SvcReassembler::new(MAX_RDPSND_PDU);
        let mut out = Vec::new();
        for c in chunks {
            if let Some(p) = r.push_chunk(c) {
                out.push(p);
            }
        }
        out
    }

    fn encode_audio_format(
        tag: u16,
        channels: u16,
        rate: u32,
        avg_bytes: u32,
        block_align: u16,
        bits: u16,
        extra: &[u8],
    ) -> Vec<u8> {
        let mut out = Vec::with_capacity(18 + extra.len());
        out.extend_from_slice(&tag.to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&rate.to_le_bytes());
        out.extend_from_slice(&avg_bytes.to_le_bytes());
        out.extend_from_slice(&block_align.to_le_bytes());
        out.extend_from_slice(&bits.to_le_bytes());
        out.extend_from_slice(&(extra.len() as u16).to_le_bytes());
        out.extend_from_slice(extra);
        out
    }

    fn build_server_formats(version: u16, formats: &[Vec<u8>]) -> Vec<u8> {
        let fmts_bytes: Vec<u8> = formats.iter().flatten().copied().collect();
        let body_len = 20 + fmts_bytes.len();
        let mut pdu = Vec::with_capacity(4 + body_len);
        pdu.push(SNDC_FORMATS);
        pdu.push(0);
        pdu.extend_from_slice(&(body_len as u16).to_le_bytes());
        pdu.extend_from_slice(&0u32.to_le_bytes()); // dwFlags
        pdu.extend_from_slice(&0u32.to_le_bytes()); // dwVolume
        pdu.extend_from_slice(&0u32.to_le_bytes()); // dwPitch
        pdu.extend_from_slice(&0u16.to_le_bytes()); // wDGramPort
        pdu.extend_from_slice(&(formats.len() as u16).to_le_bytes());
        pdu.push(0xFF); // cLastBlockConfirmed
        pdu.extend_from_slice(&version.to_le_bytes());
        pdu.push(0); // bPad
        pdu.extend_from_slice(&fmts_bytes);
        pdu
    }

    fn build_wave2(ts: u16, fmt_no: u16, block_no: u8, pcm: &[u8]) -> Vec<u8> {
        let body_len = 12 + pcm.len();
        let mut pdu = Vec::with_capacity(4 + body_len);
        pdu.push(SNDC_WAVE2);
        pdu.push(0);
        pdu.extend_from_slice(&(body_len as u16).to_le_bytes());
        pdu.extend_from_slice(&ts.to_le_bytes());
        pdu.extend_from_slice(&fmt_no.to_le_bytes());
        pdu.push(block_no);
        pdu.extend_from_slice(&[0u8; 3]);
        pdu.extend_from_slice(&12345u32.to_le_bytes()); // dwAudioTimeStamp
        pdu.extend_from_slice(pcm);
        pdu
    }

    #[test]
    fn formats_negotiation_filters_to_pcm_and_sends_quality_mode() {
        let sink = MockAudioSink::new();
        let mut st = RdpsndState::new(Arc::clone(&sink) as Arc<dyn AudioSink>);

        // Mix of non-PCM (ALAW, ADPCM with extra bytes, 8-bit PCM, 96kHz PCM, bad block align)
        // and two valid 16-bit PCM formats.
        let fmts = vec![
            encode_audio_format(6, 2, 22050, 44100, 2, 8, &[]), // ALAW -> reject
            encode_audio_format(1, 2, 44100, 176_400, 4, 16, &[]), // valid PCM stereo 44.1kHz (idx 1)
            encode_audio_format(2, 2, 22050, 22311, 1024, 4, &[0xAA; 8]), // ADPCM -> reject
            encode_audio_format(1, 2, 96000, 384_000, 4, 16, &[]), // 96kHz > 48kHz -> reject
            encode_audio_format(1, 1, 44100, 44100, 1, 8, &[]),    // 8-bit -> reject
            encode_audio_format(1, 1, 48000, 96_000, 4, 16, &[]),  // bad blockAlign -> reject
            encode_audio_format(1, 1, 16000, 32_000, 2, 16, &[]),  // valid PCM mono 16kHz (idx 6)
        ];
        let server_pdu = build_server_formats(6, &fmts);
        let reply_chunks = st.on_svc_pdu(&wrap_svc(&server_pdu));
        let replies = unwrap_all_pdus(&reply_chunks);

        // Expect Client SNDC_FORMATS + SNDC_QUALITYMODE (since server version >= 6).
        assert_eq!(replies.len(), 2);
        let cfmt = &replies[0];
        assert_eq!(cfmt[0], SNDC_FORMATS);
        let dw_flags = u32::from_le_bytes(cfmt[4..8].try_into().unwrap());
        assert_eq!(dw_flags, TSSNDCAPS_ALIVE | TSSNDCAPS_VOLUME);
        let udp_port = u16::from_be_bytes([cfmt[16], cfmt[17]]);
        assert_eq!(udp_port, 0);
        let n_fmts = u16::from_le_bytes([cfmt[18], cfmt[19]]);
        assert_eq!(n_fmts, 2);
        let c_ver = u16::from_le_bytes([cfmt[21], cfmt[22]]);
        assert_eq!(c_ver, 6);

        assert_eq!(
            st.negotiated_formats(),
            &[
                (
                    1,
                    PcmFormat {
                        sample_rate: 44_100,
                        channels: 2,
                        bits_per_sample: 16
                    }
                ),
                (
                    6,
                    PcmFormat {
                        sample_rate: 16_000,
                        channels: 1,
                        bits_per_sample: 16
                    }
                ),
            ]
        );

        let qual = &replies[1];
        assert_eq!(qual[0], SNDC_QUALITYMODE);
        assert_eq!(u16::from_le_bytes([qual[4], qual[5]]), HIGH_QUALITY);

        // Server version 5 must NOT get SNDC_QUALITYMODE.
        let reply_v5 = unwrap_all_pdus(&st.on_svc_pdu(&wrap_svc(&build_server_formats(5, &fmts))));
        assert_eq!(reply_v5.len(), 1);
        assert_eq!(reply_v5[0][0], SNDC_FORMATS);
    }

    #[test]
    fn training_confirm_echoes_timestamp_and_pack_size() {
        let sink = MockAudioSink::new();
        let mut st = RdpsndState::new(sink);

        // Training with wPackSize = 0
        let pdu0 = [SNDC_TRAINING, 0, 4, 0, 0x34, 0x12, 0x00, 0x00];
        let replies0 = unwrap_all_pdus(&st.on_svc_pdu(&wrap_svc(&pdu0)));
        assert_eq!(replies0.len(), 1);
        assert_eq!(replies0[0], [SNDC_TRAINING, 0, 4, 0, 0x34, 0x12, 0, 0]);

        // Training with wPackSize = 1024 + padding data
        let mut pdu1 = vec![SNDC_TRAINING, 0, 0x08, 0x00, 0xDA, 0x89, 0x00, 0x04];
        pdu1.extend_from_slice(&[0x55; 4]);
        let replies1 = unwrap_all_pdus(&st.on_svc_pdu(&wrap_svc(&pdu1)));
        assert_eq!(replies1.len(), 1);
        assert_eq!(
            replies1[0],
            [SNDC_TRAINING, 0, 4, 0, 0xDA, 0x89, 0x00, 0x04]
        );
    }

    #[test]
    fn wave2_and_legacy_waveinfo_wave_and_orphan_wave_data() {
        let sink = MockAudioSink::new();
        let mut st = RdpsndState::new(Arc::clone(&sink) as Arc<dyn AudioSink>);

        // Standalone Wave Data PDU without preceding WaveInfo must be discarded cleanly.
        let orphan_wave = [0, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8];
        assert!(st.on_svc_pdu(&wrap_svc(&orphan_wave)).is_empty());

        let fmts = vec![encode_audio_format(1, 2, 44100, 176_400, 4, 16, &[])];
        let _ = st.on_svc_pdu(&wrap_svc(&build_server_formats(6, &fmts)));

        // SNDC_WAVE2 with 8 bytes (2 stereo frames)
        let pcm2 = [1u8, 2, 3, 4, 5, 6, 7, 8];
        let t0 = Instant::now();
        let cfm2 =
            unwrap_all_pdus(&st.on_svc_pdu_at(&wrap_svc(&build_wave2(0x1000, 0, 7, &pcm2)), t0));
        assert_eq!(cfm2.len(), 1);
        assert_eq!(cfm2[0][0], SNDC_WAVECONFIRM);
        assert_eq!(u16::from_le_bytes([cfm2[0][4], cfm2[0][5]]), 0x1000);
        assert_eq!(cfm2[0][6], 7);

        // Legacy SNDC_WAVE (first 4 bytes) followed 15 ms later by Wave Data PDU (4 padding + 4 bytes)
        let wave_info = [
            SNDC_WAVE, 0, 16, 0, // BodySize = 12 + 4 tail bytes = 16
            0x20, 0x00, // wTimeStamp = 0x0020
            0x00, 0x00, // wFormatNo = 0
            9,    // cBlockNo = 9
            0, 0, 0, // bPad
            10, 11, 12, 13, // first 4 PCM bytes
        ];
        assert!(st.on_svc_pdu_at(&wrap_svc(&wave_info), t0).is_empty());

        let wave_data = [0, 0, 0, 0, 14, 15, 16, 17];
        let t1 = t0 + Duration::from_millis(15);
        let cfm1 = unwrap_all_pdus(&st.on_svc_pdu_at(&wrap_svc(&wave_data), t1));
        assert_eq!(cfm1.len(), 1);
        assert_eq!(cfm1[0][0], SNDC_WAVECONFIRM);
        assert_eq!(u16::from_le_bytes([cfm1[0][4], cfm1[0][5]]), 0x0020 + 15);
        assert_eq!(cfm1[0][6], 9);

        let guard = sink.state.lock().unwrap();
        assert_eq!(guard.opened.len(), 1);
        assert_eq!(guard.pushed.len(), 2);
        assert_eq!(guard.pushed[0], pcm2);
        assert_eq!(guard.pushed[1], [10, 11, 12, 13, 14, 15, 16, 17]);
    }

    #[test]
    fn volume_software_scaling_and_mute_still_confirms() {
        let sink = MockAudioSink::new();
        let mut st = RdpsndState::new(Arc::clone(&sink) as Arc<dyn AudioSink>);
        let fmts = vec![encode_audio_format(1, 2, 44100, 176_400, 4, 16, &[])];
        let _ = st.on_svc_pdu(&wrap_svc(&build_server_formats(6, &fmts)));

        // Set left = ~50% (0x8000), right = 0% (0x0000)
        let vol_pdu = [SNDC_SETVOLUME, 0, 4, 0, 0x00, 0x80, 0x00, 0x00];
        assert!(st.on_svc_pdu(&wrap_svc(&vol_pdu)).is_empty());
        assert_eq!(st.volume(), (0x8000, 0x0000));

        let mut pcm = Vec::new();
        pcm.extend_from_slice(&10_000i16.to_le_bytes()); // left
        pcm.extend_from_slice(&(-10_000i16).to_le_bytes()); // right
        let _ = st.on_svc_pdu(&wrap_svc(&build_wave2(1, 0, 1, &pcm)));
        {
            let guard = sink.state.lock().unwrap();
            assert_eq!(guard.pushed.len(), 1);
            let l = i16::from_le_bytes([guard.pushed[0][0], guard.pushed[0][1]]);
            let r = i16::from_le_bytes([guard.pushed[0][2], guard.pushed[0][3]]);
            assert!((l - 5000).abs() <= 1, "expected ~5000, got {l}");
            assert_eq!(r, 0);
        }

        // Mute: nothing pushed to sink, yet wave block is still confirmed!
        st.set_muted(true);
        let cfm = unwrap_all_pdus(&st.on_svc_pdu(&wrap_svc(&build_wave2(2, 0, 2, &pcm))));
        assert_eq!(cfm.len(), 1);
        assert_eq!(cfm[0][0], SNDC_WAVECONFIRM);
        assert_eq!(cfm[0][6], 2);
        assert_eq!(sink.state.lock().unwrap().pushed.len(), 1);
    }

    #[test]
    fn overflow_drop_still_confirms_every_wave_block() {
        // Sink accepts at most 4 bytes (simulating a full 500 ms ring buffer dropping overflow).
        let sink = MockAudioSink::with_cap(4);
        let mut st = RdpsndState::new(Arc::clone(&sink) as Arc<dyn AudioSink>);
        let fmts = vec![encode_audio_format(1, 2, 44100, 176_400, 4, 16, &[])];
        let _ = st.on_svc_pdu(&wrap_svc(&build_server_formats(6, &fmts)));

        let big_pcm = vec![0x11u8; 4096];
        for blk in 0u8..10 {
            let chunks = chunk_svc_pdu(&build_wave2(u16::from(blk) * 20, 0, blk, &big_pcm), 0);
            let mut reply = Vec::new();
            for c in chunks {
                reply.extend(st.on_svc_pdu(&c));
            }
            let pdus = unwrap_all_pdus(&reply);
            assert_eq!(pdus.len(), 1);
            assert_eq!(pdus[0][0], SNDC_WAVECONFIRM);
            assert_eq!(pdus[0][6], blk);
        }
    }

    #[test]
    fn format_changes_rate_limited_to_4_per_second_and_renegotiation_resets_indices() {
        let sink = MockAudioSink::new();
        let mut st = RdpsndState::new(Arc::clone(&sink) as Arc<dyn AudioSink>);
        let fmts = vec![
            encode_audio_format(1, 2, 44100, 176_400, 4, 16, &[]),
            encode_audio_format(1, 1, 22050, 44_100, 2, 16, &[]),
        ];
        let _ = st.on_svc_pdu(&wrap_svc(&build_server_formats(6, &fmts)));

        let t0 = Instant::now();
        // Rapidly alternate formats 8 times within 100 ms: at most 4 AudioSink::open calls!
        for i in 0..8u8 {
            let fmt_no = u16::from(i % 2);
            let cfm = unwrap_all_pdus(&st.on_svc_pdu_at(
                &wrap_svc(&build_wave2(u16::from(i), fmt_no, i, &[1, 2, 3, 4])),
                t0 + Duration::from_millis(u64::from(i) * 10),
            ));
            assert_eq!(cfm.len(), 1);
            assert_eq!(cfm[0][0], SNDC_WAVECONFIRM);
            assert_eq!(cfm[0][6], i);
        }
        assert_eq!(sink.state.lock().unwrap().opened.len(), 4);

        // After 1 second elapses, format switching is permitted again.
        let t_later = t0 + Duration::from_millis(1200);
        let _ = st.on_svc_pdu_at(&wrap_svc(&build_wave2(99, 0, 99, &[1, 2, 3, 4])), t_later);
        assert_eq!(sink.state.lock().unwrap().opened.len(), 5);

        // Renegotiation clears stale format indices & pending WaveInfo!
        let wave_info = [
            SNDC_WAVE, 0, 16, 0, 0x01, 0x00, 0x01, 0x00, 5, 0, 0, 0, 1, 2, 3, 4,
        ];
        let _ = st.on_svc_pdu_at(&wrap_svc(&wave_info), t_later);
        // Renegotiate with only ONE format (16 kHz mono): old index 1 must no longer exist,
        // and the previously open 44.1 kHz stereo sink must be closed immediately!
        let new_fmts = vec![encode_audio_format(1, 1, 16000, 32_000, 2, 16, &[])];
        let _ = st.on_svc_pdu_at(&wrap_svc(&build_server_formats(6, &new_fmts)), t_later);
        assert_eq!(st.negotiated_formats().len(), 1);
        assert_eq!(sink.state.lock().unwrap().closed_count, 1);

        // Wave for stale index 1 must not open sink, yet still confirm.
        let pushed_before = sink.state.lock().unwrap().pushed.len();
        let cfm_stale = unwrap_all_pdus(&st.on_svc_pdu_at(
            &wrap_svc(&build_wave2(100, 1, 100, &[1, 2, 3, 4])),
            t_later + Duration::from_millis(10),
        ));
        assert_eq!(cfm_stale.len(), 1);
        assert_eq!(cfm_stale[0][6], 100);
        assert_eq!(sink.state.lock().unwrap().pushed.len(), pushed_before);

        // SNDC_CLOSE closes sink; Drop also closes sink.
        let _ = st.on_svc_pdu(&wrap_svc(&[SNDC_CLOSE, 0, 0, 0]));
        assert_eq!(sink.state.lock().unwrap().closed_count, 2);
        drop(st);
        assert_eq!(sink.state.lock().unwrap().closed_count, 3);
    }

    #[test]
    fn failing_sink_open_is_not_retried_until_explicit_unmute_or_renegotiation() {
        struct ToggleFailSink {
            fail_open: Mutex<bool>,
            open_calls: Mutex<usize>,
            pushed: Mutex<usize>,
        }
        impl AudioSink for ToggleFailSink {
            fn open(&self, _format: PcmFormat) -> Result<(), String> {
                *self.open_calls.lock().unwrap() += 1;
                if *self.fail_open.lock().unwrap() {
                    Err("no audio device".into())
                } else {
                    Ok(())
                }
            }
            fn push(&self, pcm: &[u8]) -> usize {
                *self.pushed.lock().unwrap() += 1;
                pcm.len()
            }
            fn close(&self) {}
        }

        let sink = Arc::new(ToggleFailSink {
            fail_open: Mutex::new(true),
            open_calls: Mutex::new(0),
            pushed: Mutex::new(0),
        });
        let mut st = RdpsndState::new(Arc::clone(&sink) as Arc<dyn AudioSink>);
        let fmts = vec![encode_audio_format(1, 2, 44100, 176_400, 4, 16, &[])];
        let t0 = Instant::now();
        let _ = st.on_svc_pdu_at(&wrap_svc(&build_server_formats(6, &fmts)), t0);

        // Three incoming wave blocks: open() must be called ONCE, never retried, yet EVERY
        // wave block must still be confirmed!
        for blk in 0u8..3 {
            let cfm = unwrap_all_pdus(&st.on_svc_pdu_at(
                &wrap_svc(&build_wave2(u16::from(blk) * 10, 0, blk, &[1, 2, 3, 4])),
                t0 + Duration::from_millis(u64::from(blk) * 10),
            ));
            assert_eq!(cfm.len(), 1);
            assert_eq!(cfm[0][0], SNDC_WAVECONFIRM);
            assert_eq!(cfm[0][6], blk);
        }
        assert_eq!(*sink.open_calls.lock().unwrap(), 1);
        assert_eq!(*sink.pushed.lock().unwrap(), 0);

        // Redundant set_muted(false) while already unmuted does NOT clear sink_failed.
        st.set_muted(false);
        let cfm3 = unwrap_all_pdus(&st.on_svc_pdu_at(
            &wrap_svc(&build_wave2(30, 0, 3, &[1, 2, 3, 4])),
            t0 + Duration::from_millis(30),
        ));
        assert_eq!(cfm3[0][6], 3);
        assert_eq!(*sink.open_calls.lock().unwrap(), 1);

        // Explicit mute -> unmute allows ONE retry.
        st.set_muted(true);
        st.set_muted(false);
        let _ = st.on_svc_pdu_at(
            &wrap_svc(&build_wave2(40, 0, 4, &[1, 2, 3, 4])),
            t0 + Duration::from_millis(40),
        );
        let _ = st.on_svc_pdu_at(
            &wrap_svc(&build_wave2(50, 0, 5, &[1, 2, 3, 4])),
            t0 + Duration::from_millis(50),
        );
        assert_eq!(*sink.open_calls.lock().unwrap(), 2);
        assert_eq!(*sink.pushed.lock().unwrap(), 0);

        // When device becomes available and SNDC_FORMATS renegotiates, playback recovers.
        *sink.fail_open.lock().unwrap() = false;
        let _ = st.on_svc_pdu_at(
            &wrap_svc(&build_server_formats(6, &fmts)),
            t0 + Duration::from_millis(60),
        );
        let cfm6 = unwrap_all_pdus(&st.on_svc_pdu_at(
            &wrap_svc(&build_wave2(60, 0, 6, &[1, 2, 3, 4])),
            t0 + Duration::from_millis(70),
        ));
        assert_eq!(cfm6[0][6], 6);
        assert_eq!(*sink.open_calls.lock().unwrap(), 3);
        assert_eq!(*sink.pushed.lock().unwrap(), 1);
    }

    #[test]
    fn mute_and_incompatible_or_empty_renegotiation_close_sink_immediately() {
        let sink = MockAudioSink::new();
        let mut st = RdpsndState::new(Arc::clone(&sink) as Arc<dyn AudioSink>);
        let fmt_44k = vec![encode_audio_format(1, 2, 44100, 176_400, 4, 16, &[])];
        let t0 = Instant::now();
        let _ = st.on_svc_pdu_at(&wrap_svc(&build_server_formats(6, &fmt_44k)), t0);
        let _ = st.on_svc_pdu_at(&wrap_svc(&build_wave2(1, 0, 1, &[1, 2, 3, 4])), t0);
        assert_eq!(sink.state.lock().unwrap().opened.len(), 1);
        assert_eq!(sink.state.lock().unwrap().closed_count, 0);

        // Muting must close the sink immediately (draining buffered audio).
        st.set_muted(true);
        assert_eq!(sink.state.lock().unwrap().closed_count, 1);

        // Unmuting and receiving a wave reopens the sink.
        st.set_muted(false);
        let _ = st.on_svc_pdu_at(
            &wrap_svc(&build_wave2(2, 0, 2, &[1, 2, 3, 4])),
            t0 + Duration::from_millis(10),
        );
        assert_eq!(sink.state.lock().unwrap().opened.len(), 2);

        // Renegotiating to an incompatible format must close the open sink immediately.
        let fmt_16k = vec![encode_audio_format(1, 1, 16000, 32_000, 2, 16, &[])];
        let _ = st.on_svc_pdu_at(
            &wrap_svc(&build_server_formats(6, &fmt_16k)),
            t0 + Duration::from_millis(20),
        );
        assert_eq!(sink.state.lock().unwrap().closed_count, 2);

        // Reopen with 16 kHz mono, then renegotiate with an empty format list -> must close immediately.
        let _ = st.on_svc_pdu_at(
            &wrap_svc(&build_wave2(3, 0, 3, &[1, 2, 3, 4])),
            t0 + Duration::from_millis(30),
        );
        assert_eq!(sink.state.lock().unwrap().opened.len(), 3);
        let _ = st.on_svc_pdu_at(
            &wrap_svc(&build_server_formats(6, &[])),
            t0 + Duration::from_millis(40),
        );
        assert_eq!(sink.state.lock().unwrap().closed_count, 3);
    }

    #[test]
    fn silent_rdpdr_stub_completes_handshake_with_zero_devices() {
        let mut stub = SilentRdpdrStub::new();

        // 1. Server Announce (v1.12, clientId = 0x12345678)
        let mut announce = Vec::new();
        announce.extend_from_slice(&RDPDR_CTYP_CORE.to_le_bytes());
        announce.extend_from_slice(&PAKID_CORE_SERVER_ANNOUNCE.to_le_bytes());
        announce.extend_from_slice(&1u16.to_le_bytes());
        announce.extend_from_slice(&12u16.to_le_bytes());
        announce.extend_from_slice(&0x1234_5678u32.to_le_bytes());

        let r1 = unwrap_all_pdus(&stub.on_svc_pdu(&wrap_svc(&announce)));
        assert_eq!(r1.len(), 2);
        // Reply 1: Client Announce Reply (0x4343) echoing clientId
        assert_eq!(u16::from_le_bytes([r1[0][0], r1[0][1]]), RDPDR_CTYP_CORE);
        assert_eq!(
            u16::from_le_bytes([r1[0][2], r1[0][3]]),
            PAKID_CORE_CLIENTID_CONFIRM
        );
        assert_eq!(
            u32::from_le_bytes(r1[0][8..12].try_into().unwrap()),
            0x1234_5678
        );
        // Reply 2: Client Name (0x434E) "NekoTerm" UTF-16LE NUL-terminated
        assert_eq!(
            u16::from_le_bytes([r1[1][2], r1[1][3]]),
            PAKID_CORE_CLIENT_NAME
        );
        assert_eq!(u32::from_le_bytes(r1[1][4..8].try_into().unwrap()), 1); // UnicodeFlag
        let name_len = u32::from_le_bytes(r1[1][12..16].try_into().unwrap()) as usize;
        assert_eq!(name_len, 18);
        let expected_name: Vec<u8> = "NekoTerm\0"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(&r1[1][16..16 + name_len], expected_name.as_slice());

        // 2. Server Core Capability Request (0x5350) -> General cap v1.2, 0 extra caps
        let mut srv_cap = Vec::new();
        srv_cap.extend_from_slice(&RDPDR_CTYP_CORE.to_le_bytes());
        srv_cap.extend_from_slice(&PAKID_CORE_SERVER_CAPABILITY.to_le_bytes());
        srv_cap.extend_from_slice(&0u16.to_le_bytes());
        srv_cap.extend_from_slice(&0u16.to_le_bytes());
        let r2 = unwrap_all_pdus(&stub.on_svc_pdu(&wrap_svc(&srv_cap)));
        assert_eq!(r2.len(), 1);
        assert_eq!(
            u16::from_le_bytes([r2[0][2], r2[0][3]]),
            PAKID_CORE_CLIENT_CAPABILITY
        );
        assert_eq!(u16::from_le_bytes([r2[0][4], r2[0][5]]), 1); // only General cap
        assert_eq!(u16::from_le_bytes([r2[0][8], r2[0][9]]), CAP_GENERAL_TYPE);
        assert_eq!(u16::from_le_bytes([r2[0][10], r2[0][11]]), 44);
        assert_eq!(
            u32::from_le_bytes(r2[0][12..16].try_into().unwrap()),
            GENERAL_CAPABILITY_VERSION_02
        );
        assert_eq!(u16::from_le_bytes([r2[0][24], r2[0][25]]), 1);
        assert_eq!(u16::from_le_bytes([r2[0][26], r2[0][27]]), 2);

        // 3. Server Client ID Confirm (0x4343) -> no devices announced
        let mut cid_cfm = Vec::new();
        cid_cfm.extend_from_slice(&RDPDR_CTYP_CORE.to_le_bytes());
        cid_cfm.extend_from_slice(&PAKID_CORE_CLIENTID_CONFIRM.to_le_bytes());
        cid_cfm.extend_from_slice(&1u16.to_le_bytes());
        cid_cfm.extend_from_slice(&2u16.to_le_bytes());
        cid_cfm.extend_from_slice(&0x1234_5678u32.to_le_bytes());
        assert!(stub.on_svc_pdu(&wrap_svc(&cid_cfm)).is_empty());

        // 4. Server User Logged On (0x554C) -> empty DR_DEVICELIST_ANNOUNCE (0 devices)
        let mut logged_on = Vec::new();
        logged_on.extend_from_slice(&RDPDR_CTYP_CORE.to_le_bytes());
        logged_on.extend_from_slice(&PAKID_CORE_USER_LOGGEDON.to_le_bytes());
        let r4 = unwrap_all_pdus(&stub.on_svc_pdu(&wrap_svc(&logged_on)));
        assert_eq!(r4.len(), 1);
        assert_eq!(
            u16::from_le_bytes([r4[0][2], r4[0][3]]),
            PAKID_CORE_DEVICELIST_ANNOUNCE
        );
        assert_eq!(u32::from_le_bytes(r4[0][4..8].try_into().unwrap()), 0);
    }
}
