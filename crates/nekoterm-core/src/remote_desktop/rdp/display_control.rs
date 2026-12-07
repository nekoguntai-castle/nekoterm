//! Pure-Rust Dynamic Virtual Channel (`drdynvc`, MS-RDPEDYC) multiplexer and Display Control
//! (`Microsoft::Windows::RDS::DisplayControl`, MS-RDPEDISP) state machine for live RDP desktop
//! resizing.
//!
//! Safety properties:
//! - Accepts only `"Microsoft::Windows::RDS::DisplayControl"` with `STATUS_SUCCESS`; refuses
//!   all other DVC creation requests cleanly with `STATUS_UNSUCCESSFUL`.
//! - Strictly bounded SVC and DVC reassembly (`MAX_DVC_PDU = 64 KiB`).
//! - Clamps requested display dimensions to `[200, 4096]`, enforces even width (`w & !1`), and
//!   preserves aspect ratio within `min(server_max_area, MAX_FB_PIXELS)`.
//! - Graceful no-op when `view_only` or when the server does not support DisplayControl.

use super::cliprdr::{SvcReassembler, chunk_svc_pdu};
use crate::remote_desktop::framebuffer::{MAX_FB_HEIGHT, MAX_FB_PIXELS, MAX_FB_WIDTH};

/// Static Virtual Channel name registered in `CS_NET`.
pub const DRDYNVC_CHANNEL_NAME: [u8; 8] = *b"drdynvc\0";
/// `CS_NET` channel options (`INITIALIZED | ENCRYPT_RDP`, uncompressed).
pub const DRDYNVC_CHANNEL_OPTIONS: u32 = 0xC000_0000;

/// Target DVC name for MS-RDPEDISP.
pub const DISPLAY_CONTROL_DVC_NAME: &str = "Microsoft::Windows::RDS::DisplayControl";

/// Maximum reassembled DVC PDU size (64 KiB).
pub const MAX_DVC_PDU: usize = 65_536;

/// Minimum dimension permitted by MS-RDPEDISP §2.2.2.2.1.
pub const MIN_DISPLAY_DIM: u16 = 200;

// MS-RDPEDYC commands
const DYNVC_CMD_CREATE: u8 = 0x01;
const DYNVC_CMD_DATA_FIRST: u8 = 0x02;
const DYNVC_CMD_DATA: u8 = 0x03;
const DYNVC_CMD_CLOSE: u8 = 0x04;
const DYNVC_CMD_CAPABILITY: u8 = 0x05;

// NTSTATUS codes for DYNVC_CREATE_RSP
const STATUS_SUCCESS: u32 = 0x0000_0000;
const STATUS_UNSUCCESSFUL: u32 = 0xC000_0001;

// MS-RDPEDISP PDU types
const DISPLAYCONTROL_PDU_TYPE_MONITOR_LAYOUT: u32 = 0x0000_0002;
const DISPLAYCONTROL_PDU_TYPE_CAPS: u32 = 0x0000_0005;
const DISPLAYCONTROL_MONITOR_PRIMARY: u32 = 0x0000_0001;

/// Align and clamp requested display dimensions for MS-RDPEDISP:
/// - Clamp width and height to `[200, 4096]`.
/// - Force width to be even (`w & !1`), staying `>= 200`.
/// - Preserve aspect ratio if `w * h > min(server_max_area, MAX_FB_PIXELS)`.
pub fn align_display_dimensions(w: u16, h: u16, server_max_area: usize) -> (u16, u16) {
    let mut cw = (w.clamp(MIN_DISPLAY_DIM, MAX_FB_WIDTH) & !1).max(MIN_DISPLAY_DIM);
    let mut ch = h.clamp(MIN_DISPLAY_DIM, MAX_FB_HEIGHT);

    let min_area = usize::from(MIN_DISPLAY_DIM) * usize::from(MIN_DISPLAY_DIM);
    let max_area = server_max_area.min(MAX_FB_PIXELS).max(min_area);

    if usize::from(cw) * usize::from(ch) > max_area {
        let scale = (max_area as f64 / (f64::from(cw) * f64::from(ch))).sqrt();
        cw = ((f64::from(cw) * scale).floor() as u16).clamp(MIN_DISPLAY_DIM, MAX_FB_WIDTH) & !1;
        cw = cw.max(MIN_DISPLAY_DIM);
        ch = ((f64::from(ch) * scale).floor() as u16).clamp(MIN_DISPLAY_DIM, MAX_FB_HEIGHT);
        while usize::from(cw) * usize::from(ch) > max_area {
            if ch > MIN_DISPLAY_DIM {
                ch -= 1;
            } else if cw >= MIN_DISPLAY_DIM + 2 {
                cw -= 2;
            } else {
                break;
            }
        }
    }
    (cw, ch)
}

