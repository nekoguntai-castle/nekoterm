//! Typed application settings over a key/value table, with change notification.
//!
//! Every field of [`AppSettings`] is one row (`key` -> JSON value). Missing rows
//! mean "default", so adding a field never needs a migration. Keys the current
//! build does not know are kept in [`AppSettings::extra`] and survive round trips.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::{Error, Result};
use crate::store::Store;
use crate::util::now_ms;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CursorStyle {
    #[default]
    Block,
    Beam,
    Underline,
}

/// Which backend holds saved passwords. `Auto` prefers the OS keychain and
/// falls back to the encrypted vault.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SecretBackendChoice {
    #[default]
    Auto,
    Keychain,
    Vault,
}

/// Which releases the update check may offer. `Follow` (the default) uses release candidates in a
/// release-candidate build and stable releases otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum UpdateChannel {
    #[default]
    Follow,
    Stable,
    Rc,
}

/// Settings that record what is in the OS keychain; never reset, never exported.
pub(crate) const INTERNAL_KEYCHAIN_KEYS: &[&str] = &["keychain_used", "keychain_purge_pending"];

/// May this profile have passwords in the OS keychain? True while the keychain is the resolved
/// backend, and for good once any were seen there (`keychain_used`). The one predicate for "purge
/// the keychain too" and for "is it safe to advise a switch to the vault".
pub fn keychain_seen(s: &AppSettings) -> bool {
    s.keychain_used || s.secret_backend_resolved == Some(crate::secrets::BackendKind::Keychain)
}

/// Idle minutes before the vault locks unless the user chose otherwise (a vault holds passwords).
pub const DEFAULT_AUTO_LOCK_MINUTES: u32 = 15;

/// The longest idle time the application honours (a day). Storage accepts more (an imported file
/// may hold a larger number); [`clamp_auto_lock_minutes`] is the one place that turns what is
/// stored into what is in force. The window's field, the registry's UI range and the lock timer
/// all read these two.
pub const MAX_AUTO_LOCK_MINUTES: u32 = 1440;

/// Idle minutes in force for a stored value: at most [`MAX_AUTO_LOCK_MINUTES`] (0 stays "never").
pub fn clamp_auto_lock_minutes(stored: u32) -> u32 {
    stored.min(MAX_AUTO_LOCK_MINUTES)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    pub font_family: String,
    pub font_size: f32,
    pub theme_id: String,
    pub scrollback_lines: u32,
    pub cursor_style: CursorStyle,
    pub cursor_blink: bool,
    pub copy_on_select: bool,
    pub confirm_on_close: bool,
    /// Look for a newer release at start and then every 24 hours, or every 4 hours on the
    /// release-candidate channel (the app only tells; nothing is downloaded until the user clicks). Machine-local, not portable.
    pub check_updates: bool,
    /// Which releases the check may offer (see [`UpdateChannel`]). Machine-local, not portable.
    pub update_channel: UpdateChannel,
    /// After an update installed from inside the app restarts NekoTerm, reopen the tabs that were
    /// open (as Reconnect tabs; nothing connects by itself). One time, and only after an in-app
    /// update: this is not "restore on start". Machine-local, not portable.
    pub reopen_tabs_after_update: bool,
    /// The version of the NekoTerm that ran last (written at every start). The app compares it
    /// with its own version to decide whether to open the What's new tab by itself.
    /// Machine-local, not portable, no control in Settings.
    pub last_run_version: Option<String>,
    pub default_shell: Option<String>,
    pub default_shell_args: Vec<String>,
    /// action name -> key chord (e.g. `"new_tab": "ctrl-shift-t"`).
    pub keybindings: BTreeMap<String, String>,
    pub secret_backend: SecretBackendChoice,
    /// Minutes of inactivity after which the password vault locks (default 15); 0 = never. Machine-local and
    /// never portable: an imported file must not be able to switch auto-lock off.
    pub auto_lock_minutes: u32,
    /// The concrete backend `Auto` settled on, decided once per machine (see
    /// [`Store::secret_store`]). Machine-local: never exported or imported.
    pub secret_backend_resolved: Option<crate::secrets::BackendKind>,
    /// Passwords of this profile have really been in the OS keychain (a write to it succeeded, or a
    /// check or move found entries there, or the profile left the keychain while secret bindings
    /// existed). Not "the keychain was resolved": `Auto` resolves to it before any password is
    /// saved. A latch: [`Store::update_settings`] keeps it once set, so a switch to the vault never
    /// forgets that old copies may still sit in the keychain. Read it through [`keychain_seen`].
    /// Machine-local: never exported, imported or synced.
    pub keychain_used: bool,
    /// Keys whose keychain copies could not be removed yet (the keychain was not running, not
    /// answering, or the caller must not ask it, as auto-sync): `owner` and `slot` joined by U+001F.
    /// Retried at the next interactive purge. Machine-local, never exported or synced.
    pub keychain_purge_pending: Vec<String>,
    pub history_enabled: bool,
    pub history_max_connections: u32,
    pub history_max_quick_connect: u32,
    /// Reuse a live authenticated SSH transport across split panes, duplicate tabs, and SFTP
    /// views matching identical security and connection parameters. Private tabs never pool.
    #[serde(rename = "ssh.connection_sharing")]
    pub ssh_connection_sharing: bool,
    /// Session logging defaults. Machine-local (a log directory and "log typed input" must not
    /// come from an imported file): not in [`PORTABLE_SETTINGS`].
    pub session_log: crate::stream_model::LogSettings,
    /// The profile local tabs and bookmarks that name none use (`None`: no profile layer). Machine-local:
    /// not in [`PORTABLE_SETTINGS`].
    pub default_profile_id: Option<String>,
    /// Settings written by newer versions (or plugins); preserved verbatim.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for AppSettings {
    fn default() -> Self {
        AppSettings {
            font_family: "monospace".into(),
            font_size: 14.0,
            theme_id: crate::theme::DEFAULT_DARK_ID.into(),
            scrollback_lines: 10_000,
            cursor_style: CursorStyle::Block,
            cursor_blink: false,
            copy_on_select: false,
            confirm_on_close: true,
            check_updates: true,
            update_channel: UpdateChannel::Follow,
            reopen_tabs_after_update: true,
            last_run_version: None,
            default_shell: None,
            default_shell_args: Vec::new(),
            keybindings: BTreeMap::new(),
            secret_backend: SecretBackendChoice::Auto,
            auto_lock_minutes: DEFAULT_AUTO_LOCK_MINUTES,
            secret_backend_resolved: None,
            keychain_used: false,
            keychain_purge_pending: Vec::new(),
            history_enabled: true,
            history_max_connections: 100,
            history_max_quick_connect: 50,
            ssh_connection_sharing: true,
            session_log: Default::default(),
            default_profile_id: None,
            extra: Map::new(),
        }
    }
}

