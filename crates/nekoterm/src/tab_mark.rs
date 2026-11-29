//! Tab marks by session type: a thin vertical bar on the left edge of a tab that says what kind of
//! session it is (its style) and which one (its colour). Pure decisions, no window.
//!
//! * a classified session (an environment label set on the bookmark, its folder or its
//!   profile): a solid full-height bar in the label's colour and, when the label wants one, a
//!   short text badge (PROD, STG, DEV, or the user's own);
//! * a bookmarked session without a label: a solid, shorter bar (half height, centred) in a
//!   colour derived from the bookmark's id, or the user's own colour for it;
//! * a session that is not from a bookmark (quick connect, a link): a dashed neutral grey bar, or
//!   the private style for a private tab (which wins over every label and colour);
//! * a local shell: no bar.
//!
//! Colour alone never carries the meaning: the style differs (full, short, dashed, dotted) and
//! the badge is text. Every colour is kept at 3 : 1 against the tab strip of the theme in use
//! (the WCAG minimum for a graphical object), and a badge's text is black or white, whichever
//! reads better on it.

use crate::ui::palette::{self, Palette};
use nekoterm_store::Color;
use nekoterm_store::env_label::EnvLabel;

/// The settings keys environment labels use, spelled out here (the store owns their meaning,
/// `nekoterm_store::env_label`) so the registry check in `app.rs` finds them in use.
#[allow(dead_code)]
pub const SETTING_KEYS: [&str; 2] = ["ui.env_label", "ui.env_labels"];

/// What the bar looks like.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    /// Solid, the whole height of the tab: a classified session.
    Full,
    /// Solid, about half the height and centred: a bookmarked session without a label.
    Short,
    /// Dashed, neutral: a session that is not from a bookmark.
    Dashed,
    /// Solid, the whole height, neutral, with a "?" badge: the session names an environment
    /// label that does not exist (deleted, or from an imported file). Not "no label": a host
    /// that was marked Production must never look unmarked.
    Unknown,
    /// Dotted, in the private purple: a private tab. It comes with quick connect's mask icon and the "Private" chip, so one tab shows one coherent private look.
    Private,
    /// No bar: a local shell.
    None,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mark {
    pub style: Style,
    pub color: Color,
    /// The label's short text, when the label shows it.
    pub badge: Option<String>,
}

impl Mark {
    pub const NONE: Mark = Mark {
        style: Style::None,
        color: Color::new(0, 0, 0),
        badge: None,
    };

    /// Whether anything is drawn.
    pub fn is_shown(&self) -> bool {
        self.style != Style::None
    }
}

/// Where a session came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source<'a> {
    /// A local shell.
    Local,
    /// A bookmark (its id).
    Bookmark(&'a str),
    /// Quick connect, a link without a bookmark.
    Quick,
}

/// The mark of a session.
///
/// * `label`: the environment label that applies (already resolved: bookmark over folder over
///   profile), if any. A label wins over everything, so a labelled local shell is marked too.
/// * `override_colour`: the user's own colour for a bookmarked session (the bookmark's colour
///   tag, else the profile's tab colour).
/// * `private`: the tab is a private one (some pane of it is a private quick connect). It shows the
///   dotted private bar in the private purple and nothing from a bookmark, folder, profile or label:
///   the private look is a safety signal and wins over every other colour or name.
#[cfg(test)]
pub fn tab_mark(
    source: Source<'_>,
    label: Option<&EnvLabel>,
    override_colour: Option<Color>,
    private: bool,
    theme: &Palette,
) -> Mark {
    let labelled = match label {
        Some(l) => Labelled::Known(l),
        None => Labelled::None,
    };
    tab_mark_labelled(source, labelled, override_colour, private, theme)
}

/// What the label ids of a session come to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Labelled<'a> {
    /// No level names a label.
    None,
    /// A label that exists.
    Known(&'a EnvLabel),
    /// A level names a label, but none that names exists.
    Unknown,
}

