//! Native Remote Desktop (VNC + RDP) pane view: live GPUI `RenderImage` rendering with
//! zero-leak `window.drop_image` lifecycle, compact control strip, keyboard/mouse coordinate
//! forwarding gated by focus and view-only mode, password prompt, and disconnect banner.

use crate::app;
use crate::banner::{CertChange, Click, DownBanner, EditForm};
use crate::disconnect::{self, Action, FormKind, KeyOutcome, Mods, Reason};
use crate::ext_connect::{Attempt, CancelOnDrop, Use, refused_text};
use crate::pane_question::{Kind, Question, QuestionId};
use crate::session_down::{BannerWindowKey, EditAction, StartKind};
use crate::theme::Theme;
use crate::ui::flex::LayoutExt;
use crate::ui::palette::{self, Palette, hsla};
use crate::ui::scale::{R_CARD, R_CONTROL, T_BODY, T_SMALL};
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::widgets::{Btn, checkbox, message};
use crate::view::TermSettings;
use gpui::{
    AnyElement, App, AppContext as _, Bounds, ClipboardItem, Context, Corners, Entity,
    EventEmitter, FocusHandle, Focusable, InteractiveElement, IntoElement, KeyDownEvent,
    KeyUpEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Pixels,
    Render, RenderImage, ScrollDelta, ScrollWheelEvent, StatefulInteractiveElement, Styled,
    Subscription, Task, Window, canvas, div, fill, point, px, size,
};
use nekoterm_core::remote_desktop::{
    CertFault, CertPins, DisconnectReason, PinOutcome, PinStatus, RdpClipboardMode,
    RdpSecurityMode, RemoteDesktopCommand, RemoteDesktopConfig, RemoteDesktopEvent as CoreEvent,
    RemoteDesktopProtocol, RemoteDesktopSession, ResizeOutcome, ResizeResult, VncQuality,
};
use nekoterm_store::lease::Leased;
use nekoterm_store::model::{
    RdpClipboardMode as StoreClipboardMode, RdpSecurityMode as StoreSecurityMode, RdpSession,
    VncSession,
};
use nekoterm_store::{SecretKey, SecretString};
use sha2::{Digest, Sha256};
use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

pub const BAR_HEIGHT: f32 = 26.0;

/// Default RDP graphics pipeline (`MS-RDPEGFX`) setting when a bookmark leaves `gfx` unset.
/// Stays off until verified against real Windows servers.
pub const DEFAULT_RDP_GFX: bool = false;

pub type SavedRdPassword = Arc<Leased<Zeroizing<String>>>;

/// Everything needed to open or reconnect a Remote Desktop tab.
#[derive(Clone)]
pub struct RemoteDesktopPlan {
    pub protocol: RemoteDesktopProtocol,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub domain: Option<String>,
    pub password: Option<SavedRdPassword>,
    pub width: u16,
    pub height: u16,
    pub tls_accept_self_signed: bool,
    pub security_mode: RdpSecurityMode,
    pub clipboard_mode: RdpClipboardMode,
    pub gfx: bool,
    pub play_sound: bool,
    pub clipboard_images: bool,
    pub vnc_quality: VncQuality,
    /// What the control strip shows when a tab opens with this plan (the bookmark's settings).
    /// Read once, by `RemoteDesktopView::new`; a running tab keeps its own (`SessionToggles`).
    pub start_toggles: SessionToggles,
    pub label: String,
    pub bookmark_id: Option<String>,
    pub trust: Option<Box<crate::binding_trust::Trust>>,
    pub terminal: crate::appearance::Layers,
    pub notices: Vec<String>,
    pub private: bool,
    /// A password that comes from an external password manager (looked up before dialling).
    pub external: crate::ext_connect::External,
}

impl std::fmt::Debug for RemoteDesktopPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteDesktopPlan")
            .field("protocol", &self.protocol)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("has_password", &self.password.is_some())
            .field("security_mode", &self.security_mode)
            .field("clipboard_mode", &self.clipboard_mode)
            .field("gfx", &self.gfx)
            .field("play_sound", &self.play_sound)
            .field("clipboard_images", &self.clipboard_images)
            .field("vnc_quality", &self.vnc_quality)
            .field("start_toggles", &self.start_toggles)
            .field("private", &self.private)
            .finish()
    }
}

impl RemoteDesktopPlan {
    pub fn from_rdp(
        label: String,
        bookmark_id: Option<String>,
        r: &RdpSession,
        password: Option<SavedRdPassword>,
    ) -> Self {
        Self {
            protocol: RemoteDesktopProtocol::Rdp,
            host: r.host.clone(),
            port: r.port,
            username: r.username.clone(),
            domain: r.domain.clone(),
            password,
            width: r.width,
            height: r.height,
            tls_accept_self_signed: r.tls_accept_self_signed,
            security_mode: match r.security_mode {
                StoreSecurityMode::Auto => RdpSecurityMode::Auto,
                StoreSecurityMode::NlaOnly => RdpSecurityMode::NlaOnly,
                StoreSecurityMode::TlsOnly => RdpSecurityMode::TlsOnly,
            },
            clipboard_mode: match r.clipboard_mode {
                StoreClipboardMode::Off => RdpClipboardMode::Off,
                StoreClipboardMode::Manual => RdpClipboardMode::Manual,
                StoreClipboardMode::Bidirectional => RdpClipboardMode::Bidirectional,
            },
            gfx: r.gfx.unwrap_or(DEFAULT_RDP_GFX),
            play_sound: r.play_sound,
            clipboard_images: r.clipboard_images,
            vnc_quality: VncQuality::High,
            start_toggles: SessionToggles {
                auto_resize: r.dynamic_resize,
                view_only: r.view_only,
                scale_to_fit: r.scale_to_fit,
            },
            label,
            bookmark_id,
            trust: None,
            terminal: Default::default(),
            notices: Vec::new(),
            private: false,
            external: Default::default(),
        }
    }

    pub fn from_vnc(
        label: String,
        bookmark_id: Option<String>,
        v: &VncSession,
        password: Option<SavedRdPassword>,
    ) -> Self {
        Self {
            protocol: RemoteDesktopProtocol::Vnc,
            host: v.host.clone(),
            port: v.port,
            username: v.username.clone(),
            domain: None,
            password,
            width: 1280,
            height: 720,
            tls_accept_self_signed: v.tls_accept_self_signed,
            security_mode: RdpSecurityMode::Auto,
            clipboard_mode: RdpClipboardMode::Off,
            gfx: false,
            play_sound: false,
            clipboard_images: false,
            vnc_quality: VncQuality::parse_lenient(&v.quality),
            // VNC supports ExtendedDesktopSize auto-resize, off by default because resizing
            // changes the remote desktop for everyone connected.
            start_toggles: SessionToggles {
                auto_resize: v.dynamic_resize,
                view_only: v.view_only,
                scale_to_fit: v.scale_to_fit,
            },
            label,
            bookmark_id,
            trust: None,
            terminal: Default::default(),
            notices: Vec::new(),
            private: false,
            external: Default::default(),
        }
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn target(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    pub fn kind_label(&self) -> &'static str {
        match self.protocol {
            RemoteDesktopProtocol::Rdp => "rdp",
            RemoteDesktopProtocol::Vnc => "vnc",
        }
    }

    pub fn is_stale(&self) -> bool {
        self.password
            .as_ref()
            .is_some_and(|p| p.was_wiped_by_lock())
    }

    pub fn release_password(&self) {
        if let Some(p) = &self.password {
            p.release();
        }
    }
}

pub enum RemoteDesktopViewEvent {
    TitleChanged,
    Close,
    Established,
    Notice(String),
    WantsFocus,
    ClaimKeyboard,
    ReconnectRequested,
    Bell,
    /// Open Settings on the list of pinned certificates (RDP, VNC) (a stored pin cannot be read).
    OpenPinnedList,
}

// ---------------------------------------------------------------------------
// Pure coordinate & keystroke mapping (unit-tested)
// ---------------------------------------------------------------------------

/// Compute `(offset_x, offset_y, draw_w, draw_h)` for the framebuffer inside `(vw, vh)`.
pub fn fitted_rect(vw: f32, vh: f32, fb_w: u16, fb_h: u16) -> (f32, f32, f32, f32) {
    if vw <= 0.0 || vh <= 0.0 || fb_w == 0 || fb_h == 0 {
        return (0.0, 0.0, 0.0, 0.0);
    }
    let fw = f32::from(fb_w);
    let fh = f32::from(fb_h);
    let scale = (vw / fw).min(vh / fh);
    let dw = fw * scale;
    let dh = fh * scale;
    let ox = (vw - dw) * 0.5;
    let oy = (vh - dh) * 0.5;
    (ox, oy, dw, dh)
}

/// Map local canvas coordinates `(mx, my)` to framebuffer pixel coordinates `(fb_x, fb_y)`.
pub fn map_viewport_to_fb(
    (mx, my): (f32, f32),
    (vw, vh): (f32, f32),
    (fb_w, fb_h): (u16, u16),
    scale_to_fit: bool,
    (scroll_x, scroll_y): (f32, f32),
) -> Option<(u16, u16)> {
    if vw <= 0.0 || vh <= 0.0 || fb_w == 0 || fb_h == 0 {
        return None;
    }
    let (fx, fy) = if scale_to_fit {
        let (ox, oy, dw, dh) = fitted_rect(vw, vh, fb_w, fb_h);
        if dw <= 0.0 || dh <= 0.0 || mx < ox || my < oy || mx > ox + dw || my > oy + dh {
            return None;
        }
        (
            ((mx - ox) / dw) * f32::from(fb_w),
            ((my - oy) / dh) * f32::from(fb_h),
        )
    } else {
        let px = mx + scroll_x.max(0.0);
        let py = my + scroll_y.max(0.0);
        if px < 0.0 || py < 0.0 || px >= f32::from(fb_w) || py >= f32::from(fb_h) {
            return None;
        }
        (px, py)
    };
    let x = (fx.floor() as i32).clamp(0, i32::from(fb_w - 1)) as u16;
    let y = (fy.floor() as i32).clamp(0, i32::from(fb_h - 1)) as u16;
    Some((x, y))
}

/// Map a GPUI keystroke to an X11 keysym for VNC.
pub fn keystroke_to_vnc_keysym(key: &str, key_char: Option<&str>, shift: bool) -> Option<u32> {
    let special = match key {
        "backspace" => Some(0xFF08),
        "tab" => Some(0xFF09),
        "enter" | "return" => Some(0xFF0D),
        "escape" => Some(0xFF1B),
        "insert" => Some(0xFF63),
        "delete" => Some(0xFFFF),
        "home" => Some(0xFF50),
        "end" => Some(0xFF57),
        "pageup" => Some(0xFF55),
        "pagedown" => Some(0xFF56),
        "left" => Some(0xFF51),
        "up" => Some(0xFF52),
        "right" => Some(0xFF53),
        "down" => Some(0xFF54),
        "f1" => Some(0xFFBE),
        "f2" => Some(0xFFBF),
        "f3" => Some(0xFFC0),
        "f4" => Some(0xFFC1),
        "f5" => Some(0xFFC2),
        "f6" => Some(0xFFC3),
        "f7" => Some(0xFFC4),
        "f8" => Some(0xFFC5),
        "f9" => Some(0xFFC6),
        "f10" => Some(0xFFC7),
        "f11" => Some(0xFFC8),
        "f12" => Some(0xFFC9),
        "shift" => Some(0xFFE1),
        "control" => Some(0xFFE3),
        "alt" => Some(0xFFE9),
        "super" | "platform" => Some(0xFFEB),
        "space" => Some(0x0020),
        "menu" => Some(0xFF67),
        _ => None,
    };
    if let Some(ks) = special {
        return Some(ks);
    }
    if let Some(ch) = key_char.and_then(|s| s.chars().next())
        && !ch.is_control()
    {
        let code = ch as u32;
        return Some(if (0x20..=0x7E).contains(&code) {
            code
        } else {
            0x0100_0000 | code
        });
    }
    if key.chars().count() == 1 {
        let ch = key.chars().next()?;
        let ch = if shift && ch.is_ascii_lowercase() {
            ch.to_ascii_uppercase()
        } else {
            ch
        };
        let code = ch as u32;
        if (0x20..=0x7E).contains(&code) {
            return Some(code);
        }
    }
    None
}

/// Said once per session when the RDP server takes no Unicode keyboard input and a character that
/// is not on the US layout was typed (`CoreEvent::UnicodeInputUnavailable`).
fn unicode_input_unavailable_notice(clipboard_on: bool) -> &'static str {
    if clipboard_on {
        "This server can't type that character. Paste it instead."
    } else {
        "This server can't type that character."
    }
}

/// Mouse-wheel scrolling in notches. The server scrolls one notch per wheel event it gets (RDP
/// 120 units, VNC buttons 4 and 5), so a precision touchpad, which sends many tiny deltas, must
/// not turn each of them into a notch: fractions are added up per axis and a notch goes out only
/// when a whole one has built up. One counter per axis.
#[derive(Debug, Default)]
pub(crate) struct WheelAccumulator {
    /// What has built up so far, in notches. Its sign is the direction of the build-up.
    notches: f32,
    /// When the last wheel event came; what built up is dropped after a pause (`FORGET_AFTER`).
    last: Option<std::time::Instant>,
}

/// Lines to a wheel notch when the system's setting cannot be read (the Windows default).
const DEFAULT_LINES_PER_NOTCH: f32 = 3.0;

/// How many lines one wheel notch scrolls: the system setting on Windows ("lines to scroll each
/// time" in the mouse settings; gpui reports a wheel click as that many lines), three elsewhere.
/// A setting of "one screen at a time" or a nonsense value counts as three.
pub(crate) fn system_lines_per_notch() -> f32 {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            SPI_GETWHEELSCROLLLINES, SystemParametersInfoW,
        };
        let mut lines: u32 = 0;
        // SAFETY: `lines` is a valid, writable u32, which is what SPI_GETWHEELSCROLLLINES wants.
        let ok = unsafe {
            SystemParametersInfoW(SPI_GETWHEELSCROLLLINES, 0, (&raw mut lines).cast(), 0)
        };
        if ok != 0 {
            return lines_per_notch_from_setting(lines);
        }
    }
    DEFAULT_LINES_PER_NOTCH
}

/// The setting as a line count: 0 (no scrolling) and "a screen at a time" (`u32::MAX`) and
/// anything absurd fall back to the default. Only Windows reads the setting.
#[cfg_attr(not(windows), allow(dead_code))]
fn lines_per_notch_from_setting(lines: u32) -> f32 {
    if (1..=100).contains(&lines) {
        lines as f32
    } else {
        DEFAULT_LINES_PER_NOTCH
    }
}

/// The horizontal part of a scroll as a vertical one, so the same counter can add it up.
fn horizontal_as_vertical(d: ScrollDelta) -> ScrollDelta {
    match d {
        ScrollDelta::Lines(p) => ScrollDelta::Lines(gpui::point(0.0, p.x)),
        ScrollDelta::Pixels(p) => ScrollDelta::Pixels(gpui::point(gpui::px(0.0), p.x)),
    }
}

/// The button bit of a wheel notch (RFB buttons 4 to 7): up 0x08, down 0x10, left 0x20, right
/// 0x40. `notches` is positive for up and for left, as gpui counts.
fn wheel_button_bit(horizontal: bool, notches: i32) -> u8 {
    match (horizontal, notches > 0) {
        (false, true) => 0x08,
        (false, false) => 0x10,
        (true, true) => 0x20,
        (true, false) => 0x40,
    }
}

impl WheelAccumulator {
    /// gpui `Pixels` deltas (Wayland) are 20 pixels to a notch.
    const PIXELS_PER_NOTCH: f32 = 20.0;
    /// What built up is dropped after this long without a wheel event, so half a notch from a
    /// swipe a minute ago does not turn a later nudge into a notch.
    const FORGET_AFTER: std::time::Duration = std::time::Duration::from_secs(1);
    /// One event never sends more than this many notches.
    const MAX_PER_EVENT: i32 = 8;

    /// Take one gpui delta (positive is up) at time `now`. `lines_per_notch` is the system's
    /// lines to a wheel notch (`system_lines_per_notch`): gpui reports `Lines` on Windows as
    /// `wheel_delta / 120 * lines_per_notch`, so a notch is that many lines. Returns the whole
    /// notches to send now: positive is up, negative is down, zero while a notch is still
    /// building up.
    pub(crate) fn push(
        &mut self,
        delta: ScrollDelta,
        lines_per_notch: f32,
        now: std::time::Instant,
    ) -> i32 {
        if self
            .last
            .is_some_and(|t| now.saturating_duration_since(t) >= Self::FORGET_AFTER)
        {
            self.notches = 0.0;
        }
        self.last = Some(now);
        let lines_per_notch = if lines_per_notch >= 1.0 && lines_per_notch.is_finite() {
            lines_per_notch
        } else {
            DEFAULT_LINES_PER_NOTCH
        };
        // A click is an event of at least one whole notch: that is what a mouse wheel sends
        // (120 units each), and it scrolls at once. Anything smaller is a touchpad's fraction.
        let (amount, click) = match delta {
            ScrollDelta::Lines(p) => (p.y / lines_per_notch, p.y.abs() >= lines_per_notch),
            ScrollDelta::Pixels(p) => (f32::from(p.y) / Self::PIXELS_PER_NOTCH, false),
        };
        if !amount.is_finite() || amount == 0.0 {
            return 0;
        }
        let dir = amount.signum();
        if click {
            self.notches = 0.0;
            let whole = (amount.abs().round() as i32).clamp(1, Self::MAX_PER_EVENT);
            return whole * dir as i32;
        }
        // A turn around drops what was built up the other way.
        if self.notches != 0.0 && self.notches.signum() != dir {
            self.notches = 0.0;
        }
        self.notches += amount;
        let whole = (self.notches.abs().floor() as i32).min(Self::MAX_PER_EVENT);
        self.notches -= dir * whole as f32;
        whole * dir as i32
    }

    /// Forget what has built up (the session ended or restarted).
    pub(crate) fn reset(&mut self) {
        self.notches = 0.0;
        self.last = None;
    }
}

/// Map a GPUI key name to an AT/XT Set 1 `(scancode, extended)` pair for RDP Fast-Path input.
pub fn keystroke_to_rdp_scancode(key: &str) -> Option<(u16, bool)> {
    let code = match key {
        "escape" => (0x01, false),
        "1" | "!" => (0x02, false),
        "2" | "@" => (0x03, false),
        "3" | "#" => (0x04, false),
        "4" | "$" => (0x05, false),
        "5" | "%" => (0x06, false),
        "6" | "^" => (0x07, false),
        "7" | "&" => (0x08, false),
        "8" | "*" => (0x09, false),
        "9" | "(" => (0x0A, false),
        "0" | ")" => (0x0B, false),
        "minus" | "-" | "_" => (0x0C, false),
        "equal" | "=" | "+" => (0x0D, false),
        "backspace" => (0x0E, false),
        "tab" => (0x0F, false),
        "q" => (0x10, false),
        "w" => (0x11, false),
        "e" => (0x12, false),
        "r" => (0x13, false),
        "t" => (0x14, false),
        "y" => (0x15, false),
        "u" => (0x16, false),
        "i" => (0x17, false),
        "o" => (0x18, false),
        "p" => (0x19, false),
        "[" | "{" | "leftbracket" => (0x1A, false),
        "]" | "}" | "rightbracket" => (0x1B, false),
        "enter" | "return" => (0x1C, false),
        "control" => (0x1D, false),
        "a" => (0x1E, false),
        "s" => (0x1F, false),
        "d" => (0x20, false),
        "f" => (0x21, false),
        "g" => (0x22, false),
        "h" => (0x23, false),
        "j" => (0x24, false),
        "k" => (0x25, false),
        "l" => (0x26, false),
        ";" | ":" | "semicolon" => (0x27, false),
        "'" | "\"" | "quote" => (0x28, false),
        "`" | "~" | "grave" => (0x29, false),
        "shift" => (0x2A, false),
        "\\" | "|" | "backslash" => (0x2B, false),
        "z" => (0x2C, false),
        "x" => (0x2D, false),
        "c" => (0x2E, false),
        "v" => (0x2F, false),
        "b" => (0x30, false),
        "n" => (0x31, false),
        "m" => (0x32, false),
        "," | "<" | "comma" => (0x33, false),
        "." | ">" | "period" => (0x34, false),
        "/" | "?" | "slash" => (0x35, false),
        "alt" => (0x38, false),
        "space" => (0x39, false),
        "capslock" => (0x3A, false),
        "f1" => (0x3B, false),
        "f2" => (0x3C, false),
        "f3" => (0x3D, false),
        "f4" => (0x3E, false),
        "f5" => (0x3F, false),
        "f6" => (0x40, false),
        "f7" => (0x41, false),
        "f8" => (0x42, false),
        "f9" => (0x43, false),
        "f10" => (0x44, false),
        "f11" => (0x57, false),
        "f12" => (0x58, false),
        "home" => (0x47, true),
        "up" => (0x48, true),
        "pageup" => (0x49, true),
        "left" => (0x4B, true),
        "right" => (0x4D, true),
        "end" => (0x4F, true),
        "down" => (0x50, true),
        "pagedown" => (0x51, true),
        "insert" => (0x52, true),
        "delete" => (0x53, true),
        "super" | "platform" => (0x5B, true),
        "menu" => (0x5D, true),
        _ => return None,
    };
    Some(code)
}

/// Does `next` point somewhere other than `prev` did (or was `prev` an edited one-off)? Then the
/// failures of the old target do not count against the new one (`session_down::StartKind`).
fn rdp_target_changed(
    prev: &RemoteDesktopPlan,
    prev_edited: bool,
    next: &RemoteDesktopPlan,
) -> bool {
    prev_edited
        || prev.protocol != next.protocol
        || prev.host != next.host
        || prev.port != next.port
        || prev.username != next.username
        || prev.domain != next.domain
        || prev.private != next.private
        || prev.tls_accept_self_signed != next.tls_accept_self_signed
        || prev.security_mode != next.security_mode
        || prev.clipboard_mode != next.clipboard_mode
        || prev.gfx != next.gfx
        || prev.play_sound != next.play_sound
        || prev.clipboard_images != next.clipboard_images
}

/// Where the password for the next start comes from. One value per tab, so Reconnect and Edit and
/// retry answer the same question the same way (`typed_password_survives`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CredentialSource {
    /// Nothing to send: the tab asks.
    None,
    /// The bookmark's saved password.
    Saved,
    /// A password typed into this tab's prompt.
    TypedThisTab,
}

impl CredentialSource {
    pub(crate) fn of(typed: bool, saved: bool) -> Self {
        if typed {
            Self::TypedThisTab
        } else if saved {
            Self::Saved
        } else {
            Self::None
        }
    }
}

/// The one rule for a password typed in this tab when the tab reconnects: it is reused for the same
/// target (same protocol, host, port, user and domain) on every path, and dropped when any of them
/// changes. (Auth failure and a vault lock clear it elsewhere.)
fn typed_password_survives(prev: &RemoteDesktopPlan, next: &RemoteDesktopPlan) -> bool {
    prev.protocol == next.protocol
        && prev.host == next.host
        && prev.port == next.port
        && login_identity(prev.domain.as_deref(), &prev.username)
            == login_identity(next.domain.as_deref(), &next.username)
        // A saved password in the new plan (the owner corrected the bookmark) replaces it.
        && next.password.is_none()
}

/// Who a domain and user field pair logs in as, the way the server will see it: `CORP\alice` with
/// no domain and `alice` with domain `CORP` are the same login.
fn login_identity(domain: Option<&str>, user: &str) -> (String, String) {
    nekoterm_core::remote_desktop::rdp::credssp::split_rdp_identity(domain, user)
}

/// What the Edit form shows in its user field: `DOMAIN\user` when the plan has a domain, so the
/// domain is visible and editable (`split_rdp_identity` reads it back).
fn edit_user_prefill(plan: &RemoteDesktopPlan) -> String {
    match plan
        .domain
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty())
    {
        Some(d) if !plan.username.contains('\\') => format!("{d}\\{}", plan.username),
        _ => plan.username.clone(),
    }
}

/// What an edited retry carries over from the old plan, decided in one place. The saved password,
/// a typed password and the bookmark link are never carried (the caller drops them). The control
/// strip's toggles are not part of the plan and not in this list: the tab keeps them on every
/// start (`SessionToggles`).
#[derive(Debug, PartialEq, Eq)]
struct EditCarry {
    target_changed: bool,
    keeps_typed_password: bool,
    username: String,
    domain: Option<String>,
    tls_accept_self_signed: bool,
    clipboard_mode: RdpClipboardMode,
    clipboard_images: bool,
}

impl EditCarry {
    /// `old` is the plan being edited, `t` the validated form.
    fn new(old: &RemoteDesktopPlan, t: &disconnect::Target) -> Self {
        let target_changed = old.host != t.host || old.port != t.port;
        // The field is carried as it shows: untouched means the old pair exactly; anything else is
        // read back with `split_rdp_identity`. The domain is not secret, so it goes to a new host too.
        let (username, domain) = if old.protocol != RemoteDesktopProtocol::Rdp {
            (t.user.clone(), None)
        } else if t.user == edit_user_prefill(old) {
            (old.username.clone(), old.domain.clone())
        } else {
            let (dom, usr) = login_identity(None, &t.user);
            if dom.is_empty() {
                // Bare name, UPN or `.\name`: keep exactly what was typed.
                (t.user.trim().to_string(), None)
            } else {
                (usr, Some(dom))
            }
        };
        let clipboard_mode =
            if target_changed && old.clipboard_mode == RdpClipboardMode::Bidirectional {
                RdpClipboardMode::Manual
            } else {
                old.clipboard_mode
            };
        Self {
            target_changed,
            keeps_typed_password: !target_changed
                && login_identity(domain.as_deref(), &username)
                    == login_identity(old.domain.as_deref(), &old.username),
            username,
            domain,
            // It accepts ANY certificate, so it is bound to the host and port it was chosen for.
            tls_accept_self_signed: old.tls_accept_self_signed && !target_changed,
            clipboard_mode,
            // Image sharing is dropped when redirecting a tab to a different host or port.
            clipboard_images: old.clipboard_images && !target_changed,
        }
    }
}

/// The control strip's toggles. They are session state, not part of the connection plan: a tab
/// starts with the plan's `start_toggles` (the bookmark's settings) and from then on owns them.
/// The rule for later starts in the same tab is one rule: every start keeps them, whether it is
/// Reconnect through the bookmark (`restart` with a fresh plan), Reconnect without one
/// (`restart_same`), Edit and retry, or a password retry. A new tab starts from the bookmark again.
/// Auto-resize only decides at run time whether to ask the server for the pane's size; the client
/// always advertises resize support (RDP Display Control or VNC ExtendedDesktopSize). All three
/// toggles apply to both protocols (VNC starts with Auto-resize off unless the bookmark enables it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionToggles {
    pub auto_resize: bool,
    pub view_only: bool,
    pub scale_to_fit: bool,
}

/// Reconnect keeps the toggles of this tab (`SessionToggles`), not the bookmark's. Each toggle
/// whose state in the tab differs from what the bookmark starts a tab with is named, so the
/// banner says what Reconnect will keep.
fn toggle_difference_notes(tab: SessionToggles, bookmark: SessionToggles) -> Vec<String> {
    let word = |on: bool| if on { "on" } else { "off" };
    let mut notes = Vec::new();
    for (name, now, saved) in [
        ("Auto-resize", tab.auto_resize, bookmark.auto_resize),
        ("View only", tab.view_only, bookmark.view_only),
        ("Scale to fit", tab.scale_to_fit, bookmark.scale_to_fit),
    ] {
        if now != saved {
            notes.push(format!(
                "Reconnecting keeps {name} {} in this tab (the bookmark has it {}).",
                word(now),
                word(saved)
            ));
        }
    }
    notes
}

/// Where a desktop resize the client asked for stands (`ResizeState::phase`). The size the
/// desktop has reached is the view's `fb_size`; this holds only what was asked, so "asked for"
/// and "reached" are no longer one field. Every request ends: the session answers each
/// `RequestResize` with a `ResizeOutcome` carrying the request's id, and a layout it sent ends
/// with the server's resize to the sent size or with `ResizeResult::NoAnswer`.
///
/// Transitions (`want`, `fire`, `outcome`, `resized`, `cancel`, `set_supported`):
/// - `Idle` -> `Scheduled` when the pane wants a size the desktop is not at and that was not
///   declined; `Scheduled` -> `Asked { id }` when the debounce ends (`fire` picks a new id).
/// - Only an outcome with the current request's id counts; any other (an earlier request, even
///   of the same size) is ignored.
/// - `Asked` -> `Requested { sent }` on `Sent`/`InFlight` (the size the session really asked the
///   server for); -> `Idle` on every "not sent" outcome (`AlreadyAtSize` declines the pane size
///   when the session's aligned size differs from it); -> `Unsupported` on `Unsupported`.
/// - `Requested` -> `Idle` on a resize to the sent size (a sent size other than the pane's is
///   declined) or on `NoAnswer` (declined). A resize to any other size (the answer to an earlier
///   layout, or the server's own) keeps it waiting, so a server that clamps is declined after
///   `RESIZE_ANSWER_WAIT`, not at once.
/// - A resize outside `Requested` is the server's own: in `Idle` it clears the decline only when
///   the size really changed (a same-size reactivation changes nothing); `Scheduled` and `Asked`
///   keep going.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ResizePhase {
    /// No live session, or the server has no Display Control channel: nothing is asked.
    Unsupported,
    /// Nothing waiting. `declined` is a pane size the server (or the session's alignment) could
    /// not reach; it is not asked for again until the server changes size on its own, the pane
    /// wants another size, or resizing is switched off and on (`cancel`).
    Idle { declined: Option<(u16, u16)> },
    /// The pane wants `target`; the request goes to the session when the debounce ends (`fire`).
    Scheduled { target: (u16, u16) },
    /// `RequestResize { id }` for `target` was given to the session; its outcome has not come.
    Asked { target: (u16, u16), id: u64 },
    /// The session sent the server a layout for `sent` (its aligned size for `target`); the
    /// server's resize to `sent` is the answer.
    Requested {
        target: (u16, u16),
        sent: (u16, u16),
        id: u64,
    },
}

/// Whether the session has been told about the last `cancel` (`RemoteDesktopCommand::CancelResize`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CancelDelivery {
    /// Nothing owed.
    Delivered,
    /// The command channel was full: send `CancelResize` before anything else resize-related.
    Owed,
}

/// The view's resize bookkeeping: the phase, the request-id counter and an owed cancel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ResizeState {
    phase: ResizePhase,
    /// The id of the last request given to the session (ids start at 1).
    last_id: u64,
    cancel: CancelDelivery,
}

impl PartialEq<ResizePhase> for ResizeState {
    fn eq(&self, other: &ResizePhase) -> bool {
        self.phase == *other
    }
}

impl ResizeState {
    pub(crate) fn new() -> Self {
        Self {
            phase: ResizePhase::Unsupported,
            last_id: 0,
            cancel: CancelDelivery::Delivered,
        }
    }

    pub(crate) fn phase(self) -> ResizePhase {
        self.phase
    }

    pub(crate) fn is_supported(self) -> bool {
        self.phase != ResizePhase::Unsupported
    }

    /// The session ended: nothing is asked and nothing is owed to it. The id counter goes on, so
    /// an outcome from the old session can never match a request in the next one.
    pub(crate) fn reset(&mut self) {
        self.phase = ResizePhase::Unsupported;
        self.cancel = CancelDelivery::Delivered;
    }

    /// The session says whether the server has Display Control.
    pub(crate) fn set_supported(&mut self, yes: bool) {
        self.phase = match (self.phase, yes) {
            (_, false) => ResizePhase::Unsupported,
            (ResizePhase::Unsupported, true) => ResizePhase::Idle { declined: None },
            (s, true) => s,
        };
    }

    /// Auto-resize or view-only was switched: stop waiting and forget any declined size, so
    /// turning resizing back on asks again. The view sends `CancelResize` with it
    /// (`RemoteDesktopView::cancel_resize`); `cancel_not_delivered` records a refused send.
    pub(crate) fn cancel(&mut self) {
        if self.is_supported() {
            self.phase = ResizePhase::Idle { declined: None };
        }
    }

    /// `CancelResize` could not be given to the session: it is owed.
    pub(crate) fn cancel_not_delivered(&mut self) {
        self.cancel = CancelDelivery::Owed;
    }

    pub(crate) fn cancel_owed(self) -> bool {
        self.cancel == CancelDelivery::Owed
    }

    /// The owed `CancelResize` was given to the session.
    pub(crate) fn cancel_delivered(&mut self) {
        self.cancel = CancelDelivery::Delivered;
    }

    /// Defer a scheduled resize without firing (e.g. while `CancelResize` is still owed) so the
    /// next `want` re-arms the debounce timer.
    pub(crate) fn defer_scheduled(&mut self) {
        if matches!(self.phase, ResizePhase::Scheduled { .. }) {
            self.phase = ResizePhase::Idle { declined: None };
        }
    }

    /// The pane wants `target` while the desktop is at `fb`; `allowed` is whether resizing is on
    /// now (Auto-resize on, not view-only, connected). Returns the size to start a debounce for.
    pub(crate) fn want(
        &mut self,
        target: Option<(u16, u16)>,
        fb: (u16, u16),
        allowed: bool,
    ) -> Option<(u16, u16)> {
        use ResizePhase as P;
        if !allowed {
            if matches!(self.phase, P::Scheduled { .. }) {
                self.phase = P::Idle { declined: None };
            }
            return None;
        }
        let t = target?;
        match self.phase {
            P::Unsupported => None,
            P::Idle { declined } => {
                if t == fb || declined == Some(t) {
                    None
                } else {
                    self.phase = P::Scheduled { target: t };
                    Some(t)
                }
            }
            P::Scheduled { target } if target == t => None,
            P::Scheduled { .. } if t == fb => {
                self.phase = P::Idle { declined: None };
                None
            }
            // Under way: its outcome or answer comes first; a pane back at the current size waits.
            P::Asked { target, .. } | P::Requested { target, .. } if target == t || t == fb => None,
            P::Scheduled { .. } | P::Asked { .. } | P::Requested { .. } => {
                self.phase = P::Scheduled { target: t };
                Some(t)
            }
        }
    }

    /// The debounce for `target` ended with the desktop at `fb`. Returns the id to send the
    /// request with, or `None` when nothing is to be sent.
    pub(crate) fn fire(&mut self, target: (u16, u16), fb: (u16, u16)) -> Option<u64> {
        match self.phase {
            ResizePhase::Scheduled { target: t } if t == target => {
                if fb == t {
                    self.phase = ResizePhase::Idle { declined: None };
                    None
                } else {
                    self.last_id += 1;
                    self.phase = ResizePhase::Asked {
                        target: t,
                        id: self.last_id,
                    };
                    Some(self.last_id)
                }
            }
            _ => None,
        }
    }

    /// The session reports what it did with a request (or that a sent layout got no answer).
    /// Only the outcome of the current request (same id) counts.
    pub(crate) fn outcome(&mut self, o: ResizeOutcome) {
        use ResizePhase as P;
        self.phase = match (self.phase, o.result) {
            (P::Asked { target, id }, r) if o.id == id => match r {
                ResizeResult::Sent { size } | ResizeResult::InFlight { size } => P::Requested {
                    target,
                    sent: size,
                    id,
                },
                ResizeResult::AlreadyAtSize { size } => P::Idle {
                    declined: (size != target).then_some(target),
                },
                ResizeResult::NoAnswer { .. } => P::Idle {
                    declined: Some(target),
                },
                ResizeResult::Unsupported => P::Unsupported,
                ResizeResult::ViewOnly | ResizeResult::Superseded | ResizeResult::Cancelled => {
                    P::Idle { declined: None }
                }
            },
            (P::Requested { target, id, .. }, ResizeResult::NoAnswer { .. }) if o.id == id => {
                P::Idle {
                    declined: Some(target),
                }
            }
            (s, _) => s,
        };
    }

    /// The server changed the desktop from `old` to `new` (`new` may equal `old`).
    pub(crate) fn resized(&mut self, old: (u16, u16), new: (u16, u16)) {
        use ResizePhase as P;
        self.phase = match self.phase {
            P::Unsupported => P::Unsupported,
            // The answer to our layout; a sent size other than the pane's is declined.
            P::Requested { target, sent, .. } if new == sent => P::Idle {
                declined: (new != target).then_some(target),
            },
            // Another size: an earlier layout's answer or the server's own; ours keeps waiting.
            s @ P::Requested { .. } => s,
            // The server resized on its own: an earlier decline no longer stands, unless nothing
            // changed (a same-size reactivation).
            P::Idle { declined } => P::Idle {
                declined: if old == new { declined } else { None },
            },
            // On its own, while ours is still waiting or with the session: ours goes on.
            s @ (P::Scheduled { .. } | P::Asked { .. }) => s,
        };
    }

    #[cfg(test)]
    pub(crate) fn at(phase: ResizePhase) -> Self {
        Self {
            phase,
            ..Self::new()
        }
    }
}

/// Why the Auto-resize chip cannot be used now, for its tooltip (`None`: it can).
fn auto_resize_unavailable_reason(
    protocol: RemoteDesktopProtocol,
    connected: bool,
    supported: bool,
    view_only: bool,
) -> Option<&'static str> {
    if !connected {
        Some("Auto-resize: available once connected")
    } else if view_only {
        Some("Auto-resize: off while view-only")
    } else if !supported {
        match protocol {
            RemoteDesktopProtocol::Rdp => {
                Some("Auto-resize: this server does not offer dynamic resize")
            }
            RemoteDesktopProtocol::Vnc => Some(
                "Auto-resize: this VNC server does not support resizing, refused it, or has more than one screen.",
            ),
        }
    } else {
        None
    }
}

fn next_vnc_quality(q: VncQuality) -> VncQuality {
    match q {
        VncQuality::Lossless => VncQuality::High,
        VncQuality::High => VncQuality::Medium,
        VncQuality::Medium => VncQuality::Low,
        VncQuality::Low => VncQuality::Lossless,
    }
}

fn normalize_clipboard_for_hash(text: &str) -> String {
    let mut norm = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' {
            if chars.peek() == Some(&'\n') {
                let _ = chars.next();
            }
            norm.push('\n');
        } else {
            norm.push(c);
        }
    }
    nekoterm_core::remote_desktop::sanitize_clipboard(&norm)
}

/// VNC clipboard text is Latin-1 (RFB): does `text` hold characters that arrive as `?`?
fn vnc_clipboard_lossy(text: &str) -> bool {
    text.chars().any(|c| c as u32 > 0xFF)
}

/// The one-time note for a paste key in a VNC tab: the paste reads the server's clipboard, and
/// the local one holds something the server has not been sent.
fn vnc_paste_hint_due(
    local: Option<&str>,
    last_synced: Option<[u8; 32]>,
    already_told: bool,
) -> bool {
    !already_told
        && local
            .filter(|t| !t.is_empty())
            .is_some_and(|t| last_synced != Some(clip_sha256(t)))
}

const VNC_PASTE_HINT: &str = "Paste uses the server's clipboard. Use Send clipboard first.";
const VNC_LATIN1_NOTE: &str = "VNC clipboard is Latin-1: other characters went as ?.";

/// How long the check that the host answers waits before the password is asked for (B1-9).
const REACH_PROBE_TIMEOUT: Duration = Duration::from_secs(8);

/// Does something accept a TCP connection at `host:port`? The password question comes only after
/// this answers yes, as SSH checks the host before it asks (B1-9). Only a name that does not
/// resolve, a refusal and an unreachable network end it early, with the reason the real connect
/// would give; a timeout or anything else goes ahead and asks.
fn probe_reach(host: &str, port: u16, timeout: Duration) -> Result<(), Reason> {
    use nekoterm_core::stream::{Fault, name_not_resolved};
    use std::net::{TcpStream, ToSocketAddrs};
    let reason = |e: &std::io::Error| {
        Reason::from_fault(
            disconnect::Transport::Ssh,
            Fault::of(e),
            false,
            &e.to_string(),
        )
    };
    let addrs = (host, port)
        .to_socket_addrs()
        .map_err(|e| reason(&name_not_resolved(e)))?;
    let mut last = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(_) => return Ok(()),
            Err(e) => last = Some(e),
        }
    }
    // Only a refusal or an unreachable network is shown early. A host that is merely slow (a
    // timeout) or fails some other way is asked about as before: the real connect has 15 s and
    // says what it finds.
    match last {
        Some(e) if matches!(Fault::of(&e), Fault::Refused | Fault::NetworkUnreachable) => {
            Err(reason(&e))
        }
        Some(_) => Ok(()),
        None => Err(Reason::HostNotFound),
    }
}

fn clip_sha256(text: &str) -> [u8; 32] {
    let clean = normalize_clipboard_for_hash(text);
    let mut h = Sha256::new();
    h.update(clean.as_bytes());
    h.finalize().into()
}

fn clip_bytes_sha256(bytes: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().into()
}

fn aligned_resize_target(vw: f32, vh: f32) -> Option<(u16, u16)> {
    if !vw.is_finite() || !vh.is_finite() || vw < 200.0 || vh < 200.0 {
        return None;
    }
    let w = ((vw.floor() as i32).clamp(200, 4096) as u16 & !1).max(200);
    let h = (vh.floor() as i32).clamp(200, 4096) as u16;
    Some((w, h))
}

fn button_bit(b: MouseButton) -> u8 {
    match b {
        MouseButton::Left => 0x01,
        MouseButton::Middle => 0x02,
        MouseButton::Right => 0x04,
        _ => 0,
    }
}

// ---------------------------------------------------------------------------
// View State & GPUI Render
// ---------------------------------------------------------------------------

enum Phase {
    NeedPassword {
        field: Entity<TextField>,
        save_checked: bool,
        error: Option<String>,
        _sub: Subscription,
    },
    Connecting,
    Connected,
    Down(Reason),
}

/// Minimum interval between `FrameUpdated` UI notifications (~60 Hz).
const FRAME_PACE_INTERVAL: Duration = Duration::from_millis(16);

/// Maximum number of consecutive `CoreEvent::FrameUpdated` events coalesced in a single poll turn
/// so an unbounded flood can never starve the UI event loop.
const MAX_COALESCE: usize = 256;

/// Coalesce up to [`MAX_COALESCE`] consecutive `CoreEvent::FrameUpdated` events using `try_next`,
/// keeping the latest `FrameUpdated` without dropping or reordering any non-`FrameUpdated` event.
fn coalesce_frame_event<F>(first: CoreEvent, mut try_next: F) -> (CoreEvent, Option<CoreEvent>)
where
    F: FnMut() -> Option<CoreEvent>,
{
    if !matches!(first, CoreEvent::FrameUpdated { .. }) {
        return (first, None);
    }
    let mut latest = first;
    for _ in 0..MAX_COALESCE {
        let Some(next) = try_next() else {
            break;
        };
        if matches!(next, CoreEvent::FrameUpdated { .. }) {
            latest = next;
        } else {
            return (latest, Some(next));
        }
    }
    (latest, None)
}

pub struct RemoteDesktopView {
    focus: FocusHandle,
    dialog_focus: FocusHandle,
    plan: RemoteDesktopPlan,
    theme: Arc<Theme>,
    settings: TermSettings,
    pane_size: Option<gpui::Size<Pixels>>,
    canvas_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    fb_size: (u16, u16),
    desktop_name: String,
    phase: Phase,
    session: Option<RemoteDesktopSession>,
    /// Monotonic generation incremented whenever `session` is replaced or cleared.
    session_gen: u64,
    session_password: Option<Zeroizing<String>>,
    /// The password is being looked up in an external password manager; dropping this cancels.
    ext_wait: Option<ExtWait>,
    /// The password of the running (or last) attempt is the one a manager gave. Set by `start`.
    sent_from_manager: bool,
    current_image: Option<Arc<RenderImage>>,
    /// True once `current_image` has been painted by `render()` (and therefore may have been
    /// uploaded to the GPU texture atlas and requires `window.drop_image` on replacement).
    current_image_presented: bool,
    retired_images: Vec<Arc<RenderImage>>,
    fb_dirty: bool,
    visible: bool,
    hidden_dirty: bool,
    fb_seq: u64,
    last_frame_notify: Option<Instant>,
    frame_pace_task: Option<Task<()>>,
    image_gen: u64,
    image_in_flight: bool,
    image_task: Option<Task<()>>,
    remote_clipboard: Option<String>,
    last_synced_clip_hash: Option<[u8; 32]>,
    /// True once the remote RDP server announced an image on its clipboard (`ServerClipboardImageOffered`).
    remote_image_offered: bool,
    /// True while a user-initiated `RequestClipboardImage` is waiting for `ServerClipboardImage`.
    remote_image_pending: bool,
    /// Remote PNG held for "Save image as..." when Wayland data-control is unavailable.
    remote_image_saveable: Option<Arc<[u8]>>,
    /// SHA-256 of the last clipboard image synced to or from the remote clipboard (outbound dedup).
    last_synced_image_hash: Option<[u8; 32]>,
    /// Generation counter cancelling stale background inbound clipboard image writes.
    clip_image_gen: u64,
    _clip_image_task: Option<Task<()>>,
    /// Generation counter cancelling stale background outbound clipboard image encodes.
    clip_send_gen: u64,
    _clip_send_task: Option<Task<()>>,
    /// Tab-owned audio mute toggle (default unmuted; survives reconnects like `toggles`).
    audio_muted: bool,
    /// An audio mute change refused by a full command channel; retried until delivered or session end.
    owed_audio_muted: Option<bool>,
    _owed_audio_mute_task: Option<Task<()>>,
    /// Listens for a one-time "audio unavailable" report from the session's audio sink.
    _audio_notice_task: Option<Task<()>>,
    #[cfg(test)]
    test_image_clip_result: Option<Result<(), crate::image_clipboard::ImageClipboardError>>,
    /// The VNC paste hint was shown in this session (`vnc_paste_hint_due`).
    vnc_paste_told: bool,
    /// The control strip's toggles; owned by the tab, kept across restarts (`SessionToggles`).
    toggles: SessionToggles,
    /// VNC picture quality preset; owned by the tab and kept across restarts like `toggles`.
    vnc_quality: VncQuality,
    /// Set when the user clicked "Reconnect without the graphics pipeline" after an unsupported
    /// codec: keeps `plan.gfx` off for this tab across subsequent bookmark reconnects to the same
    /// host and port without modifying the bookmark.
    gfx_disabled_for_tab: bool,
    /// A VNC quality change refused by a full command channel; retried until delivered or the
    /// session ends (`_owed_quality_task`).
    owed_vnc_quality: Option<VncQuality>,
    resize: ResizeState,
    /// The desktop size the server last reported (`Connected`, `Resized`). Kept apart from
    /// `fb_size`, which a render can update from the framebuffer before `Resized` is handled, so
    /// `ResizeState::resized` sees the real old size.
    desktop_size: (u16, u16),
    pending_save: Option<(String, nekoterm_store::Destination, Zeroizing<String>)>,
    buttons_held: u8,
    /// Wheel fractions not yet worth a notch (WheelAccumulator).
    wheel: WheelAccumulator,
    /// The same for the horizontal wheel (`horizontal_as_vertical`).
    wheel_x: WheelAccumulator,
    last_fb_pos: Option<(u16, u16)>,
    /// Check that the host answers before the password question (`probe_reach`). Off in unit
    /// tests, whose servers do not exist.
    probe_before_prompt: bool,
    pressed_keys: HashMap<String, (u32, u16)>,
    /// Per held key: the Shift, Ctrl or Alt its press added on the server on its own account
    /// (`modifiers_added`); its release lets them go.
    borrowed_mods: HashMap<String, Vec<&'static str>>,
    /// Key releases the session refused, sent again at the next input (`OwedReleases`).
    owed_releases: OwedReleases,
    /// The loop that sends `owed_releases` again without waiting for more input (`OWED_RETRY`).
    owed_task: Option<Task<()>>,
    scroll_offset: (f32, f32),
    down_state: crate::session_down::Down<EditForm>,
    /// The user clicked Trust in the certificate Review: written by `start` only for a connection to
    /// the same host and port, within the reconnect wait (`rdp_pins::use_grant`).
    trust_grant: Option<crate::rdp_pins::TrustGrant>,
    /// What the pin store said about the certificate of the attempt that is running or ran
    /// last (CoreEvent::CertPin); None before it is known. Per attempt: start clears it.
    pin_status: Option<PinStatus>,
    /// The security the server chose for the attempt that is running or ran last (RDP, from
    /// `Connected`); None before it is known and for VNC. Per attempt: start clears it.
    security: Option<nekoterm_core::remote_desktop::NegotiatedSecurity>,
    pending_pw_prompt: Option<Option<String>>,
    restart_guard: crate::streams::restart::RestartGuard,
    _poll_task: Option<Task<()>>,
    _resize_task: Option<Task<()>>,
    /// Retries a `CancelResize` the full command channel refused, until it is given (or the
    /// session ends). A timer, not a frame: nothing is delivered from `render`.
    _owed_cancel_task: Option<Task<()>>,
    /// Retries a `SetVncQuality` the full command channel refused, until delivered or session end.
    _owed_quality_task: Option<Task<()>>,
    _dialog_focus_in: Option<Subscription>,
    _focus_in: Option<Subscription>,
    _focus_out: Option<Subscription>,
    /// The OS window whose focus and password-field subscriptions are currently registered.
    bound_window: Option<gpui::WindowId>,
    #[cfg(feature = "test-hooks")]
    rd_frame_logged: bool,
    #[cfg(feature = "test-hooks")]
    last_rd_btn_pos: Rc<Cell<Option<(i32, i32)>>>,
}

impl EventEmitter<RemoteDesktopViewEvent> for RemoteDesktopView {}

impl Focusable for RemoteDesktopView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        if self.edit_open()
            && let Some(h) = self
                .down_state
                .edit
                .as_ref()
                .and_then(|e| e.handles(cx).into_iter().next())
        {
            return h;
        }
        if let Phase::NeedPassword { field, .. } = &self.phase {
            return field.read(cx).focus_handle(cx);
        }
        self.focus.clone()
    }
}

struct ExtWait {
    manager: &'static str,
    _cancel: CancelOnDrop,
    _task: Task<()>,
}

impl Drop for RemoteDesktopView {
    fn drop(&mut self) {
        self.session = None;
        self.session_password = None;
        self.pending_save = None;
        self.plan.release_password();
    }
}

impl RemoteDesktopView {
    pub fn new(
        plan: RemoteDesktopPlan,
        settings: TermSettings,
        theme: Arc<Theme>,
        pane_size: Option<gpui::Size<Pixels>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let desktop_name = crate::ui::display::title_text(&plan.label, plan.protocol.label());
        let fb_size = (plan.width.max(1), plan.height.max(1));
        let toggles = plan.start_toggles;
        let vnc_quality = plan.vnc_quality;
        let mut view = Self {
            focus: cx.focus_handle(),
            dialog_focus: cx.focus_handle(),
            plan,
            theme,
            settings,
            pane_size,
            canvas_bounds: Rc::new(Cell::new(None)),
            fb_size,
            desktop_name,
            phase: Phase::Connecting,
            session: None,
            session_gen: 0,
            session_password: None,
            ext_wait: None,
            sent_from_manager: false,
            current_image: None,
            current_image_presented: false,
            retired_images: Vec::new(),
            fb_dirty: false,
            visible: true,
            hidden_dirty: false,
            fb_seq: 0,
            last_frame_notify: None,
            frame_pace_task: None,
            image_gen: 0,
            image_in_flight: false,
            image_task: None,
            remote_clipboard: None,
            last_synced_clip_hash: None,
            remote_image_offered: false,
            remote_image_pending: false,
            remote_image_saveable: None,
            last_synced_image_hash: None,
            clip_image_gen: 0,
            _clip_image_task: None,
            clip_send_gen: 0,
            _clip_send_task: None,
            audio_muted: false,
            owed_audio_muted: None,
            _owed_audio_mute_task: None,
            _audio_notice_task: None,
            #[cfg(test)]
            test_image_clip_result: None,
            vnc_paste_told: false,
            toggles,
            vnc_quality,
            gfx_disabled_for_tab: false,
            owed_vnc_quality: None,
            resize: ResizeState::new(),
            desktop_size: fb_size,
            pending_save: None,
            buttons_held: 0,
            wheel: WheelAccumulator::default(),
            wheel_x: WheelAccumulator::default(),
            last_fb_pos: None,
            probe_before_prompt: !cfg!(test),
            pressed_keys: HashMap::new(),
            borrowed_mods: HashMap::new(),
            owed_releases: OwedReleases::default(),
            owed_task: None,
            scroll_offset: (0.0, 0.0),
            down_state: crate::session_down::Down::new(),
            trust_grant: None,
            pin_status: None,
            security: None,
            pending_pw_prompt: None,
            restart_guard: crate::streams::restart::RestartGuard::default(),
            _poll_task: None,
            _resize_task: None,
            _owed_cancel_task: None,
            _owed_quality_task: None,
            _dialog_focus_in: None,
            _focus_in: None,
            _focus_out: None,
            bound_window: None,
            #[cfg(feature = "test-hooks")]
            rd_frame_logged: false,
            #[cfg(feature = "test-hooks")]
            last_rd_btn_pos: Rc::new(Cell::new(None)),
        };
        view.rebind_window_subs(window, cx);
        view.start_or_prompt_password(window, cx);
        view
    }

    fn subscribe_password_field(
        field: &Entity<TextField>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Subscription {
        cx.subscribe_in(
            field,
            window,
            |this, _f, ev: &FieldEvent, window, cx| match ev {
                FieldEvent::Submit => this.submit_password_prompt(window, cx),
                FieldEvent::Cancel => this.cancel_password_prompt(cx),
                FieldEvent::Changed => {}
            },
        )
    }

    fn cancel_password_prompt(&mut self, cx: &mut Context<Self>) {
        // The attempt ends here: what the user granted for it ends with it.
        self.trust_grant = None;
        self.phase = Phase::Down(Reason::Cancelled);
        cx.emit(RemoteDesktopViewEvent::WantsFocus);
        cx.notify();
    }

    /// Register window-bound focus and password-field subscriptions on `window` (and re-register
    /// if this pane moved to a different OS window).
    fn rebind_window_subs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.bound_window = Some(window.window_handle().window_id());
        let dialog = self.dialog_focus.clone();
        self._dialog_focus_in = Some(cx.on_focus_in(&dialog, window, |this, _w, _cx| {
            this.down_state
                .banner_shown_again(this.down(), Instant::now());
        }));
        let focus = self.focus.clone();
        self._focus_in = Some(cx.on_focus_in(&focus, window, |this, _w, cx| {
            this.on_pane_focus_in(cx);
        }));
        self._focus_out = Some(cx.on_focus_out(&focus, window, |this, _ev, _w, cx| {
            this.release_held_inputs();
            this.ensure_owed_pump(cx);
            cx.notify();
        }));
        if let Phase::NeedPassword { field, .. } = &self.phase {
            let field = field.clone();
            let sub = Self::subscribe_password_field(&field, window, cx);
            if let Phase::NeedPassword { _sub, .. } = &mut self.phase {
                *_sub = sub;
            }
        }
    }

    fn start_or_prompt_password(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // "Trust and reconnect" goes on with the attempt whose certificate was in question.
        let trusted = self
            .trust_grant
            .as_ref()
            .is_some_and(|g| g.host == self.plan.host && g.port == self.plan.port);
        self.start_attempt(trusted, window, cx);
    }

    /// `same_attempt`: this only repeats the last attempt with a certificate the user now trusts,
    /// so the password typed for it still serves.
    fn start_attempt(&mut self, same_attempt: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.plan.password.as_ref().is_some_and(|p| !p.is_live()) {
            self.plan.release_password();
            self.plan.password = None;
        }
        self.ext_wait = None;
        // The manager is asked for each attempt: a looked-up password serves one, and so does one
        // that was typed because a lookup failed.
        if self.plan.external.refs.get(Use::Password(0)).is_some() {
            self.plan.release_password();
            self.plan.password = None;
            if !same_attempt {
                self.session_password = None;
            }
        }
        if self.plan.password.is_none()
            && self.session_password.is_none()
            && self.look_up_password(window, cx)
        {
            return;
        }
        if self.plan.protocol == RemoteDesktopProtocol::Rdp
            && !self.plan.username.trim().is_empty()
            && self.plan.password.is_none()
            && self.session_password.is_none()
        {
            if self.probe_before_prompt {
                self.probe_then_prompt(cx);
            } else {
                self.open_password_prompt(None, window, cx);
            }
        } else {
            self.start(window, cx);
        }
    }

    /// Check that the host answers, then ask for the password; a host that does not answer shows
    /// its refusal without a typed password to lose (B1-9).
    fn probe_then_prompt(&mut self, cx: &mut Context<Self>) {
        self.restart_guard.new_attempt();
        self.release_held_inputs();
        self.clear_session();
        self.clear_clipboard_state();
        self.pending_pw_prompt = None;
        self.phase = Phase::Connecting;
        let (host, port) = (self.plan.host.clone(), self.plan.port);
        self._poll_task = Some(cx.spawn(async move |this, cx| {
            let answer = cx
                .background_executor()
                .spawn(async move { probe_reach(&host, port, REACH_PROBE_TIMEOUT) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if !matches!(this.phase, Phase::Connecting) {
                    return;
                }
                match answer {
                    Ok(()) => {
                        this.pending_pw_prompt = Some(None);
                        // Transition out of Phase::Connecting immediately so background tabs
                        // never remain stranded in Connecting before render() opens NeedPassword.
                        this.phase = Phase::Down(Reason::PasswordRejected);
                        cx.notify();
                    }
                    Err(why) => {
                        this.trust_grant = None;
                        this.down_state.attempt_ended(false, Instant::now());
                        this.phase = Phase::Down(why);
                        cx.notify();
                    }
                }
            });
        }));
        cx.notify();
    }

    /// The password is a reference: check that the host answers, ask the manager off the UI
    /// thread, then connect. False: nothing to look up.
    fn look_up_password(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(manager) = self
            .plan
            .external
            .refs
            .get(Use::Password(0))
            .map(|r| r.manager_label())
        else {
            return false;
        };
        let Some(attempt) = app::services(cx).and_then(|svc| {
            let external = &self.plan.external;
            Attempt::new(&svc, &external.refs, external.unattended, |_| {})
        }) else {
            return false;
        };
        self.restart_guard.new_attempt();
        self.release_held_inputs();
        self.clear_session();
        self._poll_task = None;
        self.clear_clipboard_state();
        self.pending_pw_prompt = None;
        self.down_state.reset_for(StartKind::RestartSame, None);
        self.phase = Phase::Connecting;
        let cancel = attempt.canceller();
        let probe = self
            .probe_before_prompt
            .then(|| (self.plan.host.clone(), self.plan.port));
        let started_in = window.window_handle();
        let task = cx.spawn(async move |this, cx| {
            let found = attempt
                .fetch_text_after(Use::Password(0), move || match probe {
                    Some((host, port)) => probe_reach(&host, port, REACH_PROBE_TIMEOUT),
                    None => Ok(()),
                })
                .await;
            app::in_window_now(
                &this,
                started_in,
                |v| v.bound_window,
                cx,
                |v, window, cx| {
                    v.ext_wait = None;
                    if !matches!(v.phase, Phase::Connecting) {
                        return;
                    }
                    match found {
                        Ok(Some(Ok(password))) => {
                            v.plan.password = Some(password);
                            v.start(window, cx);
                        }
                        Ok(Some(Err(why))) => {
                            if v.plan.external.unattended {
                                cx.emit(RemoteDesktopViewEvent::Notice(why.clone()));
                                v.trust_grant = None;
                                v.phase = Phase::Down(Reason::Other(why));
                                cx.notify();
                            } else {
                                v.open_password_prompt(Some(why), window, cx);
                            }
                        }
                        Ok(None) => v.start(window, cx),
                        Err(why) => {
                            v.trust_grant = None;
                            v.down_state.attempt_ended(false, Instant::now());
                            v.phase = Phase::Down(why);
                            cx.notify();
                        }
                    }
                },
            );
        });
        self.ext_wait = Some(ExtWait {
            manager,
            _cancel: cancel,
            _task: task,
        });
        cx.notify();
        true
    }

    fn cancel_lookup(&mut self, cx: &mut Context<Self>) {
        if self.ext_wait.take().is_some() {
            self.trust_grant = None;
            self.phase = Phase::Down(Reason::Cancelled);
            cx.emit(RemoteDesktopViewEvent::WantsFocus);
            cx.notify();
        }
    }

    /// The server refused the login of this attempt: say so of the manager if it was its password.
    fn looked_up_refused(&mut self, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.sent_from_manager)
            && let Some(r) = self.plan.external.refs.get(Use::Password(0))
        {
            cx.emit(RemoteDesktopViewEvent::Notice(refused_text(
                r.manager_label(),
            )));
            self.plan.release_password();
            self.plan.password = None;
        }
    }

    fn can_save_password(&self) -> bool {
        self.plan.bookmark_id.is_some()
            && !self.plan.private
            && !self.down_state.edited()
            && self.plan.external.refs.is_empty()
    }

    fn destination_for_plan(&self) -> nekoterm_store::Destination {
        match self.plan.protocol {
            RemoteDesktopProtocol::Rdp => nekoterm_store::Destination::new_rdp(
                &self.plan.host,
                self.plan.port,
                self.plan.domain.as_deref(),
                &self.plan.username,
            ),
            RemoteDesktopProtocol::Vnc => nekoterm_store::Destination::new_for_kind(
                self.plan.kind_label(),
                &self.plan.host,
                self.plan.port,
                &self.plan.username,
            ),
        }
    }

    pub fn bookmark_id(&self) -> Option<&str> {
        crate::session_down::bookmark_if_unedited(
            self.down_state.edited(),
            self.plan.bookmark_id.as_deref(),
        )
    }

    pub fn title(&self) -> String {
        crate::ui::display::title_text(&self.desktop_name, self.plan.protocol.label())
    }

    pub fn protocol_label(&self) -> &'static str {
        self.plan.protocol.label()
    }

    pub fn current_label(&self) -> String {
        self.plan.host.clone()
    }

    pub fn is_edited(&self) -> bool {
        self.down_state.edited()
    }

    pub fn is_live(&self) -> bool {
        matches!(self.phase, Phase::Connecting | Phase::Connected)
    }

    pub fn is_connected(&self) -> bool {
        matches!(self.phase, Phase::Connected)
    }

    pub fn is_ended(&self) -> bool {
        matches!(self.phase, Phase::Down(_))
    }

    pub fn has_prompt(&self) -> bool {
        self.window_open()
            || matches!(self.phase, Phase::NeedPassword { .. })
            || self.pending_pw_prompt.is_some()
    }

    pub fn handles(&self, cx: &App) -> Vec<FocusHandle> {
        let mut out = vec![self.focus.clone()];
        if let Phase::NeedPassword { field, .. } = &self.phase {
            out.push(field.read(cx).focus_handle(cx));
        }
        if self.edit_open()
            && let Some(e) = &self.down_state.edit
        {
            out.extend(e.handles(cx));
        }
        out
    }

    /// Effective RDP clipboard mode (Private tabs are clamped to Manual max).
    fn effective_clipboard_mode(&self) -> RdpClipboardMode {
        if self.plan.protocol != RemoteDesktopProtocol::Rdp {
            return RdpClipboardMode::Off;
        }
        if self.plan.private && self.plan.clipboard_mode == RdpClipboardMode::Bidirectional {
            RdpClipboardMode::Manual
        } else {
            self.plan.clipboard_mode
        }
    }

    /// Effective RDP clipboard image sharing: requires RDP, bookmark opt-in, and clipboard not Off.
    /// Private tabs clamp `effective_clipboard_mode()` to Manual, keeping image sync manual-only.
    fn effective_clipboard_images(&self) -> bool {
        self.plan.protocol == RemoteDesktopProtocol::Rdp
            && self.plan.clipboard_images
            && self.effective_clipboard_mode() != RdpClipboardMode::Off
    }

    fn clear_session(&mut self) {
        self.session = None;
        self.session_gen = self.session_gen.wrapping_add(1);
    }

    fn clear_clipboard_state(&mut self) {
        self.remote_clipboard = None;
        self.last_synced_clip_hash = None;
        self.remote_image_offered = false;
        self.remote_image_pending = false;
        self.remote_image_saveable = None;
        self.last_synced_image_hash = None;
        self.clip_image_gen = self.clip_image_gen.wrapping_add(1);
        self._clip_image_task = None;
        self.clip_send_gen = self.clip_send_gen.wrapping_add(1);
        self._clip_send_task = None;
        self.vnc_paste_told = false;
    }

    fn clear_audio_session_tasks(&mut self) {
        self.owed_audio_muted = None;
        self._owed_audio_mute_task = None;
        self._audio_notice_task = None;
    }

    fn reset_resize_state(&mut self) {
        self._resize_task = None;
        self._owed_cancel_task = None;
        self.resize.reset();
    }

    /// Resizing is on now: connected, Auto-resize on and not view-only.
    fn resize_allowed(&self) -> bool {
        self.toggles.auto_resize && !self.toggles.view_only && self.is_connected()
    }

    fn on_pane_focus_in(&mut self, cx: &mut Context<Self>) {
        if self.plan.protocol == RemoteDesktopProtocol::Rdp
            && self.effective_clipboard_mode() == RdpClipboardMode::Bidirectional
            && !self.plan.private
            && !self.toggles.view_only
            && self.is_connected()
        {
            self.send_os_clipboard_to_remote(cx, false);
        }
    }

    /// True when the text went to a VNC server and holds characters Latin-1 cannot carry.
    fn send_os_clipboard_to_remote(&mut self, cx: &mut Context<Self>, force: bool) -> bool {
        if !self.is_connected() || self.toggles.view_only {
            return false;
        }
        if self.plan.protocol == RemoteDesktopProtocol::Rdp
            && self.effective_clipboard_mode() == RdpClipboardMode::Off
        {
            return false;
        }
        let Some(item) = cx.read_from_clipboard() else {
            return false;
        };
        if self.effective_clipboard_images()
            && let Some(raw_hash) = crate::image_clipboard::gpui_clipboard_image_raw_hash(&item)
        {
            if !force && self.last_synced_image_hash == Some(raw_hash) {
                return false;
            }
            self.last_synced_image_hash = Some(raw_hash);
            self.remote_image_offered = false;
            self.remote_image_pending = false;
            self.clip_send_gen = self.clip_send_gen.wrapping_add(1);
            let send_gen = self.clip_send_gen;
            let session_gen = self.session_gen;
            cx.notify();
            self._clip_send_task = Some(cx.spawn(async move |this, cx| {
                let encoded = cx
                    .background_executor()
                    .spawn(async move {
                        crate::image_clipboard::read_gpui_clipboard_image_as_png(&item)
                    })
                    .await;
                let Some(png) = encoded else {
                    return;
                };
                let _ = this.update(cx, |view, cx| {
                    if view.clip_send_gen != send_gen
                        || view.session_gen != session_gen
                        || !view.is_connected()
                        || view.toggles.view_only
                        || !view.effective_clipboard_images()
                    {
                        return;
                    }
                    if let Some(sess) = &view.session {
                        view.remote_image_offered = false;
                        view.remote_image_pending = false;
                        sess.try_send(RemoteDesktopCommand::ClientClipboardImage(png));
                        cx.notify();
                    }
                });
            }));
            return false;
        }
        let Some(text) = item.text().filter(|t| !t.is_empty()) else {
            return false;
        };
        let hash = clip_sha256(&text);
        if !force && self.last_synced_clip_hash == Some(hash) {
            return false;
        }
        self.last_synced_clip_hash = Some(hash);
        let lossy = self.plan.protocol == RemoteDesktopProtocol::Vnc && vnc_clipboard_lossy(&text);
        if let Some(sess) = &self.session {
            if self.plan.protocol == RemoteDesktopProtocol::Rdp {
                self.remote_image_offered = false;
                self.remote_image_pending = false;
                self.clip_send_gen = self.clip_send_gen.wrapping_add(1);
                self._clip_send_task = None;
                cx.notify();
            }
            sess.try_send(RemoteDesktopCommand::ClientClipboard(text));
        }
        lossy
    }

    fn viewport_pixels(&self) -> Option<(f32, f32)> {
        if let Some(b) = self.canvas_bounds.get() {
            return Some((f32::from(b.size.width), f32::from(b.size.height)));
        }
        self.pane_size.map(|s| {
            (
                f32::from(s.width),
                (f32::from(s.height) - BAR_HEIGHT).max(0.0),
            )
        })
    }

    fn schedule_dynamic_resize(&mut self, vw: f32, vh: f32, cx: &mut Context<Self>) {
        // Called when the size, the support or the toggles change (never from `render`).
        let allowed = self.resize_allowed();
        let Some((w, h)) = self
            .resize
            .want(aligned_resize_target(vw, vh), self.fb_size, allowed)
        else {
            if !matches!(self.resize.phase(), ResizePhase::Scheduled { .. }) {
                self._resize_task = None;
            }
            return;
        };
        // Replacing the task drops (cancels) an earlier debounce.
        self._resize_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(250))
                .await;
            let _ = this.update(cx, |view, cx| {
                // A cancel still owed goes before any new request.
                view.deliver_owed_cancel();
                if view.resize.cancel_owed() {
                    // Never let RequestResize overtake an undelivered CancelResize; defer and
                    // re-arm the debounce once the channel has room.
                    view.resize.defer_scheduled();
                    if let Some((vw, vh)) = view.viewport_pixels() {
                        view.schedule_dynamic_resize(vw, vh, cx);
                    }
                    return;
                }
                if !view.resize_allowed() {
                    return;
                }
                let Some(id) = view.resize.fire((w, h), view.fb_size) else {
                    return;
                };
                let given = view.session.as_ref().is_some_and(|sess| {
                    sess.try_send(RemoteDesktopCommand::RequestResize {
                        width: w,
                        height: h,
                        id,
                    })
                });
                if !given {
                    // The session never saw it, so no outcome will come: end the request here.
                    view.resize.outcome(ResizeOutcome {
                        id,
                        asked: (w, h),
                        result: ResizeResult::Cancelled,
                    });
                    // Nothing else would ask again (a frame used to): ask once more after the
                    // debounce, so a full channel cannot leave the desktop at the wrong size.
                    if let Some((vw, vh)) = view.viewport_pixels() {
                        view.schedule_dynamic_resize(vw, vh, cx);
                    }
                }
            });
        }));
    }

    pub fn set_pane_size(&mut self, size: gpui::Size<Pixels>, cx: &mut Context<Self>) {
        self.pane_size = Some(size);
        // The layout changed the pane: the resize wish is worked out here, not on a frame.
        if let Some((vw, vh)) = self.viewport_pixels() {
            self.schedule_dynamic_resize(vw, vh, cx);
        }
    }

    pub fn apply(&mut self, settings: &TermSettings, theme: Arc<Theme>, cx: &mut Context<Self>) {
        self.settings = settings.clone();
        self.theme = theme;
        cx.notify();
    }

    /// Update whether this remote desktop pane is currently visible on screen. Hidden panes
    /// cancel in-flight builds and suppress frame notifications until shown again.
    pub fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.visible == visible {
            return;
        }
        self.visible = visible;
        if !visible {
            self.frame_pace_task = None;
            if self.image_in_flight {
                self.image_gen = self.image_gen.wrapping_add(1);
                self.image_in_flight = false;
                self.image_task = None;
                self.hidden_dirty = true;
            }
            if self.fb_dirty {
                self.hidden_dirty = true;
                self.fb_dirty = false;
            }
            return;
        }
        if self.hidden_dirty {
            self.hidden_dirty = false;
            self.fb_dirty = true;
            self.fb_seq = self.fb_seq.wrapping_add(1);
            self.last_frame_notify = None;
            let started = self.maybe_start_or_pace_build(cx);
            if !started || !self.retired_images.is_empty() {
                cx.notify();
            }
        }
    }

    fn cancel_inflight_image_build(&mut self) {
        self.image_gen = self.image_gen.wrapping_add(1);
        self.image_in_flight = false;
        self.image_task = None;
        self.frame_pace_task = None;
    }

    fn cancel_image_pipeline(&mut self) {
        self.cancel_inflight_image_build();
        self.last_frame_notify = None;
        self.hidden_dirty = false;
        self.fb_dirty = false;
    }

    fn retire_current_image(&mut self, window: Option<&mut Window>) {
        let presented = std::mem::replace(&mut self.current_image_presented, false);
        if let Some(old) = self.current_image.take()
            && presented
        {
            if let Some(w) = window {
                let _ = w.drop_image(old);
            } else {
                self.retired_images.push(old);
            }
        }
    }

    /// Release GPU texture handles cleanly when closing or detaching this pane.
    pub fn teardown(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        self.release_held_inputs();
        self.clear_session();
        self.ext_wait = None;
        self._poll_task = None;
        self.owed_vnc_quality = None;
        self._owed_quality_task = None;
        self.clear_audio_session_tasks();
        self.reset_resize_state();
        self.cancel_image_pipeline();
        self.buttons_held = 0;
        self.pressed_keys.clear();
        self.borrowed_mods.clear();
        self.last_fb_pos = None;
        self.clear_clipboard_state();
        self.pending_save = None;
        self.pending_pw_prompt = None;
        self.trust_grant = None;
        self.session_password = None;
        self.plan.release_password();
        self.plan.password = None;
        if let Some(w) = window {
            self.retire_current_image(Some(w));
            self.drain_retired_images(w);
        } else {
            self.retire_current_image(None);
        }
        cx.notify();
    }

    fn drain_retired_images(&mut self, window: &mut Window) {
        for img in self.retired_images.drain(..) {
            let _ = window.drop_image(img);
        }
    }

    /// Clear decrypted secrets when the vault locks.
    pub fn clear_secrets(&mut self, cx: &mut Context<Self>) {
        self.session_password = None;
        self.pending_save = None;
        self.trust_grant = None;
        self.clear_clipboard_state();
        self.plan.release_password();
        self.plan.password = None;
        if let Phase::NeedPassword {
            field,
            save_checked,
            ..
        } = &mut self.phase
        {
            *save_checked = false;
            field.update(cx, |f, cx| f.clear(cx));
        }
        cx.notify();
    }

    pub fn reconnect_question_open(&mut self, cx: &mut Context<Self>) {
        self.down_state.asked = None;
        self.trust_grant = None;
        cx.notify();
    }

    /// The Reconnect action asked for a new session in place of this live one (the user confirmed).
    /// Only that request, made against this very attempt, may restart a session that is still alive.
    pub fn mark_reconnect(&mut self) {
        self.restart_guard.request();
    }

    fn credential_source(&self) -> CredentialSource {
        CredentialSource::of(
            self.session_password.is_some(),
            self.plan.password.is_some(),
        )
    }

    fn restart_allowed(&self) -> bool {
        self.restart_guard.allows(self.down())
    }

    pub fn restart(
        &mut self,
        mut plan: RemoteDesktopPlan,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.restart_allowed() {
            plan.release_password();
            return;
        }
        if self.gfx_disabled_for_tab {
            if plan.protocol != self.plan.protocol
                || plan.host != self.plan.host
                || plan.port != self.plan.port
                || !plan.gfx
            {
                self.gfx_disabled_for_tab = false;
            } else {
                plan.gfx = false;
            }
        }
        let target_changed = rdp_target_changed(&self.plan, self.down_state.edited(), &plan);
        if !typed_password_survives(&self.plan, &plan) {
            self.session_password = None;
        }
        self.plan.release_password();
        self.plan = plan;
        self.down_state
            .reset_for(StartKind::Reconnect { target_changed }, None);
        self.pending_save = None;
        self.clear_clipboard_state();
        self.reset_resize_state();
        self.start_or_prompt_password(window, cx);
    }

    pub fn restart_same(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.restart_allowed() {
            return;
        }
        self.down_state.reset_for(StartKind::RestartSame, None);
        self.start_or_prompt_password(window, cx);
    }

    fn open_password_prompt(
        &mut self,
        error: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.restart_guard.new_attempt();
        self.release_held_inputs();
        self.clear_session();
        self._poll_task = None;
        self.owed_vnc_quality = None;
        self._owed_quality_task = None;
        self.clear_audio_session_tasks();
        self.reset_resize_state();
        self.clear_clipboard_state();
        self.pending_pw_prompt = None;
        self.pending_save = None;
        self.down_state.reset_for(StartKind::RestartSame, None);
        self.buttons_held = 0;
        self.pressed_keys.clear();
        self.borrowed_mods.clear();
        self.last_fb_pos = None;
        self.cancel_image_pipeline();
        self.retire_current_image(Some(window));
        self.drain_retired_images(window);
        let p = palette::current(cx);
        let field = cx.new(|cx| {
            let mut f = TextField::new("rd-password-prompt", cx)
                .masked()
                .placeholder("Password");
            f.set_palette(p);
            f
        });
        let sub = Self::subscribe_password_field(&field, window, cx);
        self.phase = Phase::NeedPassword {
            field,
            save_checked: false,
            error,
            _sub: sub,
        };
        cx.emit(RemoteDesktopViewEvent::WantsFocus);
        cx.notify();
    }

    fn submit_password_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (pw, save_checked) = match &self.phase {
            Phase::NeedPassword {
                field,
                save_checked,
                ..
            } => (
                Zeroizing::new(field.read(cx).text().to_string()),
                *save_checked,
            ),
            _ => return,
        };
        self.pending_save = None;
        if save_checked
            && self.can_save_password()
            && let Some(id) = self.plan.bookmark_id.clone()
            && !pw.is_empty()
        {
            let dest = self.destination_for_plan();
            self.pending_save = Some((id, dest, pw.clone()));
        }
        self.session_password = Some(pw);
        self.start(window, cx);
    }

    /// The pin store for this connection: only an RDP connection that accepts self-signed
    /// certificates pins (a certificate the system trusts needs no pin).
    fn cert_pins(&self, cx: &App) -> Option<Arc<dyn CertPins>> {
        if !self.plan.tls_accept_self_signed {
            return None;
        }
        let svc = app::services(cx)?;
        Some(Arc::new(crate::rdp_pins::SnapshotPins::load(
            svc.store(),
            &self.plan.host,
            self.plan.port,
        )))
    }

    /// The user trusts the certificate the server showed instead of the pinned one. Nothing is
    /// written here: the grant (host, port, the pin the review showed, the new one) is kept, and
    /// `start` writes it as a compare and set only if the connection it starts is to that same
    /// host and port. A reconnect that goes elsewhere (the bookmark was edited) or never starts
    /// (the unlock was cancelled) leaves the stored pin, and so the banner, as they were. Only
    /// the banner button does this (no key, and not Enter).
    fn trust_new_certificate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Phase::Down(Reason::RdpCertChanged { old, new }) = &self.phase else {
            return;
        };
        let (old, new) = (old.clone(), new.clone());
        if !self.review_open() {
            return;
        }
        // A retry that is backing off would leave a grant with nothing connecting: the
        // review stays open and says when it can go ahead.
        if let Some(s) = self.wait_seconds().filter(|_| !self.may_retry()) {
            cx.emit(RemoteDesktopViewEvent::Notice(format!(
                "Wait {s} s, then trust the certificate again."
            )));
            return;
        }
        self.trust_grant = Some(crate::rdp_pins::TrustGrant {
            host: self.plan.host.clone(),
            port: self.plan.port,
            old,
            new,
        });
        self.down_state.review_open = false;
        self.ask_reconnect(window, cx);
    }

    /// Write the grant the user gave (if any) for the connection about to start. False: do not
    /// connect (the review is open again, or the pin could not be saved).
    fn apply_trust_grant(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(grant) = self.trust_grant.take() else {
            return true;
        };
        if !self.plan.tls_accept_self_signed {
            return true;
        }
        let Some(svc) = app::services(cx) else {
            return true;
        };
        match crate::rdp_pins::use_grant(svc.store(), Some(&grant), &self.plan.host, self.plan.port)
        {
            crate::rdp_pins::GrantUse::Unused
            | crate::rdp_pins::GrantUse::Applied(
                crate::rdp_pins::Replaced::Done
                | crate::rdp_pins::Replaced::Already
                | crate::rdp_pins::Replaced::Changed(None),
            ) => true,
            crate::rdp_pins::GrantUse::Applied(crate::rdp_pins::Replaced::Changed(Some(cur))) => {
                // Another tab changed the pin after this review opened: show the stored one.
                self.phase = Phase::Down(Reason::RdpCertChanged {
                    old: cur,
                    new: grant.new,
                });
                self.down_state.review_open = true;
                cx.emit(RemoteDesktopViewEvent::Notice(
                    "The pinned certificate changed since this review opened. Review it again."
                        .into(),
                ));
                cx.emit(RemoteDesktopViewEvent::WantsFocus);
                cx.notify();
                false
            }
            crate::rdp_pins::GrantUse::Failed(e) => {
                // Nothing was trusted: the banner and the Review stay reachable and say what is
                // stored.
                self.phase = Phase::Down(Reason::RdpCertChanged {
                    old: grant.old,
                    new: grant.new,
                });
                cx.emit(RemoteDesktopViewEvent::Notice(format!(
                    "Could not save the certificate pin: {e}"
                )));
                cx.notify();
                false
            }
        }
    }

    fn start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.apply_trust_grant(cx) {
            return;
        }
        self.restart_guard.new_attempt();
        self.pin_status = None;
        self.security = None;
        self.release_held_inputs();
        self.clear_session();
        self._poll_task = None;
        self.owed_vnc_quality = None;
        self._owed_quality_task = None;
        self.clear_audio_session_tasks();
        self.reset_resize_state();
        self.clear_clipboard_state();
        self.pending_pw_prompt = None;
        self.down_state.reset_for(StartKind::RestartSame, None);
        self.buttons_held = 0;
        self.pressed_keys.clear();
        self.borrowed_mods.clear();
        self.wheel.reset();
        self.wheel_x.reset();
        self.last_fb_pos = None;
        self.cancel_image_pipeline();
        self.retire_current_image(Some(window));
        self.drain_retired_images(window);

        if self.plan.password.as_ref().is_some_and(|p| !p.is_live()) {
            self.plan.release_password();
            self.plan.password = None;
        }

        self.sent_from_manager = self.session_password.is_none()
            && self.plan.password.is_some()
            && self.plan.external.refs.get(Use::Password(0)).is_some();
        let password = self.session_password.clone().or_else(|| {
            self.plan
                .password
                .as_ref()
                .and_then(|l| l.with(|s| Zeroizing::new(s.as_str().to_string())))
        });

        let want_audio = self.plan.protocol == RemoteDesktopProtocol::Rdp && self.plan.play_sound;
        let (audio_sink, audio_unavail_rx): (
            Option<Arc<dyn nekoterm_core::remote_desktop::AudioSink>>,
            Option<futures::channel::oneshot::Receiver<String>>,
        ) = if want_audio {
            #[cfg(test)]
            {
                (Some(crate::audio::open_noop_sink()), None)
            }
            #[cfg(not(test))]
            {
                let (tx, rx) = futures::channel::oneshot::channel::<String>();
                let sink = crate::audio::open_sink(move |reason| {
                    let _ = tx.send(reason);
                });
                (Some(sink), Some(rx))
            }
        } else {
            (None, None)
        };

        let cfg = RemoteDesktopConfig {
            protocol: self.plan.protocol,
            host: self.plan.host.clone(),
            port: self.plan.port,
            username: (!self.plan.username.trim().is_empty()).then(|| self.plan.username.clone()),
            domain: self.plan.domain.clone(),
            password,
            width: self.plan.width,
            height: self.plan.height,
            view_only: self.toggles.view_only,
            connect_timeout: Duration::from_secs(15),
            tls_accept_self_signed: self.plan.tls_accept_self_signed,
            cert_verifier: None,
            cert_pins: self.cert_pins(cx),
            security_mode: self.plan.security_mode,
            clipboard_mode: self.effective_clipboard_mode(),
            gfx: self.plan.gfx,
            audio: audio_sink,
            clipboard_images: self.effective_clipboard_images(),
            vnc_quality: self.vnc_quality,
        };

        let (session, mut ev_rx) = match RemoteDesktopSession::connect(cfg) {
            Ok(pair) => pair,
            Err(e) => {
                self.pending_save = None;
                self.phase = Phase::Down(reason_from_message(self.plan.protocol, &e.to_string()));
                cx.notify();
                return;
            }
        };

        self.session = Some(session);
        self.session_gen = self.session_gen.wrapping_add(1);
        if want_audio && self.audio_muted {
            self.send_or_owe_audio_mute(true, cx);
        }
        if let Some(rx) = audio_unavail_rx {
            self._audio_notice_task = Some(cx.spawn(async move |this, cx| {
                if let Ok(reason) = rx.await {
                    let _ = this.update(cx, |_, cx| {
                        cx.emit(RemoteDesktopViewEvent::Notice(format!(
                            "Remote audio unavailable: {reason}"
                        )));
                    });
                }
            }));
        }
        #[cfg(feature = "test-hooks")]
        {
            self.rd_frame_logged = false;
        }
        self.owed_releases.clear();
        self.owed_task = None;
        self.phase = Phase::Connecting;
        for note in self.plan.notices.drain(..) {
            cx.emit(RemoteDesktopViewEvent::Notice(note));
        }
        cx.notify();

        self._poll_task = Some(cx.spawn(async move |this, cx| {
            let mut pending: Option<CoreEvent> = None;
            loop {
                let first = match pending.take() {
                    Some(ev) => ev,
                    None => match ev_rx.recv().await {
                        Some(ev) => ev,
                        None => break,
                    },
                };
                let (ev, next_pending) = coalesce_frame_event(first, || ev_rx.try_recv().ok());
                pending = next_pending;
                let keep_going = this.update(cx, |view, cx| view.handle_core_event(ev, cx).0);
                if keep_going.is_err() || matches!(keep_going, Ok(false)) {
                    break;
                }
            }
        }));
    }

    /// Process a core session event without allocating GPU images outside `render()`.
    /// Returns `(keep_going, need_password_prompt)`.
    fn handle_core_event(&mut self, ev: CoreEvent, cx: &mut Context<Self>) -> (bool, bool) {
        match ev {
            CoreEvent::Connected {
                desktop_name,
                width,
                height,
                security,
            } => {
                self.down_state.forgive();
                self.security = security;
                if let Some(sec) = security
                    && self.plan.protocol == RemoteDesktopProtocol::Rdp
                    && !self.plan.private
                    && let Some(id) = self.plan.bookmark_id.clone()
                {
                    // What the server chose is remembered per bookmark and host; a drop from NLA
                    // to plain TLS is announced once. A store that cannot be written says nothing
                    // (this is a hint, not a gate).
                    let (host, port) = (self.plan.host.clone(), self.plan.port);
                    app::with_store(
                        cx,
                        move |svc| {
                            crate::rdp_security::observe_in_store(
                                svc.store(),
                                &id,
                                &host,
                                port,
                                sec,
                            )
                            .map(|seen| security_notice(seen, &host, port))
                        },
                        |_, res, cx| match res {
                            Some(Ok(Some(text))) => cx.emit(RemoteDesktopViewEvent::Notice(text)),
                            Some(Err(e)) => {
                                eprintln!("nekoterm: the RDP security was not recorded: {e}")
                            }
                            _ => {}
                        },
                    );
                }
                self.cancel_inflight_image_build();
                self.last_frame_notify = None;
                if !self.current_image_presented {
                    self.current_image = None;
                }
                self.fb_size = (width.max(1), height.max(1));
                self.desktop_size = self.fb_size;
                if !desktop_name.is_empty() {
                    self.desktop_name =
                        crate::ui::display::title_text(&desktop_name, self.plan.protocol.label());
                }
                self.phase = Phase::Connected;
                if self.plan.protocol == RemoteDesktopProtocol::Rdp
                    && self.plan.play_sound
                    && self.audio_muted
                {
                    self.send_or_owe_audio_mute(true, cx);
                }
                #[cfg(feature = "test-hooks")]
                {
                    self.rd_frame_logged = false;
                    eprintln!("E2E_EVENT rd_connected={}", self.plan.protocol.label());
                }
                if !self.plan.external.refs.is_empty() {
                    // Logged in: the looked-up password is not kept.
                    self.plan.release_password();
                    self.plan.password = None;
                }
                self.fb_seq = self.fb_seq.wrapping_add(1);
                if self.visible {
                    self.fb_dirty = true;
                    self.maybe_start_or_pace_build(cx);
                } else {
                    self.hidden_dirty = true;
                }
                if let Some((id, dest, pw)) = self.pending_save.take()
                    && self.can_save_password()
                    && !pw.is_empty()
                {
                    let secret = SecretString::new(pw.as_str());
                    app::with_store(
                        cx,
                        move |svc| -> Result<(), String> {
                            let ss = svc
                                .secret_store()
                                .map_err(|e| app::describe_store_error_for(svc, &e))?;
                            svc.store()
                                .save_secret(&*ss, &SecretKey::password(&id), &secret, Some(&dest))
                                .map_err(|e| app::describe_store_error_for(svc, &e))
                        },
                        |_, res, cx| {
                            if let Some(Err(msg)) = res {
                                cx.emit(RemoteDesktopViewEvent::Notice(format!(
                                    "Could not save password: {msg}"
                                )));
                            }
                        },
                    );
                }
                cx.emit(RemoteDesktopViewEvent::Established);
                cx.emit(RemoteDesktopViewEvent::TitleChanged);
                cx.notify();
                (true, false)
            }
            CoreEvent::FrameUpdated { .. } => {
                #[cfg(feature = "test-hooks")]
                if !self.rd_frame_logged {
                    self.rd_frame_logged = true;
                    eprintln!("E2E_EVENT rd_frame=1");
                }
                self.schedule_or_notify_frame(cx);
                (true, false)
            }
            CoreEvent::Resized { width, height } => {
                #[cfg(feature = "test-hooks")]
                eprintln!("E2E_EVENT rd_resized={width}x{height}");
                self.cancel_inflight_image_build();
                self.last_frame_notify = None;
                if !self.current_image_presented {
                    self.current_image = None;
                }
                self.fb_size = (width.max(1), height.max(1));
                self.fb_seq = self.fb_seq.wrapping_add(1);
                if self.visible {
                    self.fb_dirty = true;
                    self.maybe_start_or_pace_build(cx);
                } else {
                    self.hidden_dirty = true;
                }
                // The session goes on: let go of held keys and buttons on the server too, or a
                // Shift held across the resize stays down there.
                self.release_held_inputs();
                self.ensure_owed_pump(cx);
                self.last_fb_pos = None;
                self.scroll_offset = (0.0, 0.0);
                // An answer to our request, or a resize the server started (`ResizeState`).
                let old = std::mem::replace(&mut self.desktop_size, self.fb_size);
                self.resize.resized(old, self.desktop_size);
                // The server's own resize may leave the pane wanting another size.
                if let Some((vw, vh)) = self.viewport_pixels() {
                    self.schedule_dynamic_resize(vw, vh, cx);
                }
                cx.notify();
                (true, false)
            }
            CoreEvent::DynamicResizeSupported(supported) => {
                self.resize.set_supported(supported);
                if supported && let Some((vw, vh)) = self.viewport_pixels() {
                    self.schedule_dynamic_resize(vw, vh, cx);
                }
                cx.notify();
                (true, false)
            }
            CoreEvent::ResizeOutcome(o) => {
                self.resize.outcome(o);
                cx.notify();
                (true, false)
            }
            CoreEvent::Bell => {
                cx.emit(RemoteDesktopViewEvent::Bell);
                (true, false)
            }
            CoreEvent::UnicodeInputUnavailable => {
                // Pasting is only an answer when the clipboard is shared in this session.
                let clipboard_on = self.effective_clipboard_mode() != RdpClipboardMode::Off;
                cx.emit(RemoteDesktopViewEvent::Notice(
                    unicode_input_unavailable_notice(clipboard_on).into(),
                ));
                (true, false)
            }
            CoreEvent::CertPin(status) => {
                if let Some(text) = pin_notice(&status) {
                    cx.emit(RemoteDesktopViewEvent::Notice(text));
                }
                self.pin_status = Some(status);
                cx.notify();
                (true, false)
            }
            CoreEvent::ServerClipboard(text) => {
                if self.plan.protocol == RemoteDesktopProtocol::Rdp
                    && self.effective_clipboard_mode() == RdpClipboardMode::Off
                {
                    return (true, false);
                }
                let was_image_pending = std::mem::replace(&mut self.remote_image_pending, false);
                let clean = nekoterm_core::remote_desktop::sanitize_clipboard(&text);
                if !clean.is_empty() {
                    let hash = clip_sha256(&clean);
                    self.remote_clipboard = Some(clean.clone());
                    if self.plan.protocol == RemoteDesktopProtocol::Rdp
                        && self.effective_clipboard_mode() == RdpClipboardMode::Bidirectional
                        && !self.plan.private
                        && self.last_synced_clip_hash != Some(hash)
                    {
                        self.last_synced_clip_hash = Some(hash);
                        cx.write_to_clipboard(ClipboardItem::new_string(clean));
                    }
                    cx.notify();
                } else if was_image_pending {
                    cx.notify();
                }
                (true, false)
            }
            CoreEvent::GraphicsUnsupported { codec } => {
                self.clear_session();
                self.pending_save = None;
                self.owed_vnc_quality = None;
                self._owed_quality_task = None;
                self.clear_audio_session_tasks();
                self.reset_resize_state();
                self.clear_clipboard_state();
                self.cancel_image_pipeline();
                self.buttons_held = 0;
                self.pressed_keys.clear();
                self.borrowed_mods.clear();
                self.wheel.reset();
                self.wheel_x.reset();
                self.last_fb_pos = None;
                self.retire_current_image(None);
                self.phase = Phase::Down(Reason::RdpGraphicsUnsupported { codec });
                cx.notify();
                (false, false)
            }
            CoreEvent::ServerClipboardImageOffered => {
                if self.effective_clipboard_images() {
                    self.remote_image_offered = true;
                    self.remote_image_pending = false;
                    self.remote_image_saveable = None;
                    cx.notify();
                }
                (true, false)
            }
            CoreEvent::ServerClipboardImageCleared => {
                self.remote_image_offered = false;
                self.remote_image_pending = false;
                cx.notify();
                (true, false)
            }
            CoreEvent::ServerClipboardImage(png) => {
                self.on_server_clipboard_image(png, cx);
                (true, false)
            }
            CoreEvent::ServerClipboardImageFailed => {
                self.remote_image_pending = false;
                cx.emit(RemoteDesktopViewEvent::Notice(
                    "Could not copy remote image.".into(),
                ));
                cx.notify();
                (true, false)
            }
            CoreEvent::FolderActivity { .. } | CoreEvent::FolderSharingStopped => (true, false),
            CoreEvent::Disconnected(reason) => {
                let was_connected = self.is_connected();
                self.clear_session();
                self.pending_save = None;
                self.owed_vnc_quality = None;
                self._owed_quality_task = None;
                self.clear_audio_session_tasks();
                self.reset_resize_state();
                self.clear_clipboard_state();
                self.cancel_image_pipeline();
                self.buttons_held = 0;
                self.pressed_keys.clear();
                self.borrowed_mods.clear();
                self.wheel.reset();
                self.wheel_x.reset();
                self.last_fb_pos = None;
                self.retire_current_image(None);
                let mut need_pw_prompt = false;
                match reason {
                    DisconnectReason::AuthRequired if self.session_password.is_none() => {
                        need_pw_prompt = true;
                        self.pending_pw_prompt = Some(None);
                        // Transition out of Phase::Connecting immediately so background tabs
                        // never remain stranded in Connecting before render() opens NeedPassword.
                        self.phase = Phase::Down(Reason::PasswordRejected);
                    }
                    DisconnectReason::AuthRequired | DisconnectReason::AuthFailed(_) => {
                        self.looked_up_refused(cx);
                        self.session_password = None;
                        if !was_connected {
                            self.down_state.attempt_ended(false, Instant::now());
                        }
                        self.phase = Phase::Down(Reason::PasswordRejected);
                    }
                    DisconnectReason::ClientRequested => {
                        self.down_state.forgive();
                        self.phase = Phase::Down(Reason::Cancelled);
                    }
                    DisconnectReason::ServerClosed(_) => {
                        self.phase = Phase::Down(Reason::ServerClosed);
                    }
                    other => {
                        if !was_connected {
                            self.down_state.attempt_ended(false, Instant::now());
                        }
                        self.phase = Phase::Down(reason_from_disconnect(
                            self.plan.protocol,
                            &other,
                            was_connected,
                        ));
                    }
                }
                cx.notify();
                (false, need_pw_prompt)
            }
        }
    }

    fn awaiting_presentation(&self) -> bool {
        self.current_image.is_some() && !self.current_image_presented
    }

    fn schedule_or_notify_frame(&mut self, cx: &mut Context<Self>) {
        self.fb_seq = self.fb_seq.wrapping_add(1);
        if !self.visible {
            self.hidden_dirty = true;
            return;
        }
        self.fb_dirty = true;
        self.maybe_start_or_pace_build(cx);
    }

    /// Start an off-UI-thread image build if visible, dirty, not already in flight, not waiting
    /// for the previous built image to be presented, and outside the 16 ms frame pacing window.
    /// If within the 16 ms window, arms `frame_pace_task` for the remaining duration. Returns
    /// `true` when a new background build was started.
    fn maybe_start_or_pace_build(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.visible
            || !self.fb_dirty
            || self.image_in_flight
            || self.awaiting_presentation()
            || self.session.is_none()
        {
            return false;
        }
        if self.frame_pace_task.is_some() {
            return false;
        }
        let now = Instant::now();
        if let Some(last) = self.last_frame_notify
            && let Some(remaining) =
                FRAME_PACE_INTERVAL.checked_sub(now.saturating_duration_since(last))
            && !remaining.is_zero()
        {
            self.frame_pace_task = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(remaining).await;
                let _ = this.update(cx, |view, cx| {
                    view.frame_pace_task = None;
                    view.flush_paced_frame(cx);
                });
            }));
            return false;
        }
        self.last_frame_notify = Some(now);
        self.start_image_build(cx)
    }

    fn flush_paced_frame(&mut self, cx: &mut Context<Self>) {
        if !self.visible {
            if self.fb_dirty {
                self.hidden_dirty = true;
                self.fb_dirty = false;
            }
            return;
        }
        self.maybe_start_or_pace_build(cx);
    }

    fn start_image_build(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.visible || self.image_in_flight {
            return false;
        }
        let Some(sess) = &self.session else {
            return false;
        };
        let fb = Arc::clone(sess.framebuffer());
        let build_gen = self.image_gen;
        let start_seq = self.fb_seq;
        self.image_in_flight = true;
        self.image_task = Some(cx.spawn(async move |this, cx| {
            let built = cx
                .background_executor()
                .spawn(async move {
                    let (w, h, bgra) = {
                        let guard = fb.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                        guard.snapshot_bgra()
                    };
                    if w == 0 || h == 0 {
                        return None;
                    }
                    let rgba = image::RgbaImage::from_raw(u32::from(w), u32::from(h), bgra)?;
                    let img = Arc::new(RenderImage::new(vec![image::Frame::new(rgba)]));
                    Some((w, h, img))
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.finish_image_build(build_gen, start_seq, built, cx);
            });
        }));
        true
    }

    fn finish_image_build(
        &mut self,
        build_gen: u64,
        start_seq: u64,
        built: Option<(u16, u16, Arc<RenderImage>)>,
        cx: &mut Context<Self>,
    ) {
        if build_gen != self.image_gen {
            return;
        }
        self.image_in_flight = false;
        self.image_task = None;
        if !self.visible {
            // Discard off-screen build without touching current_image/retired_images/fb_size.
            self.fb_dirty = false;
            self.hidden_dirty = true;
            return;
        }
        if let Some((w, h, img)) = built {
            self.fb_size = (w, h);
            let was_presented = std::mem::replace(&mut self.current_image_presented, false);
            if let Some(old) = self.current_image.replace(img)
                && was_presented
            {
                self.retired_images.push(old);
            }
        }
        let newer_arrived = self.fb_seq != start_seq;
        if newer_arrived {
            self.fb_dirty = true;
            self.maybe_start_or_pace_build(cx);
        } else {
            self.fb_dirty = false;
        }
        cx.notify();
    }

    fn down(&self) -> bool {
        matches!(self.phase, Phase::Down(_))
    }

    fn edit_open(&self) -> bool {
        self.down_state.edit_open(self.down())
    }

    /// The certificate Review window is open: only while the tab is down for a changed
    /// certificate, so a new attempt or another reason can never leave it behind.
    fn review_open(&self) -> bool {
        self.down_state.review_open
            && matches!(self.phase, Phase::Down(Reason::RdpCertChanged { .. }))
    }

    /// A window holds the keyboard for this banner (the edit form or the certificate review): the
    /// letters and Enter do nothing meanwhile.
    fn window_open(&self) -> bool {
        self.edit_open() || self.review_open()
    }

    /// Reconnect, as R, Enter and the first button ask for it. For a changed certificate it opens
    /// the Review window instead: connecting again would only meet the same certificate, and
    /// trusting it takes a click on the window's own button.
    /// The compact mark a pane shows in place of a banner or window it does not draw itself (too
    /// small, or the window is open while another pane has the focus). A click brings it up.
    fn question_mark(&self, kind: Kind, cx: &mut Context<Self>) -> AnyElement {
        let pal = crate::ui::palette::current(cx);
        crate::banner::question_mark(kind, &pal, cx, |this, _w, cx| {
            if this.down_state.banner_aside {
                this.down_state
                    .bring_banner_back(this.down(), Instant::now());
            }
            cx.emit(RemoteDesktopViewEvent::ClaimKeyboard);
            cx.notify();
        })
    }

    /// The user clicked "Trust and reconnect" for the certificate the system refused. That exact
    /// certificate is pinned for this host first (a pin that is already there for another one
    /// stops it), then this tab connects with "accept self-signed" on, so a different
    /// certificate on the retry is refused like any changed one. Only the button does this: no
    /// key, and not Enter (`reconnect_or_review` says so instead).
    fn trust_untrusted_certificate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Phase::Down(Reason::CertUntrusted { fingerprint, .. }) = &self.phase else {
            return;
        };
        let fingerprint = fingerprint.clone();
        if !self.may_retry() {
            if let Some(s) = self.wait_seconds() {
                cx.emit(RemoteDesktopViewEvent::Notice(format!(
                    "Wait {s} s, then try again."
                )));
            }
            return;
        }
        // No services (only in a bare test window) means no store to pin in.
        let pinned = match app::services(cx) {
            Some(svc) => crate::rdp_pins::pin_in_store(
                svc.store(),
                &self.plan.host,
                self.plan.port,
                &fingerprint,
            ),
            None => Ok(PinOutcome::Pinned),
        };
        match pinned {
            Ok(PinOutcome::Pinned) => {}
            Ok(PinOutcome::Existing(old)) if old == fingerprint => {}
            Ok(PinOutcome::Existing(_)) => {
                cx.emit(RemoteDesktopViewEvent::Notice(
                    "Another certificate is pinned for this host. Remove it first.".into(),
                ));
                cx.emit(RemoteDesktopViewEvent::OpenPinnedList);
                return;
            }
            Err(e) => {
                cx.emit(RemoteDesktopViewEvent::Notice(format!(
                    "Could not save the certificate pin: {e}"
                )));
                return;
            }
        }
        self.down_state.answer_banner(self.down());
        self.plan.tls_accept_self_signed = true;
        // The bookmark is not changed and this tab leaves it (a reconnect through the bookmark
        // would read its own TLS setting); the notice says so.
        self.plan.bookmark_id = None;
        self.down_state.reset_for(StartKind::Edited, None);
        cx.emit(RemoteDesktopViewEvent::Notice(
            "Certificate trusted for this tab, which is no longer linked to the bookmark.".into(),
        ));
        cx.emit(RemoteDesktopViewEvent::TitleChanged);
        self.start_attempt(true, window, cx);
    }

    /// Reconnect this tab with the RDP graphics pipeline turned off after the server sent a codec
    /// NekoTerm cannot decode. Never retries automatically; only called when the user asks.
    fn reconnect_without_gfx(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.may_retry() {
            return;
        }
        self.plan.gfx = false;
        self.gfx_disabled_for_tab = true;
        self.ask_reconnect(window, cx);
    }

    fn reconnect_or_review(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Every key path comes here (a letter, Enter in the pane, Enter in the window): none of
        // them trusts a certificate.
        if matches!(self.phase, Phase::Down(Reason::CertUntrusted { .. })) {
            cx.emit(RemoteDesktopViewEvent::Notice(
                "Click Trust and reconnect to accept this certificate.".into(),
            ));
            return;
        }
        if matches!(self.phase, Phase::Down(Reason::RdpPinDamaged(_))) {
            // Connecting again would meet the same damaged pin: open the list that can forget it.
            cx.emit(RemoteDesktopViewEvent::OpenPinnedList);
            return;
        }
        if matches!(
            self.phase,
            Phase::Down(Reason::RdpGraphicsUnsupported { .. })
        ) {
            self.reconnect_without_gfx(window, cx);
            return;
        }
        if let Phase::Down(Reason::RdpCertChanged { new, .. }) = &self.phase {
            // The pin is read again: another tab may have trusted a certificate since.
            self.trust_grant = None;
            let shown = new.clone();
            let stored = app::services(cx)
                .map(|svc| crate::rdp_pins::stored(svc.store(), &self.plan.host, self.plan.port));
            match stored.map(|s| crate::rdp_pins::review_state(s, &shown)) {
                Some(crate::rdp_pins::ReviewState::Connect) => {
                    if let Some(s) = self.wait_seconds().filter(|_| !self.may_retry()) {
                        cx.emit(RemoteDesktopViewEvent::Notice(format!(
                            "Wait {s} s, then reconnect."
                        )));
                        return;
                    }
                    self.ask_reconnect(window, cx);
                    return;
                }
                Some(crate::rdp_pins::ReviewState::Unreadable(e)) => {
                    cx.emit(RemoteDesktopViewEvent::Notice(format!(
                        "Could not read the certificate pin: {e}"
                    )));
                    return;
                }
                Some(crate::rdp_pins::ReviewState::Show { old: cur }) => {
                    self.phase = Phase::Down(Reason::RdpCertChanged {
                        old: cur,
                        new: shown,
                    });
                }
                None => {}
            }
            self.down_state.banner_aside = false;
            self.down_state.review_open = true;
            cx.emit(RemoteDesktopViewEvent::WantsFocus);
            cx.notify();
        } else {
            self.ask_reconnect(window, cx);
        }
    }

    fn close_review(&mut self, cx: &mut Context<Self>) {
        if self.down_state.review_open {
            self.down_state.review_open = false;
            cx.emit(RemoteDesktopViewEvent::WantsFocus);
            cx.notify();
        }
    }

    fn form_kind(&self) -> FormKind {
        match self.plan.protocol {
            RemoteDesktopProtocol::Rdp => FormKind::Rdp,
            RemoteDesktopProtocol::Vnc => FormKind::Vnc,
        }
    }

    fn may_retry(&self) -> bool {
        self.down_state.may_retry(Instant::now())
    }

    fn wait_seconds(&self) -> Option<u64> {
        self.down_state.wait_seconds(Instant::now())
    }

    fn banner_shown(&mut self) {
        self.down_state.banner_shown(self.down(), Instant::now());
    }

    fn press_gate(&mut self, cx: &mut Context<Self>) -> bool {
        self.down_state.press_gate(self.down(), cx)
    }

    fn reconnecting(&self) -> bool {
        self.down() && self.down_state.reconnecting(Instant::now())
    }

    fn banner_id(&self) -> Option<QuestionId> {
        self.down_state.banner_id(self.down())
    }

    pub fn question(&self, _cx: &App) -> Option<Question> {
        if self.pending_pw_prompt.is_some() {
            return None;
        }
        let id = self.banner_id()?;
        let Phase::Down(reason) = &self.phase else {
            return None;
        };
        let shape = self.with_banner(reason.clone(), |m| crate::banner::down_banner_shape(&m));
        // The edit form and the certificate review are always windows: a banner holds no text
        // field, and trusting a certificate is never a banner button.
        let kind = if self.edit_open() {
            Kind::EditRetry
        } else if self.review_open() {
            Kind::CertReview
        } else {
            Kind::Disconnected
        };
        let fits = kind == Kind::Disconnected
            && self.pane_size.is_none_or(|s| {
                crate::pane_question::fits(
                    &shape,
                    self.settings.font_size,
                    f32::from(s.width),
                    f32::from(s.height) - BAR_HEIGHT,
                )
            });
        Some(Question {
            id,
            kind,
            fits,
            set_aside: self.down_state.banner_aside && !self.window_open(),
        })
    }

    pub fn dialog_focus(&self) -> FocusHandle {
        self.dialog_focus.clone()
    }

    pub fn question_focus(&self, cx: &App) -> FocusHandle {
        self.down_state
            .banner_question_focus(self.down(), &self.dialog_focus, cx)
    }

    pub fn question_handles(&self, cx: &App) -> Vec<FocusHandle> {
        self.down_state
            .banner_question_handles(self.down(), &self.dialog_focus, cx)
    }

    pub fn answered(&self) -> Option<QuestionId> {
        self.down_state.answered
    }

    fn ask_reconnect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.may_retry() {
            return;
        }
        self.down_state.answer_banner(self.down());
        if self.down_state.edited() || self.plan.bookmark_id.is_none() {
            self.start_or_prompt_password(window, cx);
            return;
        }
        self.down_state.ask(Instant::now());
        cx.emit(RemoteDesktopViewEvent::ReconnectRequested);
        crate::session_down::repaint_after(disconnect::RECONNECT_WAIT, cx);
        cx.notify();
    }

    fn run_banner_action(
        &mut self,
        a: Action,
        key: Option<char>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !disconnect::letters_active(self.down(), self.window_open(), self.reconnecting()) {
            return;
        }
        match a {
            // A click on the first button trusts an untrusted certificate; a key never does.
            Action::Reconnect
                if key.is_none()
                    && matches!(self.phase, Phase::Down(Reason::CertUntrusted { .. })) =>
            {
                self.trust_untrusted_certificate(window, cx)
            }
            Action::Reconnect => self.reconnect_or_review(window, cx),
            Action::Edit => self.open_edit(key.unwrap_or('e'), window, cx),
            Action::Close => {
                self.down_state.answer_banner(self.down());
                cx.emit(RemoteDesktopViewEvent::Close);
            }
        }
    }

    fn open_edit(&mut self, opener: char, window: &mut Window, cx: &mut Context<Self>) {
        if !self.down() {
            return;
        }
        self.trust_grant = None;
        self.down_state.banner_aside = false;
        let kind = self.form_kind();
        let initial = match kind {
            FormKind::Rdp => vec![
                self.plan.host.clone(),
                self.plan.port.to_string(),
                edit_user_prefill(&self.plan),
            ],
            _ => vec![self.plan.host.clone(), self.plan.port.to_string()],
        };
        self.down_state.edit = Some(EditForm::open(
            kind,
            &initial,
            opener,
            |this: &mut RemoteDesktopView, ev, window, cx| this.on_edit_event(ev, window, cx),
            window,
            cx,
        ));
        cx.emit(RemoteDesktopViewEvent::WantsFocus);
        cx.notify();
    }

    fn on_edit_event(&mut self, ev: &FieldEvent, window: &mut Window, cx: &mut Context<Self>) {
        match self.down_state.handle_edit_event(self.down(), ev, cx) {
            EditAction::Submit => self.submit_edit(window, cx),
            EditAction::Cancel => self.close_edit(cx),
            EditAction::None => {}
        }
    }

    fn close_edit(&mut self, cx: &mut Context<Self>) {
        if self.down_state.close_edit(self.down()) {
            cx.emit(RemoteDesktopViewEvent::WantsFocus);
            cx.notify();
        }
    }

    fn submit_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.down_state.validate_edit(self.down(), cx) {
            Some(Ok(t)) => {
                let carry = EditCarry::new(&self.plan, &t);
                self.down_state.answer_banner(self.down());
                self.plan.release_password();
                self.plan.password = None;
                self.plan.external = Default::default();
                self.pending_save = None;
                self.plan.bookmark_id = None;
                self.plan.domain = carry.domain;
                self.plan.tls_accept_self_signed = carry.tls_accept_self_signed;
                self.plan.clipboard_mode = carry.clipboard_mode;
                self.plan.clipboard_images = carry.clipboard_images;
                if carry.target_changed && self.gfx_disabled_for_tab {
                    self.gfx_disabled_for_tab = false;
                    self.plan.gfx = true;
                }
                self.plan.host = t.host;
                self.plan.port = t.port;
                self.plan.username = carry.username;
                if !carry.keeps_typed_password {
                    self.session_password = None;
                }
                self.plan.label = self.plan.host.clone();
                self.desktop_name =
                    crate::ui::display::title_text(&self.plan.label, self.plan.protocol.label());
                self.down_state.reset_for(StartKind::Edited, None);
                cx.emit(RemoteDesktopViewEvent::TitleChanged);
                self.start_or_prompt_password(window, cx);
            }
            Some(Err(_)) => cx.notify(),
            None => {}
        }
    }

    fn on_banner_click(&mut self, c: Click, window: &mut Window, cx: &mut Context<Self>) {
        match c {
            Click::Act(a) => self.run_banner_action(a, None, window, cx),
            Click::CancelAutoReconnect => {}
            Click::Submit => self.submit_edit(window, cx),
            Click::Back => self.close_edit(cx),
            // Only the Review window's own button; `trust_new_certificate` checks it is open.
            Click::TrustCertificate => self.trust_new_certificate(window, cx),
            Click::CloseReview => self.close_review(cx),
            // Only an SSH pane offers it.
            Click::PlainSsh => {}
            Click::ToggleDetails => {
                self.down_state.details_open = !self.down_state.details_open;
                cx.notify();
            }
        }
    }

    fn with_banner<R>(&self, reason: Reason, f: impl FnOnce(DownBanner<'_>) -> R) -> R {
        let shown = reason.shown();
        let wait = self.wait_seconds();
        let reconnect_to = disconnect::target_label(&self.plan.host, self.plan.port);
        let (bm, private) = (self.plan.bookmark_id.is_some(), self.plan.private);
        let hint = if self.plan.protocol == RemoteDesktopProtocol::Rdp {
            disconnect::form_hint_rdp(bm, private)
        } else {
            disconnect::form_hint(bm, private)
        };
        let mut notes = Vec::new();
        if let Phase::Down(Reason::CertUntrusted { fingerprint, .. }) = &self.phase {
            notes.push(format!(
                "Certificate: {}",
                crate::ui::display::message_text(fingerprint)
            ));
        }
        let mut more = Vec::new();
        if self.credential_source() == CredentialSource::TypedThisTab
            && self.plan.bookmark_id.is_none()
        {
            more.push("Reconnecting sends the password you typed in this tab.".into());
        }
        // An edited tab is no longer the bookmark's: there is nothing to compare with.
        if self.bookmark_id().is_some() {
            more.extend(toggle_difference_notes(
                self.toggles,
                self.plan.start_toggles,
            ));
            if self.plan.protocol == RemoteDesktopProtocol::Vnc
                && self.vnc_quality != self.plan.vnc_quality
            {
                more.push(format!(
                    "Reconnecting keeps Quality {} in this tab (the bookmark has {}).",
                    self.vnc_quality.label(),
                    self.plan.vnc_quality.label(),
                ));
            }
            if self.plan.protocol == RemoteDesktopProtocol::Rdp
                && self.gfx_disabled_for_tab
                && !matches!(
                    self.phase,
                    Phase::Down(Reason::RdpGraphicsUnsupported { .. })
                )
            {
                more.push("Reconnecting keeps the graphics pipeline off in this tab.".into());
            }
        }
        let cert = match &self.phase {
            Phase::Down(Reason::RdpCertChanged { old, new }) => Some(CertChange {
                pinned: old.as_str(),
                presented: new.as_str(),
            }),
            _ => None,
        };
        f(DownBanner {
            shown: &shown,
            notes,
            more,
            reconnect_to,
            pending: self.reconnecting(),
            wait,
            auto_reconnect: None,
            form: self.down_state.edit.as_ref(),
            hint,
            cert,
            review_open: self.review_open(),
            open_pins: matches!(self.phase, Phase::Down(Reason::RdpPinDamaged(_))),
            details_open: self.down_state.details_open,
            try_again: false,
            plain_ssh: false,
        })
    }

    pub fn window_body(&mut self, id: QuestionId, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.banner_id() != Some(id) {
            return None;
        }
        self.banner_shown();
        let Phase::Down(reason) = &self.phase else {
            return None;
        };
        let reason = reason.clone();
        let theme = self.theme.clone();
        let (family, size) = (self.settings.font.family.clone(), self.settings.font_size);
        Some(self.with_banner(reason, |m| {
            crate::banner::window_banner_body(
                id,
                &theme,
                family,
                size,
                m,
                cx,
                RemoteDesktopView::banner_id,
                RemoteDesktopView::on_banner_click,
            )
        }))
    }

    pub fn window_key(
        &mut self,
        id: QuestionId,
        ev: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.down_state.handle_banner_window_key(
            id,
            self.down(),
            self.review_open(),
            false,
            ev,
            cx,
        ) {
            BannerWindowKey::CloseEdit => self.close_edit(cx),
            BannerWindowKey::CloseReview => self.close_review(cx),
            BannerWindowKey::SetAside => {
                cx.emit(RemoteDesktopViewEvent::WantsFocus);
                cx.notify();
            }
            BannerWindowKey::RunAction(a, key) => self.run_banner_action(a, key, window, cx),
            BannerWindowKey::EnterReconnect => self.reconnect_or_review(window, cx),
            BannerWindowKey::CancelAutoReconnect
            | BannerWindowKey::PassToField
            | BannerWindowKey::Swallow => {}
        }
    }

    // -----------------------------------------------------------------------
    // Input Forwarding
    // -----------------------------------------------------------------------

    fn can_forward_input(&self, window: &Window, cx: &App) -> bool {
        !self.toggles.view_only
            && self.is_connected()
            && self.focus.is_focused(window)
            && crate::ui::focus::terminal_accepts_input(window, cx)
    }

    fn pointer_coords(&self, pos: gpui::Point<Pixels>) -> Option<(u16, u16)> {
        let b = self.canvas_bounds.get()?;
        let mx = f32::from(pos.x - b.origin.x);
        let my = f32::from(pos.y - b.origin.y);
        let vw = f32::from(b.size.width);
        let vh = f32::from(b.size.height);
        map_viewport_to_fb(
            (mx, my),
            (vw, vh),
            self.fb_size,
            self.toggles.scale_to_fit,
            self.scroll_offset,
        )
    }

    fn release_pointer_pos(&self, pos: Option<gpui::Point<Pixels>>) -> (u16, u16) {
        if let Some(p) = pos
            && let Some(coords) = self.pointer_coords(p)
        {
            return coords;
        }
        let (x, y) = self.last_fb_pos.unwrap_or((0, 0));
        (
            x.min(self.fb_size.0.saturating_sub(1)),
            y.min(self.fb_size.1.saturating_sub(1)),
        )
    }

    fn release_held_inputs(&mut self) {
        if !self.toggles.view_only && self.is_connected() {
            if self.buttons_held != 0 {
                let (x, y) = self.release_pointer_pos(None);
                if let Some(sess) = &self.session {
                    sess.try_send(RemoteDesktopCommand::Pointer { x, y, buttons: 0 });
                }
            }
            if !self.pressed_keys.is_empty()
                && let Some(sess) = &self.session
            {
                for (_, (keysym, scancode)) in self.pressed_keys.drain() {
                    self.owed_releases
                        .release((keysym, scancode), |k| send_key_release(sess, k));
                }
            }
        }
        self.buttons_held = 0;
        self.pressed_keys.clear();
        self.borrowed_mods.clear();
    }

    fn set_view_only(&mut self, view_only: bool, cx: &mut Context<Self>) {
        if view_only && !self.toggles.view_only {
            self.release_held_inputs();
            self.ensure_owed_pump(cx);
        }
        self.toggles.view_only = view_only;
        self.cancel_resize(cx);
        if !view_only && let Some((vw, vh)) = self.viewport_pixels() {
            self.schedule_dynamic_resize(vw, vh, cx);
        }
        if let Some(s) = &self.session {
            s.try_send(RemoteDesktopCommand::SetViewOnly(view_only));
        }
        cx.notify();
    }

    fn auto_resize_chip_enabled(&self) -> bool {
        auto_resize_unavailable_reason(
            self.plan.protocol,
            self.is_connected(),
            self.resize.is_supported(),
            self.toggles.view_only,
        )
        .is_none()
    }

    fn toggle_scale(&mut self, cx: &mut Context<Self>) {
        self.toggles.scale_to_fit = !self.toggles.scale_to_fit;
        cx.notify();
    }

    /// Stop resizing on both sides at once: the view's state and the session's queued or in-flight
    /// request (`RemoteDesktopCommand::CancelResize`). The only caller of `ResizeState::cancel`.
    fn cancel_resize(&mut self, cx: &mut Context<Self>) {
        self.resize.cancel();
        self._resize_task = None;
        if let Some(s) = &self.session
            && !s.try_send(RemoteDesktopCommand::CancelResize)
        {
            self.resize.cancel_not_delivered();
            self.retry_owed_cancel(cx);
        }
    }

    /// A timer that gives the session the `CancelResize` it refused, until it is given or the
    /// session is gone (`reset_resize_state` drops the task).
    fn retry_owed_cancel(&mut self, cx: &mut Context<Self>) {
        self._owed_cancel_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(100))
                    .await;
                let more = this
                    .update(cx, |view, _| {
                        view.deliver_owed_cancel();
                        view.resize.cancel_owed() && view.session.is_some()
                    })
                    .unwrap_or(false);
                if !more {
                    break;
                }
            }
        }));
    }

    /// Send a `CancelResize` the full command channel refused earlier (`CancelDelivery::Owed`).
    fn deliver_owed_cancel(&mut self) {
        if self.resize.cancel_owed()
            && let Some(s) = &self.session
            && s.try_send(RemoteDesktopCommand::CancelResize)
        {
            self.resize.cancel_delivered();
        }
    }

    fn toggle_auto_resize(&mut self, cx: &mut Context<Self>) {
        self.toggles.auto_resize = !self.toggles.auto_resize;
        self.cancel_resize(cx);
        if self.toggles.auto_resize
            && let Some((vw, vh)) = self.viewport_pixels()
        {
            self.schedule_dynamic_resize(vw, vh, cx);
        }
        cx.notify();
    }

    fn cycle_vnc_quality(&mut self, cx: &mut Context<Self>) {
        let next = next_vnc_quality(self.vnc_quality);
        self.vnc_quality = next;
        #[cfg(feature = "test-hooks")]
        eprintln!("E2E_EVENT rd_quality={}", next.as_str());
        // Deliver whenever a session exists (including during `Phase::Connecting`) so the core
        // cannot stay stuck on the initial preset; retry if the command channel is full.
        if let Some(s) = &self.session {
            if s.try_send(RemoteDesktopCommand::SetVncQuality(next)) {
                self.owed_vnc_quality = None;
                self._owed_quality_task = None;
            } else {
                self.owed_vnc_quality = Some(next);
                self.retry_owed_quality(cx);
            }
        }
        cx.notify();
    }

    fn deliver_owed_quality(&mut self) {
        if let Some(q) = self.owed_vnc_quality
            && let Some(s) = &self.session
            && s.try_send(RemoteDesktopCommand::SetVncQuality(q))
        {
            self.owed_vnc_quality = None;
        }
    }

    fn retry_owed_quality(&mut self, cx: &mut Context<Self>) {
        if self._owed_quality_task.is_some() {
            return;
        }
        self._owed_quality_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(100))
                    .await;
                let more = this
                    .update(cx, |view, _| {
                        view.deliver_owed_quality();
                        let still = view.owed_vnc_quality.is_some() && view.session.is_some();
                        if !still {
                            view._owed_quality_task = None;
                        }
                        still
                    })
                    .unwrap_or(false);
                if !more {
                    break;
                }
            }
        }));
    }

    fn toggle_audio_mute(&mut self, cx: &mut Context<Self>) {
        self.audio_muted = !self.audio_muted;
        self.send_or_owe_audio_mute(self.audio_muted, cx);
        cx.notify();
    }

    fn send_or_owe_audio_mute(&mut self, muted: bool, cx: &mut Context<Self>) {
        if let Some(s) = &self.session {
            if s.try_send(RemoteDesktopCommand::SetAudioMuted(muted)) {
                self.owed_audio_muted = None;
                self._owed_audio_mute_task = None;
            } else {
                self.owed_audio_muted = Some(muted);
                self.retry_owed_audio_mute(cx);
            }
        }
    }

    fn deliver_owed_audio_mute(&mut self) {
        if let Some(muted) = self.owed_audio_muted
            && let Some(s) = &self.session
            && s.try_send(RemoteDesktopCommand::SetAudioMuted(muted))
        {
            self.owed_audio_muted = None;
        }
    }

    fn retry_owed_audio_mute(&mut self, cx: &mut Context<Self>) {
        if self._owed_audio_mute_task.is_some() {
            return;
        }
        self._owed_audio_mute_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(100))
                    .await;
                let more = this
                    .update(cx, |view, _| {
                        view.deliver_owed_audio_mute();
                        let still = view.owed_audio_muted.is_some() && view.session.is_some();
                        if !still {
                            view._owed_audio_mute_task = None;
                        }
                        still
                    })
                    .unwrap_or(false);
                if !more {
                    break;
                }
            }
        }));
    }

    fn request_remote_clipboard_image(&mut self, cx: &mut Context<Self>) {
        if !self.is_connected()
            || !self.remote_image_offered
            || !self.effective_clipboard_images()
            || self.remote_image_pending
        {
            return;
        }
        if let Some(sess) = &self.session
            && sess.try_send(RemoteDesktopCommand::RequestClipboardImage)
        {
            self.remote_image_pending = true;
            cx.notify();
        }
    }

    fn on_server_clipboard_image(&mut self, png: Arc<[u8]>, cx: &mut Context<Self>) {
        if !self.effective_clipboard_images() || self.session.is_none() || !self.is_connected() {
            return;
        }
        self.remote_image_pending = false;
        self.last_synced_image_hash = Some(clip_bytes_sha256(&png));
        self.clip_image_gen = self.clip_image_gen.wrapping_add(1);
        let generation = self.clip_image_gen;
        let session_gen = self.session_gen;
        let png_for_write = Arc::clone(&png);
        #[cfg(test)]
        let test_override = self.test_image_clip_result.clone();

        self._clip_image_task = Some(cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    #[cfg(test)]
                    {
                        if let Some(res) = test_override {
                            return res;
                        }
                        crate::image_clipboard::decode_png_to_rgba8(&png_for_write)
                            .map(|_| ())
                            .map_err(crate::image_clipboard::ImageClipboardError::Failed)
                    }
                    #[cfg(not(test))]
                    {
                        crate::image_clipboard::write_png_to_clipboard(&png_for_write)
                    }
                })
                .await;

            let _ = this.update(cx, |view, cx| {
                if view.clip_image_gen != generation
                    || view.session_gen != session_gen
                    || view.session.is_none()
                    || !view.is_connected()
                {
                    return;
                }
                match outcome {
                    Ok(()) => {
                        view.remote_image_saveable = None;
                        #[cfg(not(test))]
                        if let Some(raw_hash) = cx
                            .read_from_clipboard()
                            .and_then(|item| {
                                crate::image_clipboard::gpui_clipboard_image_raw_hash(&item)
                            })
                        {
                            view.last_synced_image_hash = Some(raw_hash);
                        }
                        cx.emit(RemoteDesktopViewEvent::Notice(
                            "Copied remote image to clipboard.".into(),
                        ));
                    }
                    Err(crate::image_clipboard::ImageClipboardError::WaylandDataControlUnavailable) => {
                        view.remote_image_saveable = Some(png);
                        cx.emit(RemoteDesktopViewEvent::Notice(
                            "Could not write image to clipboard (Wayland data-control unavailable). Use Save image as...".into(),
                        ));
                    }
                    Err(crate::image_clipboard::ImageClipboardError::Failed(msg)) => {
                        cx.emit(RemoteDesktopViewEvent::Notice(format!(
                            "Could not copy remote image to clipboard: {msg}"
                        )));
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn save_remote_clipboard_image(&mut self, cx: &mut Context<Self>) {
        let Some(png) = self.remote_image_saveable.clone() else {
            return;
        };
        let asked = cx.prompt_for_new_path(
            &nekoterm_store::default_export_dir(),
            Some("remote-clipboard.png"),
        );
        cx.spawn(async move |this, cx| {
            let path = match asked.await {
                Ok(Ok(Some(path))) => path,
                Ok(Err(e)) => {
                    let _ = this.update(cx, |_, cx| {
                        cx.emit(RemoteDesktopViewEvent::Notice(format!(
                            "Could not open the save dialog: {e}"
                        )));
                    });
                    return;
                }
                _ => return,
            };
            let saved = cx
                .background_executor()
                .spawn(async move { crate::image_clipboard::save_png_to_file(&path, &png) })
                .await;
            let _ = this.update(cx, |_, cx| {
                let msg = match saved {
                    Ok(()) => "Saved remote image.".to_string(),
                    Err(e) => format!("Could not save remote image: {e}"),
                };
                cx.emit(RemoteDesktopViewEvent::Notice(msg));
            });
        })
        .detach();
    }

    fn disconnect_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.release_held_inputs();
        if let Some(s) = &self.session {
            s.disconnect();
        }
        self.clear_session();
        self._poll_task = None;
        self.ext_wait = None;
        self.owed_vnc_quality = None;
        self._owed_quality_task = None;
        self.clear_audio_session_tasks();
        self.reset_resize_state();
        self.pending_save = None;
        self.pending_pw_prompt = None;
        self.trust_grant = None;
        self.cancel_image_pipeline();
        self.buttons_held = 0;
        self.pressed_keys.clear();
        self.borrowed_mods.clear();
        self.last_fb_pos = None;
        self.clear_clipboard_state();
        self.retire_current_image(Some(window));
        self.drain_retired_images(window);
        self.down_state.forgive();
        self.phase = Phase::Down(Reason::Cancelled);
        cx.notify();
    }

    fn on_key_down(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.flush_owed_releases();
        if self.down() && !self.window_open() {
            if !crate::ui::focus::terminal_accepts_input(window, cx) {
                return;
            }
            let ks = &ev.keystroke;
            if crate::pane_question::pane_key(self.down_state.banner_aside, &ks.key)
                == crate::pane_question::PaneKey::BringBack
            {
                self.down_state
                    .bring_banner_back(self.down(), Instant::now());
                cx.emit(RemoteDesktopViewEvent::ClaimKeyboard);
                cx.notify();
                cx.stop_propagation();
                return;
            }
            if self.down_state.banner_aside {
                return;
            }
            let m = ks.modifiers;
            let mods = Mods {
                control: m.control,
                alt: m.alt,
                platform: m.platform,
            };
            let counts = self.press_gate(cx);
            if !disconnect::letters_active(self.down(), self.window_open(), self.reconnecting()) {
                return;
            }
            match disconnect::key_outcome(&ks.key, mods, ev.is_held) {
                KeyOutcome::Run(a) => {
                    if counts {
                        self.run_banner_action(a, ks.key.chars().next(), window, cx);
                    }
                    cx.stop_propagation();
                    return;
                }
                KeyOutcome::Swallow => {
                    cx.stop_propagation();
                    return;
                }
                KeyOutcome::Pass => {
                    if disconnect::enter_reconnects(&ks.key, m.shift, mods, ev.is_held) && counts {
                        self.reconnect_or_review(window, cx);
                        cx.stop_propagation();
                    }
                    return;
                }
            }
        }
        if !self.can_forward_input(window, cx) || ev.keystroke.modifiers.platform {
            return;
        }
        // A key released late must not be followed by a new press: wait for the release.
        if !input_allowed(&self.owed_releases, false) {
            self.ensure_owed_pump(cx);
            cx.stop_propagation();
            return;
        }
        let ks = &ev.keystroke;
        let is_paste = (ks.key == "v" && ks.modifiers.control && !ks.modifiers.alt)
            || (ks.key == "insert"
                && ks.modifiers.shift
                && !ks.modifiers.control
                && !ks.modifiers.alt);
        if is_paste
            && self.plan.protocol == RemoteDesktopProtocol::Rdp
            && self.effective_clipboard_mode() == RdpClipboardMode::Bidirectional
            && !self.plan.private
            && !self.toggles.view_only
        {
            self.send_os_clipboard_to_remote(cx, false);
        }
        if is_paste && self.plan.protocol == RemoteDesktopProtocol::Vnc && !self.toggles.view_only {
            let local = cx.read_from_clipboard().and_then(|i| i.text());
            if vnc_paste_hint_due(
                local.as_deref(),
                self.last_synced_clip_hash,
                self.vnc_paste_told,
            ) {
                self.vnc_paste_told = true;
                cx.emit(RemoteDesktopViewEvent::Notice(VNC_PASTE_HINT.into()));
            }
        }
        let keysym = keystroke_to_vnc_keysym(&ks.key, ks.key_char.as_deref(), ks.modifiers.shift)
            .unwrap_or(0);
        // A character the US key does not type goes as a Unicode event, not as a scancode.
        let text = (self.plan.protocol == RemoteDesktopProtocol::Rdp)
            .then(|| rdp_text_char(&ks.key, ks.key_char.as_deref(), ks.modifiers))
            .flatten();
        let remap = (self.plan.protocol == RemoteDesktopProtocol::Rdp)
            .then(|| rdp_ascii_remap(&ks.key, ks.key_char.as_deref(), ks.modifiers))
            .flatten()
            .and_then(ascii_remap_scancode);
        let scancode = if text.is_some() {
            0
        } else if let Some((code, _)) = remap {
            code
        } else {
            keystroke_to_rdp_scancode(&ks.key)
                .map(|(code, ext)| code | if ext { 0x0100 } else { 0 })
                .unwrap_or(0)
        };
        let keysym = match text {
            Some(c) if (0x20..=0x7E).contains(&(c as u32)) => c as u32,
            Some(c) => 0x0100_0000 | c as u32,
            None => keysym,
        };
        let held_before = held_modifier_names(&self.pressed_keys);
        let mut wanted_mods = Vec::new();
        if keysym != 0 || scancode != 0 {
            // Modifiers held when the pane got focus produce no ModifiersChanged: bring the
            // remote ones in line before the key, as the key itself says they are.
            if !matches!(ks.key.as_str(), "shift" | "control" | "alt") {
                let want = remote_modifiers_for_key(
                    ks.modifiers,
                    self.plan.protocol,
                    &ks.key,
                    ks.key_char.as_deref(),
                );
                wanted_mods = held_modifier_list(want);
                self.sync_remote_modifiers(want, true, false);
            }
        }
        if (keysym != 0 || scancode != 0)
            && let Some(sess) = &self.session
        {
            if let Some(&(prev_ks, prev_sc)) = self.pressed_keys.get(&ks.key)
                && (prev_ks, prev_sc) != (keysym, scancode)
            {
                self.owed_releases
                    .release((prev_ks, prev_sc), |k| send_key_release(sess, k));
                // The release of the key this press replaces was refused: the press waits.
                if !input_allowed(&self.owed_releases, false) {
                    self.pressed_keys.remove(&ks.key);
                    self.ensure_owed_pump(cx);
                    cx.stop_propagation();
                    return;
                }
            }
            self.pressed_keys.insert(ks.key.clone(), (keysym, scancode));
            // What this press added on its own (Shift for `@`) is let go with this key.
            // A key repeat adds nothing and must not forget what the first press borrowed.
            if !ev.is_held {
                let added = borrowed_by_press(
                    &held_before,
                    &self.pressed_keys,
                    &wanted_mods,
                    &self.borrowed_mods,
                );
                if added.is_empty() {
                    self.borrowed_mods.remove(&ks.key);
                } else {
                    self.borrowed_mods.insert(ks.key.clone(), added);
                }
            }
            sess.try_send(RemoteDesktopCommand::Key {
                keysym,
                scancode,
                down: true,
            });
            cx.stop_propagation();
        }
    }

    /// gpui on Windows reports Shift, Ctrl and Alt only as `ModifiersChanged`, never as a key
    /// press: press or release the remote modifier keys to match. The held state lives in
    /// `pressed_keys` under the same names a key press would use, so a platform that also sends
    /// the press does not hold it twice, and focus loss releases it with the other keys.
    fn on_modifiers_changed(
        &mut self,
        ev: &gpui::ModifiersChangedEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.flush_owed_releases();
        let forwarding = self.can_forward_input(window, cx);
        if !forwarding && (self.toggles.view_only || !self.is_connected()) {
            return;
        }
        let sent = self.sync_remote_modifiers(ev.modifiers, forwarding, true);
        self.ensure_owed_pump(cx);
        if sent {
            cx.stop_propagation();
        }
    }

    /// Press or release the remote Shift, Ctrl and Alt so they match `mods`. When input is not
    /// being forwarded (an overlay took the keyboard), only releases are sent: a key held before
    /// it opened must not stay down on the server. True when anything was sent.
    fn sync_remote_modifiers(
        &mut self,
        mods: gpui::Modifiers,
        forwarding: bool,
        from_modifiers_event: bool,
    ) -> bool {
        let Some(sess) = &self.session else {
            return false;
        };
        // While a release is owed only releases go (`input_allowed`).
        let forwarding = forwarding && input_allowed(&self.owed_releases, false);
        let changes = if from_modifiers_event {
            modifier_changes_on_modifiers_event(&self.pressed_keys, mods, forwarding)
        } else {
            modifier_changes_to_send(&self.pressed_keys, mods, forwarding)
        };
        let sent = !changes.is_empty();
        for (name, down) in changes {
            let keysym = keystroke_to_vnc_keysym(name, None, false).unwrap_or(0);
            let scancode = keystroke_to_rdp_scancode(name)
                .map(|(code, ext)| code | if ext { 0x0100 } else { 0 })
                .unwrap_or(0);
            if down {
                self.pressed_keys
                    .insert(name.to_string(), (keysym, scancode));
            } else {
                self.pressed_keys.remove(name);
            }
            if down {
                sess.try_send(RemoteDesktopCommand::Key {
                    keysym,
                    scancode,
                    down,
                });
            } else {
                self.owed_releases
                    .release((keysym, scancode), |k| send_key_release(sess, k));
            }
        }
        sent
    }
}

/// How long the retry loop waits between tries while releases are owed.
const OWED_RETRY: std::time::Duration = std::time::Duration::from_millis(100);

/// Whether an input may go to the server now: a release always may; a press or a click waits
/// while any release is still owed (the server must not see a new key before the old one is let
/// go, and a dropped press is better than a stuck key under it).
fn input_allowed(owed: &OwedReleases, release: bool) -> bool {
    release || owed.is_empty()
}

/// Whether the retry loop goes on: while something is owed and the session is still there.
fn owed_pump_continues(owed: &OwedReleases, session_alive: bool) -> bool {
    !owed.is_empty() && session_alive
}

/// Send one key release to the session; false when its command channel refused it.
fn send_key_release(sess: &RemoteDesktopSession, (keysym, scancode): (u32, u16)) -> bool {
    sess.try_send(RemoteDesktopCommand::Key {
        keysym,
        scancode,
        down: false,
    })
}

impl RemoteDesktopView {
    /// Send the key releases the session refused earlier. Called first thing in every input
    /// handler: whatever the person does next, a key the server still holds is let go before it.
    fn flush_owed_releases(&mut self) {
        if let Some(sess) = &self.session {
            self.owed_releases.retry(|k| send_key_release(sess, k));
        }
    }

    /// Start the loop that sends owed releases again every `OWED_RETRY`, when some are owed and
    /// none runs: a release refused at focus loss goes out without further input. It ends when
    /// nothing is owed or the session is gone (then what is owed means nothing: dropped).
    fn ensure_owed_pump(&mut self, cx: &mut Context<Self>) {
        if self.owed_releases.is_empty() || self.owed_task.is_some() {
            return;
        }
        self.owed_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(OWED_RETRY).await;
                let go_on = this
                    .update(cx, |v, _cx| {
                        v.flush_owed_releases();
                        let go_on = owed_pump_continues(&v.owed_releases, v.session.is_some());
                        if !go_on {
                            v.owed_releases.clear();
                            v.owed_task = None;
                        }
                        go_on
                    })
                    .unwrap_or(false);
                if !go_on {
                    break;
                }
            }
        }));
    }
}

/// Most key releases kept to retry; a stuck connection that refuses more than this is down anyway.
const MAX_OWED_RELEASES: usize = 64;

/// Key releases the session refused (its command channel was full), owed to the server. A press
/// the server never sees released stays held there (a stuck Shift or Ctrl), so a refused release
/// is kept here and sent again, before anything later, at the next input.
#[derive(Debug, Default, PartialEq, Eq)]
struct OwedReleases(Vec<(u32, u16)>);

impl OwedReleases {
    /// Record a release the session refused (the oldest goes when the list is full).
    fn owe(&mut self, key: (u32, u16)) {
        if self.0.contains(&key) {
            return;
        }
        if self.0.len() >= MAX_OWED_RELEASES {
            self.0.remove(0);
        }
        self.0.push(key);
    }

    /// Send what is owed, oldest first, stopping at the first refusal (the rest stays owed).
    fn retry(&mut self, mut send: impl FnMut((u32, u16)) -> bool) {
        while let Some(&key) = self.0.first() {
            if !send(key) {
                return;
            }
            self.0.remove(0);
        }
    }

    /// Release `key`: what was owed first (order matters), then `key`; a refusal is owed.
    fn release(&mut self, key: (u32, u16), mut send: impl FnMut((u32, u16)) -> bool) {
        self.retry(&mut send);
        if !self.0.is_empty() || !send(key) {
            self.owe(key);
        }
    }

    fn clear(&mut self) {
        self.0.clear();
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.0.len()
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// `modifier_key_changes`, keeping only the releases when input is not being forwarded.
fn modifier_changes_to_send(
    pressed: &HashMap<String, (u32, u16)>,
    mods: gpui::Modifiers,
    forwarding: bool,
) -> Vec<(&'static str, bool)> {
    let mut changes = modifier_key_changes(pressed, mods);
    if !forwarding {
        changes.retain(|&(_, down)| !down);
    }
    changes
}

/// What a change of the held modifiers (no key yet) sends to the server: `modifier_changes_to_send`.
/// Ctrl and Alt held together are not pressed yet (VNC and RDP): that is the shape of AltGr, and the
/// character it makes is sent as its own keysym with both up (`remote_modifiers_for_key`), so
/// pressing them first would show the server Ctrl down, Alt down, Ctrl up, Alt up before the
/// character, and a bare Alt can open a menu. The next key press brings them in line when it is
/// a real Ctrl+Alt shortcut (`on_key_down`). Releases always go.
fn modifier_changes_on_modifiers_event(
    pressed: &HashMap<String, (u32, u16)>,
    mods: gpui::Modifiers,
    forwarding: bool,
) -> Vec<(&'static str, bool)> {
    let mut changes = modifier_changes_to_send(pressed, mods, forwarding);
    if mods.control && mods.alt {
        changes.retain(|&(name, down)| !(down && matches!(name, "control" | "alt")));
    }
    changes
}

/// The modifiers the remote side should hold while `key` is pressed. Windows reports AltGr as
/// Ctrl+Alt; on VNC the character AltGr made is sent as its own keysym, so the remote Ctrl and
/// Alt must be up, or the server sees Ctrl+Alt+@ instead of @. A character is taken as an AltGr
/// one when it differs from the key's own name (`q` typed as `@`). On RDP the same holds for a
/// character whose key has no scancode: it goes as a Unicode key event, which a held Ctrl+Alt
/// would turn into Ctrl+Alt+character. A key that has a scancode keeps them: a Windows server
/// reads Ctrl+Alt with the scancode as AltGr and makes the character itself. The next key sync
/// presses them again if they are still held.
fn remote_modifiers_for_key(
    mods: gpui::Modifiers,
    protocol: RemoteDesktopProtocol,
    key: &str,
    key_char: Option<&str>,
) -> gpui::Modifiers {
    // RDP: a character the US key does not type goes as a Unicode event, with no modifier held:
    // Shift, Ctrl and Alt are part of how it was typed, and a held Ctrl+Alt would make it a shortcut.
    if protocol == RemoteDesktopProtocol::Rdp && rdp_text_char(key, key_char, mods).is_some() {
        return gpui::Modifiers {
            control: false,
            alt: false,
            shift: false,
            ..mods
        };
    }
    // An ASCII character from another layout goes as the US key that types it: only the Shift
    // that key needs, none of how it was really typed.
    if protocol == RemoteDesktopProtocol::Rdp
        && let Some((_, shift)) =
            rdp_ascii_remap(key, key_char, mods).and_then(ascii_remap_scancode)
    {
        return gpui::Modifiers {
            control: false,
            alt: false,
            shift,
            ..mods
        };
    }
    let altgr_char = mods.control
        && mods.alt
        && key_char.is_some_and(|c| {
            let printable = !c.is_empty() && !c.chars().any(char::is_control);
            let differs = c != key && c.to_lowercase() != key;
            match protocol {
                RemoteDesktopProtocol::Vnc => printable && differs,
                // Handled above: an RDP key keeps Ctrl+Alt unless it is a Unicode character.
                RemoteDesktopProtocol::Rdp => false,
            }
        });
    // gpui names a symbol key typed with Shift by its shifted character (`|`) and may report
    // Shift as up for it; the key still needs Shift on the remote side to make that character.
    let shifted_symbol = key.chars().count() == 1 && "~!@#$%^&*()_+{}|:\"<>?".contains(key);
    gpui::Modifiers {
        control: mods.control && !altgr_char,
        alt: mods.alt && !altgr_char,
        shift: mods.shift || shifted_symbol,
        ..mods
    }
}

/// The characters a US keyboard types with the key gpui names `key` (either shift state); empty
/// for a key that is not a character key there.
fn us_layout_chars(key: &str) -> Vec<char> {
    const PAIRS: &[(char, char)] = &[
        ('`', '~'),
        ('1', '!'),
        ('2', '@'),
        ('3', '#'),
        ('4', '$'),
        ('5', '%'),
        ('6', '^'),
        ('7', '&'),
        ('8', '*'),
        ('9', '('),
        ('0', ')'),
        ('-', '_'),
        ('=', '+'),
        ('[', '{'),
        (']', '}'),
        ('\\', '|'),
        (';', ':'),
        ('\'', '"'),
        (',', '<'),
        ('.', '>'),
        ('/', '?'),
    ];
    let c = match key {
        "space" => ' ',
        "minus" => '-',
        "equal" => '=',
        "leftbracket" => '[',
        "rightbracket" => ']',
        "semicolon" => ';',
        "quote" => '\'',
        "grave" => '`',
        "backslash" => '\\',
        "comma" => ',',
        "period" => '.',
        "slash" => '/',
        _ => {
            let mut it = key.chars();
            match (it.next(), it.next()) {
                (Some(c), None) => c,
                _ => return Vec::new(),
            }
        }
    };
    if c.is_ascii_alphabetic() {
        return vec![c.to_ascii_lowercase(), c.to_ascii_uppercase()];
    }
    if c == ' ' {
        return vec![' '];
    }
    PAIRS
        .iter()
        .find(|(a, b)| *a == c || *b == c)
        .map(|&(a, b)| vec![a, b])
        .unwrap_or_default()
}

/// The one printable character a key press made, when it is not what the same key types on a
/// US keyboard (the server maps scancodes with a US layout, so the key's scancode would type the
/// wrong character: ä on a German keyboard is the US `'` key). A shortcut (Ctrl or Alt alone, or
/// the Windows key) is not text; Ctrl+Alt together is AltGr, which makes characters.
fn rdp_other_char(key: &str, key_char: Option<&str>, mods: gpui::Modifiers) -> Option<char> {
    if mods.platform || ((mods.control || mods.alt) && !(mods.control && mods.alt)) {
        return None;
    }
    let mut it = key_char?.chars();
    let ch = it.next()?;
    if it.next().is_some() || ch.is_control() {
        return None;
    }
    (!us_layout_chars(key).contains(&ch)).then_some(ch)
}

/// A character a Unicode event must carry: not ASCII. Servers that ignore Unicode events (xrdp)
/// cannot type it; the tab says so once (`UnicodeInputUnavailable`).
fn rdp_text_char(key: &str, key_char: Option<&str>, mods: gpui::Modifiers) -> Option<char> {
    rdp_other_char(key, key_char, mods).filter(|c| !c.is_ascii())
}

/// An ASCII character the key makes that the US key does not (AZERTY, Dvorak, AltGr `@`): sent
/// as the scancode of the US key that types it, with Shift when that needs it, so a server
/// without Unicode input types it too. Returns the character; see `ascii_remap_scancode`.
fn rdp_ascii_remap(key: &str, key_char: Option<&str>, mods: gpui::Modifiers) -> Option<char> {
    rdp_other_char(key, key_char, mods).filter(char::is_ascii)
}

/// The scancode (with the extended bit) of the US key that types `ch`, and whether it needs Shift.
fn ascii_remap_scancode(ch: char) -> Option<(u16, bool)> {
    let (code, ext) = keystroke_to_rdp_scancode(&ch.to_ascii_lowercase().to_string())?;
    let shift = ch.is_ascii_uppercase() || "~!@#$%^&*()_+{}|:\"<>?".contains(ch);
    Some((code | if ext { 0x0100 } else { 0 }, shift))
}

/// The Shift, Ctrl and Alt keys in `after` that were not held in `before`: the ones a key press
/// added on its own account.
fn modifiers_added(
    before: &[&'static str],
    after: &HashMap<String, (u32, u16)>,
) -> Vec<&'static str> {
    ["shift", "control", "alt"]
        .into_iter()
        .filter(|n| after.contains_key(*n) && !before.contains(n))
        .collect()
}

/// The names of the modifiers set in `m`.
fn held_modifier_list(m: gpui::Modifiers) -> Vec<&'static str> {
    [("shift", m.shift), ("control", m.control), ("alt", m.alt)]
        .into_iter()
        .filter_map(|(n, on)| on.then_some(n))
        .collect()
}

/// What a key press borrows: the modifiers it added itself, and the ones another key borrowed
/// that this key wants too (rollover: `@` then `#` with Shift passed from one to the other), so
/// Shift stays down until no key that needs it is.
fn borrowed_by_press(
    before: &[&'static str],
    after: &HashMap<String, (u32, u16)>,
    wanted: &[&'static str],
    records: &HashMap<String, Vec<&'static str>>,
) -> Vec<&'static str> {
    let mut out = modifiers_added(before, after);
    for n in wanted {
        if before.contains(n) && !out.contains(n) && records.values().any(|r| r.contains(n)) {
            out.push(n);
        }
    }
    out
}

/// The modifiers a key press added that its release lets go: still down on the server, not held
/// by the person, and not borrowed by another key that is still down (`others`).
fn borrowed_to_release(
    borrowed: &[&'static str],
    pressed: &HashMap<String, (u32, u16)>,
    physical: gpui::Modifiers,
    others: &HashMap<String, Vec<&'static str>>,
) -> Vec<&'static str> {
    borrowed
        .iter()
        .copied()
        .filter(|n| {
            !others.values().any(|r| r.contains(n))
                && pressed.contains_key(*n)
                && !match *n {
                    "shift" => physical.shift,
                    "control" => physical.control,
                    _ => physical.alt,
                }
        })
        .collect()
}

/// The modifier keys held on the server now.
fn held_modifier_names(pressed: &HashMap<String, (u32, u16)>) -> Vec<&'static str> {
    ["shift", "control", "alt"]
        .into_iter()
        .filter(|n| pressed.contains_key(*n))
        .collect()
}

/// The `pressed_keys` entry a key release ends. Usually the key's own name, but a symbol key
/// pressed with Shift is recorded under its shifted name (`|`) and may be released without Shift
/// (`\`): then the entry with the same scancode.
fn held_key_for_release(pressed: &HashMap<String, (u32, u16)>, key: &str) -> Option<String> {
    if pressed.contains_key(key) {
        return Some(key.to_string());
    }
    let (code, ext) = keystroke_to_rdp_scancode(key)?;
    let scancode = code | if ext { 0x0100 } else { 0 };
    pressed
        .iter()
        .find(|(_, held)| held.1 == scancode)
        .map(|(name, _)| name.clone())
}

/// The remote modifier key presses (`(gpui key name, down)`) that bring the keys held in
/// `pressed` in line with `mods`. Only Shift, Ctrl and Alt: the Windows key is not forwarded.
fn modifier_key_changes(
    pressed: &HashMap<String, (u32, u16)>,
    mods: gpui::Modifiers,
) -> Vec<(&'static str, bool)> {
    let mut out = Vec::new();
    for (name, held) in [
        ("shift", mods.shift),
        ("control", mods.control),
        ("alt", mods.alt),
    ] {
        if held != pressed.contains_key(name) {
            out.push((name, held));
        }
    }
    out
}

impl RemoteDesktopView {
    fn on_key_up(&mut self, ev: &KeyUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.flush_owed_releases();
        let ks = &ev.keystroke;
        let held_name = held_key_for_release(&self.pressed_keys, &ks.key);
        let borrowed = held_name
            .as_ref()
            .and_then(|n| self.borrowed_mods.remove(n))
            .unwrap_or_default();
        let recorded = held_name.and_then(|name| self.pressed_keys.remove(&name));
        if !self.can_forward_input(window, cx) || ev.keystroke.modifiers.platform {
            if let Some((keysym, scancode)) = recorded
                && !self.toggles.view_only
                && self.is_connected()
                && let Some(sess) = &self.session
            {
                self.owed_releases
                    .release((keysym, scancode), |k| send_key_release(sess, k));
                self.release_borrowed(&borrowed, ks.modifiers);
                self.ensure_owed_pump(cx);
                cx.stop_propagation();
            }
            return;
        }
        let (keysym, scancode) = recorded.unwrap_or_else(|| {
            let keysym =
                keystroke_to_vnc_keysym(&ks.key, ks.key_char.as_deref(), ks.modifiers.shift)
                    .unwrap_or(0);
            let scancode = keystroke_to_rdp_scancode(&ks.key)
                .map(|(code, ext)| code | if ext { 0x0100 } else { 0 })
                .unwrap_or(0);
            (keysym, scancode)
        });
        if (keysym != 0 || scancode != 0)
            && let Some(sess) = &self.session
        {
            self.owed_releases
                .release((keysym, scancode), |k| send_key_release(sess, k));
            self.release_borrowed(&borrowed, ks.modifiers);
            self.ensure_owed_pump(cx);
            cx.stop_propagation();
        }
    }

    /// Let go of the modifiers a key press added for itself, right after that key (A3-3): the
    /// remote Shift added to type `@` must not stay down for a click that follows.
    fn release_borrowed(&mut self, borrowed: &[&'static str], physical: gpui::Modifiers) {
        let Some(sess) = &self.session else {
            return;
        };
        for name in borrowed_to_release(borrowed, &self.pressed_keys, physical, &self.borrowed_mods)
        {
            if let Some(key) = self.pressed_keys.remove(name) {
                self.owed_releases
                    .release(key, |k| send_key_release(sess, k));
            }
        }
    }

    fn on_mouse_down(&mut self, ev: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.flush_owed_releases();
        if !crate::ui::focus::terminal_accepts_click(window, cx) {
            return;
        }
        let was_focused = self.can_forward_input(window, cx);
        window.focus(&self.focus);
        cx.emit(RemoteDesktopViewEvent::ClaimKeyboard);
        if !was_focused {
            return;
        }
        // A click waits for the release a key still owes the server.
        if !input_allowed(&self.owed_releases, false) {
            self.ensure_owed_pump(cx);
            return;
        }
        self.buttons_held |= button_bit(ev.button);
        if let Some((x, y)) = self.pointer_coords(ev.position) {
            self.last_fb_pos = Some((x, y));
            if let Some(sess) = &self.session {
                sess.try_send(RemoteDesktopCommand::Pointer {
                    x,
                    y,
                    buttons: self.buttons_held,
                });
            }
        }
    }

    fn on_mouse_up(&mut self, ev: &MouseUpEvent, _window: &mut Window, _cx: &mut Context<Self>) {
        let bit = button_bit(ev.button);
        let had_held = (self.buttons_held & bit) != 0;
        self.buttons_held &= !bit;
        if !had_held || self.toggles.view_only || !self.is_connected() {
            return;
        }
        let (x, y) = if let Some((x, y)) = self.pointer_coords(ev.position) {
            self.last_fb_pos = Some((x, y));
            (x, y)
        } else {
            self.release_pointer_pos(None)
        };
        if let Some(sess) = &self.session {
            sess.try_send(RemoteDesktopCommand::Pointer {
                x,
                y,
                buttons: self.buttons_held,
            });
        }
    }

    fn on_mouse_move(&mut self, ev: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.flush_owed_releases();
        if !self.can_forward_input(window, cx) {
            return;
        }
        if let Some((x, y)) = self.pointer_coords(ev.position) {
            self.last_fb_pos = Some((x, y));
            if let Some(sess) = &self.session {
                sess.try_send(RemoteDesktopCommand::Pointer {
                    x,
                    y,
                    buttons: self.buttons_held,
                });
            }
        }
    }

    fn on_scroll_wheel(
        &mut self,
        ev: &ScrollWheelEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_forward_input(window, cx) {
            return;
        }
        // Whole notches only (`WheelAccumulator`): a touchpad's tiny deltas add up first.
        let notches = self.wheel.push(
            ev.delta,
            system_lines_per_notch(),
            std::time::Instant::now(),
        );
        let across = self.wheel_x.push(
            horizontal_as_vertical(ev.delta),
            system_lines_per_notch(),
            std::time::Instant::now(),
        );
        if notches == 0 && across == 0 {
            return;
        }
        if let Some((x, y)) = self.pointer_coords(ev.position) {
            self.last_fb_pos = Some((x, y));
            if let Some(sess) = &self.session {
                for (horizontal, n) in [(false, notches), (true, across)] {
                    if n == 0 {
                        continue;
                    }
                    let wheel_bit = wheel_button_bit(horizontal, n);
                    for _ in 0..n.unsigned_abs() {
                        sess.try_send(RemoteDesktopCommand::Pointer {
                            x,
                            y,
                            buttons: self.buttons_held | wheel_bit,
                        });
                        sess.try_send(RemoteDesktopCommand::Pointer {
                            x,
                            y,
                            buttons: self.buttons_held,
                        });
                    }
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // Render
    // -----------------------------------------------------------------------

    fn bar(&self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let proto = self.plan.protocol.label();
        let name = crate::ui::display::display_text(&self.desktop_name, 48);
        let res = format!("{}x{}", self.fb_size.0, self.fb_size.1);
        let scale_label = if self.toggles.scale_to_fit {
            "Scale: Fit"
        } else {
            "Scale: 1:1"
        };
        let vo_label = if self.toggles.view_only {
            "View-only: On"
        } else {
            "View-only: Off"
        };
        let connected = self.is_connected();
        let is_rdp = self.plan.protocol == RemoteDesktopProtocol::Rdp;
        let eff_clip = self.effective_clipboard_mode();
        let clip_mode_label = match eff_clip {
            RdpClipboardMode::Off => None,
            RdpClipboardMode::Manual => Some("Clip: Manual"),
            RdpClipboardMode::Bidirectional => Some("Clip: Auto"),
        };
        let auto_resize_active = self.toggles.auto_resize && self.resize.is_supported();
        let auto_resize_enabled = self.auto_resize_chip_enabled();
        let auto_resize_reason = auto_resize_unavailable_reason(
            self.plan.protocol,
            connected,
            self.resize.is_supported(),
            self.toggles.view_only,
        );

        type ChipClick =
            Box<dyn Fn(&mut RemoteDesktopView, &mut Window, &mut Context<RemoteDesktopView>)>;
        let chip =
            |id: &'static str, text: String, active: bool, enabled: bool, on_click: ChipClick| {
                div()
                    .id(id)
                    .px(px(7.0))
                    .py(px(2.0))
                    .rounded(px(R_CONTROL))
                    .border_1()
                    .border_color(hsla(if active { p.accent } else { p.border }))
                    .bg(hsla(if active { p.selected } else { p.raised }))
                    .text_color(hsla(if !enabled {
                        p.disabled_fg
                    } else if active {
                        p.selected_text
                    } else {
                        p.text
                    }))
                    .when(enabled, |d| {
                        d.cursor_pointer()
                            .hover(|s| s.bg(hsla(p.hover)))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(move |this, _e, w, cx| on_click(this, w, cx)))
                    })
                    .whitespace_nowrap()
                    .child(text)
            };

        // The strip wraps onto a second row when the pane is narrow: every control stays on screen
        // (A3-4) instead of being cut off at the right edge.
        div()
            .min_h(px(BAR_HEIGHT))
            .w_full()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap_x(px(6.0))
            .gap_y(px(3.0))
            .px(px(8.0))
            .py(px(3.0))
            .bg(hsla(p.panel))
            .border_b_1()
            .border_color(hsla(p.border))
            .text_size(px(T_SMALL))
            .child(
                div()
                    .px(px(6.0))
                    .py(px(1.0))
                    .rounded(px(R_CONTROL))
                    .bg(hsla(p.accent))
                    .text_color(hsla(p.accent_text))
                    .child(proto),
            )
            .when(
                self.plan.tls_accept_self_signed
                    && (self.plan.protocol == RemoteDesktopProtocol::Rdp
                        || self.pin_status.is_some()),
                |d| {
                    let (label, tip) =
                        tls_chip(self.pin_status.as_ref(), &self.plan.host, self.plan.port);
                    d.child(
                        div()
                            .id("rd-tls-chip")
                            .px(px(6.0))
                            .py(px(1.0))
                            .rounded(px(R_CONTROL))
                            .border_1()
                            .border_color(hsla(if tip.is_some() { p.border } else { p.warn }))
                            .text_color(hsla(if tip.is_some() { p.text } else { p.warn }))
                            .child(label)
                            .when_some(tip, |d, tip| {
                                d.tooltip(crate::ui::tooltip::tooltip(tip, *p))
                            }),
                    )
                },
            )
            .when_some(self.security, |d, sec| {
                let (label, tip) = security_chip(sec);
                use nekoterm_core::remote_desktop::NegotiatedSecurity as N;
                let warn = matches!(sec, N::Tls | N::VncPassword | N::VncNone);
                d.child(
                    div()
                        .id("rd-security-chip")
                        .px(px(6.0))
                        .py(px(1.0))
                        .rounded(px(R_CONTROL))
                        .border_1()
                        .border_color(hsla(if warn { p.warn } else { p.border }))
                        .text_color(hsla(if warn { p.warn } else { p.text }))
                        .child(label)
                        .tooltip(crate::ui::tooltip::tooltip(tip, *p)),
                )
            })
            .child(div().text_color(hsla(p.text)).child(name))
            .child(div().text_color(hsla(p.text_dim)).child(res))
            .child(div().flex_1())
            .when_some(clip_mode_label, |d, label| {
                d.child(
                    div()
                        .px(px(5.0))
                        .py(px(1.0))
                        .rounded(px(R_CONTROL))
                        .border_1()
                        .border_color(hsla(p.border))
                        .text_color(hsla(p.text_dim))
                        .child(label),
                )
            })
            .when(!is_rdp || eff_clip != RdpClipboardMode::Off, |d| {
                d.child(chip(
                    "rd-send-clip",
                    "Send clipboard".into(),
                    false,
                    connected && !self.toggles.view_only,
                    Box::new(|this, _w, cx| {
                        if this.send_os_clipboard_to_remote(cx, true) {
                            cx.emit(RemoteDesktopViewEvent::Notice(VNC_LATIN1_NOTE.into()));
                        }
                    }),
                ))
            })
            .when(self.remote_clipboard.is_some(), |d| {
                d.child(chip(
                    "rd-copy-clip",
                    if is_rdp {
                        "Copy remote".into()
                    } else {
                        "Copy remote clipboard".into()
                    },
                    false,
                    true,
                    Box::new(|this, _w, cx| {
                        if let Some(text) = &this.remote_clipboard {
                            this.last_synced_clip_hash = Some(clip_sha256(text));
                            cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                        }
                    }),
                ))
            })
            .when(
                is_rdp && self.remote_image_offered && self.effective_clipboard_images(),
                |d| {
                    d.child(chip(
                        "rd-copy-image",
                        if self.remote_image_pending {
                            "Copying image...".into()
                        } else {
                            "Copy remote image".into()
                        },
                        false,
                        connected && !self.remote_image_pending,
                        Box::new(|this, _w, cx| this.request_remote_clipboard_image(cx)),
                    ))
                },
            )
            .when(
                is_rdp && self.remote_image_saveable.is_some() && self.effective_clipboard_images(),
                |d| {
                    d.child(chip(
                        "rd-save-image",
                        "Save image as...".into(),
                        false,
                        true,
                        Box::new(|this, _w, cx| this.save_remote_clipboard_image(cx)),
                    ))
                },
            )
            .when(is_rdp && self.plan.play_sound, |d| {
                d.child(
                    chip(
                        "rd-audio-mute",
                        if self.audio_muted {
                            "Sound: Muted".into()
                        } else {
                            "Sound: On".into()
                        },
                        !self.audio_muted,
                        true,
                        Box::new(|this, _w, cx| this.toggle_audio_mute(cx)),
                    )
                    .tooltip(crate::ui::tooltip::tooltip(
                        "Remote audio playback (click to mute or unmute)",
                        *p,
                    )),
                )
            })
            .when(!is_rdp, |d| {
                let quality_chip = chip(
                    "rd-vnc-quality",
                    format!("Quality: {}", self.vnc_quality.label()),
                    false,
                    true,
                    Box::new(|this, _w, cx| this.cycle_vnc_quality(cx)),
                )
                .tooltip(crate::ui::tooltip::tooltip(
                    "Picture quality (click to change: Lossless, High, Medium, Low)",
                    *p,
                ));
                #[cfg(feature = "test-hooks")]
                let quality_chip = {
                    let last = Rc::clone(&self.last_rd_btn_pos);
                    quality_chip.relative().child(
                        canvas(
                            |_, _, _| {},
                            move |bounds, _, _, _| {
                                let w = f32::from(bounds.size.width);
                                let h = f32::from(bounds.size.height);
                                if w > 0.0 && h > 0.0 {
                                    let cx = (f32::from(bounds.origin.x) + w * 0.5).round() as i32;
                                    let cy = (f32::from(bounds.origin.y) + h * 0.5).round() as i32;
                                    if last.get() != Some((cx, cy)) {
                                        last.set(Some((cx, cy)));
                                        eprintln!(
                                            "E2E_EVENT rd_btn id=rd-vnc-quality x={cx} y={cy}"
                                        );
                                    }
                                }
                            },
                        )
                        .absolute()
                        .inset_0(),
                    )
                };
                d.child(quality_chip)
            })
            .child(
                chip(
                    "rd-auto-resize",
                    "Auto-resize".into(),
                    auto_resize_active,
                    auto_resize_enabled,
                    Box::new(|this, _w, cx| this.toggle_auto_resize(cx)),
                )
                .when_some(auto_resize_reason, |d, r| {
                    d.tooltip(crate::ui::tooltip::tooltip(r, *p))
                }),
            )
            .child(chip(
                "rd-scale",
                scale_label.into(),
                self.toggles.scale_to_fit,
                true,
                Box::new(|this, _w, cx| this.toggle_scale(cx)),
            ))
            .child(chip(
                "rd-viewonly",
                vo_label.into(),
                self.toggles.view_only,
                true,
                Box::new(|this, _w, cx| {
                    this.set_view_only(!this.toggles.view_only, cx);
                }),
            ))
            .child(chip(
                "rd-cad",
                "Ctrl+Alt+Del".into(),
                false,
                connected && !self.toggles.view_only,
                Box::new(|this, _w, cx| {
                    if !this.toggles.view_only
                        && let Some(s) = &this.session
                    {
                        s.try_send(RemoteDesktopCommand::SendCtrlAltDel);
                    }
                    cx.notify();
                }),
            ))
            // The banner has the Reconnect while the session is down: two on screen was one too many.
            .when(connected, |d| {
                d.child(chip(
                    "rd-reconnect",
                    "Reconnect".into(),
                    false,
                    true,
                    Box::new(|this, w, cx| {
                        if this.down_state.edited() || this.plan.bookmark_id.is_none() {
                            this.down_state.answer_banner(this.down());
                            this.start_or_prompt_password(w, cx);
                        } else {
                            this.mark_reconnect();
                            if this.down() {
                                this.down_state.ask(Instant::now());
                                this.down_state.answer_banner(true);
                            }
                            cx.emit(RemoteDesktopViewEvent::ReconnectRequested);
                            cx.notify();
                        }
                    }),
                ))
            })
            .when(connected, |d| {
                d.child(
                    chip(
                        "rd-disconnect",
                        "Disconnect".into(),
                        false,
                        true,
                        Box::new(|this, w, cx| {
                            this.disconnect_now(w, cx);
                        }),
                    )
                    .tooltip(crate::ui::tooltip::tooltip(
                        "Disconnect: the tab stays so you can Reconnect",
                        *p,
                    )),
                )
            })
            .into_any_element()
    }
}

use gpui::prelude::FluentBuilder as _;

impl Render for RemoteDesktopView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.bound_window != Some(window.window_handle().window_id()) {
            self.rebind_window_subs(window, cx);
        }
        self.drain_retired_images(window);
        if let Some(err) = self.pending_pw_prompt.take() {
            self.open_password_prompt(err, window, cx);
        }
        if matches!(self.phase, Phase::Connected | Phase::Down(_)) && self.current_image.is_some() {
            self.current_image_presented = true;
        }
        if self.fb_dirty {
            self.maybe_start_or_pace_build(cx);
        }
        let p = palette::current(cx);
        let bar = self.bar(&p, cx);

        let body = match &self.phase {
            Phase::NeedPassword {
                field,
                save_checked,
                error,
                ..
            } => {
                field.update(cx, |f, _| f.set_palette(p));
                let can_save = self.can_save_password();
                let save_checked = *save_checked;
                let target = if self.plan.username.is_empty() {
                    self.plan.target()
                } else {
                    format!("{}@{}", self.plan.username, self.plan.target())
                };
                div()
                    .flex_1()
                    .size_full()
                    .flex_center()
                    .bg(hsla(p.bg))
                    .child(
                        div()
                            .w(px(360.0))
                            .p(px(16.0))
                            .bg(hsla(p.raised))
                            .border_1()
                            .border_color(hsla(p.border))
                            .rounded(px(R_CARD))
                            .vbox()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .text_size(px(T_BODY))
                                    .text_color(hsla(p.text))
                                    .child(format!("Password for {target}")),
                            )
                            .child(field.clone())
                            .when_some(error.clone(), |d, e| d.child(message(e, p.danger)))
                            .when_some(
                                crate::lasting_status::keychain_prompt_line(
                                    crate::lasting_status::keychain_reason().as_deref(),
                                ),
                                |d, l| d.child(message(l, p.warn)),
                            )
                            .when(can_save, |d| {
                                d.child(checkbox(
                                    "rd-save-pw",
                                    "Save password",
                                    save_checked,
                                    true,
                                    &p,
                                    cx.listener(|this, _e, _w, cx| {
                                        if let Phase::NeedPassword { save_checked, .. } =
                                            &mut this.phase
                                        {
                                            *save_checked = !*save_checked;
                                        }
                                        cx.notify();
                                    }),
                                ))
                            })
                            .child(
                                div()
                                    .hbox()
                                    .justify_end()
                                    .gap(px(8.0))
                                    .child(Btn::secondary("rd-pw-cancel", "Cancel", &p).on(
                                        cx.listener(|this, _e, _w, cx| {
                                            this.cancel_password_prompt(cx);
                                        }),
                                    ))
                                    .child(Btn::primary("rd-pw-ok", "Connect", &p).on(
                                        cx.listener(|this, _e, w, cx| {
                                            this.submit_password_prompt(w, cx);
                                        }),
                                    )),
                            ),
                    )
                    .into_any_element()
            }
            Phase::Connecting if self.ext_wait.is_some() => {
                let manager = self.ext_wait.as_ref().map_or("", |w| w.manager);
                div()
                    .flex_1()
                    .size_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(8.0))
                    .bg(hsla(p.bg))
                    .text_color(hsla(p.text_dim))
                    .child(format!("Waiting for {manager}..."))
                    .child(
                        Btn::secondary("rd-lookup-cancel", "Cancel", &p)
                            .on(cx.listener(|this, _, _, cx| this.cancel_lookup(cx))),
                    )
                    .into_any_element()
            }
            Phase::Connecting => div()
                .flex_1()
                .size_full()
                .flex_center()
                .bg(hsla(p.bg))
                .text_color(hsla(p.text_dim))
                .child(format!(
                    "Connecting via {} to {}...",
                    self.plan.protocol.label(),
                    self.plan.target()
                ))
                .into_any_element(),
            Phase::Connected | Phase::Down(_) => {
                let img = self.current_image.clone();
                let (fb_w, fb_h) = self.fb_size;
                let scale_to_fit = self.toggles.scale_to_fit;
                let (sx, sy) = self.scroll_offset;
                let bounds_cell = self.canvas_bounds.clone();
                let view_weak = cx.entity().downgrade();
                let bg = hsla(p.bg);
                let frame = canvas(
                    move |bounds, _window, cx| {
                        let prev_size = bounds_cell.get().map(|b| b.size);
                        bounds_cell.set(Some(bounds));
                        if prev_size != Some(bounds.size) {
                            let vw = f32::from(bounds.size.width);
                            let vh = f32::from(bounds.size.height);
                            let weak = view_weak.clone();
                            cx.defer(move |cx| {
                                let _ = weak.update(cx, |this, cx| {
                                    this.schedule_dynamic_resize(vw, vh, cx);
                                });
                            });
                        }
                    },
                    move |bounds, _state, window, _cx| {
                        window.paint_quad(fill(bounds, bg));
                        let Some(img) = img else {
                            return;
                        };
                        let vw = f32::from(bounds.size.width);
                        let vh = f32::from(bounds.size.height);
                        let (rx, ry, rw, rh) = if scale_to_fit {
                            fitted_rect(vw, vh, fb_w, fb_h)
                        } else {
                            (-sx, -sy, f32::from(fb_w), f32::from(fb_h))
                        };
                        window.with_content_mask(Some(gpui::ContentMask { bounds }), |window| {
                            let dest = Bounds::new(
                                point(bounds.origin.x + px(rx), bounds.origin.y + px(ry)),
                                size(px(rw), px(rh)),
                            );
                            let _ = window.paint_image(dest, Corners::default(), img, 0, false);
                        });
                    },
                )
                .size_full();

                let mut area = div()
                    .id("rd-canvas-area")
                    .relative()
                    .flex_1()
                    .size_full()
                    .overflow_hidden()
                    .when(matches!(self.phase, Phase::Connected), |d| {
                        d.on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
                            .on_mouse_down(MouseButton::Middle, cx.listener(Self::on_mouse_down))
                            .on_mouse_down(MouseButton::Right, cx.listener(Self::on_mouse_down))
                            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
                            .on_mouse_up(MouseButton::Middle, cx.listener(Self::on_mouse_up))
                            .on_mouse_up(MouseButton::Right, cx.listener(Self::on_mouse_up))
                            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
                            .on_mouse_up_out(MouseButton::Middle, cx.listener(Self::on_mouse_up))
                            .on_mouse_up_out(MouseButton::Right, cx.listener(Self::on_mouse_up))
                            .on_mouse_move(cx.listener(Self::on_mouse_move))
                            .on_scroll_wheel(cx.listener(Self::on_scroll_wheel))
                    })
                    .child(frame);

                if let Phase::Down(reason) = &self.phase {
                    let reason = reason.clone();
                    let q = self.question(cx);
                    // A window (the edit form, the certificate review) is never drawn in the
                    // pane, whatever the question says.
                    let q_fits = q.is_none_or(|q| q.fits) && !self.window_open();
                    if !q_fits && q.is_some() {
                        let kind = q.map_or(Kind::Disconnected, |q| q.kind);
                        area = area.child(self.question_mark(kind, cx));
                    } else if q_fits {
                        self.banner_shown();
                        let theme = self.theme.clone();
                        let (family, fsize) =
                            (self.settings.font.family.clone(), self.settings.font_size);
                        let banner = self.with_banner(reason, |m| {
                            crate::banner::down_banner(
                                &theme,
                                family,
                                fsize,
                                m,
                                cx,
                                |this: &mut RemoteDesktopView, c, window, cx| {
                                    this.on_banner_click(c, window, cx);
                                },
                            )
                        });
                        area = area.child(banner);
                    }
                }
                area.into_any_element()
            }
        };

        div()
            .id("remote-desktop-view")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key_down))
            .on_key_up(cx.listener(Self::on_key_up))
            .on_modifiers_changed(cx.listener(Self::on_modifiers_changed))
            .size_full()
            .vbox()
            .bg(hsla(p.bg))
            .child(bar)
            .child(body)
    }
}

fn is_rdp_nla_required_msg(lower: &str) -> bool {
    lower.contains("requires credssp")
        || lower.contains("credssp/nla required")
        || lower.contains("requires tls with user authentication")
}

/// The notice shown once when a certificate was pinned just now (a first use). A matched pin
/// says nothing: it is what the user expects.
fn pin_notice(status: &PinStatus) -> Option<String> {
    match status {
        // One brief line: the fingerprint is in the tooltip of the TLS chip (`tls_chip`).
        PinStatus::FirstUse(_) => {
            Some("Certificate pinned. Hover the chip for the fingerprint.".into())
        }
        PinStatus::Matched(_) => None,
    }
}

/// The strip chip for the security the server chose: its text and tooltip.
fn security_chip(
    sec: nekoterm_core::remote_desktop::NegotiatedSecurity,
) -> (&'static str, &'static str) {
    use nekoterm_core::remote_desktop::NegotiatedSecurity as N;
    match sec {
        N::Nla => (
            sec.label(),
            "Network Level Authentication: the server checked your sign-in before the session started, and the password was not sent inside the session.",
        ),
        N::Tls => (
            sec.label(),
            "The server chose plain TLS: your password was sent inside the session instead of being checked first. Set the bookmark's security to NLA only to refuse that.",
        ),
        N::VeNCrypt => (
            sec.label(),
            "The whole session runs inside TLS and the server's certificate was checked (or pinned).",
        ),
        N::VncPassword => (
            sec.label(),
            "The server uses the classic VNC password: a weak check, and nothing in the session is encrypted. Use it only on a network you trust, or turn on VeNCrypt (TLS) in the server.",
        ),
        N::VncNone => (
            sec.label(),
            "The server asks for no login and nothing in the session is encrypted.",
        ),
    }
}

/// The one-time notice for what this connect found compared with the last one: only a drop from
/// NLA to plain TLS is news.
fn security_notice(
    seen: crate::rdp_security::Observation,
    host: &str,
    port: u16,
) -> Option<String> {
    (seen == crate::rdp_security::Observation::Downgraded)
        .then(|| crate::rdp_security::downgrade_notice(host, port))
}

/// The TLS chip of an RDP tab that accepts self-signed certificates: its text, and the tooltip
/// that names the pinned fingerprint. Unverified TLS (no tooltip) only while no pin is known,
/// that is, before the handshake has been checked against the pin store.
fn tls_chip(status: Option<&PinStatus>, host: &str, port: u16) -> (String, Option<String>) {
    match status {
        Some(PinStatus::FirstUse(fp) | PinStatus::Matched(fp)) => (
            "Pinned certificate".into(),
            Some(format!(
                "Pinned when this session started, for {}:{port}: {}. Manage the list in Settings > Security > Advanced > Pinned certificates (RDP, VNC).",
                crate::ui::display::message_text(host),
                crate::ui::display::message_text(fp)
            )),
        ),
        None => ("Unverified TLS".into(), None),
    }
}

fn reason_from_message(protocol: RemoteDesktopProtocol, msg: &str) -> Reason {
    let lower = msg.to_ascii_lowercase();
    if protocol == RemoteDesktopProtocol::Rdp && is_rdp_nla_required_msg(&lower) {
        Reason::RdpNlaRequired
    } else if lower.contains("timed out") {
        Reason::TimedOut
    } else if lower.contains("connection refused") {
        Reason::Refused
    } else if lower.contains("authentication failed") || lower.contains("wrong vnc password") {
        Reason::PasswordRejected
    } else {
        Reason::Other(msg.to_string())
    }
}

/// An I/O error that is the server hanging up (an end of file or a reset), by its words.
fn is_hang_up_msg(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    // Linux and Windows words: "Connection reset by peer", "Broken pipe", and on Windows "An
    // existing connection was forcibly closed by the remote host" (10054) and "An established
    // connection was aborted by the software in your host machine" (10053).
    [
        "unexpected end of file",
        "connection reset",
        "broken pipe",
        "connection aborted",
        "was aborted",
        "forcibly closed",
    ]
    .iter()
    .any(|w| lower.contains(w))
}

fn reason_from_disconnect(
    protocol: RemoteDesktopProtocol,
    reason: &DisconnectReason,
    was_connected: bool,
) -> Reason {
    match reason {
        DisconnectReason::ClientRequested => Reason::Cancelled,
        DisconnectReason::ServerClosed(_) => Reason::ServerClosed,
        DisconnectReason::AuthRequired | DisconnectReason::AuthFailed(_) => {
            Reason::PasswordRejected
        }
        DisconnectReason::TimedOut => Reason::TimedOut,
        DisconnectReason::ConnectionLost(why) => Reason::ConnectionLost(why.clone()),
        DisconnectReason::PinUnreadable(why) => Reason::RdpPinDamaged(why.clone()),
        DisconnectReason::CertRejected {
            fingerprint,
            fault: CertFault::NotTrusted,
            why,
        } => Reason::CertUntrusted {
            fingerprint: fingerprint.clone(),
            why: why.clone(),
        },
        DisconnectReason::CertRejected { fault, why, .. } => Reason::CertRefused {
            fault: *fault,
            why: why.clone(),
        },
        DisconnectReason::CertChanged { old, new } => Reason::RdpCertChanged {
            old: old.clone(),
            new: new.clone(),
        },
        DisconnectReason::Connect(m)
        | DisconnectReason::TlsRejected(m)
        | DisconnectReason::NegotiationFailed(m)
        | DisconnectReason::Protocol(m)
        | DisconnectReason::Io(m)
        | DisconnectReason::Other(m) => {
            let lower = m.to_ascii_lowercase();
            if protocol == RemoteDesktopProtocol::Rdp && is_rdp_nla_required_msg(&lower) {
                Reason::RdpNlaRequired
            } else if lower.contains("timed out") {
                Reason::TimedOut
            } else if lower.contains("connection refused") {
                Reason::Refused
            } else {
                match reason {
                    // Only NekoTerm's own known sentences become a headline; anything else the
                    // server may have supplied stays under Details as the server's.
                    DisconnectReason::NegotiationFailed(t) => {
                        match disconnect::known_setup_sentence(t) {
                            Some(headline) => Reason::SetupFailed {
                                headline,
                                text: t.clone(),
                            },
                            None => Reason::Other(reason.to_string()),
                        }
                    }
                    // The server hung up on a session that had been working: a lost connection,
                    // not a failed one, and not a Rust I/O error to read.
                    DisconnectReason::Io(t) if was_connected && is_hang_up_msg(t) => {
                        Reason::ConnectionLost("The server closed the connection.".into())
                    }
                    _ => Reason::Other(reason.to_string()),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// A1f-1: the once-per-session notice is one short plain line.
    #[test]
    fn the_unicode_input_notice_is_one_brief_line() {
        for clipboard_on in [true, false] {
            let n = unicode_input_unavailable_notice(clipboard_on);
            assert!(!n.contains('\n') && n.len() <= 60, "{n}");
            assert!(n.starts_with("This server can't type that character."));
            assert_eq!(
                n.contains("Paste"),
                clipboard_on,
                "paste is advised only when the clipboard is on: {n}"
            );
        }
    }

    fn lines(y: f32) -> ScrollDelta {
        ScrollDelta::Lines(gpui::point(0.0, y))
    }

    fn pixels(y: f32) -> ScrollDelta {
        ScrollDelta::Pixels(gpui::point(gpui::px(0.0), gpui::px(y)))
    }

    /// One wheel event at the default three lines to a notch, at one fixed moment.
    fn p(w: &mut WheelAccumulator, d: ScrollDelta) -> i32 {
        w.push(d, 3.0, wheel_t0())
    }

    fn wheel_t0() -> std::time::Instant {
        static T0: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        *T0.get_or_init(std::time::Instant::now)
    }

    /// F28: the horizontal axis is counted like the vertical one (a mouse tilt is a whole notch,
    /// a touchpad's fractions add up), and each direction is its own button: 6 is left, 7 right.
    #[test]
    fn horizontal_wheel_notches_pick_buttons_six_and_seven() {
        let h = |x: f32| ScrollDelta::Lines(gpui::point(x, 0.0));
        let mut w = WheelAccumulator::default();
        // gpui: a positive x is a scroll to the left (as a positive y is up).
        assert_eq!(w.push(horizontal_as_vertical(h(3.0)), 3.0, wheel_t0()), 1);
        assert_eq!(w.push(horizontal_as_vertical(h(-6.0)), 3.0, wheel_t0()), -2);
        // Vertical movement alone is nothing for the horizontal counter.
        assert_eq!(
            w.push(horizontal_as_vertical(lines(3.0)), 3.0, wheel_t0()),
            0
        );
        let px_x = ScrollDelta::Pixels(gpui::point(gpui::px(20.0), gpui::px(0.0)));
        assert_eq!(w.push(horizontal_as_vertical(px_x), 3.0, wheel_t0()), 1);
        assert_eq!(wheel_button_bit(false, 1), 0x08);
        assert_eq!(wheel_button_bit(false, -1), 0x10);
        assert_eq!(wheel_button_bit(true, 1), 0x20);
        assert_eq!(wheel_button_bit(true, -1), 0x40);
    }
    /// A1f-2: ten tiny touchpad events were ten notches.
    #[test]
    fn tiny_wheel_events_add_up_to_one_notch() {
        let mut w = WheelAccumulator::default();
        // Windows precision touchpad: many deltas far below one notch (120 units).
        let total: i32 = (0..10).map(|_| p(&mut w, lines(0.05))).sum();
        assert_eq!(total, 0, "half a notch built up is no notch");
        let mut w = WheelAccumulator::default();
        let total: i32 = (0..10).map(|_| p(&mut w, lines(0.375))).sum();
        assert_eq!(
            total, 1,
            "ten events of an eighth of a notch are one notch, not ten"
        );
        let total: i32 = (0..8).map(|_| p(&mut w, lines(-0.375))).sum();
        assert_eq!(total, -1, "a swipe the other way is one notch down");
    }

    #[test]
    fn a_mouse_wheel_click_is_a_notch_and_a_bigger_lines_setting_scrolls_more() {
        let t = wheel_t0();
        // A click reports as many lines as the system setting; it is one notch at any setting.
        for lines_setting in [1.0f32, 2.0, 3.0, 5.0, 10.0] {
            let mut w = WheelAccumulator::default();
            assert_eq!(
                w.push(lines(lines_setting), lines_setting, t),
                1,
                "{lines_setting} lines up"
            );
            assert_eq!(
                w.push(lines(-lines_setting), lines_setting, t),
                -1,
                "{lines_setting} lines down"
            );
        } // The same five lines at the three-line default are 5/3 of a notch, rounded: two.
        assert_eq!(p(&mut WheelAccumulator::default(), lines(5.0)), 2);
        // A fast wheel that reports two clicks at once scrolls two notches.
        assert_eq!(p(&mut WheelAccumulator::default(), lines(6.0)), 2);
        // Never more than a handful from one event.
        assert_eq!(p(&mut WheelAccumulator::default(), lines(3000.0)), 8);
    }

    /// F3: a touchpad event of 40 of the 120 units in a notch is one line at the usual three lines
    /// to a notch. It is not a wheel click: three of them are one notch, not three.
    #[test]
    fn touchpad_sized_events_are_not_a_notch_each() {
        let mut w = WheelAccumulator::default();
        let sent: Vec<i32> = (0..6).map(|_| p(&mut w, lines(1.0))).collect();
        assert_eq!(sent, vec![0, 0, 1, 0, 0, 1], "{sent:?}");
    }

    /// The notch is the system's lines setting: a click is one whole notch whatever it is, and a
    /// quarter of the lines in a notch (a touchpad's 30 of the 120 units) is not a click.
    #[test]
    fn a_click_is_a_whole_notch_of_whatever_the_lines_setting_is() {
        let t = wheel_t0();
        for setting in [1.0f32, 2.0, 4.0, 8.0] {
            let quarter = setting / 4.0;
            let mut w = WheelAccumulator::default();
            assert_eq!(
                w.push(lines(quarter), setting, t),
                0,
                "a quarter at {setting}"
            );
            let sent: i32 = (0..3).map(|_| w.push(lines(quarter), setting, t)).sum();
            assert_eq!(sent, 1, "four quarters at {setting} are one notch");
        }
    }

    #[test]
    fn what_built_up_is_forgotten_after_a_pause() {
        let t = wheel_t0();
        let ms = std::time::Duration::from_millis;
        let mut w = WheelAccumulator::default();
        assert_eq!(w.push(lines(2.0), 3.0, t), 0, "two thirds of a notch");
        assert_eq!(
            w.push(lines(2.0), 3.0, t + ms(500)),
            1,
            "soon after, it adds up"
        );
        // A third of a notch is left over; a pause of a second drops it, so this is not one.
        assert_eq!(w.push(lines(2.0), 3.0, t + ms(1700)), 0);
    }
    #[test]
    fn the_lines_setting_is_used_only_when_it_makes_sense() {
        assert_eq!(lines_per_notch_from_setting(3), 3.0);
        assert_eq!(lines_per_notch_from_setting(1), 1.0);
        assert_eq!(lines_per_notch_from_setting(10), 10.0);
        assert_eq!(lines_per_notch_from_setting(0), 3.0, "no scrolling");
        assert_eq!(
            lines_per_notch_from_setting(u32::MAX),
            3.0,
            "a screen at a time"
        );
        assert!(system_lines_per_notch() >= 1.0);
    }
    #[test]
    fn turning_around_drops_what_was_built_up() {
        let mut w = WheelAccumulator::default();
        assert_eq!(p(&mut w, lines(0.75)), 0);
        assert_eq!(p(&mut w, lines(-0.75)), 0, "a quarter up is forgotten");
        assert_eq!(p(&mut w, lines(-0.75)), 0);
        assert_eq!(p(&mut w, lines(-0.75)), 0);
        assert_eq!(p(&mut w, lines(-0.75)), -1);
    }

    #[test]
    fn pixel_deltas_are_twenty_pixels_to_a_notch_and_zero_or_nan_send_nothing() {
        let mut w = WheelAccumulator::default();
        let total: i32 = (0..16).map(|_| p(&mut w, pixels(5.0))).sum();
        assert_eq!(total, 4, "80 pixels is four notches");
        assert_eq!(p(&mut w, lines(0.0)), 0);
        assert_eq!(p(&mut w, lines(f32::NAN)), 0);
        p(&mut w, pixels(10.0));
        w.reset();
        assert_eq!(p(&mut w, pixels(10.0)), 0, "reset drops the half notch");
    }

    #[test]
    fn a_refused_key_release_is_retried() {
        let mut owed = OwedReleases::default();
        let (shift, ctrl, a) = ((0xffe1, 0x2a), (0xffe3, 0x1d), (0x61, 0x1e));
        // The channel is full: the release is kept, not forgotten.
        let mut sent = Vec::new();
        owed.release(shift, |_| false);
        assert_eq!(owed.len(), 1, "a refused release is owed");
        // Still full at the next input: still owed, and a later release queues behind it.
        owed.release(ctrl, |_| false);
        assert_eq!(owed.len(), 2);
        // Room again: the owed releases go out first, in order, then the new one.
        owed.release(a, |k| {
            sent.push(k);
            true
        });
        assert_eq!(sent, vec![shift, ctrl, a]);
        assert_eq!(owed.len(), 0);
        // A refusal in the middle keeps the rest, in order.
        owed.release(shift, |_| false);
        owed.release(ctrl, |_| false);
        let mut taken = 0;
        owed.retry(|_| {
            taken += 1;
            taken == 1
        });
        assert_eq!(owed.0, vec![ctrl]);
        // The rules around it.
        assert!(input_allowed(&owed, true), "a release always goes");
        assert!(
            !input_allowed(&owed, false),
            "a press waits while one is owed"
        );
        assert!(owed_pump_continues(&owed, true));
        assert!(
            !owed_pump_continues(&owed, false),
            "no session, nothing to send to"
        );
        let mut empty = OwedReleases::default();
        assert!(input_allowed(&empty, false));
        assert!(
            !owed_pump_continues(&empty, true),
            "nothing owed ends the loop"
        );
        empty.owe((1, 1));
        assert!(!input_allowed(&empty, false));
        // A new session starts clean; the list is bounded.
        owed.clear();
        for i in 0..MAX_OWED_RELEASES as u32 + 10 {
            owed.release((i, 0), |_| false);
        }
        assert_eq!(owed.len(), MAX_OWED_RELEASES);
    }

    /// On-screen check before v0.2.0 (Windows, against xrdp): capitals, shifted symbols and
    /// Ctrl+D never reached the server, because gpui on Windows reports Shift, Ctrl and Alt only
    /// as `ModifiersChanged`. The view now presses and releases them from that event.
    /// On-screen check before v0.2.0 (Windows): with Shift held, gpui names the key by its
    /// shifted character ("|", ">", "!"), which had no scancode, so shifted symbols never reached
    /// an RDP server. They map to the key that makes them (US layout, as the rest of the table).
    #[test]
    fn shifted_symbols_map_to_the_key_that_makes_them() {
        for (shifted, base) in [
            ("|", "\\"),
            (">", "."),
            ("<", ","),
            ("?", "/"),
            (":", ";"),
            ("\"", "'"),
            ("~", "`"),
            ("_", "-"),
            ("+", "="),
            ("{", "["),
            ("}", "]"),
            ("!", "1"),
            ("@", "2"),
            ("#", "3"),
            ("$", "4"),
            ("%", "5"),
            ("^", "6"),
            ("&", "7"),
            ("*", "8"),
            ("(", "9"),
            (")", "0"),
        ] {
            assert_eq!(
                keystroke_to_rdp_scancode(shifted),
                keystroke_to_rdp_scancode(base),
                "{shifted}"
            );
            assert!(keystroke_to_rdp_scancode(shifted).is_some(), "{shifted}");
        }
    }

    #[test]
    fn modifier_changes_become_remote_modifier_key_presses() {
        let mut pressed = HashMap::new();
        assert_eq!(
            modifier_key_changes(&pressed, gpui::Modifiers::shift()),
            vec![("shift", true)]
        );
        pressed.insert("shift".to_string(), (0xFFE1, 0x2A));
        assert!(modifier_key_changes(&pressed, gpui::Modifiers::shift()).is_empty());
        assert_eq!(
            modifier_key_changes(&pressed, gpui::Modifiers::control()),
            vec![("shift", false), ("control", true)]
        );
        let all = gpui::Modifiers {
            platform: true,
            ..Default::default()
        };
        assert_eq!(
            modifier_key_changes(&pressed, all),
            vec![("shift", false)],
            "the Windows key is not forwarded"
        );
    }

    /// Review of the modifier fix: while an overlay holds the keyboard, a release still goes
    /// out (or Ctrl stays down on the server), but nothing new is pressed.
    #[test]
    fn modifier_releases_go_out_even_when_input_is_not_forwarded() {
        let mut pressed = HashMap::new();
        pressed.insert("control".to_string(), (0xFFE3, 0x1D));
        assert_eq!(
            modifier_changes_to_send(&pressed, gpui::Modifiers::shift(), false),
            vec![("control", false)]
        );
        assert_eq!(
            modifier_changes_to_send(&pressed, gpui::Modifiers::shift(), true),
            vec![("shift", true), ("control", false)]
        );
    }

    /// Review of the modifier fix: AltGr arrives as Ctrl+Alt. On VNC the character it made is
    /// sent as its own keysym, so Ctrl and Alt must not be held for it; Ctrl+Alt+T keeps them,
    /// and RDP keeps them (a Windows server reads Ctrl+Alt as AltGr).
    #[test]
    fn an_altgr_character_on_vnc_is_sent_without_ctrl_and_alt() {
        let ctrl_alt = gpui::Modifiers {
            control: true,
            alt: true,
            ..Default::default()
        };
        let vnc = RemoteDesktopProtocol::Vnc;
        let got = remote_modifiers_for_key(ctrl_alt, vnc, "q", Some("@"));
        assert!(!got.control && !got.alt);
        assert_eq!(
            remote_modifiers_for_key(ctrl_alt, vnc, "t", Some("t")),
            ctrl_alt
        );
        assert_eq!(remote_modifiers_for_key(ctrl_alt, vnc, "t", None), ctrl_alt);
        // On RDP the character goes as a Unicode event (A3-2), so Ctrl+Alt are up for it too.
        let got = remote_modifiers_for_key(ctrl_alt, RemoteDesktopProtocol::Rdp, "q", Some("@"));
        assert!(!got.control && !got.alt);
    }

    /// F4: an RDP character with no scancode goes as a Unicode key event. Held Ctrl+Alt (AltGr)
    /// would make it Ctrl+Alt+character, so both are up for it, as on VNC; a key with a scancode,
    /// and Ctrl+Alt+a plain key, are left alone.
    #[test]
    fn an_altgr_character_without_a_scancode_on_rdp_is_sent_without_ctrl_and_alt() {
        let ctrl_alt = gpui::Modifiers {
            control: true,
            alt: true,
            ..Default::default()
        };
        let rdp = RemoteDesktopProtocol::Rdp;
        assert!(keystroke_to_rdp_scancode("€").is_none());
        let got = remote_modifiers_for_key(ctrl_alt, rdp, "€", Some("€"));
        assert!(!got.control && !got.alt, "AltGr+e as a euro sign");
        let got = remote_modifiers_for_key(ctrl_alt, rdp, "ł", Some("ł"));
        assert!(!got.control && !got.alt);
        assert_eq!(
            remote_modifiers_for_key(ctrl_alt, rdp, "€", None),
            ctrl_alt,
            "no character, nothing to type"
        );
        let shift_only = gpui::Modifiers {
            shift: true,
            ..Default::default()
        };
        // A3-2: Shift is part of how the character was typed, not held for the Unicode event.
        assert!(!remote_modifiers_for_key(shift_only, rdp, "€", Some("€")).shift);
    }

    /// A1f-8: AltGr arrives as Ctrl+Alt before the key. On VNC the key then releases both again
    /// and sends the character alone, so the server saw Ctrl down, Alt down, Ctrl up, Alt up
    /// (a bare Alt can open a menu). The modifiers change itself must not press them on VNC; the
    /// key decides (`remote_modifiers_for_key`).
    #[test]
    fn vnc_holds_back_ctrl_and_alt_pressed_together_until_a_key_decides() {
        let ctrl_alt = gpui::Modifiers {
            control: true,
            alt: true,
            ..Default::default()
        };
        let none = HashMap::new();
        assert_eq!(
            modifier_changes_on_modifiers_event(&none, ctrl_alt, true),
            vec![],
            "nothing goes out for Ctrl+Alt alone on VNC"
        );
        // Ctrl alone, then Alt joins (two events): Ctrl may already be down, Alt waits.
        let mut ctrl_down = HashMap::new();
        ctrl_down.insert("control".to_string(), (0xFFE3, 0x1D));
        assert_eq!(
            modifier_changes_on_modifiers_event(&ctrl_down, ctrl_alt, true),
            vec![]
        );
        // Each alone, Shift, and every release still go out on VNC.
        assert_eq!(
            modifier_changes_on_modifiers_event(&none, gpui::Modifiers::control(), true),
            vec![("control", true)]
        );
        assert_eq!(
            modifier_changes_on_modifiers_event(&none, gpui::Modifiers::alt(), true),
            vec![("alt", true)]
        );
        let both_and_shift = gpui::Modifiers {
            shift: true,
            ..ctrl_alt
        };
        assert_eq!(
            modifier_changes_on_modifiers_event(&none, both_and_shift, true),
            vec![("shift", true)]
        );
        assert_eq!(
            modifier_changes_on_modifiers_event(&ctrl_down, gpui::Modifiers::default(), true),
            vec![("control", false)]
        );
        // A3-2: RDP holds them back too: AltGr characters go as Unicode events, and a Ctrl+Alt
        // let go without a key between would flash a menu bar on a Windows server.
        assert_eq!(
            modifier_changes_on_modifiers_event(&none, ctrl_alt, true),
            vec![]
        );
    }

    /// On-screen check of the review fixes: gpui on Windows sends `|` with Shift reported up, and
    /// lining up the remote modifiers before the key let go of Shift, so `\` arrived instead.
    #[test]
    fn a_shifted_symbol_keeps_the_remote_shift_down() {
        let none = gpui::Modifiers::default();
        for proto in [RemoteDesktopProtocol::Rdp, RemoteDesktopProtocol::Vnc] {
            assert!(remote_modifiers_for_key(none, proto, "|", Some("|")).shift);
            assert!(remote_modifiers_for_key(none, proto, ">", None).shift);
            assert!(!remote_modifiers_for_key(none, proto, "\\", Some("\\")).shift);
            assert!(!remote_modifiers_for_key(none, proto, "a", Some("a")).shift);
        }
    }

    /// Review of the modifier fix: `|` pressed with Shift, Shift let go, then the key released
    /// arrives as `\`; it must end the `|` entry, or `|` stays down on a VNC server.
    #[test]
    fn a_symbol_key_released_after_shift_ends_its_shifted_entry() {
        let mut pressed = HashMap::new();
        pressed.insert("|".to_string(), (0x7C, 0x2B));
        assert_eq!(held_key_for_release(&pressed, "\\").as_deref(), Some("|"));
        assert_eq!(held_key_for_release(&pressed, "|").as_deref(), Some("|"));
        assert_eq!(held_key_for_release(&pressed, "a"), None);
    }

    fn mods(shift: bool, control: bool, alt: bool) -> gpui::Modifiers {
        gpui::Modifiers {
            shift,
            control,
            alt,
            ..Default::default()
        }
    }

    /// A3-2: gpui names a key by its US position (`'` for the key that types `ä` on a German
    /// keyboard) and puts the character in `key_char`. On RDP that character goes as a Unicode
    /// event; a key that types what the US key types keeps its scancode.
    #[test]
    fn an_rdp_character_that_the_us_key_does_not_type_goes_as_unicode() {
        let none = mods(false, false, false);
        assert_eq!(rdp_other_char("'", Some("ä"), none), Some('ä'));
        assert_eq!(rdp_other_char(";", Some("ö"), none), Some('ö'));
        assert_eq!(rdp_other_char("-", Some("ß"), none), Some('ß'));
        assert_eq!(rdp_other_char("e", Some("€"), none), Some('€'));
        assert_eq!(
            rdp_other_char("'", Some("Ä"), mods(true, false, false)),
            Some('Ä')
        );
        // Windows may name the key by the character.
        assert_eq!(rdp_other_char("ä", Some("ä"), none), Some('ä'));
        // A letter another layout puts on this key.
        assert_eq!(rdp_other_char("y", Some("z"), none), Some('z'));
        // AltGr (Ctrl+Alt on Windows) makes a character: Unicode, not a shortcut.
        assert_eq!(
            rdp_other_char("q", Some("@"), mods(false, true, true)),
            Some('@')
        );
        // What the US key types stays a scancode, with or without Shift.
        for (key, ch) in [
            ("a", "a"),
            ("a", "A"),
            ("1", "!"),
            ("2", "@"),
            ("@", "@"),
            ("[", "{"),
            ("space", " "),
            ("minus", "-"),
            ("/", "?"),
        ] {
            assert_eq!(
                rdp_other_char(key, Some(ch), mods(ch != ch.to_lowercase(), false, false)),
                None,
                "{key} {ch}"
            );
        }
        // No character, a control character, or a shortcut: not text.
        assert_eq!(rdp_other_char("a", None, none), None);
        assert_eq!(rdp_other_char("enter", Some("\n"), none), None);
        assert_eq!(
            rdp_other_char("'", Some("ä"), mods(false, true, false)),
            None
        );
        assert_eq!(
            rdp_other_char("'", Some("ä"), mods(false, false, true)),
            None
        );
        // Two characters (a dead-key result the keyboard sent whole) is not one key.
        assert_eq!(rdp_other_char("'", Some("ab"), none), None);
    }

    /// An ASCII character another layout puts on a key goes as the scancode of the US key that
    /// types it (and its Shift), so a server that ignores Unicode events (xrdp) types it too.
    #[test]
    fn an_ascii_character_from_another_layout_goes_as_a_us_scancode() {
        let none = mods(false, false, false);
        let sh = mods(true, false, false);
        // AZERTY: the key at the US `q` position types `a`, the one at `w` types `z`.
        assert_eq!(rdp_ascii_remap("q", Some("a"), none), Some('a'));
        assert_eq!(ascii_remap_scancode('a'), Some((0x1E, false)));
        assert_eq!(rdp_ascii_remap("q", Some("A"), sh), Some('A'));
        assert_eq!(ascii_remap_scancode('A'), Some((0x1E, true)));
        assert_eq!(rdp_ascii_remap("w", Some("z"), none), Some('z'));
        assert_eq!(ascii_remap_scancode('z'), Some((0x2C, false)));
        // Dvorak: the US `'` key types `q`, the `,` key `w`, the `-` key `[`.
        assert_eq!(rdp_ascii_remap("'", Some("q"), none), Some('q'));
        assert_eq!(ascii_remap_scancode('q'), Some((0x10, false)));
        assert_eq!(rdp_ascii_remap(",", Some("w"), none), Some('w'));
        assert_eq!(rdp_ascii_remap("-", Some("["), none), Some('['));
        assert_eq!(ascii_remap_scancode('['), Some((0x1A, false)));
        // German AltGr+Q is `@`: Shift+2 on the US key.
        assert_eq!(
            rdp_ascii_remap("q", Some("@"), mods(false, true, true)),
            Some('@')
        );
        assert_eq!(ascii_remap_scancode('@'), Some((0x03, true)));
        assert_eq!(ascii_remap_scancode('{'), Some((0x1A, true)));
        // What the US key types stays as it was; a shortcut stays a shortcut; non-ASCII is Unicode.
        assert_eq!(rdp_ascii_remap("a", Some("a"), none), None);
        assert_eq!(
            rdp_ascii_remap("q", Some("a"), mods(false, true, false)),
            None
        );
        assert_eq!(rdp_ascii_remap("'", Some("ä"), none), None);
        assert_eq!(rdp_text_char("'", Some("ä"), none), Some('ä'));
        assert_eq!(rdp_text_char("q", Some("a"), none), None);
        let got = remote_modifiers_for_key(sh, RemoteDesktopProtocol::Rdp, "q", Some("A"));
        assert!(got.shift && !got.control);
    }

    /// A3-2: for such a character no modifier is held on the server (Shift, Ctrl, Alt are part
    /// of how the person typed it, not of the character), and a plain key keeps what it had.
    #[test]
    fn an_rdp_unicode_character_is_typed_without_modifiers() {
        let rdp = RemoteDesktopProtocol::Rdp;
        let got = remote_modifiers_for_key(mods(true, false, false), rdp, "'", Some("Ä"));
        assert!(!got.shift && !got.control && !got.alt);
        // AltGr+Q (`@` on a German keyboard) goes as Shift+2 of the US layout, not as Unicode.
        let got = remote_modifiers_for_key(mods(false, true, true), rdp, "q", Some("@"));
        assert!(got.shift && !got.control && !got.alt);
        let got = remote_modifiers_for_key(mods(false, true, true), rdp, "e", Some("€"));
        assert!(!got.control && !got.alt);
        // A key with a scancode keeps Shift and shortcuts keep Ctrl.
        assert!(remote_modifiers_for_key(mods(true, false, false), rdp, "a", Some("A")).shift);
        assert!(remote_modifiers_for_key(mods(false, true, false), rdp, "c", Some("c")).control);
        assert_eq!(
            remote_modifiers_for_key(mods(false, true, true), rdp, "t", Some("t")),
            mods(false, true, true)
        );
    }

    /// Drives the borrow records the way `on_key_down` and `on_key_up` do, over key sequences.
    struct Borrow {
        pressed: HashMap<String, (u32, u16)>,
        records: HashMap<String, Vec<&'static str>>,
    }

    impl Borrow {
        fn new() -> Self {
            Self {
                pressed: HashMap::new(),
                records: HashMap::new(),
            }
        }
        /// A press of `key` that wants `wanted` held on the server (what `remote_modifiers_for_key`
        /// says). The remote Shift is pressed for it when it is not down yet.
        fn down(&mut self, key: &str, wanted: &[&'static str], held: bool) {
            let before = held_modifier_names(&self.pressed);
            for n in wanted {
                self.pressed.entry((*n).to_string()).or_insert((1, 1));
            }
            self.pressed.insert(key.to_string(), (2, 2));
            if !held {
                let added = borrowed_by_press(&before, &self.pressed, wanted, &self.records);
                if added.is_empty() {
                    self.records.remove(key);
                } else {
                    self.records.insert(key.to_string(), added);
                }
            }
        }
        /// The release of `key`; the modifiers released with it.
        fn up(&mut self, key: &str, physical: gpui::Modifiers) -> Vec<&'static str> {
            let borrowed = self.records.remove(key).unwrap_or_default();
            self.pressed.remove(key);
            let out = borrowed_to_release(&borrowed, &self.pressed, physical, &self.records);
            for n in &out {
                self.pressed.remove(*n);
            }
            out
        }
    }

    /// A3-3 on key repeat: a held `@` repeats without forgetting its Shift, and the release still
    /// lets Shift go.
    #[test]
    fn a_repeating_key_keeps_the_shift_it_borrowed() {
        let none = mods(false, false, false);
        let mut b = Borrow::new();
        b.down("@", &["shift"], false);
        assert_eq!(b.records.get("@"), Some(&vec!["shift"]));
        for _ in 0..5 {
            b.down("@", &["shift"], true);
        }
        assert_eq!(b.records.get("@"), Some(&vec!["shift"]), "kept on repeat");
        assert_eq!(b.up("@", none), vec!["shift"]);
        assert!(b.pressed.is_empty() && b.records.is_empty());
    }

    /// A3-3 with rollover: the next key goes down before the first is up. Shift stays until no key
    /// that needed it is down; a Shift the person holds is never let go.
    #[test]
    fn rollover_keeps_a_borrowed_shift_until_the_last_key_is_up() {
        let none = mods(false, false, false);
        let mut b = Borrow::new();
        b.down("@", &["shift"], false);
        b.down("#", &["shift"], false);
        assert!(b.up("@", none).is_empty(), "# still needs it");
        assert!(b.pressed.contains_key("shift"));
        assert_eq!(b.up("#", none), vec!["shift"]);
        assert!(b.pressed.is_empty());
        // A key that needs no Shift in between does not take it away or hold it.
        b.down("@", &["shift"], false);
        b.down("a", &[], false);
        assert_eq!(b.up("@", none), vec!["shift"]);
        // The person holds Shift: it stays after the key.
        let mut b = Borrow::new();
        b.down("@", &["shift"], false);
        assert!(b.up("@", mods(true, false, false)).is_empty());
    }

    /// A3-3: the modifiers a key press added (Shift for `@`) are the ones its release lets go;
    /// a modifier the person holds, or that was down before, is not touched.
    #[test]
    fn a_modifier_added_for_one_key_is_released_with_that_key() {
        let mut after = HashMap::new();
        after.insert("shift".to_string(), (0xFFE1, 0x2A));
        after.insert("@".to_string(), (0x40, 0x03));
        assert_eq!(modifiers_added(&[], &after), vec!["shift"]);
        assert!(modifiers_added(&["shift"], &after).is_empty());
        let mut pressed = HashMap::new();
        pressed.insert("shift".to_string(), (0xFFE1, 0x2A));
        let none = mods(false, false, false);
        assert_eq!(
            borrowed_to_release(&["shift"], &pressed, none, &HashMap::new()),
            vec!["shift"]
        );
        // The person holds Shift now: it stays.
        assert!(
            borrowed_to_release(
                &["shift"],
                &pressed,
                mods(true, false, false),
                &HashMap::new()
            )
            .is_empty()
        );
        // Already let go by something else: nothing to release twice.
        assert!(borrowed_to_release(&["shift"], &HashMap::new(), none, &HashMap::new()).is_empty());
    }

    /// A3-6, A3-9, A3-11: what a failure says. A certificate the system does not trust offers
    /// the trust button; a refused password does not say "key"; a server that hangs up on a
    /// working session is a lost connection in plain words; a setup sentence is the headline.
    #[test]
    fn failures_are_told_in_plain_words() {
        use DisconnectReason as D;
        let rdp = RemoteDesktopProtocol::Rdp;
        let fp = "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        let rejected = |fault| D::CertRejected {
            fingerprint: fp.into(),
            fault,
            why: "invalid peer certificate: UnknownIssuer".into(),
        };
        // Only a missing trust anchor offers trusting; it shows the fingerprint, as a security case.
        let r = reason_from_disconnect(rdp, &rejected(CertFault::NotTrusted), false);
        assert!(r.shown().accept_cert);
        assert_eq!(r.tone(), disconnect::Tone::Security);
        assert!(r.explain().join(" ").contains(fp));
        assert!(!crate::reconnect::is_retryable_reason(&r));
        for (fault, word) in [
            (CertFault::Expired, "expired"),
            (CertFault::WrongName, "another name"),
            (CertFault::Revoked, "revoked"),
            (CertFault::Invalid, "not valid"),
        ] {
            let r = reason_from_disconnect(rdp, &rejected(fault), false);
            assert!(!r.shown().accept_cert, "{fault:?}");
            assert!(r.headline().contains(word), "{}", r.headline());
            assert!(!crate::reconnect::is_retryable_reason(&r));
        }
        // Another TLS failure is not a certificate question.
        let other = reason_from_disconnect(rdp, &D::TlsRejected("handshake eof".into()), false);
        assert!(!other.shown().accept_cert);
        for proto in [rdp, RemoteDesktopProtocol::Vnc] {
            let p = reason_from_disconnect(proto, &D::AuthFailed("x".into()), false);
            assert_eq!(p.headline(), "Password not accepted");
            assert!(!p.explain().join(" ").to_lowercase().contains("key"));
        }
        let eof = D::Io("I/O error: unexpected end of file".into());
        let lost = reason_from_disconnect(rdp, &eof, true);
        assert_eq!(lost.headline(), "Connection lost");
        assert!(!lost.shown().detail.unwrap_or_default().contains("I/O"));
        assert!(crate::reconnect::is_retryable_reason(&lost));
        // Before it ever worked it stays a failure.
        assert_eq!(
            reason_from_disconnect(rdp, &eof, false).headline(),
            "Connection failed"
        );
        // A known NekoTerm sentence is the headline; the server's own text never is.
        let need =
            D::NegotiationFailed("the server needs a user name; set it in the bookmark".into());
        let s = reason_from_disconnect(RemoteDesktopProtocol::Vnc, &need, false);
        assert_eq!(
            s.headline(),
            "The server needs a user name. Set it in the bookmark."
        );
        let theirs = D::NegotiationFailed("Too many authentication failures; go away".into());
        let t = reason_from_disconnect(RemoteDesktopProtocol::Vnc, &theirs, false);
        assert_eq!(t.headline(), "Connection failed");
        assert!(t.shown().detail.is_some_and(|d| d.contains("go away")));
    }

    /// A hang-up is recognised by its Linux and its Windows words.
    #[test]
    fn a_hang_up_is_told_by_linux_and_windows_words() {
        for m in [
            "I/O error: unexpected end of file",
            "Connection reset by peer (os error 104)",
            "Broken pipe (os error 32)",
            "An existing connection was forcibly closed by the remote host. (os error 10054)",
            "An established connection was aborted by the software in your host machine. (os error 10053)",
        ] {
            assert!(is_hang_up_msg(m), "{m}");
        }
        assert!(!is_hang_up_msg("certificate expired"));
    }

    /// B1-9: the host is checked before the password is asked for. A closed port is a refusal,
    /// a listening one passes, a name that does not resolve says so.
    #[test]
    fn the_reach_check_gives_the_reason_the_connect_would() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let t = Duration::from_secs(5);
        assert_eq!(probe_reach("127.0.0.1", port, t), Ok(()));
        drop(listener);
        assert_eq!(probe_reach("127.0.0.1", port, t), Err(Reason::Refused));
        assert_eq!(
            probe_reach("no-such-host.invalid", 3389, t),
            Err(Reason::HostNotFound)
        );
    }

    /// A3-5: VNC clipboard, both ways by buttons; the notes are one brief line each.
    #[test]
    fn the_vnc_clipboard_notes_fire_only_when_they_help() {
        assert!(!vnc_clipboard_lossy("plain and caf\u{e9}"));
        assert!(vnc_clipboard_lossy("euro \u{20ac}"));
        let h = clip_sha256("abc");
        assert!(vnc_paste_hint_due(Some("abc"), None, false));
        assert!(vnc_paste_hint_due(
            Some("abc"),
            Some(clip_sha256("other")),
            false
        ));
        assert!(
            !vnc_paste_hint_due(Some("abc"), Some(h), false),
            "already sent"
        );
        assert!(!vnc_paste_hint_due(Some("abc"), None, true), "said once");
        assert!(!vnc_paste_hint_due(Some(""), None, false));
        assert!(!vnc_paste_hint_due(None, None, false));
        for n in [VNC_PASTE_HINT, VNC_LATIN1_NOTE] {
            assert!(n.len() <= 60 && !n.contains('\n'), "{n}");
        }
    }

    /// A3-12: the Menu key has a scancode and a keysym.
    #[test]
    fn the_menu_key_is_forwarded() {
        assert_eq!(keystroke_to_rdp_scancode("menu"), Some((0x5D, true)));
        assert_eq!(keystroke_to_vnc_keysym("menu", None, false), Some(0xFF67));
    }

    /// A1f-5: a server that went silent is "Connection lost" (which can be retried), not a
    /// generic failure.
    #[test]
    fn a_silent_server_shows_connection_lost() {
        for proto in [RemoteDesktopProtocol::Rdp, RemoteDesktopProtocol::Vnc] {
            let r = reason_from_disconnect(
                proto,
                &DisconnectReason::ConnectionLost("no data from the server".into()),
                true,
            );
            assert_eq!(r.headline(), "Connection lost");
            assert!(crate::reconnect::is_retryable_reason(&r));
        }
    }

    /// C4: a pin that cannot be read is its own reason (not "Connection failed"), says where to
    /// fix it, and is never retried by itself.
    #[test]
    fn damaged_pin_maps_to_its_own_reason() {
        let why = format!(
            "the stored pin for this host is damaged. Remove it under {}",
            crate::rdp_pins::LIST_NAME
        );
        let r = reason_from_disconnect(
            RemoteDesktopProtocol::Rdp,
            &DisconnectReason::PinUnreadable(why.clone()),
            false,
        );
        assert_eq!(r, Reason::RdpPinDamaged(why));
        assert!(
            r.headline()
                .starts_with("Stored certificate pin cannot be used")
        );
        assert!(r.explain().join(" ").contains("remove the damaged entry"));
        assert!(!crate::reconnect::is_retryable_reason(&r));
        assert!(
            r.shown()
                .detail
                .is_some_and(|d| d.contains("Pinned certificates (RDP, VNC)"))
        );
    }

    /// C3: a first use is announced once with the fingerprint; a matched pin says nothing. The
    /// chip names the pin and reads "Pinned certificate" once the pin store has answered.
    #[test]
    fn the_first_use_notice_and_the_tls_chip_name_the_pin() {
        let fp = "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        // A3-10: one brief line; the fingerprint is in the chip's tooltip.
        let n = pin_notice(&PinStatus::FirstUse(fp.into())).expect("notice");
        assert!(!n.contains('\n') && n.len() <= 60 && !n.contains(fp), "{n}");
        assert_eq!(pin_notice(&PinStatus::Matched(fp.into())), None);
        assert_eq!(tls_chip(None, "h", 1), ("Unverified TLS".into(), None));
        for s in [
            PinStatus::FirstUse(fp.into()),
            PinStatus::Matched(fp.into()),
        ] {
            let (label, tip) = tls_chip(Some(&s), "h", 1);
            assert_eq!(label, "Pinned certificate");
            let tip = tip.expect("tooltip");
            assert!(tip.contains(fp) && tip.contains("h:1"), "{tip}");
        }
    }

    #[test]
    fn the_negotiated_security_is_named_and_only_a_downgrade_is_announced() {
        use crate::rdp_security::Observation as O;
        use nekoterm_core::remote_desktop::NegotiatedSecurity as N;
        let (label, tip) = security_chip(N::Nla);
        assert_eq!(label, "NLA");
        assert!(tip.contains("before the session started"), "{tip}");
        let (label, tip) = security_chip(N::Tls);
        assert_eq!(label, "TLS only");
        assert!(tip.contains("inside the session"), "{tip}");
        assert!(
            security_notice(O::Downgraded, "Win", 3389).is_some_and(|t| t.contains("Win:3389"))
        );
        for o in [O::First, O::Same, O::Upgraded] {
            assert_eq!(security_notice(o, "Win", 3389), None);
        }
    }

    #[test]
    fn a_changed_certificate_is_its_own_reason_and_never_retried_by_itself() {
        let r = reason_from_disconnect(
            RemoteDesktopProtocol::Rdp,
            &DisconnectReason::CertChanged {
                old: "SHA256:old".into(),
                new: "SHA256:new".into(),
            },
            false,
        );
        assert_eq!(
            r,
            Reason::RdpCertChanged {
                old: "SHA256:old".into(),
                new: "SHA256:new".into()
            }
        );
        // The banner's line is short; the fingerprints are in the Review window (the view hands
        // them to it from this reason) and the explanation behind Details.
        let head = r.headline();
        assert!(!head.contains("SHA256"), "{head}");
        assert!(!crate::reconnect::is_retryable_reason(&r));
        // The username goes out in the X.224 request before TLS: only the password is held back.
        let said = r.explain().join(" ");
        assert!(said.contains("No password was sent"), "{said}");
        assert!(said.contains("user name goes out before TLS"), "{said}");
        assert!(!said.contains("no credentials"), "{said}");
    }

    fn rdp_plan(host: &str, port: u16, user: &str, domain: Option<&str>) -> RemoteDesktopPlan {
        let vnc = VncSession::default();
        let mut p = RemoteDesktopPlan::from_vnc("h".into(), None, &vnc, None);
        p.protocol = RemoteDesktopProtocol::Rdp;
        p.host = host.into();
        p.port = port;
        p.username = user.into();
        p.domain = domain.map(str::to_string);
        p
    }

    fn form(host: &str, port: u16, user: &str) -> disconnect::Target {
        disconnect::Target {
            host: host.into(),
            port,
            user: user.into(),
        }
    }

    #[test]
    fn rdp_edit_to_new_host_drops_self_signed_acceptance() {
        let mut old = rdp_plan("a.example", 3389, "alice", None);
        old.tls_accept_self_signed = true;
        for t in [
            form("b.example", 3389, "alice"),
            form("a.example", 3390, "alice"),
        ] {
            assert!(!EditCarry::new(&old, &t).tls_accept_self_signed, "{t:?}");
        }
        // Same host and port: the choice made for that host stays.
        let same = EditCarry::new(&old, &form("a.example", 3389, "bob"));
        assert!(same.tls_accept_self_signed);
    }

    #[test]
    fn rdp_edit_clamps_bidirectional_clipboard_only_on_a_new_target() {
        let mut old = rdp_plan("a.example", 3389, "alice", None);
        old.clipboard_mode = RdpClipboardMode::Bidirectional;
        assert_eq!(
            EditCarry::new(&old, &form("b.example", 3389, "alice")).clipboard_mode,
            RdpClipboardMode::Manual
        );
        assert_eq!(
            EditCarry::new(&old, &form("a.example", 3389, "alice")).clipboard_mode,
            RdpClipboardMode::Bidirectional
        );
    }

    #[test]
    fn rdp_edit_drops_clipboard_images_only_on_a_new_target() {
        let mut old = rdp_plan("a.example", 3389, "alice", None);
        old.clipboard_mode = RdpClipboardMode::Manual;
        old.clipboard_images = true;
        // Changing host or port drops clipboard_images.
        assert!(!EditCarry::new(&old, &form("b.example", 3389, "alice")).clipboard_images);
        assert!(!EditCarry::new(&old, &form("a.example", 3390, "alice")).clipboard_images);
        // Same host and port (even with a different user) keeps clipboard_images.
        assert!(EditCarry::new(&old, &form("a.example", 3389, "bob")).clipboard_images);
    }

    #[test]
    fn rdp_edit_keeps_domain_in_user_field() {
        let old = rdp_plan("a.example", 3389, "alice", Some("CORP"));
        let shown = edit_user_prefill(&old);
        assert_eq!(shown, r"CORP\alice");
        // Submitting the form unchanged keeps the domain and the bare user name.
        let c = EditCarry::new(&old, &form("a.example", 3389, &shown));
        assert_eq!(c.domain.as_deref(), Some("CORP"));
        assert_eq!(c.username, "alice");
        // Typing another domain or removing it is honoured.
        let c = EditCarry::new(&old, &form("a.example", 3389, r"OTHER\alice"));
        assert_eq!(c.domain.as_deref(), Some("OTHER"));
        let c = EditCarry::new(&old, &form("a.example", 3389, "alice"));
        assert_eq!(c.domain, None);
        assert_eq!(c.username, "alice");
        // A plan without a domain shows the plain user name.
        assert_eq!(edit_user_prefill(&rdp_plan("a", 1, "bob", None)), "bob");
    }

    #[test]
    fn rdp_edit_carries_what_the_user_field_shows_to_a_new_host() {
        let old = rdp_plan("a.example", 3389, "alice", Some("CORP"));
        // Untouched, the field shows CORP\alice: that is what goes to the new host.
        let c = EditCarry::new(&old, &form("b.example", 3389, &edit_user_prefill(&old)));
        assert_eq!(c.domain.as_deref(), Some("CORP"));
        assert_eq!(c.username, "alice");
        // Typing the same text again gives the same result; there is no way to lose it by accident.
        let c = EditCarry::new(&old, &form("b.example", 3389, r"CORP\alice"));
        assert_eq!(c.domain.as_deref(), Some("CORP"));
        // Another domain, or none, is what the user typed.
        let c = EditCarry::new(&old, &form("b.example", 3389, r"NEW\alice"));
        assert_eq!(c.domain.as_deref(), Some("NEW"));
        let c = EditCarry::new(&old, &form("b.example", 3389, "alice"));
        assert_eq!(c.domain, None);
    }

    #[test]
    fn rdp_edit_unchanged_field_keeps_the_login_even_with_a_backslash_user() {
        // Domain CORP plus a user name that itself has a backslash: untouched means untouched.
        let old = rdp_plan("a.example", 3389, r"X\alice", Some("CORP"));
        let c = EditCarry::new(&old, &form("a.example", 3389, &edit_user_prefill(&old)));
        assert_eq!(c.username, r"X\alice");
        assert_eq!(c.domain.as_deref(), Some("CORP"));
        assert!(c.keeps_typed_password);
        // A bookmark that stores CORP\alice with no domain: an unchanged submit keeps the password.
        let old = rdp_plan("a.example", 3389, r"CORP\alice", None);
        let c = EditCarry::new(&old, &form("a.example", 3389, &edit_user_prefill(&old)));
        assert!(c.keeps_typed_password);
        assert_eq!(c.domain, None);
        assert_eq!(c.username, r"CORP\alice");
    }

    #[test]
    fn rdp_edit_carries_typed_password_only_to_the_same_target() {
        let old = rdp_plan("a.example", 3389, "alice", Some("CORP"));
        let u = edit_user_prefill(&old);
        assert!(EditCarry::new(&old, &form("a.example", 3389, &u)).keeps_typed_password);
        assert!(!EditCarry::new(&old, &form("b.example", 3389, &u)).keeps_typed_password);
        assert!(!EditCarry::new(&old, &form("a.example", 3390, &u)).keeps_typed_password);
        assert!(!EditCarry::new(&old, &form("a.example", 3389, "bob")).keeps_typed_password);
    }

    #[test]
    fn both_reconnect_paths_give_the_same_credential_outcome() {
        // restart_same keeps the plan; restart (bookmark) swaps in a plan rebuilt from the bookmark.
        let before = rdp_plan("a.example", 3389, "alice", Some("CORP"));
        let rebuilt = rdp_plan("a.example", 3389, "alice", Some("CORP"));
        assert!(typed_password_survives(&before, &before));
        assert!(typed_password_survives(&before, &rebuilt));
        // The same login written two ways is the same target.
        assert!(typed_password_survives(
            &rdp_plan("a.example", 3389, r"CORP\alice", None),
            &before
        ));
        // A bookmark whose saved password was corrected meanwhile uses that password instead.
        let mut saved = rdp_plan("a.example", 3389, "alice", Some("CORP"));
        let store = nekoterm_store::Store::open_in_memory().unwrap();
        store.vault().init("master-password-123").unwrap();
        saved.password = Some(store.lease(store.lock_token(), Zeroizing::new("pw".into())));
        assert!(!typed_password_survives(&before, &saved));
        // A bookmark edited meanwhile to another target does not inherit the typed password.
        for other in [
            rdp_plan("b.example", 3389, "alice", Some("CORP")),
            rdp_plan("a.example", 3390, "alice", Some("CORP")),
            rdp_plan("a.example", 3389, "bob", Some("CORP")),
            rdp_plan("a.example", 3389, "alice", None),
        ] {
            assert!(!typed_password_survives(&before, &other));
        }
        assert_eq!(
            CredentialSource::of(true, true),
            CredentialSource::TypedThisTab
        );
        assert_eq!(CredentialSource::of(false, true), CredentialSource::Saved);
        assert_eq!(CredentialSource::of(false, false), CredentialSource::None);
    }

    #[test]
    fn a_changed_tls_choice_counts_as_a_different_target() {
        let vnc = VncSession {
            host: "h.example".into(),
            ..VncSession::default()
        };
        let a = RemoteDesktopPlan::from_vnc("h".into(), None, &vnc, None);
        let same = RemoteDesktopPlan::from_vnc("h".into(), None, &vnc, None);
        assert!(!rdp_target_changed(&a, false, &same));
        let mut b = RemoteDesktopPlan::from_vnc("h".into(), None, &vnc, None);
        b.tls_accept_self_signed = true;
        assert!(
            rdp_target_changed(&a, false, &b),
            "accepting a self-signed certificate can cure the failure, so the count starts over"
        );
    }

    #[test]
    fn coordinate_mapping_scale_to_fit_and_one_to_one() {
        // 1280x720 (16:9) inside 800x600 viewport -> fitted size 800x450, offset (0, 75)
        let (ox, oy, dw, dh) = fitted_rect(800.0, 600.0, 1280, 720);
        assert!((ox - 0.0).abs() < 0.01);
        assert!((oy - 75.0).abs() < 0.01);
        assert!((dw - 800.0).abs() < 0.01);
        assert!((dh - 450.0).abs() < 0.01);

        // Letterbox margin above image returns None.
        assert_eq!(
            map_viewport_to_fb((400.0, 20.0), (800.0, 600.0), (1280, 720), true, (0.0, 0.0)),
            None
        );
        // Center maps to (640, 360).
        assert_eq!(
            map_viewport_to_fb(
                (400.0, 300.0),
                (800.0, 600.0),
                (1280, 720),
                true,
                (0.0, 0.0)
            ),
            Some((640, 360))
        );
        // 1:1 mode maps directly with scroll offset.
        assert_eq!(
            map_viewport_to_fb(
                (10.0, 20.0),
                (800.0, 600.0),
                (1280, 720),
                false,
                (100.0, 50.0)
            ),
            Some((110, 70))
        );
        // Out of framebuffer bounds in 1:1 returns None.
        assert_eq!(
            map_viewport_to_fb(
                (1300.0, 20.0),
                (1400.0, 800.0),
                (1280, 720),
                false,
                (0.0, 0.0)
            ),
            None
        );
    }

    #[test]
    fn keystroke_to_vnc_keysym_and_rdp_scancode_mappings() {
        assert_eq!(keystroke_to_vnc_keysym("enter", None, false), Some(0xFF0D));
        assert_eq!(keystroke_to_vnc_keysym("delete", None, false), Some(0xFFFF));
        assert_eq!(keystroke_to_vnc_keysym("f5", None, false), Some(0xFFC2));
        assert_eq!(keystroke_to_vnc_keysym("a", Some("A"), true), Some(0x0041));
        assert_eq!(keystroke_to_vnc_keysym("a", None, false), Some(0x0061));
        assert_eq!(
            keystroke_to_vnc_keysym("x", Some("é"), false),
            Some(0x0100_00E9)
        );

        assert_eq!(keystroke_to_rdp_scancode("a"), Some((0x1E, false)));
        assert_eq!(keystroke_to_rdp_scancode("enter"), Some((0x1C, false)));
        assert_eq!(keystroke_to_rdp_scancode("delete"), Some((0x53, true)));
        assert_eq!(keystroke_to_rdp_scancode("up"), Some((0x48, true)));
        assert_eq!(keystroke_to_rdp_scancode("f12"), Some((0x58, false)));
        assert_eq!(keystroke_to_rdp_scancode("unknown-key"), None);
    }

    #[test]
    fn rdp_nla_required_errors_map_to_plain_english_reason() {
        for msg in [
            "Server requires CredSSP/NLA",
            "Server requires TLS with user authentication (CredSSP/NLA)",
            "Negotiation failed: CredSSP/NLA required",
        ] {
            let reason = reason_from_message(RemoteDesktopProtocol::Rdp, msg);
            assert_eq!(reason, Reason::RdpNlaRequired, "{msg}");
            // The line names NLA; what to change is under Details.
            let shown = reason.shown();
            assert!(shown.headline.contains("NLA"));
            let said = shown.explain.join(" ");
            assert!(said.contains("CredSSP/NLA"), "{said}");
            assert!(said.contains("Auto"), "{said}");
            assert!(said.contains("TLS-only"), "{said}");

            // Untrusted VNC error strings mentioning CredSSP must never show the RDP banner.
            assert_eq!(
                reason_from_message(RemoteDesktopProtocol::Vnc, msg),
                Reason::Other(msg.to_string()),
                "VNC must not map {msg} to RdpNlaRequired"
            );
        }

        // CredSSP auth failure maps to PasswordRejected, not RdpNlaRequired.
        assert_eq!(
            reason_from_disconnect(
                RemoteDesktopProtocol::Rdp,
                &DisconnectReason::AuthFailed("CredSSP authentication failed".into()),
                false
            ),
            Reason::PasswordRejected
        );
    }

    #[test]
    fn aligned_resize_target_enforces_bounds_and_even_width() {
        assert_eq!(aligned_resize_target(199.0, 400.0), None);
        assert_eq!(aligned_resize_target(400.0, 199.0), None);
        assert_eq!(aligned_resize_target(1281.7, 721.9), Some((1280, 721)));
        assert_eq!(aligned_resize_target(5000.0, 5000.0), Some((4096, 4096)));
    }

    #[test]
    fn rdp_plan_propagates_security_clipboard_and_resize_and_detects_target_change() {
        let s = RdpSession {
            host: "win.example".into(),
            security_mode: StoreSecurityMode::NlaOnly,
            clipboard_mode: StoreClipboardMode::Bidirectional,
            dynamic_resize: false,
            ..Default::default()
        };
        let p1 = RemoteDesktopPlan::from_rdp("Win".into(), None, &s, None);
        assert_eq!(p1.security_mode, RdpSecurityMode::NlaOnly);
        assert_eq!(p1.clipboard_mode, RdpClipboardMode::Bidirectional);
        assert!(!p1.start_toggles.auto_resize);

        let mut p2 = p1.clone();
        assert!(!rdp_target_changed(&p1, false, &p2));
        p2.security_mode = RdpSecurityMode::Auto;
        assert!(rdp_target_changed(&p1, false, &p2));
    }

    /// L4: flipping a control-strip toggle is not a new target (it used to forgive the failures).
    #[test]
    fn a_session_toggle_change_is_not_a_target_change() {
        let p1 = rdp_plan("a.example", 3389, "alice", None);
        let mut p2 = p1.clone();
        p2.start_toggles = SessionToggles {
            auto_resize: !p1.start_toggles.auto_resize,
            view_only: !p1.start_toggles.view_only,
            scale_to_fit: !p1.start_toggles.scale_to_fit,
        };
        assert!(!rdp_target_changed(&p1, false, &p2));
    }

    use ResizePhase as P;

    fn supported() -> ResizeState {
        let mut r = ResizeState::new();
        r.set_supported(true);
        r
    }

    fn out(id: u64, asked: (u16, u16), result: ResizeResult) -> ResizeOutcome {
        ResizeOutcome { id, asked, result }
    }

    /// Schedule and fire `target`; returns the request id.
    fn ask(r: &mut ResizeState, target: (u16, u16), fb: (u16, u16)) -> u64 {
        assert_eq!(r.want(Some(target), fb, true), Some(target));
        let id = r.fire(target, fb).expect("fired");
        assert_eq!(*r, P::Asked { target, id });
        id
    }

    /// Schedule, fire and have the session send `target` as `sent`; returns the request id.
    fn request(r: &mut ResizeState, target: (u16, u16), fb: (u16, u16), sent: (u16, u16)) -> u64 {
        let id = ask(r, target, fb);
        r.outcome(out(id, target, ResizeResult::Sent { size: sent }));
        assert_eq!(*r, P::Requested { target, sent, id });
        id
    }

    #[test]
    fn resize_state_asks_once_and_declines_a_clamped_size_after_no_answer() {
        let mut r = ResizeState::new();
        assert_eq!(r.want(Some((1600, 1000)), (800, 600), true), None);
        r = supported();
        assert_eq!(r, P::Idle { declined: None });
        // Already the size, or no usable pane size: nothing.
        assert_eq!(r.want(Some((800, 600)), (800, 600), true), None);
        assert_eq!(r.want(None, (800, 600), true), None);
        // Debounce, then give it to the session.
        let p = (1600, 1000);
        assert_eq!(r.want(Some(p), (800, 600), true), Some(p));
        assert_eq!(r.want(Some(p), (800, 600), true), None);
        assert_eq!(r.fire((1500, 1000), (800, 600)), None, "a stale debounce");
        let id = r.fire(p, (800, 600)).expect("fired");
        assert_eq!(r.want(Some(p), (800, 600), true), None);
        r.outcome(out(id, p, ResizeResult::Sent { size: p }));
        assert_eq!(r.want(Some(p), (800, 600), true), None);
        // Clamped resize: not the sent size, so the layout is still waited for.
        r.resized((800, 600), (1280, 800));
        assert_eq!(
            r,
            P::Requested {
                target: p,
                sent: p,
                id
            }
        );
        assert_eq!(r.want(Some(p), (1280, 800), true), None);
        // The session stops waiting: the pane size is declined, not asked again.
        r.outcome(out(id, p, ResizeResult::NoAnswer { size: p }));
        assert_eq!(r, P::Idle { declined: Some(p) });
        assert_eq!(r.want(Some(p), (1280, 800), true), None);
        // A different pane size is asked for.
        assert_eq!(
            r.want(Some((1400, 900)), (1280, 800), true),
            Some((1400, 900))
        );
    }

    /// Review: a `RequestResize` the full command channel refused ends `Cancelled` and nothing
    /// else would ask again (render used to): the refusal re-schedules the wish.
    #[test]
    fn a_refused_resize_request_asks_again() {
        let mut r = supported();
        let a = ask(&mut r, (1600, 1000), (800, 600));
        r.outcome(out(a, (1600, 1000), ResizeResult::Cancelled));
        assert_eq!(
            r.want(Some((1600, 1000)), (800, 600), true),
            Some((1600, 1000)),
            "the state allows a new request"
        );
        let src = include_str!("remote_desktop_view.rs");
        let at = src.find("if !given {").expect("the refused branch");
        let body = &src[at..src.len().min(at + 700)];
        assert!(body.contains("schedule_dynamic_resize"), "{body}");
    }

    #[test]
    fn resize_state_ids_are_new_for_every_request() {
        let mut r = supported();
        let a = ask(&mut r, (1600, 1000), (800, 600));
        r.outcome(out(a, (1600, 1000), ResizeResult::Cancelled));
        let b = ask(&mut r, (1600, 1000), (800, 600));
        assert!(b > a);
        // A reset (new session) keeps counting, so the old session's outcomes never match.
        r.reset();
        r.set_supported(true);
        let c = ask(&mut r, (1600, 1000), (800, 600));
        assert!(c > b);
        r.outcome(out(b, (1600, 1000), ResizeResult::Superseded));
        assert_eq!(
            r,
            P::Asked {
                target: (1600, 1000),
                id: c
            }
        );
    }

    #[test]
    fn resize_state_follows_the_pane_after_a_server_initiated_resize() {
        let p = (1600, 1000);
        let mut r = supported();
        request(&mut r, p, (800, 600), p);
        r.resized((800, 600), p);
        assert_eq!(r, P::Idle { declined: None });
        assert_eq!(r.want(Some(p), p, true), None);
        // The server goes to 1024x768 on its own: the pane size is asked for again.
        r.resized(p, (1024, 768));
        assert_eq!(r.want(Some(p), (1024, 768), true), Some(p));
        // Also after a declined answer: a later server-initiated resize forgets the decline.
        let mut r = ResizeState::at(P::Idle { declined: Some(p) });
        r.resized((1280, 800), (1024, 768));
        assert_eq!(r.want(Some(p), (1024, 768), true), Some(p));
    }

    #[test]
    fn resize_state_server_resize_while_a_request_is_pending() {
        let p = (1600, 1000);
        // During the debounce (nothing given yet): the server's resize is its own, ours still goes.
        let mut r = supported();
        assert_eq!(r.want(Some(p), (800, 600), true), Some(p));
        r.resized((800, 600), (1024, 768));
        assert_eq!(r, P::Scheduled { target: p });
        let id = r.fire(p, (1024, 768)).expect("fired");
        // Given to the session, outcome not back yet: a server resize does not end it.
        r.resized((1024, 768), (1100, 768));
        assert_eq!(r, P::Asked { target: p, id });
        // The server went to exactly the pane size on its own: nothing is sent.
        let mut r = supported();
        assert_eq!(r.want(Some(p), (800, 600), true), Some(p));
        r.resized((800, 600), p);
        assert_eq!(r.fire(p, p), None);
        assert_eq!(r, P::Idle { declined: None });
        // Sent, then a server-initiated resize to another size arrives before our answer: we
        // keep waiting; our answer then ends the request.
        let mut r = supported();
        let id = request(&mut r, p, (800, 600), p);
        r.resized((800, 600), (1024, 768));
        assert_eq!(
            r,
            P::Requested {
                target: p,
                sent: p,
                id
            }
        );
        r.resized((1024, 768), p);
        assert_eq!(r, P::Idle { declined: None });
        assert_eq!(r.want(Some(p), p, true), None);
    }

    #[test]
    fn resize_state_off_cancels_and_unsupported_ends_everything() {
        let p = (1600, 1000);
        let mut r = supported();
        assert_eq!(r.want(Some(p), (800, 600), true), Some(p));
        // Auto-resize off or view-only: a waiting request is dropped and never sent.
        assert_eq!(r.want(Some(p), (800, 600), false), None);
        assert_eq!(r, P::Idle { declined: None });
        assert_eq!(r.fire(p, (800, 600)), None);
        // cancel forgets a declined size, so turning resizing on again asks once more.
        let mut r = ResizeState::at(P::Idle { declined: Some(p) });
        r.cancel();
        assert_eq!(r.want(Some(p), (1280, 800), true), Some(p));
        // Unsupported stays unsupported through every event until the session says otherwise.
        let mut r = ResizeState::at(P::Requested {
            target: p,
            sent: p,
            id: 1,
        });
        r.set_supported(false);
        r.cancel();
        r.resized((800, 600), p);
        r.outcome(out(1, p, ResizeResult::Sent { size: p }));
        assert_eq!(r, P::Unsupported);
        assert_eq!(r.want(Some(p), (800, 600), true), None);
        // A repeated "supported" does not lose a request under way.
        let mut r = ResizeState::at(P::Asked { target: p, id: 1 });
        r.set_supported(true);
        assert_eq!(r, P::Asked { target: p, id: 1 });
    }

    #[test]
    fn resize_state_a_cancel_not_delivered_is_owed_until_delivered() {
        let mut r = supported();
        assert!(!r.cancel_owed());
        r.cancel();
        r.cancel_not_delivered();
        assert!(r.cancel_owed());
        r.cancel_delivered();
        assert!(!r.cancel_owed());
        // A new session owes nothing.
        r.cancel_not_delivered();
        r.reset();
        assert!(!r.cancel_owed());
    }

    /// Every outcome the session can give ends `Asked`; only `Sent`/`InFlight` wait for the
    /// server, and `NoAnswer` ends that wait. Outcomes for another request id change nothing.
    #[test]
    fn resize_state_every_outcome_ends_the_request() {
        let p = (1600, 1000);
        let asked = || ResizeState::at(P::Asked { target: p, id: 5 });
        let cases = [
            (
                ResizeResult::Sent { size: (1598, 1000) },
                P::Requested {
                    target: p,
                    sent: (1598, 1000),
                    id: 5,
                },
            ),
            (
                ResizeResult::InFlight { size: p },
                P::Requested {
                    target: p,
                    sent: p,
                    id: 5,
                },
            ),
            (
                ResizeResult::AlreadyAtSize { size: p },
                P::Idle { declined: None },
            ),
            (
                ResizeResult::AlreadyAtSize { size: (1500, 900) },
                P::Idle { declined: Some(p) },
            ),
            (ResizeResult::Unsupported, P::Unsupported),
            (ResizeResult::ViewOnly, P::Idle { declined: None }),
            (ResizeResult::Superseded, P::Idle { declined: None }),
            (ResizeResult::Cancelled, P::Idle { declined: None }),
            (
                ResizeResult::NoAnswer { size: p },
                P::Idle { declined: Some(p) },
            ),
        ];
        for (result, want) in cases {
            let mut r = asked();
            // Another request id, even with the same size, changes nothing.
            r.outcome(out(4, p, result));
            assert_eq!(r, asked(), "an outcome for another request: {result:?}");
            r.outcome(out(5, p, result));
            assert_eq!(r, want, "{result:?}");
        }
        // A sent layout the server ignores ends with NoAnswer for that request.
        let mut r = ResizeState::at(P::Requested {
            target: p,
            sent: (1598, 1000),
            id: 5,
        });
        r.outcome(out(4, p, ResizeResult::NoAnswer { size: (1598, 1000) }));
        assert!(matches!(r.phase(), P::Requested { .. }), "another request");
        r.outcome(out(5, p, ResizeResult::NoAnswer { size: (1598, 1000) }));
        assert_eq!(r, P::Idle { declined: Some(p) });
    }

    /// Review item 1: a request the core never sends must not leave the state waiting for an
    /// answer, or the next server-initiated resize is read as that answer.
    #[test]
    fn resize_state_a_request_the_core_never_sends_does_not_strand_the_state() {
        // The pane is larger than the server's area limit: the core scales P down to A.
        let (p, a, x) = ((4096, 2400), (3000, 1758), (1024, 768));
        let mut r = supported();
        request(&mut r, p, (800, 600), a);
        r.resized((800, 600), a);
        assert_eq!(r, P::Idle { declined: Some(p) });
        // The user flips View-only on and off: the decline is forgotten and P asked again.
        r.cancel();
        let id = ask(&mut r, p, a);
        // The core aligns P to A, which is the current size, and says so: the request ends.
        r.outcome(out(id, p, ResizeResult::AlreadyAtSize { size: a }));
        assert_eq!(r, P::Idle { declined: Some(p) });
        // Later the server resizes on its own to X.
        r.resized(a, x);
        assert_eq!(
            r.want(Some(p), x, true),
            Some(p),
            "the pane size is asked for after the server moved away"
        );
    }

    /// Review 2 item 1: an outcome for an earlier request of the same size must not end the
    /// current one (pane A -> B -> A while the session had A queued: it reports `Superseded`
    /// for the first A).
    #[test]
    fn resize_state_an_outcome_for_an_earlier_same_size_request_is_ignored() {
        let (a, b) = ((1600, 1000), (1400, 900));
        let mut r = supported();
        let first = ask(&mut r, a, (800, 600));
        assert_eq!(r.want(Some(b), (800, 600), true), Some(b));
        assert_eq!(r.want(Some(a), (800, 600), true), Some(a));
        let second = r.fire(a, (800, 600)).expect("fired");
        let current = r;
        // The session replaced its queued first A with the second A.
        r.outcome(out(first, a, ResizeResult::Superseded));
        assert_eq!(r, current, "the second request is still waiting");
        r.outcome(out(second, a, ResizeResult::Sent { size: a }));
        assert_eq!(
            r,
            P::Requested {
                target: a,
                sent: a,
                id: second
            }
        );
    }

    /// Review 2 item 2: the server's answer to an earlier layout does not end the wait for a
    /// newer one, nor decline the newer pane size.
    #[test]
    fn resize_state_an_answer_to_an_earlier_layout_does_not_end_a_newer_one() {
        let (a, b) = ((1600, 1000), (1400, 900));
        let mut r = supported();
        request(&mut r, a, (800, 600), a);
        assert_eq!(r.want(Some(b), (800, 600), true), Some(b));
        let id = r.fire(b, (800, 600)).expect("fired");
        r.outcome(out(id, b, ResizeResult::Sent { size: b }));
        let waiting = r;
        // The server's resize to A (the answer to the first layout) arrives.
        r.resized((800, 600), a);
        assert_eq!(r, waiting, "still waiting for B");
        r.resized(a, b);
        assert_eq!(r, P::Idle { declined: None });
    }

    /// Review item 3: a reactivation to the same size is not a server-initiated resize.
    #[test]
    fn resize_state_a_same_size_reactivation_keeps_the_decline() {
        let (p, c) = ((1600, 1000), (1280, 800));
        let mut r = supported();
        let id = request(&mut r, p, (800, 600), p);
        r.resized((800, 600), c);
        r.outcome(out(id, p, ResizeResult::NoAnswer { size: p }));
        assert_eq!(r, P::Idle { declined: Some(p) });
        // The server reactivates a second time at the same clamped size.
        r.resized(c, c);
        assert_eq!(r.want(Some(p), c, true), None, "no new request");
    }

    /// Review items 3 and review 2 item 2, proof style. A server that clamps every layout and
    /// answers each with two reactivations: the layout is waited for until `NoAnswer`, then the
    /// pane size is declined, so it gets one request per pane size however long it runs. A server
    /// that also changes size on its own now and then gets at most one more request per real
    /// change.
    #[test]
    fn resize_state_a_clamping_double_reactivating_server_gets_a_bounded_number_of_requests() {
        let (p, c) = ((1600, 1000), (1280, 800));
        for own_change_every in [None, Some(97usize)] {
            let mut r = supported();
            let mut fb = (800, 600);
            let mut sent = 0;
            let mut own_changes = 0;
            for tick in 0..1000usize {
                if let Some(t) = r.want(Some(p), fb, true)
                    && let Some(id) = r.fire(t, fb)
                {
                    sent += 1;
                    r.outcome(out(id, t, ResizeResult::Sent { size: t }));
                    let old = fb;
                    fb = c;
                    r.resized(old, c);
                    r.resized(c, c);
                    // The session's wait ends.
                    r.outcome(out(id, t, ResizeResult::NoAnswer { size: t }));
                }
                if let Some(n) = own_change_every
                    && tick % n == n - 1
                {
                    let old = fb;
                    fb = if fb == c { (1024, 768) } else { c };
                    r.resized(old, fb);
                    own_changes += 1;
                }
            }
            assert!(
                sent <= 1 + own_changes,
                "{sent} requests, {own_changes} own changes"
            );
            if own_change_every.is_none() {
                assert_eq!(sent, 1);
            }
        }
    }

    /// Audit 3 P6: Reconnect keeps the tab's toggles; the banner names each one that differs
    /// from what the bookmark starts with.
    #[test]
    fn the_banner_names_a_toggle_the_bookmark_has_otherwise() {
        let bm = SessionToggles {
            auto_resize: true,
            view_only: false,
            scale_to_fit: true,
        };
        assert!(toggle_difference_notes(bm, bm).is_empty());
        let tab = SessionToggles {
            auto_resize: false,
            view_only: true,
            scale_to_fit: true,
        };
        let notes = toggle_difference_notes(tab, bm);
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert_eq!(
            notes,
            vec![
                "Reconnecting keeps Auto-resize off in this tab (the bookmark has it on)."
                    .to_string(),
                "Reconnecting keeps View only on in this tab (the bookmark has it off)."
                    .to_string(),
            ]
        );
    }

    /// Audit 3 P10: the render function does not advance the resize state or deliver an owed
    /// cancel; those run from events and a timer.
    #[test]
    fn render_does_not_write_the_resize_state() {
        let src = include_str!("remote_desktop_view.rs");
        let at = src
            .find("impl Render for RemoteDesktopView")
            .expect("render impl");
        // The whole impl: it holds `render` and nothing else, up to its closing brace.
        // Either line ending: a Windows checkout has CRLF.
        let close = |pat: &str| src[at..].find(pat).map(|e| at + e);
        let end = match (close("\n}\n"), close("\n}\r\n")) {
            (Some(a), Some(b)) => a.min(b),
            (a, b) => a.or(b).unwrap_or(src.len()),
        };
        let body = &src[at..end];
        assert!(body.len() > 1500, "the scan covers the whole render fn");
        // The one use is the canvas prepaint, which defers it out of the frame on a size change.
        assert_eq!(body.matches("schedule_dynamic_resize").count(), 1);
        let use_at = body.find("schedule_dynamic_resize").unwrap_or(0);
        assert!(body[use_at.saturating_sub(300)..use_at].contains("cx.defer("));
        assert!(!body.contains("deliver_owed_cancel"), "{body}");
    }

    #[test]
    fn auto_resize_chip_says_why_it_cannot_be_used() {
        for proto in [RemoteDesktopProtocol::Rdp, RemoteDesktopProtocol::Vnc] {
            assert!(auto_resize_unavailable_reason(proto, false, true, false).is_some());
            assert!(auto_resize_unavailable_reason(proto, true, true, true).is_some());
            assert_eq!(
                auto_resize_unavailable_reason(proto, true, true, false),
                None
            );
        }
        assert_eq!(
            auto_resize_unavailable_reason(RemoteDesktopProtocol::Rdp, true, false, false),
            Some("Auto-resize: this server does not offer dynamic resize")
        );
        assert_eq!(
            auto_resize_unavailable_reason(RemoteDesktopProtocol::Vnc, true, false, false),
            Some(
                "Auto-resize: this VNC server does not support resizing, refused it, or has more than one screen."
            )
        );
    }

    #[test]
    fn start_toggles_come_from_the_bookmark_for_both_rdp_and_vnc() {
        let r = RdpSession {
            dynamic_resize: false,
            view_only: true,
            scale_to_fit: false,
            ..Default::default()
        };
        let p = RemoteDesktopPlan::from_rdp("w".into(), None, &r, None);
        assert_eq!(p.vnc_quality, VncQuality::High);
        assert_eq!(
            p.start_toggles,
            SessionToggles {
                auto_resize: false,
                view_only: true,
                scale_to_fit: false
            }
        );
        // VNC dynamic_resize defaults to false.
        let v = VncSession {
            view_only: true,
            scale_to_fit: true,
            ..Default::default()
        };
        let p = RemoteDesktopPlan::from_vnc("v".into(), None, &v, None);
        assert_eq!(p.vnc_quality, VncQuality::High);
        assert_eq!(
            p.start_toggles,
            SessionToggles {
                auto_resize: false,
                view_only: true,
                scale_to_fit: true
            }
        );
        // VNC dynamic_resize enabled in bookmark carries into start_toggles.
        let v_on = VncSession {
            dynamic_resize: true,
            ..Default::default()
        };
        let p_on = RemoteDesktopPlan::from_vnc("v".into(), None, &v_on, None);
        assert!(p_on.start_toggles.auto_resize);
    }

    #[test]
    fn from_vnc_reads_quality_leniently_and_cycles_in_order() {
        for (raw, expected) in [
            ("", VncQuality::High),
            ("high", VncQuality::High),
            ("  HIGH ", VncQuality::High),
            ("lossless", VncQuality::Lossless),
            ("Medium", VncQuality::Medium),
            ("low", VncQuality::Low),
            ("future-preset", VncQuality::High),
        ] {
            let v = VncSession {
                quality: raw.into(),
                ..Default::default()
            };
            let p = RemoteDesktopPlan::from_vnc("v".into(), None, &v, None);
            assert_eq!(p.vnc_quality, expected, "raw={raw:?}");
        }
        assert_eq!(next_vnc_quality(VncQuality::Lossless), VncQuality::High);
        assert_eq!(next_vnc_quality(VncQuality::High), VncQuality::Medium);
        assert_eq!(next_vnc_quality(VncQuality::Medium), VncQuality::Low);
        assert_eq!(next_vnc_quality(VncQuality::Low), VncQuality::Lossless);
    }

    #[test]
    fn from_rdp_resolves_gfx_option_using_app_default() {
        const {
            assert!(
                !DEFAULT_RDP_GFX,
                "RDP graphics pipeline stays off by default"
            );
        }

        let default_rdp = RdpSession::default();
        assert_eq!(default_rdp.gfx, None);
        assert_eq!(
            RemoteDesktopPlan::from_rdp("w".into(), None, &default_rdp, None).gfx,
            DEFAULT_RDP_GFX
        );

        let gfx_on = RdpSession {
            gfx: Some(true),
            ..Default::default()
        };
        assert!(RemoteDesktopPlan::from_rdp("w".into(), None, &gfx_on, None).gfx);

        let gfx_off = RdpSession {
            gfx: Some(false),
            ..Default::default()
        };
        assert!(!RemoteDesktopPlan::from_rdp("w".into(), None, &gfx_off, None).gfx);

        let vnc = VncSession::default();
        assert!(!RemoteDesktopPlan::from_vnc("v".into(), None, &vnc, None).gfx);
    }

    #[test]
    fn a_vnc_bookmark_carries_its_tls_choice_into_the_plan() {
        let off = VncSession::default();
        assert!(!RemoteDesktopPlan::from_vnc("v".into(), None, &off, None).tls_accept_self_signed);
        let on = VncSession {
            tls_accept_self_signed: true,
            ..Default::default()
        };
        assert!(RemoteDesktopPlan::from_vnc("v".into(), None, &on, None).tls_accept_self_signed);
    }

    #[test]
    fn clip_sha256_normalizes_crlf_and_sanitizes_for_a_b_a_loop_safety() {
        // CRLF, CR, and LF with bidi/control chars hash identically so Windows OS clipboard
        // round-trips never ping-pong.
        assert_eq!(clip_sha256("hello\r\nworld"), clip_sha256("hello\nworld"));
        assert_eq!(clip_sha256("hello\rworld"), clip_sha256("hello\nworld"));
        assert_eq!(
            clip_sha256("hello\u{202e}\r\nworld\x07"),
            clip_sha256("hello\nworld")
        );
        // Distinct texts hash differently (A -> B -> A must allow A again after B!).
        let ha = clip_sha256("clip-A");
        let hb = clip_sha256("clip-B");
        assert_ne!(ha, hb);
        let mut last_synced: Option<[u8; 32]> = None;
        // Local sends A
        assert_ne!(last_synced, Some(ha));
        last_synced = Some(ha);
        // Remote echoes A -> suppressed
        assert_eq!(last_synced, Some(ha));
        // Remote copies B -> accepted, overwrites single hash
        assert_ne!(last_synced, Some(hb));
        last_synced = Some(hb);
        // Local copies A again -> accepted! (old dual-hash design wrongly suppressed this)
        assert_ne!(last_synced, Some(ha));
        last_synced = Some(ha);
        // Remote copies B again -> accepted!
        assert_ne!(last_synced, Some(hb));
    }
}

#[cfg(all(test, not(windows)))]
mod gpui_tests {
    use super::*;

    fn test_plan(protocol: RemoteDesktopProtocol, bookmark_id: Option<&str>) -> RemoteDesktopPlan {
        RemoteDesktopPlan {
            protocol,
            host: "127.0.0.1".into(),
            port: 1, // closed port; avoids connecting to anything real
            username: if protocol == RemoteDesktopProtocol::Rdp {
                "alice".into()
            } else {
                String::new()
            },
            domain: if protocol == RemoteDesktopProtocol::Rdp {
                Some("CORP".into())
            } else {
                None
            },
            password: None,
            width: 64,
            height: 64,
            tls_accept_self_signed: false,
            security_mode: RdpSecurityMode::Auto,
            clipboard_mode: RdpClipboardMode::Off,
            gfx: false,
            play_sound: false,
            clipboard_images: false,
            vnc_quality: VncQuality::High,
            start_toggles: SessionToggles {
                auto_resize: protocol == RemoteDesktopProtocol::Rdp,
                view_only: false,
                scale_to_fit: true,
            },
            label: "Test Host".into(),
            bookmark_id: bookmark_id.map(str::to_string),
            trust: None,
            terminal: Default::default(),
            notices: Vec::new(),
            private: false,
            external: Default::default(),
        }
    }

    #[gpui::test]
    fn frame_updated_marks_fb_dirty_without_accumulating_retired_images(
        cx: &mut gpui::TestAppContext,
    ) {
        let plan = test_plan(RemoteDesktopProtocol::Vnc, None);
        let view = cx.update(|cx| {
            let mut created = None;
            let _ = cx.open_window(Default::default(), |window, cx| {
                let entity = cx.new(|cx| {
                    RemoteDesktopView::new(
                        plan,
                        TermSettings::default(),
                        Arc::new(Theme::default()),
                        None,
                        window,
                        cx,
                    )
                });
                created = Some(entity.clone());
                entity
            });
            created.unwrap()
        });

        cx.update(|cx| {
            view.update(cx, |v, cx| {
                let _ = v.handle_core_event(
                    CoreEvent::Connected {
                        desktop_name: "Test".into(),
                        width: 64,
                        height: 64,
                        security: None,
                    },
                    cx,
                );
                for _ in 0..10 {
                    let _ = v.handle_core_event(
                        CoreEvent::FrameUpdated {
                            dirty: nekoterm_core::remote_desktop::DirtyRect {
                                x: 0,
                                y: 0,
                                width: 8,
                                height: 8,
                            },
                        },
                        cx,
                    );
                }
                assert!(v.fb_dirty);
                assert!(v.current_image.is_none());
                assert!(v.retired_images.is_empty());
            });
        });
    }

    #[gpui::test]
    fn submit_edit_clears_bookmark_id_and_disables_save_password(cx: &mut gpui::TestAppContext) {
        let mut plan = test_plan(RemoteDesktopProtocol::Rdp, Some("bm-host-a"));
        plan.clipboard_mode = RdpClipboardMode::Bidirectional;
        let (view, win) = cx.update(|cx| {
            let mut created = None;
            let win = cx
                .open_window(Default::default(), |window, cx| {
                    let entity = cx.new(|cx| {
                        RemoteDesktopView::new(
                            plan,
                            TermSettings::default(),
                            Arc::new(Theme::default()),
                            None,
                            window,
                            cx,
                        )
                    });
                    created = Some(entity.clone());
                    entity
                })
                .unwrap();
            (created.unwrap(), win)
        });

        cx.update_window(win.into(), |_, window, cx| {
            view.update(cx, |v, cx| {
                assert!(v.can_save_password());
                assert!(matches!(v.phase, Phase::NeedPassword { .. }));
                v.phase = Phase::Down(Reason::Refused);
                v.open_edit('e', window, cx);
                assert!(v.edit_open());
                v.down_state.edit = Some(EditForm::open(
                    FormKind::Rdp,
                    &["host-b.example".into(), "3390".into(), "bob".into()],
                    'e',
                    |this: &mut RemoteDesktopView, ev, window, cx| {
                        this.on_edit_event(ev, window, cx)
                    },
                    window,
                    cx,
                ));
                v.submit_edit(window, cx);
                assert!(v.is_edited());
                assert_eq!(v.bookmark_id(), None);
                assert_eq!(v.plan.domain, None);
                assert_eq!(v.plan.clipboard_mode, RdpClipboardMode::Manual);
                assert!(!v.can_save_password());
                assert!(matches!(v.phase, Phase::NeedPassword { .. }));
                if let Phase::NeedPassword { save_checked, .. } = &mut v.phase {
                    *save_checked = true;
                }
                v.submit_password_prompt(window, cx);
                assert!(v.pending_save.is_none());
            });
        })
        .unwrap();
    }

    fn open_test_view(
        cx: &mut gpui::TestAppContext,
        plan: RemoteDesktopPlan,
    ) -> (Entity<RemoteDesktopView>, gpui::AnyWindowHandle) {
        cx.update(|cx| {
            let mut created = None;
            let win = cx
                .open_window(Default::default(), |window, cx| {
                    let entity = cx.new(|cx| {
                        RemoteDesktopView::new(
                            plan,
                            TermSettings::default(),
                            Arc::new(Theme::default()),
                            None,
                            window,
                            cx,
                        )
                    });
                    created = Some(entity.clone());
                    entity
                })
                .unwrap();
            (created.unwrap(), win.into())
        })
    }

    #[gpui::test]
    fn restart_keeps_the_typed_password_for_the_same_target_only(cx: &mut gpui::TestAppContext) {
        let (view, win) = open_test_view(cx, test_plan(RemoteDesktopProtocol::Rdp, Some("bm-1")));
        cx.update_window(win, |_, window, cx| {
            view.update(cx, |v, cx| {
                v.phase = Phase::Down(Reason::Refused);
                v.session_password = Some(Zeroizing::new("typed".into()));
                v.restart(
                    test_plan(RemoteDesktopProtocol::Rdp, Some("bm-1")),
                    window,
                    cx,
                );
                assert!(v.session_password.is_some(), "same target keeps it");

                v.phase = Phase::Down(Reason::Refused);
                let mut other = test_plan(RemoteDesktopProtocol::Rdp, Some("bm-1"));
                other.host = "other.example".into();
                v.restart(other, window, cx);
                assert!(v.session_password.is_none(), "another host drops it");
            });
        })
        .unwrap();
    }

    #[gpui::test]
    fn submit_edit_to_a_new_host_does_not_keep_self_signed_acceptance(
        cx: &mut gpui::TestAppContext,
    ) {
        let mut plan = test_plan(RemoteDesktopProtocol::Rdp, None);
        plan.tls_accept_self_signed = true;
        let (view, win) = open_test_view(cx, plan);
        cx.update_window(win, |_, window, cx| {
            view.update(cx, |v, cx| {
                v.phase = Phase::Down(Reason::Refused);
                v.open_edit('e', window, cx);
                v.down_state.edit = Some(EditForm::open(
                    FormKind::Rdp,
                    &["host-b.example".into(), "3389".into(), "alice".into()],
                    'e',
                    |this: &mut RemoteDesktopView, ev, window, cx| {
                        this.on_edit_event(ev, window, cx)
                    },
                    window,
                    cx,
                ));
                v.submit_edit(window, cx);
                assert!(!v.plan.tls_accept_self_signed);
            });
        })
        .unwrap();
    }

    #[gpui::test]
    fn server_clipboard_stores_sanitized_text_without_overwriting_os_clipboard(
        cx: &mut gpui::TestAppContext,
    ) {
        let plan = test_plan(RemoteDesktopProtocol::Vnc, None);
        let view = cx.update(|cx| {
            cx.write_to_clipboard(ClipboardItem::new_string("local-clip".into()));
            let mut created = None;
            let _ = cx.open_window(Default::default(), |window, cx| {
                let entity = cx.new(|cx| {
                    RemoteDesktopView::new(
                        plan,
                        TermSettings::default(),
                        Arc::new(Theme::default()),
                        None,
                        window,
                        cx,
                    )
                });
                created = Some(entity.clone());
                entity
            });
            created.unwrap()
        });

        cx.update(|cx| {
            view.update(cx, |v, cx| {
                let _ = v.handle_core_event(
                    CoreEvent::ServerClipboard("remote\u{202e}\x07text\nline2".into()),
                    cx,
                );
                assert_eq!(v.remote_clipboard.as_deref(), Some("remotetext\nline2"));
            });
            let os_clip = cx
                .read_from_clipboard()
                .and_then(|item| item.text())
                .unwrap_or_default();
            assert_eq!(os_clip, "local-clip");
        });
    }

    #[gpui::test]
    fn unfocused_click_does_not_forward_pointer_and_restart_prompts_rdp(
        cx: &mut gpui::TestAppContext,
    ) {
        let plan = test_plan(RemoteDesktopProtocol::Rdp, Some("bm-1"));
        let (view, win) = cx.update(|cx| {
            let mut created = None;
            let win = cx
                .open_window(Default::default(), |window, cx| {
                    let entity = cx.new(|cx| {
                        RemoteDesktopView::new(
                            plan,
                            TermSettings::default(),
                            Arc::new(Theme::default()),
                            None,
                            window,
                            cx,
                        )
                    });
                    created = Some(entity.clone());
                    entity
                })
                .unwrap();
            (created.unwrap(), win)
        });

        cx.update_window(win.into(), |_, window, cx| {
            view.update(cx, |v, cx| {
                // open_password_prompt should NOT steal focus directly without Root::sync_focus.
                assert!(matches!(v.phase, Phase::NeedPassword { .. }));
                if let Phase::NeedPassword { field, .. } = &v.phase {
                    assert!(!field.read(cx).focus_handle(cx).is_focused(window));
                }

                // restart() with RDP user and password: None must prompt for password too.
                v.phase = Phase::Down(Reason::Cancelled);
                v.restart(
                    test_plan(RemoteDesktopProtocol::Rdp, Some("bm-1")),
                    window,
                    cx,
                );
                assert!(matches!(v.phase, Phase::NeedPassword { .. }));

                // Unfocused Connected pane clicking must claim focus without holding/forwarding button.
                v.phase = Phase::Connected;
                assert!(!v.focus.is_focused(window));
                let ev = MouseDownEvent {
                    button: MouseButton::Left,
                    position: point(px(20.0), px(20.0)),
                    modifiers: Default::default(),
                    click_count: 1,
                    first_mouse: false,
                };
                v.on_mouse_down(&ev, window, cx);
                assert_eq!(v.buttons_held, 0);
            });
        })
        .unwrap();
    }

    #[gpui::test]
    fn g2_edit_to_password_prompt_then_cancel_clears_edit_and_down_state(
        cx: &mut gpui::TestAppContext,
    ) {
        let plan = test_plan(RemoteDesktopProtocol::Rdp, Some("bm-1"));
        let (view, win) = cx.update(|cx| {
            let mut created = None;
            let win = cx
                .open_window(Default::default(), |window, cx| {
                    let entity = cx.new(|cx| {
                        RemoteDesktopView::new(
                            plan,
                            TermSettings::default(),
                            Arc::new(Theme::default()),
                            Some(size(px(200.0), px(120.0))),
                            window,
                            cx,
                        )
                    });
                    created = Some(entity.clone());
                    entity
                })
                .unwrap();
            (created.unwrap(), win)
        });

        cx.update_window(win.into(), |_, window, cx| {
            view.update(cx, |v, cx| {
                v.phase = Phase::Down(Reason::Refused);
                v.down_state.banner_aside = true;
                let old_q = v.question(cx).unwrap();
                assert!(old_q.set_aside);

                // Open edit, then submit edited RDP target -> opens NeedPassword.
                v.open_edit('e', window, cx);
                assert!(v.edit_open());
                v.down_state.edit = Some(EditForm::open(
                    FormKind::Rdp,
                    &["host-c.example".into(), "3389".into(), "alice".into()],
                    'e',
                    |this: &mut RemoteDesktopView, ev, window, cx| {
                        this.on_edit_event(ev, window, cx)
                    },
                    window,
                    cx,
                ));
                v.submit_edit(window, cx);
                assert!(matches!(v.phase, Phase::NeedPassword { .. }));
                assert!(!v.edit_open());
                assert!(v.down_state.edit.is_none());
                assert!(!v.down_state.banner_aside);
                // The answered id of the previous banner survives the start so the window's
                // dialog knows the user answered it, while the active question is gone.
                assert_eq!(v.answered(), Some(old_q.id));
                assert!(v.question(cx).is_none());
                // Focus handles in NeedPassword must only be [self.focus, password_field], never stale EditForm handles.
                assert_eq!(v.handles(cx).len(), 2);

                // Cancel NeedPassword -> fresh Phase::Down with no resurrected EditForm or suppressed question.
                v.on_edit_event(&FieldEvent::Cancel, window, cx); // must be a no-op outside Down
                v.phase = Phase::Down(Reason::Cancelled);
                assert!(!v.edit_open());
                let q = v
                    .question(cx)
                    .expect("small-pane question must not be suppressed");
                assert_ne!(Some(q.id), v.answered());
                assert!(!q.set_aside);
                assert_eq!(v.question_handles(cx).len(), 1);
            });
        })
        .unwrap();
    }

    #[gpui::test]
    fn g3_auth_required_transitions_immediately_and_auth_failed_clears_session_password(
        cx: &mut gpui::TestAppContext,
    ) {
        let mut plan = test_plan(RemoteDesktopProtocol::Vnc, None);
        plan.username = String::new();
        let (view, win) = cx.update(|cx| {
            let mut created = None;
            let win = cx
                .open_window(Default::default(), |window, cx| {
                    let entity = cx.new(|cx| {
                        RemoteDesktopView::new(
                            plan,
                            TermSettings::default(),
                            Arc::new(Theme::default()),
                            None,
                            window,
                            cx,
                        )
                    });
                    created = Some(entity.clone());
                    entity
                })
                .unwrap();
            (created.unwrap(), win)
        });

        cx.update_window(win.into(), |_, window, cx| {
            view.update(cx, |v, cx| {
                // AuthRequired on a background tab must leave Phase::Connecting immediately.
                v.phase = Phase::Connecting;
                let (keep, prompt) = v
                    .handle_core_event(CoreEvent::Disconnected(DisconnectReason::AuthRequired), cx);
                assert!(!keep);
                assert!(prompt);
                assert!(!v.is_live());
                assert!(v.down());
                assert!(v.has_prompt());
                assert!(v.question(cx).is_none());

                // AuthFailed must clear session_password and enter Down(PasswordRejected).
                v.session_password = Some(Zeroizing::new("wrongpw".into()));
                v.phase = Phase::Connecting;
                let (keep, prompt) = v.handle_core_event(
                    CoreEvent::Disconnected(DisconnectReason::AuthFailed(
                        "wrong VNC password".into(),
                    )),
                    cx,
                );
                assert!(!keep);
                assert!(!prompt);
                assert!(v.session_password.is_none());
                assert!(matches!(&v.phase, Phase::Down(Reason::PasswordRejected)));

                // On RDP with no bookmark and AuthFailed, ask_reconnect routes through
                // start_or_prompt_password and opens NeedPassword instead of retrying wrong password.
                v.plan.protocol = RemoteDesktopProtocol::Rdp;
                v.plan.username = "alice".into();
                v.down_state.set_retry_at_for_test(None);
                v.ask_reconnect(window, cx);
                assert!(matches!(v.phase, Phase::NeedPassword { .. }));

                // Locked-vault reconnect: stale leased password is cleared and prompts cleanly.
                let store = nekoterm_store::Store::open_in_memory().unwrap();
                store.vault().init("master-password-123").unwrap();
                let tok = store.lock_token();
                let leased = store.lease(tok, Zeroizing::new("vaultpw".into()));
                store.vault().lock();
                assert!(leased.was_wiped_by_lock());
                v.plan.password = Some(leased);
                v.session_password = None;
                v.phase = Phase::Down(Reason::ServerClosed);
                v.ask_reconnect(window, cx);
                assert!(v.plan.password.is_none());
                assert!(matches!(v.phase, Phase::NeedPassword { .. }));
            });
        })
        .unwrap();
    }

    #[gpui::test]
    fn g4_mouse_up_outside_canvas_and_view_only_release_held_buttons(
        cx: &mut gpui::TestAppContext,
    ) {
        let mut plan = test_plan(RemoteDesktopProtocol::Vnc, None);
        plan.start_toggles.scale_to_fit = false;
        let (view, win) = cx.update(|cx| {
            let mut created = None;
            let win = cx
                .open_window(Default::default(), |window, cx| {
                    let entity = cx.new(|cx| {
                        RemoteDesktopView::new(
                            plan,
                            TermSettings::default(),
                            Arc::new(Theme::default()),
                            None,
                            window,
                            cx,
                        )
                    });
                    created = Some(entity.clone());
                    entity
                })
                .unwrap();
            (created.unwrap(), win)
        });

        cx.update_window(win.into(), |_, window, cx| {
            view.update(cx, |v, cx| {
                let (sess, mut cmd_rx) = RemoteDesktopSession::new_loopback_for_test(
                    RemoteDesktopProtocol::Vnc,
                    100,
                    100,
                )
                .unwrap();
                v.session = Some(sess);
                v.fb_size = (100, 100);
                v.phase = Phase::Connected;
                v.canvas_bounds.set(Some(Bounds::new(
                    point(px(0.0), px(0.0)),
                    size(px(100.0), px(100.0)),
                )));
                window.focus(&v.focus);

                // Mouse down inside framebuffer at (40, 50)
                v.on_mouse_down(
                    &MouseDownEvent {
                        button: MouseButton::Left,
                        position: point(px(40.0), px(50.0)),
                        modifiers: Default::default(),
                        click_count: 1,
                        first_mouse: false,
                    },
                    window,
                    cx,
                );
                assert_eq!(v.buttons_held, 0x01);
                assert_eq!(v.last_fb_pos, Some((40, 50)));
                assert_eq!(
                    cmd_rx.try_recv().unwrap(),
                    RemoteDesktopCommand::Pointer {
                        x: 40,
                        y: 50,
                        buttons: 0x01,
                    }
                );

                // Mouse up outside canvas at (500, 500) -> sends button-up at last_fb_pos (40, 50)
                v.on_mouse_up(
                    &MouseUpEvent {
                        button: MouseButton::Left,
                        position: point(px(500.0), px(500.0)),
                        modifiers: Default::default(),
                        click_count: 1,
                    },
                    window,
                    cx,
                );
                assert_eq!(v.buttons_held, 0);
                assert_eq!(
                    cmd_rx.try_recv().unwrap(),
                    RemoteDesktopCommand::Pointer {
                        x: 40,
                        y: 50,
                        buttons: 0x00,
                    }
                );

                // Hold right button then toggle View-only: On -> button-up sent before SetViewOnly(true)
                v.on_mouse_down(
                    &MouseDownEvent {
                        button: MouseButton::Right,
                        position: point(px(25.0), px(30.0)),
                        modifiers: Default::default(),
                        click_count: 1,
                        first_mouse: false,
                    },
                    window,
                    cx,
                );
                let _ = cmd_rx.try_recv().unwrap();
                v.set_view_only(true, cx);
                assert_eq!(v.buttons_held, 0);
                assert_eq!(
                    cmd_rx.try_recv().unwrap(),
                    RemoteDesktopCommand::Pointer {
                        x: 25,
                        y: 30,
                        buttons: 0x00,
                    }
                );
                // View-only also cancels a resize on the session side (`cancel_resize`).
                assert_eq!(
                    cmd_rx.try_recv().unwrap(),
                    RemoteDesktopCommand::CancelResize
                );
                assert_eq!(
                    cmd_rx.try_recv().unwrap(),
                    RemoteDesktopCommand::SetViewOnly(true)
                );
            });
        })
        .unwrap();
    }

    /// On-screen check before v0.2.0 (Windows, against xrdp): capitals, shifted symbols and
    /// Ctrl+D never reached the server. gpui on Windows reports Shift, Ctrl and Alt only as
    /// `ModifiersChanged`, never as a key press, so the remote side never saw them held.
    #[gpui::test]
    fn modifier_changes_press_and_release_the_remote_modifier_keys(cx: &mut gpui::TestAppContext) {
        let plan = test_plan(RemoteDesktopProtocol::Rdp, Some("bm-1"));
        let (view, win) = cx.update(|cx| {
            let mut created = None;
            let win = cx
                .open_window(Default::default(), |window, cx| {
                    let entity = cx.new(|cx| {
                        RemoteDesktopView::new(
                            plan,
                            TermSettings::default(),
                            Arc::new(Theme::default()),
                            None,
                            window,
                            cx,
                        )
                    });
                    created = Some(entity.clone());
                    entity
                })
                .unwrap();
            (created.unwrap(), win)
        });
        cx.update_window(win.into(), |_, window, cx| {
            view.update(cx, |v, cx| {
                let (sess, mut cmd_rx) = RemoteDesktopSession::new_loopback_for_test(
                    RemoteDesktopProtocol::Rdp,
                    100,
                    100,
                )
                .unwrap();
                v.session = Some(sess);
                v.phase = Phase::Connected;
                window.focus(&v.focus);
                let mods = |m: gpui::Modifiers| gpui::ModifiersChangedEvent {
                    modifiers: m,
                    capslock: gpui::Capslock::default(),
                };
                v.on_modifiers_changed(&mods(gpui::Modifiers::shift()), window, cx);
                assert_eq!(
                    cmd_rx.try_recv().unwrap(),
                    RemoteDesktopCommand::Key {
                        keysym: 0xFFE1,
                        scancode: 0x2A,
                        down: true,
                    }
                );
                // The same state again sends nothing.
                v.on_modifiers_changed(&mods(gpui::Modifiers::shift()), window, cx);
                assert!(cmd_rx.try_recv().is_err());
                // Shift up, Ctrl down.
                v.on_modifiers_changed(&mods(gpui::Modifiers::control()), window, cx);
                let mut got = vec![cmd_rx.try_recv().unwrap(), cmd_rx.try_recv().unwrap()];
                got.sort_by_key(|c| format!("{c:?}"));
                let mut want = vec![
                    RemoteDesktopCommand::Key {
                        keysym: 0xFFE1,
                        scancode: 0x2A,
                        down: false,
                    },
                    RemoteDesktopCommand::Key {
                        keysym: 0xFFE3,
                        scancode: 0x1D,
                        down: true,
                    },
                ];
                want.sort_by_key(|c| format!("{c:?}"));
                assert_eq!(got, want);
                // Focus loss releases the held Ctrl like any held key.
                v.release_held_inputs();
                assert_eq!(
                    cmd_rx.try_recv().unwrap(),
                    RemoteDesktopCommand::Key {
                        keysym: 0xFFE3,
                        scancode: 0x1D,
                        down: false,
                    }
                );
            });
        })
        .unwrap();
    }

    #[gpui::test]
    fn g5_pressed_keys_release_exact_keysym_and_flush_on_focus_out_disconnect_and_restart_guard(
        cx: &mut gpui::TestAppContext,
    ) {
        let plan = test_plan(RemoteDesktopProtocol::Vnc, Some("bm-1"));
        let (view, win) = cx.update(|cx| {
            let mut created = None;
            let win = cx
                .open_window(Default::default(), |window, cx| {
                    let entity = cx.new(|cx| {
                        RemoteDesktopView::new(
                            plan,
                            TermSettings::default(),
                            Arc::new(Theme::default()),
                            None,
                            window,
                            cx,
                        )
                    });
                    created = Some(entity.clone());
                    entity
                })
                .unwrap();
            (created.unwrap(), win)
        });

        cx.update_window(win.into(), |_, window, cx| {
            view.update(cx, |v, cx| {
                let (sess, mut cmd_rx) = RemoteDesktopSession::new_loopback_for_test(
                    RemoteDesktopProtocol::Vnc,
                    100,
                    100,
                )
                .unwrap();
                v.session = Some(sess);
                v.phase = Phase::Connected;
                v.restart_guard.new_attempt();
                window.focus(&v.focus);

                // Press 'a' while Shift is held (keysym 0x0041 = 'A').
                v.on_key_down(
                    &KeyDownEvent {
                        keystroke: gpui::Keystroke {
                            modifiers: gpui::Modifiers::shift(),
                            key: "a".into(),
                            key_char: Some("A".into()),
                        },
                        is_held: false,
                    },
                    window,
                    cx,
                );
                // The key says Shift is held: the remote Shift goes down first.
                assert_eq!(
                    cmd_rx.try_recv().unwrap(),
                    RemoteDesktopCommand::Key {
                        keysym: 0xFFE1,
                        scancode: 0x2A,
                        down: true,
                    }
                );
                assert_eq!(
                    cmd_rx.try_recv().unwrap(),
                    RemoteDesktopCommand::Key {
                        keysym: 0x0041,
                        scancode: 0x1E,
                        down: true,
                    }
                );

                // Release 'a' AFTER Shift was already released -> must still release keysym 0x0041!
                v.on_key_up(
                    &KeyUpEvent {
                        keystroke: gpui::Keystroke {
                            modifiers: gpui::Modifiers::none(),
                            key: "a".into(),
                            key_char: None,
                        },
                    },
                    window,
                    cx,
                );
                assert_eq!(
                    cmd_rx.try_recv().unwrap(),
                    RemoteDesktopCommand::Key {
                        keysym: 0x0041,
                        scancode: 0x1E,
                        down: false,
                    }
                );
                // The Shift this press borrowed for itself (A3-3) is let go with the key, so it is
                // not left down for whatever comes next.
                assert_eq!(
                    cmd_rx.try_recv().unwrap(),
                    RemoteDesktopCommand::Key {
                        keysym: 0xFFE1,
                        scancode: 0x2A,
                        down: false,
                    }
                );
                assert!(v.pressed_keys.is_empty());

                // Press 'b', then simulate focus-out -> flushes down: false for held key.
                v.on_key_down(
                    &KeyDownEvent {
                        keystroke: gpui::Keystroke {
                            modifiers: gpui::Modifiers::none(),
                            key: "b".into(),
                            key_char: Some("b".into()),
                        },
                        is_held: false,
                    },
                    window,
                    cx,
                );
                let _ = cmd_rx.try_recv().unwrap();
                v.release_held_inputs();
                assert_eq!(
                    cmd_rx.try_recv().unwrap(),
                    RemoteDesktopCommand::Key {
                        keysym: 0x0062,
                        scancode: 0x30,
                        down: false,
                    }
                );

                // RestartGuard: live session rejects unauthorized restart, allows one after mark_reconnect.
                let unauth_plan = test_plan(RemoteDesktopProtocol::Vnc, Some("bm-1"));
                v.restart(unauth_plan, window, cx);
                assert!(matches!(v.phase, Phase::Connected));
                v.mark_reconnect();
                let mut next_plan = test_plan(RemoteDesktopProtocol::Vnc, Some("bm-1"));
                next_plan.host = "127.0.0.1".into();
                v.restart(next_plan, window, cx);
                assert!(matches!(v.phase, Phase::Connecting));
                // Second late restart without mark_reconnect is dropped.
                v.phase = Phase::Connected;
                v.restart(
                    test_plan(RemoteDesktopProtocol::Vnc, Some("bm-1")),
                    window,
                    cx,
                );
                assert!(matches!(v.phase, Phase::Connected));

                // disconnect_now clears _poll_task, buttons_held, pressed_keys, remote_clipboard.
                let (sess2, _cmd_rx2) = RemoteDesktopSession::new_loopback_for_test(
                    RemoteDesktopProtocol::Vnc,
                    100,
                    100,
                )
                .unwrap();
                v.session = Some(sess2);
                v.phase = Phase::Connected;
                v.buttons_held = 0x01;
                v.pressed_keys.insert("c".into(), (0x0063, 0x2E));
                v.remote_clipboard = Some("clip".into());
                v._poll_task = Some(cx.spawn(async move |_, _| {}));
                v.disconnect_now(window, cx);
                assert!(v._poll_task.is_none());
                assert_eq!(v.buttons_held, 0);
                assert!(v.pressed_keys.is_empty());
                assert!(v.remote_clipboard.is_none());
                assert!(matches!(v.phase, Phase::Down(Reason::Cancelled)));
            });
        })
        .unwrap();
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn clear_secrets_and_released_lease_prompt_for_password(cx: &mut gpui::TestAppContext) {
        let store = nekoterm_store::Store::open_in_memory().unwrap();
        store.vault().init("master-password-123").unwrap();
        let leased1 = store.lease(store.lock_token(), Zeroizing::new("secret-pw-1".into()));
        assert!(leased1.is_live());

        let mut plan = test_plan(RemoteDesktopProtocol::Rdp, Some("bm-rdp"));
        plan.username = "alice".into();
        plan.password = Some(leased1.clone());

        let (view, win) = cx.update(|cx| {
            let mut created = None;
            let win = cx
                .open_window(Default::default(), |window, cx| {
                    let entity = cx.new(|cx| {
                        RemoteDesktopView::new(
                            plan,
                            TermSettings::default(),
                            Arc::new(Theme::default()),
                            None,
                            window,
                            cx,
                        )
                    });
                    created = Some(entity.clone());
                    entity
                })
                .unwrap();
            (created.unwrap(), win)
        });

        cx.update_window(win.into(), |_, window, cx| {
            view.update(cx, |v, cx| {
                // Calling clear_secrets() on a live Held lease must release it AND clear
                // plan.password so start_or_prompt_password opens NeedPassword instead of
                // attempting an unauthenticated connect.
                v.phase = Phase::Down(Reason::ServerClosed);
                v.session = None;
                v.session_password = None;
                v.clear_secrets(cx);
                assert!(!leased1.is_live());
                assert!(
                    v.plan.password.is_none(),
                    "clear_secrets must clear plan.password"
                );
                v.start_or_prompt_password(window, cx);
                assert!(
                    matches!(v.phase, Phase::NeedPassword { .. }),
                    "start_or_prompt_password must prompt after clear_secrets"
                );

                // Even if a lease was released directly without clearing plan.password,
                // start_or_prompt_password must detect !is_live(), clear it, and prompt.
                let leased2 = store.lease(store.lock_token(), Zeroizing::new("secret-pw-2".into()));
                leased2.release();
                assert!(!leased2.is_live());
                assert!(!leased2.was_wiped_by_lock());
                v.plan.password = Some(leased2);
                v.session = None;
                v.session_password = None;
                v.phase = Phase::Down(Reason::ServerClosed);
                v.start_or_prompt_password(window, cx);
                assert!(v.plan.password.is_none());
                assert!(
                    matches!(v.phase, Phase::NeedPassword { .. }),
                    "start_or_prompt_password must prompt when leased password is no longer live"
                );
            });
        })
        .unwrap();
    }

    #[gpui::test]
    fn rdp_resized_and_clipboard_safety_gates(cx: &mut gpui::TestAppContext) {
        // 1. Bidirectional RDP clipboard syncs sanitized text, prevents ping-pong, and clears on lock.
        let mut plan = test_plan(RemoteDesktopProtocol::Rdp, None);
        plan.clipboard_mode = RdpClipboardMode::Bidirectional;
        let (view, win) = cx.update(|cx| {
            cx.write_to_clipboard(ClipboardItem::new_string("initial-local".into()));
            let mut created = None;
            let win = cx
                .open_window(Default::default(), |window, cx| {
                    let entity = cx.new(|cx| {
                        RemoteDesktopView::new(
                            plan,
                            TermSettings::default(),
                            Arc::new(Theme::default()),
                            None,
                            window,
                            cx,
                        )
                    });
                    created = Some(entity.clone());
                    entity
                })
                .unwrap();
            (created.unwrap(), win)
        });

        cx.update_window(win.into(), |_, _window, cx| {
            view.update(cx, |v, cx| {
                let (sess, mut cmd_rx) = RemoteDesktopSession::new_loopback_for_test(
                    RemoteDesktopProtocol::Rdp,
                    800,
                    600,
                )
                .unwrap();
                v.session = Some(sess);
                v.phase = Phase::Connected;
                v.buttons_held = 0x01;
                v.pressed_keys.insert("a".into(), (0x61, 0x1E));
                v.last_fb_pos = Some((10, 20));
                v.scroll_offset = (30.0, 40.0);
                v.resize = ResizeState::at(ResizePhase::Requested {
                    target: (1600, 1000),
                    sent: (1600, 1000),
                    id: 1,
                });

                // CoreEvent::Resized updates fb_size, marks dirty, clears held input/pointer/scroll.
                // A clamped size keeps the layout waited for; the session's NoAnswer then declines
                // the pane size so server-clamped dimensions don't loop.
                let _ = v.handle_core_event(
                    CoreEvent::Resized {
                        width: 1440,
                        height: 900,
                    },
                    cx,
                );
                assert_eq!(v.fb_size, (1440, 900));
                assert!(v.fb_dirty);
                assert_eq!(v.buttons_held, 0);
                assert!(v.pressed_keys.is_empty());
                // The session goes on, so the server is told the button and key are up.
                assert_eq!(
                    cmd_rx.try_recv().unwrap(),
                    RemoteDesktopCommand::Pointer {
                        x: 10,
                        y: 20,
                        buttons: 0
                    }
                );
                assert_eq!(
                    cmd_rx.try_recv().unwrap(),
                    RemoteDesktopCommand::Key {
                        keysym: 0x61,
                        scancode: 0x1E,
                        down: false
                    }
                );
                assert_eq!(v.last_fb_pos, None);
                assert_eq!(v.scroll_offset, (0.0, 0.0));
                assert!(matches!(v.resize.phase(), ResizePhase::Requested { .. }));
                let _ = v.handle_core_event(
                    CoreEvent::ResizeOutcome(ResizeOutcome {
                        id: 1,
                        asked: (1600, 1000),
                        result: ResizeResult::NoAnswer { size: (1600, 1000) },
                    }),
                    cx,
                );
                assert_eq!(
                    v.resize,
                    ResizePhase::Idle {
                        declined: Some((1600, 1000))
                    }
                );

                // DynamicResizeSupported updates support state.
                let _ = v.handle_core_event(CoreEvent::DynamicResizeSupported(true), cx);
                assert!(v.resize.is_supported());

                // set_view_only(true) cancels a pending resize and forgets the declined size.
                v.set_view_only(true, cx);
                assert!(v._resize_task.is_none());
                assert_eq!(v.resize, ResizePhase::Idle { declined: None });
                v.set_view_only(false, cx);
                // Drain SetViewOnly commands from loopback queue.
                while cmd_rx.try_recv().is_ok() {}

                // Incoming server clipboard writes sanitized text to OS clipboard in Bidirectional mode.
                let _ =
                    v.handle_core_event(CoreEvent::ServerClipboard("from-rdp\u{202e}!".into()), cx);
                assert_eq!(v.remote_clipboard.as_deref(), Some("from-rdp!"));
                assert_eq!(
                    cx.read_from_clipboard().and_then(|i| i.text()).as_deref(),
                    Some("from-rdp!")
                );

                // Focus-in with the same received clipboard (even with CRLF!) MUST NOT echo back.
                cx.write_to_clipboard(ClipboardItem::new_string("from-rdp!".into()));
                v.on_pane_focus_in(cx);
                assert!(cmd_rx.try_recv().is_err());

                // A -> B -> A round-trip: send B ("fresh-local"), then copy A ("from-rdp!") again -> MUST sync!
                cx.write_to_clipboard(ClipboardItem::new_string("fresh-local\r\nline2".into()));
                v.toggles.view_only = true;
                v.on_pane_focus_in(cx);
                assert!(cmd_rx.try_recv().is_err());

                v.toggles.view_only = false;
                v.on_pane_focus_in(cx);
                assert_eq!(
                    cmd_rx.try_recv().unwrap(),
                    RemoteDesktopCommand::ClientClipboard("fresh-local\r\nline2".into())
                );
                // Server echoing back normalized LF version does NOT overwrite OS clipboard.
                let _ = v
                    .handle_core_event(CoreEvent::ServerClipboard("fresh-local\nline2".into()), cx);
                // Returning to A ("from-rdp!") MUST send again!
                cx.write_to_clipboard(ClipboardItem::new_string("from-rdp!".into()));
                v.on_pane_focus_in(cx);
                assert_eq!(
                    cmd_rx.try_recv().unwrap(),
                    RemoteDesktopCommand::ClientClipboard("from-rdp!".into())
                );

                // Private tab clamps Bidirectional -> Manual and never auto-writes OS clipboard.
                v.plan.private = true;
                assert_eq!(v.effective_clipboard_mode(), RdpClipboardMode::Manual);
                let _ =
                    v.handle_core_event(CoreEvent::ServerClipboard("private-remote".into()), cx);
                assert_eq!(v.remote_clipboard.as_deref(), Some("private-remote"));
                assert_eq!(
                    cx.read_from_clipboard().and_then(|i| i.text()).as_deref(),
                    Some("from-rdp!")
                );

                // clear_secrets wipes clipboard buffer and synced hash.
                v.clear_secrets(cx);
                assert!(v.remote_clipboard.is_none());
                assert!(v.last_synced_clip_hash.is_none());
            });
        })
        .unwrap();
    }

    /// A connected view on a loopback session (commands land in the returned receiver).
    fn connect_loopback(
        v: &mut RemoteDesktopView,
        fb: (u16, u16),
    ) -> tokio::sync::mpsc::Receiver<RemoteDesktopCommand> {
        let (sess, rx) =
            RemoteDesktopSession::new_loopback_for_test(v.plan.protocol, fb.0, fb.1).unwrap();
        // Detach the event stream of the real connection attempt `new` started.
        v._poll_task = None;
        v.session = Some(sess);
        v.session_gen = v.session_gen.wrapping_add(1);
        v.phase = Phase::Connected;
        v.fb_size = fb;
        rx
    }

    fn resize_requests(
        rx: &mut tokio::sync::mpsc::Receiver<RemoteDesktopCommand>,
    ) -> Vec<(u16, u16)> {
        let mut out = Vec::new();
        while let Ok(c) = rx.try_recv() {
            if let RemoteDesktopCommand::RequestResize { width, height, .. } = c {
                out.push((width, height));
            }
        }
        out
    }

    /// L4: the toggles belong to the tab. A Reconnect that brings a fresh plan from the bookmark
    /// keeps what the strip shows, and so does Edit and retry.
    #[gpui::test]
    fn session_toggles_survive_reconnect_and_edit_and_retry(cx: &mut gpui::TestAppContext) {
        let plan = test_plan(RemoteDesktopProtocol::Rdp, Some("bm-1"));
        let (view, win) = open_test_view(cx, plan);
        cx.update_window(win, |_, window, cx| {
            view.update(cx, |v, cx| {
                v.toggle_auto_resize(cx);
                v.set_view_only(true, cx);
                v.toggle_scale(cx);
                let shown = (
                    v.toggles.auto_resize,
                    v.toggles.view_only,
                    v.toggles.scale_to_fit,
                );
                assert_eq!(shown, (false, true, false));

                // Reconnect through the bookmark: a fresh plan with the bookmark's values.
                v.phase = Phase::Down(Reason::Refused);
                v.mark_reconnect();
                v.restart(
                    test_plan(RemoteDesktopProtocol::Rdp, Some("bm-1")),
                    window,
                    cx,
                );
                assert_eq!(
                    (
                        v.toggles.auto_resize,
                        v.toggles.view_only,
                        v.toggles.scale_to_fit
                    ),
                    shown,
                    "bookmark reconnect"
                );

                // The steps below also kept the toggles before the fix (they reuse the same plan);
                // they pin the rule so a later change cannot reset them. Only the bookmark step
                // above failed on the old code.
                // Reconnect without a bookmark.
                v.phase = Phase::Down(Reason::Refused);
                v.restart_same(window, cx);
                assert_eq!(
                    (
                        v.toggles.auto_resize,
                        v.toggles.view_only,
                        v.toggles.scale_to_fit
                    ),
                    shown,
                    "same-plan reconnect"
                );

                // Edit and retry to another host.
                v.phase = Phase::Down(Reason::Refused);
                v.open_edit('e', window, cx);
                v.down_state.edit = Some(EditForm::open(
                    FormKind::Rdp,
                    &["host-b.example".into(), "3389".into(), "alice".into()],
                    'e',
                    |this: &mut RemoteDesktopView, ev, window, cx| {
                        this.on_edit_event(ev, window, cx)
                    },
                    window,
                    cx,
                ));
                v.submit_edit(window, cx);
                assert_eq!(
                    (
                        v.toggles.auto_resize,
                        v.toggles.view_only,
                        v.toggles.scale_to_fit
                    ),
                    shown,
                    "edit and retry"
                );
            });
        })
        .unwrap();
    }

    /// L4: with Auto-resize off and a Reconnect, the chip still turns on and resizes the desktop.
    /// Review item 4 (view half): turning Auto-resize off tells the session to cancel too.
    #[gpui::test]
    fn auto_resize_off_then_reconnect_can_be_turned_on_again(cx: &mut gpui::TestAppContext) {
        let mut plan = test_plan(RemoteDesktopProtocol::Rdp, None);
        plan.username = String::new();
        plan.domain = None;
        let (view, win) = open_test_view(cx, plan);
        let mut rx = cx
            .update_window(win, |_, window, cx| {
                view.update(cx, |v, cx| {
                    v.toggle_auto_resize(cx);
                    assert!(!v.toggles.auto_resize);
                    v.phase = Phase::Down(Reason::Refused);
                    v.restart_same(window, cx);
                    let rx = connect_loopback(v, (640, 480));
                    let _ = v.handle_core_event(CoreEvent::DynamicResizeSupported(true), cx);
                    assert!(v.auto_resize_chip_enabled(), "chip usable after reconnect");
                    rx
                })
            })
            .unwrap();
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(300));
        cx.run_until_parked();
        assert!(resize_requests(&mut rx).is_empty(), "off: nothing asked");

        cx.update_window(win, |_, _window, cx| {
            view.update(cx, |v, cx| {
                v.toggle_auto_resize(cx);
                assert!(v.toggles.auto_resize);
            })
        })
        .unwrap();
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(300));
        cx.run_until_parked();
        let pane = cx.update(|cx| {
            let (vw, vh) = view.read(cx).viewport_pixels().expect("canvas drawn");
            aligned_resize_target(vw, vh).expect("pane big enough")
        });
        let mut cmds = Vec::new();
        while let Ok(c) = rx.try_recv() {
            cmds.push(c);
        }
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                RemoteDesktopCommand::RequestResize { width, height, .. }
                    if (*width, *height) == pane
            )),
            "turned on again: the pane size is asked for ({cmds:?})"
        );

        // Off again: the session is told to drop what it queued or sent.
        cx.update_window(win, |_, _window, cx| {
            view.update(cx, |v, cx| {
                v.toggle_auto_resize(cx);
            })
        })
        .unwrap();
        let mut cmds = Vec::new();
        while let Ok(c) = rx.try_recv() {
            cmds.push(c);
        }
        assert_eq!(cmds, vec![RemoteDesktopCommand::CancelResize]);
    }

    /// Review 2 item 3: a cancel the full command channel refused is owed and goes out on the
    /// next tick, so the session does not keep a resize the user turned off.
    #[gpui::test]
    fn a_cancel_the_channel_refused_is_sent_later(cx: &mut gpui::TestAppContext) {
        let mut plan = test_plan(RemoteDesktopProtocol::Rdp, None);
        plan.username = String::new();
        plan.domain = None;
        let (view, win) = open_test_view(cx, plan);
        let mut rx = cx
            .update_window(win, |_, _window, cx| {
                view.update(cx, |v, cx| {
                    let rx = connect_loopback(v, (640, 480));
                    let _ = v.handle_core_event(CoreEvent::DynamicResizeSupported(true), cx);
                    // Fill the command channel.
                    if let Some(sess) = &v.session {
                        while sess.try_send(RemoteDesktopCommand::SetClipboardEnabled(false)) {}
                    }
                    v.toggle_auto_resize(cx);
                    assert!(!v.toggles.auto_resize);
                    rx
                })
            })
            .unwrap();
        let mut cmds = Vec::new();
        while let Ok(c) = rx.try_recv() {
            cmds.push(c);
        }
        assert!(!cmds.contains(&RemoteDesktopCommand::CancelResize));
        // The retry timer sends it once the channel has room (audit 3 P10: never from render).
        cx.update_window(win, |_, _window, cx| view.update(cx, |_, cx| cx.notify()))
            .unwrap();
        cx.run_until_parked();
        let mut cmds = Vec::new();
        while let Ok(c) = rx.try_recv() {
            cmds.push(c);
        }
        assert!(cmds.is_empty(), "a render sends nothing: {cmds:?}");
        cx.executor().advance_clock(Duration::from_millis(150));
        cx.run_until_parked();
        let mut cmds = Vec::new();
        while let Ok(c) = rx.try_recv() {
            cmds.push(c);
        }
        assert_eq!(cmds, vec![RemoteDesktopCommand::CancelResize]);
    }

    /// L5: the desktop follows the pane again after the server changes size on its own, and a
    /// clamped answer to our own request is not asked for again.
    #[gpui::test]
    fn a_server_initiated_resize_is_followed_back_to_the_pane_size(cx: &mut gpui::TestAppContext) {
        let mut plan = test_plan(RemoteDesktopProtocol::Rdp, None);
        plan.username = String::new();
        plan.domain = None;
        let (view, win) = open_test_view(cx, plan);
        let mut rx = cx
            .update_window(win, |_, _window, cx| {
                view.update(cx, |v, cx| {
                    let rx = connect_loopback(v, (640, 480));
                    let _ = v.handle_core_event(CoreEvent::DynamicResizeSupported(true), cx);
                    rx
                })
            })
            .unwrap();
        // The window draws, the canvas reports its size and the view asks for it.
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(300));
        cx.run_until_parked();
        let pane = cx.update(|cx| {
            let (vw, vh) = view.read(cx).viewport_pixels().expect("canvas drawn");
            aligned_resize_target(vw, vh).expect("pane big enough")
        });
        assert_ne!(pane, (640, 480));
        assert_eq!(resize_requests(&mut rx), vec![pane]);
        // The session reports what it sent (the loopback session has no core loop).
        let sent = |cx: &mut gpui::TestAppContext| {
            cx.update_window(win, |_, _window, cx| {
                view.update(cx, |v, cx| {
                    let _ = v.handle_core_event(
                        CoreEvent::ResizeOutcome(ResizeOutcome {
                            id: match v.resize.phase() {
                                ResizePhase::Asked { id, .. } => id,
                                other => panic!("not asked: {other:?}"),
                            },
                            asked: pane,
                            result: ResizeResult::Sent { size: pane },
                        }),
                        cx,
                    );
                })
            })
            .unwrap();
        };
        sent(cx);

        let resize = |cx: &mut gpui::TestAppContext, w: u16, h: u16| {
            cx.update_window(win, |_, _window, cx| {
                view.update(cx, |v, cx| {
                    // The core resizes the framebuffer before it reports `Resized`.
                    if let Some(sess) = &v.session {
                        sess.framebuffer().lock().unwrap().resize(w, h).unwrap();
                    }
                    let _ = v.handle_core_event(
                        CoreEvent::Resized {
                            width: w,
                            height: h,
                        },
                        cx,
                    );
                    cx.notify();
                })
            })
            .unwrap();
            cx.run_until_parked();
            cx.executor().advance_clock(Duration::from_millis(300));
            cx.run_until_parked();
        };
        // The server answers our request.
        resize(cx, pane.0, pane.1);
        assert!(resize_requests(&mut rx).is_empty());
        // Later it changes size on its own: the pane size is asked for again.
        resize(cx, 1024, 768);
        assert_eq!(
            resize_requests(&mut rx),
            vec![pane],
            "the pane size is asked for again after a server-initiated resize"
        );
        sent(cx);
        // The server clamps that request: the answer is final, no loop.
        resize(cx, pane.0 - 2, pane.1 - 2);
        assert!(
            resize_requests(&mut rx).is_empty(),
            "a clamped answer is final"
        );
    }

    /// A key never trusts an untrusted certificate: Enter in the pane, Enter in the window and the
    /// letter all leave it as it was and say to click; only the button's click trusts.
    #[gpui::test]
    fn no_key_trusts_an_untrusted_certificate(cx: &mut gpui::TestAppContext) {
        let plan = test_plan(RemoteDesktopProtocol::Rdp, Some("bm-1"));
        let (view, win) = cx.update(|cx| {
            let mut created = None;
            let win = cx
                .open_window(Default::default(), |window, cx| {
                    let entity = cx.new(|cx| {
                        RemoteDesktopView::new(
                            plan,
                            TermSettings::default(),
                            Arc::new(Theme::default()),
                            Some(size(px(800.0), px(600.0))),
                            window,
                            cx,
                        )
                    });
                    created = Some(entity.clone());
                    entity
                })
                .unwrap();
            (created.unwrap(), win)
        });
        cx.update_window(win.into(), |_, window, cx| {
            view.update(cx, |v, cx| {
                v.phase = Phase::Down(Reason::CertUntrusted {
                    fingerprint: "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".into(),
                    why: "invalid peer certificate: UnknownIssuer".into(),
                });
                let untouched = |v: &RemoteDesktopView| {
                    !v.plan.tls_accept_self_signed
                        && matches!(v.phase, Phase::Down(Reason::CertUntrusted { .. }))
                        && !v.reconnecting()
                };
                // What every key path reaches (the window's Enter, the pane's Enter): called
                // directly, since the press gate and focus checks could hide a trust there.
                v.reconnect_or_review(window, cx);
                assert!(untouched(v), "a key path trusts nothing");
                v.run_banner_action(Action::Reconnect, Some('r'), window, cx);
                assert!(untouched(v), "the letter trusts nothing");
                assert_eq!(v.plan.bookmark_id.as_deref(), Some("bm-1"));
                // The click on the button does trust, and leaves the bookmark.
                v.on_banner_click(Click::Act(Action::Reconnect), window, cx);
                assert!(v.plan.tls_accept_self_signed, "the click trusts");
                assert_eq!(v.plan.bookmark_id, None);
            });
        })
        .unwrap();
    }

    #[gpui::test]
    fn a_changed_certificate_is_reviewed_in_a_window_and_no_key_trusts_it(
        cx: &mut gpui::TestAppContext,
    ) {
        let plan = test_plan(RemoteDesktopProtocol::Rdp, Some("bm-1"));
        let (view, win) = cx.update(|cx| {
            let mut created = None;
            let win = cx
                .open_window(Default::default(), |window, cx| {
                    let entity = cx.new(|cx| {
                        RemoteDesktopView::new(
                            plan,
                            TermSettings::default(),
                            Arc::new(Theme::default()),
                            Some(size(px(800.0), px(600.0))),
                            window,
                            cx,
                        )
                    });
                    created = Some(entity.clone());
                    entity
                })
                .unwrap();
            (created.unwrap(), win)
        });
        let key = |k: &str| KeyDownEvent {
            keystroke: gpui::Keystroke {
                modifiers: gpui::Modifiers::none(),
                key: k.into(),
                key_char: None,
            },
            is_held: false,
        };
        cx.update_window(win.into(), |_, window, cx| {
            view.update(cx, |v, cx| {
                v.phase = Phase::Down(Reason::RdpCertChanged {
                    old: "SHA256:old".into(),
                    new: "SHA256:new".into(),
                });
                let still_changed = |v: &RemoteDesktopView| {
                    matches!(v.phase, Phase::Down(Reason::RdpCertChanged { .. }))
                };
                // A trust click with no review open does nothing.
                v.on_banner_click(Click::TrustCertificate, window, cx);
                assert!(still_changed(v) && !v.reconnecting());
                // In the pane: the banner, with nothing to type in.
                let q = v.question(cx).expect("banner");
                assert_eq!(q.kind, Kind::Disconnected);
                // Reconnect (R, Enter, the first button) opens the review instead of connecting.
                v.run_banner_action(Action::Reconnect, None, window, cx);
                assert!(v.review_open());
                assert!(!v.reconnecting(), "no attempt starts");
                let q = v.question(cx).expect("review");
                assert_eq!(q.kind, Kind::CertReview);
                assert!(!q.fits, "the review is a window, never drawn in the pane");
                assert!(v.has_prompt());
                // The letters do nothing while it is open.
                v.run_banner_action(Action::Edit, None, window, cx);
                assert!(!v.edit_open());
                // Enter and Esc cancel: nothing is trusted and nothing connects.
                for k in ["enter", "escape"] {
                    v.down_state.review_open = true;
                    v.window_key(q.id, &key(k), window, cx);
                    assert!(!v.review_open(), "{k} closes the review");
                    assert!(still_changed(v) && !v.reconnecting(), "{k} trusts nothing");
                }
                // A different reason never shows a review left open.
                v.down_state.review_open = true;
                v.phase = Phase::Down(Reason::Refused);
                assert!(!v.review_open());
                // A new attempt closes the review and Details.
                v.down_state.details_open = true;
                v.down_state.reset_for(StartKind::Fresh, None);
                assert!(!v.down_state.review_open && !v.down_state.details_open);
            });
        })
        .unwrap();
    }

    /// The grant for a trusted certificate goes only to a connection to the reviewed host, and
    /// every dead end of the reconnect drops it (no timer).
    #[gpui::test]
    fn a_trust_grant_is_written_only_for_the_reviewed_host_and_dies_with_the_attempt(
        cx: &mut gpui::TestAppContext,
    ) {
        const OLD: &str = "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        const NEW: &str = "SHA256:BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB";
        let mut plan = test_plan(RemoteDesktopProtocol::Rdp, Some("bm-1"));
        plan.host = "old.example".into();
        plan.tls_accept_self_signed = true;
        let (view, win) = cx.update(|cx| {
            let mut created = None;
            let win = cx
                .open_window(Default::default(), |window, cx| {
                    let entity = cx.new(|cx| {
                        RemoteDesktopView::new(
                            plan,
                            TermSettings::default(),
                            Arc::new(Theme::default()),
                            Some(size(px(800.0), px(600.0))),
                            window,
                            cx,
                        )
                    });
                    created = Some(entity.clone());
                    entity
                })
                .unwrap();
            (created.unwrap(), win)
        });
        let store = nekoterm_store::Store::open_in_memory().unwrap();
        store
            .update_settings(|s| {
                crate::rdp_pins::pin_if_absent(s, "old.example", 1, OLD).unwrap();
            })
            .unwrap();
        cx.update(|cx| cx.set_global(app::Services::new(store.clone())));
        let stored = |host: &str| crate::rdp_pins::stored(&store, host, 1).expect("readable");
        let grant = || crate::rdp_pins::TrustGrant {
            host: "old.example".into(),
            port: 1,
            old: OLD.into(),
            new: NEW.into(),
        };
        cx.update_window(win.into(), |_, window, cx| {
            view.update(cx, |v, cx| {
                v.phase = Phase::Down(Reason::RdpCertChanged {
                    old: OLD.into(),
                    new: NEW.into(),
                });
                // The bookmark's host was edited before the restart: nothing is written, the
                // grant is spent.
                v.trust_grant = Some(grant());
                v.plan.host = "new.example".into();
                assert!(v.apply_trust_grant(cx));
                assert!(v.trust_grant.is_none());
                assert_eq!(stored("old.example"), Some(OLD.into()));
                assert_eq!(stored("new.example"), None);
                // The reviewed host: written.
                v.trust_grant = Some(grant());
                v.plan.host = "old.example".into();
                assert!(v.apply_trust_grant(cx));
                assert_eq!(stored("old.example"), Some(NEW.into()));
                // The password prompt's Cancel drops a grant.
                v.trust_grant = Some(grant());
                v.open_password_prompt(None, window, cx);
                let Phase::NeedPassword { field, .. } = &v.phase else {
                    panic!("the prompt is open");
                };
                field.update(cx, |_f, cx| cx.emit(FieldEvent::Cancel));
            });
        })
        .unwrap();
        cx.update(|_| {});
        cx.update_window(win.into(), |_, window, cx| {
            view.update(cx, |v, cx| {
                assert!(v.trust_grant.is_none(), "Cancel at the prompt drops it");
                // The other dead ends: the unlock or bookmark question (`reconnect_question_open`),
                // opening the Review, and opening the edit form.
                v.phase = Phase::Down(Reason::RdpCertChanged {
                    old: NEW.into(),
                    new: OLD.into(),
                });
                v.trust_grant = Some(grant());
                v.reconnect_question_open(cx);
                assert!(v.trust_grant.is_none());
                v.trust_grant = Some(grant());
                v.reconnect_or_review(window, cx);
                assert!(v.trust_grant.is_none());
                v.trust_grant = Some(grant());
                v.open_edit('e', window, cx);
                assert!(v.trust_grant.is_none());
            });
        })
        .unwrap();
    }

    #[gpui::test]
    fn the_edit_form_is_always_a_window(cx: &mut gpui::TestAppContext) {
        let plan = test_plan(RemoteDesktopProtocol::Rdp, Some("bm-1"));
        let (view, win) = cx.update(|cx| {
            let mut created = None;
            let win = cx
                .open_window(Default::default(), |window, cx| {
                    let entity = cx.new(|cx| {
                        RemoteDesktopView::new(
                            plan,
                            TermSettings::default(),
                            Arc::new(Theme::default()),
                            Some(size(px(1600.0), px(1200.0))),
                            window,
                            cx,
                        )
                    });
                    created = Some(entity.clone());
                    entity
                })
                .unwrap();
            (created.unwrap(), win)
        });
        cx.update_window(win.into(), |_, window, cx| {
            view.update(cx, |v, cx| {
                v.phase = Phase::Down(Reason::Refused);
                assert!(
                    v.question(cx).expect("banner").fits,
                    "a big pane fits the banner"
                );
                v.open_edit('e', window, cx);
                let q = v.question(cx).expect("form");
                assert_eq!(q.kind, Kind::EditRetry);
                assert!(!q.fits, "even a big pane shows the form as a window");
                assert!(!q.set_aside);
            });
        })
        .unwrap();
    }

    #[gpui::test]
    fn owed_cancel_prevents_request_resize_from_overtaking_cancel_resize(
        cx: &mut gpui::TestAppContext,
    ) {
        let mut plan = test_plan(RemoteDesktopProtocol::Rdp, None);
        plan.username = String::new();
        plan.domain = None;
        let (view, win) = open_test_view(cx, plan);
        let mut rx = cx
            .update_window(win, |_, _window, cx| {
                view.update(cx, |v, cx| {
                    v.pane_size = Some(size(px(1200.0), px(800.0)));
                    let rx = connect_loopback(v, (640, 480));
                    let _ = v.handle_core_event(CoreEvent::DynamicResizeSupported(true), cx);
                    // Fill the command channel so CancelResize cannot be delivered immediately.
                    if let Some(sess) = &v.session {
                        while sess.try_send(RemoteDesktopCommand::SetClipboardEnabled(false)) {}
                    }
                    // Turn Auto-resize off (owes CancelResize), then back on (schedules resize).
                    v.toggle_auto_resize(cx);
                    assert!(v.resize.cancel_owed());
                    v.toggle_auto_resize(cx);
                    assert!(v.resize.cancel_owed());
                    assert!(matches!(v.resize.phase(), ResizePhase::Scheduled { .. }));
                    rx
                })
            })
            .unwrap();

        // Advance past the 250 ms resize debounce while the channel is STILL full.
        // Resize must NOT fire (must stay deferred/scheduled) while CancelResize is still owed.
        cx.executor().advance_clock(Duration::from_millis(300));
        cx.run_until_parked();
        cx.update(|cx| {
            let v = view.read(cx);
            assert!(v.resize.cancel_owed());
            assert!(
                !matches!(v.resize.phase(), ResizePhase::Asked { .. }),
                "RequestResize must not fire while CancelResize is still owed: {:?}",
                v.resize.phase()
            );
        });

        // Drain the filler commands so CancelResize and the rescheduled RequestResize can flow.
        while rx.try_recv().is_ok() {}
        cx.executor().advance_clock(Duration::from_millis(350));
        cx.run_until_parked();

        let mut cmds = Vec::new();
        while let Ok(c) = rx.try_recv() {
            cmds.push(c);
        }
        let cancel_idx = cmds
            .iter()
            .position(|c| matches!(c, RemoteDesktopCommand::CancelResize))
            .expect("CancelResize must be sent");
        let req_idx = cmds
            .iter()
            .position(|c| matches!(c, RemoteDesktopCommand::RequestResize { .. }))
            .expect("RequestResize must be sent after CancelResize");
        assert!(
            cancel_idx < req_idx,
            "CancelResize must precede RequestResize: {cmds:?}"
        );
    }

    #[gpui::test]
    fn banner_aside_brings_banner_back_without_running_hidden_shortcuts(
        cx: &mut gpui::TestAppContext,
    ) {
        let plan = test_plan(RemoteDesktopProtocol::Rdp, Some("bm-1"));
        let (view, win) = open_test_view(cx, plan);
        let claimed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let claimed_c = claimed.clone();
        cx.update(|cx| {
            cx.subscribe(&view, move |_, ev: &RemoteDesktopViewEvent, _| {
                if matches!(ev, RemoteDesktopViewEvent::ClaimKeyboard) {
                    claimed_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            })
            .detach();
        });
        let key = |k: &str| KeyDownEvent {
            keystroke: gpui::Keystroke {
                modifiers: gpui::Modifiers::none(),
                key: k.into(),
                key_char: None,
            },
            is_held: false,
        };
        cx.update_window(win, |_, window, cx| {
            view.update(cx, |v, cx| {
                v.phase = Phase::Down(Reason::Refused);
                v.down_state.banner_aside = true;
                // A modifier key does not bring back or act on the hidden banner.
                v.on_key_down(&key("shift"), window, cx);
                assert!(v.down_state.banner_aside);
                assert!(!v.reconnecting());
                assert_eq!(claimed.load(std::sync::atomic::Ordering::SeqCst), 0);

                // A shortcut key ('r') brings the banner back instead of reconnecting.
                v.on_key_down(&key("r"), window, cx);
                assert!(!v.down_state.banner_aside);
                assert!(!v.reconnecting());
            });
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(claimed.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[gpui::test]
    fn trust_grant_clears_on_cancel_disconnect_and_clear_secrets_and_rebinds_window(
        cx: &mut gpui::TestAppContext,
    ) {
        let plan = test_plan(RemoteDesktopProtocol::Rdp, Some("bm-1"));
        let (view, win1) = open_test_view(cx, plan);
        let grant = || crate::rdp_pins::TrustGrant {
            host: "rdp.example".into(),
            port: 3389,
            old: "SHA256:old".into(),
            new: "SHA256:new".into(),
        };
        cx.update_window(win1, |_, window, cx| {
            view.update(cx, |v, cx| {
                assert_eq!(v.bound_window, Some(window.window_handle().window_id()));

                v.trust_grant = Some(grant());
                v.cancel_password_prompt(cx);
                assert!(v.trust_grant.is_none());
                assert!(matches!(v.phase, Phase::Down(Reason::Cancelled)));

                v.trust_grant = Some(grant());
                v.disconnect_now(window, cx);
                assert!(v.trust_grant.is_none());

                v.trust_grant = Some(grant());
                v.clear_secrets(cx);
                assert!(v.trust_grant.is_none());

                // Open password prompt, then rebind subscriptions to a second window.
                v.open_password_prompt(None, window, cx);
                v.trust_grant = Some(grant());
            });
        })
        .unwrap();

        let win2 = cx.update(|cx| {
            cx.open_window(Default::default(), |window, cx| {
                view.update(cx, |v, cx| v.rebind_window_subs(window, cx));
                view.clone()
            })
            .unwrap()
        });
        cx.update_window(win2.into(), |_, window, cx| {
            view.update(cx, |v, cx| {
                assert_eq!(v.bound_window, Some(window.window_handle().window_id()));
                let Phase::NeedPassword { field, .. } = &v.phase else {
                    panic!("expected NeedPassword");
                };
                field.update(cx, |_f, cx| cx.emit(FieldEvent::Cancel));
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            let v = view.read(cx);
            assert!(v.trust_grant.is_none());
            assert!(matches!(v.phase, Phase::Down(Reason::Cancelled)));
        });
    }

    #[gpui::test]
    fn pending_pw_prompt_clears_on_disconnect_and_teardown_and_leaves_connecting(
        cx: &mut gpui::TestAppContext,
    ) {
        let mut plan = test_plan(RemoteDesktopProtocol::Rdp, Some("bm-1"));
        plan.password = None;
        let (view, win1) = open_test_view(cx, plan);

        // Simulate probe_then_prompt Ok(()) on a background tab before render(): it leaves
        // Connecting immediately (`!is_live()`), reports a prompt, and suppresses the down banner.
        cx.update_window(win1, |_, _window, cx| {
            view.update(cx, |v, cx| {
                v.pending_pw_prompt = Some(None);
                v.phase = Phase::Down(Reason::PasswordRejected);
                assert!(!v.is_live());
                assert!(v.has_prompt());
                assert!(v.question(cx).is_none());
            });
        })
        .unwrap();

        // disconnect_now clears pending_pw_prompt so the next render stays Down(Cancelled) and
        // never resurrects NeedPassword.
        cx.update_window(win1, |_, window, cx| {
            view.update(cx, |v, cx| {
                v.disconnect_now(window, cx);
            });
            window.refresh();
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            let v = view.read(cx);
            assert!(v.pending_pw_prompt.is_none());
            assert!(matches!(v.phase, Phase::Down(Reason::Cancelled)));
        });

        // teardown also clears pending_pw_prompt.
        cx.update_window(win1, |_, window, cx| {
            view.update(cx, |v, cx| {
                v.pending_pw_prompt = Some(Some("retry".into()));
                v.teardown(Some(window), cx);
                assert!(v.pending_pw_prompt.is_none());
            });
        })
        .unwrap();
    }

    #[test]
    fn coalesce_frame_event_collapses_consecutive_frames_without_reordering_other_events() {
        use std::collections::VecDeque;
        let dirty = |x: u16| CoreEvent::FrameUpdated {
            dirty: nekoterm_core::remote_desktop::DirtyRect {
                x,
                y: 0,
                width: 8,
                height: 8,
            },
        };
        let mut q = VecDeque::from([
            dirty(1),
            dirty(2),
            dirty(3),
            CoreEvent::Bell,
            dirty(4),
            CoreEvent::Resized {
                width: 640,
                height: 480,
            },
        ]);

        // First burst collapses dirty(1..=3) to dirty(3) and preserves Bell as pending.
        let first = q.pop_front().unwrap();
        let (ev, pending) = coalesce_frame_event(first, || q.pop_front());
        assert!(matches!(
            ev,
            CoreEvent::FrameUpdated { dirty } if dirty.x == 3
        ));
        assert!(matches!(pending, Some(CoreEvent::Bell)));

        // Non-FrameUpdated event returns untouched without draining following events.
        let (ev, pending2) = coalesce_frame_event(pending.unwrap(), || q.pop_front());
        assert!(matches!(ev, CoreEvent::Bell));
        assert!(pending2.is_none());

        // Remaining dirty(4) stops before Resized without dropping Resized.
        let next = q.pop_front().unwrap();
        let (ev, pending3) = coalesce_frame_event(next, || q.pop_front());
        assert!(matches!(
            ev,
            CoreEvent::FrameUpdated { dirty } if dirty.x == 4
        ));
        assert!(matches!(
            pending3,
            Some(CoreEvent::Resized {
                width: 640,
                height: 480
            })
        ));

        // Coalescing is capped at MAX_COALESCE iterations per turn so an unbounded flood cannot
        // starve the event loop.
        let mut pulls = 0usize;
        let (ev, pending4) = coalesce_frame_event(dirty(0), || {
            pulls += 1;
            Some(dirty((pulls % 1000) as u16))
        });
        assert_eq!(pulls, MAX_COALESCE);
        assert!(matches!(
            ev,
            CoreEvent::FrameUpdated { dirty } if dirty.x == MAX_COALESCE as u16
        ));
        assert!(pending4.is_none());
    }

    #[gpui::test]
    fn hidden_tab_gates_frame_notifications_and_resumes_on_visible(cx: &mut gpui::TestAppContext) {
        let plan = test_plan(RemoteDesktopProtocol::Rdp, None);
        let (view, win) = open_test_view(cx, plan);
        let notifies = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let notifies_c = notifies.clone();

        cx.update_window(win, |_, _window, cx| {
            cx.observe(&view, move |_, _| {
                notifies_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            })
            .detach();
            view.update(cx, |v, cx| {
                let (sess, _cmd_rx) =
                    RemoteDesktopSession::new_loopback_for_test(RemoteDesktopProtocol::Rdp, 32, 32)
                        .unwrap();
                v.session = Some(sess);
                v.phase = Phase::Connected;
                v.set_visible(false, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        notifies.store(0, std::sync::atomic::Ordering::SeqCst);

        // Frames arriving while hidden mark hidden_dirty and must not notify or build images.
        cx.update_window(win, |_, _window, cx| {
            view.update(cx, |v, cx| {
                for _ in 0..5 {
                    let _ = v.handle_core_event(
                        CoreEvent::FrameUpdated {
                            dirty: nekoterm_core::remote_desktop::DirtyRect {
                                x: 0,
                                y: 0,
                                width: 8,
                                height: 8,
                            },
                        },
                        cx,
                    );
                }
                assert!(v.hidden_dirty);
                assert!(!v.fb_dirty);
                assert!(!v.image_in_flight);
                assert!(v.current_image.is_none());
            });
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(
            notifies.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "hidden RemoteDesktopView must not notify on FrameUpdated"
        );

        // Becoming visible clears hidden_dirty, builds the image off the UI thread, and notifies.
        cx.update_window(win, |_, _window, cx| {
            view.update(cx, |v, cx| {
                v.set_visible(true, cx);
                assert!(!v.hidden_dirty);
                assert!(v.fb_dirty);
            });
        })
        .unwrap();
        cx.run_until_parked();
        assert!(
            notifies.load(std::sync::atomic::Ordering::SeqCst) >= 1,
            "becoming visible with hidden_dirty must notify"
        );
        cx.read(|app| {
            let v = view.read(app);
            assert!(
                v.current_image.is_some(),
                "off-UI-thread image build must populate current_image"
            );
            assert!(!v.fb_dirty);
            assert!(!v.image_in_flight);
        });
    }

    #[gpui::test]
    fn stale_image_generation_is_rejected_after_disconnect(cx: &mut gpui::TestAppContext) {
        let plan = test_plan(RemoteDesktopProtocol::Rdp, None);
        let (view, win) = open_test_view(cx, plan);

        cx.update_window(win, |_, window, cx| {
            view.update(cx, |v, cx| {
                let old_gen = v.image_gen;
                let old_seq = v.fb_seq;
                v.disconnect_now(window, cx);
                assert_ne!(v.image_gen, old_gen, "disconnect must bump image_gen");

                let rgba = image::RgbaImage::new(4, 4);
                let stale_img = Arc::new(RenderImage::new(vec![image::Frame::new(rgba)]));
                v.finish_image_build(old_gen, old_seq, Some((4, 4, stale_img)), cx);
                assert!(
                    v.current_image.is_none(),
                    "stale generation build result must be discarded"
                );
                assert!(v.retired_images.is_empty());
            });
        })
        .unwrap();
    }

    #[gpui::test]
    fn unpresented_frames_do_not_accumulate_retired_images_or_churn_while_occluded(
        cx: &mut gpui::TestAppContext,
    ) {
        struct OccludableHost {
            view: Entity<RemoteDesktopView>,
            occluded: bool,
        }
        impl Render for OccludableHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                if self.occluded {
                    div().into_any_element()
                } else {
                    self.view.clone().into_any_element()
                }
            }
        }

        let plan = test_plan(RemoteDesktopProtocol::Rdp, None);
        let (host, view, win) = cx.update(|cx| {
            let mut created_view = None;
            let mut created_host = None;
            let win = cx
                .open_window(Default::default(), |window, cx| {
                    let v = cx.new(|cx| {
                        RemoteDesktopView::new(
                            plan,
                            TermSettings::default(),
                            Arc::new(Theme::default()),
                            None,
                            window,
                            cx,
                        )
                    });
                    created_view = Some(v.clone());
                    let h = cx.new(|_| OccludableHost {
                        view: v,
                        occluded: true,
                    });
                    created_host = Some(h.clone());
                    h
                })
                .unwrap();
            (
                created_host.unwrap(),
                created_view.unwrap(),
                gpui::AnyWindowHandle::from(win),
            )
        });

        cx.update_window(win, |_, _window, cx| {
            view.update(cx, |v, _cx| {
                let (sess, _cmd_rx) =
                    RemoteDesktopSession::new_loopback_for_test(RemoteDesktopProtocol::Rdp, 32, 32)
                        .unwrap();
                v.session = Some(sess);
                v.phase = Phase::Connected;
                assert!(v.visible);
            });
        })
        .unwrap();

        // Fire 25 paced FrameUpdated cycles while occluded (render() is never called on `view`):
        // the first frame builds `current_image`, and subsequent frames must NOT churn or push
        // into `retired_images` until `render()` presents `current_image`.
        let mut first_img_ptr = None;
        for _ in 0..25 {
            cx.update_window(win, |_, _window, cx| {
                view.update(cx, |v, cx| {
                    v.last_frame_notify = Some(Instant::now() - Duration::from_millis(25));
                    v.frame_pace_task = None;
                    let _ = v.handle_core_event(
                        CoreEvent::FrameUpdated {
                            dirty: nekoterm_core::remote_desktop::DirtyRect {
                                x: 0,
                                y: 0,
                                width: 8,
                                height: 8,
                            },
                        },
                        cx,
                    );
                });
            })
            .unwrap();
            cx.run_until_parked();
            cx.read(|app| {
                let v = view.read(app);
                let ptr = Arc::as_ptr(
                    v.current_image
                        .as_ref()
                        .expect("first build populates current_image"),
                ) as usize;
                match first_img_ptr {
                    None => first_img_ptr = Some(ptr),
                    Some(prev) => assert_eq!(
                        ptr, prev,
                        "unpresented current_image must not be rebuilt while occluded"
                    ),
                }
                assert!(
                    v.retired_images.is_empty(),
                    "unpresented builds must never accumulate in retired_images"
                );
            });
        }

        let first_img_ptr = first_img_ptr.expect("first image built");
        cx.read(|app| {
            let v = view.read(app);
            assert!(!v.current_image_presented);
            assert!(
                v.fb_dirty,
                "newer unbuilt updates stay marked fb_dirty until render presents"
            );
            assert!(!v.image_in_flight);
        });

        // Once un-occluded and render() presents `current_image` (with pacing elapsed), the
        // pending dirty frame builds and replaces `current_image`, retiring at most 1 image.
        cx.update_window(win, |_, window, cx| {
            host.update(cx, |h, cx| {
                h.occluded = false;
                cx.notify();
            });
            view.update(cx, |v, _cx| {
                v.last_frame_notify = Some(Instant::now() - Duration::from_millis(25));
            });
            window.refresh();
        })
        .unwrap();
        cx.run_until_parked();

        cx.read(|app| {
            let v = view.read(app);
            let new_img = v
                .current_image
                .as_ref()
                .expect("second build after presentation");
            assert_ne!(
                Arc::as_ptr(new_img) as usize,
                first_img_ptr,
                "render() presenting the first image must allow the dirty second build to run"
            );
            assert!(
                v.retired_images.len() <= 1,
                "at most one presented image may await drop: {}",
                v.retired_images.len()
            );
        });
    }

    #[gpui::test]
    fn render_respects_frame_pacing_and_single_frame_notifies_once(cx: &mut gpui::TestAppContext) {
        let plan = test_plan(RemoteDesktopProtocol::Rdp, None);
        let (view, win) = open_test_view(cx, plan);
        let notifies = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let notifies_c = notifies.clone();

        cx.update_window(win, |_, _window, cx| {
            cx.observe(&view, move |_, _| {
                notifies_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            })
            .detach();
            view.update(cx, |v, _cx| {
                let (sess, _cmd_rx) =
                    RemoteDesktopSession::new_loopback_for_test(RemoteDesktopProtocol::Rdp, 32, 32)
                        .unwrap();
                v.session = Some(sess);
                v.phase = Phase::Connected;
            });
        })
        .unwrap();
        cx.run_until_parked();
        notifies.store(0, std::sync::atomic::Ordering::SeqCst);

        // (b) A single FrameUpdated triggers exactly one notification (when the built image lands),
        // not a premature notify when the build starts plus a second notify on completion.
        cx.update_window(win, |_, _window, cx| {
            view.update(cx, |v, cx| {
                let _ = v.handle_core_event(
                    CoreEvent::FrameUpdated {
                        dirty: nekoterm_core::remote_desktop::DirtyRect {
                            x: 0,
                            y: 0,
                            width: 8,
                            height: 8,
                        },
                    },
                    cx,
                );
            });
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(
            notifies.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a single FrameUpdated should notify once when the built image lands"
        );

        // Present the image, then simulate another FrameUpdated arriving within the 16 ms window.
        cx.update_window(win, |_, window, cx| {
            window.refresh();
            view.update(cx, |v, cx| {
                v.last_frame_notify = Some(Instant::now());
                let _ = v.handle_core_event(
                    CoreEvent::FrameUpdated {
                        dirty: nekoterm_core::remote_desktop::DirtyRect {
                            x: 0,
                            y: 0,
                            width: 8,
                            height: 8,
                        },
                    },
                    cx,
                );
                assert!(v.frame_pace_task.is_some(), "pacer task must be armed");
                assert!(!v.image_in_flight, "paced frame must wait before building");
            });
            // (a) Calling render() while frame_pace_task is armed must NOT bypass pacing.
            window.refresh();
        })
        .unwrap();
        cx.read(|app| {
            let v = view.read(app);
            assert!(
                !v.image_in_flight,
                "render() must not bypass an armed frame_pace_task"
            );
            assert!(v.frame_pace_task.is_some());
        });
    }

    #[gpui::test]
    fn resized_rejects_stale_pre_resize_image_and_preserves_fb_size(cx: &mut gpui::TestAppContext) {
        let plan = test_plan(RemoteDesktopProtocol::Rdp, None);
        let (view, win) = open_test_view(cx, plan);

        cx.update_window(win, |_, _window, cx| {
            view.update(cx, |v, cx| {
                let (sess, _cmd_rx) = RemoteDesktopSession::new_loopback_for_test(
                    RemoteDesktopProtocol::Rdp,
                    800,
                    600,
                )
                .unwrap();
                v.session = Some(sess);
                v.phase = Phase::Connected;
                v.fb_size = (800, 600);
                let pre_resize_gen = v.image_gen;
                let pre_resize_seq = v.fb_seq;
                v.image_in_flight = true;

                let _ = v.handle_core_event(
                    CoreEvent::Resized {
                        width: 1280,
                        height: 720,
                    },
                    cx,
                );
                assert_ne!(
                    v.image_gen, pre_resize_gen,
                    "Resized must cancel prior-dimension builds"
                );
                assert_eq!(v.fb_size, (1280, 720));

                // A late pre-resize build result must be rejected and must not overwrite fb_size.
                let rgba = image::RgbaImage::new(800, 600);
                let stale_img = Arc::new(RenderImage::new(vec![image::Frame::new(rgba)]));
                v.finish_image_build(
                    pre_resize_gen,
                    pre_resize_seq,
                    Some((800, 600, stale_img)),
                    cx,
                );
                assert_eq!(
                    v.fb_size,
                    (1280, 720),
                    "stale pre-resize build must not clobber fb_size"
                );
            });
        })
        .unwrap();
    }

    #[gpui::test]
    fn hiding_with_inflight_build_cancels_build_and_leaves_retired_images_empty(
        cx: &mut gpui::TestAppContext,
    ) {
        let plan = test_plan(RemoteDesktopProtocol::Rdp, None);
        let (view, win) = open_test_view(cx, plan);

        cx.update_window(win, |_, _window, cx| {
            view.update(cx, |v, cx| {
                let (sess, _cmd_rx) =
                    RemoteDesktopSession::new_loopback_for_test(RemoteDesktopProtocol::Rdp, 32, 32)
                        .unwrap();
                v.session = Some(sess);
                v.phase = Phase::Connected;
                let old_gen = v.image_gen;
                let old_seq = v.fb_seq;
                v.image_in_flight = true;

                v.set_visible(false, cx);
                assert!(!v.visible);
                assert!(!v.image_in_flight, "hiding must cancel in-flight build");
                assert_ne!(
                    v.image_gen, old_gen,
                    "hiding in-flight build bumps image_gen"
                );
                assert!(v.hidden_dirty);
                assert!(v.retired_images.is_empty());

                // Even if finish_image_build is invoked with the current gen while hidden, it
                // must discard the image without touching current_image/retired_images/fb_size.
                let cur_gen = v.image_gen;
                let orig_size = v.fb_size;
                let rgba = image::RgbaImage::new(16, 16);
                let img = Arc::new(RenderImage::new(vec![image::Frame::new(rgba)]));
                v.finish_image_build(cur_gen, old_seq, Some((16, 16, img)), cx);
                assert!(v.current_image.is_none());
                assert!(v.retired_images.is_empty());
                assert_eq!(v.fb_size, orig_size);
                assert!(v.hidden_dirty);
            });
        })
        .unwrap();
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn a_referenced_password_waits_for_the_manager_and_a_failure_never_guesses(
        cx: &mut gpui::TestAppContext,
    ) {
        for unattended in [true, false] {
            let fake = Arc::new(crate::ext_connect::fakes::Fake::default());
            let session = nekoterm_store::Session::Vnc(nekoterm_store::model::VncSession {
                host: "127.0.0.1".into(),
                port: 1,
                ..Default::default()
            });
            let (services, ready) = crate::ext_connect::fakes::approved(&fake, session);
            let crate::connect::flow::Prepared::RemoteDesktop(mut plan) = ready else {
                panic!("remote desktop");
            };
            plan.external.unattended = unattended;
            cx.update(|app| app.set_global(services));
            let (view, vcx) = cx.add_window_view(|window, cx| {
                RemoteDesktopView::new(
                    *plan,
                    TermSettings::default(),
                    Arc::new(Theme::default()),
                    None,
                    window,
                    cx,
                )
            });
            view.read_with(vcx, |v, _| {
                assert!(!v.can_save_password());
            });
            until(vcx, |vcx| view.read_with(vcx, |v, _| v.ext_wait.is_none()));
            view.read_with(vcx, |v, _| {
                assert!(v.session.is_none(), "nothing was dialled");
                assert!(v.plan.password.is_none());
                assert_eq!(matches!(v.phase, Phase::Down(_)), unattended);
            });
            assert_eq!(fake.count(), 1);
        }
    }

    /// A view of an approved RDP bookmark whose password is a reference.
    #[cfg(not(windows))]
    fn referenced_rdp<'a>(
        fake: &Arc<crate::ext_connect::fakes::Fake>,
        port: u16,
        cx: &'a mut gpui::TestAppContext,
    ) -> (
        Entity<RemoteDesktopView>,
        Box<dyn Fn() -> RemoteDesktopPlan>,
        &'a mut gpui::VisualTestContext,
    ) {
        let session = nekoterm_store::Session::Rdp(nekoterm_store::model::RdpSession {
            host: "127.0.0.1".into(),
            port,
            username: "alice".into(),
            ..Default::default()
        });
        let (services, ready) = crate::ext_connect::fakes::approved(fake, session);
        let crate::connect::flow::Prepared::RemoteDesktop(plan) = ready else {
            panic!("remote desktop");
        };
        let id = plan.bookmark_id.clone().expect("bookmark");
        cx.update(|app| app.set_global(services.clone()));
        // As the root does for each reconnect.
        let again = Box::new(move || {
            let defaults = crate::connect::PlanDefaults::default();
            match crate::connect::flow::prepare(&services, &id, &defaults, None) {
                crate::connect::flow::Prepared::RemoteDesktop(plan) => *plan,
                _ => panic!("remote desktop"),
            }
        });
        let (view, vcx) = cx.add_window_view(|window, cx| {
            RemoteDesktopView::new(
                *plan,
                TermSettings::default(),
                Arc::new(Theme::default()),
                None,
                window,
                cx,
            )
        });
        (view, again, vcx)
    }

    #[cfg(not(windows))]
    fn until(
        cx: &mut gpui::VisualTestContext,
        mut done: impl FnMut(&mut gpui::VisualTestContext) -> bool,
    ) {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            cx.run_until_parked();
            if done(cx) {
                return;
            }
            assert!(Instant::now() < end, "nothing happened");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The typed password answers the attempt it was typed for. A reconnect asks the manager
    /// again, and a refusal blames it only for its own password.
    #[cfg(not(windows))]
    #[gpui::test]
    fn a_reconnect_asks_the_manager_again_and_only_its_own_password_is_blamed(
        cx: &mut gpui::TestAppContext,
    ) {
        let fake = Arc::new(crate::ext_connect::fakes::Fake::default());
        let (view, again, cx) = referenced_rdp(&fake, 1, cx);
        let notices = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = notices.clone();
        let _sub = cx.update(|_, cx| {
            cx.subscribe(&view, move |_, ev: &RemoteDesktopViewEvent, _| {
                if let RemoteDesktopViewEvent::Notice(n) = ev {
                    seen.lock().expect("notices").push(n.clone());
                }
            })
        });
        let blamed = || {
            let n = notices.lock().expect("notices");
            n.iter().filter(|n| n.contains("was refused")).count()
        };
        until(cx, |cx| {
            view.read_with(cx, |v, _| matches!(v.phase, Phase::NeedPassword { .. }))
        });
        assert_eq!(fake.count(), 1);
        view.update_in(cx, |v, window, cx| {
            if let Phase::NeedPassword { field, .. } = &v.phase {
                field.clone().update(cx, |f, cx| f.set_text("typed", cx));
            }
            v.submit_password_prompt(window, cx);
            assert!(!v.sent_from_manager);
            v.handle_core_event(
                CoreEvent::Disconnected(DisconnectReason::AuthFailed("no".into())),
                cx,
            );
        });
        cx.run_until_parked();
        assert_eq!(blamed(), 0, "the typed password was refused");

        // Typed again and the connection dropped: the next attempt still asks the manager.
        view.update_in(cx, |v, window, cx| {
            v.session_password = Some(Zeroizing::new("typed".into()));
            v.restart(again(), window, cx);
            assert!(v.ext_wait.is_some(), "the manager is asked");
            assert!(v.session_password.is_none());
        });
        until(cx, |_| fake.count() == 2);
    }

    #[cfg(not(windows))]
    fn notices(
        view: &Entity<RemoteDesktopView>,
        cx: &mut gpui::VisualTestContext,
    ) -> (Arc<std::sync::Mutex<Vec<String>>>, gpui::Subscription) {
        let notices = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = notices.clone();
        let sub = cx.update(|_, cx| {
            cx.subscribe(view, move |_, ev: &RemoteDesktopViewEvent, _| {
                if let RemoteDesktopViewEvent::Notice(n) = ev {
                    seen.lock().expect("notices").push(n.clone());
                }
            })
        });
        (notices, sub)
    }

    /// The tab moves to another window while it waits, and the first window closes.
    #[cfg(not(windows))]
    #[gpui::test]
    fn a_lookup_that_ends_after_the_tab_changed_windows_is_not_lost(cx: &mut gpui::TestAppContext) {
        use nekoterm_core::ext_secrets::{Cancel, Manager};
        let fake = Arc::new(crate::ext_connect::fakes::Fake::default());
        let (view, again, cx) = referenced_rdp(&fake, 1, cx);
        let asks = |v: &RemoteDesktopView| matches!(v.phase, Phase::NeedPassword { .. });
        until(cx, |cx| view.read_with(cx, |v, _| asks(v)));
        let runtime = nekoterm_core::ssh::runtime::handle().expect("runtime");
        let services = cx.update(|_, app| app::services(app).expect("services"));
        let mut turns = Vec::new();
        for _ in 0..4 {
            let go = Cancel::new();
            turns.extend(runtime.block_on(services.ext_turns().take(Manager::Pass, &go, || {})));
        }
        view.update_in(cx, |v, window, cx| {
            v.phase = Phase::Down(Reason::Refused);
            v.restart(again(), window, cx);
            assert!(v.ext_wait.is_some());
        });
        let second = cx.update(|first, app| {
            let second = app
                .open_window(Default::default(), |_, cx| cx.new(|_| gpui::EmptyView))
                .expect("window");
            // What drawing it there does.
            second
                .update(app, |_, window, cx| {
                    view.update(cx, |v, cx| v.rebind_window_subs(window, cx));
                })
                .expect("window");
            first.remove_window();
            second
        });
        let mut cx = gpui::VisualTestContext::from_window(second.into(), cx);
        drop(turns);
        until(&mut cx, |cx| view.read_with(cx, |v, _| asks(v)));
        view.read_with(&cx, |v, _| assert!(v.ext_wait.is_none()));
    }

    /// From the lookup to the refusal, with nothing set by hand.
    #[cfg(not(windows))]
    #[gpui::test]
    fn a_looked_up_password_the_server_refuses_is_blamed_on_the_manager_once(
        cx: &mut gpui::TestAppContext,
    ) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let fake = crate::ext_connect::fakes::Fake::giving("looked-up");
        let (view, _, cx) = referenced_rdp(&fake, port, cx);
        let (notices, _sub) = notices(&view, cx);
        until(cx, |cx| view.read_with(cx, |v, _| v.session.is_some()));
        assert_eq!(fake.count(), 1);
        view.update_in(cx, |v, _, cx| {
            assert!(v.sent_from_manager);
            for _ in 0..2 {
                let no = DisconnectReason::AuthFailed("no".into());
                v.handle_core_event(CoreEvent::Disconnected(no), cx);
            }
            assert!(v.plan.password.is_none());
        });
        cx.run_until_parked();
        let n = notices.lock().expect("notices");
        let blamed = n.iter().filter(|n| n.contains("was refused")).count();
        assert_eq!(blamed, 1, "{n:?}");
    }

    /// The manager could not give the password, one was typed, and the server showed another
    /// certificate. Trusting it goes on with that password, for this restart and this host only.
    #[cfg(not(windows))]
    #[gpui::test]
    fn trusting_a_certificate_keeps_the_typed_password_for_that_restart_only(
        cx: &mut gpui::TestAppContext,
    ) {
        #[derive(Clone, Copy, PartialEq, Debug)]
        enum Case {
            Changed,
            Untrusted,
            OtherHost,
            Plain,
            CancelledFirst,
        }
        for case in [
            Case::Changed,
            Case::Untrusted,
            Case::OtherHost,
            Case::Plain,
            Case::CancelledFirst,
        ] {
            let fake = Arc::new(crate::ext_connect::fakes::Fake::default());
            let (view, again, cx) = referenced_rdp(&fake, 1, cx);
            until(cx, |cx| {
                view.read_with(cx, |v, _| matches!(v.phase, Phase::NeedPassword { .. }))
            });
            let asked = fake.count();
            view.update_in(cx, |v, window, cx| {
                if let Phase::NeedPassword { field, .. } = &v.phase {
                    field.clone().update(cx, |f, cx| f.set_text("typed", cx));
                }
                v.submit_password_prompt(window, cx);
                v.session = None;
                v._poll_task = None;
                v.plan.tls_accept_self_signed = case != Case::Untrusted;
                v.phase = Phase::Down(if case == Case::Untrusted {
                    Reason::CertUntrusted {
                        fingerprint: "AA".into(),
                        why: "UnknownIssuer".into(),
                    }
                } else {
                    Reason::RdpCertChanged {
                        old: "AA".into(),
                        new: "BB".into(),
                    }
                });
                if case == Case::Untrusted {
                    v.trust_untrusted_certificate(window, cx);
                } else {
                    let mut plan = again();
                    if case != Case::Plain {
                        v.down_state.review_open = true;
                        v.trust_new_certificate(window, cx);
                        assert!(v.trust_grant.is_some());
                    }
                    if case == Case::CancelledFirst {
                        v.reconnect_question_open(cx);
                    }
                    if case == Case::OtherHost {
                        plan.host = "127.0.0.2".into();
                    }
                    v.restart(plan, window, cx);
                }
                let kept = matches!(case, Case::Changed | Case::Untrusted);
                assert_eq!(v.session_password.is_some(), kept, "{case:?}");
                assert_eq!(v.ext_wait.is_some(), !kept, "{case:?}");
                assert!(!v.sent_from_manager);
                if kept {
                    // The next restart asks the manager again.
                    v.session = None;
                    v._poll_task = None;
                    v.phase = Phase::Down(Reason::Refused);
                    v.restart(again(), window, cx);
                    assert!(v.session_password.is_none() && v.ext_wait.is_some());
                }
            });
            until(cx, |_| fake.count() == asked + 1);
        }
    }

    /// A tab that waits for a lookup: live (so close, quit and reconnect ask first), a second
    /// reconnect that was not asked for is ignored, and closing or disconnecting stops the lookup.
    #[cfg(not(windows))]
    #[gpui::test]
    fn closing_or_reconnecting_a_waiting_tab_stops_its_lookup(cx: &mut gpui::TestAppContext) {
        for disconnect in [true, false] {
            let fake = Arc::new(crate::ext_connect::fakes::Fake {
                answer: Some("late"),
                hang: true,
                ..Default::default()
            });
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
            let port = listener.local_addr().expect("addr").port();
            let (view, again, cx) = referenced_rdp(&fake, port, cx);
            let cancel = view.update_in(cx, |v, window, cx| {
                assert!(v.is_live() && !v.is_ended() && !v.is_connected());
                v.restart(again(), window, cx);
                let wait = v.ext_wait.as_ref().expect("waiting");
                let cancel = wait._cancel.cancel_handle().expect("cancel");
                assert!(!cancel.is_cancelled(), "the running lookup goes on");
                if disconnect {
                    v.disconnect_now(window, cx);
                } else {
                    v.teardown(Some(window), cx);
                }
                assert!(v.ext_wait.is_none());
                cancel
            });
            assert!(cancel.is_cancelled());
            until(cx, |_| true);
            view.read_with(cx, |v, _| {
                assert!(v.session.is_none(), "nothing was dialled afterwards");
                assert!(!disconnect || v.is_ended());
            });
        }
    }

    #[gpui::test]
    fn vnc_quality_sends_command_and_survives_reconnect(cx: &mut gpui::TestAppContext) {
        let plan = test_plan(RemoteDesktopProtocol::Vnc, Some("bm-vnc"));
        let (view, win) = open_test_view(cx, plan);
        let mut rx = cx
            .update_window(win, |_, _window, cx| {
                view.update(cx, |v, _cx| {
                    assert_eq!(v.vnc_quality, VncQuality::High);
                    connect_loopback(v, (640, 480))
                })
            })
            .unwrap();

        cx.update_window(win, |_, window, cx| {
            view.update(cx, |v, cx| {
                v.cycle_vnc_quality(cx);
                assert_eq!(v.vnc_quality, VncQuality::Medium);
                v.cycle_vnc_quality(cx);
                assert_eq!(v.vnc_quality, VncQuality::Low);
                v.cycle_vnc_quality(cx);
                assert_eq!(v.vnc_quality, VncQuality::Lossless);

                let mut cmds = Vec::new();
                while let Ok(c) = rx.try_recv() {
                    cmds.push(c);
                }
                assert_eq!(
                    cmds,
                    vec![
                        RemoteDesktopCommand::SetVncQuality(VncQuality::Medium),
                        RemoteDesktopCommand::SetVncQuality(VncQuality::Low),
                        RemoteDesktopCommand::SetVncQuality(VncQuality::Lossless),
                    ]
                );

                // Reconnect through the bookmark: a fresh plan with High keeps Lossless.
                v.phase = Phase::Down(Reason::Refused);
                v.mark_reconnect();
                v.restart(
                    test_plan(RemoteDesktopProtocol::Vnc, Some("bm-vnc")),
                    window,
                    cx,
                );
                assert_eq!(v.vnc_quality, VncQuality::Lossless, "bookmark reconnect");

                // Reconnect without a bookmark keeps Lossless.
                v.phase = Phase::Down(Reason::Refused);
                v.restart_same(window, cx);
                assert_eq!(v.vnc_quality, VncQuality::Lossless, "same-plan reconnect");

                // Edit and retry keeps Lossless.
                v.phase = Phase::Down(Reason::Refused);
                v.open_edit('e', window, cx);
                v.down_state.edit = Some(EditForm::open(
                    FormKind::Vnc,
                    &["vnc-b.example".into(), "5901".into(), String::new()],
                    'e',
                    |this: &mut RemoteDesktopView, ev, window, cx| {
                        this.on_edit_event(ev, window, cx)
                    },
                    window,
                    cx,
                ));
                v.submit_edit(window, cx);
                assert_eq!(v.vnc_quality, VncQuality::Lossless, "edit and retry");
            });
        })
        .unwrap();
    }

    #[gpui::test]
    fn vnc_auto_resize_defaults_off_and_resizes_when_enabled(cx: &mut gpui::TestAppContext) {
        let vnc = VncSession {
            host: "127.0.0.1".into(),
            port: 1,
            ..Default::default()
        };
        let plan =
            RemoteDesktopPlan::from_vnc("VNC Host".into(), Some("bm-vnc".into()), &vnc, None);
        assert!(!plan.start_toggles.auto_resize);

        let (view, win) = open_test_view(cx, plan);
        let mut rx = cx
            .update_window(win, |_, _window, cx| {
                view.update(cx, |v, cx| {
                    assert!(!v.toggles.auto_resize, "VNC auto-resize defaults off");
                    let rx = connect_loopback(v, (640, 480));
                    // Server does not support ExtendedDesktopSize -> chip disabled.
                    let _ = v.handle_core_event(CoreEvent::DynamicResizeSupported(false), cx);
                    assert!(!v.auto_resize_chip_enabled());
                    // Server supports ExtendedDesktopSize -> chip enabled, still off by default.
                    let _ = v.handle_core_event(CoreEvent::DynamicResizeSupported(true), cx);
                    assert!(v.auto_resize_chip_enabled());
                    rx
                })
            })
            .unwrap();

        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(300));
        cx.run_until_parked();
        assert!(
            resize_requests(&mut rx).is_empty(),
            "VNC auto-resize stays off by default"
        );

        // Turn Auto-resize on -> sends RequestResize for the pane size.
        cx.update_window(win, |_, _window, cx| {
            view.update(cx, |v, cx| {
                v.toggle_auto_resize(cx);
                assert!(v.toggles.auto_resize);
            })
        })
        .unwrap();
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(300));
        cx.run_until_parked();
        let pane = cx.update(|cx| {
            let (vw, vh) = view.read(cx).viewport_pixels().expect("canvas drawn");
            aligned_resize_target(vw, vh).expect("pane big enough")
        });
        assert_eq!(resize_requests(&mut rx), vec![pane]);

        // Disconnect banner reports the auto-resize difference against the VNC bookmark.
        cx.update_window(win, |_, _window, cx| {
            view.update(cx, |v, _cx| {
                v.phase = Phase::Down(Reason::Refused);
                let more = v.with_banner(Reason::Refused, |b| b.more);
                assert!(
                    more.iter()
                        .any(|line| line.contains("Auto-resize on in this tab")),
                    "VNC disconnect banner should note Auto-resize toggle difference: {more:?}"
                );
            })
        })
        .unwrap();
    }

    #[gpui::test]
    fn vnc_quality_delivers_while_connecting_and_retries_when_channel_full(
        cx: &mut gpui::TestAppContext,
    ) {
        let plan = test_plan(RemoteDesktopProtocol::Vnc, Some("bm-vnc"));
        let (view, win) = open_test_view(cx, plan);

        // 1. While still in Phase::Connecting (with a live session), cycling sends SetVncQuality.
        let mut rx = cx
            .update_window(win, |_, _window, cx| {
                view.update(cx, |v, cx| {
                    let rx = connect_loopback(v, (640, 480));
                    v.phase = Phase::Connecting;
                    v.cycle_vnc_quality(cx);
                    assert_eq!(v.vnc_quality, VncQuality::Medium);
                    rx
                })
            })
            .unwrap();
        assert_eq!(
            rx.try_recv().ok(),
            Some(RemoteDesktopCommand::SetVncQuality(VncQuality::Medium))
        );

        // 2. When the command channel is full, rapid cycles coalesce and deliver once room opens.
        cx.update_window(win, |_, _window, cx| {
            view.update(cx, |v, cx| {
                v.phase = Phase::Connected;
                if let Some(sess) = &v.session {
                    while sess.try_send(RemoteDesktopCommand::SetClipboardEnabled(false)) {}
                }
                v.cycle_vnc_quality(cx); // Low (owed)
                v.cycle_vnc_quality(cx); // Lossless (replaces owed)
                assert_eq!(v.vnc_quality, VncQuality::Lossless);
                assert_eq!(v.owed_vnc_quality, Some(VncQuality::Lossless));
            })
        })
        .unwrap();

        // Drain the filler commands, advance clock past 100 ms retry timer -> Lossless arrives.
        while rx.try_recv().is_ok() {}
        cx.executor().advance_clock(Duration::from_millis(150));
        cx.run_until_parked();
        assert_eq!(
            rx.try_recv().ok(),
            Some(RemoteDesktopCommand::SetVncQuality(VncQuality::Lossless))
        );
        cx.update(|cx| {
            assert_eq!(view.read(cx).owed_vnc_quality, None);
        });
    }

    #[gpui::test]
    fn graphics_unsupported_shows_banner_and_reconnects_without_gfx(cx: &mut gpui::TestAppContext) {
        let mut plan = test_plan(RemoteDesktopProtocol::Rdp, Some("bm-rdp"));
        plan.gfx = true;
        let (view, win) = open_test_view(cx, plan);
        let reconnect_requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let req_c = reconnect_requests.clone();
        cx.update(|cx| {
            cx.subscribe(&view, move |_, ev: &RemoteDesktopViewEvent, _| {
                if matches!(ev, RemoteDesktopViewEvent::ReconnectRequested) {
                    req_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            })
            .detach();
        });

        cx.update_window(win, |_, window, cx| {
            view.update(cx, |v, cx| {
                // Establish a live session with clipboard, resize and typed password active.
                let _rx = connect_loopback(v, (800, 600));
                v.session_password = Some(Zeroizing::new("secret".into()));
                v.plan.clipboard_mode = RdpClipboardMode::Manual;
                let _ = v.handle_core_event(
                    CoreEvent::Connected {
                        desktop_name: "Win".into(),
                        width: 800,
                        height: 600,
                        security: None,
                    },
                    cx,
                );
                let _ = v.handle_core_event(CoreEvent::DynamicResizeSupported(true), cx);
                let _ = v.handle_core_event(CoreEvent::ServerClipboard("hello".into()), cx);
                assert!(v.session.is_some());
                assert!(v.remote_clipboard.is_some());
                assert!(v.resize.is_supported());

                // Terminal GraphicsUnsupported event tears down state and enters Phase::Down.
                let (keep_going, need_pw) =
                    v.handle_core_event(CoreEvent::GraphicsUnsupported { codec: 0x000B }, cx);
                assert!(!keep_going);
                assert!(!need_pw);
                assert!(matches!(
                    v.phase,
                    Phase::Down(Reason::RdpGraphicsUnsupported { codec: 0x000B })
                ));
                assert!(v.session.is_none());
                assert!(v.remote_clipboard.is_none());
                assert!(!v.resize.is_supported());
                assert_eq!(v.resize.phase(), ResizePhase::Unsupported);
                assert!(v.plan.gfx, "gfx stays true until the user clicks fallback");

                // Banner shows the exact headline and fallback button flag.
                let (headline, fallback) = v
                    .with_banner(Reason::RdpGraphicsUnsupported { codec: 0x000B }, |b| {
                        (b.shown.headline.clone(), b.shown.reconnect_without_gfx)
                    });
                assert_eq!(
                    headline,
                    "This server uses a picture format NekoTerm cannot show"
                );
                assert!(fallback);

                // Clicking the primary action on a bookmark tab turns off gfx for this tab and
                // routes through ask_reconnect -> ReconnectRequested so bookmark/vault/external
                // secrets are reloaded.
                v.on_banner_click(Click::Act(Action::Reconnect), window, cx);
                assert!(!v.plan.gfx);
                assert!(v.gfx_disabled_for_tab);
                assert!(v.reconnecting());
                assert!(matches!(
                    v.phase,
                    Phase::Down(Reason::RdpGraphicsUnsupported { codec: 0x000B })
                ));
            });
        })
        .unwrap();

        assert_eq!(
            reconnect_requests.load(std::sync::atomic::Ordering::SeqCst),
            1
        );

        cx.update_window(win, |_, window, cx| {
            view.update(cx, |v, cx| {
                // Root reloads the bookmark (with gfx = true) and calls restart(): for the same
                // host and port, plan.gfx stays false and the tab connects.
                let mut same_host = test_plan(RemoteDesktopProtocol::Rdp, Some("bm-rdp"));
                same_host.gfx = true;
                v.restart(same_host, window, cx);
                assert!(!v.plan.gfx);
                assert!(v.gfx_disabled_for_tab);
                assert!(matches!(v.phase, Phase::Connecting));

                // A later bookmark reconnect to the same host still keeps gfx off in this tab.
                v.phase = Phase::Down(Reason::ConnectionLost("drop".into()));
                let mut same_host_again = test_plan(RemoteDesktopProtocol::Rdp, Some("bm-rdp"));
                same_host_again.gfx = true;
                v.restart(same_host_again, window, cx);
                assert!(!v.plan.gfx);
                assert!(v.gfx_disabled_for_tab);

                // Moving the bookmark to a different host clears the per-tab override.
                v.phase = Phase::Down(Reason::ConnectionLost("drop".into()));
                let mut other_host = test_plan(RemoteDesktopProtocol::Rdp, Some("bm-rdp"));
                other_host.host = "127.0.0.2".into();
                other_host.gfx = true;
                v.restart(other_host, window, cx);
                assert!(v.plan.gfx);
                assert!(!v.gfx_disabled_for_tab);
            });
        })
        .unwrap();
    }

    #[gpui::test]
    fn graphics_unsupported_quick_connect_reconnects_directly_without_gfx(
        cx: &mut gpui::TestAppContext,
    ) {
        let mut plan = test_plan(RemoteDesktopProtocol::Rdp, None);
        plan.gfx = true;
        let (view, win) = open_test_view(cx, plan);
        let reconnect_requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let req_c = reconnect_requests.clone();
        cx.update(|cx| {
            cx.subscribe(&view, move |_, ev: &RemoteDesktopViewEvent, _| {
                if matches!(ev, RemoteDesktopViewEvent::ReconnectRequested) {
                    req_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            })
            .detach();
        });

        cx.update_window(win, |_, window, cx| {
            view.update(cx, |v, cx| {
                let _rx = connect_loopback(v, (800, 600));
                v.session_password = Some(Zeroizing::new("secret".into()));
                let _ = v.handle_core_event(CoreEvent::GraphicsUnsupported { codec: 0x000B }, cx);
                assert!(matches!(
                    v.phase,
                    Phase::Down(Reason::RdpGraphicsUnsupported { codec: 0x000B })
                ));

                v.on_banner_click(Click::Act(Action::Reconnect), window, cx);
                assert!(!v.plan.gfx);
                assert!(v.gfx_disabled_for_tab);
                assert!(matches!(v.phase, Phase::Connecting));
            });
        })
        .unwrap();
        assert_eq!(
            reconnect_requests.load(std::sync::atomic::Ordering::SeqCst),
            0
        );
    }

    #[gpui::test]
    fn submit_edit_clears_gfx_disabled_for_tab_only_on_target_change(
        cx: &mut gpui::TestAppContext,
    ) {
        let mut plan = test_plan(RemoteDesktopProtocol::Rdp, None);
        plan.gfx = true;
        let (view, win) = open_test_view(cx, plan);

        cx.update_window(win, |_, window, cx| {
            view.update(cx, |v, cx| {
                let _rx = connect_loopback(v, (800, 600));
                v.session_password = Some(Zeroizing::new("secret".into()));
                let _ = v.handle_core_event(CoreEvent::GraphicsUnsupported { codec: 0x000B }, cx);
                v.on_banner_click(Click::Act(Action::Reconnect), window, cx);
                assert!(!v.plan.gfx);
                assert!(v.gfx_disabled_for_tab);

                // Editing only username/domain on the same host and port keeps gfx off.
                v.phase = Phase::Down(Reason::Refused);
                v.open_edit('e', window, cx);
                v.down_state.edit = Some(EditForm::open(
                    FormKind::Rdp,
                    &["127.0.0.1".into(), "1".into(), r"OTHER\bob".into()],
                    'e',
                    |this: &mut RemoteDesktopView, ev, window, cx| {
                        this.on_edit_event(ev, window, cx)
                    },
                    window,
                    cx,
                ));
                v.submit_edit(window, cx);
                assert!(!v.plan.gfx);
                assert!(v.gfx_disabled_for_tab);

                // Changing the port clears the per-tab fallback and restores plan.gfx = true.
                v.phase = Phase::Down(Reason::Refused);
                v.open_edit('e', window, cx);
                v.down_state.edit = Some(EditForm::open(
                    FormKind::Rdp,
                    &["127.0.0.1".into(), "3390".into(), r"OTHER\bob".into()],
                    'e',
                    |this: &mut RemoteDesktopView, ev, window, cx| {
                        this.on_edit_event(ev, window, cx)
                    },
                    window,
                    cx,
                ));
                v.submit_edit(window, cx);
                assert!(v.plan.gfx);
                assert!(!v.gfx_disabled_for_tab);

                // Re-trigger fallback, then change host: also clears fallback and restores gfx.
                let _rx2 = connect_loopback(v, (800, 600));
                v.session_password = Some(Zeroizing::new("secret".into()));
                let _ = v.handle_core_event(CoreEvent::GraphicsUnsupported { codec: 0x000B }, cx);
                v.on_banner_click(Click::Act(Action::Reconnect), window, cx);
                assert!(!v.plan.gfx);
                assert!(v.gfx_disabled_for_tab);

                v.phase = Phase::Down(Reason::Refused);
                v.open_edit('e', window, cx);
                v.down_state.edit = Some(EditForm::open(
                    FormKind::Rdp,
                    &["127.0.0.2".into(), "3390".into(), r"OTHER\bob".into()],
                    'e',
                    |this: &mut RemoteDesktopView, ev, window, cx| {
                        this.on_edit_event(ev, window, cx)
                    },
                    window,
                    cx,
                ));
                v.submit_edit(window, cx);
                assert!(v.plan.gfx);
                assert!(!v.gfx_disabled_for_tab);

                // Explicitly disabled gfx (not via fallback) stays false across host edits.
                v.plan.gfx = false;
                assert!(!v.gfx_disabled_for_tab);
                v.phase = Phase::Down(Reason::Refused);
                v.open_edit('e', window, cx);
                v.down_state.edit = Some(EditForm::open(
                    FormKind::Rdp,
                    &["127.0.0.3".into(), "3390".into(), r"OTHER\bob".into()],
                    'e',
                    |this: &mut RemoteDesktopView, ev, window, cx| {
                        this.on_edit_event(ev, window, cx)
                    },
                    window,
                    cx,
                ));
                v.submit_edit(window, cx);
                assert!(!v.plan.gfx);
                assert!(!v.gfx_disabled_for_tab);
            });
        })
        .unwrap();
    }

    #[gpui::test]
    fn audio_mute_toggle_sends_command_survives_reconnect_and_works_in_view_only(
        cx: &mut gpui::TestAppContext,
    ) {
        let mut plan = test_plan(RemoteDesktopProtocol::Rdp, Some("bm-audio"));
        plan.play_sound = true;
        let (view, win) = open_test_view(cx, plan);

        let mut rx = cx
            .update_window(win, |_, _window, cx| {
                view.update(cx, |v, cx| {
                    let rx = connect_loopback(v, (800, 600));
                    assert!(!v.audio_muted);
                    v.toggle_audio_mute(cx);
                    assert!(v.audio_muted);
                    rx
                })
            })
            .unwrap();
        assert_eq!(
            rx.try_recv().ok(),
            Some(RemoteDesktopCommand::SetAudioMuted(true))
        );

        // View-only mode must NOT prevent muting or unmuting remote audio.
        cx.update_window(win, |_, _window, cx| {
            view.update(cx, |v, cx| {
                v.set_view_only(true, cx);
                v.toggle_audio_mute(cx); // unmute
                v.toggle_audio_mute(cx); // mute again
                assert!(v.toggles.view_only);
                assert!(v.audio_muted);
            })
        })
        .unwrap();
        let mut cmds = Vec::new();
        while let Ok(c) = rx.try_recv() {
            cmds.push(c);
        }
        assert!(cmds.contains(&RemoteDesktopCommand::SetAudioMuted(false)));
        assert!(cmds.contains(&RemoteDesktopCommand::SetAudioMuted(true)));

        // When the command channel is full, audio mute retries once room opens.
        cx.update_window(win, |_, _window, cx| {
            view.update(cx, |v, cx| {
                if let Some(sess) = &v.session {
                    while sess.try_send(RemoteDesktopCommand::SetClipboardEnabled(false)) {}
                }
                v.toggle_audio_mute(cx); // false (owed)
                assert!(!v.audio_muted);
                assert_eq!(v.owed_audio_muted, Some(false));
            })
        })
        .unwrap();
        while rx.try_recv().is_ok() {}
        cx.executor().advance_clock(Duration::from_millis(150));
        cx.run_until_parked();
        assert_eq!(
            rx.try_recv().ok(),
            Some(RemoteDesktopCommand::SetAudioMuted(false))
        );
        cx.update(|cx| {
            assert_eq!(view.read(cx).owed_audio_muted, None);
        });

        // Reconnect preserves tab-owned audio_muted and re-sends SetAudioMuted(true) on connect.
        let mut rx2 = cx
            .update_window(win, |_, window, cx| {
                view.update(cx, |v, cx| {
                    v.toggle_audio_mute(cx); // muted = true
                    assert!(v.audio_muted);
                    v.phase = Phase::Down(Reason::ServerClosed);
                    let mut next = test_plan(RemoteDesktopProtocol::Rdp, Some("bm-audio"));
                    next.play_sound = true;
                    v.restart(next, window, cx);
                    assert!(v.audio_muted, "mute must survive reconnect");

                    // Connect a fresh loopback session and deliver Connected -> SetAudioMuted(true).
                    let rx2 = connect_loopback(v, (800, 600));
                    let _ = v.handle_core_event(
                        CoreEvent::Connected {
                            desktop_name: "Win".into(),
                            width: 800,
                            height: 600,
                            security: None,
                        },
                        cx,
                    );
                    rx2
                })
            })
            .unwrap();
        assert_eq!(
            rx2.try_recv().ok(),
            Some(RemoteDesktopCommand::SetAudioMuted(true))
        );
    }

    #[gpui::test]
    fn clipboard_image_offer_request_receive_disconnect_and_private_mode(
        cx: &mut gpui::TestAppContext,
    ) {
        let mut plan = test_plan(RemoteDesktopProtocol::Rdp, Some("bm-img"));
        plan.clipboard_mode = RdpClipboardMode::Bidirectional;
        plan.clipboard_images = true;
        let (view, win) = open_test_view(cx, plan);

        let notices = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let notices_c = Arc::clone(&notices);
        cx.update(|cx| {
            cx.subscribe(&view, move |_, ev: &RemoteDesktopViewEvent, _| {
                if let RemoteDesktopViewEvent::Notice(msg) = ev {
                    notices_c.lock().unwrap().push(msg.clone());
                }
            })
            .detach();
        });

        let png: Arc<[u8]> = Arc::from(
            crate::image_clipboard::encode_rgba8_to_png(2, 2, &[255u8; 16]).expect("encode png"),
        );

        let mut rx = cx
            .update_window(win, |_, _window, cx| {
                view.update(cx, |v, cx| {
                    let rx = connect_loopback(v, (800, 600));
                    assert!(v.effective_clipboard_images());
                    assert!(!v.remote_image_offered);

                    // 1. Server offers an image -> chip becomes available; no auto-fetch.
                    let _ = v.handle_core_event(CoreEvent::ServerClipboardImageOffered, cx);
                    assert!(v.remote_image_offered);
                    assert!(!v.remote_image_pending);
                    rx
                })
            })
            .unwrap();
        assert!(
            rx.try_recv().is_err(),
            "image must not be auto-fetched on offer"
        );

        // 2. Clicking "Copy remote image" sends RequestClipboardImage.
        cx.update_window(win, |_, _window, cx| {
            view.update(cx, |v, cx| {
                v.request_remote_clipboard_image(cx);
                assert!(v.remote_image_pending);
            })
        })
        .unwrap();
        assert_eq!(
            rx.try_recv().ok(),
            Some(RemoteDesktopCommand::RequestClipboardImage)
        );

        // 3. Receiving ServerClipboardImage succeeds (using test decode hook) and emits notice.
        let png_c = Arc::clone(&png);
        cx.update_window(win, |_, _window, cx| {
            view.update(cx, |v, cx| {
                let _ = v.handle_core_event(CoreEvent::ServerClipboardImage(png_c), cx);
            })
        })
        .unwrap();
        cx.run_until_parked();
        assert!(
            notices
                .lock()
                .unwrap()
                .iter()
                .any(|n| n == "Copied remote image to clipboard."),
            "notices: {:?}",
            notices.lock().unwrap()
        );
        cx.update(|cx| {
            let v = view.read(cx);
            assert!(!v.remote_image_pending);
            assert!(v.remote_image_saveable.is_none());
        });

        // 4. Wayland data-control unavailable stores PNG for "Save image as..." and notifies.
        let png_w = Arc::clone(&png);
        cx.update_window(win, |_, _window, cx| {
            view.update(cx, |v, cx| {
                v.test_image_clip_result = Some(Err(
                    crate::image_clipboard::ImageClipboardError::WaylandDataControlUnavailable,
                ));
                let _ = v.handle_core_event(CoreEvent::ServerClipboardImage(png_w), cx);
            })
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            let v = view.read(cx);
            assert_eq!(v.remote_image_saveable.as_deref(), Some(png.as_ref()));
        });
        assert!(
            notices
                .lock()
                .unwrap()
                .iter()
                .any(|n| n.contains("Wayland data-control unavailable")),
            "notices: {:?}",
            notices.lock().unwrap()
        );

        // 5. Outbound OS clipboard image sends ClientClipboardImage and deduplicates.
        let outbound_png =
            crate::image_clipboard::encode_rgba8_to_png(3, 2, &[42u8; 24]).expect("outbound png");
        cx.update(|cx| {
            cx.write_to_clipboard(ClipboardItem::new_image(&gpui::Image::from_bytes(
                gpui::ImageFormat::Png,
                outbound_png,
            )));
        });
        cx.update_window(win, |_, _window, cx| {
            view.update(cx, |v, cx| {
                v.send_os_clipboard_to_remote(cx, false);
                // Second non-forced sync is deduplicated by last_synced_image_hash.
                v.send_os_clipboard_to_remote(cx, false);
            })
        })
        .unwrap();
        cx.run_until_parked();
        assert!(matches!(
            rx.try_recv().ok(),
            Some(RemoteDesktopCommand::ClientClipboardImage(_))
        ));
        assert!(rx.try_recv().is_err(), "duplicate image must be skipped");

        // 6. Disconnect clears all image clipboard state.
        cx.update_window(win, |_, _window, cx| {
            view.update(cx, |v, cx| {
                let _ = v.handle_core_event(
                    CoreEvent::Disconnected(DisconnectReason::ServerClosed("bye".into())),
                    cx,
                );
                assert!(!v.remote_image_offered);
                assert!(!v.remote_image_pending);
                assert!(v.remote_image_saveable.is_none());
                assert!(v.last_synced_image_hash.is_none());
            })
        })
        .unwrap();

        // 7. Private tabs clamp clipboard to Manual so focus-in never auto-sends clipboard images.
        let mut priv_plan = test_plan(RemoteDesktopProtocol::Rdp, Some("bm-priv"));
        priv_plan.clipboard_mode = RdpClipboardMode::Bidirectional;
        priv_plan.clipboard_images = true;
        priv_plan.private = true;
        let (priv_view, priv_win) = open_test_view(cx, priv_plan);
        let mut priv_rx = cx
            .update_window(priv_win, |_, _window, cx| {
                priv_view.update(cx, |v, cx| {
                    let rx = connect_loopback(v, (800, 600));
                    assert_eq!(v.effective_clipboard_mode(), RdpClipboardMode::Manual);
                    assert!(v.effective_clipboard_images());
                    v.on_pane_focus_in(cx);
                    rx
                })
            })
            .unwrap();
        assert!(
            priv_rx.try_recv().is_err(),
            "private tabs must keep image clipboard manual-only on focus"
        );
    }

    #[gpui::test]
    fn clipboard_image_failed_cleared_text_and_outbound_sync_clear_state(
        cx: &mut gpui::TestAppContext,
    ) {
        let mut plan = test_plan(RemoteDesktopProtocol::Rdp, Some("bm-img-state"));
        plan.clipboard_mode = RdpClipboardMode::Bidirectional;
        plan.clipboard_images = true;
        let (view, win) = open_test_view(cx, plan);

        let notices = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let notices_c = Arc::clone(&notices);
        cx.update(|cx| {
            cx.subscribe(&view, move |_, ev: &RemoteDesktopViewEvent, _| {
                if let RemoteDesktopViewEvent::Notice(msg) = ev {
                    notices_c.lock().unwrap().push(msg.clone());
                }
            })
            .detach();
        });

        let mut rx = cx
            .update_window(win, |_, _window, cx| {
                view.update(cx, |v, cx| {
                    let rx = connect_loopback(v, (800, 600));
                    // 1. Server offers image -> request -> ServerClipboardImageFailed clears
                    //    pending and emits a notice so the chip never wedges on "Copying image...".
                    let _ = v.handle_core_event(CoreEvent::ServerClipboardImageOffered, cx);
                    v.request_remote_clipboard_image(cx);
                    assert!(v.remote_image_offered);
                    assert!(v.remote_image_pending);

                    let _ = v.handle_core_event(CoreEvent::ServerClipboardImageFailed, cx);
                    assert!(!v.remote_image_pending);
                    assert!(v.remote_image_offered);
                    rx
                })
            })
            .unwrap();
        assert_eq!(
            rx.try_recv().ok(),
            Some(RemoteDesktopCommand::RequestClipboardImage)
        );
        assert!(
            notices
                .lock()
                .unwrap()
                .iter()
                .any(|n| n == "Could not copy remote image."),
            "notices: {:?}",
            notices.lock().unwrap()
        );

        // 2. ServerClipboard (text) clears remote_image_pending.
        cx.update_window(win, |_, _window, cx| {
            view.update(cx, |v, cx| {
                v.request_remote_clipboard_image(cx);
                assert!(v.remote_image_pending);
                let _ = v.handle_core_event(CoreEvent::ServerClipboard("plain text".into()), cx);
                assert!(!v.remote_image_pending);
            })
        })
        .unwrap();
        while rx.try_recv().is_ok() {}

        // 3. ServerClipboardImageCleared clears both offered and pending.
        cx.update_window(win, |_, _window, cx| {
            view.update(cx, |v, cx| {
                let _ = v.handle_core_event(CoreEvent::ServerClipboardImageOffered, cx);
                v.request_remote_clipboard_image(cx);
                assert!(v.remote_image_offered);
                assert!(v.remote_image_pending);

                let _ = v.handle_core_event(CoreEvent::ServerClipboardImageCleared, cx);
                assert!(!v.remote_image_offered);
                assert!(!v.remote_image_pending);
            })
        })
        .unwrap();
        while rx.try_recv().is_ok() {}

        // 4. Sending local TEXT clears remote_image_offered and remote_image_pending immediately.
        cx.update(|cx| {
            cx.write_to_clipboard(ClipboardItem::new_string("overwrite remote".into()));
        });
        cx.update_window(win, |_, _window, cx| {
            view.update(cx, |v, cx| {
                let _ = v.handle_core_event(CoreEvent::ServerClipboardImageOffered, cx);
                v.request_remote_clipboard_image(cx);
                assert!(v.remote_image_offered);
                assert!(v.remote_image_pending);

                v.send_os_clipboard_to_remote(cx, false);
                assert!(!v.remote_image_offered);
                assert!(!v.remote_image_pending);
            })
        })
        .unwrap();
        let mut saw_text = false;
        while let Ok(cmd) = rx.try_recv() {
            if matches!(cmd, RemoteDesktopCommand::ClientClipboard(ref s) if s == "overwrite remote")
            {
                saw_text = true;
            }
        }
        assert!(saw_text, "expected local text to be sent to remote");

        // 5. Sending local IMAGE clears offered/pending immediately and encodes off-UI thread.
        let local_png =
            crate::image_clipboard::encode_rgba8_to_png(2, 2, &[99u8; 16]).expect("encode png");
        cx.update(|cx| {
            cx.write_to_clipboard(ClipboardItem::new_image(&gpui::Image::from_bytes(
                gpui::ImageFormat::Png,
                local_png,
            )));
        });
        cx.update_window(win, |_, _window, cx| {
            view.update(cx, |v, cx| {
                let _ = v.handle_core_event(CoreEvent::ServerClipboardImageOffered, cx);
                v.request_remote_clipboard_image(cx);
                assert!(v.remote_image_offered);
                assert!(v.remote_image_pending);

                v.send_os_clipboard_to_remote(cx, false);
                assert!(!v.remote_image_offered);
                assert!(!v.remote_image_pending);
            })
        })
        .unwrap();
        cx.run_until_parked();
        let mut saw_img = false;
        while let Ok(cmd) = rx.try_recv() {
            if matches!(cmd, RemoteDesktopCommand::ClientClipboardImage(_)) {
                saw_img = true;
            }
        }
        assert!(saw_img, "expected local image to be sent to remote");
    }

    #[gpui::test]
    fn stale_clipboard_image_write_does_not_leak_across_disconnect_or_reconnect(
        cx: &mut gpui::TestAppContext,
    ) {
        let mut plan = test_plan(RemoteDesktopProtocol::Rdp, Some("bm-img-stale"));
        plan.clipboard_mode = RdpClipboardMode::Bidirectional;
        plan.clipboard_images = true;
        let (view, win) = open_test_view(cx, plan);

        let notices = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let notices_c = Arc::clone(&notices);
        cx.update(|cx| {
            cx.subscribe(&view, move |_, ev: &RemoteDesktopViewEvent, _| {
                if let RemoteDesktopViewEvent::Notice(msg) = ev {
                    notices_c.lock().unwrap().push(msg.clone());
                }
            })
            .detach();
        });

        let png: Arc<[u8]> = Arc::from(
            crate::image_clipboard::encode_rgba8_to_png(2, 2, &[123u8; 16]).expect("encode png"),
        );

        // Start async clipboard write on session 1, then immediately disconnect and reconnect
        // session 2 before the background task completes.
        let _rx2 = cx
            .update_window(win, |_, _window, cx| {
                view.update(cx, |v, cx| {
                    let _rx1 = connect_loopback(v, (800, 600));
                    v.test_image_clip_result = Some(Err(
                        crate::image_clipboard::ImageClipboardError::WaylandDataControlUnavailable,
                    ));
                    let _ = v.handle_core_event(CoreEvent::ServerClipboardImage(png), cx);
                    let _ = v.handle_core_event(
                        CoreEvent::Disconnected(DisconnectReason::ServerClosed("bye".into())),
                        cx,
                    );
                    connect_loopback(v, (800, 600))
                })
            })
            .unwrap();

        cx.run_until_parked();
        cx.update(|cx| {
            let v = view.read(cx);
            assert!(
                v.remote_image_saveable.is_none(),
                "stale write from earlier session must not populate remote_image_saveable"
            );
        });
        assert!(
            notices.lock().unwrap().is_empty(),
            "stale write from earlier session must not emit notices: {:?}",
            notices.lock().unwrap()
        );
    }
}
