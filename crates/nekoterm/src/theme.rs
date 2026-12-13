//! Colour scheme. Everything colour-related lives here so that other schemes
//! (for example iTerm2 `.itermcolors` themes) can be loaded into a `Theme`
//! later without touching the renderer.

use alacritty_terminal::term::color::Colors;
use alacritty_terminal::vte::ansi::{Color, NamedColor, Rgb};
use gpui::{Hsla, Rgba};

#[derive(Clone, Debug, PartialEq)]
pub struct Theme {
    pub foreground: Rgb,
    pub background: Rgb,
    pub cursor: Rgb,
    /// Colour of the glyph under a block cursor; `None` = the background colour.
    pub cursor_text: Option<Rgb>,
    pub selection: Rgb,
    /// Colour of selected text; `None` = leave the text colour alone.
    pub selection_fg: Option<Rgb>,
    /// The 16 ANSI colours: 0-7 normal, 8-15 bright.
    pub ansi: [Rgb; 16],
    // Window chrome.
    pub tab_bar_bg: Rgb,
    pub tab_active_bg: Rgb,
    pub tab_text: Rgb,
    pub tab_text_dim: Rgb,
    /// Minimum WCAG contrast of text on its background (0 = leave colours alone). Not part of a
    /// scheme: set per tab from the settings (`readable`).
    pub min_contrast: f32,
    /// Opacity a cell's own background is drawn at (below 1 in a see-through window; set per tab
    /// with `min_contrast`). The contrast check measures text against what that cell shows.
    pub cell_bg_alpha: f32,
    /// The colour a see-through window is filled with instead of `background` (`ui.window_tint`;
    /// set per tab with `cell_bg_alpha`, only while the tint is drawn: `bg_effect::applied_tint`).
    /// Cells with the default background show it too.
    pub window_tint: Option<Rgb>,
}

const fn rgb(r: u8, g: u8, b: u8) -> Rgb {
    Rgb { r, g, b }
}

fn conv(c: nekoterm_store::Color) -> Rgb {
    rgb(c.r, c.g, c.b)
}

impl Default for Theme {
    fn default() -> Self {
        Theme::dark()
    }
}

impl Theme {
    /// The built-in dark scheme (NekoTerm Dark from the store).
    pub fn dark() -> Theme {
        let all = nekoterm_store::theme::builtin_themes();
        let t = all
            .iter()
            .find(|t| t.id == nekoterm_store::theme::DEFAULT_DARK_ID)
            .or_else(|| all.first());
        match t {
            Some(t) => Theme::from_store(t),
            // The store always ships built-ins; this is only a last resort.
            None => Theme {
                foreground: rgb(0xd4, 0xd4, 0xd4),
                background: rgb(0x1e, 0x1e, 0x1e),
                cursor: rgb(0xe0, 0xe0, 0xe0),
                cursor_text: None,
                selection: rgb(0x26, 0x4f, 0x78),
                selection_fg: None,
                ansi: [rgb(0x80, 0x80, 0x80); 16],
                tab_bar_bg: rgb(0x16, 0x16, 0x16),
                tab_active_bg: rgb(0x1e, 0x1e, 0x1e),
                tab_text: rgb(0xe0, 0xe0, 0xe0),
                tab_text_dim: rgb(0x8a, 0x8a, 0x8a),
                min_contrast: 0.0,
                cell_bg_alpha: 1.0,
                window_tint: None,
            },
        }
    }

    /// Field-by-field copy of the store's theme; chrome colours come from `ui_colors()`.
    pub fn from_store(t: &nekoterm_store::Theme) -> Theme {
        let ui = t.ui_colors();
        let mut ansi = [rgb(0, 0, 0); 16];
        for (d, s) in ansi.iter_mut().zip(t.ansi.iter()) {
            *d = conv(*s);
        }
        Theme {
            foreground: conv(t.foreground),
            background: conv(t.background),
            cursor: conv(t.cursor),
            cursor_text: t.cursor_text.map(conv),
            selection: conv(t.selection_bg),
            selection_fg: t.selection_fg.map(conv),
            ansi,
            tab_bar_bg: conv(ui.tab_bar_bg),
            tab_active_bg: conv(ui.tab_active_bg),
            tab_text: conv(ui.tab_text),
            tab_text_dim: conv(ui.tab_text_dim),
            min_contrast: 0.0,
            cell_bg_alpha: 1.0,
            window_tint: None,
        }
    }

    /// What the window and the default-background cells are filled with: the tint when one is
    /// drawn, else the theme's background.
    pub fn window_fill(&self) -> Rgb {
        self.window_tint.unwrap_or(self.background)
    }

