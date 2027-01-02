//! Pure-Rust RDP Clipboard Virtual Channel (`CLIPRDR`, MS-RDPECLIP) over a Static Virtual
//! Channel (`cliprdr\0`).
//!
//! Safety properties:
//! - Text formats (`CF_UNICODETEXT = 13`, fallback `CF_TEXT = 1`) are sanitized via
//!   [`sanitize_clipboard`].
//! - Image formats (`"PNG"`, fallback `CF_DIB = 8`) are opt-in (`images_enabled`), NEVER
//!   auto-fetched on format announcement, strictly parsed/re-encoded to clean PNG before
//!   leaving the engine, and bounded to 4096x4096 / 8,388,608 pixels / 32 MiB wire payload.
//! - Strictly bounded SVC reassembly (`MAX_CLIPRDR_PDU = 2 * MAX_CLIPBOARD_BYTES + 64` for text
//!   and unsolicited PDUs; raised to `MAX_CLIPRDR_IMAGE_PDU` solely while a user-requested image
//!   response is in flight, and immediately reset on completion, failure, or supersession).
//! - Tracks `CB_FORMAT_LIST_RESPONSE` (`local_list_accepted`) so server `CB_FORMAT_DATA_REQUEST`
//!   before acceptance or after `CB_RESPONSE_FAIL` is answered with `CB_RESPONSE_FAIL`.
//! - Enforces `view_only`: ignores outbound clipboard changes and answers `CB_RESPONSE_FAIL`
//!   to any server `CB_FORMAT_DATA_REQUEST`.

use crate::remote_desktop::{MAX_CLIPBOARD_BYTES, sanitize_clipboard};
use std::io::Cursor;
use std::sync::Arc;

/// Static Virtual Channel name registered in `CS_NET`.
pub const CLIPRDR_CHANNEL_NAME: [u8; 8] = *b"cliprdr\0";
/// `CS_NET` channel options (`INITIALIZED | ENCRYPT_RDP | SHOW_PROTOCOL`, uncompressed).
pub const CLIPRDR_CHANNEL_OPTIONS: u32 = 0xC020_0000;

/// Maximum payload bytes per Static Virtual Channel chunk (`CHANNEL_CHUNK_LENGTH`).
pub const SVC_CHUNK_SIZE: usize = 1600;
/// `CHANNEL_PDU_HEADER` flags.
pub const CHANNEL_FLAG_FIRST: u32 = 0x0000_0001;
pub const CHANNEL_FLAG_LAST: u32 = 0x0000_0002;
pub const CHANNEL_FLAG_SHOW_PROTOCOL: u32 = 0x0000_0010;
pub const CHANNEL_FLAG_COMPRESSED: u32 = 0x0020_0000;

/// Maximum reassembled CLIPRDR PDU size for text / unsolicited PDUs (`2 * MAX_CLIPBOARD_BYTES + 64`).
pub const MAX_CLIPRDR_PDU: usize = 2 * MAX_CLIPBOARD_BYTES + 64;
/// Maximum reassembled CLIPRDR PDU size while a user-requested image response is in flight (32 MiB + 64).
pub const MAX_CLIPRDR_IMAGE_PDU: usize = 32 * 1024 * 1024 + 64;

/// Maximum clipboard image dimension on either axis (pixels).
pub const MAX_IMAGE_DIM: u32 = 4096;
/// Maximum clipboard image pixel count (`width * height`, 8.4 Mpx).
pub const MAX_IMAGE_PIXELS: u64 = 8_388_608;
/// Maximum decoder heap allocation for PNG sanitization (64 MiB).
const MAX_IMAGE_DECODE_ALLOC: u64 = 64 * 1024 * 1024;
/// Maximum number of format entries parsed from a single `CB_FORMAT_LIST`.
const MAX_FORMAT_LIST_ENTRIES: usize = 512;

// MS-RDPECLIP message types
const CB_MONITOR_READY: u16 = 0x0001;
const CB_FORMAT_LIST: u16 = 0x0002;
const CB_FORMAT_LIST_RESPONSE: u16 = 0x0003;
const CB_FORMAT_DATA_REQUEST: u16 = 0x0004;
const CB_FORMAT_DATA_RESPONSE: u16 = 0x0005;
const CB_CLIP_CAPS: u16 = 0x0007;

// MS-RDPECLIP message flags
const CB_RESPONSE_OK: u16 = 0x0001;
const CB_RESPONSE_FAIL: u16 = 0x0002;
const CB_ASCII_NAMES: u16 = 0x0004;

// MS-RDPECLIP capabilities
const CB_CAPSTYPE_GENERAL: u16 = 0x0001;
const CB_CAPS_VERSION_2: u32 = 0x0000_0002;
const CB_USE_LONG_FORMAT_NAMES: u32 = 0x0000_0002;

// Standard Windows clipboard formats & client-registered PNG ID
const CF_TEXT: u32 = 1;
/// Standard Windows `CF_DIB` clipboard format ID.
pub const CF_DIB: u32 = 8;
const CF_UNICODETEXT: u32 = 13;
/// Client-registered clipboard format ID advertised with long name `"PNG"`.
pub const CLIENT_FMT_PNG: u32 = 0xC001;

// Windows BITMAPINFOHEADER compression types
const BI_RGB: u32 = 0;
const BI_BITFIELDS: u32 = 3;
const BI_JPEG: u32 = 4;
const BI_PNG: u32 = 5;

/// Split a virtual channel PDU into 1600-byte `CHANNEL_PDU_HEADER` chunks.
pub fn chunk_svc_pdu(payload: &[u8], extra_flags: u32) -> Vec<Vec<u8>> {
    let total_len = payload.len() as u32;
    if payload.is_empty() {
        let mut chunk = Vec::with_capacity(8);
        chunk.extend_from_slice(&0u32.to_le_bytes());
        chunk.extend_from_slice(
            &(CHANNEL_FLAG_FIRST | CHANNEL_FLAG_LAST | extra_flags).to_le_bytes(),
        );
        return vec![chunk];
    }
    let chunk_count = payload.len().div_ceil(SVC_CHUNK_SIZE);
    let mut out = Vec::with_capacity(chunk_count);
    for (idx, slice) in payload.chunks(SVC_CHUNK_SIZE).enumerate() {
        let mut flags = extra_flags;
        if idx == 0 {
            flags |= CHANNEL_FLAG_FIRST;
        }
        if idx + 1 == chunk_count {
            flags |= CHANNEL_FLAG_LAST;
        }
        let mut chunk = Vec::with_capacity(8 + slice.len());
        chunk.extend_from_slice(&total_len.to_le_bytes());
        chunk.extend_from_slice(&flags.to_le_bytes());
        chunk.extend_from_slice(slice);
        out.push(chunk);
    }
    out
}

/// Outcome of feeding one Static Virtual Channel chunk to [`SvcReassembler`].
#[derive(Debug, PartialEq, Eq)]
pub enum SvcChunkStatus {
    /// Chunk accepted (or trailing chunk of an already-discarded sequence drained); waiting for
    /// `CHANNEL_FLAG_LAST`.
    Pending,
    /// Complete reassembled PDU ready for dispatch.
    Complete(Vec<u8>),
    /// Sequence was rejected (oversized, compressed, malformed, or overflowed its limit).
    Discarded,
}

/// Bounded Static Virtual Channel reassembler shared by `cliprdr`, `drdynvc`, `rdpsnd`, and `rdpdr`.
#[derive(Debug)]
pub struct SvcReassembler {
    max_len: usize,
    buf: Vec<u8>,
    expected_len: usize,
    active: bool,
    discarding: bool,
}

impl SvcReassembler {
    pub fn new(max_len: usize) -> Self {
        Self {
            max_len,
            buf: Vec::new(),
            expected_len: 0,
            active: false,
            discarding: false,
        }
    }

    pub fn max_len(&self) -> usize {
        self.max_len
    }

    /// Update the maximum reassembled PDU size. If lowered below an in-progress buffer, the
    /// oversized partial buffer is discarded immediately.
    pub fn set_max_len(&mut self, max_len: usize) {
        self.max_len = max_len;
        if self.active && (self.buf.len() > max_len || self.expected_len > max_len) {
            self.buf.clear();
            self.buf.shrink_to_fit();
            self.expected_len = 0;
            self.active = false;
            self.discarding = true;
        }
    }

    /// Feed one MCS SendDataIndication SVC payload (`CHANNEL_PDU_HEADER` + chunk bytes) and
    /// report whether a PDU completed, is still pending, or was discarded.
    pub fn push_chunk_status(&mut self, svc_pdu: &[u8]) -> SvcChunkStatus {
        if svc_pdu.len() < 8 {
            return SvcChunkStatus::Discarded;
        }
        let total_len =
            u32::from_le_bytes([svc_pdu[0], svc_pdu[1], svc_pdu[2], svc_pdu[3]]) as usize;
        let flags = u32::from_le_bytes([svc_pdu[4], svc_pdu[5], svc_pdu[6], svc_pdu[7]]);
        let data = &svc_pdu[8..];

        let is_first = (flags & CHANNEL_FLAG_FIRST) != 0;
        let is_last = (flags & CHANNEL_FLAG_LAST) != 0;

        // MPPC virtual-channel compression is not requested or supported; discard compressed PDUs.
        if (flags & CHANNEL_FLAG_COMPRESSED) != 0 {
            self.buf.clear();
            self.buf.shrink_to_fit();
            self.expected_len = 0;
            self.active = false;
            self.discarding = !is_last;
            return SvcChunkStatus::Discarded;
        }

        if is_first {
            self.buf.clear();
            if total_len > self.max_len || data.len() > self.max_len || data.len() > total_len {
                self.buf.shrink_to_fit();
                self.expected_len = 0;
                self.active = false;
                self.discarding = !is_last;
                return SvcChunkStatus::Discarded;
            }
            self.expected_len = total_len;
            self.discarding = false;
            if is_last {
                self.active = false;
                return SvcChunkStatus::Complete(data.to_vec());
            }
            self.buf.reserve(total_len.min(self.max_len));
            self.buf.extend_from_slice(data);
            self.active = true;
            return SvcChunkStatus::Pending;
        }

        if self.discarding {
            if is_last {
                self.discarding = false;
            }
            return SvcChunkStatus::Pending;
        }

        if !self.active {
            return SvcChunkStatus::Discarded;
        }

        let limit = self.expected_len.min(self.max_len);
        if self.buf.len().saturating_add(data.len()) > limit {
            self.buf.clear();
            self.buf.shrink_to_fit();
            self.expected_len = 0;
            self.active = false;
            self.discarding = !is_last;
            return SvcChunkStatus::Discarded;
        }
        self.buf.extend_from_slice(data);

        if is_last {
            self.active = false;
            self.expected_len = 0;
            let done = std::mem::take(&mut self.buf);
            return SvcChunkStatus::Complete(done);
        }
        SvcChunkStatus::Pending
    }

    /// Feed one MCS SendDataIndication SVC payload (`CHANNEL_PDU_HEADER` + chunk bytes).
    /// Returns `Some(complete_pdu)` when a valid PDU completes, or `None` while buffering or
    /// when discarding an oversized/malformed sequence.
    pub fn push_chunk(&mut self, svc_pdu: &[u8]) -> Option<Vec<u8>> {
        match self.push_chunk_status(svc_pdu) {
            SvcChunkStatus::Complete(pdu) => Some(pdu),
            SvcChunkStatus::Pending | SvcChunkStatus::Discarded => None,
        }
    }
}

