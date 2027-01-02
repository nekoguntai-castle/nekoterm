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
    /// Durable per-profile SFTP resume key (`profile_meta['sftp_resume_key']`), `None` for
    /// temporary/ephemeral profiles.
    sftp_resume_key: Option<[u8; 16]>,
    /// Shared pool of live SSH connections for multiplexing split panes and SFTP views.
    ssh_pool: Arc<nekoterm_core::ssh::SshConnectionPool>,
    /// How connections reach external password managers.
    ext_lookup: Arc<dyn crate::ext_connect::ExtLookup>,
    /// Who may ask which password manager now.
    ext_turns: crate::ext_turns::Turns,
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
            sftp_resume_key: None,
            ssh_pool: Arc::new(nekoterm_core::ssh::SshConnectionPool::new()),
            ext_lookup: Arc::new(crate::ext_connect::BridgeLookup),
            ext_turns: Default::default(),
        }
    }

    pub fn ext_lookup(&self) -> &dyn crate::ext_connect::ExtLookup {
        self.ext_lookup.as_ref()
    }

    pub fn ext_turns(&self) -> &crate::ext_turns::Turns {
        &self.ext_turns
    }

    /// Put a fake password manager in place of the real ones.
    #[cfg(test)]
    pub fn with_ext_lookup(mut self, f: Arc<dyn crate::ext_connect::ExtLookup>) -> Services {
        self.ext_lookup = f;
        self
    }

    /// Use `key` for the shortcut fingerprints (the machine-local key of the data directory).
    pub fn with_trust_key(mut self, key: Arc<crate::binding_trust::TrustKey>) -> Services {
        self.trust_key = key;
        self
    }

    /// Attach the durable per-profile SFTP resume key loaded off-thread at startup.
    pub fn with_sftp_resume_key(mut self, key: Option<[u8; 16]>) -> Services {
        self.sftp_resume_key = key;
        self
    }

    /// Durable per-profile SFTP resume key (`None` in temporary profiles or before load).
    pub fn sftp_resume_key(&self) -> Option<[u8; 16]> {
        self.sftp_resume_key
    }

    /// Shared SSH connection pool across windows/tabs in this profile.
    pub fn ssh_pool(&self) -> &Arc<nekoterm_core::ssh::SshConnectionPool> {
        &self.ssh_pool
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
        self.secret_store_with_probe(&nekoterm_store::keychain::Keychain::probe)
    }

    fn secret_store_with_probe(
        &self,
        probe: &dyn Fn() -> nekoterm_store::Result<()>,
    ) -> nekoterm_store::Result<Arc<dyn SecretStore>> {
        // The keychain breaker closing (a retry, or a call that answered after all) makes the
        // cached handle stale: the manager and the writes must see the same keychain.
        let epoch = nekoterm_store::keychain::breaker_epoch();
        let cached = {
            let g = self.secret.lock().unwrap_or_else(|e| e.into_inner());
            g.as_ref()
                .filter(|c| c.breaker_epoch == epoch)
                .map(|c| c.handle.clone())
        };
        if let Some(handle) = cached {
            // A storage switch in Settings makes the cached handle stale. Callers that branch on
            // `kind()` (the connect flows, the Saved passwords window) would otherwise act on the
            // old storage until a restart. Checked outside the cache lock: it reads the database.
            if self.store.secret_handle_current(handle.kind()) {
                return Ok(handle);
            }
            self.forget_secret_store();
        }
        // Resolve WITHOUT holding the lock: the probe can wait minutes for an unlock dialog, and
        // everything else that wants the handle (or forgets it) must not queue behind it.
        let generation = self.secret_generation.load(Ordering::SeqCst);
        let s = self.store.secret_store_with_probe(probe)?;
        // Never cache a transient fallback handle while `Auto` is unresolved: a keychain that
        // starts or recovers later in this process must be picked up on the next call.
        let transient =
            self.store.auto_choice_waiting_for_keychain() || self.store.is_transient_vault();
        if !transient {
            let mut g = self.secret.lock().unwrap_or_else(|e| e.into_inner());
            if self.secret_generation.load(Ordering::SeqCst) == generation {
                *g = Some(CachedSecretStore {
                    handle: s.clone(),
                    breaker_epoch: epoch,
                });
            }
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

/// Bumped whenever the root drops a theme preview on its own (tab change or close), so the
/// Settings dialog can drop the theme it shows as chosen.
pub struct PreviewDropped;
impl Global for PreviewDropped {}

/// The theme name the active tab uses instead of the saved one (a bookmark or profile sets its
/// own), or `None`. Set by the root; Settings says so beside Apply.
pub struct TabThemeOverride(pub Option<String>);
impl Global for TabThemeOverride {}

/// Built-in and user themes.
pub struct ThemesGlobal(pub Arc<Vec<Theme>>);
impl Global for ThemesGlobal {}

pub struct KeymapGlobal(pub Keymap);
impl Global for KeymapGlobal {}

/// Weak handle to the root's `ToastHost` so detached async operations (e.g. `copy_public_key`
/// finishing after `KeygenDialog` is closed) can still surface completion or error toasts.
pub struct ToastHostGlobal(pub gpui::WeakEntity<crate::ui::toast::ToastHost>);
impl Global for ToastHostGlobal {}

pub fn push_toast(cx: &mut gpui::App, level: ToastLevel, text: impl Into<String>) {
    let text = crate::ui::display::message_text(&text.into());
    if let Some(host) = cx
        .try_global::<ToastHostGlobal>()
        .and_then(|g| g.0.upgrade())
    {
        host.update(cx, |t, cx| {
            t.push(level, text, cx);
        });
    }
}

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

/// Installed font family names, enumerated once per run and shared across Root, Settings, and PasteDialog.
pub struct FontsGlobal(pub Arc<Vec<String>>);
impl Global for FontsGlobal {}

pub fn all_fonts(cx: &mut gpui::App) -> Arc<Vec<String>> {
    if let Some(g) = cx.try_global::<FontsGlobal>() {
        return g.0.clone();
    }
    #[cfg(test)]
    let list = {
        static TEST_FONTS: std::sync::OnceLock<Arc<Vec<String>>> = std::sync::OnceLock::new();
        TEST_FONTS
            .get_or_init(|| Arc::new(cx.text_system().all_font_names()))
            .clone()
    };
    #[cfg(not(test))]
    let list = Arc::new(cx.text_system().all_font_names());
    cx.set_global(FontsGlobal(list.clone()));
    list
}

pub fn services(cx: &gpui::App) -> Option<Services> {
    cx.try_global::<Services>().cloned()
}

/// Settings keys the store has no typed field for live in `extra`. These are ours.
pub mod ui_keys {
    pub const SIDEBAR_WIDTH: &str = "ui.sidebar_width";
    pub const SIDEBAR_VISIBLE: &str = "ui.sidebar_visible";
    pub const EXPANDED_GROUPS: &str = "ui.expanded_groups";
    #[cfg_attr(not(test), allow(dead_code))]
    pub const TOOLBAR: &str = "ui.toolbar";
    pub const TRIGGERS: &str = "ui.triggers";
    pub const SSH_RESOURCE_BAR: &str = "ui.ssh_resource_bar";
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
    /// Theme (with the theme list), font and cursor.
    Appearance,
    /// Window opacity and effect, background picture, contrast, dimming.
    Background,
    /// How the terminal behaves.
    Terminal,
    /// Shell integration and the local shell.
    Shell,
    /// Tabs, title bar, status bar, toolbar, closing, start-up, language.
    Window,
    /// SSH defaults, reconnecting, history, environment labels.
    Connections,
    Keybindings,
    QuickCommands,
    Profiles,
    Logging,
    /// Saved passwords, keys, known hosts, trusted hosts ("Security" in the window).
    Secrets,
    /// Updates and settings sync.
    Updates,
    /// AI assistant and MCP servers.
    Ai,
}

#[derive(Clone)]
pub struct ConfirmSpec {
    pub title: String,
    pub message: String,
    pub confirm_label: String,
    /// The text of the button that leaves things as they were; `None` is "Cancel". A question
    /// about leaving a form says what staying means ("Keep editing").
    pub cancel_label: Option<&'static str>,
    pub danger: bool,
    /// The dialog asks about something the user has just asked for (close a tab, reconnect, send
    /// their own text): focus starts on the confirm button and Enter confirms, as on an everyday
    /// dialog, while a dangerous one keeps its grace period (keys typed before it could be seen
    /// are ignored) and its colour. False: a dangerous dialog starts on Cancel.
    pub starts_on_confirm: bool,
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
    /// Optional confirmation phrase the user must type before the Confirm button enables (used by
    /// SFTP Prod-Lock for destructive remote deletes).
    pub require_phrase: Option<ConfirmPhrase>,
    /// Run when the user confirms.
    pub then: Rc<dyn Fn(&mut Window, &mut gpui::App)>,
}

/// What a question runs when the user confirms.
pub type ConfirmThen = Rc<dyn Fn(&mut Window, &mut gpui::App)>;

impl ConfirmSpec {
    /// The question before a form closes with input that would be lost: the way back says what it
    /// does ("Keep editing"), focus starts there, and the confirm button is the dangerous one.
    pub fn leave_form(
        title: &str,
        message: &str,
        confirm_label: &str,
        then: ConfirmThen,
    ) -> ConfirmSpec {
        ConfirmSpec {
            title: title.into(),
            message: message.into(),
            confirm_label: confirm_label.into(),
            cancel_label: Some("Keep editing"),
            danger: true,
            starts_on_confirm: false,
            unattended: false,
            quiet_period: false,
            alt: None,
            details: Vec::new(),
            require_phrase: None,
            then,
        }
    }

    /// The text of the cancel button.
    pub fn cancel_text(&self) -> &str {
        self.cancel_label.unwrap_or("Cancel")
    }
}

/// An exact confirmation phrase required before a dangerous `ConfirmDialog` can be confirmed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfirmPhrase {
    pub prompt: String,
    pub expected: String,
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

/// The danger confirmation before SSH agent forwarding is enabled for a host (`agent_fwd_dialog`).
#[derive(Clone)]
pub struct AgentFwdTrustSpec {
    pub ask: crate::agent_fwd::AskRequest,
    /// Run when the user chooses "Remember for this host" (remembers the host key).
    pub allow: Rc<dyn Fn(&mut Window, &mut gpui::App)>,
}

/// A block of text a dialog shows as it is, with one line about it.
#[derive(Clone)]
pub struct ShownText {
    pub note: &'static str,
    pub text: String,
}

#[derive(Clone)]
pub struct PromptSpec {
    pub title: String,
    pub label: String,
    pub initial: String,
    pub confirm_label: String,
    /// An empty answer is allowed (it is passed on as an empty string); otherwise the dialog asks
    /// for a name and `then` is never run with an empty string.
    pub allow_empty: bool,
    /// Text the answer is about, shown in full under the field.
    pub shown: Option<ShownText>,
    /// Run with the entered text when the user confirms.
    pub then: Rc<dyn Fn(String, &mut Window, &mut gpui::App)>,
}

/// Callback invoked when live forwards change so the owning pane can refresh its chip.
pub type ForwardChangeCb = Rc<dyn Fn(&mut gpui::App)>;

/// Writes one live forward into the bookmark the pane was opened from (`Err`: why it could not).
pub type SaveForwardCb =
    Rc<dyn Fn(&nekoterm_core::ssh::ForwardSpec, &mut gpui::App) -> Result<(), String>>;

/// Live SSH port forwards dialog specification (`forwards_dialog`).
#[derive(Clone)]
pub struct PortForwardsSpec {
    pub backend: std::sync::Arc<dyn crate::forwards_ui::ForwardBackend>,
    pub on_change: Option<ForwardChangeCb>,
    /// The forwards the pane's bookmark lists: a live forward not among them is "this session only".
    pub saved: Vec<nekoterm_core::ssh::ForwardSpec>,
    /// "Save to bookmark" for a pane opened from a bookmark; `None` for a quick connect.
    pub save: Option<SaveForwardCb>,
}

#[derive(Clone)]
pub struct SaveLayoutSpec {
    pub initial_name: String,
    pub tree: nekoterm_store::layouts::LayoutNode,
    pub stats: crate::layouts_ui::CaptureStats,
}

#[derive(Clone)]
pub struct LayoutParamsSpec {
    pub layout_name: String,
    pub params: Vec<nekoterm_store::layouts::LayoutParam>,
    pub has_commands: bool,
    pub danger: bool,
    pub on_submit: crate::layouts_ui::ParamsSubmit,
}

#[derive(Clone)]
pub enum DialogKind {
    Editor(EditTarget),
    Settings(SettingsSection),
    /// Settings on a page, showing one row: the page scrolls to it, it is highlighted, and the
    /// Advanced fold it is in opens. For a message that sends the user to a row that is folded.
    SettingsAt(SettingsSection, &'static str),
    SettingsQuickNew,
    SecretsManager,
    KnownHosts,
    /// The read-only list of SSH keys (files and agent).
    Keys,
    ImportExport,
    /// The same dialog, opened on its Import tab (the "Import bookmarks..." entries).
    ImportBookmarks,
    Sync,
    SshConfigImport {
        preselect: Option<String>,
    },
    /// Ask for the vault master password (or create one when the vault is new).
    Unlock {
        reason: String,
    },
    Confirm(ConfirmSpec),
    /// Trusted X11 forwarding for a host key: cancel / restricted this time / allow.
    X11Trust(X11TrustSpec),
    /// SSH agent forwarding for a host key: cancel / skip / allow once / remember.
    AgentFwdTrust(AgentFwdTrustSpec),
    /// Live port-forwarding manager for the active SSH connection.
    PortForwards(PortForwardsSpec),
    /// The question before a multi-line paste (`paste_confirm.rs`, `paste_dialog.rs`).
    Paste(crate::paste_dialog::PasteSpec),
    /// Confirmation before uploading local file(s) dropped onto an SSH terminal pane.
    DropUpload(crate::drop_upload_dialog::DropUploadSpec),
    /// Prompt for `{{placeholder}}` variables of a quick command (`quick_prompt.rs`).
    QuickPrompt(crate::quick_prompt::QuickPromptSpec),
    Prompt(PromptSpec),
    SaveLayout(SaveLayoutSpec),
    LayoutParams(LayoutParamsSpec),
    /// The lines that turn on shell integration, with a Copy button.
    ShellSetup,
    /// The redacted problem report with a Copy button.
    ReportProblem,
    /// The keyboard shortcuts sheet (read-only).
    Shortcuts,
    /// Version, build, update channel and the last check.
    About,
    /// Manage keyword highlight & trigger rules (`ui.triggers`).
    Triggers,
    /// Built-in SSH keypair generator and `ssh-copy-id` installer.
    Keygen,
    /// Discover local Docker containers & Kubernetes pods and attach a shell.
    Containers,
    /// Discover hosts across Tailscale, opt-in cloud/inventory providers, and local VMs.
    HostDiscovery,
    /// Configure opt-in cloud, Ansible, Proxmox VE, and NetBox discovery sources & tokens.
    DiscoverySources,
    /// External password managers on this computer: switches, settings and tokens.
    PasswordManagers,
    /// Manage user-configured stdio MCP servers (`ui.mcp_servers`).
    McpServers,
    /// Run one command on many SSH bookmarks (`multi_runner_ui.rs`).
    MultiHostRunner,
    /// Live MCP bridge activity log, active non-PROD session grants, and Kill Switch.
    McpBridgeActivity,
    /// Search across all open terminal tabs in the current window (in-memory only).
    SearchAllTabs(crate::search_all::SearchAllSpec),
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
    /// Open an SSH bookmark in a new tab on its own independent connection (bypassing pooling).
    ConnectFresh {
        bookmark_id: String,
    },
    /// Open the file browser (SFTP) for an SSH bookmark.
    OpenFiles {
        bookmark_id: String,
    },
    Toast(ToastLevel, String),
    /// This window's sidebar changed the Recent list in the store (removed an entry, cleared it):
    /// the other windows read it again, as after a connect.
    RecentChanged,
    /// A toast with an "Open folder" action that shows this folder in the file manager.
    ToastOpenFolder(ToastLevel, String, std::path::PathBuf),
    /// Settings: forget a host that was allowed trusted X11 forwarding (by host key fingerprint).
    /// The root applies it to its own copy of the list at once and writes the store.
    RevokeX11Host(String),
    /// Settings: forget a host that was allowed SSH agent forwarding (by host key fingerprint).
    RevokeAgentFwdHost(String),
    /// Bookmarks, groups, themes or history changed: reload what shows them.
    BookmarksChanged,
    /// Saved passwords were moved between the two storages: dialogs that say where one is read
    /// it again.
    SecretsMoved,
    /// Quick commands were added, edited, duplicated, deleted, or reordered.
    QuickCommandsChanged,
    /// Open Settings directly to Quick commands (optionally opening the new-command editor).
    OpenQuickCommands {
        create: bool,
    },
    /// Saved workspace layouts changed: reload the sidebar / settings list.
    LayoutsChanged,
    ThemesChanged,
    /// The background pack files were downloaded or removed: pictures cached for them reload now.
    PictureFilesChanged,
    /// Close Settings (after flushing) and enter toolbar customize mode with its latest config.
    CustomizeToolbar(nekoterm_store::toolbar::ToolbarConfig),
    /// Show this theme on the active terminal without saving (None: back to the saved one).
    ThemePreview(Option<String>),
    /// The colours of a custom theme as they are being edited in Settings: the active terminal
    /// draws them wherever it shows that theme (None: the stored colours again).
    ThemeEdits(Option<Box<nekoterm_store::Theme>>),
    Run(crate::actions::Action),
    /// The vault was unlocked (or created): retry what needed it.
    VaultUnlocked,
    /// The vault was locked from a dialog: drop every decrypted secret held elsewhere.
    VaultLocked,
    /// Save the quick-connect text as a bookmark.
    SaveQuickAsBookmark(String),
    /// Connect to quick-connect text now (a Recent entry): not private, recorded as usual.
    ConnectQuick(String),
    /// Open a local PTY shell attached to a Docker container or Kubernetes pod.
    AttachContainer(nekoterm_core::containers::AttachTarget),
    /// Open a Watch-Only local PTY tab tailing Kubernetes pod logs (`kubectl logs`).
    TailKubeLogs(nekoterm_core::containers::KubeLogOptions),
    /// Open a local PTY shell for a discovered host (AWS SSM, WSL, Multipass, Lima).
    OpenDiscoveredLocal {
        title: String,
        connect: nekoterm_core::host_discovery::HostConnect,
        platform: nekoterm_core::host_discovery::HostPlatform,
    },
    /// Open a new local tab running a discovered shell profile.
    OpenShellProfile(nekoterm_core::shell::ShellProfile),
    /// Switch to an open tab by its stable tab id.
    SelectTab(u64),
    /// Show a finished multi-host run in the Fleet Diff drawer.
    ShowFleetRound(Box<crate::ui::fleet_diff::FleetRound>),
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

/// Run `f` on a view in the window it is in now (`bound`), after something was awaited: its tab may
/// have moved to another window meanwhile, and `started_in`, where the wait began, may be closed.
/// False: the view or every window is gone.
pub fn in_window_now<V: 'static>(
    view: &gpui::WeakEntity<V>,
    started_in: gpui::AnyWindowHandle,
    bound: impl FnOnce(&V) -> Option<gpui::WindowId>,
    cx: &mut gpui::AsyncApp,
    f: impl FnOnce(&mut V, &mut Window, &mut Context<V>),
) -> bool {
    let Ok(now) = view.read_with(cx, |v, _| bound(v)) else {
        return false;
    };
    let window = cx.update(|cx| {
        let open = cx.windows();
        let find = |id| open.iter().copied().find(|w| w.window_id() == id);
        now.and_then(find)
            .or_else(|| find(started_in.window_id()))
            .or_else(|| crate::window_hub::target_terminal_window(cx))
    });
    let Ok(Some(window)) = window else {
        return false;
    };
    window
        .update(cx, |_, window, cx| {
            view.update(cx, |v, cx| f(v, window, cx)).is_ok()
        })
        .unwrap_or(false)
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
            "{base} Nothing is saved in the system keychain yet, so you can also choose the built-in vault in Settings > Security."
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

/// One short line for a keychain failure that makes saved passwords unusable for the whole run.
/// The toast and the lasting status say this; the how-to is in the Saved passwords window and
/// the password prompt line, once.
pub fn keychain_brief(e: &nekoterm_store::Error) -> Option<&'static str> {
    use nekoterm_store::Error as E;
    match e {
        E::KeychainNotAnswering => Some("The system keychain did not answer."),
        E::KeychainNotRunning => Some("The system keychain is not running."),
        E::KeychainCancelled => Some("Waiting for the system keychain was cancelled."),
        E::KeychainStillWaiting => {
            Some("The system keychain is still waiting for its unlock dialog.")
        }
        E::KeychainUnavailable(_) => Some("The system keychain is not available."),
        _ => None,
    }
}

/// The toast for a password that could not be saved. A keychain that is out says so in one short
/// line (the connect note already told the rest); the flag says the offer is pointless now.
pub fn save_failure_text(e: &nekoterm_store::Error) -> (String, bool) {
    match keychain_brief(e) {
        Some(b) => (format!("Could not save the password. {b}"), true),
        None => (
            format!("Could not save the password: {}", describe_store_error(e)),
            false,
        ),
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
        E::KeychainNotAnswering => "The system keychain did not answer, so saved passwords are not used and you will be asked for them. Open Menu > Passwords, keys and hosts > Saved passwords... and press Try again; if the keychain was restarted, restart NekoTerm as well.".into(),
        E::KeychainCancelled => "Waiting for the system keychain was cancelled, ran out of time or its unlock dialog was closed, so saved passwords were not used. Nothing was changed.".into(),
        E::KeychainStillWaiting => "The system keychain is still waiting for its unlock dialog. Finish or close that dialog (it may be behind other windows), then press Try again. Nothing was changed.".into(),
        E::KeychainNotRunning => "The system keychain is not running, so saved passwords are not used and you will be asked for them. Start it (log in to your desktop's keyring), then open Menu > Passwords, keys and hosts > Saved passwords... and press Try again.".into(),
        E::ImportRestoreFailed { .. } => e.to_string(),
        E::KeychainUnavailable(m) => format!("The system keychain is not available ({m}). Choose the encrypted vault in Settings > Security."),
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
            text.contains("Saved passwords..."),
            "the real button label: {text}"
        );
        assert!(!text.contains("Settings, Secrets"), "{text}");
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

    /// Settings > Security: Encrypted vault, then Saved passwords. The handle cached while the
    /// keychain was in use must not make the window keep saying "system keychain".
    #[test]
    fn the_saved_passwords_window_follows_a_switch_from_keychain_to_vault() {
        use nekoterm_store::secrets::BackendKind;
        use nekoterm_store::settings::SecretBackendChoice;
        let store = Store::open_in_memory().unwrap();
        store
            .update_settings(|s| s.secret_backend = SecretBackendChoice::Keychain)
            .unwrap();
        let svc = Services::new(store);
        // Cache a keychain handle without touching the real keychain (no call reaches it).
        let cached = svc.secret_store_with_probe(&|| Ok(())).unwrap();
        assert_eq!(cached.kind(), BackendKind::Keychain);
        svc.store()
            .update_settings(|s| s.secret_backend = SecretBackendChoice::Vault)
            .unwrap();
        let info = crate::secrets_ui::probe_vault(&svc).unwrap();
        assert_eq!(
            info.backend,
            BackendKind::Vault,
            "still the cached keychain handle"
        );
        assert!(!info.initialised, "a new vault has no master password yet");
        // Every caller, not only the window: the connect flows branch on `kind()` too.
        let now = svc.secret_store_with_probe(&|| Ok(())).unwrap();
        assert_eq!(now.kind(), BackendKind::Vault);
        // And back: a cached vault handle is not used once the keychain is chosen.
        svc.store()
            .update_settings(|s| s.secret_backend = SecretBackendChoice::Keychain)
            .unwrap();
        let back = svc.secret_store_with_probe(&|| Ok(())).unwrap();
        assert_eq!(
            back.kind(),
            BackendKind::Keychain,
            "still the cached vault handle"
        );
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
        // Walk every app/UI/leaf crate under `crates/*/src` except `nekoterm-store` (which owns
        // the registry definitions themselves).
        let crates_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("crates/ parent");
        for entry in std::fs::read_dir(crates_dir).unwrap() {
            let path = entry.unwrap().path();
            if path.file_name().and_then(|n| n.to_str()) == Some("nekoterm-store") {
                continue;
            }
            let src = path.join("src");
            if src.is_dir() {
                walk(&src, &mut found);
            }
        }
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
            ui_keys::TOOLBAR,
            crate::backdrop_setting::KEY,
            crate::term_menu::KEY,
            crate::binding_trust::SETTING_KEY,
            crate::x11::SETTING_KEY,
            crate::ui::titlebar::KEY,
            crate::agent_fwd::SETTING_KEY,
            crate::reconnect::AUTO_RECONNECT_KEY,
            crate::connect::mapping::SSH_CONNECT_TIMEOUT_KEY,
            crate::connect::mapping::SSH_KEEPALIVE_KEY,
            crate::osc52::KEY,
            crate::notifications::KEY,
            crate::ligatures::KEY,
            crate::prod_shield::FIREWALL_KEY,
            crate::prod_shield::CUSTOM_RULES_KEY,
            crate::prod_shield::BROADCAST_GUARD_KEY,
            crate::prod_shield::SFTP_LOCK_KEY,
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
        assert_eq!(
            r("auto_lock_minutes"),
            (
                0.0,
                f64::from(nekoterm_store::settings::MAX_AUTO_LOCK_MINUTES)
            )
        );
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

    #[cfg(not(windows))]
    #[gpui::test]
    fn all_fonts_caches_in_fonts_global_and_reuses_arc(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let first = all_fonts(cx);
            let second = all_fonts(cx);
            assert!(Arc::ptr_eq(&first, &second));
            assert!(Arc::ptr_eq(&first, &cx.global::<FontsGlobal>().0));
        });
    }

    #[test]
    fn services_provides_an_initially_empty_ssh_pool() {
        let svc = Services::new(Store::open_in_memory().unwrap());
        assert!(svc.ssh_pool().is_empty());
        assert_eq!(svc.ssh_pool().total_leases(), 0);
    }

    #[test]
    fn transient_vault_fallback_is_not_cached_and_recovers_when_keychain_starts() {
        use nekoterm_store::secrets::BackendKind;
        use nekoterm_store::settings::SecretBackendChoice;

        let svc = Services::new(Store::open_in_memory().unwrap());
        svc.store()
            .update_settings(|s| s.secret_backend = SecretBackendChoice::Auto)
            .unwrap();

        let fallback = svc
            .secret_store_with_probe(&|| Err(nekoterm_store::Error::KeychainNotRunning))
            .unwrap();
        assert_eq!(fallback.kind(), BackendKind::Vault);
        assert!(svc.store().is_transient_vault());

        // Without calling `forget_secret_store()`, the transient fallback must not be cached,
        // so once the keychain starts it resolves to `Keychain`.
        let recovered = svc.secret_store_with_probe(&|| Ok(())).unwrap();
        assert_eq!(recovered.kind(), BackendKind::Keychain);
        assert!(!svc.store().is_transient_vault());
    }
}
