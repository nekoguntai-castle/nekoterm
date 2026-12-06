//! Mouse reporting to terminal applications (xterm protocols) and the
//! decision what the wheel does in each terminal mode.
//!
//! Pure functions of the emulator's mode flags, so they are unit-tested
//! without a window.

use alacritty_terminal::term::TermMode;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Left,
    Middle,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Press(Button),
    Release(Button),
    /// Motion with a button held.
    Drag(Button),
    /// Motion with no button held.
    Move,
    WheelUp,
    WheelDown,
}

/// One event to report, at a 0-based cell.
#[derive(Clone, Copy, Debug)]
pub struct Report {
    pub kind: Kind,
    pub col: usize,
    pub row: usize,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

/// True when the application asked for mouse events and the user is not
/// holding Shift (Shift bypasses reporting so text can still be selected).
pub fn reporting(mode: TermMode, shift: bool) -> bool {
    mode.intersects(TermMode::MOUSE_MODE) && !shift
}

/// Does the active mode (1000 click, 1002 button-event, 1003 any-event) want this kind of event?
pub fn tracks(mode: TermMode, kind: Kind) -> bool {
    match kind {
        Kind::Press(_) | Kind::Release(_) | Kind::WheelUp | Kind::WheelDown => {
            mode.intersects(TermMode::MOUSE_MODE)
        }
        Kind::Drag(_) => mode.intersects(TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION),
        Kind::Move => mode.contains(TermMode::MOUSE_MOTION),
    }
}

fn button_bits(b: Button) -> u16 {
    match b {
        Button::Left => 0,
        Button::Middle => 1,
        Button::Right => 2,
    }
}

/// The escape sequence for `r`, or `None` when the mode does not track it or
/// the position cannot be expressed in the active encoding.
///
/// Encodings: SGR (1006) `CSI < b ; x ; y M|m`; UTF-8 (1005) and the default
/// X10-style `CSI M b x y` with every value offset by 32 (default encoding
/// reaches column 222, UTF-8 up to 2014). urxvt (1015) is not offered by
/// alacritty_terminal's mode flags and is not implemented.
pub fn encode(mode: TermMode, r: Report) -> Option<Vec<u8>> {
    if !tracks(mode, r.kind) {
        return None;
    }
    let sgr = mode.contains(TermMode::SGR_MOUSE);
    let mut cb: u16 = match r.kind {
        Kind::Press(b) => button_bits(b),
        // Legacy encodings cannot say which button was released.
        Kind::Release(b) => {
            if sgr {
                button_bits(b)
            } else {
                3
            }
        }
        Kind::Drag(b) => button_bits(b) + 32,
        Kind::Move => 3 + 32,
        Kind::WheelUp => 64,
        Kind::WheelDown => 65,
    };
    if r.shift {
        cb += 4;
    }
    if r.alt {
        cb += 8;
    }
    if r.ctrl {
        cb += 16;
    }
    let (x, y) = (r.col + 1, r.row + 1);
    if sgr {
        let end = if matches!(r.kind, Kind::Release(_)) {
            'm'
        } else {
            'M'
        };
        return Some(format!("\x1b[<{cb};{x};{y}{end}").into_bytes());
    }
    let mut out = b"\x1b[M".to_vec();
    let utf8 = mode.contains(TermMode::UTF8_MOUSE);
    for v in [usize::from(cb), x, y] {
        let v = v + 32;
        if utf8 {
            // Two bytes up to 2047.
            let c = char::from_u32(u32::try_from(v).ok()?).filter(|_| v <= 2047)?;
            let mut buf = [0u8; 4];
            out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
        } else {
            out.push(u8::try_from(v).ok()?);
        }
    }
    Some(out)
}

/// What the mouse wheel does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wheel {
    /// Report wheel events to the application.
    Report,
    /// Send cursor-up/down keys (alternate scroll: full-screen app without mouse mode).
    Arrows { app_cursor: bool },
    /// Scroll the local scrollback.
    Scrollback,
}

pub fn wheel_action(mode: TermMode, shift: bool) -> Wheel {
    if reporting(mode, shift) {
        Wheel::Report
    } else if mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL)
        && !mode.intersects(TermMode::MOUSE_MODE)
    {
        Wheel::Arrows {
            app_cursor: mode.contains(TermMode::APP_CURSOR),
        }
    } else {
        Wheel::Scrollback
    }
}

