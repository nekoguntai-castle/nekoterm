//! RFB ExtendedDesktopSize (-308) and SetDesktopSize (251) state machine.
//!
//! Safety and protocol invariants:
//! - `SetDesktopSize` is only sent after the server has announced `ExtendedDesktopSize` with
//!   exactly one screen and has not prohibited resize.
//! - The screen's `id` and `flags` reported by the server are preserved verbatim in `SetDesktopSize`.
//! - On a client-initiated failure (`reason == 1 && status != 0`), width and height in the
//!   rectangle header are undefined per spec and are ignored completely.
//! - An unchanged size (`(w, h) == current_size`, e.g. the echo from a liveness probe) does not
//!   resize/clear the framebuffer and produces no `Resized` event.
//! - `ExtendedDesktopSize` is NEVER answered with a non-incremental `FramebufferUpdateRequest`.

use crate::remote_desktop::framebuffer::{
    MAX_FB_HEIGHT, MAX_FB_PIXELS, MAX_FB_WIDTH, validate_dimensions,
};
use crate::remote_desktop::{RemoteDesktopError, ResizeOutcome, ResizeResult};
use std::time::Duration;
use tokio::time::Instant;

/// RFB Client-to-Server message type for `SetDesktopSize`.
pub const MSG_SET_DESKTOP_SIZE: u8 = 251;

/// Minimum width/height requested via `SetDesktopSize`.
pub const MIN_VNC_DIM: u16 = 200;

/// How long a sent `SetDesktopSize` waits for a matching server reply before expiring.
pub const RESIZE_ANSWER_WAIT: Duration = Duration::from_secs(10);

// ExtendedDesktopSize reason codes (rectangle x field)
const REASON_CLIENT_REQUESTED: u16 = 1;

// ExtendedDesktopSize status codes (rectangle y field, when reason == 1)
const STATUS_NO_ERROR: u16 = 0;
const STATUS_PROHIBITED: u16 = 1;
const STATUS_FORWARDED: u16 = 4;

/// One RFB `SCREEN` entry from `ExtendedDesktopSize` / `SetDesktopSize`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VncScreen {
    pub id: u32,
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
    pub flags: u32,
}

/// Clamp requested VNC desktop dimensions to `[MIN_VNC_DIM, MAX_FB_WIDTH/HEIGHT]` while preserving
/// aspect ratio inside `MAX_FB_PIXELS`.
pub fn clamp_vnc_dimensions(w: u16, h: u16) -> (u16, u16) {
    let mut cw = w.clamp(MIN_VNC_DIM, MAX_FB_WIDTH);
    let mut ch = h.clamp(MIN_VNC_DIM, MAX_FB_HEIGHT);

    if usize::from(cw) * usize::from(ch) > MAX_FB_PIXELS {
        let scale = (MAX_FB_PIXELS as f64 / (f64::from(cw) * f64::from(ch))).sqrt();
        cw = ((f64::from(cw) * scale).floor() as u16).clamp(MIN_VNC_DIM, MAX_FB_WIDTH);
        ch = ((f64::from(ch) * scale).floor() as u16).clamp(MIN_VNC_DIM, MAX_FB_HEIGHT);
        while usize::from(cw) * usize::from(ch) > MAX_FB_PIXELS {
            if ch > MIN_VNC_DIM {
                ch -= 1;
            } else if cw > MIN_VNC_DIM {
                cw -= 1;
            } else {
                break;
            }
        }
    }
    (cw, ch)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct InFlight {
    id: u64,
    asked: (u16, u16),
    size: (u16, u16),
    sent_at: Instant,
}

/// Actions returned by [`VncDesktopSizeState::on_extended_desktop_size`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExtendedDesktopSizeAction {
    /// Emitted when dynamic resize support changes.
    pub support_changed: Option<bool>,
    /// Emitted when an in-flight request settles on an explicit server error/prohibition.
    pub resize_outcome: Option<ResizeOutcome>,
    /// New framebuffer dimensions when the server's desktop size actually changed.
    pub resize_fb: Option<(u16, u16)>,
}

/// Per-connection VNC ExtendedDesktopSize / SetDesktopSize state machine.
#[derive(Debug)]
pub struct VncDesktopSizeState {
    seen_extended: bool,
    screens: Vec<VncScreen>,
    prohibited: bool,
    supported: bool,
    current_size: (u16, u16),
    in_flight: Option<InFlight>,
}

