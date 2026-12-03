//! Window-chrome colours derived from the active terminal theme, with WCAG contrast
//! checks so light themes stay readable. Everything the widgets draw asks the
//! [`Palette`]; nothing hard-codes a colour.

use nekoterm_store::theme::Appearance;
use nekoterm_store::{Color, Theme};

fn srgb_lut() -> &'static [f32; 256] {
    static LUT: std::sync::OnceLock<[f32; 256]> = std::sync::OnceLock::new();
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

/// WCAG relative luminance (linear light).
pub fn luminance(c: Color) -> f32 {
    let t = srgb_lut();
    0.2126 * t[c.r as usize] + 0.7152 * t[c.g as usize] + 0.0722 * t[c.b as usize]
}

#[inline]
fn contrast_lums(la: f32, lb: f32) -> f32 {
    let (hi, lo) = if la > lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// WCAG contrast ratio, 1..21.
pub fn contrast(a: Color, b: Color) -> f32 {
    contrast_lums(luminance(a), luminance(b))
}

/// Move `fg` toward black or white (whichever helps) until it reaches `min` contrast on `bg`,
/// assuming `contrast(fg, bg) < min`.
pub(crate) fn adjust_contrast(fg: Color, bg: Color, min: f32) -> Color {
    let lb = luminance(bg);
    let target = if contrast_lums(luminance(Color::new(255, 255, 255)), lb)
        >= contrast_lums(luminance(Color::new(0, 0, 0)), lb)
    {
        Color::new(255, 255, 255)
    } else {
        Color::new(0, 0, 0)
    };
    for step in 1..=20 {
        let c = fg.mix(target, step as f32 / 20.0);
        if contrast_lums(luminance(c), lb) >= min {
            return c;
        }
    }
    target
}

/// Move `fg` toward black or white (whichever helps) until it reaches `min` contrast on `bg`.
pub fn ensure_contrast(fg: Color, bg: Color, min: f32) -> Color {
    if contrast(fg, bg) >= min {
        return fg;
    }
    adjust_contrast(fg, bg, min)
}

/// The colour nearest to `fg` (moving toward white or toward black in 5% steps) that reaches
/// `min` contrast on EVERY background in `bgs`. Used where one token is drawn on several
/// grounds (dim text on a panel, a dialog, an input and the hover row). When no colour does,
/// the candidate whose lowest ratio is highest is returned (see the end of the function).
pub fn ensure_contrast_all(fg: Color, bgs: &[Color], min: f32) -> Color {
    let worst = |c: Color| {
        bgs.iter()
            .map(|b| contrast(c, *b))
            .fold(f32::INFINITY, f32::min)
    };
    if worst(fg) >= min {
        return fg;
    }
    let (white, black) = (Color::new(255, 255, 255), Color::new(0, 0, 0));
    for step in 1..=20 {
        let t = step as f32 / 20.0;
        let (w, k) = (fg.mix(white, t), fg.mix(black, t));
        // Prefer the direction that reaches the floor with the smaller change; ties go to
        // the one with the higher worst-case ratio.
        let (ow, ok) = (worst(w) >= min, worst(k) >= min);
        match (ow, ok) {
            (true, true) => return if worst(w) >= worst(k) { w } else { k },
            (true, false) => return w,
            (false, true) => return k,
            _ => {}
        }
    }
    // No colour reaches the floor on every ground (grounds that are far apart, or mid greys):
    // return the candidate whose worst ratio is highest. That is usually black or white, but on
    // mid-grey grounds a grey can beat both, so every step toward either extreme is considered.
    let mut best = fg;
    for step in 0..=20 {
        let t = step as f32 / 20.0;
        for c in [fg.mix(white, t), fg.mix(black, t)] {
            if worst(c) > worst(best) {
                best = c;
            }
        }
    }
    best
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
    /// The accent as TEXT (headings, fingerprints, links): reaches 4.5:1 on every ground.
    pub accent_fg: Color,
    /// Border of the active pane while the keyboard is in the panes, and the quieter one.
    pub pane_active: Color,
    pub pane_active_quiet: Color,
    /// A disabled control: a flat neutral fill and its label.
    pub disabled_bg: Color,
    pub disabled_fg: Color,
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
    /// The two sides of the docked Files view: this computer (a teal) and the server (a violet).
    /// As text and as a stripe they reach 4.5:1 on every ground they are drawn on, the tints
    /// included; they are never the only sign of a side (a label always says which).
    pub side_local: Color,
    pub side_remote: Color,
    /// A faint wash of each side's colour over its whole area (header and list), so the split
    /// between the two reads at a glance. Every text token still reaches its floor on them.
    pub local_tint: Color,
    pub remote_tint: Color,
    /// How opaque the window chrome (tab bar, sidebar, toolbar, status bar) is drawn: below 1.0
    /// only while the window is see-through and the chrome opacity setting asks for it
    /// (`bg_effect::chrome_alpha`). Dialogs, menus and the terminal never use it.
    pub chrome_alpha: f32,
}

impl Palette {
    pub fn from_theme(t: &Theme) -> Palette {
        let ui = t.ui_colors();
        let dark = t.appearance == Appearance::Dark;
        let bg = t.background;
        let panel = ui.tab_bar_bg;
        let raised = ui.tab_active_bg;
        let text = ensure_contrast(ui.tab_text, panel, 7.0);
        let ink = if dark {
            Color::new(255, 255, 255)
        } else {
            Color::new(0, 0, 0)
        };
        let accent0 = ensure_contrast(ui.accent, raised, 3.0);
        let input_bg = if dark {
            raised.mix(ink, 0.06)
        } else {
            raised.mix(Color::new(255, 255, 255), 0.6)
        };
        // The accent is a fill (selected segment, primary button). It must be 3:1 from every
        // ground it is drawn on and from the keyboard ring beside it. The nearest shade of the
        // theme's accent (lighter or darker, in small steps) that holds all of them is used; when
        // none does, the theme's own accent stays.
        let ring0 = ensure_contrast_all(ink, &[panel, raised, input_bg, bg], 3.0);
        let fill_ok = |a: Color| {
            [panel, raised, input_bg, ring0]
                .iter()
                .all(|g| contrast(a, *g) >= 3.0)
        };
        let accent = if fill_ok(accent0) {
            accent0
        } else {
            (1..=20)
                .flat_map(|s| {
                    let t = s as f32 / 40.0;
                    [
                        accent0.mix(Color::new(255, 255, 255), t),
                        accent0.mix(Color::new(0, 0, 0), t),
                    ]
                })
                .find(|a| fill_ok(*a))
                .unwrap_or(accent0)
        };
        let hover = panel.mix(ink, 0.10);
        let selected = accent.mix(raised, 0.72);
        // The sides of the Files view: the theme's cyan and magenta pulled toward a fixed teal and
        // violet, so an odd theme still gives two hues that are told apart.
        let (teal, violet) = if dark {
            (Color::hex(0x3cc8b4), Color::hex(0xb48cf0))
        } else {
            (Color::hex(0x00796b), Color::hex(0x7b3fb5))
        };
        let local_hue = t.ansi[6].mix(teal, 0.6);
        let remote_hue = t.ansi[5].mix(violet, 0.6);
        let local_tint = bg.mix(local_hue, 0.07);
        let remote_tint = bg.mix(remote_hue, 0.07);
        // Dim text (placeholders, hints, the inactive tab number) is drawn on the panel, a dialog,
        // an input, the terminal area, the hover row and the side tints: it must read on all.
        let text_dim = ensure_contrast_all(
            ui.tab_text_dim,
            &[panel, raised, input_bg, bg, hover, local_tint, remote_tint],
            4.5,
        );
        // The accent as text (headings, the host-key fingerprint, links) is a lighter or darker
        // variant of the accent when the fill colour itself is too weak on the grounds.
        let accent_fg = ensure_contrast_all(
            accent,
            &[
                panel,
                raised,
                input_bg,
                bg,
                hover,
                selected,
                local_tint,
                remote_tint,
            ],
            4.5,
        );
        let side_grounds = [panel, raised, bg, hover, local_tint, remote_tint];
        let side_local = ensure_contrast_all(local_hue, &side_grounds, 4.5);
        let side_remote = ensure_contrast_all(remote_hue, &side_grounds, 4.5);
        let pane_active = accent_fg;
        let pane_active_quiet = ensure_contrast_all(accent.mix(bg, 0.65), &[bg, panel], 3.0);
        // A disabled control: a flat fill clearly offset from the dialog, a plain label.
        let disabled_bg = raised.mix(ink, 0.12);
        let disabled_fg = ensure_contrast_all(text_dim, &[disabled_bg, raised], 4.5);
        let sem = |c: Color| ensure_contrast_all(c, &[raised, panel, input_bg], 4.5);
        let badge_blue = Color::hex(0x2472c8);
        let server_frame = if dark {
            Color::hex(0xe5c07b)
        } else {
            Color::hex(0x8a5a00)
        };
        // The ring is the full-strength ink colour (white on dark, black on light; or the nearest that holds): it must stand out from the
        // ground it is drawn on AND from the selected fill right beside it.
        let focus_ring =
            ensure_contrast_all(ink, &[panel, raised, input_bg, bg, accent, selected], 3.0);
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
            accent_fg,
            pane_active,
            pane_active_quiet,
            disabled_bg,
            disabled_fg,
            hover,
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
            focus_ring,
            badge_blue,
            badge_blue_text: text_on(badge_blue),
            server_frame,
            server_text: ensure_contrast(server_frame, raised, 4.5),
            server_badge_text: text_on(server_frame),
            side_local,
            side_remote,
            local_tint,
            remote_tint,
            chrome_alpha: 1.0,
        }
    }

    /// The fill of an outer chrome surface (tab bar, sidebar, toolbar, status bar).
    pub fn chrome(&self, c: Color) -> gpui::Hsla {
        hsla_a(c, self.chrome_alpha)
    }

    /// The fill of a surface drawn inside an outer chrome surface of the same colour: none while
    /// the chrome is see-through, so the two do not add up to a more opaque fill.
    pub fn chrome_inner(&self, c: Color) -> gpui::Hsla {
        if self.chrome_alpha < 1.0 {
            gpui::transparent_black()
        } else {
            hsla(c)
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
    fn ensure_contrast_all_keeps_a_colour_that_already_holds() {
        let bgs = [Color::hex(0x101010), Color::hex(0x202020)];
        let ok = Color::hex(0xe0e0e0);
        assert_eq!(ensure_contrast_all(ok, &bgs, 4.5), ok);
    }

    #[test]
    fn ensure_contrast_all_satisfies_two_grounds_at_once() {
        // Dark and light ground: the weak mid-grey must move far enough for the worse one.
        let bgs = [Color::hex(0x1e1e1e), Color::hex(0x404040)];
        let weak = Color::hex(0x606060);
        assert!(bgs.iter().any(|b| contrast(weak, *b) < 4.5));
        let fixed = ensure_contrast_all(weak, &bgs, 4.5);
        for b in bgs {
            assert!(contrast(fixed, b) >= 4.5, "{fixed:?} on {b:?}");
        }
    }

    #[test]
    fn ensure_contrast_all_unreachable_returns_the_best_effort_extreme() {
        // No colour is 6:1 from both black and white; the answer is the candidate with the best
        // worst-case ratio, which here is a mid grey, not black or white.
        let bgs = [Color::new(0, 0, 0), Color::new(255, 255, 255)];
        let r = ensure_contrast_all(Color::hex(0x808080), &bgs, 6.0);
        let worst = |c: Color| {
            bgs.iter()
                .map(|b| contrast(c, *b))
                .fold(f32::INFINITY, f32::min)
        };
        assert!(worst(r) < 6.0, "the floor cannot be met here");
        // Black and white each have a worst ratio of 1:1 here; a mid grey is far better.
        assert!(worst(r) > 4.0, "{r:?} {}", worst(r));
        assert!(worst(r) >= worst(Color::new(0, 0, 0)).max(worst(Color::new(255, 255, 255))));
        // A mid-grey ground set: the grey can beat both extremes' worst case.
        let mid = [Color::hex(0x777777), Color::hex(0x999999)];
        let r = ensure_contrast_all(Color::hex(0x888888), &mid, 21.0);
        assert!(worst2(r, &mid) >= worst2(Color::new(0, 0, 0), &mid));
        assert!(worst2(r, &mid) >= worst2(Color::new(255, 255, 255), &mid));
    }

    fn worst2(c: Color, bgs: &[Color]) -> f32 {
        bgs.iter()
            .map(|b| contrast(c, *b))
            .fold(f32::INFINITY, f32::min)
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

    /// One measured pair of the window chrome: what is drawn, on what, and the least contrast
    /// it needs (WCAG: 4.5 for text, 3.0 for a focus ring, a pane border or a control edge).
    struct Pair {
        name: String,
        fg: Color,
        bg: Color,
        min: f32,
    }

    /// Every foreground/background pair of the chrome tokens, for one palette.
    fn ui_pairs(p: &Palette) -> Vec<Pair> {
        let mut v = Vec::new();
        let mut add = |name: &str, fg: Color, bg: Color, min: f32| {
            v.push(Pair {
                name: name.to_string(),
                fg,
                bg,
                min,
            });
        };
        let grounds = [
            ("panel", p.panel),
            ("raised", p.raised),
            ("input", p.input_bg),
            ("terminal bg", p.bg),
            ("hover row", p.hover),
        ];
        for (g, bg) in grounds {
            add(&format!("text on {g}"), p.text, bg, 4.5);
            // Placeholders, hints ("Ctrl+F", "Select...") and the inactive tab number.
            add(&format!("dim text on {g}"), p.text_dim, bg, 4.5);
        }
        for (g, bg) in &grounds {
            // Section and dialog headings, the SSH host-key fingerprint.
            add(&format!("accent text on {g}"), p.accent_fg, *bg, 4.5);
        }
        add("selected row text", p.selected_text, p.selected, 4.5);
        add("accent label", p.accent_text, p.accent, 4.5);
        // Focus ring: against what it is drawn on and against the selected state beside it.
        for (g, bg) in &grounds[..4] {
            add(&format!("focus ring on {g}"), p.focus_ring, *bg, 3.0);
        }
        add("focus ring on accent", p.focus_ring, p.accent, 3.0);
        add("focus ring on selected", p.focus_ring, p.selected, 3.0);
        // The active pane's border sits between the terminal and the chrome.
        add("active pane border on terminal", p.pane_active, p.bg, 3.0);
        add("active pane border on panel", p.pane_active, p.panel, 3.0);
        add(
            "quiet active pane border on terminal",
            p.pane_active_quiet,
            p.bg,
            3.0,
        );
        add(
            "quiet active pane border on panel",
            p.pane_active_quiet,
            p.panel,
            3.0,
        );
        add("disabled label", p.disabled_fg, p.disabled_bg, 4.5);
        add("danger on raised", p.danger, p.raised, 4.5);
        add("warning on raised", p.warn, p.raised, 4.5);
        add("accent text on selected row", p.accent_fg, p.selected, 4.5);
        // The accent fill (selected segment, primary button) against what it sits on.
        for (g, bg) in &grounds[..4] {
            add(&format!("accent fill on {g}"), p.accent, *bg, 3.0);
        }
        add("disabled label on raised", p.disabled_fg, p.raised, 4.5);
        add("disabled button edge on raised", p.border, p.raised, 1.3);
        add("disabled fill on raised", p.disabled_bg, p.raised, 1.1);
        // The two sides of the docked Files view: the text on each tint, and each side's colour
        // (its label and stripe) on every ground it is drawn on.
        for (g, bg) in [("local tint", p.local_tint), ("remote tint", p.remote_tint)] {
            add(&format!("text on {g}"), p.text, bg, 4.5);
            add(&format!("dim text on {g}"), p.text_dim, bg, 4.5);
            add(&format!("accent text on {g}"), p.accent_fg, bg, 4.5);
            add(&format!("focus ring on {g}"), p.focus_ring, bg, 3.0);
        }
        for (g, bg) in [
            ("panel", p.panel),
            ("raised", p.raised),
            ("terminal bg", p.bg),
            ("hover row", p.hover),
            ("local tint", p.local_tint),
            ("remote tint", p.remote_tint),
        ] {
            add(&format!("local side colour on {g}"), p.side_local, bg, 4.5);
            add(
                &format!("remote side colour on {g}"),
                p.side_remote,
                bg,
                4.5,
            );
        }
        for (g, bg) in &grounds[..3] {
            add(&format!("danger on {g}"), p.danger, *bg, 4.5);
            add(&format!("warning on {g}"), p.warn, *bg, 4.5);
            add(&format!("ok on {g}"), p.ok, *bg, 4.5);
        }
        v
    }

    #[test]
    fn every_builtin_theme_meets_the_contrast_floors() {
        let mut failures = Vec::new();
        for t in builtin_themes() {
            let p = Palette::from_theme(&t);
            for pair in ui_pairs(&p) {
                let c = contrast(pair.fg, pair.bg);
                if c < pair.min {
                    failures.push(format!(
                        "{} / {}: {:.2}:1 < {:.1}:1",
                        t.name, pair.name, c, pair.min
                    ));
                }
            }
        }
        assert!(failures.is_empty(), "\n{}", failures.join("\n"));
    }

    #[test]
    fn the_two_sides_of_the_files_view_have_colours_that_are_told_apart() {
        for t in builtin_themes() {
            let p = Palette::from_theme(&t);
            let d = |a: Color, b: Color| {
                let (dr, dg, db) = (
                    f32::from(a.r) - f32::from(b.r),
                    f32::from(a.g) - f32::from(b.g),
                    f32::from(a.b) - f32::from(b.b),
                );
                (dr * dr + dg * dg + db * db).sqrt()
            };
            assert!(
                d(p.side_local, p.side_remote) > 60.0,
                "{}: side colours too close",
                t.name
            );
            // The tints are faint: close to the ground, yet not equal to it or to each other.
            assert_ne!(p.local_tint, p.remote_tint, "{}", t.name);
            assert!(
                d(p.local_tint, p.bg) < 30.0,
                "{}: local tint too strong",
                t.name
            );
            assert!(
                d(p.remote_tint, p.bg) < 30.0,
                "{}: remote tint too strong",
                t.name
            );
        }
    }

    #[test]
    fn disabled_controls_are_neutral_not_a_dimmed_enabled_look() {
        for t in builtin_themes() {
            let p = Palette::from_theme(&t);
            // No red (or any accent) fill; the label is not the enabled text colour either.
            assert_ne!(p.disabled_bg, p.danger, "{}", t.name);
            assert_ne!(p.disabled_bg, p.accent, "{}", t.name);
            assert_ne!(p.disabled_fg, p.text, "{}", t.name);
            assert_ne!(
                p.disabled_bg, p.raised,
                "{}: must differ from a Secondary button",
                t.name
            );
        }
    }

    /// An imported theme has no say in these floors: the derived tokens move on their own.
    #[test]
    fn a_hostile_imported_theme_still_gets_readable_tokens() {
        let mut t = builtin_themes().remove(0);
        // Accent text close to the background, dim text almost equal to it.
        t.ui = Some(nekoterm_store::theme::UiColors {
            accent: t.background.mix(Color::new(255, 255, 255), 0.08),
            tab_bar_bg: t.background,
            tab_active_bg: t.background,
            tab_text: t.background.mix(Color::new(255, 255, 255), 0.1),
            tab_text_dim: t.background.mix(Color::new(255, 255, 255), 0.05),
        });
        let p = Palette::from_theme(&t);
        for pair in ui_pairs(&p) {
            assert!(
                contrast(pair.fg, pair.bg) >= pair.min,
                "{}: {:.2}",
                pair.name,
                contrast(pair.fg, pair.bg)
            );
        }
    }

    /// Prints the table of ratios (before/after numbers for the tracker):
    /// `cargo test -p nekoterm --release contrast_table -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn contrast_table() {
        for t in builtin_themes() {
            let p = Palette::from_theme(&t);
            println!(
                "## {} (accent fill #{:02x}{:02x}{:02x})",
                t.name, p.accent.r, p.accent.g, p.accent.b
            );
            for pair in ui_pairs(&p) {
                println!(
                    "{:<44} {:>6.2}:1 (min {:.1})",
                    pair.name,
                    contrast(pair.fg, pair.bg),
                    pair.min
                );
            }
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
