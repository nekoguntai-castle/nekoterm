//! Keeping the open Settings dialog's copy of the settings in step with the stored ones.
//!
//! The dialog holds a full `AppSettings` copy for drawing. When the stored settings change
//! underneath it (another window, a sync pull, an import) the copy must follow for every key, not
//! for a hand-picked few, except where the user has an edit that is still waiting to be written:
//! that value is theirs until it is saved. The decision is pure and lives here.

use super::Write;
use nekoterm_store::settings::AppSettings;
use nekoterm_store::settings_registry as registry;

/// Settings that have a resync of their own (they keep rows with unsaved state); this one leaves
/// them as they are.
const OWN_RESYNC: &[&str] = &[nekoterm_store::env_label::SETTING_KEY];

/// The dialog's new copy and which registry keys changed in it (for the widgets to follow).
#[derive(Debug)]
pub(super) struct Resynced {
    pub settings: AppSettings,
    pub changed: Vec<&'static str>,
}

/// `current` is the dialog's copy, `fresh` what is stored now, `pending` the edits that are
/// queued and not yet written. The result is `fresh` with the pending edits laid over it (so only
/// the keys with a pending write keep the user's value), and the keys whose value is not what
/// `current` had.
pub(super) fn resync(current: &AppSettings, fresh: &AppSettings, pending: &[Write]) -> Resynced {
    let mut settings = fresh.clone();
    for key in OWN_RESYNC {
        match current.extra.get(*key) {
            Some(v) => settings.extra.insert((*key).to_string(), v.clone()),
            None => settings.extra.remove(*key),
        };
    }
    for w in pending {
        w(&mut settings);
    }
    let changed = registry::differing(current, &settings)
        .into_iter()
        .map(|i| i.key)
        .collect();
    Resynced { settings, changed }
}

/// Which of the keys that changed may have their widgets set now. The widget with the keyboard
/// keeps what the user is typing; its key is held back (second list) and set when focus leaves.
/// (Only the widget is held: the dialog's copy of the settings follows the store, and an edit
/// not written yet is kept through the pending writes.)
pub(super) fn split_held(
    changed: &[&'static str],
    focused: Option<&str>,
) -> (Vec<&'static str>, Vec<&'static str>) {
    let (held, now): (Vec<_>, Vec<_>) = changed.iter().partition(|k| Some(**k) == focused);
    (
        now.into_iter().copied().collect(),
        held.into_iter().copied().collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn w(f: impl Fn(&mut AppSettings) + Send + Sync + 'static) -> Write {
        Arc::new(f)
    }

    #[test]
    fn a_key_changed_elsewhere_is_taken_over() {
        let current = AppSettings::default();
        let mut fresh = AppSettings {
            auto_lock_minutes: 7,
            confirm_on_close: !current.confirm_on_close,
            ..AppSettings::default()
        };
        fresh.session_log.keep = 9;
        let r = resync(&current, &fresh, &[]);
        assert_eq!(r.settings, fresh);
        for k in ["auto_lock_minutes", "confirm_on_close", "session_log.keep"] {
            assert!(r.changed.contains(&k), "{k} in {:?}", r.changed);
        }
    }

    #[test]
    fn only_keys_with_a_pending_write_keep_the_users_value() {
        // Being edited and queued here; the store still has the old value.
        let current = AppSettings {
            font_size: 20.0,
            ..AppSettings::default()
        };
        let fresh = AppSettings {
            font_size: 14.0,
            auto_lock_minutes: 7,  // a sync pull
            scrollback_lines: 123, // another window
            ..AppSettings::default()
        };
        let pending = [w(|s| s.font_size = 20.0)];
        let r = resync(&current, &fresh, &pending);
        assert_eq!(r.settings.font_size, 20.0, "the pending edit stays");
        assert_eq!(r.settings.auto_lock_minutes, 7);
        assert_eq!(r.settings.scrollback_lines, 123);
        assert!(!r.changed.contains(&"font_size"), "{:?}", r.changed);
        assert!(r.changed.contains(&"auto_lock_minutes"));
        assert!(r.changed.contains(&"scrollback_lines"));
    }

    #[test]
    fn the_focused_widget_is_held_back_and_the_rest_follow() {
        let changed = ["font_size", "auto_lock_minutes", "scrollback_lines"];
        let (now, held) = split_held(&changed, Some("auto_lock_minutes"));
        assert_eq!(now, vec!["font_size", "scrollback_lines"]);
        assert_eq!(held, vec!["auto_lock_minutes"]);
        let (now, held) = split_held(&changed, None);
        assert_eq!(now.len(), 3);
        assert!(held.is_empty());
        // A focused widget whose key did not change is not in the way.
        let (now, held) = split_held(&changed, Some("default_shell"));
        assert_eq!(now.len(), 3);
        assert!(held.is_empty());
    }

    #[test]
    fn the_copy_follows_the_store_even_for_the_focused_key() {
        // Only the widget is held; `resync` itself takes the other window's value into the copy.
        let current = AppSettings::default();
        let fresh = AppSettings {
            auto_lock_minutes: 7,
            ..AppSettings::default()
        };
        let r = resync(&current, &fresh, &[]);
        assert_eq!(r.settings.auto_lock_minutes, 7);
        assert!(r.changed.contains(&"auto_lock_minutes"));
    }

    #[test]
    fn nothing_changed_reports_nothing() {
        let s = AppSettings::default();
        assert!(resync(&s, &s, &[]).changed.is_empty());
    }

    #[test]
    fn the_label_list_is_left_to_its_own_resync() {
        let key = nekoterm_store::env_label::SETTING_KEY;
        let mut current = AppSettings::default();
        current
            .extra
            .insert(key.to_string(), serde_json::json!([{"id": "mine"}]));
        let mut fresh = AppSettings::default();
        fresh.extra.insert(key.to_string(), serde_json::json!([]));
        let r = resync(&current, &fresh, &[]);
        assert_eq!(r.settings.extra.get(key), current.extra.get(key));
        assert!(!r.changed.contains(&key));
    }
}
