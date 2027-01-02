//! Pure-Rust Display Control (`Microsoft::Windows::RDS::DisplayControl`, MS-RDPEDISP) state
//! machine and [`DvcHandler`] for live RDP desktop resizing.
//!
//! Dynamic Virtual Channel framing (`drdynvc`, MS-RDPEDYC) lives in [`super::dvc`].
//!
//! Safety properties:
//! - Strictly bounded DVC message size (`MAX_DVC_PDU = 64 KiB`).
//! - Clamps requested display dimensions to `[200, 4096]`, enforces even width (`w & !1`), and
//!   preserves aspect ratio within `min(server_max_area, MAX_FB_PIXELS)`.
//! - Graceful no-op when `view_only` or when the server does not support DisplayControl.

use super::dvc::{DvcActions, DvcHandler, DvcMux, DvcOut};
use crate::remote_desktop::framebuffer::{MAX_FB_HEIGHT, MAX_FB_PIXELS, MAX_FB_WIDTH};
use crate::remote_desktop::{RemoteDesktopError, ResizeOutcome, ResizeResult};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// Re-export drdynvc channel identity from `dvc` for callers that import them from here.
pub use super::dvc::{DRDYNVC_CHANNEL_NAME, DRDYNVC_CHANNEL_OPTIONS};

/// How long a sent monitor layout waits for the server's resize before the session stops
/// waiting (`ResizeResult::NoAnswer`), so a server that ignores a layout cannot block later ones.
pub const RESIZE_ANSWER_WAIT: Duration = Duration::from_secs(10);

/// Target DVC name for MS-RDPEDISP.
pub const DISPLAY_CONTROL_DVC_NAME: &str = "Microsoft::Windows::RDS::DisplayControl";

/// Maximum reassembled Display Control DVC PDU size (64 KiB).
pub const MAX_DVC_PDU: usize = 65_536;

/// Minimum dimension permitted by MS-RDPEDISP §2.2.2.2.1.
pub const MIN_DISPLAY_DIM: u16 = 200;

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
    /// A queued resize the channel reset dropped, to emit as `RemoteDesktopEvent::ResizeOutcome`.
    pub resize_outcome: Option<ResizeOutcome>,
}

/// A monitor layout sent to the server and not yet answered by a reactivation or `ResetGraphics`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct InFlight {
    /// The aligned size in the layout.
    size: (u16, u16),
    /// What the UI asked for, and its request id (the latest request that mapped to this size).
    asked: (u16, u16),
    id: u64,
    sent_at: Instant,
}

/// Pure `MS-RDPEDISP` state machine (independent of `drdynvc` framing).
#[derive(Debug)]
pub struct DisplayControl {
    supported: bool,
    /// Per-monitor area limit in pixels (`MaxMonitorAreaFactorA * MaxMonitorAreaFactorB`).
    /// Intentionally omits `MaxNumMonitors` because NekoTerm supports only a single monitor.
    max_area: usize,
    current_size: (u16, u16),
    in_flight: Option<InFlight>,
    /// A request that arrived during a reactivation: the asked size and its request id.
    pending_resize: Option<((u16, u16), u64)>,
    pending_support_changed: Option<bool>,
    pending_resize_outcome: Option<ResizeOutcome>,
}

impl DisplayControl {
    pub fn new(initial_w: u16, initial_h: u16) -> Self {
        Self {
            supported: false,
            max_area: MAX_FB_PIXELS,
            current_size: (initial_w, initial_h),
            in_flight: None,
            pending_resize: None,
            pending_support_changed: None,
            pending_resize_outcome: None,
        }
    }

    pub fn is_supported(&self) -> bool {
        self.supported
    }

    /// Drain pending UI notifications produced by DVC open/message/close callbacks.
    pub fn take_events(&mut self) -> (Option<bool>, Option<ResizeOutcome>) {
        (
            self.pending_support_changed.take(),
            self.pending_resize_outcome.take(),
        )
    }

    /// Record a resize request that arrived while the session is in Deactivation-Reactivation.
    /// Returns the outcome of the request it replaces, if any (`Superseded`).
    pub fn queue_pending_resize(&mut self, w: u16, h: u16, id: u64) -> Option<ResizeOutcome> {
        self.pending_resize
            .replace(((w, h), id))
            .map(|(asked, id)| ResizeOutcome {
                id,
                asked,
                result: ResizeResult::Superseded,
            })
    }