/// The settings an export carries and an import may change: appearance and behaviour the user
/// would want on another machine. **Everything else stays on this machine** (an allow-list, so a
/// setting added later is private until someone decides otherwise): the secret backend choice and
/// its resolution, the default shell and its arguments, auto-lock, every `extra` key (UI state
/// such as sidebar size, keys a newer build wrote), and anything a document invents.
pub const PORTABLE_SETTINGS: &[&str] = &[
    "font_family",
    "font_size",
    "theme_id",
    "scrollback_lines",
    "cursor_style",
    "cursor_blink",
    "copy_on_select",
    "confirm_on_close",
    "keybindings",
    "history_enabled",
    "history_max_connections",
    "history_max_quick_connect",
    "ssh.connection_sharing",
];

/// Settings an export and an import carry although they are not in [`PORTABLE_SETTINGS`] (which
/// is also the JSON settings file's list): generic `ui.*` values whose meaning travels with the
/// bookmarks. Each one is checked by its own module on import (the user's environment labels:
/// `env_label::clean_list`).
///
/// Safety rails (`ui.prod_shield_firewall`, `ui.prod_shield_broadcast_guard`,
/// `ui.prod_shield_sftp_lock`) are intentionally excluded (machine-local, like `ui.paste_confirm`,
/// `ui.osc52`, and `ui.inband_transfers`) so importing an untrusted file can never silently
/// disable Production protections; `ui.prod_shield_custom_rules` only adds extra rules and stays
/// exchangeable with strict registry validation.
pub const EXCHANGE_ONLY_SETTINGS: &[&str] = &[
    crate::env_label::SETTING_KEY,
    crate::toolbar::SETTING_KEY,
    "ui.prod_shield_custom_rules",
];

/// Whether an export carries, and an import may change, this setting.
pub fn is_exchanged(key: &str) -> bool {
    PORTABLE_SETTINGS.contains(&key) || EXCHANGE_ONLY_SETTINGS.contains(&key)
}