impl VncDesktopSizeState {
    pub fn new(initial_w: u16, initial_h: u16) -> Self {
        Self {
            seen_extended: false,
            screens: Vec::new(),
            prohibited: false,
            supported: false,
            current_size: (initial_w, initial_h),
            in_flight: None,
        }
    }

    pub fn is_supported(&self) -> bool {
        self.supported
    }

    pub fn screens(&self) -> &[VncScreen] {
        &self.screens
    }

    /// Keep `current_size` synchronized when a legacy `DesktopSize (-223)` rectangle arrives.
    pub fn on_legacy_resize(&mut self, w: u16, h: u16) {
        self.current_size = (w, h);
        if self.in_flight.is_some_and(|f| f.size == (w, h)) {
            self.in_flight = None;
        }
    }

    /// Process an incoming `ExtendedDesktopSize (-308)` rectangle payload.
    ///
    /// `payload` is `[num_screens, pad0, pad1, pad2, screens...]`.
    pub fn on_extended_desktop_size(
        &mut self,
        reason: u16,
        status: u16,
        w: u16,
        h: u16,
        payload: &[u8],
    ) -> Result<ExtendedDesktopSizeAction, RemoteDesktopError> {
        if payload.len() < 4 {
            return Err(RemoteDesktopError::Protocol(
                "truncated ExtendedDesktopSize header".into(),
            ));
        }
        let num_screens = usize::from(payload[0]);
        let expected_len = 4usize.checked_add(num_screens * 16).ok_or_else(|| {
            RemoteDesktopError::Protocol("ExtendedDesktopSize length overflow".into())
        })?;
        if payload.len() != expected_len {
            return Err(RemoteDesktopError::Protocol(format!(
                "ExtendedDesktopSize payload length {} does not match expected {expected_len}",
                payload.len()
            )));
        }

        let mut screens = Vec::with_capacity(num_screens);
        for i in 0..num_screens {
            let s = &payload[4 + i * 16..4 + (i + 1) * 16];
            screens.push(VncScreen {
                id: u32::from_be_bytes([s[0], s[1], s[2], s[3]]),
                x: u16::from_be_bytes([s[4], s[5]]),
                y: u16::from_be_bytes([s[6], s[7]]),
                width: u16::from_be_bytes([s[8], s[9]]),
                height: u16::from_be_bytes([s[10], s[11]]),
                flags: u32::from_be_bytes([s[12], s[13], s[14], s[15]]),
            });
        }

        let mut action = ExtendedDesktopSizeAction::default();

        // Client-initiated request failed or was forwarded: per spec, w/h/screens are undefined.
        if reason == REASON_CLIENT_REQUESTED && status != STATUS_NO_ERROR {
            match status {
                STATUS_FORWARDED => {
                    // Server forwarded asynchronously; keep waiting until follow-up or deadline.
                }
                STATUS_PROHIBITED => {
                    self.prohibited = true;
                    if self.supported {
                        self.supported = false;
                        action.support_changed = Some(false);
                    }
                    if let Some(f) = self.in_flight.take() {
                        action.resize_outcome = Some(ResizeOutcome {
                            id: f.id,
                            asked: f.asked,
                            result: ResizeResult::Unsupported,
                        });
                    }
                }
                _ => {
                    // Out of resources (2), invalid screen layout (3), or unknown error:
                    // finish in-flight with NoAnswer so the UI declines that size.
                    if let Some(f) = self.in_flight.take() {
                        action.resize_outcome = Some(ResizeOutcome {
                            id: f.id,
                            asked: f.asked,
                            result: ResizeResult::NoAnswer { size: f.size },
                        });
                    }
                }
            }
            return Ok(action);
        }

        // Valid layout update (status == 0 or reason != 1).
        validate_dimensions(w, h)?;
        self.seen_extended = true;
        self.screens = screens;

        let new_supported = self.seen_extended && self.screens.len() == 1 && !self.prohibited;
        if new_supported != self.supported {
            self.supported = new_supported;
            action.support_changed = Some(new_supported);
        }

        if !self.supported {
            if let Some(f) = self.in_flight.take() {
                action.resize_outcome = Some(ResizeOutcome {
                    id: f.id,
                    asked: f.asked,
                    result: ResizeResult::Unsupported,
                });
            }
        } else if self.in_flight.is_some_and(|f| f.size == (w, h)) {
            self.in_flight = None;
        }

        if (w, h) != self.current_size {
            self.current_size = (w, h);
            action.resize_fb = Some((w, h));
        }

        Ok(action)
    }