    /// `RemoteDesktopCommand::CancelResize`: drop a queued request and stop waiting for one in
    /// flight. Returns the outcome of the dropped queued request, if any (`Cancelled`).
    pub fn cancel_resize(&mut self) -> Option<ResizeOutcome> {
        self.in_flight = None;
        self.pending_resize.take().map(|(asked, id)| ResizeOutcome {
            id,
            asked,
            result: ResizeResult::Cancelled,
        })
    }

    /// When the layout in flight stops being waited for, if one is.
    pub fn answer_deadline(&self) -> Option<Instant> {
        self.in_flight.map(|f| f.sent_at + RESIZE_ANSWER_WAIT)
    }

    /// At `now`, stop waiting for a layout the server has not answered in `RESIZE_ANSWER_WAIT`.
    pub fn expire_in_flight(&mut self, now: Instant) -> Option<ResizeOutcome> {
        let f = self.in_flight?;
        if now < f.sent_at + RESIZE_ANSWER_WAIT {
            return None;
        }
        self.in_flight = None;
        Some(ResizeOutcome {
            id: f.id,
            asked: f.asked,
            result: ResizeResult::NoAnswer { size: f.size },
        })
    }

    /// Notify that the server resized the desktop to `(w, h)` (from Deactivation-Reactivation or
    /// `RDPGFX_RESET_GRAPHICS_PDU`). Only a resize to the size in flight answers that layout; any
    /// other size keeps waiting until it arrives or `RESIZE_ANSWER_WAIT` expires.
    ///
    /// Returns an optional raw `DISPLAYCONTROL_MONITOR_LAYOUT_PDU` payload (to send on the
    /// DisplayControl DVC) and the outcome if a coalesced pending resize was handled now.
    pub fn on_resized(
        &mut self,
        w: u16,
        h: u16,
        view_only: bool,
        now: Instant,
    ) -> (Option<Vec<u8>>, Option<ResizeOutcome>) {
        self.current_size = (w, h);
        if self.in_flight.is_some_and(|f| f.size == (w, h)) {
            self.in_flight = None;
        }
        if let Some(((pw, ph), id)) = self.pending_resize.take() {
            let (pdu, outcome) = self.build_resize_pdu(pw, ph, id, view_only, now);
            return (pdu, Some(outcome));
        }
        (None, None)
    }

    /// Build a raw `DISPLAYCONTROL_MONITOR_LAYOUT_PDU` payload if the request should be sent,
    /// along with the [`ResizeOutcome`] for this request.
    pub fn build_resize_pdu(
        &mut self,
        w: u16,
        h: u16,
        id: u64,
        view_only: bool,
        now: Instant,
    ) -> (Option<Vec<u8>>, ResizeOutcome) {
        let asked = (w, h);
        let outcome = |result| ResizeOutcome { id, asked, result };
        if view_only {
            return (None, outcome(ResizeResult::ViewOnly));
        }
        if !self.supported {
            return (None, outcome(ResizeResult::Unsupported));
        }
        let aligned = align_display_dimensions(w, h, self.max_area);
        if aligned == self.current_size {
            self.in_flight = None;
            return (None, outcome(ResizeResult::AlreadyAtSize { size: aligned }));
        }
        if let Some(f) = self.in_flight.as_mut()
            && f.size == aligned
        {
            f.asked = asked;
            f.id = id;
            return (None, outcome(ResizeResult::InFlight { size: aligned }));
        }
        self.in_flight = Some(InFlight {
            size: aligned,
            asked,
            id,
            sent_at: now,
        });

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

        (Some(body), outcome(ResizeResult::Sent { size: aligned }))
    }

    fn reset_channel(&mut self) {
        self.in_flight = None;
        if let Some((asked, id)) = self.pending_resize.take() {
            self.pending_resize_outcome = Some(ResizeOutcome {
                id,
                asked,
                result: ResizeResult::Unsupported,
            });
        }
        if self.supported {
            self.supported = false;
            self.pending_support_changed = Some(false);
        }
    }

    fn handle_pdu(&mut self, msg: &[u8]) {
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
                // MS-RDPEDISP §2.2.2.2 defines total max monitor area as
                // MaxNumMonitors * MaxMonitorAreaFactorA * MaxMonitorAreaFactorB.
                // `max_area` intentionally omits `MaxNumMonitors` because we only support
                // one monitor, so `factor_a * factor_b` is the single-monitor pixel budget.
                let prod = factor_a.saturating_mul(factor_b);
                self.max_area = if prod == 0 {
                    MAX_FB_PIXELS
                } else {
                    prod.min(MAX_FB_PIXELS)
                };
                if !self.supported {
                    self.supported = true;
                    self.pending_support_changed = Some(true);
                }
            }
        }
    }
}

