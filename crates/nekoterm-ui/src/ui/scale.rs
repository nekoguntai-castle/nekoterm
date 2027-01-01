//! The radius and type scales: one small set of named steps used by every screen.
//!
//! Pills and circles use `rounded_full()`; tiny marks (scrollbar thumbs, progress bars, colour
//! swatches, dots) keep their own tiny radius.
//!
//! Primary chrome text sizes use [`srem`] (`gpui::rems(base_px / BASE_REM)`) so changing the
//! window's rem size via `ui.chrome_scale` scales tabs, menus, dialogs, and panels independently
//! of the terminal grid font size. Because [`BASE_REM`] (`16.0`) is a power of two,
//! `srem(x) * 16.0 == px(x)` is an exact IEEE-754 identity at scale `1.0`.

/// Stored setting key under `AppSettings::extra`.
pub const CHROME_SCALE_KEY: &str = "ui.chrome_scale";
/// Minimum allowed UI chrome scale factor.
pub const CHROME_SCALE_MIN: f32 = 0.85;
/// Maximum allowed UI chrome scale factor.
pub const CHROME_SCALE_MAX: f32 = 1.35;
/// Default (identity) UI chrome scale factor.
pub const CHROME_SCALE_DEFAULT: f32 = 1.0;
/// Base GPUI rem size in logical pixels (power of two for exact IEEE-754 identity at scale 1.0).
pub const BASE_REM: f32 = 16.0;

/// Buttons, fields, chips and other small controls.
pub const R_CONTROL: f32 = 4.0;
/// Cards, list rows, panels inside a pane and sheets.
pub const R_CARD: f32 = 6.0;
/// Floating surfaces: toasts, menus, dialogs.
pub const R_FLOAT: f32 = 8.0;

/// Badges, hints and secondary captions.
pub const T_CAPTION: f32 = 11.0;
/// Secondary text and dense rows.
pub const T_SMALL: f32 = 12.0;
/// Body text and controls.
pub const T_BODY: f32 = 13.0;
/// Section headings and dialog titles.
pub const T_HEADING: f32 = 15.0;
/// Page titles.
pub const T_TITLE: f32 = 20.0;
/// Hero text.
pub const T_HERO: f32 = 24.0;

/// Convert a base logical pixel size into `gpui::Rems` relative to [`BASE_REM`].
pub const fn srem(base_px: f32) -> gpui::Rems {
    gpui::Rems(base_px / BASE_REM)
}

/// Clamp an untrusted chrome scale factor to `[CHROME_SCALE_MIN, CHROME_SCALE_MAX]`, falling back
/// to [`CHROME_SCALE_DEFAULT`] on non-finite input.
pub fn clamp_chrome_scale(v: f32) -> f32 {
    if !v.is_finite() {
        return CHROME_SCALE_DEFAULT;
    }
    v.clamp(CHROME_SCALE_MIN, CHROME_SCALE_MAX)
}

/// Scale a base logical pixel dimension by `scale`. Returns exact `base` when `scale` is
/// effectively `1.0` so default UI coordinates stay bit-for-bit identical.
pub fn scaled_px(base: f32, scale: f32) -> f32 {
    let s = clamp_chrome_scale(scale);
    if (s - 1.0).abs() < 1e-4 {
        base
    } else {
        (base * s).round()
    }
}

/// Read `ui.chrome_scale` from `AppSettings::extra`, clamped to `[0.85, 1.35]`.
pub fn chrome_scale(s: &nekoterm_store::settings::AppSettings) -> f32 {
    s.extra
        .get(CHROME_SCALE_KEY)
        .and_then(|v| v.as_f64())
        .map(|v| clamp_chrome_scale(v as f32))
        .unwrap_or(CHROME_SCALE_DEFAULT)
}

/// Write `ui.chrome_scale` into `AppSettings::extra`, removing the key when effectively `1.0`.
pub fn set_chrome_scale(s: &mut nekoterm_store::settings::AppSettings, scale: f32) {
    let clamped = clamp_chrome_scale(scale);
    if (clamped - CHROME_SCALE_DEFAULT).abs() < 1e-4 {
        s.extra.remove(CHROME_SCALE_KEY);
    } else {
        let rounded = ((f64::from(clamped)) * 100.0).round() / 100.0;
        s.extra.insert(CHROME_SCALE_KEY.to_string(), rounded.into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn srem_is_exact_identity_at_base_rem() {
        for &size in &[T_CAPTION, T_SMALL, T_BODY, T_HEADING, T_TITLE, T_HERO] {
            let resolved = srem(size).to_pixels(gpui::px(BASE_REM));
            assert_eq!(resolved, gpui::px(size), "size {size} must be exact");
        }
    }

    #[test]
    fn scaled_px_is_identity_at_one_and_clamps_bounds() {
        assert_eq!(scaled_px(30.0, 1.0), 30.0);
        assert_eq!(scaled_px(22.0, 1.00001), 22.0);
        assert_eq!(scaled_px(30.0, f32::NAN), 30.0);
        assert_eq!(scaled_px(30.0, f32::INFINITY), 30.0);
        assert_eq!(scaled_px(30.0, 1.25), 38.0);
        assert_eq!(scaled_px(22.0, 0.90), 20.0);
        assert_eq!(clamp_chrome_scale(0.1), CHROME_SCALE_MIN);
        assert_eq!(clamp_chrome_scale(9.0), CHROME_SCALE_MAX);
        assert_eq!(clamp_chrome_scale(f32::NAN), CHROME_SCALE_DEFAULT);
    }

    #[test]
    fn chrome_scale_setting_roundtrips_and_removes_default() {
        let mut s = nekoterm_store::settings::AppSettings::default();
        assert_eq!(chrome_scale(&s), 1.0);
        set_chrome_scale(&mut s, 1.25);
        assert_eq!(chrome_scale(&s), 1.25);
        assert!(s.extra.contains_key(CHROME_SCALE_KEY));
        set_chrome_scale(&mut s, 1.0);
        assert_eq!(chrome_scale(&s), 1.0);
        assert!(!s.extra.contains_key(CHROME_SCALE_KEY));
    }
}