    /// Handle a `RemoteDesktopCommand::RequestResize`.
    ///
    /// Returns `(Some(set_desktop_size_wire_bytes), ResizeOutcome)` when a `SetDesktopSize`
    /// message should be sent, or `(None, ResizeOutcome)` otherwise.
    pub fn request_resize(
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
        if !self.supported || self.screens.len() != 1 {
            return (None, outcome(ResizeResult::Unsupported));
        }

        let clamped = clamp_vnc_dimensions(w, h);
        if clamped == self.current_size {
            self.in_flight = None;
            return (None, outcome(ResizeResult::AlreadyAtSize { size: clamped }));
        }
        if let Some(f) = self.in_flight.as_mut()
            && f.size == clamped
        {
            f.asked = asked;
            f.id = id;
            return (None, outcome(ResizeResult::InFlight { size: clamped }));
        }

        self.in_flight = Some(InFlight {
            id,
            asked,
            size: clamped,
            sent_at: now,
        });

        let screen = self.screens[0];
        let mut pkt = Vec::with_capacity(24);
        pkt.push(MSG_SET_DESKTOP_SIZE);
        pkt.push(0); // padding
        pkt.extend_from_slice(&clamped.0.to_be_bytes());
        pkt.extend_from_slice(&clamped.1.to_be_bytes());
        pkt.push(1); // number-of-screens
        pkt.push(0); // padding
        // SCREEN entry preserving server's id and flags
        pkt.extend_from_slice(&screen.id.to_be_bytes());
        pkt.extend_from_slice(&0u16.to_be_bytes()); // x
        pkt.extend_from_slice(&0u16.to_be_bytes()); // y
        pkt.extend_from_slice(&clamped.0.to_be_bytes());
        pkt.extend_from_slice(&clamped.1.to_be_bytes());
        pkt.extend_from_slice(&screen.flags.to_be_bytes());

        (Some(pkt), outcome(ResizeResult::Sent { size: clamped }))
    }

    /// Drop any in-flight resize wait (`RemoteDesktopCommand::CancelResize`).
    pub fn cancel_resize(&mut self) {
        self.in_flight = None;
    }

    /// Deadline when an in-flight resize expires if unanswered.
    pub fn answer_deadline(&self) -> Option<Instant> {
        self.in_flight.map(|f| f.sent_at + RESIZE_ANSWER_WAIT)
    }

    /// Expire an unanswered in-flight resize at `now`.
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
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_screens(screens: &[VncScreen]) -> Vec<u8> {
        let mut out = vec![screens.len() as u8, 0, 0, 0];
        for s in screens {
            out.extend_from_slice(&s.id.to_be_bytes());
            out.extend_from_slice(&s.x.to_be_bytes());
            out.extend_from_slice(&s.y.to_be_bytes());
            out.extend_from_slice(&s.width.to_be_bytes());
            out.extend_from_slice(&s.height.to_be_bytes());
            out.extend_from_slice(&s.flags.to_be_bytes());
        }
        out
    }

    #[test]
    fn clamps_dimensions_to_bounds_and_pixel_cap() {
        assert_eq!(clamp_vnc_dimensions(50, 50), (MIN_VNC_DIM, MIN_VNC_DIM));
        assert_eq!(clamp_vnc_dimensions(1024, 600), (1024, 600));
        let (w, h) = clamp_vnc_dimensions(4096, 4096);
        assert!(usize::from(w) * usize::from(h) <= MAX_FB_PIXELS);
        assert!(w <= MAX_FB_WIDTH && h <= MAX_FB_HEIGHT);
    }