/// Actions produced by [`CliprdrState`] for the RDP session loop.
#[derive(Debug, Default)]
pub struct CliprdrActions {
    /// Outbound SVC chunks ready to wrap in MCS SendDataRequest on the `cliprdr` channel.
    pub outbound_chunks: Vec<Vec<u8>>,
    /// Sanitized clipboard text received from the server (if any).
    pub server_clipboard: Option<String>,
    /// True when the server announced an image format (`PNG` or `CF_DIB`) and images are enabled.
    pub server_image_offered: bool,
    /// True when a previously offered remote image is no longer available.
    pub server_image_cleared: bool,
    /// Re-encoded PNG bytes received from the server after an explicit `request_remote_image`.
    pub server_clipboard_image: Option<Arc<[u8]>>,
    /// True when a user-requested remote clipboard image fetch failed, was cancelled, or could
    /// not be started.
    pub server_image_failed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OfferedImageFormat {
    Png(u32),
    Dib(u32),
}

impl OfferedImageFormat {
    fn to_requested(self) -> RequestedFormat {
        match self {
            OfferedImageFormat::Png(id) => RequestedFormat::ImagePng(id),
            OfferedImageFormat::Dib(id) => RequestedFormat::ImageDib(id),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RequestedFormat {
    Text(u32),
    ImagePng(u32),
    ImageDib(u32),
}

impl RequestedFormat {
    fn format_id(self) -> u32 {
        match self {
            RequestedFormat::Text(id)
            | RequestedFormat::ImagePng(id)
            | RequestedFormat::ImageDib(id) => id,
        }
    }

    fn is_image(self) -> bool {
        matches!(
            self,
            RequestedFormat::ImagePng(_) | RequestedFormat::ImageDib(_)
        )
    }
}

/// Pure-Rust `MS-RDPECLIP` state machine.
#[derive(Debug)]
pub struct CliprdrState {
    reassembler: SvcReassembler,
    enabled: bool,
    images_enabled: bool,
    ready: bool,
    use_long_names: bool,
    local_list_accepted: bool,
    in_flight_format: Option<RequestedFormat>,
    pending_format: Option<RequestedFormat>,
    server_offered_image: Option<OfferedImageFormat>,
    local_text: Option<String>,
    local_image_png: Option<Vec<u8>>,
}

impl CliprdrState {
    pub fn new(enabled: bool) -> Self {
        Self::new_with_images(enabled, false)
    }

    pub fn new_with_images(enabled: bool, images_enabled: bool) -> Self {
        Self {
            reassembler: SvcReassembler::new(MAX_CLIPRDR_PDU),
            enabled,
            images_enabled,
            ready: false,
            use_long_names: false,
            local_list_accepted: false,
            in_flight_format: None,
            pending_format: None,
            server_offered_image: None,
            local_text: None,
            local_image_png: None,
        }
    }

    pub fn set_enabled(&mut self, enabled: bool) -> CliprdrActions {
        let mut actions = CliprdrActions::default();
        self.enabled = enabled;
        if !enabled {
            let had_offer = self.server_offered_image.take().is_some();
            let prev_in_flight = self.in_flight_format.take();
            let prev_pending = self.pending_format.take();
            let had_image_fetch = prev_in_flight.is_some_and(RequestedFormat::is_image)
                || prev_pending.is_some_and(RequestedFormat::is_image);
            self.local_text = None;
            self.local_image_png = None;
            self.local_list_accepted = false;
            self.reassembler.set_max_len(MAX_CLIPRDR_PDU);
            if had_offer {
                actions.server_image_cleared = true;
            }
            if had_image_fetch {
                actions.server_image_failed = true;
            }
        }
        actions
    }

    /// Reset transient image-fetch state across a server deactivation (`PDUTYPE_DEACTIVATEALLPDU`).
    pub fn on_deactivated(&mut self) -> CliprdrActions {
        let mut actions = CliprdrActions::default();
        self.reassembler.set_max_len(MAX_CLIPRDR_PDU);
        let had_in_flight_image = self.in_flight_format.is_some_and(RequestedFormat::is_image);
        let had_pending_image = self.pending_format.is_some_and(RequestedFormat::is_image);
        if had_in_flight_image {
            self.in_flight_format = None;
        }
        if had_pending_image {
            self.pending_format = None;
        }
        if had_in_flight_image || had_pending_image {
            actions.server_image_failed = true;
        }
        actions
    }

    /// Current reassembler PDU byte cap (exposed for testing).
    pub fn current_pdu_limit(&self) -> usize {
        self.reassembler.max_len()
    }

    fn encode_pdu(msg_type: u16, msg_flags: u16, data: &[u8]) -> Vec<u8> {
        let mut pdu = Vec::with_capacity(8 + data.len());
        pdu.extend_from_slice(&msg_type.to_le_bytes());
        pdu.extend_from_slice(&msg_flags.to_le_bytes());
        pdu.extend_from_slice(&(data.len() as u32).to_le_bytes());
        pdu.extend_from_slice(data);
        pdu
    }

    fn push_outbound(
        &self,
        actions: &mut CliprdrActions,
        msg_type: u16,
        msg_flags: u16,
        data: &[u8],
    ) {
        let pdu = Self::encode_pdu(msg_type, msg_flags, data);
        actions
            .outbound_chunks
            .extend(chunk_svc_pdu(&pdu, CHANNEL_FLAG_SHOW_PROTOCOL));
    }

    fn encode_caps(&self) -> Vec<u8> {
        // cCapabilitiesSets (2) + pad1 (2) + GeneralCapSet (12) = 16 bytes
        let general_flags = if self.use_long_names {
            CB_USE_LONG_FORMAT_NAMES
        } else {
            0
        };
        let mut body = Vec::with_capacity(16);
        body.extend_from_slice(&1u16.to_le_bytes()); // cCapabilitiesSets = 1
        body.extend_from_slice(&0u16.to_le_bytes()); // pad1
        body.extend_from_slice(&CB_CAPSTYPE_GENERAL.to_le_bytes());
        body.extend_from_slice(&12u16.to_le_bytes()); // lengthCapability = 12
        body.extend_from_slice(&CB_CAPS_VERSION_2.to_le_bytes());
        body.extend_from_slice(&general_flags.to_le_bytes());
        body
    }

    fn encode_text_format_list(&self) -> Vec<u8> {
        let mut body = Vec::new();
        for fmt in [CF_UNICODETEXT, CF_TEXT] {
            body.extend_from_slice(&fmt.to_le_bytes());
            if self.use_long_names {
                // Empty UTF-16LE NUL-terminated name (2 zero bytes)
                body.extend_from_slice(&[0u8; 2]);
            } else {
                // Short format name: 32 zero bytes
                body.extend_from_slice(&[0u8; 32]);
            }
        }
        body
    }

    fn encode_image_format_list(&self) -> Vec<u8> {
        let mut body = Vec::new();
        // 1. Named format "PNG" (CLIENT_FMT_PNG)
        body.extend_from_slice(&CLIENT_FMT_PNG.to_le_bytes());
        if self.use_long_names {
            for u in "PNG".encode_utf16() {
                body.extend_from_slice(&u.to_le_bytes());
            }
            body.extend_from_slice(&[0u8; 2]);
        } else {
            let mut short_name = [0u8; 32];
            for (i, u) in "PNG".encode_utf16().enumerate() {
                short_name[i * 2..i * 2 + 2].copy_from_slice(&u.to_le_bytes());
            }
            body.extend_from_slice(&short_name);
        }
        // 2. Standard CF_DIB (8)
        body.extend_from_slice(&CF_DIB.to_le_bytes());
        if self.use_long_names {
            body.extend_from_slice(&[0u8; 2]);
        } else {
            body.extend_from_slice(&[0u8; 32]);
        }
        body
    }

    fn parse_format_list(
        &self,
        data: &[u8],
        msg_flags: u16,
    ) -> (Option<u32>, Option<OfferedImageFormat>) {
        let mut has_unicode = false;
        let mut has_ansi = false;
        let mut png_id: Option<u32> = None;
        let mut has_dib = false;

        if self.use_long_names {
            let mut pos = 0usize;
            let mut count = 0usize;
            while pos + 6 <= data.len() && count < MAX_FORMAT_LIST_ENTRIES {
                count += 1;
                let fmt_id =
                    u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]);
                pos += 4;
                let name_start = pos;
                let mut found_nul = false;
                while pos + 2 <= data.len() {
                    let u = u16::from_le_bytes([data[pos], data[pos + 1]]);
                    pos += 2;
                    if u == 0 {
                        found_nul = true;
                        break;
                    }
                }
                if !found_nul {
                    break;
                }
                let name_bytes = &data[name_start..pos - 2];
                if fmt_id == CF_UNICODETEXT {
                    has_unicode = true;
                } else if fmt_id == CF_TEXT {
                    has_ansi = true;
                } else if fmt_id == CF_DIB {
                    has_dib = true;
                }
                if png_id.is_none() && utf16le_eq_ascii_ignore_case(name_bytes, b"PNG") {
                    png_id = Some(fmt_id);
                }
            }
        } else {
            let ascii = (msg_flags & CB_ASCII_NAMES) != 0;
            for entry in data
                .as_chunks::<36>()
                .0
                .iter()
                .take(MAX_FORMAT_LIST_ENTRIES)
            {
                let fmt_id = u32::from_le_bytes([entry[0], entry[1], entry[2], entry[3]]);
                let name_bytes = &entry[4..36];
                if fmt_id == CF_UNICODETEXT {
                    has_unicode = true;
                } else if fmt_id == CF_TEXT {
                    has_ansi = true;
                } else if fmt_id == CF_DIB {
                    has_dib = true;
                }
                if png_id.is_none() {
                    let is_png = if ascii {
                        let end = name_bytes
                            .iter()
                            .position(|&b| b == 0)
                            .unwrap_or(name_bytes.len());
                        name_bytes[..end].eq_ignore_ascii_case(b"PNG")
                    } else {
                        let mut end = name_bytes.len();
                        for (idx, pair) in name_bytes.as_chunks::<2>().0.iter().enumerate() {
                            if u16::from_le_bytes(*pair) == 0 {
                                end = idx * 2;
                                break;
                            }
                        }
                        utf16le_eq_ascii_ignore_case(&name_bytes[..end], b"PNG")
                    };
                    if is_png {
                        png_id = Some(fmt_id);
                    }
                }
            }
        }

        let preferred_text = if has_unicode {
            Some(CF_UNICODETEXT)
        } else if has_ansi {
            Some(CF_TEXT)
        } else {
            None
        };
        let preferred_image = if let Some(id) = png_id {
            Some(OfferedImageFormat::Png(id))
        } else if has_dib {
            Some(OfferedImageFormat::Dib(CF_DIB))
        } else {
            None
        };
        (preferred_text, preferred_image)
    }

    /// Process an incoming MCS payload on the `cliprdr` Static Virtual Channel.
    pub fn on_svc_pdu(&mut self, svc_pdu: &[u8], view_only: bool) -> CliprdrActions {
        let mut actions = CliprdrActions::default();
        let pdu = match self.reassembler.push_chunk_status(svc_pdu) {
            SvcChunkStatus::Pending => return actions,
            SvcChunkStatus::Complete(pdu) => pdu,
            SvcChunkStatus::Discarded => {
                let was_image = self
                    .in_flight_format
                    .take()
                    .is_some_and(RequestedFormat::is_image);
                self.reassembler.set_max_len(MAX_CLIPRDR_PDU);
                if was_image {
                    actions.server_image_failed = true;
                }
                if self.enabled {
                    if let Some(next_req) = self.pending_format.take() {
                        if next_req.is_image() {
                            actions.server_image_failed = true;
                        } else {
                            self.in_flight_format = Some(next_req);
                            self.push_outbound(
                                &mut actions,
                                CB_FORMAT_DATA_REQUEST,
                                0,
                                &next_req.format_id().to_le_bytes(),
                            );
                        }
                    }
                } else {
                    self.pending_format = None;
                }
                return actions;
            }
        };
        if pdu.len() < 8 {
            return actions;
        }
        let msg_type = u16::from_le_bytes([pdu[0], pdu[1]]);
        let msg_flags = u16::from_le_bytes([pdu[2], pdu[3]]);
        let data_len = u32::from_le_bytes([pdu[4], pdu[5], pdu[6], pdu[7]]) as usize;
        let data_end = 8usize.saturating_add(data_len).min(pdu.len());
        let data = &pdu[8..data_end];

        match msg_type {
            CB_CLIP_CAPS => {
                // Parse server generalFlags to see if CB_USE_LONG_FORMAT_NAMES is offered.
                if data.len() >= 16 {
                    let count = usize::from(u16::from_le_bytes([data[0], data[1]]));
                    let mut pos = 4usize;
                    for _ in 0..count.min(16) {
                        if pos + 4 > data.len() {
                            break;
                        }
                        let cap_type = u16::from_le_bytes([data[pos], data[pos + 1]]);
                        let cap_len =
                            usize::from(u16::from_le_bytes([data[pos + 2], data[pos + 3]]));
                        if cap_len < 4 || pos + cap_len > data.len() {
                            break;
                        }
                        if cap_type == CB_CAPSTYPE_GENERAL && cap_len >= 12 {
                            let flags = u32::from_le_bytes([
                                data[pos + 8],
                                data[pos + 9],
                                data[pos + 10],
                                data[pos + 11],
                            ]);
                            self.use_long_names = (flags & CB_USE_LONG_FORMAT_NAMES) != 0;
                        }
                        pos += cap_len;
                    }
                }
            }
            CB_MONITOR_READY => {
                let had_offer = self.server_offered_image.take().is_some();
                let prev_in_flight = self.in_flight_format.take();
                let prev_pending = self.pending_format.take();
                let had_image_fetch = prev_in_flight.is_some_and(RequestedFormat::is_image)
                    || prev_pending.is_some_and(RequestedFormat::is_image);
                // Reset any in-flight/pending format state across rdpclip.exe restarts / UAC.
                self.local_list_accepted = false;
                self.reassembler.set_max_len(MAX_CLIPRDR_PDU);
                if had_offer {
                    actions.server_image_cleared = true;
                }
                if had_image_fetch {
                    actions.server_image_failed = true;
                }
                let caps = self.encode_caps();
                self.push_outbound(&mut actions, CB_CLIP_CAPS, 0, &caps);
                // Complete initialization with an empty Format List.
                self.push_outbound(&mut actions, CB_FORMAT_LIST, 0, &[]);
                self.ready = true;
            }
            CB_FORMAT_LIST => {
                // Always acknowledge Format List per MS-RDPECLIP §3.1.5.2.1.
                self.push_outbound(&mut actions, CB_FORMAT_LIST_RESPONSE, CB_RESPONSE_OK, &[]);

                // A new remote format list supersedes any prior image offer / in-flight image
                // transfer: drop back to the strict 2 MiB cap immediately.
                self.reassembler.set_max_len(MAX_CLIPRDR_PDU);
                let had_offer = self.server_offered_image.is_some();
                let had_image_in_flight =
                    self.in_flight_format.is_some_and(RequestedFormat::is_image);
                let had_image_pending = self.pending_format.is_some_and(RequestedFormat::is_image);
                if had_image_in_flight {
                    self.in_flight_format = None;
                }
                if had_image_pending {
                    self.pending_format = None;
                }
                if had_image_in_flight || had_image_pending {
                    actions.server_image_failed = true;
                }

                let (preferred_text, preferred_image) = self.parse_format_list(data, msg_flags);
                if self.enabled && self.images_enabled {
                    self.server_offered_image = preferred_image;
                    if preferred_image.is_some() {
                        actions.server_image_offered = true;
                    } else if had_offer || had_image_in_flight || had_image_pending {
                        actions.server_image_cleared = true;
                    }
                } else {
                    self.server_offered_image = None;
                    if had_offer || had_image_in_flight || had_image_pending {
                        actions.server_image_cleared = true;
                    }
                }

                // Auto-fetch text only; NEVER auto-fetch images!
                if self.enabled
                    && let Some(fmt) = preferred_text
                {
                    let req = RequestedFormat::Text(fmt);
                    if self.in_flight_format.is_none() {
                        self.in_flight_format = Some(req);
                        self.push_outbound(
                            &mut actions,
                            CB_FORMAT_DATA_REQUEST,
                            0,
                            &fmt.to_le_bytes(),
                        );
                    } else {
                        // Coalesce into single pending request slot.
                        self.pending_format = Some(req);
                    }
                }
            }
            CB_FORMAT_DATA_RESPONSE => {
                // Immediately restore the strict 2 MiB cap as soon as any response completes or fails.
                self.reassembler.set_max_len(MAX_CLIPRDR_PDU);
                let requested = self.in_flight_format.take();
                if let Some(req) = requested {
                    if self.enabled
                        && (msg_flags & CB_RESPONSE_OK) != 0
                        && (msg_flags & CB_RESPONSE_FAIL) == 0
                    {
                        match req {
                            RequestedFormat::Text(CF_UNICODETEXT) => {
                                if let Some(raw) = decode_cf_unicodetext(data) {
                                    let normalized = normalize_incoming_newlines(&raw);
                                    actions.server_clipboard =
                                        Some(sanitize_clipboard(&normalized));
                                }
                            }
                            RequestedFormat::Text(CF_TEXT) => {
                                if let Some(raw) = decode_cf_text(data) {
                                    let normalized = normalize_incoming_newlines(&raw);
                                    actions.server_clipboard =
                                        Some(sanitize_clipboard(&normalized));
                                }
                            }
                            RequestedFormat::ImagePng(_) if self.images_enabled => {
                                match reencode_png(data) {
                                    Ok(clean_png) => {
                                        actions.server_clipboard_image = Some(Arc::from(clean_png));
                                    }
                                    Err(_) => {
                                        actions.server_image_failed = true;
                                    }
                                }
                            }
                            RequestedFormat::ImageDib(_) if self.images_enabled => {
                                match decode_dib_to_png(data) {
                                    Ok(clean_png) => {
                                        actions.server_clipboard_image = Some(Arc::from(clean_png));
                                    }
                                    Err(_) => {
                                        actions.server_image_failed = true;
                                    }
                                }
                            }
                            _ => {
                                if req.is_image() {
                                    actions.server_image_failed = true;
                                }
                            }
                        }
                    } else if req.is_image() {
                        actions.server_image_failed = true;
                    }
                }
                if self.enabled
                    && let Some(next_req) = self.pending_format.take()
                {
                    if next_req.is_image() {
                        if self.images_enabled {
                            self.reassembler.set_max_len(MAX_CLIPRDR_IMAGE_PDU);
                            self.in_flight_format = Some(next_req);
                            self.push_outbound(
                                &mut actions,
                                CB_FORMAT_DATA_REQUEST,
                                0,
                                &next_req.format_id().to_le_bytes(),
                            );
                        } else {
                            actions.server_image_failed = true;
                        }
                    } else {
                        self.in_flight_format = Some(next_req);
                        self.push_outbound(
                            &mut actions,
                            CB_FORMAT_DATA_REQUEST,
                            0,
                            &next_req.format_id().to_le_bytes(),
                        );
                    }
                }
            }
            CB_FORMAT_DATA_REQUEST => {
                if view_only || !self.enabled || !self.local_list_accepted || data.len() < 4 {
                    self.push_outbound(
                        &mut actions,
                        CB_FORMAT_DATA_RESPONSE,
                        CB_RESPONSE_FAIL,
                        &[],
                    );
                    return actions;
                }
                let fmt = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                match fmt {
                    CF_UNICODETEXT => {
                        if let Some(text) = &self.local_text {
                            let encoded = encode_cf_unicodetext(text);
                            self.push_outbound(
                                &mut actions,
                                CB_FORMAT_DATA_RESPONSE,
                                CB_RESPONSE_OK,
                                &encoded,
                            );
                        } else {
                            self.push_outbound(
                                &mut actions,
                                CB_FORMAT_DATA_RESPONSE,
                                CB_RESPONSE_FAIL,
                                &[],
                            );
                        }
                    }
                    CF_TEXT => {
                        if let Some(text) = &self.local_text {
                            let encoded = encode_cf_text(text);
                            self.push_outbound(
                                &mut actions,
                                CB_FORMAT_DATA_RESPONSE,
                                CB_RESPONSE_OK,
                                &encoded,
                            );
                        } else {
                            self.push_outbound(
                                &mut actions,
                                CB_FORMAT_DATA_RESPONSE,
                                CB_RESPONSE_FAIL,
                                &[],
                            );
                        }
                    }
                    CLIENT_FMT_PNG if self.images_enabled => {
                        if let Some(png) = &self.local_image_png {
                            self.push_outbound(
                                &mut actions,
                                CB_FORMAT_DATA_RESPONSE,
                                CB_RESPONSE_OK,
                                png,
                            );
                        } else {
                            self.push_outbound(
                                &mut actions,
                                CB_FORMAT_DATA_RESPONSE,
                                CB_RESPONSE_FAIL,
                                &[],
                            );
                        }
                    }
                    CF_DIB if self.images_enabled => {
                        if let Some(png) = &self.local_image_png
                            && let Ok(dib) = encode_png_to_dib(png)
                        {
                            self.push_outbound(
                                &mut actions,
                                CB_FORMAT_DATA_RESPONSE,
                                CB_RESPONSE_OK,
                                &dib,
                            );
                        } else {
                            self.push_outbound(
                                &mut actions,
                                CB_FORMAT_DATA_RESPONSE,
                                CB_RESPONSE_FAIL,
                                &[],
                            );
                        }
                    }
                    _ => {
                        self.push_outbound(
                            &mut actions,
                            CB_FORMAT_DATA_RESPONSE,
                            CB_RESPONSE_FAIL,
                            &[],
                        );
                    }
                }
            }
            CB_FORMAT_LIST_RESPONSE => {
                self.local_list_accepted =
                    (msg_flags & CB_RESPONSE_OK) != 0 && (msg_flags & CB_RESPONSE_FAIL) == 0;
            }
            _ => {}
        }

        actions
    }

    /// Explicitly fetch the remote clipboard image currently offered by the server
    /// (`RemoteDesktopCommand::RequestClipboardImage`).
    ///
    /// Temporarily raises the SVC reassembler limit to [`MAX_CLIPRDR_IMAGE_PDU`] while the image
    /// response is in flight; reset to [`MAX_CLIPRDR_PDU`] as soon as it completes, fails, or is
    /// superseded.
    pub fn request_remote_image(&mut self) -> CliprdrActions {
        let mut actions = CliprdrActions::default();
        if !self.enabled
            || !self.images_enabled
            || !self.ready
            || self.server_offered_image.is_none()
        {
            actions.server_image_failed = true;
            actions.server_image_cleared = self.server_offered_image.is_none();
            return actions;
        }
        let Some(offered) = self.server_offered_image else {
            actions.server_image_failed = true;
            actions.server_image_cleared = true;
            return actions;
        };
        let req = offered.to_requested();
        if self.in_flight_format.is_none() {
            self.in_flight_format = Some(req);
            self.reassembler.set_max_len(MAX_CLIPRDR_IMAGE_PDU);
            self.push_outbound(
                &mut actions,
                CB_FORMAT_DATA_REQUEST,
                0,
                &req.format_id().to_le_bytes(),
            );
        } else if !self.in_flight_format.is_some_and(RequestedFormat::is_image) {
            // A text fetch is in flight; queue the image fetch behind it without raising the
            // reassembler limit until the text response arrives.
            self.pending_format = Some(req);
        }
        actions
    }

    /// Announce new local clipboard text to the server (`ClientClipboard` command).
    ///
    /// Strictly ignored when `view_only`, disabled, or before `CB_MONITOR_READY`.
    pub fn set_local_clipboard(&mut self, text: &str, view_only: bool) -> CliprdrActions {
        let mut actions = CliprdrActions::default();
        if view_only || !self.enabled || !self.ready {
            return actions;
        }
        let normalized = normalize_outgoing_crlf(text);
        self.local_text = Some(normalized);
        self.local_image_png = None;
        self.local_list_accepted = false;
        let had_offer = self.server_offered_image.take().is_some();
        let prev_in_flight = self.in_flight_format.take();
        let prev_pending = self.pending_format.take();
        let had_image_fetch = prev_in_flight.is_some_and(RequestedFormat::is_image)
            || prev_pending.is_some_and(RequestedFormat::is_image);
        self.reassembler.set_max_len(MAX_CLIPRDR_PDU);
        if had_offer || had_image_fetch {
            actions.server_image_cleared = true;
        }
        if had_image_fetch {
            actions.server_image_failed = true;
        }
        let fmt_list = self.encode_text_format_list();
        self.push_outbound(&mut actions, CB_FORMAT_LIST, 0, &fmt_list);
        actions
    }

    /// Announce a new local clipboard image (PNG bytes) to the server (`ClientClipboardImage`).
    ///
    /// Re-encodes the PNG to validate dimensions/pixels and strip metadata before storing.
    /// Strictly ignored when `view_only`, disabled, `images_enabled == false`, or before
    /// `CB_MONITOR_READY`.
    pub fn set_local_clipboard_image(&mut self, png: Arc<[u8]>, view_only: bool) -> CliprdrActions {
        let mut actions = CliprdrActions::default();
        if view_only || !self.enabled || !self.images_enabled || !self.ready {
            return actions;
        }
        let Ok(clean_png) = reencode_png(&png) else {
            return actions;
        };
        if clean_png.len() > MAX_CLIPRDR_IMAGE_PDU.saturating_sub(64) {
            return actions;
        }
        self.local_image_png = Some(clean_png);
        self.local_text = None;
        self.local_list_accepted = false;
        let had_offer = self.server_offered_image.take().is_some();
        let prev_in_flight = self.in_flight_format.take();
        let prev_pending = self.pending_format.take();
        let had_image_fetch = prev_in_flight.is_some_and(RequestedFormat::is_image)
            || prev_pending.is_some_and(RequestedFormat::is_image);
        self.reassembler.set_max_len(MAX_CLIPRDR_PDU);
        if had_offer || had_image_fetch {
            actions.server_image_cleared = true;
        }
        if had_image_fetch {
            actions.server_image_failed = true;
        }
        let fmt_list = self.encode_image_format_list();
        self.push_outbound(&mut actions, CB_FORMAT_LIST, 0, &fmt_list);
        actions
    }
}

fn utf16le_eq_ascii_ignore_case(utf16le: &[u8], ascii: &[u8]) -> bool {
    if utf16le.len() != ascii.len() * 2 {
        return false;
    }
    for (pair, &expected) in utf16le.as_chunks::<2>().0.iter().zip(ascii.iter()) {
        let u = u16::from_le_bytes(*pair);
        if u > 0x7F || !(u as u8).eq_ignore_ascii_case(&expected) {
            return false;
        }
    }
    true
}

// ---------------------------------------------------------------------------
// Image clipboard codecs (manual CF_DIB parser, PNG sanitizer, RGBA->DIB)
// ---------------------------------------------------------------------------

/// Decode an untrusted Windows `CF_DIB` payload (`BITMAPINFOHEADER` + optional palette/masks +
/// pixel data) by hand and re-encode as a clean RGBA8 PNG.
///
/// Supports 1, 4, 8, 24, and 32 bpp (`BI_RGB` and 32 bpp `BI_BITFIELDS`), both bottom-up
/// (`biHeight > 0`) and top-down (`biHeight < 0`). Rejects embedded JPEG/PNG (`BI_JPEG`, `BI_PNG`),
/// RLE, dimensions above [`MAX_IMAGE_DIM`], and pixel counts above [`MAX_IMAGE_PIXELS`].
pub fn decode_dib_to_png(dib: &[u8]) -> Result<Vec<u8>, String> {
    if dib.len() < 40 || dib.len() > MAX_CLIPRDR_IMAGE_PDU {
        return Err("DIB payload size out of bounds".into());
    }

    let bi_size = u32::from_le_bytes([dib[0], dib[1], dib[2], dib[3]]) as usize;
    if bi_size < 40 || bi_size > dib.len() {
        return Err(format!("invalid BITMAPINFOHEADER size {bi_size}"));
    }

    let bi_width = i32::from_le_bytes([dib[4], dib[5], dib[6], dib[7]]);
    let bi_height = i32::from_le_bytes([dib[8], dib[9], dib[10], dib[11]]);
    if bi_width <= 0 {
        return Err(format!("invalid DIB width {bi_width}"));
    }
    if bi_height == 0 || bi_height == i32::MIN {
        return Err(format!("invalid DIB height {bi_height}"));
    }

    let top_down = bi_height < 0;
    let width = bi_width as u32;
    let height = bi_height.unsigned_abs();
    if width > MAX_IMAGE_DIM || height > MAX_IMAGE_DIM {
        return Err(format!(
            "DIB dimensions {width}x{height} exceed limit {MAX_IMAGE_DIM}x{MAX_IMAGE_DIM}"
        ));
    }
    let pixel_count = u64::from(width)
        .checked_mul(u64::from(height))
        .filter(|&px| px <= MAX_IMAGE_PIXELS)
        .ok_or_else(|| format!("DIB pixel count {width}x{height} exceeds {MAX_IMAGE_PIXELS}"))?;

    let bi_planes = u16::from_le_bytes([dib[12], dib[13]]);
    if bi_planes != 1 {
        return Err(format!("unsupported DIB biPlanes {bi_planes}"));
    }

    let bi_bit_count = u16::from_le_bytes([dib[14], dib[15]]);
    let bi_compression = u32::from_le_bytes([dib[16], dib[17], dib[18], dib[19]]);
    let bi_clr_used = u32::from_le_bytes([dib[32], dib[33], dib[34], dib[35]]) as usize;

    match bi_compression {
        BI_RGB => {
            if !matches!(bi_bit_count, 1 | 4 | 8 | 24 | 32) {
                return Err(format!("unsupported DIB bit depth {bi_bit_count}"));
            }
        }
        BI_BITFIELDS => {
            if bi_bit_count != 32 {
                return Err(format!(
                    "BI_BITFIELDS only supported for 32 bpp (got {bi_bit_count})"
                ));
            }
        }
        BI_JPEG => return Err("BI_JPEG inside CF_DIB is not allowed".into()),
        BI_PNG => return Err("BI_PNG inside CF_DIB is not allowed".into()),
        other => return Err(format!("unsupported DIB compression {other}")),
    }

    let (pixel_offset, palette, bitfields) = if matches!(bi_bit_count, 1 | 4 | 8) {
        let max_entries = 1usize << bi_bit_count;
        let palette_entries = if bi_clr_used == 0 {
            max_entries
        } else {
            bi_clr_used
        };
        if palette_entries == 0 || palette_entries > max_entries {
            return Err(format!("invalid DIB palette entry count {palette_entries}"));
        }
        let palette_bytes = palette_entries
            .checked_mul(4)
            .ok_or_else(|| "DIB palette size overflow".to_string())?;
        let offset = bi_size
            .checked_add(palette_bytes)
            .filter(|&end| end <= dib.len())
            .ok_or_else(|| "DIB palette truncated".to_string())?;
        (offset, Some(&dib[bi_size..offset]), None)
    } else if bi_compression == BI_BITFIELDS {
        // For BITMAPINFOHEADER (40 bytes), 3 DWORD bitfield masks follow at [40..52].
        // For V2/V3/V4/V5 headers (biSize >= 52), masks are embedded at [40..52] (plus alpha at [52..56]).
        if bi_size > 40 && bi_size < 52 {
            return Err(format!("invalid BI_BITFIELDS header size {bi_size}"));
        }
        let mask_end = if bi_size == 40 { 52usize } else { bi_size };
        if mask_end > dib.len() || 52 > dib.len() {
            return Err("DIB BI_BITFIELDS masks truncated".into());
        }
        let r_mask = u32::from_le_bytes([dib[40], dib[41], dib[42], dib[43]]);
        let g_mask = u32::from_le_bytes([dib[44], dib[45], dib[46], dib[47]]);
        let b_mask = u32::from_le_bytes([dib[48], dib[49], dib[50], dib[51]]);
        let a_mask = if bi_size >= 56 {
            u32::from_le_bytes([dib[52], dib[53], dib[54], dib[55]])
        } else {
            0
        };
        if bi_clr_used > 256 {
            return Err(format!("invalid DIB biClrUsed {bi_clr_used}"));
        }
        let extra_palette = bi_clr_used
            .checked_mul(4)
            .ok_or_else(|| "DIB palette size overflow".to_string())?;
        let offset = mask_end
            .checked_add(extra_palette)
            .filter(|&end| end <= dib.len())
            .ok_or_else(|| "DIB header/palette truncated".to_string())?;
        (offset, None, Some((r_mask, g_mask, b_mask, a_mask)))
    } else {
        // 24 or 32 bpp BI_RGB
        if bi_clr_used > 256 {
            return Err(format!("invalid DIB biClrUsed {bi_clr_used}"));
        }
        let extra_palette = bi_clr_used
            .checked_mul(4)
            .ok_or_else(|| "DIB palette size overflow".to_string())?;
        let offset = bi_size
            .checked_add(extra_palette)
            .filter(|&end| end <= dib.len())
            .ok_or_else(|| "DIB header/palette truncated".to_string())?;
        (offset, None, None)
    };

    let w_usize = width as usize;
    let h_usize = height as usize;
    let row_bits = w_usize
        .checked_mul(usize::from(bi_bit_count))
        .ok_or_else(|| "DIB row bit count overflow".to_string())?;
    let stride = row_bits
        .checked_add(31)
        .map(|bits| (bits / 32) * 4)
        .ok_or_else(|| "DIB stride overflow".to_string())?;
    let pixel_bytes = stride
        .checked_mul(h_usize)
        .ok_or_else(|| "DIB pixel buffer size overflow".to_string())?;
    let required_len = pixel_offset
        .checked_add(pixel_bytes)
        .ok_or_else(|| "DIB total length overflow".to_string())?;
    if required_len > dib.len() {
        return Err(format!(
            "DIB pixel data truncated (need {required_len} bytes, got {})",
            dib.len()
        ));
    }

    let rgba_len = (pixel_count as usize)
        .checked_mul(4)
        .ok_or_else(|| "RGBA buffer size overflow".to_string())?;
    let mut rgba = vec![0u8; rgba_len];
    let mut any_nonzero_alpha = false;

    for y in 0..h_usize {
        let src_y = if top_down { y } else { h_usize - 1 - y };
        let row_start = pixel_offset + src_y * stride;
        let row = &dib[row_start..row_start + stride];
        let dst_row = &mut rgba[y * w_usize * 4..(y + 1) * w_usize * 4];

        match bi_bit_count {
            1 => {
                let pal = palette.ok_or_else(|| "missing 1bpp palette".to_string())?;
                let pal_count = pal.len() / 4;
                for x in 0..w_usize {
                    let idx = usize::from((row[x / 8] >> (7 - (x % 8))) & 1);
                    if idx >= pal_count {
                        return Err("DIB 1bpp palette index out of bounds".into());
                    }
                    let p = idx * 4;
                    let d = x * 4;
                    dst_row[d] = pal[p + 2]; // R
                    dst_row[d + 1] = pal[p + 1]; // G
                    dst_row[d + 2] = pal[p]; // B
                    dst_row[d + 3] = 255;
                }
            }
            4 => {
                let pal = palette.ok_or_else(|| "missing 4bpp palette".to_string())?;
                let pal_count = pal.len() / 4;
                for x in 0..w_usize {
                    let byte = row[x / 2];
                    let idx = usize::from(if x % 2 == 0 { byte >> 4 } else { byte & 0x0F });
                    if idx >= pal_count {
                        return Err("DIB 4bpp palette index out of bounds".into());
                    }
                    let p = idx * 4;
                    let d = x * 4;
                    dst_row[d] = pal[p + 2];
                    dst_row[d + 1] = pal[p + 1];
                    dst_row[d + 2] = pal[p];
                    dst_row[d + 3] = 255;
                }
            }
            8 => {
                let pal = palette.ok_or_else(|| "missing 8bpp palette".to_string())?;
                let pal_count = pal.len() / 4;
                for (x, &idx_byte) in row.iter().enumerate().take(w_usize) {
                    let idx = usize::from(idx_byte);
                    if idx >= pal_count {
                        return Err("DIB 8bpp palette index out of bounds".into());
                    }
                    let p = idx * 4;
                    let d = x * 4;
                    dst_row[d] = pal[p + 2];
                    dst_row[d + 1] = pal[p + 1];
                    dst_row[d + 2] = pal[p];
                    dst_row[d + 3] = 255;
                }
            }
            24 => {
                for x in 0..w_usize {
                    let s = x * 3;
                    let d = x * 4;
                    dst_row[d] = row[s + 2]; // R
                    dst_row[d + 1] = row[s + 1]; // G
                    dst_row[d + 2] = row[s]; // B
                    dst_row[d + 3] = 255;
                }
            }
            32 => {
                if let Some((r_mask, g_mask, b_mask, a_mask)) = bitfields {
                    for x in 0..w_usize {
                        let s = x * 4;
                        let px = u32::from_le_bytes([row[s], row[s + 1], row[s + 2], row[s + 3]]);
                        let d = x * 4;
                        dst_row[d] = extract_mask_channel(px, r_mask);
                        dst_row[d + 1] = extract_mask_channel(px, g_mask);
                        dst_row[d + 2] = extract_mask_channel(px, b_mask);
                        let a = if a_mask == 0 {
                            255
                        } else {
                            extract_mask_channel(px, a_mask)
                        };
                        if a != 0 {
                            any_nonzero_alpha = true;
                        }
                        dst_row[d + 3] = a;
                    }
                } else {
                    for x in 0..w_usize {
                        let s = x * 4;
                        let d = x * 4;
                        dst_row[d] = row[s + 2]; // R
                        dst_row[d + 1] = row[s + 1]; // G
                        dst_row[d + 2] = row[s]; // B
                        let a = row[s + 3];
                        if a != 0 {
                            any_nonzero_alpha = true;
                        }
                        dst_row[d + 3] = a;
                    }
                }
            }
            _ => unreachable!("bit depth validated above"),
        }
    }

    // Many Windows applications leave the 4th byte of 32bpp DIBs as 0 (unused RGBQUAD.rgbReserved);
    // if every pixel had alpha == 0, treat the image as opaque rather than invisible.
    if bi_bit_count == 32 && !any_nonzero_alpha {
        for px in rgba.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
    }

    encode_rgba_to_png(width, height, &rgba)
}

#[inline]
fn extract_mask_channel(pixel: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let max_val = mask >> shift;
    if max_val == 0 {
        return 0;
    }
    let raw = (pixel & mask) >> shift;
    if max_val == 0xFF {
        raw as u8
    } else {
        ((u64::from(raw) * 255) / u64::from(max_val)).min(255) as u8
    }
}

/// Decode an untrusted PNG with strict dimension/allocation limits inside `catch_unwind` and
/// re-encode as a clean RGBA8 PNG (stripping metadata / ancillary chunks).
pub fn reencode_png(png_bytes: &[u8]) -> Result<Vec<u8>, String> {
    let (w, h, rgba) = decode_png_to_rgba(png_bytes)?;
    encode_rgba_to_png(w, h, &rgba)
}

fn decode_png_to_rgba(png_bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    if png_bytes.is_empty() || png_bytes.len() > MAX_CLIPRDR_IMAGE_PDU {
        return Err("PNG payload size out of bounds".into());
    }
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(MAX_IMAGE_DIM);
        limits.max_image_height = Some(MAX_IMAGE_DIM);
        limits.max_alloc = Some(MAX_IMAGE_DECODE_ALLOC);

        // Read header dimensions first so e.g. 4096x4096 (> 8.4 Mpx) is rejected before decode.
        let mut dim_reader =
            image::ImageReader::with_format(Cursor::new(png_bytes), image::ImageFormat::Png);
        dim_reader.limits(limits.clone());
        let (w, h) = dim_reader
            .into_dimensions()
            .map_err(|e| format!("invalid PNG header: {e}"))?;
        if w == 0 || h == 0 || w > MAX_IMAGE_DIM || h > MAX_IMAGE_DIM {
            return Err(format!("PNG dimensions {w}x{h} out of bounds"));
        }
        let pixels = u64::from(w)
            .checked_mul(u64::from(h))
            .filter(|&px| px <= MAX_IMAGE_PIXELS)
            .ok_or_else(|| format!("PNG pixel count {w}x{h} exceeds {MAX_IMAGE_PIXELS}"))?;
        let _ = pixels;

        let mut reader =
            image::ImageReader::with_format(Cursor::new(png_bytes), image::ImageFormat::Png);
        reader.limits(limits);
        let img = reader
            .decode()
            .map_err(|e| format!("PNG decode failed: {e}"))?;
        let rgba = img.to_rgba8();
        if rgba.width() != w || rgba.height() != h {
            return Err("decoded PNG dimensions mismatch".into());
        }
        Ok((w, h, rgba.into_raw()))
    }));
    match result {
        Ok(inner) => inner,
        Err(_) => Err("PNG decoder panicked".into()),
    }
}