/// Actions produced by [`DisplayControlState`] for the RDP session loop.
#[derive(Debug, Default)]
pub struct DisplayControlActions {
    /// Outbound SVC chunks ready to wrap in MCS SendDataRequest on the `drdynvc` channel.
    pub outbound_chunks: Vec<Vec<u8>>,
    /// Support state change to emit as `RemoteDesktopEvent::DynamicResizeSupported(bool)`.
    pub support_changed: Option<bool>,
}

/// Pure-Rust `drdynvc` + `MS-RDPEDISP` state machine.
#[derive(Debug)]
pub struct DisplayControlState {
    svc_reassembler: SvcReassembler,
    display_channel_id: Option<u32>,
    dvc_reassembly: Vec<u8>,
    dvc_expected_len: usize,
    dvc_reassembling: bool,
    dvc_discard_remaining: usize,
    supported: bool,
    max_area: usize,
    current_size: (u16, u16),
    in_flight_size: Option<(u16, u16)>,
    pending_resize: Option<(u16, u16)>,
}

impl DisplayControlState {
    pub fn new(initial_w: u16, initial_h: u16) -> Self {
        Self {
            svc_reassembler: SvcReassembler::new(MAX_DVC_PDU),
            display_channel_id: None,
            dvc_reassembly: Vec::new(),
            dvc_expected_len: 0,
            dvc_reassembling: false,
            dvc_discard_remaining: 0,
            supported: false,
            max_area: MAX_FB_PIXELS,
            current_size: (initial_w, initial_h),
            in_flight_size: None,
            pending_resize: None,
        }
    }

    pub fn is_supported(&self) -> bool {
        self.supported
    }

    /// Record a resize request that arrived while the session is in Deactivation-Reactivation.
    pub fn queue_pending_resize(&mut self, w: u16, h: u16) {
        self.pending_resize = Some((w, h));
    }

    /// Notify that the server finished a Deactivation-Reactivation resize to `(w, h)`.
    /// Returns outbound chunks if a coalesced pending resize now needs to be sent.
    pub fn on_resized(&mut self, w: u16, h: u16, view_only: bool) -> Vec<Vec<u8>> {
        self.current_size = (w, h);
        self.in_flight_size = None;
        if let Some((pw, ph)) = self.pending_resize.take() {
            return self.request_resize(pw, ph, view_only);
        }
        Vec::new()
    }