    #[test]
    fn single_screen_enables_resize_and_preserves_id_and_flags() {
        let mut st = VncDesktopSizeState::new(1280, 720);
        let t0 = Instant::now();

        // Before ExtendedDesktopSize is seen, requests are Unsupported.
        let (pkt, out) = st.request_resize(1024, 600, 1, false, t0);
        assert!(pkt.is_none());
        assert_eq!(out.result, ResizeResult::Unsupported);

        // Initial announcement at same size: turns support on, does NOT resize fb.
        let s0 = VncScreen {
            id: 0xDEAD_BEEF,
            x: 0,
            y: 0,
            width: 1280,
            height: 720,
            flags: 0x1234_5678,
        };
        let act = st
            .on_extended_desktop_size(0, 0, 1280, 720, &encode_screens(&[s0]))
            .unwrap();
        assert_eq!(act.support_changed, Some(true));
        assert_eq!(act.resize_fb, None);
        assert_eq!(act.resize_outcome, None);
        assert!(st.is_supported());

        // Request resize to 1024x600 -> sends SetDesktopSize preserving id & flags.
        let (pkt, out) = st.request_resize(1024, 600, 2, false, t0);
        assert_eq!(
            out,
            ResizeOutcome {
                id: 2,
                asked: (1024, 600),
                result: ResizeResult::Sent { size: (1024, 600) }
            }
        );
        let pkt = pkt.expect("SetDesktopSize packet");
        assert_eq!(pkt.len(), 24);
        assert_eq!(pkt[0], MSG_SET_DESKTOP_SIZE);
        assert_eq!(&pkt[2..4], &1024u16.to_be_bytes());
        assert_eq!(&pkt[4..6], &600u16.to_be_bytes());
        assert_eq!(pkt[6], 1);
        assert_eq!(&pkt[8..12], &0xDEAD_BEEFu32.to_be_bytes());
        assert_eq!(&pkt[16..18], &1024u16.to_be_bytes());
        assert_eq!(&pkt[18..20], &600u16.to_be_bytes());
        assert_eq!(&pkt[20..24], &0x1234_5678u32.to_be_bytes());

        // Duplicate request for same size returns InFlight without resending.
        let (pkt2, out2) = st.request_resize(1024, 600, 3, false, t0);
        assert!(pkt2.is_none());
        assert_eq!(out2.result, ResizeResult::InFlight { size: (1024, 600) });

        // Server answers with reason=1, status=0, 1024x600 -> resizes fb and clears in_flight.
        let s1 = VncScreen {
            width: 1024,
            height: 600,
            ..s0
        };
        let act = st
            .on_extended_desktop_size(1, 0, 1024, 600, &encode_screens(&[s1]))
            .unwrap();
        assert_eq!(act.support_changed, None);
        assert_eq!(act.resize_fb, Some((1024, 600)));
        assert!(st.answer_deadline().is_none());

        // Liveness probe echo at same size -> no resize_fb!
        let act = st
            .on_extended_desktop_size(0, 0, 1024, 600, &encode_screens(&[s1]))
            .unwrap();
        assert_eq!(act, ExtendedDesktopSizeAction::default());
    }

    #[test]
    fn multi_screen_disables_resize_support() {
        let mut st = VncDesktopSizeState::new(1920, 1080);
        let s = [
            VncScreen {
                id: 1,
                x: 0,
                y: 0,
                width: 960,
                height: 1080,
                flags: 0,
            },
            VncScreen {
                id: 2,
                x: 960,
                y: 0,
                width: 960,
                height: 1080,
                flags: 0,
            },
        ];
        let act = st
            .on_extended_desktop_size(0, 0, 1920, 1080, &encode_screens(&s))
            .unwrap();
        assert_eq!(act.support_changed, None);
        assert!(!st.is_supported());
    }