fn encode_rgba_to_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, String> {
    use image::ImageEncoder;
    use image::codecs::png::PngEncoder;

    let mut out = Vec::new();
    let encoder = PngEncoder::new(&mut out);
    encoder
        .write_image(rgba, width, height, image::ExtendedColorType::Rgba8)
        .map_err(|e| format!("PNG encode failed: {e}"))?;
    Ok(out)
}

/// Encode RGBA8 pixels into a 32 bpp bottom-up Windows `CF_DIB` (`BITMAPINFOHEADER` + BGRA).
pub fn encode_rgba_to_dib(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, String> {
    if width == 0 || height == 0 || width > MAX_IMAGE_DIM || height > MAX_IMAGE_DIM {
        return Err(format!("invalid DIB dimensions {width}x{height}"));
    }
    let pixel_count = u64::from(width)
        .checked_mul(u64::from(height))
        .filter(|&px| px <= MAX_IMAGE_PIXELS)
        .ok_or_else(|| format!("DIB pixel count {width}x{height} exceeds {MAX_IMAGE_PIXELS}"))?;
    let expected_len = (pixel_count as usize)
        .checked_mul(4)
        .ok_or_else(|| "DIB byte length overflow".to_string())?;
    if rgba.len() != expected_len {
        return Err("RGBA buffer length does not match dimensions".into());
    }
    let total_len = 40usize
        .checked_add(expected_len)
        .filter(|&n| n <= MAX_CLIPRDR_IMAGE_PDU)
        .ok_or_else(|| "DIB exceeds maximum CLIPRDR image PDU size".to_string())?;

    let mut dib = Vec::with_capacity(total_len);
    dib.extend_from_slice(&40u32.to_le_bytes()); // biSize
    dib.extend_from_slice(&(width as i32).to_le_bytes()); // biWidth
    dib.extend_from_slice(&(height as i32).to_le_bytes()); // biHeight (>0 = bottom-up)
    dib.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    dib.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    dib.extend_from_slice(&BI_RGB.to_le_bytes()); // biCompression
    dib.extend_from_slice(&(expected_len as u32).to_le_bytes()); // biSizeImage
    dib.extend_from_slice(&0i32.to_le_bytes()); // biXPelsPerMeter
    dib.extend_from_slice(&0i32.to_le_bytes()); // biYPelsPerMeter
    dib.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
    dib.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant

    let row_bytes = (width as usize) * 4;
    for y in (0..height as usize).rev() {
        let row = &rgba[y * row_bytes..(y + 1) * row_bytes];
        for px in row.as_chunks::<4>().0 {
            // RGBA -> BGRA
            dib.push(px[2]);
            dib.push(px[1]);
            dib.push(px[0]);
            dib.push(px[3]);
        }
    }
    Ok(dib)
}

fn encode_png_to_dib(png_bytes: &[u8]) -> Result<Vec<u8>, String> {
    let (w, h, rgba) = decode_png_to_rgba(png_bytes)?;
    encode_rgba_to_dib(w, h, &rgba)
}

fn normalize_incoming_newlines(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' {
            if chars.peek() == Some(&'\n') {
                let _ = chars.next();
            }
            out.push('\n');
        } else {
            out.push(c);
        }
    }
    out
}