    /// Request a desktop resize via `DISPLAYCONTROL_MONITOR_LAYOUT_PDU`.
    ///
    /// Returns outbound SVC chunks, or an empty `Vec` if `view_only`, unsupported, or
    /// deduplicated against the current/in-flight size.
    pub fn request_resize(&mut self, w: u16, h: u16, view_only: bool) -> Vec<Vec<u8>> {
        if view_only || !self.supported {
            return Vec::new();
        }
        let Some(chan_id) = self.display_channel_id else {
            return Vec::new();
        };
        let aligned = align_display_dimensions(w, h, self.max_area);
        if aligned == self.current_size {
            self.in_flight_size = None;
            return Vec::new();
        }
        if Some(aligned) == self.in_flight_size {
            return Vec::new();
        }
        self.in_flight_size = Some(aligned);

        // DISPLAYCONTROL_MONITOR_LAYOUT_PDU (56 bytes total)
        let mut body = Vec::with_capacity(56);
        body.extend_from_slice(&DISPLAYCONTROL_PDU_TYPE_MONITOR_LAYOUT.to_le_bytes());
        body.extend_from_slice(&56u32.to_le_bytes()); // length
        body.extend_from_slice(&40u32.to_le_bytes()); // MonitorLayoutSize
        body.extend_from_slice(&1u32.to_le_bytes()); // NumMonitors = 1
        // DISPLAYCONTROL_MONITOR_LAYOUT (40 bytes)
        body.extend_from_slice(&DISPLAYCONTROL_MONITOR_PRIMARY.to_le_bytes());
        body.extend_from_slice(&0i32.to_le_bytes()); // Left
        body.extend_from_slice(&0i32.to_le_bytes()); // Top
        body.extend_from_slice(&u32::from(aligned.0).to_le_bytes()); // Width
        body.extend_from_slice(&u32::from(aligned.1).to_le_bytes()); // Height
        body.extend_from_slice(&0u32.to_le_bytes()); // PhysicalWidth
        body.extend_from_slice(&0u32.to_le_bytes()); // PhysicalHeight
        body.extend_from_slice(&0u32.to_le_bytes()); // Orientation (landscape)
        body.extend_from_slice(&100u32.to_le_bytes()); // DesktopScaleFactor
        body.extend_from_slice(&100u32.to_le_bytes()); // DeviceScaleFactor

        let dvc_pdu = encode_dvc_data(chan_id, &body);
        chunk_svc_pdu(&dvc_pdu, 0)
    }