/// The key the wheel turns into for [`Wheel::Arrows`]; scrolling up is cursor up.
pub fn wheel_arrow(up: bool, app_cursor: bool) -> &'static [u8] {
    match (up, app_cursor) {
        (true, true) => b"\x1bOA",
        (true, false) => b"\x1b[A",
        (false, true) => b"\x1bOB",
        (false, false) => b"\x1b[B",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rep(kind: Kind, col: usize, row: usize) -> Report {
        Report {
            kind,
            col,
            row,
            ctrl: false,
            alt: false,
            shift: false,
        }
    }

    const CLICK: TermMode = TermMode::MOUSE_REPORT_CLICK;

    #[test]
    fn nothing_is_reported_without_a_mouse_mode() {
        for k in [Kind::Press(Button::Left), Kind::WheelUp, Kind::Move] {
            assert_eq!(encode(TermMode::NONE, rep(k, 0, 0)), None);
        }
        assert!(!reporting(
            TermMode::SGR_MOUSE | TermMode::ALT_SCREEN,
            false
        ));
    }

    #[test]
    fn default_encoding_matches_xterm() {
        // ESC [ M, button 0 + 32, column 1 + 32, row 1 + 32
        assert_eq!(
            encode(CLICK, rep(Kind::Press(Button::Left), 0, 0)).as_deref(),
            Some(&b"\x1b[M !!"[..])
        );
        // Release is button 3 in the legacy encoding.
        assert_eq!(
            encode(CLICK, rep(Kind::Release(Button::Left), 0, 0)).as_deref(),
            Some(&b"\x1b[M#!!"[..])
        );
        assert_eq!(
            encode(CLICK, rep(Kind::Press(Button::Right), 9, 4)).as_deref(),
            Some(&b"\x1b[M\"*%"[..])
        );
        assert_eq!(
            encode(CLICK, rep(Kind::WheelUp, 0, 0)).as_deref(),
            Some(&b"\x1b[M`!!"[..])
        );
        assert_eq!(
            encode(CLICK, rep(Kind::WheelDown, 0, 0)).as_deref(),
            Some(&b"\x1b[Ma!!"[..])
        );
    }

    #[test]
    fn default_encoding_cannot_reach_far_columns_but_utf8_can() {
        assert!(encode(CLICK, rep(Kind::Press(Button::Left), 222, 0)).is_some());
        assert_eq!(encode(CLICK, rep(Kind::Press(Button::Left), 223, 0)), None);
        let utf8 = CLICK | TermMode::UTF8_MOUSE;
        // column 300 (index 299): 300 + 32 = 332 = U+014C, two bytes
        assert_eq!(
            encode(utf8, rep(Kind::Press(Button::Left), 299, 0)).as_deref(),
            Some(&b"\x1b[M \xc5\x8c!"[..])
        );
        assert_eq!(encode(utf8, rep(Kind::Press(Button::Left), 2100, 0)), None);
    }

    #[test]
    fn sgr_encoding() {
        let m = CLICK | TermMode::SGR_MOUSE;
        assert_eq!(
            encode(m, rep(Kind::Press(Button::Left), 4, 9)).as_deref(),
            Some(&b"\x1b[<0;5;10M"[..])
        );
        // SGR keeps the button on release and ends with a lower-case m.
        assert_eq!(
            encode(m, rep(Kind::Release(Button::Left), 4, 9)).as_deref(),
            Some(&b"\x1b[<0;5;10m"[..])
        );
        assert_eq!(
            encode(m, rep(Kind::Press(Button::Middle), 0, 0)).as_deref(),
            Some(&b"\x1b[<1;1;1M"[..])
        );
        assert_eq!(
            encode(m, rep(Kind::Release(Button::Right), 0, 0)).as_deref(),
            Some(&b"\x1b[<2;1;1m"[..])
        );
        assert_eq!(
            encode(m, rep(Kind::WheelUp, 4, 9)).as_deref(),
            Some(&b"\x1b[<64;5;10M"[..])
        );
        assert_eq!(
            encode(m, rep(Kind::WheelDown, 4, 9)).as_deref(),
            Some(&b"\x1b[<65;5;10M"[..])
        );
        // No column limit in SGR.
        assert_eq!(
            encode(m, rep(Kind::Press(Button::Left), 999, 0)).as_deref(),
            Some(&b"\x1b[<0;1000;1M"[..])
        );
    }

    #[test]
    fn modifiers_are_added_to_the_button_code() {
        let m = CLICK | TermMode::SGR_MOUSE;
        let mut r = rep(Kind::Press(Button::Left), 0, 0);
        r.ctrl = true;
        assert_eq!(encode(m, r).as_deref(), Some(&b"\x1b[<16;1;1M"[..]));
        r.alt = true;
        assert_eq!(encode(m, r).as_deref(), Some(&b"\x1b[<24;1;1M"[..]));
        r.shift = true;
        assert_eq!(encode(m, r).as_deref(), Some(&b"\x1b[<28;1;1M"[..]));
    }

    #[test]
    fn motion_depends_on_the_tracking_mode() {
        let sgr = TermMode::SGR_MOUSE;
        let drag = Kind::Drag(Button::Left);
        // 1000: clicks only.
        assert_eq!(encode(CLICK | sgr, rep(drag, 1, 1)), None);
        assert_eq!(encode(CLICK | sgr, rep(Kind::Move, 1, 1)), None);
        // 1002: drags, not bare motion.
        let btn = TermMode::MOUSE_DRAG | sgr;
        assert_eq!(
            encode(btn, rep(drag, 1, 1)).as_deref(),
            Some(&b"\x1b[<32;2;2M"[..])
        );
        assert_eq!(encode(btn, rep(Kind::Move, 1, 1)), None);
        assert_eq!(
            encode(btn, rep(Kind::Press(Button::Left), 1, 1)).as_deref(),
            Some(&b"\x1b[<0;2;2M"[..])
        );
        // 1003: everything; bare motion is button 3 + 32.
        let any = TermMode::MOUSE_MOTION | sgr;
        assert_eq!(
            encode(any, rep(Kind::Move, 1, 1)).as_deref(),
            Some(&b"\x1b[<35;2;2M"[..])
        );
        assert_eq!(
            encode(any, rep(Kind::Drag(Button::Right), 1, 1)).as_deref(),
            Some(&b"\x1b[<34;2;2M"[..])
        );
        assert_eq!(
            encode(TermMode::MOUSE_MOTION, rep(Kind::Move, 0, 0)).as_deref(),
            Some(&b"\x1b[MC!!"[..])
        );
    }

    #[test]
    fn shift_bypasses_reporting() {
        let m = CLICK | TermMode::SGR_MOUSE;
        assert!(reporting(m, false));
        assert!(!reporting(m, true));
    }

    #[test]
    fn wheel_in_each_terminal_mode() {
        let alt = TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL;
        // Plain shell: scrollback.
        assert_eq!(wheel_action(TermMode::NONE, false), Wheel::Scrollback);
        assert_eq!(
            wheel_action(TermMode::ALTERNATE_SCROLL, false),
            Wheel::Scrollback,
            "not on the alt screen"
        );
        // Full-screen app, alternate scroll, no mouse mode: arrows.
        assert_eq!(
            wheel_action(alt, false),
            Wheel::Arrows { app_cursor: false }
        );
        assert_eq!(
            wheel_action(alt | TermMode::APP_CURSOR, false),
            Wheel::Arrows { app_cursor: true }
        );
        // Alt screen without alternate scroll: nothing to translate.
        assert_eq!(wheel_action(TermMode::ALT_SCREEN, false), Wheel::Scrollback);
        // The bug: mouse mode on top of alt screen + alternate scroll must report, not send arrows.
        assert_eq!(wheel_action(alt | CLICK, false), Wheel::Report);
        assert_eq!(
            wheel_action(alt | TermMode::MOUSE_DRAG | TermMode::SGR_MOUSE, false),
            Wheel::Report
        );
        assert_eq!(
            wheel_action(alt | TermMode::MOUSE_MOTION, false),
            Wheel::Report
        );
        // Mouse mode on the primary screen reports too.
        assert_eq!(wheel_action(CLICK, false), Wheel::Report);
        // Shift bypasses reporting; with a mouse mode on there are still no arrows.
        assert_eq!(wheel_action(alt | CLICK, true), Wheel::Scrollback);
        assert_eq!(wheel_action(CLICK, true), Wheel::Scrollback);
        assert_eq!(wheel_action(alt, true), Wheel::Arrows { app_cursor: false });
    }

    #[test]
    fn wheel_arrows() {
        assert_eq!(wheel_arrow(true, false), b"\x1b[A");
        assert_eq!(wheel_arrow(false, false), b"\x1b[B");
        assert_eq!(wheel_arrow(true, true), b"\x1bOA");
        assert_eq!(wheel_arrow(false, true), b"\x1bOB");
    }
}
