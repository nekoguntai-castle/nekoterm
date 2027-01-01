//! Drop-down visor window geometry and settings (`ui.visor_enabled`, `ui.visor_height_pct`,
//! `ui.minimize_to_tray`).
//!
//! The visor is a top-anchored, full-width terminal window toggled via `Action::ToggleVisor`,
//! the system tray, or `nekoterm --toggle-visor` (which works with any OS global hotkey on
//! Wayland, X11, macOS, and Windows without fragile compositor-specific key grabs).

use crate::window_hub::{MIN_WINDOW_HEIGHT, MIN_WINDOW_WIDTH};
use gpui::{Bounds, Pixels, px, size};
use nekoterm_store::settings::AppSettings;
use serde_json::json;

pub const VISOR_ENABLED_KEY: &str = "ui.visor_enabled";
pub const VISOR_HEIGHT_PCT_KEY: &str = "ui.visor_height_pct";
pub const MINIMIZE_TO_TRAY_KEY: &str = "ui.minimize_to_tray";

pub const DEFAULT_HEIGHT_PCT: u8 = 45;
pub const MIN_HEIGHT_PCT: u8 = 20;
pub const MAX_HEIGHT_PCT: u8 = 90;

pub fn enabled(s: &AppSettings) -> bool {
    s.extra
        .get(VISOR_ENABLED_KEY)
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

#[allow(dead_code)]
pub fn set_enabled(s: &mut AppSettings, value: bool) {
    if value {
        s.extra.insert(VISOR_ENABLED_KEY.into(), json!(true));
    } else {
        s.extra.remove(VISOR_ENABLED_KEY);
    }
}

pub fn height_pct(s: &AppSettings) -> u8 {
    s.extra
        .get(VISOR_HEIGHT_PCT_KEY)
        .and_then(|v| v.as_u64())
        .map(|v| v.clamp(u64::from(MIN_HEIGHT_PCT), u64::from(MAX_HEIGHT_PCT)) as u8)
        .unwrap_or(DEFAULT_HEIGHT_PCT)
}

pub fn set_height_pct(s: &mut AppSettings, pct: u8) {
    let clamped = pct.clamp(MIN_HEIGHT_PCT, MAX_HEIGHT_PCT);
    if clamped == DEFAULT_HEIGHT_PCT {
        s.extra.remove(VISOR_HEIGHT_PCT_KEY);
    } else {
        s.extra.insert(VISOR_HEIGHT_PCT_KEY.into(), json!(clamped));
    }
}

pub fn minimize_to_tray(s: &AppSettings) -> bool {
    s.extra
        .get(MINIMIZE_TO_TRAY_KEY)
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

#[allow(dead_code)]
pub fn set_minimize_to_tray(s: &mut AppSettings, value: bool) {
    if value {
        s.extra.insert(MINIMIZE_TO_TRAY_KEY.into(), json!(true));
    } else {
        s.extra.remove(MINIMIZE_TO_TRAY_KEY);
    }
}

/// Compute top-anchored, full-width visor window bounds for `display` at `height_pct`% of the
/// display height, clamped to at least `MIN_WINDOW_HEIGHT` (and at least `MIN_WINDOW_WIDTH` wide).
pub fn visor_bounds(display: Bounds<Pixels>, height_pct: u8) -> Bounds<Pixels> {
    let pct = f32::from(height_pct.clamp(MIN_HEIGHT_PCT, MAX_HEIGHT_PCT)) / 100.0;
    let dw = f32::from(display.size.width);
    let dh = f32::from(display.size.height);
    let w = if dw.is_finite() {
        dw.max(MIN_WINDOW_WIDTH)
    } else {
        MIN_WINDOW_WIDTH
    };
    let h = if dh.is_finite() && dh > 0.0 {
        let desired = (dh * pct).round();
        if dh >= MIN_WINDOW_HEIGHT {
            desired.clamp(MIN_WINDOW_HEIGHT, dh)
        } else {
            MIN_WINDOW_HEIGHT
        }
    } else {
        MIN_WINDOW_HEIGHT
    };
    Bounds::new(display.origin, size(px(w), px(h)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::point;

    #[test]
    fn visor_bounds_is_top_anchored_full_width_and_clamped() {
        let disp = Bounds::new(point(px(0.0), px(0.0)), size(px(1920.0), px(1080.0)));
        let b = visor_bounds(disp, 45);
        assert_eq!(b.origin, disp.origin);
        assert_eq!(b.size.width, px(1920.0));
        assert_eq!(b.size.height, px(486.0));

        // 20% of 1080 = 216, clamped up to MIN_WINDOW_HEIGHT (480).
        let small_pct = visor_bounds(disp, 20);
        assert_eq!(small_pct.size.height, px(MIN_WINDOW_HEIGHT));

        // Out-of-range pct clamps to [20, 90].
        let hi = visor_bounds(disp, 250);
        assert_eq!(hi.size.height, px((1080.0_f32 * 0.90).round()));
        let lo = visor_bounds(disp, 1);
        assert_eq!(lo.size.height, px(MIN_WINDOW_HEIGHT));

        // Secondary display with non-zero origin preserves top-left anchor.
        let sec = Bounds::new(point(px(1920.0), px(100.0)), size(px(2560.0), px(1440.0)));
        let bs = visor_bounds(sec, 50);
        assert_eq!(bs.origin, point(px(1920.0), px(100.0)));
        assert_eq!(bs.size.width, px(2560.0));
        assert_eq!(bs.size.height, px(720.0));
    }

    #[test]
    fn visor_and_tray_settings_round_trip() {
        let mut s = AppSettings::default();
        assert!(!enabled(&s));
        assert_eq!(height_pct(&s), DEFAULT_HEIGHT_PCT);
        assert!(!minimize_to_tray(&s));

        set_enabled(&mut s, true);
        set_height_pct(&mut s, 60);
        set_minimize_to_tray(&mut s, true);
        assert!(enabled(&s));
        assert_eq!(height_pct(&s), 60);
        assert!(minimize_to_tray(&s));

        // Clamping and default removal.
        set_height_pct(&mut s, 5);
        assert_eq!(height_pct(&s), MIN_HEIGHT_PCT);
        set_height_pct(&mut s, 99);
        assert_eq!(height_pct(&s), MAX_HEIGHT_PCT);
        set_height_pct(&mut s, DEFAULT_HEIGHT_PCT);
        assert!(!s.extra.contains_key(VISOR_HEIGHT_PCT_KEY));
        set_enabled(&mut s, false);
        set_minimize_to_tray(&mut s, false);
        assert!(!s.extra.contains_key(VISOR_ENABLED_KEY));
        assert!(!s.extra.contains_key(MINIMIZE_TO_TRAY_KEY));
    }
}
