//! Colour by host: a tab can carry a colour (a faint wash behind its title, in the colour of its mark)
//! so a production server is unmistakable among the tabs.
//!
//! Where the colour comes from, strongest first: the bookmark's own colour (the one it already
//! has for the sidebar), then the profile's `ui.tab_tint`, then the global value, then none. A
//! value that is not a colour is skipped and the next one decides.

#[cfg(test)]
use crate::appearance::Layers;
use crate::ui::palette::{self, Palette};
use nekoterm_store::Color;
#[cfg(test)]
use nekoterm_store::profiles::{Profile, resolve};
use nekoterm_store::settings::AppSettings;

pub const KEY: &str = "ui.tab_tint";

/// How much of the tint is mixed into the tab's background.
const WASH_ACTIVE: f32 = 0.20;
const WASH_IDLE: f32 = 0.10;

/// `#rrggbb` (the `#` is optional, and `#rgb` works too). Anything else is not a colour.
pub fn parse(text: &str) -> Option<Color> {
    let t = text.trim();
    let digits = t.strip_prefix('#').unwrap_or(t);
    if !matches!(digits.len(), 3 | 6) || !digits.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    Color::parse(t).ok()
}

/// The first of these that is a colour: the bookmark's colour, then the profile/global tint.
pub fn pick(bookmark_color: Option<&str>, setting: Option<&str>) -> Option<Color> {
    bookmark_color
        .and_then(parse)
        .or_else(|| setting.and_then(parse))
}

/// The tint of a tab opened with these layers.
#[cfg(test)]
pub fn for_layers(s: &AppSettings, profile: Option<&Profile>, l: &Layers) -> Option<Color> {
    let r = resolve(s, profile, &l.overrides);
    for_resolved(l.tint.as_deref(), &r.values)
}

/// The tint when the settings are already resolved (`resolved`: the result of `resolve(..).values`
/// for the tab), so one resolve serves every question about the tab.
pub fn for_resolved(bookmark_color: Option<&str>, resolved: &AppSettings) -> Option<Color> {
    let from_settings = resolved.extra.get(KEY).and_then(|v| v.as_str());
    pick(bookmark_color, from_settings)
}

/// What the tab strip draws for a tinted tab.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Look {
    /// The tab's background.
    pub wash: Color,
    /// The title colour, kept readable on the wash.
    pub text: Color,
}

pub fn look(tint: Color, p: &Palette, active: bool) -> Look {
    let base = if active { p.raised } else { p.panel };
    let wash = base.mix(tint, if active { WASH_ACTIVE } else { WASH_IDLE });
    let text = palette::ensure_contrast(if active { p.text } else { p.text_dim }, wash, 4.5);
    Look { wash, text }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::palette::Palette;
    use nekoterm_store::theme::builtin_themes;
    use serde_json::json;

    fn palette() -> Palette {
        Palette::from_theme(&builtin_themes()[0])
    }

    fn profile(v: serde_json::Value) -> Profile {
        Profile {
            id: "p".into(),
            name: "p".into(),
            sort_order: 0,
            values: v.as_object().cloned().unwrap_or_default(),
            created_at: 0,
            updated_at: 0,
        }
    }

    #[test]
    fn colours_parse_strictly() {
        assert_eq!(parse("#ff0000"), Some(Color::new(255, 0, 0)));
        assert_eq!(parse(" 00ff00 "), Some(Color::new(0, 255, 0)));
        assert_eq!(parse("#f00"), Some(Color::new(255, 0, 0)));
        assert_eq!(parse(""), None);
        assert_eq!(parse("red"), None);
        assert_eq!(parse("#ff00"), None);
        assert_eq!(parse("#gggggg"), None);
        assert_eq!(parse("#+f0000"), None);
    }

    #[test]
    fn the_bookmark_beats_the_profile_beats_nothing() {
        assert_eq!(
            pick(Some("#ff0000"), Some("#00ff00")),
            Some(Color::new(255, 0, 0))
        );
        assert_eq!(pick(None, Some("#00ff00")), Some(Color::new(0, 255, 0)));
        assert_eq!(pick(None, None), None);
        // A value that is not a colour is skipped, the next layer decides.
        assert_eq!(
            pick(Some("nonsense"), Some("#00ff00")),
            Some(Color::new(0, 255, 0))
        );
        assert_eq!(pick(Some("nonsense"), Some("also nonsense")), None);
        assert_eq!(pick(Some(""), None), None);
    }

    #[test]
    fn layers_resolve_through_the_profile() {
        let s = AppSettings::default();
        let p = profile(json!({"ui.tab_tint": "#cc0000"}));
        let none = Layers::default();
        assert_eq!(for_layers(&s, None, &none), None);
        assert_eq!(
            for_layers(&s, Some(&p), &none),
            Some(Color::new(0xcc, 0, 0))
        );
        let own = Layers {
            tint: Some("#0000ff".into()),
            ..Layers::default()
        };
        assert_eq!(for_layers(&s, Some(&p), &own), Some(Color::new(0, 0, 0xff)));
        // A profile value that is not a colour: ignored, no tint.
        let bad = profile(json!({"ui.tab_tint": "red"}));
        assert_eq!(for_layers(&s, Some(&bad), &none), None);
    }

    #[test]
    fn an_already_resolved_tab_gives_the_same_tint() {
        let s = AppSettings::default();
        let p = profile(json!({"ui.tab_tint": "#cc0000"}));
        let own = Layers {
            tint: Some("#0000ff".into()),
            ..Layers::default()
        };
        for l in [Layers::default(), own] {
            let r = resolve(&s, Some(&p), &l.overrides).values;
            assert_eq!(
                for_resolved(l.tint.as_deref(), &r),
                for_layers(&s, Some(&p), &l)
            );
        }
    }

    #[test]
    fn the_wash_is_faint_and_the_title_stays_readable() {
        let p = palette();
        for tint in [
            Color::new(0xcc, 0, 0),
            Color::new(0xff, 0xff, 0),
            Color::new(255, 255, 255),
            Color::new(0, 0, 0),
        ] {
            for active in [true, false] {
                let l = look(tint, &p, active);
                assert_ne!(l.wash, tint, "a wash, not a fill");
                assert!(palette::contrast(l.text, l.wash) >= 4.5);
            }
        }
    }
}