    /// Colour of palette entry `idx` (0-255) ignoring any runtime override.
    pub fn indexed(&self, idx: u8) -> Rgb {
        match idx {
            0..=15 => self.ansi[idx as usize],
            16..=231 => {
                let i = idx - 16;
                let lvl = |n: u8| if n == 0 { 0 } else { 55 + 40 * n };
                rgb(lvl(i / 36), lvl((i / 6) % 6), lvl(i % 6))
            }
            _ => {
                let v = 8 + 10 * (idx - 232);
                rgb(v, v, v)
            }
        }
    }

    /// Resolve a terminal colour, honouring OSC 4/10/11 overrides in `overrides`.
    pub fn resolve(&self, color: Color, overrides: &Colors) -> Rgb {
        match color {
            Color::Spec(c) => c,
            Color::Indexed(i) => overrides[i as usize].unwrap_or_else(|| self.indexed(i)),
            Color::Named(n) => {
                let idx = n as usize;
                if let Some(c) = overrides[idx] {
                    return c;
                }
                match n {
                    NamedColor::Foreground | NamedColor::BrightForeground => self.foreground,
                    NamedColor::Background => self.background,
                    NamedColor::Cursor => self.cursor,
                    NamedColor::DimForeground => dim(self.foreground),
                    NamedColor::DimBlack => dim(self.ansi[0]),
                    NamedColor::DimRed => dim(self.ansi[1]),
                    NamedColor::DimGreen => dim(self.ansi[2]),
                    NamedColor::DimYellow => dim(self.ansi[3]),
                    NamedColor::DimBlue => dim(self.ansi[4]),
                    NamedColor::DimMagenta => dim(self.ansi[5]),
                    NamedColor::DimCyan => dim(self.ansi[6]),
                    NamedColor::DimWhite => dim(self.ansi[7]),
                    other => self.ansi[(other as usize).min(15)],
                }
            }
        }
    }
}

/// Two thirds brightness, for the SGR "dim" attribute.
pub fn dim(c: Rgb) -> Rgb {
    let f = |v: u8| (u16::from(v) * 2 / 3) as u8;
    rgb(f(c.r), f(c.g), f(c.b))
}

pub fn hsla(c: Rgb) -> Hsla {
    Rgba {
        r: f32::from(c.r) / 255.0,
        g: f32::from(c.g) / 255.0,
        b: f32::from(c.b) / 255.0,
        a: 1.0,
    }
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_store::theme::builtin_themes;

    #[test]
    fn conversion_copies_every_field_of_every_builtin() {
        for st in builtin_themes() {
            let t = Theme::from_store(&st);
            let c = |x: nekoterm_store::Color| rgb(x.r, x.g, x.b);
            assert_eq!(t.foreground, c(st.foreground), "{}", st.name);
            assert_eq!(t.background, c(st.background));
            assert_eq!(t.cursor, c(st.cursor));
            assert_eq!(t.selection, c(st.selection_bg));
            assert_eq!(t.cursor_text, st.cursor_text.map(c));
            assert_eq!(t.selection_fg, st.selection_fg.map(c));
            for i in 0..16 {
                assert_eq!(t.ansi[i], c(st.ansi[i]), "{} ansi {i}", st.name);
            }
            let ui = st.ui_colors();
            assert_eq!(t.tab_bar_bg, c(ui.tab_bar_bg));
            assert_eq!(t.tab_active_bg, c(ui.tab_active_bg));
            assert_eq!(t.tab_text, c(ui.tab_text));
            assert_eq!(t.tab_text_dim, c(ui.tab_text_dim));
        }
    }

    #[test]
    fn default_is_neko_dark_with_the_old_values() {
        let t = Theme::default();
        assert_eq!(t.foreground, rgb(0xd4, 0xd4, 0xd4));
        assert_eq!(t.background, rgb(0x1e, 0x1e, 0x1e));
        assert_eq!(t.cursor, rgb(0xe0, 0xe0, 0xe0));
        assert_eq!(t.selection, rgb(0x26, 0x4f, 0x78));
        assert_eq!(t.ansi[1], rgb(0xcd, 0x31, 0x31));
        assert_eq!(t.ansi[15], rgb(0xff, 0xff, 0xff));
        assert_eq!(t.tab_bar_bg, rgb(0x16, 0x16, 0x16));
        assert_eq!(t.tab_active_bg, rgb(0x1e, 0x1e, 0x1e));
        assert_eq!(t.tab_text, rgb(0xe0, 0xe0, 0xe0));
        assert_eq!(t.tab_text_dim, rgb(0x8a, 0x8a, 0x8a));
    }

    #[test]
    fn indexed_cube_and_grey_ramp() {
        let t = Theme::default();
        assert_eq!(t.indexed(16), rgb(0, 0, 0));
        assert_eq!(t.indexed(231), rgb(255, 255, 255));
        assert_eq!(t.indexed(232), rgb(8, 8, 8));
        assert_eq!(dim(rgb(90, 90, 90)), rgb(60, 60, 60));
    }
}