impl AppSettings {
    /// Sanity limits for values that arrive from files.
    pub fn validate(&self) -> std::result::Result<(), String> {
        let bad = |what: &str| Err(format!("{what} is out of range"));
        if !(1.0..=200.0).contains(&self.font_size) {
            return bad("font_size");
        }
        if self.scrollback_lines > 10_000_000 {
            return bad("scrollback_lines");
        }
        if self.auto_lock_minutes > 100_000 {
            return bad("auto_lock_minutes");
        }
        if self.history_max_connections > 100_000 || self.history_max_quick_connect > 100_000 {
            return bad("history caps");
        }
        if self.font_family.len() > 512 || self.theme_id.len() > 256 {
            return bad("text length");
        }
        self.session_log.validate()?;
        Ok(())
    }

    pub(crate) fn to_map(&self) -> Result<Map<String, Value>> {
        match serde_json::to_value(self)? {
            Value::Object(m) => Ok(m),
            _ => Ok(Map::new()),
        }
    }

    pub(crate) fn from_map(map: Map<String, Value>) -> AppSettings {
        match serde_json::from_value::<AppSettings>(Value::Object(map.clone())) {
            Ok(s) => s,
            Err(_) => {
                // A row has a value of the wrong shape (hand edit, old build).
                // Keep every row that still parses and fall back to defaults
                // for the rest, instead of refusing to start.
                let mut good = Map::new();
                for (k, v) in map {
                    let mut probe = Map::new();
                    probe.insert(k.clone(), v.clone());
                    if serde_json::from_value::<AppSettings>(Value::Object(probe)).is_ok() {
                        good.insert(k, v);
                    }
                }
                serde_json::from_value(Value::Object(good)).unwrap_or_default()
            }
        }
    }
}

pub(crate) fn settings_map_on(c: &rusqlite::Connection) -> Result<Map<String, Value>> {
    let mut stmt = c.prepare_cached("SELECT key, value FROM settings")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    let mut map = Map::new();
    for row in rows {
        let (k, v) = row?;
        // A row that is not valid JSON is ignored (treated as default).
        if let Ok(v) = serde_json::from_str::<Value>(&v) {
            map.insert(k, v);
        }
    }
    Ok(map)
}

/// Does `settings` hold a row for `key` whose value is not valid JSON (see [`settings_map_on`],
/// which skips it)?
fn row_is_corrupt(c: &rusqlite::Connection, key: &str) -> Result<bool> {
    let mut stmt = c.prepare_cached("SELECT value FROM settings WHERE key = ?1")?;
    let mut rows = stmt.query([key])?;
    match rows.next()? {
        Some(r) => {
            let raw: String = r.get(0)?;
            Ok(serde_json::from_str::<Value>(&raw).is_err())
        }
        None => Ok(false),
    }
}

/// Which keys changed in one settings write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsChange {
    pub keys: Vec<String>,
}

impl SettingsChange {
    pub fn contains(&self, key: &str) -> bool {
        self.keys.iter().any(|k| k == key)
    }
}

/// Token returned by [`Store::subscribe_settings`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubscriptionId(pub(crate) u64);

impl Store {
    /// Whether this profile was used before: any settings row, or any bookmark. A profile made
    /// by the very start asking has neither yet.
    pub fn profile_exists(&self) -> Result<bool> {
        self.with_read_tx(|tx| {
            let exists: i64 = tx
                .prepare_cached(
                    "SELECT EXISTS(SELECT 1 FROM settings) OR EXISTS(SELECT 1 FROM bookmarks)",
                )?
                .query_row([], |r| r.get(0))?;
            Ok(exists != 0)
        })
    }

    pub(crate) fn settings_map(&self) -> Result<Map<String, Value>> {
        self.with_conn(settings_map_on)
    }

    /// Load all settings, defaults filled in.
    pub fn settings(&self) -> Result<AppSettings> {
        Ok(AppSettings::from_map(self.settings_map()?))
    }

    /// Is there a settings row for `key` whose value is not valid JSON? Such a row is skipped by
    /// every read (it reads as the default), which is wrong for a security record: callers that
    /// must not mistake it for "nothing stored" ask here.
    pub fn setting_is_corrupt(&self, key: &str) -> Result<bool> {
        self.with_conn(|c| row_is_corrupt(c, key))
    }

    /// [`Store::update_settings`], but refused with `Error::Invalid` (nothing written) when the
    /// row for `guard_key` is present and unparseable, checked inside the same write transaction.
    pub fn update_settings_guarded(
        &self,
        guard_key: &str,
        f: impl FnOnce(&mut AppSettings),
    ) -> Result<Vec<String>> {
        self.update_settings_impl(Some(guard_key), f)
    }