    /// Process an incoming MCS payload on the `drdynvc` Static Virtual Channel.
    pub fn on_svc_pdu(&mut self, svc_pdu: &[u8]) -> DisplayControlActions {
        let mut actions = DisplayControlActions::default();
        let Some(dvc) = self.svc_reassembler.push_chunk(svc_pdu) else {
            return actions;
        };
        if dvc.is_empty() {
            return actions;
        }
        let hdr = dvc[0];
        let cmd = (hdr >> 4) & 0x0F;
        let sp = (hdr >> 2) & 0x03;
        let cb_id = hdr & 0x03;

        match cmd {
            DYNVC_CMD_CAPABILITY => {
                // Reply with v2 (or v1 if server only advertised v1) Capabilities Response.
                let srv_ver = if dvc.len() >= 4 {
                    u16::from_le_bytes([dvc[2], dvc[3]])
                } else {
                    2
                };
                let ver = srv_ver.clamp(1, 2);
                let mut rsp = Vec::with_capacity(4);
                rsp.push(DYNVC_CMD_CAPABILITY << 4);
                rsp.push(0x00);
                rsp.extend_from_slice(&ver.to_le_bytes());
                actions.outbound_chunks.extend(chunk_svc_pdu(&rsp, 0));
            }
            DYNVC_CMD_CREATE => {
                let mut pos = 1usize;
                let Some(chan_id) = read_var_u32(&dvc, &mut pos, cb_id) else {
                    return actions;
                };
                let name_slice = &dvc[pos..];
                let nul = name_slice
                    .iter()
                    .position(|&b| b == 0)
                    .unwrap_or(name_slice.len());
                let name = std::str::from_utf8(&name_slice[..nul]).unwrap_or("");

                let status = if name == DISPLAY_CONTROL_DVC_NAME {
                    self.display_channel_id = Some(chan_id);
                    self.dvc_reassembly.clear();
                    self.dvc_reassembling = false;
                    self.dvc_discard_remaining = 0;
                    self.in_flight_size = None;
                    self.pending_resize = None;
                    if self.supported {
                        self.supported = false;
                        actions.support_changed = Some(false);
                    }
                    STATUS_SUCCESS
                } else {
                    STATUS_UNSUCCESSFUL
                };
                let rsp = encode_dvc_create_rsp(chan_id, status);
                actions.outbound_chunks.extend(chunk_svc_pdu(&rsp, 0));
            }
            DYNVC_CMD_DATA_FIRST => {
                let mut pos = 1usize;
                let Some(chan_id) = read_var_u32(&dvc, &mut pos, cb_id) else {
                    return actions;
                };
                if Some(chan_id) != self.display_channel_id {
                    return actions;
                }
                let Some(total_len) = read_var_u32(&dvc, &mut pos, sp) else {
                    return actions;
                };
                let total_len = total_len as usize;
                let chunk = &dvc[pos..];
                self.dvc_discard_remaining = 0;
                if total_len > MAX_DVC_PDU || chunk.len() > MAX_DVC_PDU {
                    self.dvc_reassembly.clear();
                    self.dvc_reassembling = false;
                    self.dvc_discard_remaining = total_len.saturating_sub(chunk.len());
                    return actions;
                }
                self.dvc_reassembly.clear();
                self.dvc_reassembly.extend_from_slice(chunk);
                self.dvc_expected_len = total_len;
                if self.dvc_reassembly.len() >= total_len {
                    self.dvc_reassembling = false;
                    let msg = std::mem::take(&mut self.dvc_reassembly);
                    self.handle_display_control_pdu(&msg, &mut actions);
                } else {
                    self.dvc_reassembling = true;
                }
            }
            DYNVC_CMD_DATA => {
                let mut pos = 1usize;
                let Some(chan_id) = read_var_u32(&dvc, &mut pos, cb_id) else {
                    return actions;
                };
                if Some(chan_id) != self.display_channel_id {
                    return actions;
                }
                let chunk = &dvc[pos..];
                if self.dvc_discard_remaining > 0 {
                    self.dvc_discard_remaining =
                        self.dvc_discard_remaining.saturating_sub(chunk.len());
                    return actions;
                }
                if self.dvc_reassembling {
                    let next_len = self.dvc_reassembly.len().saturating_add(chunk.len());
                    if next_len > MAX_DVC_PDU {
                        self.dvc_discard_remaining = self.dvc_expected_len.saturating_sub(next_len);
                        self.dvc_reassembly.clear();
                        self.dvc_reassembling = false;
                        return actions;
                    }
                    self.dvc_reassembly.extend_from_slice(chunk);
                    if self.dvc_reassembly.len() >= self.dvc_expected_len {
                        self.dvc_reassembling = false;
                        let msg = std::mem::take(&mut self.dvc_reassembly);
                        self.handle_display_control_pdu(&msg, &mut actions);
                    }
                } else {
                    self.handle_display_control_pdu(chunk, &mut actions);
                }
            }
            DYNVC_CMD_CLOSE => {
                let mut pos = 1usize;
                let Some(chan_id) = read_var_u32(&dvc, &mut pos, cb_id) else {
                    return actions;
                };
                if Some(chan_id) == self.display_channel_id {
                    self.display_channel_id = None;
                    self.dvc_reassembly.clear();
                    self.dvc_reassembling = false;
                    self.dvc_discard_remaining = 0;
                    self.in_flight_size = None;
                    self.pending_resize = None;
                    let was_supported = self.supported;
                    self.supported = false;
                    // Echo DYNVC_CLOSE back per MS-RDPEDYC §2.2.4.
                    let close_rsp = encode_dvc_close(chan_id);
                    actions.outbound_chunks.extend(chunk_svc_pdu(&close_rsp, 0));
                    if was_supported {
                        actions.support_changed = Some(false);
                    }
                }
            }
            _ => {}
        }
        actions
    }

    fn handle_display_control_pdu(&mut self, msg: &[u8], actions: &mut DisplayControlActions) {
        if msg.len() < 8 {
            return;
        }
        let pdu_type = u32::from_le_bytes([msg[0], msg[1], msg[2], msg[3]]);
        let pdu_len = u32::from_le_bytes([msg[4], msg[5], msg[6], msg[7]]) as usize;
        if pdu_type == DISPLAYCONTROL_PDU_TYPE_CAPS && pdu_len >= 20 && msg.len() >= 20 {
            let max_monitors = u32::from_le_bytes([msg[8], msg[9], msg[10], msg[11]]);
            let factor_a = u32::from_le_bytes([msg[12], msg[13], msg[14], msg[15]]) as usize;
            let factor_b = u32::from_le_bytes([msg[16], msg[17], msg[18], msg[19]]) as usize;
            if max_monitors >= 1 {
                let prod = factor_a.saturating_mul(factor_b);
                self.max_area = if prod == 0 {
                    MAX_FB_PIXELS
                } else {
                    prod.min(MAX_FB_PIXELS)
                };
                if !self.supported {
                    self.supported = true;
                    actions.support_changed = Some(true);
                }
            }
        }
    }
}

