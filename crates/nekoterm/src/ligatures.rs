//! Font ligatures toggle (`ui.font_ligatures`) and OpenType feature configuration.

use gpui::FontFeatures;
use nekoterm_store::settings::AppSettings;
use std::sync::Arc;

/// Generic settings key for enabling/disabling programming font ligatures.
pub const KEY: &str = "ui.font_ligatures";

/// Whether font ligatures are enabled (absent means `false`).
pub fn enabled(s: &AppSettings) -> bool {
    s.extra.get(KEY).and_then(|v| v.as_bool()).unwrap_or(false)
}

pub fn set_enabled(s: &mut AppSettings, on: bool) {
    if on {
        s.extra.insert(KEY.to_string(), true.into());
    } else {
        s.extra.remove(KEY);
    }
}

/// OpenType features for the terminal font: disables `calt` and `liga` when `enabled == false`,
/// leaves default shaping features active when `enabled == true`.
pub fn font_features(enabled: bool) -> FontFeatures {
    if enabled {
        FontFeatures::default()
    } else {
        FontFeatures(Arc::new(vec![("calt".into(), 0), ("liga".into(), 0)]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ligatures_default_off_and_toggle() {
        let mut s = AppSettings::default();
        assert!(!enabled(&s));
        set_enabled(&mut s, true);
        assert_eq!(s.extra.get(KEY), Some(&json!(true)));
        assert!(enabled(&s));
        set_enabled(&mut s, false);
        assert!(!s.extra.contains_key(KEY));
        assert!(!enabled(&s));
    }

    #[test]
    fn font_features_disable_calt_and_liga_when_off() {
        let off = font_features(false);
        assert_eq!(off.is_calt_enabled(), Some(false));
        assert_eq!(
            off.tag_value_list(),
            &[("calt".to_string(), 0), ("liga".to_string(), 0)]
        );

        let on = font_features(true);
        assert!(on.tag_value_list().is_empty());
        assert_eq!(on.is_calt_enabled(), None);
    }
}
