//! Shared application plumbing: the store handle, globals every view reads, the
//! request type views send to the root, and the helper that runs blocking work
//! (SQLite, Argon2, the OS keychain) off the UI thread.
//!
//! Rule: **nothing in the UI thread calls the store.** Views call [`bg`] / [`bg_in`] with
//! the blocking work and a completion that runs back on the UI thread.
#![allow(clippy::type_complexity)]

use crate::actions::Keymap;
use crate::ui::toast::ToastLevel;
use gpui::{AppContext, Context, Global, Window};
use nekoterm_store::secrets::SecretStore;
use nekoterm_store::settings::AppSettings;
use nekoterm_store::{Store, Theme};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// The one app-level store handle plus the lazily resolved secret backend.
/// Cheap to clone; stored as a gpui global once the store is open.
#[derive(Clone)]
pub struct Services {
    store: Store,
    secret: Arc<Mutex<Option<CachedSecretStore>>>,
    /// Goes up whenever the cached handle is forgotten, so a resolution that was running while it
    /// was forgotten is not stored.
    secret_generation: Arc<AtomicU64>,
    /// Keys the fingerprints of confirmed keyboard shortcuts (`binding_trust`).
    trust_key: Arc<crate::binding_trust::TrustKey>,
}

impl Global for Services {}

/// The resolved secret backend and the keychain breaker's epoch it was resolved under.
struct CachedSecretStore {
    handle: Arc<dyn SecretStore>,
    breaker_epoch: u64,
}

impl Services {
    pub fn new(store: Store) -> Services {
        // Unit tests never reach the OS keychain: the default `Auto` choice would probe it (and
        // can prompt, unlock or hang), so a store still on `Auto` is put on the vault here. A
        // backend the test chose itself before calling this (`Keychain` with its own probe, or
        // `Vault`) is left alone; a test about `Auto` must resolve it before calling `new`.
        #[cfg(test)]
        if store
            .settings()
            .is_ok_and(|s| s.secret_backend == nekoterm_store::settings::SecretBackendChoice::Auto)
        {
            let _ = store.update_settings(|s| {
                s.secret_backend = nekoterm_store::settings::SecretBackendChoice::Vault
            });
        }
        Services {
            store,
            secret: Arc::new(Mutex::new(None)),
            secret_generation: Arc::new(AtomicU64::new(0)),
            trust_key: Arc::new(crate::binding_trust::TrustKey::ephemeral()),
        }
    }

    /// Use `key` for the shortcut fingerprints (the machine-local key of the data directory).
    pub fn with_trust_key(mut self, key: Arc<crate::binding_trust::TrustKey>) -> Services {
        self.trust_key = key;
        self
    }

    /// The key that fingerprints resolved connections for confirmed shortcuts.
    pub fn trust_key(&self) -> &crate::binding_trust::TrustKey {
        &self.trust_key
    }

    /// The store. Every call on it is blocking: use it inside [`bg`] only.
    pub fn store(&self) -> &Store {
        &self.store
    }

    /// The secret backend, resolved on first use (this probes the OS keychain, so call it
    /// from a background closure). A `BackendChanged` error from the returned handle means
    /// the setting moved on: call [`Services::forget_secret_store`] and ask again.
    pub fn secret_store(&self) -> nekoterm_store::Result<Arc<dyn SecretStore>> {
        // The keychain breaker closing (a retry, or a call that answered after all) makes the
        // cached handle stale: the manager and the writes must see the same keychain.
        let epoch = nekoterm_store::keychain::breaker_epoch();
        {
            let g = self.secret.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(c) = g.as_ref()
                && c.breaker_epoch == epoch
            {
                return Ok(c.handle.clone());
            }
        }
        // Resolve WITHOUT holding the lock: the probe can wait minutes for an unlock dialog, and
        // everything else that wants the handle (or forgets it) must not queue behind it.
        let generation = self.secret_generation.load(Ordering::SeqCst);
        let s = self.store.secret_store()?;
        let mut g = self.secret.lock().unwrap_or_else(|e| e.into_inner());
        if self.secret_generation.load(Ordering::SeqCst) == generation {
            *g = Some(CachedSecretStore {
                handle: s.clone(),
                breaker_epoch: epoch,
            });
        }
        Ok(s)
    }