    /// Modify settings atomically. Only changed keys are written; subscribers
    /// are notified (after the commit, outside the database lock). Returns the
    /// changed keys.
    pub fn update_settings(&self, f: impl FnOnce(&mut AppSettings)) -> Result<Vec<String>> {
        self.update_settings_impl(None, f)
    }

    fn update_settings_impl(
        &self,
        guard_key: Option<&str>,
        f: impl FnOnce(&mut AppSettings),
    ) -> Result<Vec<String>> {
        let mut changed = Vec::new();
        self.with_tx(|tx| {
            if let Some(k) = guard_key {
                if row_is_corrupt(tx, k)? {
                    return Err(Error::Invalid(format!(
                        "the stored value of the setting {k} is damaged; nothing was written"
                    )));
                }
            }
            // Read inside the write transaction so a concurrent writer is never overwritten.
            let mut s = AppSettings::from_map(settings_map_on(tx)?);
            let used_before = s.keychain_used;
            let was_keychain = s.secret_backend_resolved == Some(crate::secrets::BackendKind::Keychain);
            let before = s.to_map()?;
            f(&mut s);
            // The latch: no caller can clear it. Leaving the keychain while secret bindings exist
            // means passwords were saved while it was in use: remember that (a profile from before
            // this setting existed is caught here too).
            let left_with_bindings = !used_before
                && was_keychain
                && s.secret_backend_resolved != Some(crate::secrets::BackendKind::Keychain)
                && tx.query_row("SELECT EXISTS(SELECT 1 FROM secret_bindings)", [], |r| {
                    r.get::<_, bool>(0)
                })?;
            if used_before || left_with_bindings {
                s.keychain_used = true;
            }
            let after = s.to_map()?;
            let now = now_ms();
            let mut upsert = tx.prepare_cached(
                "INSERT INTO settings(key, value, updated_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            )?;
            for (k, v) in &after {
                if before.get(k) != Some(v) {
                    upsert.execute(rusqlite::params![k, serde_json::to_string(v)?, now])?;
                    changed.push(k.clone());
                }
            }
            let mut del = tx.prepare_cached("DELETE FROM settings WHERE key = ?1")?;
            for k in before.keys() {
                if !after.contains_key(k) {
                    del.execute([k])?;
                    changed.push(k.clone());
                }
            }
            Ok(())
        })?;
        if !changed.is_empty() {
            self.notify(&SettingsChange {
                keys: changed.clone(),
            });
            self.notify_event(&crate::store::StoreEvent::Settings(changed.clone()));
        }
        Ok(changed)
    }

    /// Set one key by name (for keys not modelled by [`AppSettings`], or for
    /// generic UI code). Unknown keys land in `extra`.
    pub fn set_setting_raw(&self, key: &str, value: Value) -> Result<()> {
        if !crate::settings_registry::is_typed_row(key) {
            let changed = self.with_tx(|tx| {
                let existing: Option<String> = crate::theme::optional(
                    tx.prepare_cached("SELECT value FROM settings WHERE key = ?1")?
                        .query_row([key], |r| r.get(0)),
                )?;
                let same = existing
                    .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                    .is_some_and(|old| old == value);
                if same {
                    return Ok(false);
                }
                tx.prepare_cached(
                    "INSERT INTO settings(key, value, updated_at) VALUES (?1, ?2, ?3)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                )?
                .execute(rusqlite::params![key, serde_json::to_string(&value)?, now_ms()])?;
                Ok(true)
            })?;
            if changed {
                self.notify(&SettingsChange {
                    keys: vec![key.to_string()],
                });
                self.notify_event(&crate::store::StoreEvent::Settings(vec![key.to_string()]));
            }
            return Ok(());
        }
        self.update_settings(|s| {
            let mut m = s.to_map().unwrap_or_default();
            m.insert(key.to_string(), value.clone());
            *s = AppSettings::from_map(m);
        })?;
        Ok(())
    }

    /// Reset one key to its default (removes the row).
    pub fn reset_setting(&self, key: &str) -> Result<()> {
        // Records of what is still in the OS keychain are not preferences: a reset would forget it.
        if INTERNAL_KEYCHAIN_KEYS.contains(&key) {
            return Ok(());
        }
        let existed = self.with_tx(|tx| {
            Ok(tx
                .prepare_cached("DELETE FROM settings WHERE key = ?1")?
                .execute([key])?
                > 0)
        })?;
        if existed {
            self.notify(&SettingsChange {
                keys: vec![key.to_string()],
            });
            self.notify_event(&crate::store::StoreEvent::Settings(vec![key.to_string()]));
        }
        Ok(())
    }

    /// Register a callback invoked after every settings change, on the thread
    /// that made the change. Keep it short; do not call back into settings
    /// writes from inside it.
    pub fn subscribe_settings(
        &self,
        cb: impl Fn(&SettingsChange) + Send + Sync + 'static,
    ) -> SubscriptionId {
        let mut next = self
            .inner
            .next_listener
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let id = *next;
        *next += 1;
        self.inner
            .listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((id, std::sync::Arc::new(cb)));
        SubscriptionId(id)
    }

    pub fn unsubscribe_settings(&self, id: SubscriptionId) {
        self.inner
            .listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(i, _)| *i != id.0);
    }

    pub(crate) fn notify(&self, change: &SettingsChange) {
        // Snapshot the listeners so a callback may (un)subscribe without deadlock.
        let snapshot: Vec<_> = self
            .inner
            .listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(_, l)| l.clone())
            .collect();
        for l in snapshot {
            l(change);
        }
    }
}