fn normalize_outgoing_crlf(s: &str) -> String {
    let mut out = String::with_capacity(s.len().min(MAX_CLIPBOARD_BYTES));
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        let push_str = if c == '\r' {
            if chars.peek() == Some(&'\n') {
                let _ = chars.next();
            }
            "\r\n"
        } else if c == '\n' {
            "\r\n"
        } else {
            if out.len() + c.len_utf8() > MAX_CLIPBOARD_BYTES {
                break;
            }
            out.push(c);
            continue;
        };
        if out.len() + push_str.len() > MAX_CLIPBOARD_BYTES {
            break;
        }
        out.push_str(push_str);
    }
    out
}

fn decode_cf_unicodetext(bytes: &[u8]) -> Option<String> {
    let mut u16s = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.as_chunks::<2>().0 {
        let u = u16::from_le_bytes(*pair);
        if u == 0 {
            break;
        }
        u16s.push(u);
    }
    Some(String::from_utf16_lossy(&u16s))
}

fn decode_cf_text(bytes: &[u8]) -> Option<String> {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    Some(String::from_utf8_lossy(&bytes[..end]).into_owned())
}

fn encode_cf_unicodetext(text: &str) -> Vec<u8> {
    let max_bytes = MAX_CLIPRDR_PDU.saturating_sub(16);
    let mut out = Vec::with_capacity((text.len() * 2 + 2).min(max_bytes));
    for u in text.encode_utf16() {
        if out.len() + 4 > max_bytes {
            break;
        }
        out.extend_from_slice(&u.to_le_bytes());
    }
    out.extend_from_slice(&[0u8; 2]);
    out
}

