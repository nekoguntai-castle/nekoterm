//! Turning stored settings (plus per-bookmark overrides and a theme preview) into what a
//! terminal view needs. Pure functions, so "settings are applied to views" is testable
//! without a window.

use crate::view::{TermSettings, pick_font};
use gpui::Font;
use nekoterm_store::Theme;
use nekoterm_store::profiles::{Profile, Values, resolve};
use nekoterm_store::settings::AppSettings;
use nekoterm_store::theme::DEFAULT_DARK_ID;
use std::sync::Arc;

pub const MIN_FONT_SIZE: f32 = 6.0;
pub const MAX_FONT_SIZE: f32 = 72.0;
pub const DEFAULT_FONT_SIZE: f32 = 14.0;
pub const TERMINAL_GRAPHICS_KEY: &str = "ui.terminal_graphics";
pub const STICKY_PROMPT_KEY: &str = "ui.sticky_prompt";

pub fn terminal_graphics(s: &AppSettings) -> bool {
    s.extra
        .get(TERMINAL_GRAPHICS_KEY)
        .and_then(|v| v.as_bool())
        .unwrap_or(true)
}

pub fn sticky_prompt(s: &AppSettings) -> bool {
    s.extra
        .get(STICKY_PROMPT_KEY)
        .and_then(|v| v.as_bool())
        .unwrap_or(true)
}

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

/// What a tab was opened with besides the global settings: the profile its bookmark names (the
/// id recorded when the tab opened; `None` for a local tab or a bookmark that names none) and the
/// bookmark's own overrides. Resolved values are never kept: every look is worked out again from
/// these, the current settings and the current profiles.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Layers {
    pub overrides: Values,
    pub profile_id: Option<String>,
    /// The bookmark's own colour, which tints the tab (`tab_tint`).
    pub tint: Option<String>,
    /// The bookmark's own environment label, as it was when the tab opened (`tab_mark`). The live
    /// value is read from the sidebar's copy of the tree whenever it has one.
    pub env_label: Option<String>,
    /// The folder the bookmark was in when the tab opened.
    pub group_id: Option<String>,
}

impl Layers {
    pub fn of(b: &nekoterm_store::Bookmark) -> Layers {
        Layers {
            overrides: b.overrides.clone(),
            profile_id: b.profile_id.clone(),
            tint: b.color.clone(),
            env_label: b.env_label().map(str::to_string),
            group_id: b.group_id.clone(),
        }
    }
}

impl Layers {
    /// The bookmark's colour as it is now (the bookmark was edited, or read again). Returns whether
    /// the tab's tint changes.
    pub fn set_tint(&mut self, colour: Option<String>) -> bool {
        let changed = self.tint != colour;
        self.tint = colour;
        changed
    }
}

/// The profile a tab uses: the one it names when that exists, else the default profile when that
/// exists (a dangling id resolves as the default, like the store's `resolve_for`).
pub fn pick_profile<'a>(
    profiles: &'a [Profile],
    tab_profile_id: Option<&str>,
    default_profile_id: Option<&str>,
) -> Option<&'a Profile> {
    let find = |id: &str| profiles.iter().find(|p| p.id == id);
    tab_profile_id
        .and_then(find)
        .or_else(|| default_profile_id.and_then(find))
}

/// Compiled trigger matcher for `s`, cached by raw `ui.triggers` JSON so repeated
/// `term_settings()` calls reuse the same `Arc<TriggerMatcher>` pointer when rules haven't changed.
///
/// The cache is per thread: the app calls this on the UI thread only, and a process-wide single
/// entry let parallel unit tests with other triggers evict it between two calls of one test
/// (`term_settings_reuses_trigger_matcher_arc_when_triggers_unchanged` failed now and then).
pub fn compiled_triggers(s: &AppSettings) -> Arc<nekoterm_store::triggers::TriggerMatcher> {
    type Entry = (
        Option<serde_json::Value>,
        Arc<nekoterm_store::triggers::TriggerMatcher>,
    );
    thread_local! {
        static CACHE: std::cell::RefCell<Option<Entry>> = const { std::cell::RefCell::new(None) };
    }
    let raw = s.extra.get(crate::app::ui_keys::TRIGGERS);
    CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some((key, matcher)) = cache.as_ref()
            && key.as_ref() == raw
        {
            return matcher.clone();
        }
        let rules = nekoterm_store::triggers::load_rules(raw);
        let compiled = Arc::new(nekoterm_store::triggers::TriggerMatcher::compile(&rules));
        *cache = Some((raw.cloned(), compiled.clone()));
        compiled
    })
}

