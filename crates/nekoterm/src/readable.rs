//! Minimum contrast: text colours that would be hard to read against their background are moved
//! toward black or white until they reach a WCAG contrast ratio. Helps over a background image
//! and a see-through window, where the colour behind the text is not the theme's own.
//!
//! The ratio and the adjustment are `ui::palette::contrast` / `ensure_contrast` (the same math
//! the window chrome uses); this module adds the setting, the automatic rule and a fast check for
//! the common case where nothing needs to change (it runs per cell when a row is copied out of
//! the emulator).

use crate::ui::palette;
use alacritty_terminal::vte::ansi::Rgb;
use nekoterm_store::Color;
use nekoterm_store::settings::AppSettings;
use std::sync::OnceLock;

pub const KEY: &str = "ui.min_contrast";
/// The ratio "automatic" uses (WCAG AA for normal text).
pub const AUTO_RATIO: f32 = 4.5;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MinContrast {
    /// 4.5 : 1 when a background image is set or the window is see-through; otherwise off.
    Auto,
    Off,
    Ratio(f32),
}

pub fn parse(s: &str) -> MinContrast {
    match s {
        "off" => MinContrast::Off,
        "3" => MinContrast::Ratio(3.0),
        "4.5" => MinContrast::Ratio(4.5),
        "7" => MinContrast::Ratio(7.0),
        _ => MinContrast::Auto,
    }
}

pub fn setting(s: &AppSettings) -> MinContrast {
    s.extra
        .get(KEY)
        .and_then(|v| v.as_str())
        .map_or(MinContrast::Auto, parse)
}

/// The ratio to enforce, 0 meaning "leave colours alone".
pub fn effective(m: MinContrast, has_image: bool, see_through: bool) -> f32 {
    match m {
        MinContrast::Off => 0.0,
        MinContrast::Ratio(r) => r,
        MinContrast::Auto => {
            if has_image || see_through {
                AUTO_RATIO
            } else {
                0.0
            }
        }
    }
}

fn lut() -> &'static [f32; 256] {
    static LUT: OnceLock<[f32; 256]> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut t = [0.0f32; 256];
        for (i, v) in t.iter_mut().enumerate() {
            let s = i as f32 / 255.0;
            *v = if s <= 0.03928 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            };
        }
        t
    })
}

fn lum(c: Rgb) -> f32 {
    let t = lut();
    0.2126 * t[c.r as usize] + 0.7152 * t[c.g as usize] + 0.0722 * t[c.b as usize]
}

/// WCAG contrast ratio of two colours, 1 to 21.
pub fn ratio(a: Rgb, b: Rgb) -> f32 {
    let (la, lb) = (lum(a), lum(b));
    let (hi, lo) = if la > lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// `fg` itself when it already has `min` contrast on `bg` (or `min` is 0), else the nearest
/// colour on the way to black or white that does.
pub fn ensure(fg: Rgb, bg: Rgb, min: f32) -> Rgb {
    if min <= 1.0 || ratio(fg, bg) >= min {
        return fg;
    }
    let c = palette::ensure_contrast(
        Color::new(fg.r, fg.g, fg.b),
        Color::new(bg.r, bg.g, bg.b),
        min,
    );
    Rgb {
        r: c.r,
        g: c.g,
        b: c.b,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rgb(r: u8, g: u8, b: u8) -> Rgb {
        Rgb { r, g, b }
    }

    #[test]
    fn the_ratio_matches_wcag() {
        let (k, w) = (rgb(0, 0, 0), rgb(255, 255, 255));
        assert!((ratio(k, w) - 21.0).abs() < 0.01);
        assert!((ratio(w, k) - 21.0).abs() < 0.01);
        assert!((ratio(w, w) - 1.0).abs() < 1e-6);
        // #777 on white is the well-known 4.48 : 1 (just under AA).
        let r = ratio(rgb(0x77, 0x77, 0x77), w);
        assert!((r - 4.48).abs() < 0.02, "{r}");
        // It agrees with the chrome's own function.
        let a = palette::contrast(Color::new(0x12, 0x80, 0xe0), Color::new(0x20, 0x20, 0x30));
        assert!((ratio(rgb(0x12, 0x80, 0xe0), rgb(0x20, 0x20, 0x30)) - a).abs() < 0.01);
    }

    #[test]
    fn a_readable_pair_is_left_alone() {
        let fg = rgb(0xdd, 0xdd, 0xdd);
        let bg = rgb(0x11, 0x11, 0x11);
        assert_eq!(ensure(fg, bg, 4.5), fg);
        // Off.
        assert_eq!(
            ensure(rgb(0x20, 0x20, 0x20), bg, 0.0),
            rgb(0x20, 0x20, 0x20)
        );
    }

    #[test]
    fn a_hard_to_read_pair_is_moved_to_the_minimum() {
        let bg = rgb(0x1e, 0x1e, 0x1e);
        let dim = rgb(0x30, 0x30, 0x40); // dark blue on near-black
        for min in [3.0, 4.5, 7.0] {
            let fixed = ensure(dim, bg, min);
            assert_ne!(fixed, dim);
            assert!(ratio(fixed, bg) >= min, "{min}: {}", ratio(fixed, bg));
        }
        // On a light background it goes the other way.
        let light = rgb(0xf0, 0xf0, 0xf0);
        let fixed = ensure(rgb(0xe0, 0xe0, 0xa0), light, 4.5);
        assert!(ratio(fixed, light) >= 4.5);
        assert!(lum(fixed) < lum(light));
    }

    #[test]
    fn an_impossible_ratio_ends_at_black_or_white() {
        let bg = rgb(0x80, 0x80, 0x80);
        let fixed = ensure(rgb(0x7f, 0x7f, 0x7f), bg, 21.0);
        assert!(fixed == rgb(0, 0, 0) || fixed == rgb(255, 255, 255));
    }

    #[test]
    fn automatic_turns_on_with_an_image_or_a_see_through_window() {
        assert_eq!(effective(MinContrast::Auto, false, false), 0.0);
        assert_eq!(effective(MinContrast::Auto, true, false), AUTO_RATIO);
        assert_eq!(effective(MinContrast::Auto, false, true), AUTO_RATIO);
        assert_eq!(effective(MinContrast::Off, true, true), 0.0);
        assert_eq!(effective(MinContrast::Ratio(7.0), false, false), 7.0);
    }

    #[test]
    fn the_setting_reads_back_and_unknown_means_automatic() {
        assert_eq!(setting(&AppSettings::default()), MinContrast::Auto);
        let mut s = AppSettings::default();
        for (text, want) in [
            ("off", MinContrast::Off),
            ("3", MinContrast::Ratio(3.0)),
            ("4.5", MinContrast::Ratio(4.5)),
            ("7", MinContrast::Ratio(7.0)),
            ("auto", MinContrast::Auto),
            ("12", MinContrast::Auto),
        ] {
            s.extra.insert(KEY.into(), json!(text));
            assert_eq!(setting(&s), want, "{text}");
        }
        s.extra.insert(KEY.into(), json!(4));
        assert_eq!(setting(&s), MinContrast::Auto);
    }

    #[test]
    fn the_choices_match_the_registry() {
        use nekoterm_store::settings_registry::{Kind, find};
        let Kind::Choice(c) = find(KEY).expect("registered").kind else {
            panic!("not a choice")
        };
        for ch in c {
            // Every listed value is understood (not silently "auto").
            let m = parse(ch.value);
            assert_eq!(m == MinContrast::Auto, ch.value == "auto", "{}", ch.value);
        }
    }
}