fn peek_extra_value_in_dir(dir: &std::path::Path, key: &str) -> Option<Value> {
    let path = dir.join(crate::store::DB_FILE_NAME);
    if !path.is_file() {
        return None;
    }
    let flags =
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = rusqlite::Connection::open_with_flags(&path, flags).ok()?;
    let _ = conn.busy_timeout(std::time::Duration::from_millis(250));
    let raw: std::result::Result<String, _> =
        conn.query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| {
            r.get(0)
        });
    raw.ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
}

/// Read a boolean setting stored under `key` from `<dir>/nekoterm.db` without creating
/// directories, migrating the schema, or taking a write lock. Returns `default` if the database
/// does not exist yet, the key is absent, or reading fails.
pub fn peek_extra_bool_in_dir(dir: &std::path::Path, key: &str, default: bool) -> bool {
    peek_extra_value_in_dir(dir, key)
        .and_then(|v| v.as_bool())
        .unwrap_or(default)
}

/// Read a boolean setting stored under `key` from the default profile directory (respecting
/// `NEKOTERM_DATA_DIR`), falling back to `default` when not yet created or unreadable.
pub fn peek_extra_bool(key: &str, default: bool) -> bool {
    crate::store::default_data_dir()
        .ok()
        .map_or(default, |d| peek_extra_bool_in_dir(&d, key, default))
}

/// Read a string setting stored under `key` from `<dir>/nekoterm.db` without creating
/// directories, migrating the schema, or taking a write lock. Returns `None` if the database
/// does not exist yet, the key is absent, non-string, or reading fails.
pub fn peek_extra_str_in_dir(dir: &std::path::Path, key: &str) -> Option<String> {
    peek_extra_value_in_dir(dir, key).and_then(|v| v.as_str().map(str::to_string))
}

