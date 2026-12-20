//! What a bookmark's empty choice stands for. The editor's Theme, Font family, Font size and
//! Profile rows all say "Inherited" and, where they can, what that resolves to: the value that
//! applies and the layer it comes from (the bookmark's profile, the default profile, or Settings).
//! The resolution is the store's own (`profiles::resolve`), so the text cannot disagree with what a
//! tab gets.

use crate::ui::display::display_text;
use nekoterm_store::profiles::{self, Layer, Profile, Values};
use nekoterm_store::settings::AppSettings;
use nekoterm_store::theme::Theme;

/// The one name for "use the default" in the editor.
pub(super) const INHERITED: &str = "Inherited";

/// The bookmark settings that can be left to a lower layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Field {
    Theme,
    FontFamily,
    FontSize,
}

/// Where the applied value comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Source {
    Settings,
    /// The profile the bookmark names.
    Profile(String),
    /// The default profile (the bookmark names none, or one that is gone).
    DefaultProfile(String),
}

/// The value that applies to a bookmark that leaves `field` empty, and where it comes from.
/// `chosen` is the profile id the editor shows (`None`: no profile).
pub(super) fn resolve(
    field: Field,
    chosen: Option<&str>,
    global: &AppSettings,
    profiles_list: &[Profile],
    themes: &[Theme],
) -> (Source, String) {
    let picked = crate::appearance::pick_profile(
        profiles_list,
        chosen,
        global.default_profile_id.as_deref(),
    );
    let r = profiles::resolve(global, picked, &Values::new());
    let (key, value) = match field {
        Field::Theme => {
            let id = r.values.theme_id.clone();
            let name = themes
                .iter()
                .find(|t| t.id == id)
                .map(|t| t.name.clone())
                .unwrap_or(id);
            ("theme_id", name)
        }
        Field::FontFamily => {
            let f = r.values.font_family.trim().to_string();
            (
                "font_family",
                if f.is_empty() {
                    "the built-in font".to_string()
                } else {
                    f
                },
            )
        }
        Field::FontSize => ("font_size", format!("{}", r.values.font_size)),
    };
    let from = match (r.source.get(key), picked) {
        (Some(Layer::Profile), Some(p)) => {
            if chosen == Some(p.id.as_str()) {
                Source::Profile(p.name.clone())
            } else {
                Source::DefaultProfile(p.name.clone())
            }
        }
        _ => Source::Settings,
    };
    (from, value)
}

/// "Inherited (Solarized Dark, from profile "Work")".
pub(super) fn phrase(from: &Source, value: &str) -> String {
    let value = display_text(value, 40);
    match from {
        Source::Settings => format!("{INHERITED} ({value}, from Settings)"),
        Source::Profile(n) => format!(
            "{INHERITED} ({value}, from profile \"{}\")",
            display_text(n, 30)
        ),
        Source::DefaultProfile(n) => format!(
            "{INHERITED} ({value}, from default profile \"{}\")",
            display_text(n, 30)
        ),
    }
}

/// The text of `field`'s empty choice for a bookmark that names `chosen`.
pub(super) fn text_for(
    field: Field,
    chosen: Option<&str>,
    global: &AppSettings,
    profiles_list: &[Profile],
    themes: &[Theme],
) -> String {
    let (from, value) = resolve(field, chosen, global, profiles_list, themes);
    phrase(&from, &value)
}

/// The Profile row's empty choice: no profile of its own, so the default profile (if one is set
/// and exists) or Settings.
pub(super) fn no_profile_text(global: &AppSettings, profiles_list: &[Profile]) -> String {
    let default = global
        .default_profile_id
        .as_deref()
        .and_then(|id| profiles_list.iter().find(|p| p.id == id));
    match default {
        Some(p) => format!(
            "{INHERITED} (default profile \"{}\")",
            display_text(&p.name, 30)
        ),
        None => format!("{INHERITED} (Settings)"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn profile(id: &str, name: &str, values: serde_json::Value) -> Profile {
        Profile {
            id: id.into(),
            name: name.into(),
            sort_order: 0,
            values: values.as_object().cloned().unwrap_or_default(),
            created_at: 0,
            updated_at: 0,
        }
    }

    fn theme(id: &str, name: &str) -> Theme {
        let mut t = nekoterm_store::theme::builtin_themes()
            .into_iter()
            .next()
            .expect("a built-in theme");
        t.id = id.into();
        t.name = name.into();
        t
    }

    #[test]
    fn without_profiles_the_value_is_settings_and_says_so() {
        let g = AppSettings {
            theme_id: "t1".into(),
            ..AppSettings::default()
        };
        let themes = [theme("t1", "Solarized Dark")];
        assert_eq!(
            text_for(Field::Theme, None, &g, &[], &themes),
            "Inherited (Solarized Dark, from Settings)"
        );
        assert_eq!(
            text_for(Field::FontSize, None, &g, &[], &themes),
            "Inherited (14, from Settings)"
        );
        assert_eq!(no_profile_text(&g, &[]), "Inherited (Settings)");
    }

    #[test]
    fn a_default_profile_that_sets_the_theme_is_the_shown_value() {
        let g = AppSettings {
            theme_id: "t1".into(),
            default_profile_id: Some("p".into()),
            ..AppSettings::default()
        };
        let themes = [theme("t1", "Plain"), theme("t2", "Solarized Dark")];
        let ps = [profile("p", "Work", json!({"theme_id": "t2"}))];
        assert_eq!(
            text_for(Field::Theme, None, &g, &ps, &themes),
            "Inherited (Solarized Dark, from default profile \"Work\")"
        );
        // A key the default profile does not set still comes from Settings.
        assert_eq!(
            text_for(Field::FontSize, None, &g, &ps, &themes),
            "Inherited (14, from Settings)"
        );
        assert_eq!(
            no_profile_text(&g, &ps),
            "Inherited (default profile \"Work\")"
        );
    }

    #[test]
    fn the_chosen_profile_beats_the_default_profile() {
        let g = AppSettings {
            theme_id: "t1".into(),
            default_profile_id: Some("p".into()),
            ..AppSettings::default()
        };
        let themes = [
            theme("t1", "Plain"),
            theme("t2", "Two"),
            theme("t3", "Three"),
        ];
        let ps = [
            profile("p", "Work", json!({"theme_id": "t2"})),
            profile("q", "Home", json!({"theme_id": "t3"})),
        ];
        assert_eq!(
            text_for(Field::Theme, Some("q"), &g, &ps, &themes),
            "Inherited (Three, from profile \"Home\")"
        );
        // A chosen profile that is gone falls back to the default profile, as a tab does.
        assert_eq!(
            text_for(Field::Theme, Some("gone"), &g, &ps, &themes),
            "Inherited (Two, from default profile \"Work\")"
        );
    }

    #[test]
    fn there_is_one_phrase_for_use_the_default() {
        for s in [
            phrase(&Source::Settings, "x"),
            phrase(&Source::Profile("p".into()), "x"),
            phrase(&Source::DefaultProfile("p".into()), "x"),
            no_profile_text(&AppSettings::default(), &[]),
        ] {
            assert!(s.starts_with(INHERITED), "{s}");
            assert!(!s.contains("global setting"), "{s}");
        }
    }
}