/// The label state of a session: the first known label among the bookmark's own, its folders'
/// (nearest first) and the profile's; when none is known but some level names one, `Unknown`.
pub fn labelled_for<'a>(
    all: &'a [EnvLabel],
    own: Option<&str>,
    folders: &[Option<String>],
    profile: Option<&str>,
) -> Labelled<'a> {
    if let Some(l) = label_for(all, own, folders, profile) {
        return Labelled::Known(l);
    }
    let named = std::iter::once(own)
        .chain(folders.iter().map(|f| f.as_deref()))
        .chain(std::iter::once(profile))
        .flatten()
        .any(|id| !id.trim().is_empty());
    if named {
        Labelled::Unknown
    } else {
        Labelled::None
    }
}

/// `tab_mark` with the label state (see [`Labelled`]).
pub fn tab_mark_labelled(
    source: Source<'_>,
    labelled: Labelled<'_>,
    override_colour: Option<Color>,
    private: bool,
    theme: &Palette,
) -> Mark {
    let label = match labelled {
        Labelled::Known(l) => Some(l),
        _ => None,
    };
    if private {
        return Mark {
            style: Style::Private,
            color: visible(crate::ui::tabs::private_purple(), theme),
            badge: None,
        };
    }
    if let Some(l) = label {
        return Mark {
            style: Style::Full,
            color: visible(l.color, theme),
            badge: (l.badge && !l.short.is_empty()).then(|| l.short.clone()),
        };
    }
    if labelled == Labelled::Unknown {
        return Mark {
            style: Style::Unknown,
            color: visible(NEUTRAL, theme),
            badge: Some("?".into()),
        };
    }
    match source {
        Source::Local => Mark::NONE,
        Source::Bookmark(id) => Mark {
            style: Style::Short,
            color: visible(
                override_colour.unwrap_or_else(|| derived_color(id, theme.dark)),
                theme,
            ),
            badge: None,
        },
        Source::Quick => Mark {
            style: Style::Dashed,
            color: visible(NEUTRAL, theme),
            badge: None,
        },
    }
}

/// The colour that washes a tab: the label's colour, else the user's own colour for the
/// bookmark. The derived colour of a bookmark is for the bar only (a wash on every bookmarked tab
/// would be noise). The bar and the wash are the same colour (the contrast-adjusted one the bar
/// is drawn in, `visible`), so they agree.
pub fn wash(
    label: Option<&EnvLabel>,
    override_colour: Option<Color>,
    theme: &Palette,
) -> Option<Color> {
    label
        .map(|l| l.color)
        .or(override_colour)
        .map(|c| visible(c, theme))
}

/// The label that applies: the first known one among the bookmark's own, its folders' (nearest
/// first) and the profile's.
pub fn label_for<'a>(
    all: &'a [EnvLabel],
    own: Option<&str>,
    folders: &[Option<String>],
    profile: Option<&str>,
) -> Option<&'a EnvLabel> {
    nekoterm_store::env_label::resolve(
        all,
        std::iter::once(own)
            .chain(folders.iter().map(|f| f.as_deref()))
            .chain(std::iter::once(profile.filter(|p| !p.is_empty()))),
    )
}

const NEUTRAL: Color = Color::new(0x8c, 0x8c, 0x8c);

/// The colour a mark is drawn in: `c`, moved toward black or white until it is at least 3 : 1
/// against both the idle and the active tab background.
pub fn visible(c: Color, theme: &Palette) -> Color {
    let mut c = c;
    for _ in 0..3 {
        c = palette::ensure_contrast(c, theme.panel, MIN_CONTRAST);
        c = palette::ensure_contrast(c, theme.raised, MIN_CONTRAST);
        if palette::contrast(c, theme.panel) >= MIN_CONTRAST
            && palette::contrast(c, theme.raised) >= MIN_CONTRAST
        {
            break;
        }
    }
    c
}

const MIN_CONTRAST: f32 = 3.0;

