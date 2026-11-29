//! Window-chrome colours derived from the active terminal theme, with WCAG contrast
//! checks so light themes stay readable. Everything the widgets draw asks the
//! [`Palette`]; nothing hard-codes a colour.

use nekoterm_store::theme::Appearance;
use nekoterm_store::{Color, Theme};

/// WCAG relative luminance (linear light).
pub fn luminance(c: Color) -> f32 {
    let f = |v: u8| {
        let s = f32::from(v) / 255.0;
        if s <= 0.03928 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * f(c.r) + 0.7152 * f(c.g) + 0.0722 * f(c.b)
}

/// WCAG contrast ratio, 1..21.
pub fn contrast(a: Color, b: Color) -> f32 {
    let (la, lb) = (luminance(a), luminance(b));
    let (hi, lo) = if la > lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// Move `fg` toward black or white (whichever helps) until it reaches `min` contrast on `bg`.
pub fn ensure_contrast(fg: Color, bg: Color, min: f32) -> Color {
    if contrast(fg, bg) >= min {
        return fg;
    }
    // Whichever of black and white reads better on g (the crossover is a luminance of about
    // 0.18, not the middle of the scale).
    let target = text_on(bg);
    for step in 1..=20 {
        let c = fg.mix(target, step as f32 / 20.0);
        if contrast(c, bg) >= min {
            return c;
        }
    }
    target
}

/// Black or white, whichever reads better on `bg`.
pub fn text_on(bg: Color) -> Color {
    if contrast(Color::new(255, 255, 255), bg) >= contrast(Color::new(0, 0, 0), bg) {
        Color::new(255, 255, 255)
    } else {
        Color::new(0, 0, 0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Palette {
    pub dark: bool,
    /// Terminal background (also the content area).
    pub bg: Color,
    /// Sidebar, tab bar.
    pub panel: Color,
    /// Active tab, dialogs, menus.
    pub raised: Color,
    pub input_bg: Color,
    pub border: Color,
    pub text: Color,
    pub text_dim: Color,
    pub accent: Color,
    pub accent_text: Color,
    pub hover: Color,
    pub selected: Color,
    pub selected_text: Color,
    pub danger: Color,
    pub warn: Color,
    pub ok: Color,
    pub focus_ring: Color,
    /// The blue NekoTerm badge of our own dialogs, and its text.
    pub badge_blue: Color,
    pub badge_blue_text: Color,
    /// The yellow frame of text the server wrote, and its text colour on `raised`.
    pub server_frame: Color,
    pub server_text: Color,
    pub server_badge_text: Color,
}

impl Palette {
    pub fn from_theme(t: &Theme) -> Palette {
        let ui = t.ui_colors();
        let dark = t.appearance == Appearance::Dark;
        let bg = t.background;
        let panel = ui.tab_bar_bg;
        let raised = ui.tab_active_bg;
        let text = ensure_contrast(ui.tab_text, panel, 7.0);
        let text_dim = ensure_contrast(ui.tab_text_dim, panel, 4.5);
        let ink = if dark {
            Color::new(255, 255, 255)
        } else {
            Color::new(0, 0, 0)
        };
        let accent = ensure_contrast(ui.accent, raised, 3.0);
        let input_bg = if dark {
            raised.mix(ink, 0.06)
        } else {
            raised.mix(Color::new(255, 255, 255), 0.6)
        };
        let sem = |c: Color| ensure_contrast(c, raised, 4.5);
        let badge_blue = Color::hex(0x2472c8);
        let server_frame = if dark {
            Color::hex(0xe5c07b)
        } else {
            Color::hex(0x8a5a00)
        };
        let selected = accent.mix(raised, 0.72);
        Palette {
            dark,
            bg,
            panel,
            raised,
            input_bg,
            border: panel.mix(ink, 0.22),
            text,
            text_dim,
            accent,
            accent_text: text_on(accent),
            hover: panel.mix(ink, 0.10),
            selected,
            selected_text: ensure_contrast(text, selected, 4.5),
            danger: sem(t.ansi[1]),
            // The theme's yellow, pulled almost all the way to an amber (a terminal's pure yellow, 229/229/16, is harsh as
            // text on a dialog; at 0.65 it was still 229/205/86).
            warn: sem(t.ansi[3].mix(
                if dark {
                    Color::hex(0xe5c07b)
                } else {
                    Color::hex(0x8a5a00)
                },
                0.9,
            )),
            ok: sem(t.ansi[2]),
            focus_ring: ensure_contrast(ui.accent, panel, 3.0),
            badge_blue,
            badge_blue_text: text_on(badge_blue),
            server_frame,
            server_text: ensure_contrast(server_frame, raised, 4.5),
            server_badge_text: text_on(server_frame),
        }
    }

    /// Text colour for a muted line on the panel colour.
    pub fn dim_on_panel(&self) -> Color {
        self.text_dim
    }
}

pub fn hsla(c: Color) -> gpui::Hsla {
    gpui::Rgba {
        r: f32::from(c.r) / 255.0,
        g: f32::from(c.g) / 255.0,
        b: f32::from(c.b) / 255.0,
        a: 1.0,
    }
    .into()
}

pub fn hsla_a(c: Color, a: f32) -> gpui::Hsla {
    let mut h = hsla(c);
    h.a = a;
    h
}

impl gpui::Global for Palette {}

/// The palette of the active theme (set by the root whenever the theme changes).
pub fn current(cx: &gpui::App) -> Palette {
    cx.try_global::<Palette>()
        .copied()
        .unwrap_or_else(|| Palette::from_theme(&nekoterm_store::theme::builtin_themes()[0]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_store::theme::builtin_themes;

    #[test]
    fn contrast_known_values() {
        let w = Color::new(255, 255, 255);
        let k = Color::new(0, 0, 0);
        assert!((contrast(w, k) - 21.0).abs() < 0.01);
        assert!((contrast(w, w) - 1.0).abs() < 0.001);
        // #767676 on white is the classic 4.54:1.
        assert!((contrast(Color::hex(0x767676), w) - 4.54).abs() < 0.05);
    }

    #[test]
    fn ensure_contrast_reaches_the_target_in_both_directions() {
        let light_bg = Color::hex(0xfdf6e3);
        let weak = Color::hex(0xcccc00);
        let fixed = ensure_contrast(weak, light_bg, 4.5);
        assert!(contrast(fixed, light_bg) >= 4.5);
        let dark_bg = Color::hex(0x101010);
        let fixed = ensure_contrast(Color::hex(0x202020), dark_bg, 4.5);
        assert!(contrast(fixed, dark_bg) >= 4.5);
        // Already fine: unchanged.
        let ok = Color::hex(0xffffff);
        assert_eq!(ensure_contrast(ok, dark_bg, 4.5), ok);
    }

    #[test]
    fn mid_grey_backgrounds_are_reached_with_black() {
        // White on #8a8a8a is only about 3.4 : 1; black is about 6.1 : 1.
        let bg = Color::new(0x8a, 0x8a, 0x8a);
        let fg = Color::new(0x7a, 0x7a, 0x7a);
        assert!(contrast(fg, bg) < 4.5);
        let c = ensure_contrast(fg, bg, 4.5);
        assert!(contrast(c, bg) >= 4.5, "{c:?} {}", contrast(c, bg));
        assert!(luminance(c) < luminance(bg), "moved toward black");
    }

    #[test]
    fn every_builtin_theme_gives_readable_chrome() {
        for t in builtin_themes() {
            let p = Palette::from_theme(&t);
            assert!(
                contrast(p.text, p.panel) >= 7.0,
                "{}: tab text on panel",
                t.name
            );
            assert!(
                contrast(p.text, p.raised) >= 4.5,
                "{}: text on dialogs",
                t.name
            );
            assert!(contrast(p.text_dim, p.panel) >= 4.5, "{}: dim text", t.name);
            assert!(
                contrast(p.accent_text, p.accent) >= 4.5,
                "{}: accent label",
                t.name
            );
            assert!(contrast(p.danger, p.raised) >= 4.5, "{}: danger", t.name);
            assert!(contrast(p.warn, p.raised) >= 4.5, "{}: warning", t.name);
            assert!(
                contrast(p.server_text, p.raised) >= 4.5,
                "{}: yellow server text",
                t.name
            );
            assert!(
                contrast(p.server_badge_text, p.server_frame) >= 4.5,
                "{}: SERVER badge",
                t.name
            );
            assert!(
                contrast(p.badge_blue_text, p.badge_blue) >= 4.5,
                "{}: NekoTerm badge",
                t.name
            );
            assert!(
                contrast(p.focus_ring, p.panel) >= 3.0,
                "{}: focus ring",
                t.name
            );
            assert!(
                contrast(p.selected_text, p.selected) >= 4.5,
                "{}: selected row",
                t.name
            );
            assert!(
                contrast(p.text, p.input_bg) >= 4.5,
                "{}: input text",
                t.name
            );
        }
    }

    #[test]
    fn light_themes_get_a_light_palette() {
        let light = builtin_themes()
            .into_iter()
            .find(|t| t.appearance == Appearance::Light)
            .expect("a light theme");
        let p = Palette::from_theme(&light);
        assert!(!p.dark);
        assert!(luminance(p.raised) > 0.4);
    }
}
