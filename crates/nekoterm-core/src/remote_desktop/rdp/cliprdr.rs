//! Pure-Rust RDP Clipboard Virtual Channel (`CLIPRDR`, MS-RDPECLIP) over a Static Virtual
//! Channel (`cliprdr\0`).
//!
//! Safety properties:
//! - Text-only (`CF_UNICODETEXT = 13`, fallback `CF_TEXT = 1`); non-text formats (images,
//!   files, HTML) are never requested.
//! - Strictly bounded SVC reassembly (`MAX_CLIPRDR_PDU = 2 * MAX_CLIPBOARD_BYTES + 64`).
//! - At most one in-flight `CB_FORMAT_DATA_REQUEST` at a time, coalescing newer format
//!   announcements into a single pending slot so requests never pile up.
//! - Enforces `view_only`: ignores outbound `ClientClipboard` and answers `CB_RESPONSE_FAIL`
//!   to any server `CB_FORMAT_DATA_REQUEST`.
//! - Sanitizes all incoming remote clipboard text via [`sanitize_clipboard`].

use crate::remote_desktop::{MAX_CLIPBOARD_BYTES, sanitize_clipboard};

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

/// Maximum reassembled CLIPRDR PDU size (`2 * MAX_CLIPBOARD_BYTES + 64`).
pub const MAX_CLIPRDR_PDU: usize = 2 * MAX_CLIPBOARD_BYTES + 64;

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

// MS-RDPECLIP capabilities
const CB_CAPSTYPE_GENERAL: u16 = 0x0001;
const CB_CAPS_VERSION_2: u32 = 0x0000_0002;
const CB_USE_LONG_FORMAT_NAMES: u32 = 0x0000_0002;

// Standard Windows clipboard text formats
const CF_TEXT: u32 = 1;
const CF_UNICODETEXT: u32 = 13;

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

/// Bounded Static Virtual Channel reassembler shared by `cliprdr` and `drdynvc`.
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

    /// Feed one MCS SendDataIndication SVC payload (`CHANNEL_PDU_HEADER` + chunk bytes).
    /// Returns `Some(complete_pdu)` when a valid PDU completes, or `None` while buffering or
    /// when discarding an oversized/malformed sequence.
    pub fn push_chunk(&mut self, svc_pdu: &[u8]) -> Option<Vec<u8>> {
        if svc_pdu.len() < 8 {
            return None;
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
            self.expected_len = 0;
            self.active = false;
            self.discarding = !is_last;
            return None;
        }

        if is_first {
            self.buf.clear();
            if total_len > self.max_len || data.len() > self.max_len || data.len() > total_len {
                self.expected_len = 0;
                self.active = false;
                self.discarding = !is_last;
                return None;
            }
            self.expected_len = total_len;
            self.discarding = false;
            if is_last {
                self.active = false;
                return Some(data.to_vec());
            }
            self.buf.reserve(total_len.min(self.max_len));
            self.buf.extend_from_slice(data);
            self.active = true;
            return None;
        }

        if self.discarding {
            if is_last {
                self.discarding = false;
            }
            return None;
        }

        if !self.active {
            return None;
        }

        let limit = self.expected_len.min(self.max_len);
        if self.buf.len().saturating_add(data.len()) > limit {
            self.buf.clear();
            self.expected_len = 0;
            self.active = false;
            self.discarding = !is_last;
            return None;
        }
        self.buf.extend_from_slice(data);

        if is_last {
            self.active = false;
            self.expected_len = 0;
            let done = std::mem::take(&mut self.buf);
            return Some(done);
        }
        None
    }
}

/// Actions produced by [`CliprdrState`] for the RDP session loop.
#[derive(Debug, Default)]
pub struct CliprdrActions {
    /// Outbound SVC chunks ready to wrap in MCS SendDataRequest on the `cliprdr` channel.
    pub outbound_chunks: Vec<Vec<u8>>,
    /// Sanitized clipboard text received from the server (if any).
    pub server_clipboard: Option<String>,
}