/// [`DvcHandler`] adapter registering a shared [`DisplayControl`] with [`DvcMux`].
pub struct DisplayControlDvc(pub Arc<Mutex<DisplayControl>>);

impl DvcHandler for DisplayControlDvc {
    fn name(&self) -> &'static str {
        DISPLAY_CONTROL_DVC_NAME
    }

    fn max_message(&self) -> usize {
        MAX_DVC_PDU
    }

    fn on_open(&mut self) -> Vec<Vec<u8>> {
        let mut g = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        g.reset_channel();
        Vec::new()
    }

    fn on_message(&mut self, msg: &[u8]) -> Result<DvcActions, RemoteDesktopError> {
        let mut g = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        g.handle_pdu(msg);
        Ok(DvcActions::default())
    }

    fn on_close(&mut self) {
        let mut g = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        g.reset_channel();
    }
}

/// Standalone `drdynvc` + `MS-RDPEDISP` wrapper backed by [`DvcMux`] and [`DisplayControl`].
#[derive(Debug)]
pub struct DisplayControlState {
    mux: DvcMux,
    inner: Arc<Mutex<DisplayControl>>,
}

impl DisplayControlState {
    pub fn new(initial_w: u16, initial_h: u16) -> Self {
        let inner = Arc::new(Mutex::new(DisplayControl::new(initial_w, initial_h)));
        let mut mux = DvcMux::new();
        mux.register(Box::new(DisplayControlDvc(Arc::clone(&inner))));
        Self { mux, inner }
    }

    pub fn is_supported(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_supported()
    }