/// The text colour of a badge drawn on `bar`.
pub fn badge_text(bar: Color) -> Color {
    palette::text_on(bar)
}

// ---------------------------------------------------------------------------------------------
// The colour derived from a bookmark's id
// ---------------------------------------------------------------------------------------------

/// FNV-1a, 64 bits, over the bytes of `s`. Fixed by its definition, so the same id gives the same
/// colour in every run and every build (unlike `std`'s hasher).
pub fn fnv1a(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Twelve hues (degrees) for derived colours. The reserved label colours are red (0), amber
/// (about 41) and green (about 137): every hue here is at least 25 degrees from each of them.
pub const HUES: [f32; 12] = [
    72.0, 100.0, 168.0, 184.0, 200.0, 218.0, 236.0, 254.0, 272.0, 290.0, 308.0, 326.0,
];

/// Which of the twelve hues a bookmark id gets.
pub fn hue_index(id: &str) -> usize {
    (fnv1a(id) % HUES.len() as u64) as usize
}

/// The derived colour of a bookmark id: its hue, lighter for a dark theme and darker for a light
/// one so that it reads on either.
pub fn derived_color(id: &str, dark_theme: bool) -> Color {
    hue_color(HUES[hue_index(id)], dark_theme)
}

/// A hue as drawn on a dark or a light theme.
pub fn hue_color(hue: f32, dark_theme: bool) -> Color {
    let (s, l) = if dark_theme {
        (0.62, 0.64)
    } else {
        (0.62, 0.38)
    };
    hsl(hue, s, l)
}

/// HSL to sRGB (hue in degrees, saturation and lightness 0..1).
pub fn hsl(h: f32, s: f32, l: f32) -> Color {
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let hp = (h.rem_euclid(360.0)) / 60.0;
    let x = c * (1.0 - (hp % 2.0 - 1.0).abs());
    let (r, g, b) = match hp as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = l - c / 2.0;
    let f = |v: f32| ((v + m) * 255.0).round().clamp(0.0, 255.0) as u8;
    Color::new(f(r), f(g), f(b))
}

/// The hue of a colour in degrees (0 for a grey).
#[cfg(test)]
pub fn hue_of(c: Color) -> f32 {
    let (r, g, b) = (
        f32::from(c.r) / 255.0,
        f32::from(c.g) / 255.0,
        f32::from(c.b) / 255.0,
    );
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let d = max - min;
    if d == 0.0 {
        return 0.0;
    }
    let h = if max == r {
        ((g - b) / d).rem_euclid(6.0)
    } else if max == g {
        (b - r) / d + 2.0
    } else {
        (r - g) / d + 4.0
    };
    h * 60.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_store::env_label::{builtins, labels};
    use nekoterm_store::theme::builtin_themes;

    fn themes() -> Vec<Palette> {
        builtin_themes().iter().map(Palette::from_theme).collect()
    }

    fn dark() -> Palette {
        themes().into_iter().find(|p| p.dark).unwrap()
    }

    fn light() -> Palette {
        themes().into_iter().find(|p| !p.dark).unwrap()
    }

    fn prod() -> EnvLabel {
        builtins().remove(0)
    }

    #[test]
    fn the_settings_keys_are_the_stores() {
        assert_eq!(
            SETTING_KEYS,
            [
                nekoterm_store::env_label::PROFILE_KEY,
                nekoterm_store::env_label::SETTING_KEY
            ]
        );
    }

    #[test]
    fn the_hash_is_fnv1a_and_never_changes() {
        // The published test vectors of FNV-1a 64.
        assert_eq!(fnv1a(""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a("a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a("foobar"), 0x8594_4171_f739_67e8);
        // So the colour of an id is fixed for good: a change here recolours every user's tabs.
        assert_eq!(hue_index("a"), (0xaf63_dc4c_8601_ec8c_u64 % 12) as usize);
        assert_eq!(hue_index("5f0d1c3e-7a21-4c58-9d0e-3b1f6a2c8e47"), 9);
        assert_eq!(
            derived_color("5f0d1c3e-7a21-4c58-9d0e-3b1f6a2c8e47", true),
            derived_color("5f0d1c3e-7a21-4c58-9d0e-3b1f6a2c8e47", true)
        );
    }

    #[test]
    fn the_twelve_hues_keep_away_from_the_reserved_colours() {
        let reserved: Vec<f32> = builtins().iter().map(|l| hue_of(l.color)).collect();
        assert_eq!(reserved.len(), 3);
        for h in HUES {
            for r in &reserved {
                let d = (h - r).abs();
                let d = d.min(360.0 - d);
                assert!(d >= 25.0, "hue {h} is {d} degrees from a reserved {r}");
            }
        }
        // And from each other.
        for (i, a) in HUES.iter().enumerate() {
            for b in &HUES[i + 1..] {
                assert!((a - b).abs() >= 12.0);
            }
        }
    }

    #[test]
    fn many_ids_use_all_twelve_hues() {
        let mut seen = [0usize; 12];
        for i in 0..1200 {
            seen[hue_index(&format!("bookmark-{i}"))] += 1;
        }
        assert!(seen.iter().all(|n| *n > 40), "{seen:?}");
    }

    #[test]
    fn a_derived_colour_reads_in_every_built_in_theme() {
        for p in themes() {
            for (i, hue) in HUES.iter().enumerate() {
                let c = visible(hue_color(*hue, p.dark), &p);
                assert!(palette::contrast(c, p.panel) >= 3.0, "{i} on panel");
                assert!(palette::contrast(c, p.raised) >= 3.0, "{i} on raised");
            }
        }
    }

    #[test]
    fn built_in_label_colours_read_in_every_theme() {
        for p in themes() {
            for l in builtins() {
                let m = tab_mark(Source::Bookmark("b"), Some(&l), None, false, &p);
                assert!(palette::contrast(m.color, p.panel) >= 3.0, "{}", l.id);
                assert!(palette::contrast(m.color, p.raised) >= 3.0, "{}", l.id);
                let t = badge_text(m.color);
                assert!(palette::contrast(t, m.color) >= 4.5);
            }
        }
    }

    #[test]
    fn a_labelled_session_has_the_full_bar_and_its_badge() {
        let m = tab_mark(Source::Bookmark("b"), Some(&prod()), None, false, &dark());
        assert_eq!(m.style, Style::Full);
        assert_eq!(m.badge.as_deref(), Some("PROD"));
        // The label beats the user's own colour and the source.
        let m = tab_mark(
            Source::Quick,
            Some(&prod()),
            Some(Color::new(1, 2, 3)),
            false,
            &dark(),
        );
        assert_eq!(m.style, Style::Full);
        // A private tab wins over the label: no label colour, no badge.
        let m = tab_mark(Source::Bookmark("b"), Some(&prod()), None, true, &dark());
        assert_eq!(m.style, Style::Private);
        assert_eq!(m.badge, None);
        assert_ne!(m.color, prod().color);
        let m = tab_mark(Source::Local, Some(&prod()), None, false, &dark());
        assert_eq!(m.style, Style::Full, "a label set on a local session shows");
    }

    #[test]
    fn the_badge_follows_the_labels_own_choice() {
        let mut l = prod();
        l.badge = false;
        assert_eq!(
            tab_mark(Source::Quick, Some(&l), None, false, &dark()).badge,
            None
        );
        let mut l = prod();
        l.short = String::new();
        assert_eq!(
            tab_mark(Source::Quick, Some(&l), None, false, &dark()).badge,
            None
        );
        let stored = serde_json::json!([{"id": "development", "badge": false}]);
        let all = labels(Some(&stored));
        let dev = nekoterm_store::env_label::find(&all, "development").unwrap();
        assert_eq!(
            tab_mark(Source::Quick, Some(dev), None, false, &dark()).badge,
            None
        );
    }

    #[test]
    fn a_bookmark_without_a_label_has_the_short_bar_in_its_own_colour() {
        let p = dark();
        let m = tab_mark(Source::Bookmark("id-1"), None, None, false, &p);
        assert_eq!(m.style, Style::Short);
        assert_eq!(m.badge, None);
        assert_eq!(m.color, visible(derived_color("id-1", true), &p));
        // Stable: asking again gives the same.
        assert_eq!(m, tab_mark(Source::Bookmark("id-1"), None, None, false, &p));
        // The user's colour replaces the derived one.
        let own = Color::new(0x20, 0x90, 0xf0);
        let m = tab_mark(Source::Bookmark("id-1"), None, Some(own), false, &p);
        assert_eq!(m.style, Style::Short);
        assert_eq!(m.color, visible(own, &p));
        // The light theme gets a colour of its own, still the same hue.
        let l = tab_mark(Source::Bookmark("id-1"), None, None, false, &light());
        assert_ne!(
            l.color,
            tab_mark(Source::Bookmark("id-1"), None, None, false, &p).color
        );
        assert!((hue_of(l.color) - hue_of(m_color_dark("id-1"))).abs() < 6.0);
    }

    fn m_color_dark(id: &str) -> Color {
        tab_mark(Source::Bookmark(id), None, None, false, &dark()).color
    }

    #[test]
    fn a_session_not_from_a_bookmark_is_dashed_or_private() {
        let p = dark();
        let q = tab_mark(Source::Quick, None, Some(Color::new(9, 9, 9)), false, &p);
        assert_eq!(q.style, Style::Dashed);
        assert_eq!(q.badge, None);
        // Neutral: no hue to speak of, whatever colour the profile asks for.
        assert!(q.color.r.abs_diff(q.color.g) < 4 && q.color.g.abs_diff(q.color.b) < 4);
        let pr = tab_mark(Source::Quick, None, None, true, &p);
        assert_eq!(pr.style, Style::Private);
        // The private flag is the tab's: it wins over a bookmark's or a local shell's own mark
        // (a tab with a private pane and a bookmarked one beside it), in the private purple.
        for source in [Source::Local, Source::Bookmark("b")] {
            let m = tab_mark(source, None, Some(Color::new(9, 9, 9)), true, &p);
            assert_eq!(m.style, Style::Private);
            assert_eq!(m.color, visible(crate::ui::tabs::private_purple(), &p));
        }
    }

    #[test]
    fn a_local_shell_has_no_bar() {
        let m = tab_mark(
            Source::Local,
            None,
            Some(Color::new(1, 1, 1)),
            false,
            &dark(),
        );
        assert_eq!(m, Mark::NONE);
        assert!(!m.is_shown());
    }

    #[test]
    fn every_kind_of_session_is_told_apart_without_colour() {
        let p = dark();
        let styles: Vec<Style> = [
            tab_mark(Source::Bookmark("b"), Some(&prod()), None, false, &p),
            tab_mark(Source::Bookmark("b"), None, None, false, &p),
            tab_mark(Source::Quick, None, None, false, &p),
            tab_mark(Source::Quick, None, None, true, &p),
            tab_mark(Source::Local, None, None, false, &p),
        ]
        .iter()
        .map(|m| m.style)
        .collect();
        for (i, a) in styles.iter().enumerate() {
            for b in &styles[i + 1..] {
                assert_ne!(a, b);
            }
        }
    }

    #[test]
    fn the_label_is_the_strongest_known_one_and_the_wash_follows_it() {
        let all = labels(None);
        let folders = [None, Some("staging".to_string()), Some("production".into())];
        assert_eq!(
            label_for(&all, Some("development"), &folders, Some("production"))
                .map(|l| l.id.as_str()),
            Some("development")
        );
        assert_eq!(
            label_for(&all, None, &folders, Some("production")).map(|l| l.id.as_str()),
            Some("staging"),
            "the nearest folder beats a farther one and the profile"
        );
        assert_eq!(
            label_for(&all, None, &[None], Some("production")).map(|l| l.id.as_str()),
            Some("production")
        );
        assert_eq!(label_for(&all, None, &[], Some("")), None);
        assert_eq!(label_for(&all, Some("c-gone"), &[], None), None);
        let own = Color::new(1, 2, 3);
        let p = dark();
        assert_eq!(
            wash(Some(&prod()), Some(own), &p),
            Some(visible(prod().color, &p))
        );
        assert_eq!(wash(None, Some(own), &p), Some(visible(own, &p)));
        assert_eq!(wash(None, None, &p), None);
    }

    #[test]
    fn the_wash_is_the_colour_the_bar_is_drawn_in() {
        // A colour too close to the tab strip is moved by `visible`; the wash must use that too.
        for p in [dark(), light()] {
            let bad = if p.dark {
                Color::new(0x10, 0x10, 0x10)
            } else {
                Color::new(0xf0, 0xf0, 0xf0)
            };
            let bar = tab_mark(Source::Bookmark("b"), None, Some(bad), false, &p);
            assert_ne!(bar.color, bad, "the bar had to be moved");
            assert_eq!(wash(None, Some(bad), &p), Some(bar.color));
            let l = EnvLabel {
                color: bad,
                ..prod()
            };
            let bar = tab_mark(Source::Local, Some(&l), None, false, &p);
            assert_eq!(wash(Some(&l), None, &p), Some(bar.color));
        }
    }

    #[test]
    fn a_label_that_does_not_exist_is_marked_not_dropped() {
        let all = nekoterm_store::env_label::labels(None);
        let p = dark();
        // Nothing named: no label. A known label anywhere wins (as before).
        assert_eq!(labelled_for(&all, None, &[None], None), Labelled::None);
        assert_eq!(labelled_for(&all, Some(""), &[], Some("")), Labelled::None);
        assert!(matches!(
            labelled_for(&all, Some("c-gone"), &[Some("production".into())], None),
            Labelled::Known(l) if l.id == "production"
        ));
        // Named but unknown, at any level: Unknown.
        for (own, folders, profile) in [
            (Some("c-gone"), vec![], None),
            (None, vec![None, Some("c-gone".to_string())], None),
            (None, vec![], Some("c-gone")),
        ] {
            assert_eq!(
                labelled_for(&all, own, &folders, profile),
                Labelled::Unknown,
                "{own:?} {folders:?} {profile:?}"
            );
        }
        // Drawn as a full-height neutral bar with a "?" badge, for a bookmark, a quick session
        // or a local shell alike; never the short bar or none.
        for source in [Source::Bookmark("b"), Source::Quick, Source::Local] {
            let m = tab_mark_labelled(
                source,
                Labelled::Unknown,
                Some(Color::new(9, 9, 9)),
                false,
                &p,
            );
            assert_eq!(m.style, Style::Unknown);
            assert_eq!(m.badge.as_deref(), Some("?"));
            assert!(m.is_shown());
            assert!(m.color.r.abs_diff(m.color.g) < 4 && m.color.g.abs_diff(m.color.b) < 4);
            assert!(palette::contrast(m.color, p.panel) >= MIN_CONTRAST);
        }
        // Private still wins; a known label is unchanged.
        let m = tab_mark_labelled(Source::Quick, Labelled::Unknown, None, true, &p);
        assert_eq!(m.style, Style::Private);
        let m = tab_mark_labelled(Source::Quick, Labelled::Known(&prod()), None, false, &p);
        assert_eq!(m.style, Style::Full);
    }

    #[test]
    fn hsl_maps_the_primaries() {
        assert_eq!(hsl(0.0, 1.0, 0.5), Color::new(255, 0, 0));
        assert_eq!(hsl(120.0, 1.0, 0.5), Color::new(0, 255, 0));
        assert_eq!(hsl(240.0, 1.0, 0.5), Color::new(0, 0, 255));
        assert!((hue_of(hsl(200.0, 0.6, 0.5)) - 200.0).abs() < 2.0);
    }
}