/// Pure-Rust `MS-RDPECLIP` state machine.
#[derive(Debug)]
pub struct CliprdrState {
    reassembler: SvcReassembler,
    enabled: bool,
    ready: bool,
    use_long_names: bool,
    in_flight_format: Option<u32>,
    pending_format: Option<u32>,
    local_text: Option<String>,
}

impl CliprdrState {
    pub fn new(enabled: bool) -> Self {
        Self {
            reassembler: SvcReassembler::new(MAX_CLIPRDR_PDU),
            enabled,
            ready: false,
            use_long_names: false,
            in_flight_format: None,
            pending_format: None,
            local_text: None,
        }
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            self.local_text = None;
            self.pending_format = None;
        }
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

    fn parse_format_list_preferred_text(&self, data: &[u8]) -> Option<u32> {
        let mut has_unicode = false;
        let mut has_ansi = false;

        if self.use_long_names {
            let mut pos = 0usize;
            while pos + 6 <= data.len() {
                let fmt_id =
                    u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]);
                pos += 4;
                if fmt_id == CF_UNICODETEXT {
                    has_unicode = true;
                } else if fmt_id == CF_TEXT {
                    has_ansi = true;
                }
                // Advance past UTF-16LE NUL terminator.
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
            }
        } else {
            // Short format names: fixed 36-byte entries (4-byte formatId + 32-byte name).
            for entry in data.as_chunks::<36>().0 {
                let fmt_id = u32::from_le_bytes([entry[0], entry[1], entry[2], entry[3]]);
                if fmt_id == CF_UNICODETEXT {
                    has_unicode = true;
                } else if fmt_id == CF_TEXT {
                    has_ansi = true;
                }
            }
        }

        if has_unicode {
            Some(CF_UNICODETEXT)
        } else if has_ansi {
            Some(CF_TEXT)
        } else {
            None
        }
    }

    /// Process an incoming MCS payload on the `cliprdr` Static Virtual Channel.
    pub fn on_svc_pdu(&mut self, svc_pdu: &[u8], view_only: bool) -> CliprdrActions {
        let mut actions = CliprdrActions::default();
        let Some(pdu) = self.reassembler.push_chunk(svc_pdu) else {
            return actions;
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
                // Reset any in-flight/pending format state across rdpclip.exe restarts / UAC.
                self.in_flight_format = None;
                self.pending_format = None;
                let caps = self.encode_caps();
                self.push_outbound(&mut actions, CB_CLIP_CAPS, 0, &caps);
                // Complete initialization with an empty Format List.
                self.push_outbound(&mut actions, CB_FORMAT_LIST, 0, &[]);
                self.ready = true;
            }
            CB_FORMAT_LIST => {
                // Always acknowledge Format List per MS-RDPECLIP §3.1.5.2.1.
                self.push_outbound(&mut actions, CB_FORMAT_LIST_RESPONSE, CB_RESPONSE_OK, &[]);
                if self.enabled
                    && let Some(fmt) = self.parse_format_list_preferred_text(data)
                {
                    if self.in_flight_format.is_none() {
                        self.in_flight_format = Some(fmt);
                        self.push_outbound(
                            &mut actions,
                            CB_FORMAT_DATA_REQUEST,
                            0,
                            &fmt.to_le_bytes(),
                        );
                    } else {
                        // Coalesce into single pending request slot.
                        self.pending_format = Some(fmt);
                    }
                }
            }
            CB_FORMAT_DATA_RESPONSE => {
                let requested = self.in_flight_format.take();
                if self.enabled
                    && (msg_flags & CB_RESPONSE_OK) != 0
                    && let Some(fmt) = requested
                {
                    let decoded = match fmt {
                        CF_UNICODETEXT => decode_cf_unicodetext(data),
                        CF_TEXT => decode_cf_text(data),
                        _ => None,
                    };
                    if let Some(raw) = decoded {
                        let normalized = normalize_incoming_newlines(&raw);
                        let clean = sanitize_clipboard(&normalized);
                        actions.server_clipboard = Some(clean);
                    }
                }
                if self.enabled
                    && let Some(next_fmt) = self.pending_format.take()
                {
                    self.in_flight_format = Some(next_fmt);
                    self.push_outbound(
                        &mut actions,
                        CB_FORMAT_DATA_REQUEST,
                        0,
                        &next_fmt.to_le_bytes(),
                    );
                }
            }
            CB_FORMAT_DATA_REQUEST => {
                if view_only || !self.enabled || data.len() < 4 {
                    self.push_outbound(
                        &mut actions,
                        CB_FORMAT_DATA_RESPONSE,
                        CB_RESPONSE_FAIL,
                        &[],
                    );
                    return actions;
                }
                let fmt = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                let Some(text) = &self.local_text else {
                    self.push_outbound(
                        &mut actions,
                        CB_FORMAT_DATA_RESPONSE,
                        CB_RESPONSE_FAIL,
                        &[],
                    );
                    return actions;
                };
                match fmt {
                    CF_UNICODETEXT => {
                        let encoded = encode_cf_unicodetext(text);
                        self.push_outbound(
                            &mut actions,
                            CB_FORMAT_DATA_RESPONSE,
                            CB_RESPONSE_OK,
                            &encoded,
                        );
                    }
                    CF_TEXT => {
                        let encoded = encode_cf_text(text);
                        self.push_outbound(
                            &mut actions,
                            CB_FORMAT_DATA_RESPONSE,
                            CB_RESPONSE_OK,
                            &encoded,
                        );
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
            CB_FORMAT_LIST_RESPONSE => {}
            _ => {}
        }

        actions
    }

    /// Announce new local clipboard text to the server (`ClientClipboard` command).
    ///
    /// Strictly ignored when `view_only`, disabled, or before `CB_MONITOR_READY`.
    pub fn set_local_clipboard(&mut self, text: &str, view_only: bool) -> Vec<Vec<u8>> {
        if view_only || !self.enabled || !self.ready {
            return Vec::new();
        }
        let normalized = normalize_outgoing_crlf(text);
        self.local_text = Some(normalized);
        let fmt_list = self.encode_text_format_list();
        let pdu = Self::encode_pdu(CB_FORMAT_LIST, 0, &fmt_list);
        chunk_svc_pdu(&pdu, CHANNEL_FLAG_SHOW_PROTOCOL)
    }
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

    fn unwrap_single_pdu(chunks: &[Vec<u8>]) -> (u16, u16, Vec<u8>) {
        let mut r = SvcReassembler::new(MAX_CLIPRDR_PDU);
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
    fn client_to_server_and_view_only_refusal() {
        let mut state = CliprdrState::new(true);
        let _ = state.on_svc_pdu(&single_svc_pdu(CB_MONITOR_READY, 0, &[]), false);

        // View-only ignores outbound clipboard
        assert!(state.set_local_clipboard("secret", true).is_empty());

        // Interactive mode announces formats with CRLF normalization
        let chunks = state.set_local_clipboard("line1\nline2", false);
        assert!(!chunks.is_empty());
        let (t, _, _) = unwrap_single_pdu(&chunks);
        assert_eq!(t, CB_FORMAT_LIST);

        // Server requests CF_UNICODETEXT while view_only = true -> CB_RESPONSE_FAIL
        let act_vo = state.on_svc_pdu(
            &single_svc_pdu(CB_FORMAT_DATA_REQUEST, 0, &CF_UNICODETEXT.to_le_bytes()),
            true,
        );
        let (rt, rf, rdata) = unwrap_single_pdu(&act_vo.outbound_chunks);
        assert_eq!((rt, rf), (CB_FORMAT_DATA_RESPONSE, CB_RESPONSE_FAIL));
        assert!(rdata.is_empty());

        // Server requests CF_UNICODETEXT while interactive -> CB_RESPONSE_OK with UTF-16LE CRLF + NUL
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
}