/// Live terminal settings for one tab: the app settings with the tab's profile and the bookmark's
/// overrides on top, layered by the store's resolver.
pub fn term_settings(
    s: &AppSettings,
    profile: Option<&Profile>,
    ov: &Values,
    available: &[String],
) -> TermSettings {
    let r = resolve(s, profile, ov).values;
    let triggers = compiled_triggers(s);
    let ssh_resource_bar =
        crate::app::extra_bool(s, crate::app::ui_keys::SSH_RESOURCE_BAR).unwrap_or(false);
    let font_ligatures = crate::ligatures::enabled(&r);
    let mut font = font_for_setting(&r.font_family, available);
    font.features = crate::ligatures::font_features(font_ligatures);
    TermSettings {
        font,
        font_size: clamp_font_size(r.font_size),
        font_ligatures,
        scrollback_lines: r.scrollback_lines,
        cursor_style: r.cursor_style,
        cursor_blink: r.cursor_blink,
        copy_on_select: r.copy_on_select,
        right_click: crate::term_menu::chosen(s),
        terminal_graphics: terminal_graphics(s),
        sticky_prompt: sticky_prompt(s),
        osc52: crate::osc52::chosen(s),
        notifications: crate::notifications::chosen(s),
        bell: crate::view::bell_chosen(s),
        inband_transfers: crate::inband_ui::enabled(s),
        tmux_cc_mode: crate::tmux_ui::mode(s),
        log: None,
        window_tint: None,
        bg_alpha: 1.0, // the root sets these from the window actually in force (`root/look.rs`)
        bg_image: None,
        min_contrast: 0.0,
        triggers,
        ssh_resource_bar,
    }
}

/// Which theme a tab shows: the preview (active tab only) beats the resolved value (the
/// bookmark's override over the profile over the global setting).
pub fn theme_id_for(
    s: &AppSettings,
    profile: Option<&Profile>,
    ov: &Values,
    preview: Option<&str>,
    is_active: bool,
) -> String {
    if is_active && let Some(p) = preview {
        return p.to_string();
    }
    resolve(s, profile, ov).values.theme_id
}

/// The colours a pane draws for theme `id`: the copy being edited in Settings when it is that
/// theme and the pane is in the active tab (the edits show where a preview would), otherwise
/// `None`, meaning the stored theme.
pub fn edited_colours<'a>(
    edited: Option<&'a Theme>,
    id: &str,
    is_active: bool,
) -> Option<&'a Theme> {
    edited.filter(|t| is_active && t.id == id)
}

/// The theme the window chrome (tab bar, dialogs, sidebar) follows: the saved one. A theme
/// preview shows on the active terminal only (`theme_id_for`), never on the chrome.
pub fn chrome_theme_id(s: &AppSettings) -> String {
    resolve(s, None, &Default::default()).values.theme_id
}