    pub fn forget_secret_store(&self) {
        self.secret_generation.fetch_add(1, Ordering::SeqCst);
        *self.secret.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// Marker global: the in-memory temporary profile is in use (nothing is saved; the secret
/// backend is forced to the in-memory vault so nothing reaches the OS keychain).
pub struct TemporaryProfile;
impl Global for TemporaryProfile {}

pub fn is_temporary(cx: &gpui::App) -> bool {
    cx.try_global::<TemporaryProfile>().is_some()
}

/// The area terminals get (window minus tab bar and sidebar), kept up to date by the root so
/// a tab can estimate its grid before its first paint.
pub struct ContentArea(pub gpui::Size<gpui::Pixels>);
impl Global for ContentArea {}

/// Current settings (a snapshot; replaced by the root whenever the store reports a change).
pub struct SettingsGlobal(pub Arc<AppSettings>);
impl Global for SettingsGlobal {}

/// Built-in and user themes.
pub struct ThemesGlobal(pub Arc<Vec<Theme>>);
impl Global for ThemesGlobal {}

pub struct KeymapGlobal(pub Keymap);
impl Global for KeymapGlobal {}

pub fn settings(cx: &gpui::App) -> Arc<AppSettings> {
    cx.try_global::<SettingsGlobal>()
        .map(|g| g.0.clone())
        .unwrap_or_default()
}

pub fn themes(cx: &gpui::App) -> Arc<Vec<Theme>> {
    cx.try_global::<ThemesGlobal>()
        .map(|g| g.0.clone())
        .unwrap_or_else(|| Arc::new(nekoterm_store::theme::builtin_themes()))
}

/// The named profiles, in their order (a snapshot; the root replaces it after every profile
/// event and every settings change). Dialogs read it instead of keeping a list of their own.
pub struct ProfilesGlobal(pub Arc<Vec<nekoterm_store::profiles::Profile>>);
impl Global for ProfilesGlobal {}

pub fn profiles(cx: &gpui::App) -> Arc<Vec<nekoterm_store::profiles::Profile>> {
    cx.try_global::<ProfilesGlobal>()
        .map(|g| g.0.clone())
        .unwrap_or_default()
}

pub fn services(cx: &gpui::App) -> Option<Services> {
    cx.try_global::<Services>().cloned()
}

/// Settings keys the store has no typed field for live in `extra`. These are ours.
pub mod ui_keys {
    pub const SIDEBAR_WIDTH: &str = "ui.sidebar_width";
    pub const SIDEBAR_VISIBLE: &str = "ui.sidebar_visible";
    pub const EXPANDED_GROUPS: &str = "ui.expanded_groups";
}

pub fn extra_f64(s: &AppSettings, key: &str) -> Option<f64> {
    s.extra.get(key).and_then(|v| v.as_f64())
}

pub fn extra_bool(s: &AppSettings, key: &str) -> Option<bool> {
    s.extra.get(key).and_then(|v| v.as_bool())
}

pub fn extra_strings(s: &AppSettings, key: &str) -> Vec<String> {
    s.extra
        .get(key)
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

// ---------------------------------------------------------------- requests

/// What a bookmark editor opens on.
#[derive(Clone, Debug)]
pub enum EditTarget {
    New {
        group_id: Option<String>,
        prefill: Option<Box<nekoterm_store::Bookmark>>,
    },
    Existing(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsSection {
    General,
    Terminal,
    Logging,
    Themes,
    Keybindings,
    Secrets,
    QuickCommands,
    Profiles,
}

#[derive(Clone)]
pub struct ConfirmSpec {
    pub title: String,
    pub message: String,
    pub confirm_label: String,
    pub danger: bool,
    /// The dialog opened without a direct user action on it (a shortcut run, a reconnect of a
    /// changed bookmark): Tab does not move focus for the first [`crate::confirm::UNATTENDED_TAB_GRACE`],
    /// so a command being typed underneath cannot walk to the button.
    pub unattended: bool,
    /// The dialog was raised by external input (a link): its Connect and alt buttons answer only
    /// after [`crate::confirm::QUIET_PERIOD`] with no key press (every key restarts it), by key
    /// or by mouse; Cancel and Escape work at once. See [`crate::confirm::QuietGate`].
    pub quiet_period: bool,
    /// A second choice besides Cancel and the confirm button (a link's "use bookmark ..."). It is
    /// never the default: focus starts on Cancel on a dangerous dialog.
    pub alt: Option<ConfirmAlt>,
    /// What will run, one item per line (already neutralised, see `binding_trust::quote`); the
    /// dialog scrolls when they do not fit, nothing is dropped. Empty for a plain question.
    pub details: Vec<crate::binding_trust::DetailLine>,
    /// Run when the user confirms.
    pub then: Rc<dyn Fn(&mut Window, &mut gpui::App)>,
}

/// The second choice of a [`ConfirmSpec`].
#[derive(Clone)]
pub struct ConfirmAlt {
    pub label: String,
    pub then: Rc<dyn Fn(&mut Window, &mut gpui::App)>,
}

/// The question before the first trusted X11 forward to a host (`x11_dialog`).
#[derive(Clone)]
pub struct X11TrustSpec {
    pub ask: crate::x11::AskRequest,
    /// Run when the user allows trusted forwarding for the host key (remembers it).
    pub allow: Rc<dyn Fn(&mut Window, &mut gpui::App)>,
}

#[derive(Clone)]
pub struct PromptSpec {
    pub title: String,
    pub label: String,
    pub initial: String,
    pub confirm_label: String,
    /// Run with the entered text when the user confirms (never with an empty string).
    pub then: Rc<dyn Fn(String, &mut Window, &mut gpui::App)>,
}

#[derive(Clone)]
pub enum DialogKind {
    Editor(EditTarget),
    Settings(SettingsSection),
    SecretsManager,
    ImportExport,
    /// Ask for the vault master password (or create one when the vault is new).
    Unlock {
        reason: String,
    },
    Confirm(ConfirmSpec),
    /// Trusted X11 forwarding for a host key: cancel / restricted this time / allow.
    X11Trust(X11TrustSpec),
    Prompt(PromptSpec),
    /// The lines that turn on shell integration, with a Copy button.
    ShellSetup,
    /// The redacted problem report with a Copy button.
    ReportProblem,
    /// Any other dialog entity (it must emit `AppRequest` and provide its focus handle).
    Custom {
        view: gpui::AnyView,
        focus: gpui::FocusHandle,
    },
}

/// Everything a view can ask of the root. Views are `EventEmitter<AppRequest>`.
#[derive(Clone)]
pub enum AppRequest {
    /// The emitting dialog is done (confirmed or cancelled).
    CloseDialog,
    /// A type-erased dialog (`DialogKind::Custom`) is done: closes exactly that dialog, not whatever
    /// is on top by now (an Unlock dialog may have been queued over it meanwhile).
    CloseDialogOf(gpui::EntityId),
    Open(DialogKind),
    /// Open a bookmark: in a new tab or in the active one when it is an ended/failed tab.
    Connect {
        bookmark_id: String,
        new_tab: bool,
    },
    /// Open the file browser (SFTP) for an SSH bookmark.
    OpenFiles {
        bookmark_id: String,
    },
    Toast(ToastLevel, String),
    /// Settings: forget a host that was allowed trusted X11 forwarding (by host key fingerprint).
    /// The root applies it to its own copy of the list at once and writes the store.
    RevokeX11Host(String),
    /// Bookmarks, groups, themes or history changed: reload what shows them.
    BookmarksChanged,
    ThemesChanged,
    /// Show this theme on the active terminal without saving (None: back to the saved one).
    ThemePreview(Option<String>),
    Run(crate::actions::Action),
    /// The vault was unlocked (or created): retry what needed it.
    VaultUnlocked,
    /// The vault was locked from a dialog: drop every decrypted secret held elsewhere.
    VaultLocked,
    /// Save the quick-connect text as a bookmark.
    SaveQuickAsBookmark(String),
    /// Connect to quick-connect text now (a Recent entry): not private, recorded as usual.
    ConnectQuick(String),
}

// -------------------------------------------------------------- background

/// Run blocking `work` on the background executor, then `done` on the UI thread with the
/// result. If the view was dropped meanwhile, `done` is skipped.
pub fn bg<V: 'static, T: Send + 'static>(
    cx: &mut Context<V>,
    work: impl FnOnce() -> T + Send + 'static,
    done: impl FnOnce(&mut V, T, &mut Context<V>) + 'static,
) {
    cx.spawn(async move |this, cx| {
        let r = cx.background_spawn(async move { work() }).await;
        let _ = this.update(cx, |v, cx| done(v, r, cx));
    })
    .detach();
}

/// Like [`bg`], with the window available to `done`.
pub fn bg_in<V: 'static, T: Send + 'static>(
    window: &mut Window,
    cx: &mut Context<V>,
    work: impl FnOnce() -> T + Send + 'static,
    done: impl FnOnce(&mut V, T, &mut Window, &mut Context<V>) + 'static,
) {
    cx.spawn_in(window, async move |this, cx| {
        let r = cx.background_spawn(async move { work() }).await;
        let _ = this.update_in(cx, |v, window, cx| done(v, r, window, cx));
    })
    .detach();
}

/// Run blocking `work` with the store (a no-op returning `None` when the store is not
/// open, which only happens on the error screen).
pub fn with_store<V: 'static, T: Send + 'static>(
    cx: &mut Context<V>,
    work: impl FnOnce(&Services) -> T + Send + 'static,
    done: impl FnOnce(&mut V, Option<T>, &mut Context<V>) + 'static,
) {
    let svc = services(cx);
    bg(
        cx,
        move || svc.map(|s| work(&s)),
        move |v, r, cx| done(v, r, cx),
    );
}

/// The text for a keychain that does not answer, with the way out that fits: advice to choose the
/// built-in vault only when nothing is stored in the keychain yet (switching otherwise splits the
/// passwords between the two; "cannot tell" counts as "may be stored").
pub fn describe_keychain_silent(svc: &Services) -> String {
    let base = describe_store_error(&nekoterm_store::Error::KeychainNotAnswering);
    if svc.store().secrets_may_be_in_keychain() {
        base
    } else {
        format!(
            "{base} Nothing is saved in the system keychain yet, so you can also choose the built-in vault in Settings, Secrets."
        )
    }
}

/// [`describe_store_error`] that knows the profile, so a silent keychain gets the fitting advice.
pub fn describe_store_error_for(svc: &Services, e: &nekoterm_store::Error) -> String {
    match e {
        nekoterm_store::Error::KeychainNotAnswering => describe_keychain_silent(svc),
        other => describe_store_error(other),
    }
}

/// User-facing text for a store error, with what to do about it.
pub fn describe_store_error(e: &nekoterm_store::Error) -> String {
    use nekoterm_store::Error as E;
    match e {
        E::VaultLocked => "The password vault is locked. Unlock it with your master password and try again.".into(),
        E::VaultChanged => "The vault was changed by another NekoTerm window or process (password change or reset). Unlock it again with the current master password.".into(),
        E::BackendChanged => "The password storage setting changed while this was running. Try the action again.".into(),
        E::WrongPassword => "Wrong master password. Check it and try again.".into(),
        E::VaultNotInitialised => "No master password has been created yet. Create one first.".into(),
        E::VaultAlreadyInitialised => "A master password already exists. Unlock the vault instead.".into(),
        E::Tampered => "The saved data failed its integrity check; it was damaged or modified. Restore a backup or reset the vault (saved passwords are lost).".into(),
        E::KeychainNotAnswering => "The system keychain did not answer, so saved passwords are not used and you will be asked for them. Open Settings, Secrets, \"Open saved passwords...\" and press Try again; if the keychain was restarted, restart NekoTerm as well.".into(),
        E::KeychainCancelled => "Waiting for the system keychain was cancelled, ran out of time or its unlock dialog was closed, so saved passwords were not used. Nothing was changed.".into(),
        E::KeychainStillWaiting => "The system keychain is still waiting for its unlock dialog. Finish or close that dialog (it may be behind other windows), then press Try again. Nothing was changed.".into(),
        E::KeychainNotRunning => "The system keychain is not running, so saved passwords are not used and you will be asked for them. Start it (log in to your desktop's keyring), then open Settings, Secrets, \"Open saved passwords...\" and press Try again.".into(),
        E::ImportRestoreFailed { .. } => e.to_string(),
        E::KeychainUnavailable(m) => format!("The system keychain is not available ({m}). Choose the encrypted vault in Settings, Secrets."),
        E::SchemaTooNew { found, supported } => format!("The data file is from a newer NekoTerm (format {found}, this version understands up to {supported}). Update NekoTerm; nothing was changed."),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_vault_error_has_an_explanation_with_a_next_step() {
        use nekoterm_store::Error as E;
        for e in [
            E::VaultLocked,
            E::VaultChanged,
            E::BackendChanged,
            E::WrongPassword,
            E::VaultNotInitialised,
            E::Tampered,
        ] {
            let t = describe_store_error(&e);
            assert!(t.len() > 30, "{t}");
        }
        assert!(describe_store_error(&E::VaultChanged).contains("Unlock it again"));
        assert!(
            describe_store_error(&E::SchemaTooNew {
                found: 9,
                supported: 4
            })
            .contains("nothing was changed")
        );
    }

    #[test]
    fn a_silent_keychain_advises_the_vault_only_when_nothing_is_in_the_keychain() {
        // Nothing resolved: nothing can be in the keychain, so switching is safe advice.
        let fresh = Services::new(Store::open_in_memory().unwrap());
        let text = describe_keychain_silent(&fresh);
        assert!(text.contains("built-in vault"), "{text}");
        assert!(
            text.contains("Open saved passwords..."),
            "the real button label: {text}"
        );
        assert!(!text.contains("Settings, Secrets, Manage"), "{text}");
        // Passwords may already live in the keychain: switching would split them, so no advice.
        let store = Store::open_in_memory().unwrap();
        store
            .update_settings(|s| {
                s.secret_backend_resolved = Some(nekoterm_store::secrets::BackendKind::Keychain)
            })
            .unwrap();
        let used = Services::new(store);
        let text = describe_keychain_silent(&used);
        assert!(!text.contains("built-in vault"), "{text}");
        assert!(text.contains("restart NekoTerm"), "{text}");
        // A cancelled wait is not a silent keychain and says so.
        let t = describe_store_error(&nekoterm_store::Error::KeychainCancelled);
        assert!(t.contains("cancelled"), "{t}");
    }

    #[test]
    fn services_new_keeps_a_backend_the_test_chose_and_defaults_the_rest_to_the_vault() {
        use nekoterm_store::settings::SecretBackendChoice;
        let chose = Store::open_in_memory().unwrap();
        chose
            .update_settings(|s| s.secret_backend = SecretBackendChoice::Keychain)
            .unwrap();
        let svc = Services::new(chose);
        assert_eq!(
            svc.store().settings().unwrap().secret_backend,
            SecretBackendChoice::Keychain,
            "a backend set before Services::new is not overwritten"
        );
        let plain = Services::new(Store::open_in_memory().unwrap());
        assert_eq!(
            plain.store().settings().unwrap().secret_backend,
            SecretBackendChoice::Vault
        );
    }

    /// Every `"ui.<name>"` string literal in this crate's sources must be a registry entry, and
    /// every `ui.*` registry entry must still be used: a new generic key added anywhere fails
    /// here until it is registered.
    #[test]
    fn every_generic_settings_key_in_use_is_in_the_registry() {
        use nekoterm_store::settings_registry as reg;
        fn walk(dir: &std::path::Path, found: &mut std::collections::BTreeSet<String>) {
            let needle = ["\"", reg::EXTRA_PREFIX].concat();
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, found);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    let text = std::fs::read_to_string(&path).unwrap();
                    let mut rest = text.as_str();
                    while let Some(i) = rest.find(&needle) {
                        rest = &rest[i + 1..];
                        let lit: String = rest
                            .chars()
                            .take_while(|c| {
                                c.is_ascii_lowercase()
                                    || c.is_ascii_digit()
                                    || matches!(c, '_' | '.')
                            })
                            .collect();
                        if rest[lit.len()..].starts_with('"') {
                            found.insert(lit);
                        }
                    }
                }
            }
        }
        let mut found = std::collections::BTreeSet::new();
        walk(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut found,
        );
        for key in &found {
            assert!(
                reg::find(key).is_some(),
                "{key} is used as a settings key but has no registry entry"
            );
        }
        for s in reg::all().iter().filter(|s| reg::is_extra_key(s.row)) {
            assert!(found.contains(s.key), "{} is registered but unused", s.key);
        }
        // The named constants are among them.
        for key in [
            ui_keys::SIDEBAR_WIDTH,
            ui_keys::SIDEBAR_VISIBLE,
            ui_keys::EXPANDED_GROUPS,
            crate::backdrop_setting::KEY,
            crate::term_menu::KEY,
            crate::binding_trust::SETTING_KEY,
            crate::x11::SETTING_KEY,
        ] {
            assert!(found.contains(key), "{key}");
        }
    }

    /// The registry's UI ranges are the limits the window and the runtime really use.
    #[test]
    fn registry_ui_ranges_match_the_code() {
        use nekoterm_store::settings_registry::find;
        let r = |k: &str| find(k).unwrap().ui_range.unwrap();
        assert_eq!(
            r("font_size"),
            (
                f64::from(crate::appearance::MIN_FONT_SIZE),
                f64::from(crate::appearance::MAX_FONT_SIZE)
            )
        );
        // These two limits are literals in the code (no constant to read), so pin the text.
        assert_eq!(r("auto_lock_minutes"), (0.0, 1440.0));
        assert!(include_str!("settings_ui.rs").contains("0.0, 1440.0, 1.0"));
        assert!(include_str!("root.rs").contains("auto_lock_minutes.min(1440)"));
        assert_eq!(r("scrollback_lines"), (0.0, 1_000_000.0));
        assert!(include_str!("settings_ui.rs").contains("1_000_000.0,"));
        assert!(include_str!("terminal.rs").contains("scrollback_lines.min(1_000_000)"));
    }

    #[test]
    fn extra_helpers_read_typed_values() {
        let mut s = AppSettings::default();
        s.extra
            .insert("ui.sidebar_width".into(), serde_json::json!(280.0));
        s.extra
            .insert("ui.sidebar_visible".into(), serde_json::json!(false));
        s.extra.insert(
            "ui.expanded_groups".into(),
            serde_json::json!(["a", "b", 3]),
        );
        assert_eq!(extra_f64(&s, ui_keys::SIDEBAR_WIDTH), Some(280.0));
        assert_eq!(extra_bool(&s, ui_keys::SIDEBAR_VISIBLE), Some(false));
        assert_eq!(extra_strings(&s, ui_keys::EXPANDED_GROUPS), vec!["a", "b"]);
        assert_eq!(extra_f64(&s, "missing"), None);
    }
}

/// `cargo test -p nekoterm seed_demo_data -- --ignored` with `NEKOTERM_DATA_DIR` set fills
/// that directory with 5,000 bookmarks in 200 groups (25 each) for the performance and
/// end-to-end runs. Refuses to touch a directory that already has a database.
#[cfg(test)]
mod seed {
    use nekoterm_store::{Bookmark, Store};

    /// `NEKOTERM_SEED_JSON='{"cursor_blink":true,"ui.sidebar_visible":false}'` writes those
    /// settings into the database in `NEKOTERM_DATA_DIR` (creating it): for the performance runs.
    #[test]
    #[ignore = "writes settings to $NEKOTERM_DATA_DIR"]
    fn seed_settings_json() {
        let dir = std::env::var_os("NEKOTERM_DATA_DIR")
            .map(std::path::PathBuf::from)
            .expect("set NEKOTERM_DATA_DIR");
        let json = std::env::var("NEKOTERM_SEED_JSON").expect("set NEKOTERM_SEED_JSON");
        let map: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(&json).expect("json object");
        let store = Store::open_in_dir(&dir).expect("open");
        for (k, v) in map {
            store.set_setting_raw(&k, v).expect("set");
        }
    }

    /// `NEKOTERM_SEED_PORT=<port> NEKOTERM_SEED_PASSWORD=<pw> NEKOTERM_DATA_DIR=<dir> cargo test -p nekoterm
    /// seed_vault_bookmarks -- --ignored` for `scripts/e2e-secrets.sh`: the encrypted vault with master
    /// password `correct horse battery staple`, bookmarks "Alpha" and "Bravo" (the SSH fixture, saved
    /// password in the vault) and "Typed" (no saved password).
    #[test]
    #[ignore = "writes a vault and bookmarks to $NEKOTERM_DATA_DIR"]
    fn seed_vault_bookmarks() {
        let dir = std::env::var_os("NEKOTERM_DATA_DIR")
            .map(std::path::PathBuf::from)
            .expect("set NEKOTERM_DATA_DIR");
        let port: u16 = std::env::var("NEKOTERM_SEED_PORT")
            .expect("port")
            .parse()
            .expect("port number");
        let password = std::env::var("NEKOTERM_SEED_PASSWORD").expect("password");
        let store = Store::open_in_dir(&dir).expect("open");
        store
            .update_settings(|s| {
                s.secret_backend = nekoterm_store::settings::SecretBackendChoice::Vault
            })
            .expect("backend");
        store
            .vault()
            .init("correct horse battery staple")
            .expect("init vault");
        for (title, saved) in [("Alpha", true), ("Bravo", true), ("Typed", false)] {
            let mut b = Bookmark::ssh(title, "127.0.0.1", "tester");
            if let nekoterm_store::Session::Ssh(s) = &mut b.session {
                s.port = port;
                s.auth_order = vec![nekoterm_store::model::AuthMethod::Password];
            }
            let b = store.create_bookmark(b).expect("bookmark");
            if saved {
                store
                    .save_secret(
                        &store.vault(),
                        &nekoterm_store::SecretKey::password(&b.id),
                        &nekoterm_store::SecretString::new(password.clone()),
                        None,
                    )
                    .expect("save password");
            }
        }
        // Optional: "Forward" with a startup port forward on a port the caller keeps busy, so the
        // connection succeeds and the forward fails (the tab shows the failed-forward notice).
        if let Some(fwd) = std::env::var("NEKOTERM_SEED_FWD_PORT")
            .ok()
            .and_then(|p| p.parse::<u16>().ok())
        {
            let mut b = Bookmark::ssh("Forward", "127.0.0.1", "tester");
            if let nekoterm_store::Session::Ssh(s) = &mut b.session {
                s.port = port;
                s.auth_order = vec![nekoterm_store::model::AuthMethod::Password];
                s.forwards.push(nekoterm_store::model::PortForward::Local {
                    name: "busy".into(),
                    bind_host: Some("127.0.0.1".into()),
                    bind_port: fwd,
                    dest_host: "127.0.0.1".into(),
                    dest_port: 22,
                });
            }
            let b = store.create_bookmark(b).expect("forward bookmark");
            store
                .save_secret(
                    &store.vault(),
                    &nekoterm_store::SecretKey::password(&b.id),
                    &nekoterm_store::SecretString::new(password.clone()),
                    None,
                )
                .expect("save password");
        }
        // Optional: "Aliased" is a bookmark whose host is an ssh_config alias (`NEKOTERM_SEED_ALIAS`, defined in
        // the file `NEKOTERM_SSH_CONFIG` names), with no user and the default port: everything else comes from
        // the config. Its saved password is bound to the destination the config resolves it to.
        if let Ok(alias) = std::env::var("NEKOTERM_SEED_ALIAS") {
            nekoterm_store::secrets::set_destination_resolver(Some(std::sync::Arc::new(
                crate::connect::resolved_destination,
            )));
            let mut b = Bookmark::ssh("Aliased", alias, "");
            if let nekoterm_store::Session::Ssh(s) = &mut b.session {
                s.auth_order = vec![nekoterm_store::model::AuthMethod::Password];
            }
            let b = store.create_bookmark(b).expect("alias bookmark");
            store
                .save_secret(
                    &store.vault(),
                    &nekoterm_store::SecretKey::password(&b.id),
                    &nekoterm_store::SecretString::new(password.clone()),
                    None,
                )
                .expect("save password");
        }
        // Optional (`scripts/e2e-x11.sh`): "Xoff" (off), "Xrestricted" and "Xtrusted" forward X11 in that mode,
        // saved password like Alpha's.
        if std::env::var_os("NEKOTERM_SEED_X11").is_some() {
            for (title, mode) in [
                ("Xoff", nekoterm_store::model::X11Mode::Off),
                ("Xrestricted", nekoterm_store::model::X11Mode::Restricted),
                ("Xtrusted", nekoterm_store::model::X11Mode::Trusted),
            ] {
                let mut b = Bookmark::ssh(title, "127.0.0.1", "tester");
                if let nekoterm_store::Session::Ssh(s) = &mut b.session {
                    s.port = port;
                    s.auth_order = vec![nekoterm_store::model::AuthMethod::Password];
                    s.x11 = mode;
                }
                let b = store.create_bookmark(b).expect("x11 bookmark");
                store
                    .save_secret(
                        &store.vault(),
                        &nekoterm_store::SecretKey::password(&b.id),
                        &nekoterm_store::SecretString::new(password.clone()),
                        None,
                    )
                    .expect("save password");
            }
        }
        // Optional: "Legacy" has a password that was saved before bindings carried a digest (written
        // straight into the vault, no binding row at all): it must not be used until entered again.
        if std::env::var_os("NEKOTERM_SEED_LEGACY").is_some() {
            let mut b = Bookmark::ssh("Legacy", "127.0.0.1", "tester");
            if let nekoterm_store::Session::Ssh(s) = &mut b.session {
                s.port = port;
                s.auth_order = vec![nekoterm_store::model::AuthMethod::Password];
            }
            let b = store.create_bookmark(b).expect("legacy bookmark");
            use nekoterm_store::SecretStore;
            store
                .vault()
                .set(
                    &nekoterm_store::SecretKey::password(&b.id),
                    &nekoterm_store::SecretString::new(password.clone()),
                )
                .expect("raw password");
        }
        store.vault().lock();
    }

    /// `NEKOTERM_DATA_DIR=<dir> NEKOTERM_SEED_NEWMASTER=<pw> cargo test -p nekoterm rekey_vault -- --ignored`: another
    /// process changes the master password of the vault (`correct horse battery staple` -> the new one) while an app
    /// has it open, which that app finds out the next time it uses the key.
    #[test]
    #[ignore = "re-keys the vault in $NEKOTERM_DATA_DIR"]
    fn rekey_vault() {
        let dir = std::env::var_os("NEKOTERM_DATA_DIR")
            .map(std::path::PathBuf::from)
            .expect("set NEKOTERM_DATA_DIR");
        let new = std::env::var("NEKOTERM_SEED_NEWMASTER").expect("new master password");
        let store = Store::open_in_dir(&dir).expect("open");
        store
            .vault()
            .change_master_password("correct horse battery staple", &new)
            .expect("re-key");
    }

    /// `NEKOTERM_IMPORT_FILE=<file> NEKOTERM_DATA_DIR=<dir> cargo test -p nekoterm seed_import_file --
    /// --ignored` for `scripts/e2e-bindings.sh`: imports the export file into that directory through
    /// the store's own import (settings included, Overwrite), as the import dialog does after its
    /// confirmations.
    #[test]
    #[ignore = "imports $NEKOTERM_IMPORT_FILE into $NEKOTERM_DATA_DIR"]
    fn seed_import_file() {
        use nekoterm_store::exchange::{ImportOptions, MergeStrategy};
        let dir = std::env::var_os("NEKOTERM_DATA_DIR")
            .map(std::path::PathBuf::from)
            .expect("set NEKOTERM_DATA_DIR");
        let file = std::env::var_os("NEKOTERM_IMPORT_FILE")
            .map(std::path::PathBuf::from)
            .expect("set NEKOTERM_IMPORT_FILE");
        let store = Store::open_in_dir(&dir).expect("open");
        let json = std::fs::read_to_string(file).expect("read");
        let report = store
            .import_json(
                &json,
                &ImportOptions {
                    strategy: MergeStrategy::Overwrite,
                    include_settings: true,
                    ..Default::default()
                },
            )
            .expect("import");
        assert!(
            report.bookmarks.created + report.quick_commands.created >= 1,
            "{report:?}"
        );
    }

    /// `NEKOTERM_IMPORT_FILE=<file> NEKOTERM_DATA_DIR=<dir> NEKOTERM_SEED_PASSWORD=<pw> cargo test -p nekoterm
    /// seed_encrypted_export -- --ignored`: an export file (passphrase `export-passphrase`) with a saved
    /// password inside, for the import dialog's passphrase field.
    #[test]
    #[ignore = "writes a database to $NEKOTERM_DATA_DIR and a file to $NEKOTERM_IMPORT_FILE"]
    fn seed_encrypted_export() {
        use nekoterm_store::exchange::ExportOptions;
        let dir = std::env::var_os("NEKOTERM_DATA_DIR")
            .map(std::path::PathBuf::from)
            .expect("set NEKOTERM_DATA_DIR");
        let file = std::env::var_os("NEKOTERM_IMPORT_FILE")
            .map(std::path::PathBuf::from)
            .expect("set NEKOTERM_IMPORT_FILE");
        let password = std::env::var("NEKOTERM_SEED_PASSWORD").expect("password");
        let store = Store::open_in_dir(&dir).expect("open");
        store
            .update_settings(|s| {
                s.secret_backend = nekoterm_store::settings::SecretBackendChoice::Vault
            })
            .expect("backend");
        let v = store
            .vault()
            .with_params(nekoterm_store::crypto::KdfParams::weak_for_tests());
        v.init("correct horse battery staple").expect("init vault");
        let b = store
            .create_bookmark(Bookmark::ssh("Exported", "export.example.com", "ops"))
            .expect("bookmark");
        store
            .save_secret(
                &v,
                &nekoterm_store::SecretKey::password(&b.id),
                &nekoterm_store::SecretString::new(password),
                None,
            )
            .expect("save");
        let doc = store
            .export(&ExportOptions {
                secrets: Some((&v, "export-passphrase")),
                kdf: nekoterm_store::crypto::KdfParams::weak_for_tests(),
            })
            .expect("export");
        std::fs::write(&file, serde_json::to_string_pretty(&doc).expect("json")).expect("write");
        v.lock();
    }

    /// `NEKOTERM_IMPORT_FILE=<file> NEKOTERM_DATA_DIR=<dir> cargo test -p nekoterm seed_import_demo -- --ignored`:
    /// a database with three bookmarks and an export file that, imported with Overwrite, moves two of
    /// them to other hosts and adds a startup command (for the import dialog's confirmation screen).
    #[test]
    #[ignore = "writes a database to $NEKOTERM_DATA_DIR and a file to $NEKOTERM_IMPORT_FILE"]
    fn seed_import_demo() {
        use nekoterm_store::exchange::ExportOptions;
        let dir = std::env::var_os("NEKOTERM_DATA_DIR")
            .map(std::path::PathBuf::from)
            .expect("set NEKOTERM_DATA_DIR");
        let file = std::env::var_os("NEKOTERM_IMPORT_FILE")
            .map(std::path::PathBuf::from)
            .expect("set NEKOTERM_IMPORT_FILE");
        let store = Store::open_in_dir(&dir).expect("open");
        for (t, h) in [
            ("Web", "web.example.com"),
            ("Database", "db.example.com"),
            ("Build", "ci.example.com"),
        ] {
            store
                .create_bookmark(Bookmark::ssh(t, h, "ops"))
                .expect("bookmark");
        }
        let mut doc = store
            .export(&ExportOptions {
                secrets: None,
                kdf: nekoterm_store::crypto::KdfParams::weak_for_tests(),
            })
            .expect("export");
        for b in &mut doc.bookmarks {
            let moves = b.title != "Build";
            if let (true, nekoterm_store::Session::Ssh(s)) = (moves, &mut b.session) {
                s.host = format!("moved-{}", s.host);
            }
        }
        doc.bookmarks.push(Bookmark::new(
            "Maintenance shell",
            nekoterm_store::Session::Local(nekoterm_store::model::LocalSession {
                startup_input: Some("sudo -i".into()),
                ..Default::default()
            }),
        ));
        std::fs::write(&file, serde_json::to_string_pretty(&doc).expect("json")).expect("write");
    }

    #[test]
    #[ignore = "writes a demo database to $NEKOTERM_DATA_DIR"]
    fn seed_demo_data() {
        let dir = std::env::var_os("NEKOTERM_DATA_DIR")
            .map(std::path::PathBuf::from)
            .expect("set NEKOTERM_DATA_DIR");
        assert!(
            !dir.join(nekoterm_store::store::DB_FILE_NAME).exists(),
            "refusing to seed an existing database"
        );
        let store = Store::open_in_dir(&dir).expect("open");
        let mut items = Vec::new();
        for g in 0..200 {
            let group = store
                .create_group(&format!("Group {g:03}"), None)
                .expect("group");
            for n in 0..25 {
                let mut b = Bookmark::ssh(
                    format!("host-{g:03}-{n:02}"),
                    format!("h{g}-{n}.example.com"),
                    "ops",
                );
                b.group_id = Some(group.id.clone());
                if n % 7 == 0 {
                    b.color = Some("#e06c75".into());
                }
                items.push(b);
            }
        }
        store.bulk_create(items).expect("bulk");
        assert_eq!(store.count_bookmarks().expect("count"), 5000);
    }
}