    #[test]
    fn error_statuses_ignore_undefined_dimensions_and_handle_prohibited_and_forwarded() {
        let mut st = VncDesktopSizeState::new(800, 600);
        let t0 = Instant::now();
        let s0 = VncScreen {
            id: 1,
            x: 0,
            y: 0,
            width: 800,
            height: 600,
            flags: 0,
        };
        st.on_extended_desktop_size(0, 0, 800, 600, &encode_screens(&[s0]))
            .unwrap();

        // Request resize
        let (pkt, _) = st.request_resize(1024, 768, 10, false, t0);
        assert!(pkt.is_some());

        // Status 4 (forwarded) with bogus 0x0 dimensions -> ignored, still in flight!
        let act = st
            .on_extended_desktop_size(1, 4, 0, 0, &encode_screens(&[]))
            .unwrap();
        assert_eq!(act, ExtendedDesktopSizeAction::default());
        assert!(st.answer_deadline().is_some());

        // Status 2 (out of resources) with bogus 65535x65535 -> ignored, returns NoAnswer!
        let act = st
            .on_extended_desktop_size(1, 2, 65535, 65535, &encode_screens(&[]))
            .unwrap();
        assert_eq!(act.resize_fb, None);
        assert_eq!(
            act.resize_outcome,
            Some(ResizeOutcome {
                id: 10,
                asked: (1024, 768),
                result: ResizeResult::NoAnswer { size: (1024, 768) },
            })
        );
        assert!(st.is_supported());

        // Request again, then server sends status 1 (prohibited) with bogus 0x0
        let (pkt, _) = st.request_resize(1200, 800, 11, false, t0);
        assert!(pkt.is_some());
        let act = st
            .on_extended_desktop_size(1, 1, 0, 0, &encode_screens(&[]))
            .unwrap();
        assert_eq!(act.support_changed, Some(false));
        assert_eq!(act.resize_fb, None);
        assert_eq!(
            act.resize_outcome,
            Some(ResizeOutcome {
                id: 11,
                asked: (1200, 800),
                result: ResizeResult::Unsupported,
            })
        );
        assert!(!st.is_supported());
    }

    #[test]
    fn in_flight_expires_after_answer_wait() {
        let mut st = VncDesktopSizeState::new(800, 600);
        let t0 = Instant::now();
        let s0 = VncScreen {
            id: 1,
            x: 0,
            y: 0,
            width: 800,
            height: 600,
            flags: 0,
        };
        st.on_extended_desktop_size(0, 0, 800, 600, &encode_screens(&[s0]))
            .unwrap();
        let _ = st.request_resize(1024, 768, 5, false, t0);
        assert!(st.expire_in_flight(t0 + Duration::from_secs(9)).is_none());
        let o = st
            .expire_in_flight(t0 + RESIZE_ANSWER_WAIT)
            .expect("expired");
        assert_eq!(
            o,
            ResizeOutcome {
                id: 5,
                asked: (1024, 768),
                result: ResizeResult::NoAnswer { size: (1024, 768) },
            }
        );
    }

    #[test]
    fn losing_support_clears_in_flight_so_later_single_screen_request_sends() {
        let mut st = VncDesktopSizeState::new(800, 600);
        let t0 = Instant::now();
        let s1 = VncScreen {
            id: 1,
            x: 0,
            y: 0,
            width: 800,
            height: 600,
            flags: 0,
        };
        let s2 = VncScreen {
            id: 2,
            x: 800,
            y: 0,
            width: 800,
            height: 600,
            flags: 0,
        };
        st.on_extended_desktop_size(0, 0, 800, 600, &encode_screens(&[s1]))
            .unwrap();
        let (pkt, o) = st.request_resize(1024, 600, 1, false, t0);
        assert!(pkt.is_some());
        assert_eq!(o.result, ResizeResult::Sent { size: (1024, 600) });

        // Server switches to 2 screens before answering: support turns off and in_flight clears.
        let act = st
            .on_extended_desktop_size(0, 0, 1600, 600, &encode_screens(&[s1, s2]))
            .unwrap();
        assert_eq!(act.support_changed, Some(false));
        assert_eq!(
            act.resize_outcome,
            Some(ResizeOutcome {
                id: 1,
                asked: (1024, 600),
                result: ResizeResult::Unsupported,
            })
        );
        assert!(st.answer_deadline().is_none());

        // Server returns to 1 screen at 800x600: requesting 1024x600 again actually sends.
        let act = st
            .on_extended_desktop_size(0, 0, 800, 600, &encode_screens(&[s1]))
            .unwrap();
        assert_eq!(act.support_changed, Some(true));
        let (pkt2, o2) = st.request_resize(1024, 600, 2, false, t0 + Duration::from_secs(2));
        assert!(pkt2.is_some(), "must not treat stale in_flight as active");
        assert_eq!(o2.result, ResizeResult::Sent { size: (1024, 600) });
    }
}