/// The theme a tab shows when it is not the saved one (its bookmark or profile sets its own).
pub fn tab_theme_override(saved: &str, resolved: &str) -> Option<String> {
    (saved != resolved).then(|| resolved.to_string())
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

    #[test]
    fn colours_being_edited_show_only_on_the_active_tab_and_only_for_that_theme() {
        let mut t = builtin_themes().remove(0);
        t.id = "custom:edited".into();
        assert_eq!(edited_colours(Some(&t), "custom:edited", true), Some(&t));
        assert_eq!(edited_colours(Some(&t), "custom:edited", false), None);
        assert_eq!(edited_colours(Some(&t), "custom:other", true), None);
        assert_eq!(edited_colours(None, "custom:edited", true), None);
    }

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
        let t = term_settings(&s, None, &Values::default(), &fonts());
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
        let t = term_settings(&s, None, &ov, &fonts());
        assert_eq!((t.font.family.as_ref(), t.font_size), ("Fira Code", 20.0));
        // Above the app's range but valid in the store: shown at the largest size.
        let big = ovr(serde_json::json!({"font_size": 100.0}));
        assert_eq!(term_settings(&s, None, &big, &fonts()).font_size, 72.0);
        // Outside what the store accepts: skipped, the global size is used.
        let bad = ovr(serde_json::json!({"font_size": 900.0}));
        assert_eq!(term_settings(&s, None, &bad, &fonts()).font_size, 14.0);
        // An empty family means "not set", as before.
        let blank = ovr(serde_json::json!({"font_family": " "}));
        assert_eq!(
            term_settings(&s, None, &blank, &fonts())
                .font
                .family
                .as_ref(),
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
        assert_eq!(theme_id_for(&g, None, &none, None, true), "g");
        assert_eq!(theme_id_for(&g, None, &o, None, true), "o");
        assert_eq!(theme_id_for(&g, None, &o, Some("p"), true), "p");
        assert_eq!(
            theme_id_for(&g, None, &o, Some("p"), false),
            "o",
            "preview only on the active tab"
        );
        let empty = ovr(serde_json::json!({"theme_id": ""}));
        assert_eq!(theme_id_for(&g, None, &empty, None, false), "g");
    }

    #[test]
    fn a_missing_theme_falls_back_to_dark() {
        let all = builtin_themes();
        assert_eq!(find_theme(&all, "nope").id, DEFAULT_DARK_ID);
        assert_eq!(find_theme(&all, "builtin:nord").id, "builtin:nord");
    }

    fn profile(id: &str, values: serde_json::Value) -> Profile {
        Profile {
            id: id.into(),
            name: id.into(),
            sort_order: 0,
            values: values.as_object().cloned().unwrap_or_default(),
            created_at: 0,
            updated_at: 0,
        }
    }

    #[test]
    fn a_tab_uses_its_profile_else_the_default_else_none() {
        let list = vec![
            profile("a", serde_json::json!({})),
            profile("b", serde_json::json!({})),
        ];
        let id = |p: Option<&Profile>| p.map(|p| p.id.clone());
        assert_eq!(
            id(pick_profile(&list, Some("a"), Some("b"))),
            Some("a".into())
        );
        assert_eq!(id(pick_profile(&list, None, Some("b"))), Some("b".into()));
        // A recorded id that names nothing follows the default, as the store does.
        assert_eq!(
            id(pick_profile(&list, Some("gone"), Some("b"))),
            Some("b".into())
        );
        assert_eq!(id(pick_profile(&list, None, None)), None);
        assert_eq!(id(pick_profile(&list, None, Some("gone"))), None);
        assert_eq!(id(pick_profile(&[], Some("a"), Some("a"))), None);
    }

    #[test]
    fn the_profile_sits_between_settings_and_the_bookmark() {
        let s = AppSettings {
            font_size: 14.0,
            theme_id: "g".into(),
            ..AppSettings::default()
        };
        let p = profile(
            "p",
            serde_json::json!({"font_size": 18.0, "theme_id": "p", "cursor_style": "beam"}),
        );
        let none = Values::default();
        let t = term_settings(&s, Some(&p), &none, &fonts());
        assert_eq!((t.font_size, t.cursor_style), (18.0, CursorStyle::Beam));
        assert_eq!(theme_id_for(&s, Some(&p), &none, None, false), "p");
        // The bookmark's own value beats the profile's; the profile still supplies the rest.
        let o = ovr(serde_json::json!({"font_size": 22.0, "theme_id": "o"}));
        let t = term_settings(&s, Some(&p), &o, &fonts());
        assert_eq!((t.font_size, t.cursor_style), (22.0, CursorStyle::Beam));
        assert_eq!(theme_id_for(&s, Some(&p), &o, None, false), "o");
        // The preview still beats everything on the active tab.
        assert_eq!(theme_id_for(&s, Some(&p), &o, Some("x"), true), "x");
        // No profile: the global values.
        assert_eq!(term_settings(&s, None, &none, &fonts()).font_size, 14.0);
        // A profile value that is not valid is skipped.
        let bad = profile("q", serde_json::json!({"font_size": 9999.0}));
        assert_eq!(
            term_settings(&s, Some(&bad), &none, &fonts()).font_size,
            14.0
        );
    }

    #[test]
    fn a_tab_follows_its_bookmarks_colour_when_it_changes() {
        let s = AppSettings::default();
        let mut b = nekoterm_store::Bookmark::ssh("t", "h", "u");
        b.color = Some("#ff0000".into());
        let mut l = Layers::of(&b);
        let tint = |l: &Layers| {
            let r = resolve(&s, None, &l.overrides);
            crate::tab_tint::for_resolved(l.tint.as_deref(), &r.values)
        };
        assert_eq!(tint(&l), crate::tab_tint::parse("#ff0000"));
        // The bookmark is recoloured while its tab is open.
        assert!(l.set_tint(Some("#00ff00".into())));
        assert_eq!(tint(&l), crate::tab_tint::parse("#00ff00"));
        assert!(
            !l.set_tint(Some("#00ff00".into())),
            "same colour: no change"
        );
        // The colour is removed.
        assert!(l.set_tint(None));
        assert_eq!(tint(&l), None);
    }

    #[test]
    fn layers_come_from_the_bookmark() {
        let mut b = nekoterm_store::Bookmark::ssh("t", "h", "u");
        b.profile_id = Some("p".into());
        b.set_override("font_size", Some(serde_json::json!(20.0)));
        let l = Layers::of(&b);
        assert_eq!(l.profile_id.as_deref(), Some("p"));
        assert_eq!(l.overrides.get("font_size"), Some(&serde_json::json!(20.0)));
        assert_eq!(Layers::default().profile_id, None);
    }

    #[test]
    fn a_theme_preview_does_not_restyle_the_window_chrome() {
        let s = AppSettings {
            theme_id: "builtin:neko-dark".into(),
            ..AppSettings::default()
        };
        assert_eq!(
            chrome_theme_id(&s),
            "builtin:neko-dark",
            "the chrome keeps the saved theme while a theme is only previewed"
        );
        // The terminal of the active tab does show the preview.
        assert_eq!(
            theme_id_for(
                &s,
                None,
                &Default::default(),
                Some("builtin:neko-light"),
                true
            ),
            "builtin:neko-light"
        );
    }

    #[test]
    fn a_tab_with_its_own_theme_is_told_apart_from_the_saved_one() {
        assert_eq!(tab_theme_override("a", "a"), None);
        assert_eq!(tab_theme_override("a", "b").as_deref(), Some("b"));
    }

    /// Another thread with other triggers (a parallel test) must not evict this thread's matcher:
    /// with one process-wide entry the reuse test above failed now and then in CI.
    #[test]
    fn another_thread_with_other_triggers_does_not_evict_the_cached_matcher() {
        let with = |pattern: &str| {
            let mut s = AppSettings::default();
            s.extra.insert(
                crate::app::ui_keys::TRIGGERS.into(),
                serde_json::json!([{
                    "id": "t-1",
                    "name": "T",
                    "enabled": true,
                    "pattern": pattern,
                    "is_regex": false,
                    "case_sensitive": true,
                    "notify": true,
                    "bell": false
                }]),
            );
            s
        };
        let a = with("ALPHA");
        let first = compiled_triggers(&a);
        let b = with("BETA");
        std::thread::spawn(move || {
            compiled_triggers(&b);
        })
        .join()
        .unwrap();
        assert!(Arc::ptr_eq(&first, &compiled_triggers(&a)));
    }

    #[test]
    fn term_settings_reuses_trigger_matcher_arc_when_triggers_unchanged() {
        let mut s = AppSettings::default();
        s.extra.insert(
            crate::app::ui_keys::TRIGGERS.into(),
            serde_json::json!([{
                "id": "t-1",
                "name": "Err",
                "enabled": true,
                "pattern": "ERROR",
                "is_regex": false,
                "case_sensitive": true,
                "notify": true,
                "bell": false
            }]),
        );
        let t1 = term_settings(&s, None, &Values::default(), &fonts());
        let t2 = term_settings(&s, None, &Values::default(), &fonts());
        assert!(Arc::ptr_eq(&t1.triggers, &t2.triggers));

        let mut s2 = s.clone();
        s2.extra.remove(crate::app::ui_keys::TRIGGERS);
        let t3 = term_settings(&s2, None, &Values::default(), &fonts());
        assert!(!Arc::ptr_eq(&t1.triggers, &t3.triggers));
        assert!(t3.triggers.is_empty());
    }

    #[test]
    fn font_ligatures_resolve_through_profile_and_disable_features_by_default() {
        let mut g = AppSettings::default();
        let t = term_settings(&g, None, &Values::default(), &fonts());
        assert!(!t.font_ligatures);
        assert_eq!(t.font.features, crate::ligatures::font_features(false));

        let p = profile("lig", serde_json::json!({"ui.font_ligatures": true}));
        let tp = term_settings(&g, Some(&p), &Values::default(), &fonts());
        assert!(tp.font_ligatures);
        assert_eq!(tp.font.features, crate::ligatures::font_features(true));

        g.extra
            .insert(crate::osc52::KEY.into(), serde_json::json!("off"));
        g.extra.insert(
            crate::notifications::KEY.into(),
            serde_json::json!("always"),
        );
        let tg = term_settings(&g, None, &Values::default(), &fonts());
        assert_eq!(tg.osc52, crate::osc52::Osc52Mode::Off);
        assert_eq!(tg.notifications, crate::notifications::NotifyMode::Always);
    }
}
