//! The "Window backdrop" setting: None (default), Mica, Mica Alt, Acrylic. The value is stored
//! as a machine-local `ui.window_backdrop` key (a generic settings key, not part of exports).
//! The system material itself is `nekoterm_core::platform::backdrop`.

use nekoterm_core::platform::backdrop::{self, Backdrop};
use nekoterm_store::settings::AppSettings;

pub const KEY: &str = "ui.window_backdrop";

/// Settings order and labels. `None` first: it is the default (opaque window).
pub const OPTIONS: [(Backdrop, &str); 4] = [
    (Backdrop::None, "None"),
    (Backdrop::Mica, "Mica"),
    (Backdrop::MicaAlt, "Mica Alt"),
    (Backdrop::Acrylic, "Acrylic"),
];

pub fn serialize(b: Backdrop) -> &'static str {
    match b {
        Backdrop::None => "none",
        Backdrop::Mica => "mica",
        Backdrop::MicaAlt => "mica_alt",
        Backdrop::Acrylic => "acrylic",
    }
}

/// Unknown or missing text means `None`: a stored value from a newer build never breaks the window.
pub fn parse(s: &str) -> Backdrop {
    match s {
        "mica" => Backdrop::Mica,
        "mica_alt" => Backdrop::MicaAlt,
        "acrylic" => Backdrop::Acrylic,
        _ => Backdrop::None,
    }
}

/// The stored choice, whether or not this machine supports it.
pub fn chosen(s: &AppSettings) -> Backdrop {
    s.extra
        .get(KEY)
        .and_then(|v| v.as_str())
        .map_or(Backdrop::None, parse)
}

/// What the window actually uses: the choice, or `None` when it is unsupported here.
pub fn effective(s: &AppSettings) -> Backdrop {
    let b = chosen(s);
    if backdrop::supported(b).is_ok() {
        b
    } else {
        Backdrop::None
    }
}

/// Each option with the reason it cannot be used here, if any.
pub fn options() -> Vec<(Backdrop, &'static str, Option<String>)> {
    OPTIONS
        .iter()
        .map(|(b, label)| (*b, *label, backdrop::supported(*b).err().map(|u| u.reason)))
        .collect()
}

/// Opacity of the terminal's default background. Text is never made transparent; with a
/// backdrop on, only the fill lets some of the material through (conservative on purpose).
pub fn terminal_bg_alpha(b: Backdrop) -> f32 {
    match b {
        Backdrop::None => 1.0,
        _ => 0.85,
    }
}

/// What a backdrop request came to: the backdrop in force and, when the request could not be
/// honoured, why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settled {
    pub in_force: Backdrop,
    pub failure: Option<String>,
}

/// Turn the result of trying to apply `b` into what is in force: on failure the window is
/// opaque (`None`) again and the reason is kept.
pub fn settle(b: Backdrop, result: Result<(), String>) -> Settled {
    match result {
        Ok(()) => Settled {
            in_force: b,
            failure: None,
        },
        Err(why) => Settled {
            in_force: Backdrop::None,
            failure: Some(why),
        },
    }
}

/// Set by the root: why the chosen backdrop is not in force, if it is not (settings page).
pub struct Failure(pub Option<String>);
impl gpui::Global for Failure {}

/// Switch `window` to `b`: gpui's window background first (Transparent for a material, Opaque
/// for none), then the system backdrop, which has to come after any background change.
/// Returns what is in force afterwards; on any failure the window is made opaque again.
pub fn apply_to_window(window: &mut gpui::Window, b: Backdrop) -> Settled {
    window.set_background_appearance(if b == Backdrop::None {
        gpui::WindowBackgroundAppearance::Opaque
    } else {
        gpui::WindowBackgroundAppearance::Transparent
    });
    let result = match hwnd_of(window) {
        None => Err("could not get the window handle".to_string()),
        Some(hwnd) => match backdrop::apply(hwnd, b) {
            Ok(backdrop::Outcome::Applied) => Ok(()),
            Ok(backdrop::Outcome::AccentNotDisabled) => {
                eprintln!("nekoterm: window backdrop set, but it may not be visible");
                Ok(())
            }
            Err(e) => Err(e.to_string()),
        },
    };
    let settled = settle(b, result);
    if let Some(why) = &settled.failure {
        eprintln!("nekoterm: could not set the window backdrop: {why}");
        window.set_background_appearance(gpui::WindowBackgroundAppearance::Opaque);
    }
    settled
}