fn encode_cf_text(text: &str) -> Vec<u8> {
    let max_bytes = MAX_CLIPBOARD_BYTES;
    let slice = if text.len() > max_bytes {
        let mut end = max_bytes;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        &text.as_bytes()[..end]
    } else {
        text.as_bytes()
    };
    let mut out = Vec::with_capacity(slice.len() + 1);
    out.extend_from_slice(slice);
    out.push(0);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn single_svc_pdu(msg_type: u16, msg_flags: u16, data: &[u8]) -> Vec<u8> {
        let mut pdu = Vec::with_capacity(8 + data.len());
        pdu.extend_from_slice(&msg_type.to_le_bytes());
        pdu.extend_from_slice(&msg_flags.to_le_bytes());
        pdu.extend_from_slice(&(data.len() as u32).to_le_bytes());
        pdu.extend_from_slice(data);
        chunk_svc_pdu(&pdu, 0).pop().unwrap()
    }

    fn svc_chunks_for(msg_type: u16, msg_flags: u16, data: &[u8]) -> Vec<Vec<u8>> {
        let mut pdu = Vec::with_capacity(8 + data.len());
        pdu.extend_from_slice(&msg_type.to_le_bytes());
        pdu.extend_from_slice(&msg_flags.to_le_bytes());
        pdu.extend_from_slice(&(data.len() as u32).to_le_bytes());
        pdu.extend_from_slice(data);
        chunk_svc_pdu(&pdu, 0)
    }

    fn unwrap_single_pdu(chunks: &[Vec<u8>]) -> (u16, u16, Vec<u8>) {
        let mut r = SvcReassembler::new(MAX_CLIPRDR_IMAGE_PDU);
        let mut complete = None;
        for c in chunks {
            if let Some(p) = r.push_chunk(c) {
                complete = Some(p);
            }
        }
        let p = complete.expect("expected complete reassembled PDU");
        let t = u16::from_le_bytes([p[0], p[1]]);
        let f = u16::from_le_bytes([p[2], p[3]]);
        let l = u32::from_le_bytes([p[4], p[5], p[6], p[7]]) as usize;
        (t, f, p[8..8 + l].to_vec())
    }

    fn build_caps_long_names() -> Vec<u8> {
        let mut body = Vec::with_capacity(16);
        body.extend_from_slice(&1u16.to_le_bytes());
        body.extend_from_slice(&0u16.to_le_bytes());
        body.extend_from_slice(&CB_CAPSTYPE_GENERAL.to_le_bytes());
        body.extend_from_slice(&12u16.to_le_bytes());
        body.extend_from_slice(&CB_CAPS_VERSION_2.to_le_bytes());
        body.extend_from_slice(&CB_USE_LONG_FORMAT_NAMES.to_le_bytes());
        body
    }

    fn build_long_format_entry(id: u32, name: &str) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&id.to_le_bytes());
        for u in name.encode_utf16() {
            out.extend_from_slice(&u.to_le_bytes());
        }
        out.extend_from_slice(&[0u8; 2]);
        out
    }

    fn make_dib_header(
        bi_size: u32,
        w: i32,
        h: i32,
        bpp: u16,
        compression: u32,
        clr_used: u32,
    ) -> Vec<u8> {
        let mut hdr = Vec::with_capacity(bi_size as usize);
        hdr.extend_from_slice(&bi_size.to_le_bytes());
        hdr.extend_from_slice(&w.to_le_bytes());
        hdr.extend_from_slice(&h.to_le_bytes());
        hdr.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
        hdr.extend_from_slice(&bpp.to_le_bytes());
        hdr.extend_from_slice(&compression.to_le_bytes());
        hdr.extend_from_slice(&0u32.to_le_bytes()); // biSizeImage
        hdr.extend_from_slice(&0i32.to_le_bytes());
        hdr.extend_from_slice(&0i32.to_le_bytes());
        hdr.extend_from_slice(&clr_used.to_le_bytes());
        hdr.extend_from_slice(&0u32.to_le_bytes());
        hdr.resize(bi_size as usize, 0);
        hdr
    }

    #[test]
    fn svc_chunking_and_bounded_reassembly() {
        // Multi-chunk round-trip (> 1600 bytes)
        let big: Vec<u8> = (0..4000).map(|i| (i % 251) as u8).collect();
        let chunks = chunk_svc_pdu(&big, CHANNEL_FLAG_SHOW_PROTOCOL);
        assert_eq!(chunks.len(), 3);
        let mut r = SvcReassembler::new(MAX_CLIPRDR_PDU);
        assert!(r.push_chunk(&chunks[0]).is_none());
        assert!(r.push_chunk(&chunks[1]).is_none());
        let got = r.push_chunk(&chunks[2]).unwrap();
        assert_eq!(got, big);

        // Oversized totalLength must be cleanly rejected/discarded without panicking or allocating
        let mut bad = Vec::new();
        bad.extend_from_slice(&((MAX_CLIPRDR_PDU as u32) + 100).to_le_bytes());
        bad.extend_from_slice(&(CHANNEL_FLAG_FIRST | CHANNEL_FLAG_LAST).to_le_bytes());
        bad.extend_from_slice(&[0xAA; 16]);
        assert!(r.push_chunk(&bad).is_none());

        // Compressed SVC chunk (CHANNEL_FLAG_COMPRESSED) must be discarded cleanly.
        let mut comp = Vec::new();
        comp.extend_from_slice(&8u32.to_le_bytes());
        comp.extend_from_slice(
            &(CHANNEL_FLAG_FIRST | CHANNEL_FLAG_LAST | CHANNEL_FLAG_COMPRESSED).to_le_bytes(),
        );
        comp.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        assert!(r.push_chunk(&comp).is_none());

        // Continuation chunk exceeding declared expected_len must be rejected.
        let mut first = Vec::new();
        first.extend_from_slice(&4u32.to_le_bytes());
        first.extend_from_slice(&CHANNEL_FLAG_FIRST.to_le_bytes());
        first.extend_from_slice(&[1, 2, 3]);
        assert!(r.push_chunk(&first).is_none());
        let mut second = Vec::new();
        second.extend_from_slice(&4u32.to_le_bytes());
        second.extend_from_slice(&CHANNEL_FLAG_LAST.to_le_bytes());
        second.extend_from_slice(&[4, 5, 6]); // total 6 > expected 4
        assert!(r.push_chunk(&second).is_none());
    }

    #[test]
    fn monitor_ready_resets_inflight_and_pending_format_requests() {
        let mut state = CliprdrState::new(true);
        let _ = state.on_svc_pdu(&single_svc_pdu(CB_MONITOR_READY, 0, &[]), false);

        let mut uni_fmt = Vec::new();
        uni_fmt.extend_from_slice(&CF_UNICODETEXT.to_le_bytes());
        uni_fmt.extend_from_slice(&[0u8; 32]);
        let act1 = state.on_svc_pdu(&single_svc_pdu(CB_FORMAT_LIST, 0, &uni_fmt), false);
        assert_eq!(act1.outbound_chunks.len(), 2); // ACK + DATA_REQUEST

        // Queue a pending format too without receiving a response.
        let mut ansi_fmt = Vec::new();
        ansi_fmt.extend_from_slice(&CF_TEXT.to_le_bytes());
        ansi_fmt.extend_from_slice(&[0u8; 32]);
        let act2 = state.on_svc_pdu(&single_svc_pdu(CB_FORMAT_LIST, 0, &ansi_fmt), false);
        assert_eq!(act2.outbound_chunks.len(), 1); // coalesced while in-flight

        // rdpclip.exe restarts and sends CB_MONITOR_READY without answering the old request.
        let _ = state.on_svc_pdu(&single_svc_pdu(CB_MONITOR_READY, 0, &[]), false);

        // Next CB_FORMAT_LIST must NOT stay wedged: must immediately issue CB_FORMAT_DATA_REQUEST.
        let act3 = state.on_svc_pdu(&single_svc_pdu(CB_FORMAT_LIST, 0, &uni_fmt), false);
        assert_eq!(act3.outbound_chunks.len(), 2);
        let (req_type, _, _) = unwrap_single_pdu(&act3.outbound_chunks[1..2]);
        assert_eq!(req_type, CB_FORMAT_DATA_REQUEST);
    }

    #[test]
    fn handshake_server_to_client_single_inflight_and_non_text_rejection() {
        let mut state = CliprdrState::new(true);

        // Server sends CB_MONITOR_READY
        let act = state.on_svc_pdu(&single_svc_pdu(CB_MONITOR_READY, 0, &[]), false);
        assert_eq!(act.outbound_chunks.len(), 2); // CB_CLIP_CAPS + empty CB_FORMAT_LIST

        // Server offers non-text format only (CF_BITMAP = 2) -> ACK only, NO data request!
        let mut non_text = Vec::new();
        non_text.extend_from_slice(&2u32.to_le_bytes());
        non_text.extend_from_slice(&[0u8; 32]);
        let act2 = state.on_svc_pdu(&single_svc_pdu(CB_FORMAT_LIST, 0, &non_text), false);
        assert_eq!(act2.outbound_chunks.len(), 1);
        let (t, f, _) = unwrap_single_pdu(&act2.outbound_chunks);
        assert_eq!((t, f), (CB_FORMAT_LIST_RESPONSE, CB_RESPONSE_OK));

        // Server offers CF_UNICODETEXT -> ACK + 1 CB_FORMAT_DATA_REQUEST(13)
        let mut uni_fmt = Vec::new();
        uni_fmt.extend_from_slice(&CF_UNICODETEXT.to_le_bytes());
        uni_fmt.extend_from_slice(&[0u8; 32]);
        let act3 = state.on_svc_pdu(&single_svc_pdu(CB_FORMAT_LIST, 0, &uni_fmt), false);
        assert_eq!(act3.outbound_chunks.len(), 2);

        // Second Format List arrives BEFORE response -> coalesced, MUST NOT send a second request!
        let mut ansi_fmt = Vec::new();
        ansi_fmt.extend_from_slice(&CF_TEXT.to_le_bytes());
        ansi_fmt.extend_from_slice(&[0u8; 32]);
        let act4 = state.on_svc_pdu(&single_svc_pdu(CB_FORMAT_LIST, 0, &ansi_fmt), false);
        assert_eq!(act4.outbound_chunks.len(), 1); // Only CB_FORMAT_LIST_RESPONSE

        // Response for first request arrives with CRLF + bidi control char -> sanitized & normalized,
        // AND flushes the coalesced pending CF_TEXT request!
        let mut payload = Vec::new();
        for u in "Hello\r\n\u{202e}World\0".encode_utf16() {
            payload.extend_from_slice(&u.to_le_bytes());
        }
        let act5 = state.on_svc_pdu(
            &single_svc_pdu(CB_FORMAT_DATA_RESPONSE, CB_RESPONSE_OK, &payload),
            false,
        );
        assert_eq!(act5.server_clipboard.as_deref(), Some("Hello\nWorld"));
        assert_eq!(act5.outbound_chunks.len(), 1);
        let (rt, _, rdata) = unwrap_single_pdu(&act5.outbound_chunks);
        assert_eq!(rt, CB_FORMAT_DATA_REQUEST);
        assert_eq!(
            u32::from_le_bytes([rdata[0], rdata[1], rdata[2], rdata[3]]),
            CF_TEXT
        );
    }

    #[test]
    fn client_to_server_format_list_response_tracking_and_view_only_refusal() {
        let mut state = CliprdrState::new(true);
        let _ = state.on_svc_pdu(&single_svc_pdu(CB_MONITOR_READY, 0, &[]), false);

        // View-only ignores outbound clipboard
        assert!(
            state
                .set_local_clipboard("secret", true)
                .outbound_chunks
                .is_empty()
        );

        // Interactive mode announces formats with CRLF normalization
        let act_local = state.set_local_clipboard("line1\nline2", false);
        assert!(!act_local.outbound_chunks.is_empty());
        let (t, _, _) = unwrap_single_pdu(&act_local.outbound_chunks);
        assert_eq!(t, CB_FORMAT_LIST);

        // Before server sends CB_FORMAT_LIST_RESPONSE(OK), DATA_REQUEST must receive CB_RESPONSE_FAIL.
        let act_unack = state.on_svc_pdu(
            &single_svc_pdu(CB_FORMAT_DATA_REQUEST, 0, &CF_UNICODETEXT.to_le_bytes()),
            false,
        );
        let (rt0, rf0, _) = unwrap_single_pdu(&act_unack.outbound_chunks);
        assert_eq!((rt0, rf0), (CB_FORMAT_DATA_RESPONSE, CB_RESPONSE_FAIL));

        // Server rejects the list with CB_RESPONSE_FAIL -> DATA_REQUEST still fails.
        let _ = state.on_svc_pdu(
            &single_svc_pdu(CB_FORMAT_LIST_RESPONSE, CB_RESPONSE_FAIL, &[]),
            false,
        );
        let act_fail = state.on_svc_pdu(
            &single_svc_pdu(CB_FORMAT_DATA_REQUEST, 0, &CF_UNICODETEXT.to_le_bytes()),
            false,
        );
        let (rtf, rff, _) = unwrap_single_pdu(&act_fail.outbound_chunks);
        assert_eq!((rtf, rff), (CB_FORMAT_DATA_RESPONSE, CB_RESPONSE_FAIL));

        // Server accepts the list with CB_RESPONSE_OK.
        let _ = state.on_svc_pdu(
            &single_svc_pdu(CB_FORMAT_LIST_RESPONSE, CB_RESPONSE_OK, &[]),
            false,
        );

        // Server requests CF_UNICODETEXT while view_only = true -> CB_RESPONSE_FAIL
        let act_vo = state.on_svc_pdu(
            &single_svc_pdu(CB_FORMAT_DATA_REQUEST, 0, &CF_UNICODETEXT.to_le_bytes()),
            true,
        );
        let (rt, rf, rdata) = unwrap_single_pdu(&act_vo.outbound_chunks);
        assert_eq!((rt, rf), (CB_FORMAT_DATA_RESPONSE, CB_RESPONSE_FAIL));
        assert!(rdata.is_empty());

        // Server requests CF_UNICODETEXT while interactive & accepted -> CB_RESPONSE_OK
        let act_ok = state.on_svc_pdu(
            &single_svc_pdu(CB_FORMAT_DATA_REQUEST, 0, &CF_UNICODETEXT.to_le_bytes()),
            false,
        );
        let (rt2, rf2, rdata2) = unwrap_single_pdu(&act_ok.outbound_chunks);
        assert_eq!((rt2, rf2), (CB_FORMAT_DATA_RESPONSE, CB_RESPONSE_OK));
        assert_eq!(
            decode_cf_unicodetext(&rdata2).as_deref(),
            Some("line1\r\nline2")
        );
    }

    #[test]
    fn dib_parser_supports_1_4_8_24_32_bpp_and_bitfields_and_rejects_bad_inputs() {
        // 1 bpp (2x2 bottom-up): palette [black, red]
        let mut dib1 = make_dib_header(40, 2, 2, 1, BI_RGB, 2);
        dib1.extend_from_slice(&[0, 0, 0, 0, 0, 0, 255, 0]); // pal[0]=black, pal[1]=red (BGR0)
        // bottom row (y=1): pixels [1, 0] -> 0b1000_0000 = 0x80, padded to 4 bytes
        // top row (y=0): pixels [0, 1] -> 0b0100_0000 = 0x40, padded to 4 bytes
        dib1.extend_from_slice(&[0x80, 0, 0, 0, 0x40, 0, 0, 0]);
        let png1 = decode_dib_to_png(&dib1).unwrap();
        let (w, h, rgba1) = decode_png_to_rgba(&png1).unwrap();
        assert_eq!((w, h), (2, 2));
        assert_eq!(&rgba1[0..4], &[0, 0, 0, 255]); // (0,0) = pal[0]
        assert_eq!(&rgba1[4..8], &[255, 0, 0, 255]); // (1,0) = pal[1]
        assert_eq!(&rgba1[8..12], &[255, 0, 0, 255]); // (0,1) = pal[1]
        assert_eq!(&rgba1[12..16], &[0, 0, 0, 255]); // (1,1) = pal[0]

        // 4 bpp (2x1 top-down, biHeight = -1): palette [green, blue]
        let mut dib4 = make_dib_header(40, 2, -1, 4, BI_RGB, 2);
        dib4.extend_from_slice(&[0, 255, 0, 0, 255, 0, 0, 0]); // pal[0]=green, pal[1]=blue
        dib4.extend_from_slice(&[0x01, 0, 0, 0]); // high nibble=0 (green), low nibble=1 (blue)
        let (_, _, rgba4) = decode_png_to_rgba(&decode_dib_to_png(&dib4).unwrap()).unwrap();
        assert_eq!(&rgba4[0..8], &[0, 255, 0, 255, 0, 0, 255, 255]);

        // 8 bpp (2x1 bottom-up)
        let mut dib8 = make_dib_header(40, 2, 1, 8, BI_RGB, 2);
        dib8.extend_from_slice(&[10, 20, 30, 0, 40, 50, 60, 0]);
        dib8.extend_from_slice(&[1, 0, 0, 0]);
        let (_, _, rgba8) = decode_png_to_rgba(&decode_dib_to_png(&dib8).unwrap()).unwrap();
        assert_eq!(&rgba8[0..8], &[60, 50, 40, 255, 30, 20, 10, 255]);

        // 24 bpp (1x2 bottom-up, 4-byte padded rows)
        let mut dib24 = make_dib_header(40, 1, 2, 24, BI_RGB, 0);
        dib24.extend_from_slice(&[1, 2, 3, 0]); // bottom row (y=1): B=1,G=2,R=3
        dib24.extend_from_slice(&[4, 5, 6, 0]); // top row (y=0): B=4,G=5,R=6
        let (_, _, rgba24) = decode_png_to_rgba(&decode_dib_to_png(&dib24).unwrap()).unwrap();
        assert_eq!(&rgba24[0..8], &[6, 5, 4, 255, 3, 2, 1, 255]);

        // 32 bpp BI_RGB with zeroed alpha byte (GDI convention) -> promoted to opaque 255
        let mut dib32 = make_dib_header(40, 1, 1, 32, BI_RGB, 0);
        dib32.extend_from_slice(&[0x10, 0x20, 0x30, 0x00]);
        let (_, _, rgba32) = decode_png_to_rgba(&decode_dib_to_png(&dib32).unwrap()).unwrap();
        assert_eq!(&rgba32[0..4], &[0x30, 0x20, 0x10, 255]);

        // 32 bpp BI_BITFIELDS (BITMAPINFOHEADER 40 bytes + 3 DWORD masks R=0x00FF0000, G=0x0000FF00, B=0x000000FF)
        let mut dib_bf = make_dib_header(40, 1, -1, 32, BI_BITFIELDS, 0);
        dib_bf.extend_from_slice(&0x00FF_0000u32.to_le_bytes());
        dib_bf.extend_from_slice(&0x0000_FF00u32.to_le_bytes());
        dib_bf.extend_from_slice(&0x0000_00FFu32.to_le_bytes());
        dib_bf.extend_from_slice(&0x00AA_BBCCu32.to_le_bytes());
        let (_, _, rgba_bf) = decode_png_to_rgba(&decode_dib_to_png(&dib_bf).unwrap()).unwrap();
        assert_eq!(&rgba_bf[0..4], &[0xAA, 0xBB, 0xCC, 255]);

        // Reject BI_JPEG and BI_PNG
        let mut dib_jpg = make_dib_header(40, 1, 1, 24, BI_JPEG, 0);
        dib_jpg.extend_from_slice(&[0u8; 16]);
        assert!(decode_dib_to_png(&dib_jpg).is_err());

        let mut dib_png = make_dib_header(40, 1, 1, 24, BI_PNG, 0);
        dib_png.extend_from_slice(&[0u8; 16]);
        assert!(decode_dib_to_png(&dib_png).is_err());

        // Reject oversized dimensions (> 4096 or > 8.4 Mpx)
        assert!(decode_dib_to_png(&make_dib_header(40, 4097, 1, 32, BI_RGB, 0)).is_err());
        assert!(decode_dib_to_png(&make_dib_header(40, 4096, 4096, 32, BI_RGB, 0)).is_err());

        // Reject biHeight == i32::MIN and truncated pixel data
        assert!(decode_dib_to_png(&make_dib_header(40, 1, i32::MIN, 32, BI_RGB, 0)).is_err());
        assert!(decode_dib_to_png(&make_dib_header(40, 4, 4, 32, BI_RGB, 0)).is_err());
    }

    #[test]
    fn reencode_png_strips_ancillary_text_chunks() {
        let base_png = encode_rgba_to_png(1, 1, &[12, 34, 56, 255]).unwrap();
        // Inject a tEXt chunk right before IEND (last 12 bytes).
        let text_data = b"Comment\0secret-metadata-payload";
        let mut text_chunk = Vec::new();
        text_chunk.extend_from_slice(&(text_data.len() as u32).to_be_bytes());
        text_chunk.extend_from_slice(b"tEXt");
        text_chunk.extend_from_slice(text_data);
        // Compute valid IEEE CRC32 over "tEXt" + text_data.
        let mut crc: u32 = 0xFFFF_FFFF;
        for &b in &text_chunk[4..] {
            crc ^= u32::from(b);
            for _ in 0..8 {
                if crc & 1 != 0 {
                    crc = (crc >> 1) ^ 0xEDB8_8320;
                } else {
                    crc >>= 1;
                }
            }
        }
        crc ^= 0xFFFF_FFFF;
        text_chunk.extend_from_slice(&crc.to_be_bytes());

        let iend_pos = base_png.len() - 12;
        let mut dirty_png = Vec::new();
        dirty_png.extend_from_slice(&base_png[..iend_pos]);
        dirty_png.extend_from_slice(&text_chunk);
        dirty_png.extend_from_slice(&base_png[iend_pos..]);
        assert!(
            dirty_png
                .windows(b"secret-metadata-payload".len())
                .any(|w| w == b"secret-metadata-payload")
        );

        let clean = reencode_png(&dirty_png).unwrap();
        assert!(
            !clean
                .windows(b"secret-metadata-payload".len())
                .any(|w| w == b"secret-metadata-payload")
        );
        let (w, h, rgba) = decode_png_to_rgba(&clean).unwrap();
        assert_eq!((w, h), (1, 1));
        assert_eq!(rgba, [12, 34, 56, 255]);
    }

    #[test]
    fn on_demand_image_fetch_prefers_png_and_raises_limit_only_while_in_flight() {
        let mut state = CliprdrState::new_with_images(true, true);
        let _ = state.on_svc_pdu(
            &single_svc_pdu(CB_CLIP_CAPS, 0, &build_caps_long_names()),
            false,
        );
        let _ = state.on_svc_pdu(&single_svc_pdu(CB_MONITOR_READY, 0, &[]), false);
        assert_eq!(state.current_pdu_limit(), MAX_CLIPRDR_PDU);

        // Server announces BOTH CF_DIB and "png" (lowercase, id 0xC055).
        let mut fl = Vec::new();
        fl.extend_from_slice(&build_long_format_entry(CF_DIB, ""));
        fl.extend_from_slice(&build_long_format_entry(0xC055, "png"));
        let act = state.on_svc_pdu(&single_svc_pdu(CB_FORMAT_LIST, 0, &fl), false);
        // Must signal ServerClipboardImageOffered, MUST NOT auto-fetch, and limit MUST stay 2 MiB!
        assert!(act.server_image_offered);
        assert_eq!(act.outbound_chunks.len(), 1); // Only CB_FORMAT_LIST_RESPONSE
        assert_eq!(state.current_pdu_limit(), MAX_CLIPRDR_PDU);

        // User explicitly requests the image -> limit rises to 32 MiB and requests 0xC055 ("png")!
        let req_act = state.request_remote_image();
        assert_eq!(state.current_pdu_limit(), MAX_CLIPRDR_IMAGE_PDU);
        let (rt, _, rdata) = unwrap_single_pdu(&req_act.outbound_chunks);
        assert_eq!(rt, CB_FORMAT_DATA_REQUEST);
        assert_eq!(u32::from_le_bytes(rdata[0..4].try_into().unwrap()), 0xC055);

        // Server responds with PNG bytes -> decoded/re-encoded, emitted, and limit drops back to 2 MiB!
        let sample_png = encode_rgba_to_png(2, 1, &[1, 2, 3, 255, 4, 5, 6, 255]).unwrap();
        let resp_chunks = svc_chunks_for(CB_FORMAT_DATA_RESPONSE, CB_RESPONSE_OK, &sample_png);
        let mut got_img = None;
        for c in resp_chunks {
            let a = state.on_svc_pdu(&c, false);
            if let Some(img) = a.server_clipboard_image {
                got_img = Some(img);
            }
        }
        assert!(got_img.is_some());
        assert_eq!(state.current_pdu_limit(), MAX_CLIPRDR_PDU);

        // Verify limit also drops back to 2 MiB if superseded by a new CB_FORMAT_LIST!
        let _ = state.request_remote_image();
        assert_eq!(state.current_pdu_limit(), MAX_CLIPRDR_IMAGE_PDU);
        let act_superseded = state.on_svc_pdu(&single_svc_pdu(CB_FORMAT_LIST, 0, &[]), false);
        assert_eq!(state.current_pdu_limit(), MAX_CLIPRDR_PDU);
        assert!(act_superseded.server_image_cleared);
        assert!(act_superseded.server_image_failed);

        // When only CF_DIB is offered, request_remote_image fetches CF_DIB and decodes it to PNG.
        let dib_fl = build_long_format_entry(CF_DIB, "");
        let act_dib = state.on_svc_pdu(&single_svc_pdu(CB_FORMAT_LIST, 0, &dib_fl), false);
        assert!(act_dib.server_image_offered);
        let req_dib = state.request_remote_image();
        let (_, _, rd) = unwrap_single_pdu(&req_dib.outbound_chunks);
        assert_eq!(u32::from_le_bytes(rd[0..4].try_into().unwrap()), CF_DIB);
        let raw_dib = encode_rgba_to_dib(1, 1, &[99, 88, 77, 255]).unwrap();
        let act_resp = state.on_svc_pdu(
            &single_svc_pdu(CB_FORMAT_DATA_RESPONSE, CB_RESPONSE_OK, &raw_dib),
            false,
        );
        let png = act_resp.server_clipboard_image.expect("DIB decoded to PNG");
        let (_, _, px) = decode_png_to_rgba(&png).unwrap();
        assert_eq!(px, [99, 88, 77, 255]);
        assert_eq!(state.current_pdu_limit(), MAX_CLIPRDR_PDU);
    }

    #[test]
    fn outbound_image_announce_responds_to_png_and_cf_dib_and_blocks_view_only() {
        let mut state = CliprdrState::new_with_images(true, true);
        let _ = state.on_svc_pdu(
            &single_svc_pdu(CB_CLIP_CAPS, 0, &build_caps_long_names()),
            false,
        );
        let _ = state.on_svc_pdu(&single_svc_pdu(CB_MONITOR_READY, 0, &[]), false);

        let png: Arc<[u8]> = Arc::from(encode_rgba_to_png(2, 2, &[200u8; 16]).unwrap());

        // View-only must block outbound image.
        assert!(
            state
                .set_local_clipboard_image(Arc::clone(&png), true)
                .outbound_chunks
                .is_empty()
        );

        // Interactive mode announces CLIENT_FMT_PNG + CF_DIB.
        let ann = state.set_local_clipboard_image(Arc::clone(&png), false);
        let (t, _, body) = unwrap_single_pdu(&ann.outbound_chunks);
        assert_eq!(t, CB_FORMAT_LIST);
        assert_eq!(
            u32::from_le_bytes(body[0..4].try_into().unwrap()),
            CLIENT_FMT_PNG
        );

        // Server acknowledges the format list.
        let _ = state.on_svc_pdu(
            &single_svc_pdu(CB_FORMAT_LIST_RESPONSE, CB_RESPONSE_OK, &[]),
            false,
        );

        // Server requests PNG -> CB_RESPONSE_OK with clean PNG bytes.
        let act_png = state.on_svc_pdu(
            &single_svc_pdu(CB_FORMAT_DATA_REQUEST, 0, &CLIENT_FMT_PNG.to_le_bytes()),
            false,
        );
        let (rt1, rf1, d1) = unwrap_single_pdu(&act_png.outbound_chunks);
        assert_eq!((rt1, rf1), (CB_FORMAT_DATA_RESPONSE, CB_RESPONSE_OK));
        let (w1, h1, _) = decode_png_to_rgba(&d1).unwrap();
        assert_eq!((w1, h1), (2, 2));

        // Server requests CF_DIB -> CB_RESPONSE_OK with valid 32bpp bottom-up DIB.
        let act_dib = state.on_svc_pdu(
            &single_svc_pdu(CB_FORMAT_DATA_REQUEST, 0, &CF_DIB.to_le_bytes()),
            false,
        );
        let (rt2, rf2, d2) = unwrap_single_pdu(&act_dib.outbound_chunks);
        assert_eq!((rt2, rf2), (CB_FORMAT_DATA_RESPONSE, CB_RESPONSE_OK));
        let roundtrip_png = decode_dib_to_png(&d2).unwrap();
        let (w2, h2, rgba2) = decode_png_to_rgba(&roundtrip_png).unwrap();
        assert_eq!((w2, h2), (2, 2));
        assert_eq!(rgba2, [200u8; 16]);
    }

    #[test]
    fn oversized_or_compressed_image_response_resets_limit_and_reports_failure() {
        let mut state = CliprdrState::new_with_images(true, true);
        let _ = state.on_svc_pdu(
            &single_svc_pdu(CB_CLIP_CAPS, 0, &build_caps_long_names()),
            false,
        );
        let _ = state.on_svc_pdu(&single_svc_pdu(CB_MONITOR_READY, 0, &[]), false);

        let png_fl = build_long_format_entry(0xC055, "PNG");
        let act_offer = state.on_svc_pdu(&single_svc_pdu(CB_FORMAT_LIST, 0, &png_fl), false);
        assert!(act_offer.server_image_offered);

        // 1. Oversized (> 32 MiB) chunk while image fetch is in flight -> Discarded!
        let _ = state.request_remote_image();
        assert_eq!(state.current_pdu_limit(), MAX_CLIPRDR_IMAGE_PDU);
        let mut oversized = Vec::new();
        oversized.extend_from_slice(&((MAX_CLIPRDR_IMAGE_PDU as u32) + 1024).to_le_bytes());
        oversized.extend_from_slice(&(CHANNEL_FLAG_FIRST | CHANNEL_FLAG_LAST).to_le_bytes());
        oversized.extend_from_slice(&[0xAB; 16]);
        let act_over = state.on_svc_pdu(&oversized, false);
        assert!(act_over.server_image_failed);
        assert_eq!(state.current_pdu_limit(), MAX_CLIPRDR_PDU);
        assert!(state.in_flight_format.is_none());

        // 2. Compressed chunk while image fetch is in flight -> Discarded!
        let _ = state.request_remote_image();
        assert_eq!(state.current_pdu_limit(), MAX_CLIPRDR_IMAGE_PDU);
        let mut compressed = Vec::new();
        compressed.extend_from_slice(&16u32.to_le_bytes());
        compressed.extend_from_slice(
            &(CHANNEL_FLAG_FIRST | CHANNEL_FLAG_LAST | CHANNEL_FLAG_COMPRESSED).to_le_bytes(),
        );
        compressed.extend_from_slice(&[0xCD; 16]);
        let act_comp = state.on_svc_pdu(&compressed, false);
        assert!(act_comp.server_image_failed);
        assert_eq!(state.current_pdu_limit(), MAX_CLIPRDR_PDU);
        assert!(state.in_flight_format.is_none());
    }

    #[test]
    fn failed_or_corrupt_image_response_and_unavailable_request_emit_failure() {
        let mut state = CliprdrState::new_with_images(true, true);
        let _ = state.on_svc_pdu(
            &single_svc_pdu(CB_CLIP_CAPS, 0, &build_caps_long_names()),
            false,
        );
        let _ = state.on_svc_pdu(&single_svc_pdu(CB_MONITOR_READY, 0, &[]), false);

        // Requesting when nothing is offered must report failed + cleared immediately.
        let act_none = state.request_remote_image();
        assert!(act_none.server_image_failed);
        assert!(act_none.server_image_cleared);
        assert!(act_none.outbound_chunks.is_empty());

        // Offer PNG, request it, server answers CB_RESPONSE_FAIL.
        let png_fl = build_long_format_entry(0xC055, "PNG");
        let _ = state.on_svc_pdu(&single_svc_pdu(CB_FORMAT_LIST, 0, &png_fl), false);
        let _ = state.request_remote_image();
        assert_eq!(state.current_pdu_limit(), MAX_CLIPRDR_IMAGE_PDU);
        let act_fail = state.on_svc_pdu(
            &single_svc_pdu(CB_FORMAT_DATA_RESPONSE, CB_RESPONSE_FAIL, &[]),
            false,
        );
        assert!(act_fail.server_image_failed);
        assert!(act_fail.server_clipboard_image.is_none());
        assert_eq!(state.current_pdu_limit(), MAX_CLIPRDR_PDU);

        // Request again, server answers CB_RESPONSE_OK with corrupt PNG bytes.
        let _ = state.request_remote_image();
        assert_eq!(state.current_pdu_limit(), MAX_CLIPRDR_IMAGE_PDU);
        let act_bad_png = state.on_svc_pdu(
            &single_svc_pdu(CB_FORMAT_DATA_RESPONSE, CB_RESPONSE_OK, b"not-a-png"),
            false,
        );
        assert!(act_bad_png.server_image_failed);
        assert!(act_bad_png.server_clipboard_image.is_none());
        assert_eq!(state.current_pdu_limit(), MAX_CLIPRDR_PDU);

        // Offer CF_DIB, request it, server answers CB_RESPONSE_OK with corrupt DIB bytes.
        let dib_fl = build_long_format_entry(CF_DIB, "");
        let _ = state.on_svc_pdu(&single_svc_pdu(CB_FORMAT_LIST, 0, &dib_fl), false);
        let _ = state.request_remote_image();
        let act_bad_dib = state.on_svc_pdu(
            &single_svc_pdu(CB_FORMAT_DATA_RESPONSE, CB_RESPONSE_OK, &[0xFF; 20]),
            false,
        );
        assert!(act_bad_dib.server_image_failed);
        assert!(act_bad_dib.server_clipboard_image.is_none());
        assert_eq!(state.current_pdu_limit(), MAX_CLIPRDR_PDU);
    }

    #[test]
    fn non_image_format_list_clears_offer_and_local_clipboard_clears_inflight_and_pending() {
        let mut state = CliprdrState::new_with_images(true, true);
        let _ = state.on_svc_pdu(
            &single_svc_pdu(CB_CLIP_CAPS, 0, &build_caps_long_names()),
            false,
        );
        let _ = state.on_svc_pdu(&single_svc_pdu(CB_MONITOR_READY, 0, &[]), false);

        // Server offers image, then sends text-only format list -> server_image_cleared = true.
        let dib_fl = build_long_format_entry(CF_DIB, "");
        let _ = state.on_svc_pdu(&single_svc_pdu(CB_FORMAT_LIST, 0, &dib_fl), false);
        let text_fl = build_long_format_entry(CF_UNICODETEXT, "");
        let act_clear = state.on_svc_pdu(&single_svc_pdu(CB_FORMAT_LIST, 0, &text_fl), false);
        assert!(act_clear.server_image_cleared);
        assert!(!act_clear.server_image_offered);
        // Complete the auto-fetched text response.
        let _ = state.on_svc_pdu(
            &single_svc_pdu(CB_FORMAT_DATA_RESPONSE, CB_RESPONSE_OK, &[0, 0]),
            false,
        );

        // Server offers BOTH text and image -> text fetch is in flight; user queues image fetch
        // into pending_format; then local clipboard text takes ownership!
        let mut both_fl = build_long_format_entry(CF_UNICODETEXT, "");
        both_fl.extend_from_slice(&build_long_format_entry(CF_DIB, ""));
        let _ = state.on_svc_pdu(&single_svc_pdu(CB_FORMAT_LIST, 0, &both_fl), false);
        assert!(state.in_flight_format.is_some());
        let _ = state.request_remote_image();
        assert!(state.pending_format.is_some());

        let act_local_text = state.set_local_clipboard("local text", false);
        assert!(act_local_text.server_image_cleared);
        assert!(act_local_text.server_image_failed);
        assert!(state.in_flight_format.is_none());
        assert!(state.pending_format.is_none());
        assert_eq!(state.current_pdu_limit(), MAX_CLIPRDR_PDU);

        // Even if a late CB_FORMAT_DATA_RESPONSE arrives for the old text request, the cleared
        // pending image MUST NOT re-raise the 32 MiB cap!
        let _ = state.on_svc_pdu(
            &single_svc_pdu(CB_FORMAT_DATA_RESPONSE, CB_RESPONSE_OK, &[0, 0]),
            false,
        );
        assert_eq!(state.current_pdu_limit(), MAX_CLIPRDR_PDU);

        // Repeat with set_local_clipboard_image while a pending image is queued.
        let _ = state.on_svc_pdu(&single_svc_pdu(CB_FORMAT_LIST, 0, &both_fl), false);
        let _ = state.request_remote_image();
        let local_png: Arc<[u8]> = Arc::from(encode_rgba_to_png(1, 1, &[1, 2, 3, 255]).unwrap());
        let act_local_img = state.set_local_clipboard_image(local_png, false);
        assert!(act_local_img.server_image_cleared);
        assert!(act_local_img.server_image_failed);
        assert!(state.in_flight_format.is_none());
        assert!(state.pending_format.is_none());
        assert_eq!(state.current_pdu_limit(), MAX_CLIPRDR_PDU);
    }

    #[test]
    fn disable_and_deactivation_clear_inflight_image_and_reset_limit() {
        let mut state = CliprdrState::new_with_images(true, true);
        let _ = state.on_svc_pdu(
            &single_svc_pdu(CB_CLIP_CAPS, 0, &build_caps_long_names()),
            false,
        );
        let _ = state.on_svc_pdu(&single_svc_pdu(CB_MONITOR_READY, 0, &[]), false);

        // Start an image fetch -> limit is 32 MiB.
        let dib_fl = build_long_format_entry(CF_DIB, "");
        let _ = state.on_svc_pdu(&single_svc_pdu(CB_FORMAT_LIST, 0, &dib_fl), false);
        let _ = state.request_remote_image();
        assert_eq!(state.current_pdu_limit(), MAX_CLIPRDR_IMAGE_PDU);

        // on_deactivated resets limit to 2 MiB, clears in_flight_format, and fails the fetch.
        let act_deact = state.on_deactivated();
        assert!(act_deact.server_image_failed);
        assert!(state.in_flight_format.is_none());
        assert_eq!(state.current_pdu_limit(), MAX_CLIPRDR_PDU);

        // Start another image fetch, then disable clipboard -> clears in_flight_format + resets limit.
        let _ = state.request_remote_image();
        assert_eq!(state.current_pdu_limit(), MAX_CLIPRDR_IMAGE_PDU);
        let act_dis = state.set_enabled(false);
        assert!(act_dis.server_image_cleared);
        assert!(act_dis.server_image_failed);
        assert!(state.in_flight_format.is_none());
        assert!(state.pending_format.is_none());
        assert_eq!(state.current_pdu_limit(), MAX_CLIPRDR_PDU);
    }
}
