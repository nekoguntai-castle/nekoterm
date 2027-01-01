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

pub const KEY: &str = "ui.min_contrast";
pub const REDUCED_MOTION_KEY: &str = "ui.reduced_motion";
pub const HIGH_CONTRAST_KEY: &str = "ui.high_contrast";
pub const ALWAYS_SHOW_FOCUS_RING_KEY: &str = "ui.always_show_focus_ring";
/// The ratio "automatic" uses (WCAG AA for normal text).
pub const AUTO_RATIO: f32 = 4.5;
/// The ratio "automatic" enforces when high-contrast mode is active (WCAG AAA).
pub const HIGH_CONTRAST_RATIO: f32 = 7.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TriState {
    Auto,
    On,
    Off,
}

impl TriState {
    pub fn parse(s: &str) -> Self {
        match s {
            "on" => TriState::On,
            "off" => TriState::Off,
            _ => TriState::Auto,
        }
    }

    pub fn serialize(self) -> &'static str {
        match self {
            TriState::Auto => "auto",
            TriState::On => "on",
            TriState::Off => "off",
        }
    }

    pub fn resolve(self, os_value: bool) -> bool {
        match self {
            TriState::Auto => os_value,
            TriState::On => true,
            TriState::Off => false,
        }
    }
}

pub fn reduced_motion_setting(s: &AppSettings) -> TriState {
    s.extra
        .get(REDUCED_MOTION_KEY)
        .and_then(|v| v.as_str())
        .map_or(TriState::Auto, TriState::parse)
}

pub fn high_contrast_setting(s: &AppSettings) -> TriState {
    s.extra
        .get(HIGH_CONTRAST_KEY)
        .and_then(|v| v.as_str())
        .map_or(TriState::Auto, TriState::parse)
}

pub fn always_show_focus_ring(s: &AppSettings) -> bool {
    s.extra
        .get(ALWAYS_SHOW_FOCUS_RING_KEY)
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

pub fn reduced_motion_effective(s: &AppSettings, os_reduced: bool) -> bool {
    reduced_motion_setting(s).resolve(os_reduced)
}

pub fn high_contrast_effective(s: &AppSettings, os_high_contrast: bool) -> bool {
    high_contrast_setting(s).resolve(os_high_contrast)
}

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
    effective_with_accessibility(m, has_image, see_through, false)
}

/// Like [`effective`], also enforcing WCAG AAA (`7.0`) automatically when high-contrast mode is
/// active and `ui.min_contrast` is `Auto`.
pub fn effective_with_accessibility(
    m: MinContrast,
    has_image: bool,
    see_through: bool,
    high_contrast: bool,
) -> f32 {
    match m {
        MinContrast::Off => 0.0,
        MinContrast::Ratio(r) => r,
        MinContrast::Auto => {
            if high_contrast {
                HIGH_CONTRAST_RATIO
            } else if has_image || see_through {
                AUTO_RATIO
            } else {
                0.0
            }
        }
    }
}

#[inline]
fn to_color(c: Rgb) -> Color {
    Color::new(c.r, c.g, c.b)
}

#[cfg(test)]
fn lum(c: Rgb) -> f32 {
    palette::luminance(to_color(c))
}

/// WCAG contrast ratio of two colours, 1 to 21.
pub fn ratio(a: Rgb, b: Rgb) -> f32 {
    palette::contrast(to_color(a), to_color(b))
}

/// `fg` itself when it already has `min` contrast on `bg` (or `min` is 0), else the nearest
/// colour on the way to black or white that does.
pub fn ensure(fg: Rgb, bg: Rgb, min: f32) -> Rgb {
    if min <= 1.0 || ratio(fg, bg) >= min {
        return fg;
    }
    let c = palette::adjust_contrast(to_color(fg), to_color(bg), min);
    Rgb {
        r: c.r,
        g: c.g,
        b: c.b,
    }
}

#[derive(Clone, Copy)]
struct ContrastSlot {
    key: u64,
    out: Rgb,
}

impl ContrastSlot {
    const EMPTY: Self = Self {
        key: u64::MAX,
        out: Rgb { r: 0, g: 0, b: 0 },
    };
}

/// Stack-allocated contrast adjustment cache for one [`Snapshot::update`] pass (zero heap
/// allocations): a 1-slot MRU hit plus a 128-entry direct-mapped table keyed by `(fg, bg)`.
pub struct ContrastCache {
    min: f32,
    last: ContrastSlot,
    table: [ContrastSlot; 128],
}

impl ContrastCache {
    pub fn new(min: f32) -> Self {
        Self {
            min,
            last: ContrastSlot::EMPTY,
            table: [ContrastSlot::EMPTY; 128],
        }
    }

    #[inline]
    fn key(fg: Rgb, bg: Rgb) -> u64 {
        (u64::from(fg.r) << 40)
            | (u64::from(fg.g) << 32)
            | (u64::from(fg.b) << 24)
            | (u64::from(bg.r) << 16)
            | (u64::from(bg.g) << 8)
            | u64::from(bg.b)
    }

    #[inline]
    pub fn ensure(&mut self, fg: Rgb, bg: Rgb) -> Rgb {
        if self.min <= 1.0 {
            return fg;
        }
        let key = Self::key(fg, bg);
        if self.last.key == key {
            return self.last.out;
        }
        let idx = (key.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 57) as usize;
        let slot = &mut self.table[idx];
        let out = if slot.key == key {
            slot.out
        } else {
            let computed = ensure(fg, bg, self.min);
            *slot = ContrastSlot { key, out: computed };
            computed
        };
        self.last = ContrastSlot { key, out };
        out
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
    fn high_contrast_enforces_wcag_aaa_under_auto_and_tristate_resolves() {
        assert_eq!(
            effective_with_accessibility(MinContrast::Auto, false, false, true),
            HIGH_CONTRAST_RATIO
        );
        assert_eq!(
            effective_with_accessibility(MinContrast::Auto, true, false, true),
            HIGH_CONTRAST_RATIO
        );
        assert_eq!(
            effective_with_accessibility(MinContrast::Off, false, false, true),
            0.0
        );
        assert_eq!(
            effective_with_accessibility(MinContrast::Ratio(4.5), false, false, true),
            4.5
        );
        assert!(!TriState::Auto.resolve(false));
        assert!(TriState::Auto.resolve(true));
        assert!(TriState::On.resolve(false));
        assert!(!TriState::Off.resolve(true));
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

    #[test]
    fn contrast_cache_matches_uncached_ensure_exactly() {
        let colors = [
            rgb(0, 0, 0),
            rgb(255, 255, 255),
            rgb(0x1e, 0x1e, 0x1e),
            rgb(0x30, 0x30, 0x40),
            rgb(0xdd, 0xdd, 0xdd),
            rgb(0x77, 0x77, 0x77),
            rgb(0x80, 0x80, 0x80),
            rgb(0xe0, 0xe0, 0xa0),
            rgb(0x12, 0x80, 0xe0),
        ];
        for min in [0.0, 3.0, 4.5, 7.0, 21.0] {
            let mut cache = ContrastCache::new(min);
            // Run twice so both cold misses, MRU hits, and table hits are exercised.
            for _pass in 0..2 {
                for &fg in &colors {
                    for &bg in &colors {
                        assert_eq!(cache.ensure(fg, bg), ensure(fg, bg, min), "min={min}");
                    }
                }
            }
        }
    }
}