#[cfg(windows)]
fn hwnd_of(window: &gpui::Window) -> Option<isize> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match HasWindowHandle::window_handle(window).ok()?.as_raw() {
        RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
        _ => None,
    }
}

#[cfg(not(windows))]
fn hwnd_of(_window: &gpui::Window) -> Option<isize> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn with(v: serde_json::Value) -> AppSettings {
        let mut s = AppSettings::default();
        s.extra.insert(KEY.into(), v);
        s
    }

    #[test]
    fn registry_lists_exactly_these_options() {
        use nekoterm_store::settings_registry::{Kind, find};
        let Kind::Choice(choices) = find(KEY).expect("registered").kind else {
            panic!("not a choice")
        };
        let listed: Vec<(&str, &str)> = choices.iter().map(|c| (c.value, c.label)).collect();
        let ours: Vec<(&str, &str)> = OPTIONS.iter().map(|(b, l)| (serialize(*b), *l)).collect();
        assert_eq!(listed, ours);
        assert_eq!(
            find(KEY).unwrap().default.effective_json(),
            serde_json::json!(serialize(Backdrop::None))
        );
    }

    #[test]
    fn default_is_none() {
        assert_eq!(chosen(&AppSettings::default()), Backdrop::None);
        assert_eq!(effective(&AppSettings::default()), Backdrop::None);
    }

    #[test]
    fn serialize_and_parse_round_trip() {
        for (b, _) in OPTIONS {
            assert_eq!(parse(serialize(b)), b);
        }
    }

    #[test]
    fn unknown_or_wrong_typed_values_mean_none() {
        assert_eq!(parse("frosted"), Backdrop::None);
        assert_eq!(parse(""), Backdrop::None);
        assert_eq!(chosen(&with(json!(3))), Backdrop::None);
        assert_eq!(chosen(&with(json!("Acrylic"))), Backdrop::None);
        assert_eq!(chosen(&with(json!("acrylic"))), Backdrop::Acrylic);
    }

    #[test]
    fn option_list_starts_with_none_and_none_is_supported() {
        let o = options();
        assert_eq!(
            o.iter().map(|(_, l, _)| *l).collect::<Vec<_>>(),
            ["None", "Mica", "Mica Alt", "Acrylic"]
        );
        assert_eq!(o[0].0, Backdrop::None);
        assert!(o[0].2.is_none());
        for (b, _, why) in &o {
            assert_eq!(why.is_some(), backdrop::supported(*b).is_err());
        }
    }

    #[test]
    fn unsupported_choice_is_not_used() {
        let s = with(json!("mica"));
        assert_eq!(chosen(&s), Backdrop::Mica);
        let want = if backdrop::supported(Backdrop::Mica).is_ok() {
            Backdrop::Mica
        } else {
            Backdrop::None
        };
        assert_eq!(effective(&s), want);
    }

    #[test]
    fn a_failed_apply_leaves_the_window_opaque() {
        let ok = settle(Backdrop::Acrylic, Ok(()));
        assert_eq!(ok.in_force, Backdrop::Acrylic);
        assert_eq!(ok.failure, None);
        let bad = settle(Backdrop::Acrylic, Err("nope".into()));
        assert_eq!(bad.in_force, Backdrop::None);
        assert_eq!(bad.failure.as_deref(), Some("nope"));
        assert_eq!(terminal_bg_alpha(bad.in_force), 1.0);
    }

    #[test]
    fn only_the_fill_is_translucent() {
        assert_eq!(terminal_bg_alpha(Backdrop::None), 1.0);
        for b in [Backdrop::Mica, Backdrop::MicaAlt, Backdrop::Acrylic] {
            let a = terminal_bg_alpha(b);
            assert!((0.5..1.0).contains(&a));
        }
    }
}