/// Read a string setting stored under `key` from the default profile directory (respecting
/// `NEKOTERM_DATA_DIR`), falling back to `None` when not yet created or unreadable.
pub fn peek_extra_str(key: &str) -> Option<String> {
    crate::store::default_data_dir()
        .ok()
        .and_then(|d| peek_extra_str_in_dir(&d, key))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    fn corrupt_row(store: &Store, key: &str) {
        store
            .with_conn(|c| {
                c.execute(
                    "INSERT INTO settings(key, value, updated_at) VALUES (?1, 'not json{', 0)",
                    [key],
                )?;
                Ok(())
            })
            .expect("insert");
    }

    /// A row that is not valid JSON reads as "default" everywhere; the check for a security
    /// record must still see it.
    #[test]
    fn a_corrupt_row_is_reported_and_a_good_or_missing_one_is_not() {
        let store = Store::open_in_memory().expect("store");
        assert!(!store.setting_is_corrupt("ui.some_key").expect("read"));
        store
            .set_setting_raw("ui.some_key", serde_json::json!(["a"]))
            .expect("set");
        assert!(!store.setting_is_corrupt("ui.some_key").expect("read"));
        corrupt_row(&store, "ui.other_key");
        assert!(store.setting_is_corrupt("ui.other_key").expect("read"));
        assert!(!store.setting_is_corrupt("ui.some_key").expect("read"));
    }

    #[test]
    fn a_guarded_update_refuses_over_a_corrupt_guard_row_and_only_then() {
        let store = Store::open_in_memory().expect("store");
        corrupt_row(&store, "ui.guarded");
        let before: i64 = store
            .with_conn(|c| Ok(c.query_row("SELECT COUNT(*) FROM settings", [], |r| r.get(0))?))
            .expect("count");
        let res = store.update_settings_guarded("ui.guarded", |s| {
            s.extra
                .insert("ui.guarded".into(), serde_json::json!(["x"]));
        });
        assert!(res.is_err(), "the corrupt row must not be overwritten");
        let raw: String = store
            .with_conn(|c| {
                Ok(c.query_row(
                    "SELECT value FROM settings WHERE key = 'ui.guarded'",
                    [],
                    |r| r.get(0),
                )?)
            })
            .expect("raw");
        assert_eq!(raw, "not json{");
        let after: i64 = store
            .with_conn(|c| Ok(c.query_row("SELECT COUNT(*) FROM settings", [], |r| r.get(0))?))
            .expect("count");
        assert_eq!(before, after);
        // Another key's corrupt row does not block a guarded update.
        let ok = store.update_settings_guarded("ui.fine", |s| {
            s.extra.insert("ui.fine".into(), serde_json::json!(["y"]));
        });
        assert!(ok.is_ok(), "the guard is about its own key only");
    }

    #[test]
    fn auto_lock_has_one_clamp() {
        assert_eq!(clamp_auto_lock_minutes(0), 0, "0 stays never");
        assert_eq!(clamp_auto_lock_minutes(15), 15);
        assert_eq!(
            clamp_auto_lock_minutes(MAX_AUTO_LOCK_MINUTES),
            MAX_AUTO_LOCK_MINUTES
        );
        assert_eq!(clamp_auto_lock_minutes(100_000), MAX_AUTO_LOCK_MINUTES);
        assert_eq!(clamp_auto_lock_minutes(u32::MAX), MAX_AUTO_LOCK_MINUTES);
        // The registry's range for the window's field is the same number.
        let r = crate::settings_registry::find("auto_lock_minutes")
            .and_then(|i| i.ui_range)
            .expect("range");
        assert_eq!(r, (0.0, f64::from(MAX_AUTO_LOCK_MINUTES)));
    }

    #[test]
    fn defaults_when_empty() {
        let s = Store::open_in_memory().unwrap();
        assert_eq!(s.settings().unwrap(), AppSettings::default());
    }

    #[test]
    fn update_persists_and_reports_changes() {
        let dir = tempfile::tempdir().unwrap();
        {
            let s = Store::open_in_dir(dir.path()).unwrap();
            let changed = s
                .update_settings(|c| {
                    c.font_size = 18.5;
                    c.cursor_style = CursorStyle::Beam;
                    c.keybindings.insert("new_tab".into(), "ctrl-t".into());
                })
                .unwrap();
            assert_eq!(changed.len(), 3);
            assert!(changed.contains(&"font_size".to_string()));
            // No-op update changes nothing.
            assert!(s.update_settings(|_| {}).unwrap().is_empty());
        }
        let s = Store::open_in_dir(dir.path()).unwrap();
        let c = s.settings().unwrap();
        assert_eq!(c.font_size, 18.5);
        assert_eq!(c.cursor_style, CursorStyle::Beam);
        assert_eq!(c.keybindings["new_tab"], "ctrl-t");
        assert_eq!(c.scrollback_lines, 10_000);
    }

    #[test]
    fn subscribers_are_notified_and_can_unsubscribe() {
        let s = Store::open_in_memory().unwrap();
        let seen = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
        let seen2 = seen.clone();
        let id = s.subscribe_settings(move |c| seen2.lock().unwrap().push(c.keys.clone()));
        s.update_settings(|c| c.copy_on_select = true).unwrap();
        s.update_settings(|c| c.copy_on_select = true).unwrap(); // no change
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            &[vec!["copy_on_select".to_string()]]
        );
        s.unsubscribe_settings(id);
        s.update_settings(|c| c.copy_on_select = false).unwrap();
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[test]
    fn notification_from_other_thread_and_callback_may_read() {
        let s = Store::open_in_memory().unwrap();
        let n = Arc::new(AtomicUsize::new(0));
        let n2 = n.clone();
        let s2 = s.clone();
        s.subscribe_settings(move |_| {
            // Reading inside the callback must not deadlock.
            let _ = s2.settings().unwrap();
            n2.fetch_add(1, Ordering::SeqCst);
        });
        let s3 = s.clone();
        std::thread::spawn(move || s3.update_settings(|c| c.font_size = 20.0).unwrap())
            .join()
            .unwrap();
        assert_eq!(n.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn unknown_keys_survive() {
        let s = Store::open_in_memory().unwrap();
        s.set_setting_raw("future_flag", serde_json::json!({"a": [1, 2]}))
            .unwrap();
        s.update_settings(|c| c.font_size = 9.0).unwrap();
        let c = s.settings().unwrap();
        assert_eq!(c.extra["future_flag"], serde_json::json!({"a": [1, 2]}));
        s.set_setting_raw("font_size", serde_json::json!(11.0))
            .unwrap();
        assert_eq!(s.settings().unwrap().font_size, 11.0);
    }

    #[test]
    fn corrupt_row_falls_back_to_default_for_that_key_only() {
        let s = Store::open_in_memory().unwrap();
        s.update_settings(|c| c.scrollback_lines = 777).unwrap();
        s.with_conn(|c| {
            c.execute(
                "INSERT OR REPLACE INTO settings VALUES ('font_size', '\"huge\"', 0)",
                [],
            )?;
            c.execute(
                "INSERT OR REPLACE INTO settings VALUES ('cursor_blink', 'not json', 0)",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        let c = s.settings().unwrap();
        assert_eq!(c.scrollback_lines, 777);
        assert_eq!(c.font_size, 14.0);
        assert!(!c.cursor_blink);
    }

    #[test]
    fn reset_restores_default() {
        let s = Store::open_in_memory().unwrap();
        s.update_settings(|c| c.scrollback_lines = 5).unwrap();
        s.reset_setting("scrollback_lines").unwrap();
        assert_eq!(s.settings().unwrap().scrollback_lines, 10_000);
    }

    #[test]
    fn portable_keys_are_real_settings_and_exclude_machine_ones() {
        let defaults = AppSettings::default().to_map().unwrap();
        for k in PORTABLE_SETTINGS {
            assert!(defaults.contains_key(*k), "{k} is not a setting");
        }
        for k in [
            "secret_backend",
            "secret_backend_resolved",
            "default_shell",
            "default_shell_args",
            "auto_lock_minutes",
        ] {
            assert!(
                !PORTABLE_SETTINGS.contains(&k),
                "{k} must stay on this machine"
            );
        }
    }

    #[test]
    fn auto_lock_is_typed_and_persists() {
        let d = tempfile::tempdir().unwrap();
        {
            let s = Store::open_in_dir(d.path()).unwrap();
            assert_eq!(
                s.settings().unwrap().auto_lock_minutes,
                DEFAULT_AUTO_LOCK_MINUTES
            );
            s.update_settings(|c| c.auto_lock_minutes = 15).unwrap();
        }
        let s = Store::open_in_dir(d.path()).unwrap();
        assert_eq!(s.settings().unwrap().auto_lock_minutes, 15);
        s.update_settings(|c| c.auto_lock_minutes = 0).unwrap();
        assert_eq!(
            s.settings().unwrap().auto_lock_minutes,
            0,
            "never is still a choice"
        );
        assert!(!s
            .settings()
            .unwrap()
            .extra
            .contains_key("auto_lock_minutes"));
    }
}

#[cfg(test)]
mod profile_tests {
    use super::*;

    #[test]
    fn a_new_profile_does_not_exist_yet_and_a_used_one_does() {
        let s = Store::open_in_memory().unwrap();
        assert!(!s.profile_exists().unwrap(), "fresh store");
        assert_eq!(s.settings().unwrap().last_run_version, None);
        s.update_settings(|c| c.last_run_version = Some("0.1.0-rc.3".into()))
            .unwrap();
        assert!(s.profile_exists().unwrap(), "a settings row");
        assert_eq!(
            s.settings().unwrap().last_run_version.as_deref(),
            Some("0.1.0-rc.3")
        );
    }

    #[test]
    fn a_bookmark_alone_makes_the_profile_exist() {
        let s = Store::open_in_memory().unwrap();
        let b: crate::model::Bookmark = serde_json::from_value(serde_json::json!({
            "id": "x1", "title": "t",
            "session": {"type": "ssh", "host": "h"}
        }))
        .unwrap();
        s.create_bookmark(b).unwrap();
        assert!(s.profile_exists().unwrap());
    }

    #[test]
    fn the_last_run_version_stays_on_this_machine() {
        assert!(!PORTABLE_SETTINGS.contains(&"last_run_version"));
    }

    #[test]
    fn set_setting_raw_fast_path_notifies_only_on_change_and_keeps_typed_validation() {
        let s = Store::open_in_memory().unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Vec<String>>::new()));
        let seen2 = seen.clone();
        s.subscribe_settings(move |c| seen2.lock().unwrap().push(c.keys.clone()));

        s.set_setting_raw("ui.sidebar_width", serde_json::json!(280.0))
            .unwrap();
        // Setting the exact same value should not emit a change notification.
        s.set_setting_raw("ui.sidebar_width", serde_json::json!(280.0))
            .unwrap();
        // Changing the value emits one notification.
        s.set_setting_raw("ui.sidebar_width", serde_json::json!(300.0))
            .unwrap();
        // Setting a corrupt raw row gets overwritten cleanly.
        s.with_conn(|c| {
            c.execute(
                "INSERT OR REPLACE INTO settings VALUES ('ui.corrupt', 'not-json', 0)",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        s.set_setting_raw("ui.corrupt", serde_json::json!(true))
            .unwrap();
        // Typed row still goes through typed deserialisation / fallback.
        s.set_setting_raw("font_size", serde_json::json!("bad"))
            .unwrap();
        assert_eq!(s.settings().unwrap().font_size, 14.0);
        assert_eq!(
            s.settings().unwrap().extra.get("ui.sidebar_width"),
            Some(&serde_json::json!(300.0))
        );
        assert_eq!(
            s.settings().unwrap().extra.get("ui.corrupt"),
            Some(&serde_json::json!(true))
        );
        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                vec!["ui.sidebar_width".to_string()],
                vec!["ui.sidebar_width".to_string()],
                vec!["ui.corrupt".to_string()],
            ]
        );
    }

    #[test]
    fn peek_extra_bool_reads_existing_db_and_falls_back_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing-sub");
        assert!(peek_extra_bool_in_dir(&missing, "ui.custom_titlebar", true));
        assert!(!missing.exists(), "peek must not create directories");

        {
            let s = Store::open_in_dir(dir.path()).unwrap();
            assert!(peek_extra_bool_in_dir(
                dir.path(),
                "ui.custom_titlebar",
                true
            ));
            s.set_setting_raw("ui.custom_titlebar", serde_json::json!(false))
                .unwrap();
        }
        assert!(!peek_extra_bool_in_dir(
            dir.path(),
            "ui.custom_titlebar",
            true
        ));

        {
            let s = Store::open_in_dir(dir.path()).unwrap();
            s.set_setting_raw("ui.custom_titlebar", serde_json::json!("not-a-bool"))
                .unwrap();
        }
        assert!(peek_extra_bool_in_dir(
            dir.path(),
            "ui.custom_titlebar",
            true
        ));

        {
            let s = Store::open_in_dir(dir.path()).unwrap();
            s.reset_setting("ui.custom_titlebar").unwrap();
        }
        assert!(peek_extra_bool_in_dir(
            dir.path(),
            "ui.custom_titlebar",
            true
        ));
    }

    #[test]
    fn peek_extra_str_reads_existing_db_and_falls_back_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing-sub");
        assert_eq!(
            peek_extra_str_in_dir(&missing, "ui.main_window_bounds"),
            None
        );
        assert!(!missing.exists(), "peek must not create directories");

        {
            let s = Store::open_in_dir(dir.path()).unwrap();
            assert_eq!(
                peek_extra_str_in_dir(dir.path(), "ui.main_window_bounds"),
                None
            );
            s.set_setting_raw("ui.main_window_bounds", serde_json::json!("10,20,1000,640"))
                .unwrap();
        }
        assert_eq!(
            peek_extra_str_in_dir(dir.path(), "ui.main_window_bounds").as_deref(),
            Some("10,20,1000,640")
        );

        {
            let s = Store::open_in_dir(dir.path()).unwrap();
            s.set_setting_raw("ui.main_window_bounds", serde_json::json!(12345))
                .unwrap();
        }
        assert_eq!(
            peek_extra_str_in_dir(dir.path(), "ui.main_window_bounds"),
            None
        );
    }

    #[test]
    fn ssh_connection_sharing_defaults_true_and_round_trips() {
        let s = Store::open_in_memory().unwrap();
        assert!(s.settings().unwrap().ssh_connection_sharing);
        let changed = s
            .update_settings(|c| c.ssh_connection_sharing = false)
            .unwrap();
        assert_eq!(changed, vec!["ssh.connection_sharing".to_string()]);
        assert!(!s.settings().unwrap().ssh_connection_sharing);
        assert!(PORTABLE_SETTINGS.contains(&"ssh.connection_sharing"));
    }
}