fn read_var_u32(buf: &[u8], pos: &mut usize, width_code: u8) -> Option<u32> {
    match width_code {
        0 => {
            if *pos >= buf.len() {
                return None;
            }
            let v = u32::from(buf[*pos]);
            *pos += 1;
            Some(v)
        }
        1 => {
            if *pos + 2 > buf.len() {
                return None;
            }
            let v = u32::from(u16::from_le_bytes([buf[*pos], buf[*pos + 1]]));
            *pos += 2;
            Some(v)
        }
        2 => {
            if *pos + 4 > buf.len() {
                return None;
            }
            let v = u32::from_le_bytes([buf[*pos], buf[*pos + 1], buf[*pos + 2], buf[*pos + 3]]);
            *pos += 4;
            Some(v)
        }
        _ => None,
    }
}

fn push_var_u32(out: &mut Vec<u8>, val: u32) -> u8 {
    if val <= 0xFF {
        out.push(val as u8);
        0
    } else if val <= 0xFFFF {
        out.extend_from_slice(&(val as u16).to_le_bytes());
        1
    } else {
        out.extend_from_slice(&val.to_le_bytes());
        2
    }
}

fn encode_dvc_create_rsp(chan_id: u32, status: u32) -> Vec<u8> {
    let mut id_bytes = Vec::with_capacity(4);
    let cb_id = push_var_u32(&mut id_bytes, chan_id);
    let mut out = Vec::with_capacity(1 + id_bytes.len() + 4);
    out.push((DYNVC_CMD_CREATE << 4) | cb_id);
    out.extend_from_slice(&id_bytes);
    out.extend_from_slice(&status.to_le_bytes());
    out
}

fn encode_dvc_data(chan_id: u32, payload: &[u8]) -> Vec<u8> {
    let mut id_bytes = Vec::with_capacity(4);
    let cb_id = push_var_u32(&mut id_bytes, chan_id);
    let mut out = Vec::with_capacity(1 + id_bytes.len() + payload.len());
    out.push((DYNVC_CMD_DATA << 4) | cb_id);
    out.extend_from_slice(&id_bytes);
    out.extend_from_slice(payload);
    out
}