    pub fn queue_pending_resize(&mut self, w: u16, h: u16, id: u64) -> Option<ResizeOutcome> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .queue_pending_resize(w, h, id)
    }

    pub fn cancel_resize(&mut self) -> Option<ResizeOutcome> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .cancel_resize()
    }

    pub fn answer_deadline(&self) -> Option<Instant> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .answer_deadline()
    }

    pub fn expire_in_flight(&mut self, now: Instant) -> Option<ResizeOutcome> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .expire_in_flight(now)
    }

    pub fn on_resized(
        &mut self,
        w: u16,
        h: u16,
        view_only: bool,
        now: Instant,
    ) -> (Vec<Vec<u8>>, Option<ResizeOutcome>) {
        let (pdu, outcome) = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .on_resized(w, h, view_only, now);
        let chunks = match (pdu, self.mux.channel_id(DISPLAY_CONTROL_DVC_NAME)) {
            (Some(body), Some(chan_id)) => DvcMux::encode_send(chan_id, &body),
            _ => Vec::new(),
        };
        (chunks, outcome)
    }

    pub fn request_resize(
        &mut self,
        w: u16,
        h: u16,
        id: u64,
        view_only: bool,
        now: Instant,
    ) -> (Vec<Vec<u8>>, ResizeOutcome) {
        let chan_id = self.mux.channel_id(DISPLAY_CONTROL_DVC_NAME);
        let (pdu, outcome) = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .build_resize_pdu(w, h, id, view_only, now);
        let chunks = match (pdu, chan_id) {
            (Some(body), Some(cid)) => DvcMux::encode_send(cid, &body),
            _ => Vec::new(),
        };
        (chunks, outcome)
    }

    pub fn on_svc_pdu(&mut self, svc_pdu: &[u8]) -> DisplayControlActions {
        let mut actions = DisplayControlActions::default();
        if let Ok(outs) = self.mux.on_svc_pdu(svc_pdu) {
            for DvcOut::SvcChunk(chunk) in outs {
                actions.outbound_chunks.push(chunk);
            }
        }
        let (support_changed, resize_outcome) = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take_events();
        actions.support_changed = support_changed;
        actions.resize_outcome = resize_outcome;
        actions
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote_desktop::rdp::cliprdr::chunk_svc_pdu;
    use crate::remote_desktop::rdp::dvc::{
        DYNVC_CMD_CLOSE, DYNVC_CMD_CREATE, DYNVC_CMD_DATA, DYNVC_CMD_DATA_FIRST, STATUS_SUCCESS,
        STATUS_UNSUCCESSFUL, encode_dvc_data,
    };

    fn wrap_svc(payload: &[u8]) -> Vec<u8> {
        chunk_svc_pdu(payload, 0).pop().unwrap()
    }

    /// A state with Display Control open on DVC channel 4 and a `max_w` x `max_h` monitor limit.
    fn supported_state(w: u16, h: u16, max_w: u32, max_h: u32) -> DisplayControlState {
        let mut st = DisplayControlState::new(w, h);
        let mut create = vec![DYNVC_CMD_CREATE << 4, 4];
        create.extend_from_slice(DISPLAY_CONTROL_DVC_NAME.as_bytes());
        create.push(0);
        let _ = st.on_svc_pdu(&wrap_svc(&create));
        let mut caps = Vec::new();
        caps.extend_from_slice(&DISPLAYCONTROL_PDU_TYPE_CAPS.to_le_bytes());
        caps.extend_from_slice(&20u32.to_le_bytes());
        caps.extend_from_slice(&1u32.to_le_bytes());
        caps.extend_from_slice(&max_w.to_le_bytes());
        caps.extend_from_slice(&max_h.to_le_bytes());
        let act = st.on_svc_pdu(&wrap_svc(&encode_dvc_data(4, &caps)));
        assert_eq!(act.support_changed, Some(true));
        st
    }

    fn result_of(r: (Vec<Vec<u8>>, ResizeOutcome)) -> (bool, ResizeResult) {
        (!r.0.is_empty(), r.1.result)
    }

    /// Every `RequestResize` gets one outcome, and only `Sent` puts bytes on the wire.
    #[test]
    fn every_resize_request_reports_its_outcome() {
        let t0 = Instant::now();
        let mut fresh = DisplayControlState::new(1280, 720);
        assert_eq!(
            result_of(fresh.request_resize(1600, 900, 0, false, t0)),
            (false, ResizeResult::Unsupported)
        );
        let mut st = supported_state(1280, 720, 4096, 4096);
        assert_eq!(
            result_of(st.request_resize(1600, 900, 0, true, t0)),
            (false, ResizeResult::ViewOnly)
        );
        assert_eq!(
            result_of(st.request_resize(1281, 720, 0, false, t0)),
            (false, ResizeResult::AlreadyAtSize { size: (1280, 720) })
        );
        let r = st.request_resize(1601, 900, 0, false, t0);
        assert_eq!(r.1.asked, (1601, 900));
        assert_eq!(
            result_of(r),
            (true, ResizeResult::Sent { size: (1600, 900) })
        );
        assert_eq!(
            result_of(st.request_resize(1600, 900, 0, false, t0)),
            (false, ResizeResult::InFlight { size: (1600, 900) })
        );
        // Queued during a reactivation: a newer request supersedes, cancel drops.
        assert_eq!(st.queue_pending_resize(1400, 800, 7), None);
        assert_eq!(
            st.queue_pending_resize(1500, 800, 8),
            Some(ResizeOutcome {
                id: 7,
                asked: (1400, 800),
                result: ResizeResult::Superseded
            })
        );
        // A replacement of the same size still reports the replaced request by its own id.
        assert_eq!(
            st.queue_pending_resize(1500, 800, 9),
            Some(ResizeOutcome {
                id: 8,
                asked: (1500, 800),
                result: ResizeResult::Superseded
            })
        );
        let (chunks, follow) = st.on_resized(1600, 900, false, t0);
        assert!(!chunks.is_empty());
        assert_eq!(
            follow,
            Some(ResizeOutcome {
                id: 9,
                asked: (1500, 800),
                result: ResizeResult::Sent { size: (1500, 800) }
            })
        );
    }

    #[test]
    fn a_layout_without_an_answer_stops_being_waited_for() {
        let t0 = Instant::now();
        let mut st = supported_state(1280, 720, 4096, 4096);
        assert_eq!(st.answer_deadline(), None);
        assert!(!st.request_resize(1600, 900, 0, false, t0).0.is_empty());
        assert_eq!(st.answer_deadline(), Some(t0 + RESIZE_ANSWER_WAIT));
        assert_eq!(st.expire_in_flight(t0 + RESIZE_ANSWER_WAIT / 2), None);
        assert_eq!(
            st.expire_in_flight(t0 + RESIZE_ANSWER_WAIT),
            Some(ResizeOutcome {
                id: 0,
                asked: (1600, 900),
                result: ResizeResult::NoAnswer { size: (1600, 900) }
            })
        );
        assert_eq!(st.answer_deadline(), None);
        // The same size can be asked for again (it is no longer "in flight").
        assert!(!st.request_resize(1600, 900, 0, false, t0).0.is_empty());
    }

    /// Review item 1 (core side): a pane larger than the server's area is scaled down; asking
    /// for it again once the desktop is at the scaled size says so instead of sending nothing.
    #[test]
    fn an_area_scaled_request_at_the_scaled_size_reports_already_at_size() {
        let t0 = Instant::now();
        let mut st = supported_state(1280, 720, 1920, 1080);
        let (chunks, o) = st.request_resize(4096, 2400, 0, false, t0);
        assert!(!chunks.is_empty());
        let ResizeResult::Sent { size: a } = o.result else {
            panic!("{o:?}");
        };
        assert_ne!(a, (4096, 2400));
        let _ = st.on_resized(a.0, a.1, false, t0);
        assert_eq!(
            result_of(st.request_resize(4096, 2400, 0, false, t0)),
            (false, ResizeResult::AlreadyAtSize { size: a })
        );
    }

    /// Review 2 item 2: a reactivation to another size than the layout in flight (the answer to
    /// an earlier layout, or the server's own) keeps waiting for it.
    #[test]
    fn a_resize_to_another_size_keeps_the_layout_in_flight() {
        let t0 = Instant::now();
        let mut st = supported_state(1280, 720, 4096, 4096);
        assert!(!st.request_resize(1600, 900, 0, false, t0).0.is_empty());
        let _ = st.on_resized(1400, 800, false, t0);
        assert_eq!(st.answer_deadline(), Some(t0 + RESIZE_ANSWER_WAIT));
        let _ = st.on_resized(1600, 900, false, t0);
        assert_eq!(st.answer_deadline(), None);
    }

    /// Review item 4: a cancel drops a resize queued during a reactivation, so it is not sent
    /// when the reactivation ends, and stops waiting for one in flight.
    #[test]
    fn cancel_drops_a_queued_resize_and_the_one_in_flight() {
        let t0 = Instant::now();
        let mut st = supported_state(1280, 720, 4096, 4096);
        assert!(!st.request_resize(1600, 900, 0, false, t0).0.is_empty());
        assert_eq!(st.queue_pending_resize(1400, 800, 0), None);
        assert_eq!(
            st.cancel_resize(),
            Some(ResizeOutcome {
                id: 0,
                asked: (1400, 800),
                result: ResizeResult::Cancelled
            })
        );
        assert_eq!(st.answer_deadline(), None);
        assert_eq!(st.cancel_resize(), None);
        let (chunks, follow) = st.on_resized(1280, 720, false, t0);
        assert!(chunks.is_empty(), "nothing sent after the reactivation");
        assert_eq!(follow, None);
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
        assert!(
            st.request_resize(1600, 900, 0, false, Instant::now())
                .0
                .is_empty()
        );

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
        assert!(
            st.request_resize(1600, 900, 0, true, Instant::now())
                .0
                .is_empty()
        );

        // 6. Interactive resize sends DISPLAYCONTROL_MONITOR_LAYOUT_PDU and deduplicates
        let chunks = st.request_resize(1601, 900, 0, false, Instant::now()).0;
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
        assert!(
            st.request_resize(1600, 900, 0, false, Instant::now())
                .0
                .is_empty()
        );

        // 7. Server closes DisplayControl DVC -> emits DynamicResizeSupported(false)
        let close = [DYNVC_CMD_CLOSE << 4, 4];
        let act_close = st.on_svc_pdu(&wrap_svc(&close));
        assert_eq!(act_close.support_changed, Some(false));
        assert!(!st.is_supported());
        assert!(
            st.request_resize(1400, 800, 0, false, Instant::now())
                .0
                .is_empty()
        );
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

        // Request 1600x900, then request current_size (1280x720) -> clears the in-flight layout so
        // requesting 1600x900 again is NOT erroneously deduplicated!
        assert!(
            !st.request_resize(1600, 900, 0, false, Instant::now())
                .0
                .is_empty()
        );
        assert!(
            st.request_resize(1280, 720, 0, false, Instant::now())
                .0
                .is_empty()
        );
        assert!(
            !st.request_resize(1600, 900, 0, false, Instant::now())
                .0
                .is_empty()
        );

        // Queue pending resize, then close -> pending_resize is cleared.
        let _ = st.queue_pending_resize(1400, 800, 0);
        let close = [DYNVC_CMD_CLOSE << 4, 9];
        let _ = st.on_svc_pdu(&wrap_svc(&close));
        assert!(st.on_resized(1280, 720, false, Instant::now()).0.is_empty());
    }
}
