//! Hue, saturation and value: the coordinates of the colour picker (`color_picker`). Pure, so the
//! conversions are tested without a window.
//!
//! `h` is in degrees, 0 to 360 (360 is read as 0); `s` and `v` are 0 to 1. Out-of-range or NaN
//! input is clamped, never a panic.

use nekoterm_store::Color;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Hsv {
    pub h: f32,
    pub s: f32,
    pub v: f32,
}

fn unit(x: f32) -> f32 {
    if x.is_nan() { 0.0 } else { x.clamp(0.0, 1.0) }
}

fn degrees(h: f32) -> f32 {
    if !h.is_finite() {
        return 0.0;
    }
    let d = h.rem_euclid(360.0);
    // rem_euclid of a tiny negative number can round to 360.0.
    if d >= 360.0 { 0.0 } else { d }
}

impl Hsv {
    pub fn new(h: f32, s: f32, v: f32) -> Hsv {
        Hsv {
            h: degrees(h),
            s: unit(s),
            v: unit(v),
        }
    }

    /// The 8-bit sRGB colour.
    pub fn to_rgb(self) -> Color {
        let Hsv { h, s, v } = Hsv::new(self.h, self.s, self.v);
        let c = v * s;
        let hp = h / 60.0;
        let x = c * (1.0 - (hp.rem_euclid(2.0) - 1.0).abs());
        let (r, g, b) = match hp as u32 {
            0 => (c, x, 0.0),
            1 => (x, c, 0.0),
            2 => (0.0, c, x),
            3 => (0.0, x, c),
            4 => (x, 0.0, c),
            _ => (c, 0.0, x),
        };
        let m = v - c;
        let to8 = |f: f32| ((f + m) * 255.0).round().clamp(0.0, 255.0) as u8;
        Color::new(to8(r), to8(g), to8(b))
    }

    /// The colour's coordinates. A grey has no hue (0 is given) and black no saturation either.
    pub fn from_rgb(c: Color) -> Hsv {
        let r = f32::from(c.r) / 255.0;
        let g = f32::from(c.g) / 255.0;
        let b = f32::from(c.b) / 255.0;
        let max = r.max(g).max(b);
        let min = r.min(g).min(b);
        let d = max - min;
        let h = if d <= 0.0 {
            0.0
        } else if max == r {
            60.0 * ((g - b) / d).rem_euclid(6.0)
        } else if max == g {
            60.0 * ((b - r) / d + 2.0)
        } else {
            60.0 * ((r - g) / d + 4.0)
        };
        let s = if max <= 0.0 { 0.0 } else { d / max };
        Hsv::new(h, s, max)
    }

    /// `from_rgb(c)`, but keeping this hue (and saturation) where `c` has none to give: dragging
    /// down to black or across to grey must not throw the hue strip back to red.
    pub fn from_rgb_keeping(c: Color, prev: Hsv) -> Hsv {
        let mut out = Hsv::from_rgb(c);
        if out.v <= 0.0 {
            out.s = prev.s;
        }
        if out.s <= 0.0 || out.v <= 0.0 {
            out.h = prev.h;
        }
        out
    }

    /// The pure hue at full saturation and value (the right edge of the square).
    pub fn pure_hue(self) -> Color {
        Hsv::new(self.h, 1.0, 1.0).to_rgb()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primaries_and_greys_convert_both_ways() {
        let cases = [
            (Color::new(255, 0, 0), (0.0, 1.0, 1.0)),
            (Color::new(0, 255, 0), (120.0, 1.0, 1.0)),
            (Color::new(0, 0, 255), (240.0, 1.0, 1.0)),
            (Color::new(255, 255, 0), (60.0, 1.0, 1.0)),
            (Color::new(0, 255, 255), (180.0, 1.0, 1.0)),
            (Color::new(255, 0, 255), (300.0, 1.0, 1.0)),
            (Color::new(0, 0, 0), (0.0, 0.0, 0.0)),
            (Color::new(255, 255, 255), (0.0, 0.0, 1.0)),
        ];
        for (c, (h, s, v)) in cases {
            let x = Hsv::from_rgb(c);
            assert!((x.h - h).abs() < 1e-3, "{c:?} {x:?}");
            assert!((x.s - s).abs() < 1e-3, "{c:?} {x:?}");
            assert!((x.v - v).abs() < 1e-3, "{c:?} {x:?}");
            assert_eq!(Hsv::new(h, s, v).to_rgb(), c);
        }
        let grey = Hsv::from_rgb(Color::new(128, 128, 128));
        assert_eq!((grey.h, grey.s), (0.0, 0.0));
        assert!((grey.v - 128.0 / 255.0).abs() < 1e-6);
    }

    #[test]
    fn every_8_bit_colour_round_trips() {
        // A coarse grid over the whole cube plus every grey: rgb -> hsv -> rgb is exact.
        for r in (0..=255u16).step_by(15) {
            for g in (0..=255u16).step_by(17) {
                for b in (0..=255u16).step_by(5) {
                    let c = Color::new(r as u8, g as u8, b as u8);
                    assert_eq!(Hsv::from_rgb(c).to_rgb(), c, "{c:?}");
                }
            }
        }
        for v in 0..=255u8 {
            let c = Color::new(v, v, v);
            assert_eq!(Hsv::from_rgb(c).to_rgb(), c);
        }
    }

    #[test]
    fn out_of_range_and_nan_input_is_clamped() {
        assert_eq!(Hsv::new(360.0, 1.0, 1.0).h, 0.0);
        assert_eq!(Hsv::new(-60.0, 1.0, 1.0).h, 300.0);
        assert_eq!(Hsv::new(720.0 + 120.0, 1.0, 1.0).h, 120.0);
        assert_eq!(
            Hsv::new(f32::NAN, f32::NAN, f32::NAN),
            Hsv::new(0.0, 0.0, 0.0)
        );
        assert_eq!(Hsv::new(f32::INFINITY, 2.0, -1.0), Hsv::new(0.0, 1.0, 0.0));
        let h = Hsv::new(-1e-7, 1.0, 1.0).h;
        assert!((0.0..360.0).contains(&h), "{h}");
        // A struct built by hand out of range still converts.
        let raw = Hsv {
            h: 400.0,
            s: 5.0,
            v: 5.0,
        };
        assert_eq!(raw.to_rgb(), Hsv::new(40.0, 1.0, 1.0).to_rgb());
        assert_eq!(Hsv::new(359.99, 1.0, 1.0).to_rgb(), Color::new(255, 0, 0));
    }

    #[test]
    fn black_and_grey_keep_the_previous_hue() {
        let prev = Hsv::new(200.0, 0.6, 0.5);
        let k = Hsv::from_rgb_keeping(Color::new(0, 0, 0), prev);
        assert_eq!((k.h, k.s, k.v), (200.0, 0.6, 0.0));
        let k = Hsv::from_rgb_keeping(Color::new(90, 90, 90), prev);
        assert_eq!((k.h, k.s), (200.0, 0.0));
        let k = Hsv::from_rgb_keeping(Color::new(255, 0, 0), prev);
        assert_eq!(k.h, 0.0, "a colour with a hue gives its own");
        assert_eq!(
            Hsv::new(200.0, 0.3, 0.2).pure_hue(),
            Hsv::new(200.0, 1.0, 1.0).to_rgb()
        );
    }
}