fn encode_dvc_close(chan_id: u32) -> Vec<u8> {
    let mut id_bytes = Vec::with_capacity(4);
    let cb_id = push_var_u32(&mut id_bytes, chan_id);
    let mut out = Vec::with_capacity(1 + id_bytes.len());
    out.push((DYNVC_CMD_CLOSE << 4) | cb_id);
    out.extend_from_slice(&id_bytes);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wrap_svc(payload: &[u8]) -> Vec<u8> {
        chunk_svc_pdu(payload, 0).pop().unwrap()
    }

    #[test]
    fn dimension_alignment_and_aspect_preserving_area_clamp() {
        // Below minimum clamped up
        assert_eq!(align_display_dimensions(100, 50, MAX_FB_PIXELS), (200, 200));
        // Odd width rounded down to even
        assert_eq!(
            align_display_dimensions(1281, 721, MAX_FB_PIXELS),
            (1280, 721)
        );
        // Above max clamped & aspect-preserving area clamp
        let (w, h) = align_display_dimensions(4096, 4096, MAX_FB_PIXELS);
        assert_eq!(w % 2, 0);
        assert!(usize::from(w) * usize::from(h) <= MAX_FB_PIXELS);
        assert!(w >= 2800 && h >= 2800, "unexpected clamp ({w}, {h})");

        // Tighter server_max_area (e.g. 1920*1080 = 2_073_600)
        let (sw, sh) = align_display_dimensions(3840, 2160, 1920 * 1080);
        assert_eq!(sw % 2, 0);
        assert!(usize::from(sw) * usize::from(sh) <= 1920 * 1080);
        assert!((sw as i32 - 1920).abs() <= 4 && (sh as i32 - 1080).abs() <= 4);
    }

    #[test]
    fn drdynvc_caps_create_accept_reject_and_display_control_lifecycle() {
        let mut st = DisplayControlState::new(1280, 720);

        // Before caps, request_resize is a graceful no-op
        assert!(st.request_resize(1600, 900, false).is_empty());

        // 1. Server DYNVC_CAPS_VERSION v3 -> client responds v2
        let caps_req = [0x50u8, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00];
        let act = st.on_svc_pdu(&wrap_svc(&caps_req));
        assert_eq!(act.outbound_chunks.len(), 1);
        assert_eq!(&act.outbound_chunks[0][8..], &[0x50, 0x00, 0x02, 0x00]);

        // 2. Server tries to open an unsupported DVC ("AUDIO_PLAYBACK_DVC") -> STATUS_UNSUCCESSFUL
        let mut bad_create = vec![DYNVC_CMD_CREATE << 4, 7];
        bad_create.extend_from_slice(b"AUDIO_PLAYBACK_DVC\0");
        let act_rej = st.on_svc_pdu(&wrap_svc(&bad_create));
        assert_eq!(act_rej.outbound_chunks.len(), 1);
        let rej_status = u32::from_le_bytes([
            act_rej.outbound_chunks[0][10],
            act_rej.outbound_chunks[0][11],
            act_rej.outbound_chunks[0][12],
            act_rej.outbound_chunks[0][13],
        ]);
        assert_eq!(rej_status, STATUS_UNSUCCESSFUL);

        // 3. Server opens DisplayControl on channel 4 -> STATUS_SUCCESS
        let mut ok_create = vec![DYNVC_CMD_CREATE << 4, 4];
        ok_create.extend_from_slice(DISPLAY_CONTROL_DVC_NAME.as_bytes());
        ok_create.push(0);
        let act_ok = st.on_svc_pdu(&wrap_svc(&ok_create));
        let ok_status = u32::from_le_bytes([
            act_ok.outbound_chunks[0][10],
            act_ok.outbound_chunks[0][11],
            act_ok.outbound_chunks[0][12],
            act_ok.outbound_chunks[0][13],
        ]);
        assert_eq!(ok_status, STATUS_SUCCESS);

        // 4. Server sends DISPLAYCONTROL_CAPS_PDU (1 monitor, 2000 * 2000)
        let mut disp_caps = Vec::new();
        disp_caps.extend_from_slice(&DISPLAYCONTROL_PDU_TYPE_CAPS.to_le_bytes());
        disp_caps.extend_from_slice(&20u32.to_le_bytes());
        disp_caps.extend_from_slice(&1u32.to_le_bytes());
        disp_caps.extend_from_slice(&2000u32.to_le_bytes());
        disp_caps.extend_from_slice(&2000u32.to_le_bytes());
        let dvc_caps = encode_dvc_data(4, &disp_caps);
        let act_caps = st.on_svc_pdu(&wrap_svc(&dvc_caps));
        assert_eq!(act_caps.support_changed, Some(true));
        assert!(st.is_supported());

        // 5. view_only suppresses resize
        assert!(st.request_resize(1600, 900, true).is_empty());

        // 6. Interactive resize sends DISPLAYCONTROL_MONITOR_LAYOUT_PDU and deduplicates
        let chunks = st.request_resize(1601, 900, false);
        assert_eq!(chunks.len(), 1);
        // Verify width was aligned to 1600 inside MONITOR_LAYOUT_PDU
        let dvc_payload = &chunks[0][8..];
        assert_eq!(dvc_payload[0], DYNVC_CMD_DATA << 4);
        assert_eq!(dvc_payload[1], 4);
        let disp = &dvc_payload[2..];
        assert_eq!(
            u32::from_le_bytes([disp[0], disp[1], disp[2], disp[3]]),
            DISPLAYCONTROL_PDU_TYPE_MONITOR_LAYOUT
        );
        assert_eq!(
            u32::from_le_bytes([disp[28], disp[29], disp[30], disp[31]]),
            1600
        );
        assert_eq!(
            u32::from_le_bytes([disp[32], disp[33], disp[34], disp[35]]),
            900
        );

        // Duplicate request while in-flight is deduplicated
        assert!(st.request_resize(1600, 900, false).is_empty());

        // 7. Server closes DisplayControl DVC -> emits DynamicResizeSupported(false)
        let close = [DYNVC_CMD_CLOSE << 4, 4];
        let act_close = st.on_svc_pdu(&wrap_svc(&close));
        assert_eq!(act_close.support_changed, Some(false));
        assert!(!st.is_supported());
        assert!(st.request_resize(1400, 800, false).is_empty());
    }

    #[test]
    fn oversized_dvc_continuation_is_discarded_and_recreate_resets_state() {
        let mut st = DisplayControlState::new(1280, 720);

        // Open DisplayControl on channel 4 (not yet supported — no caps sent yet)
        let mut ok_create = vec![DYNVC_CMD_CREATE << 4, 4];
        ok_create.extend_from_slice(DISPLAY_CONTROL_DVC_NAME.as_bytes());
        ok_create.push(0);
        let _ = st.on_svc_pdu(&wrap_svc(&ok_create));
        assert!(!st.is_supported());

        // Oversized DYNVC_CMD_DATA_FIRST (sp=2 -> 4-byte length = MAX_DVC_PDU + 20)
        let mut oversized_first = vec![(DYNVC_CMD_DATA_FIRST << 4) | (2 << 2), 4];
        oversized_first.extend_from_slice(&((MAX_DVC_PDU as u32) + 20).to_le_bytes());
        oversized_first.extend_from_slice(&[0xAA; 10]);
        let _ = st.on_svc_pdu(&wrap_svc(&oversized_first));

        // Follow-up DYNVC_CMD_DATA carrying a valid DISPLAYCONTROL_CAPS_PDU MUST be discarded!
        let mut disp_caps = Vec::new();
        disp_caps.extend_from_slice(&DISPLAYCONTROL_PDU_TYPE_CAPS.to_le_bytes());
        disp_caps.extend_from_slice(&20u32.to_le_bytes());
        disp_caps.extend_from_slice(&1u32.to_le_bytes());
        disp_caps.extend_from_slice(&2000u32.to_le_bytes());
        disp_caps.extend_from_slice(&2000u32.to_le_bytes());
        let cont = encode_dvc_data(4, &disp_caps);
        let act_cont = st.on_svc_pdu(&wrap_svc(&cont));
        assert_eq!(act_cont.support_changed, None);
        assert!(!st.is_supported());

        // Recreating DisplayControl resets discard state, in_flight, pending, and supported.
        let mut recreate = vec![DYNVC_CMD_CREATE << 4, 9];
        recreate.extend_from_slice(DISPLAY_CONTROL_DVC_NAME.as_bytes());
        recreate.push(0);
        let _ = st.on_svc_pdu(&wrap_svc(&recreate));
        let act_caps = st.on_svc_pdu(&wrap_svc(&encode_dvc_data(9, &disp_caps)));
        assert_eq!(act_caps.support_changed, Some(true));
        assert!(st.is_supported());

        // Request 1600x900, then request current_size (1280x720) -> clears in_flight_size so
        // requesting 1600x900 again is NOT erroneously deduplicated!
        assert!(!st.request_resize(1600, 900, false).is_empty());
        assert!(st.request_resize(1280, 720, false).is_empty());
        assert!(!st.request_resize(1600, 900, false).is_empty());

        // Queue pending resize, then close -> pending_resize is cleared.
        st.queue_pending_resize(1400, 800);
        let close = [DYNVC_CMD_CLOSE << 4, 9];
        let _ = st.on_svc_pdu(&wrap_svc(&close));
        assert!(st.on_resized(1280, 720, false).is_empty());
    }
}
