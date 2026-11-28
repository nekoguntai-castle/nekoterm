//! Turning stored settings (plus per-bookmark overrides and a theme preview) into what a
//! terminal view needs. Pure functions, so "settings are applied to views" is testable
//! without a window.

use crate::view::{TermSettings, pick_font};
use gpui::Font;
use nekoterm_store::Theme;
use nekoterm_store::profiles::{Values, resolve};
use nekoterm_store::settings::AppSettings;
use nekoterm_store::theme::DEFAULT_DARK_ID;

pub const MIN_FONT_SIZE: f32 = 6.0;
pub const MAX_FONT_SIZE: f32 = 72.0;
pub const DEFAULT_FONT_SIZE: f32 = 14.0;

/// The font for a family name from settings: the stored default `monospace` (or a family that
/// is not installed) means "the best installed monospace font", anything else is used as is.
pub fn font_for_setting(family: &str, available: &[String]) -> Font {
    let auto = pick_font(available);
    let family = family.trim();
    if family.is_empty() || family == "monospace" || !available.iter().any(|a| a == family) {
        return auto;
    }
    let mut f = gpui::font(family.to_string());
    f.fallbacks = auto.fallbacks;
    f
}

pub fn clamp_font_size(size: f32) -> f32 {
    if size.is_finite() {
        size.clamp(MIN_FONT_SIZE, MAX_FONT_SIZE)
    } else {
        DEFAULT_FONT_SIZE
    }
}

/// New size after a Ctrl+= / Ctrl+- step (whole points).
pub fn step_font_size(current: f32, delta: f32) -> f32 {
    clamp_font_size((current + delta).round())
}

/// Live terminal settings for one tab: the app settings with the bookmark's overrides on top,
/// layered by the store's resolver. (No profile layer yet: the app has no UI to choose one.)
pub fn term_settings(s: &AppSettings, ov: &Values, available: &[String]) -> TermSettings {
    let r = resolve(s, None, ov).values;
    TermSettings {
        font: font_for_setting(&r.font_family, available),
        font_size: clamp_font_size(r.font_size),
        scrollback_lines: r.scrollback_lines,
        cursor_style: r.cursor_style,
        cursor_blink: r.cursor_blink,
        copy_on_select: r.copy_on_select,
        log: None,
        bg_alpha: 1.0, // the root sets it from the window backdrop actually in force
    }
}

/// Which theme a tab shows: the preview (active tab only) beats the resolved value (the
/// bookmark's override over the global setting).
pub fn theme_id_for(
    s: &AppSettings,
    ov: &Values,
    preview: Option<&str>,
    is_active: bool,
) -> String {
    if is_active && let Some(p) = preview {
        return p.to_string();
    }
    resolve(s, None, ov).values.theme_id
}

/// Look a theme up, falling back to the first built-in (a deleted theme must not break tabs).
pub fn find_theme<'a>(themes: &'a [Theme], id: &str) -> &'a Theme {
    themes
        .iter()
        .find(|t| t.id == id)
        .or_else(|| themes.iter().find(|t| t.id == DEFAULT_DARK_ID))
        .unwrap_or(&themes[0])
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_store::settings::CursorStyle;
    use nekoterm_store::theme::builtin_themes;

    fn ovr(v: serde_json::Value) -> Values {
        v.as_object().cloned().unwrap_or_default()
    }

    fn fonts() -> Vec<String> {
        ["DejaVu Sans Mono", "Fira Code", "Noto Sans CJK JP"]
            .iter()
            .map(|s| s.to_string())
            .collect()
    }

    #[test]
    fn the_default_family_means_auto_pick() {
        assert_eq!(
            font_for_setting("monospace", &fonts()).family.as_ref(),
            "DejaVu Sans Mono"
        );
        assert_eq!(
            font_for_setting("", &fonts()).family.as_ref(),
            "DejaVu Sans Mono"
        );
        assert_eq!(
            font_for_setting("Fira Code", &fonts()).family.as_ref(),
            "Fira Code"
        );
        assert_eq!(
            font_for_setting("Missing Font", &fonts()).family.as_ref(),
            "DejaVu Sans Mono",
            "an uninstalled family falls back"
        );
        assert!(
            font_for_setting("Fira Code", &fonts()).fallbacks.is_some(),
            "CJK fallbacks are kept"
        );
    }

    #[test]
    fn font_size_steps_and_clamps() {
        assert_eq!(step_font_size(14.0, 1.0), 15.0);
        assert_eq!(step_font_size(14.0, -1.0), 13.0);
        assert_eq!(step_font_size(6.0, -1.0), 6.0);
        assert_eq!(step_font_size(72.0, 1.0), 72.0);
        assert_eq!(clamp_font_size(f32::NAN), 14.0);
        assert_eq!(clamp_font_size(1000.0), 72.0);
    }

    #[test]
    fn settings_reach_the_view_settings() {
        let s = AppSettings {
            font_size: 17.0,
            scrollback_lines: 2500,
            cursor_style: CursorStyle::Beam,
            cursor_blink: true,
            copy_on_select: true,
            ..AppSettings::default()
        };
        let t = term_settings(&s, &Values::default(), &fonts());
        assert_eq!(
            (
                t.font_size,
                t.scrollback_lines,
                t.cursor_style,
                t.cursor_blink,
                t.copy_on_select
            ),
            (17.0, 2500, CursorStyle::Beam, true, true)
        );
    }

    #[test]
    fn bookmark_overrides_beat_settings() {
        let s = AppSettings::default();
        let ov = ovr(serde_json::json!({"font_family": "Fira Code", "font_size": 20.0}));
        let t = term_settings(&s, &ov, &fonts());
        assert_eq!((t.font.family.as_ref(), t.font_size), ("Fira Code", 20.0));
        // Above the app's range but valid in the store: shown at the largest size.
        let big = ovr(serde_json::json!({"font_size": 100.0}));
        assert_eq!(term_settings(&s, &big, &fonts()).font_size, 72.0);
        // Outside what the store accepts: skipped, the global size is used.
        let bad = ovr(serde_json::json!({"font_size": 900.0}));
        assert_eq!(term_settings(&s, &bad, &fonts()).font_size, 14.0);
        // An empty family means "not set", as before.
        let blank = ovr(serde_json::json!({"font_family": " "}));
        assert_eq!(
            term_settings(&s, &blank, &fonts()).font.family.as_ref(),
            "DejaVu Sans Mono"
        );
    }

    #[test]
    fn theme_choice_preview_override_global() {
        let g = AppSettings {
            theme_id: "g".into(),
            ..AppSettings::default()
        };
        let none = Values::default();
        let o = ovr(serde_json::json!({"theme_id": "o"}));
        assert_eq!(theme_id_for(&g, &none, None, true), "g");
        assert_eq!(theme_id_for(&g, &o, None, true), "o");
        assert_eq!(theme_id_for(&g, &o, Some("p"), true), "p");
        assert_eq!(
            theme_id_for(&g, &o, Some("p"), false),
            "o",
            "preview only on the active tab"
        );
        let empty = ovr(serde_json::json!({"theme_id": ""}));
        assert_eq!(theme_id_for(&g, &empty, None, false), "g");
    }

    #[test]
    fn a_missing_theme_falls_back_to_dark() {
        let all = builtin_themes();
        assert_eq!(find_theme(&all, "nope").id, DEFAULT_DARK_ID);
        assert_eq!(find_theme(&all, "builtin:nord").id, "builtin:nord");
    }
}
