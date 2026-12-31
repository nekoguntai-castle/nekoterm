//! Encrypted sync dialog (`DialogKind::Sync`) and shared sync UI helpers.
//!
//! Two-step workflow:
//! 1. Passphrase & file entry (creates a new `.nekosync` file with confirm-passphrase, or opens an
//!    existing one; optional "Include saved passwords" and "Remember sync passphrase").
//! 2. Three-way diff & conflict preview (`Push`, `Pull`, `Delete`, and interactive per-conflict
//!    resolution: `Keep local`, `Keep remote`, `Keep both` + `All local` / `All remote` shortcuts).
//!
//! Security & state invariants:
//! * Passphrases live only inside `Zeroizing<String>` (and masked `TextField`s), cleared on vault
//!   lock, completion, cancel, and drop.
//! * Background tasks carry a generation counter (`op_gen`) so stale results after closing,
//!   changing options, or vault lock are dropped cleanly.
//! * `Focusable::focus_handle` returns the container `self.focus`, never a child input.

use crate::app::{AppRequest, DialogKind, Services, describe_store_error, services};
use crate::import_export::keybinding_notes;
use crate::ui::display::{display_text, message_text};
use crate::ui::flex::LayoutExt;
use crate::ui::modal::{ModalKey, dialog_key, dialog_root, modal_frame};
use crate::ui::palette::{self, Palette, hsla};
use crate::ui::scale::{R_CONTROL, T_BODY, T_CAPTION, T_SMALL};
use crate::ui::scroll::scroll_container;
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::toast::ToastLevel;
use crate::ui::widgets::{Btn, ButtonKind, button, checkbox, message, segment, segmented_fit};
use gpui::{
    AnyElement, AppContext, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement, IntoElement, KeyDownEvent, ParentElement, PathPromptOptions, Render,
    ScrollHandle, Styled, Subscription, Window, div, px,
};
use nekoterm_store::crypto::KdfParams;
use nekoterm_store::secrets::BackendState;
use nekoterm_store::settings::AppSettings;
use nekoterm_store::sync::{
    ConflictChoice, SyncAction, SyncError, SyncHeader, SyncOptions, SyncOutcome, SyncPlan,
    SyncStatus, apply_sync, inspect_sync_header, prepare_sync, sync_passphrase_key,
};
use nekoterm_store::{Error as StoreError, SecretStore, SecretString};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use zeroize::Zeroizing;

pub const SYNC_PATH_KEY: &str = "ui.sync_path";
pub const SYNC_AUTO_CHECK_KEY: &str = "ui.sync_auto_check";
pub const SYNC_AUTO_SYNC_KEY: &str = "ui.sync_auto_sync";
const MIN_NEW_PASSPHRASE_CHARS: usize = 8;

pub fn sync_path_of(s: &AppSettings) -> String {
    s.extra
        .get(SYNC_PATH_KEY)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string()
}

pub fn sync_auto_check_of(s: &AppSettings) -> bool {
    s.extra
        .get(SYNC_AUTO_CHECK_KEY)
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

pub fn sync_auto_sync_of(s: &AppSettings) -> bool {
    s.extra
        .get(SYNC_AUTO_SYNC_KEY)
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

/// Returns the directory holding `sync-state.json` for a persistent store, or `None` for
/// in-memory / temporary stores (never falling back to `default_data_dir()`).
pub fn state_dir_for(svc: &Services) -> Option<PathBuf> {
    svc.store().path().and_then(|p| p.parent()).map(|d| {
        if d.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            d.to_path_buf()
        }
    })
}

pub fn is_sync_disabled(cx: &gpui::App) -> bool {
    crate::app::is_temporary(cx) || services(cx).is_some_and(|s| state_dir_for(&s).is_none())
}

pub(crate) fn open_secret_store(svc: &Services) -> Result<Arc<dyn SecretStore>, StoreError> {
    match svc.secret_store() {
        Err(StoreError::BackendChanged) => {
            svc.forget_secret_store();
            svc.secret_store()
        }
        r => r,
    }
}

pub fn format_relative_age(ts_ms: i64, now_ms: i64) -> String {
    if ts_ms <= 0 || now_ms < ts_ms {
        return "just now".into();
    }
    let secs = (now_ms - ts_ms) / 1000;
    if secs < 60 {
        "just now".into()
    } else if secs < 3600 {
        let mins = secs / 60;
        format!("{mins} min ago")
    } else if secs < 86_400 {
        let hrs = secs / 3600;
        if hrs == 1 {
            "1 hour ago".into()
        } else {
            format!("{hrs} hours ago")
        }
    } else {
        let days = secs / 86_400;
        if days == 1 {
            "1 day ago".into()
        } else {
            format!("{days} days ago")
        }
    }
}

fn last_synced_text(revision: u64, at_ms: i64) -> String {
    let age = format_relative_age(at_ms, nekoterm_store::util::now_ms());
    format!("Last synced: revision {revision} ({age})")
}

pub fn sync_status_line(status: Option<&SyncStatus>) -> String {
    let Some(st) = status.filter(|s| s.last_synced_revision > 0) else {
        return "Not synced yet.".into();
    };
    last_synced_text(st.last_synced_revision, st.last_synced_at_ms)
}

/// The "Last synced" line: the newer of the stored sync state (read when Settings opened or after a
/// manual sync) and what automatic sync last did, so it never disagrees with the auto-sync line
/// under it.
pub fn last_synced_line(
    status: Option<&SyncStatus>,
    last: Option<&crate::sync_auto::LastSynced>,
) -> String {
    if let Some(l) = last {
        let stored_newer = status
            .filter(|s| s.last_synced_revision > 0)
            .is_some_and(|s| s.last_synced_at_ms > l.at_ms);
        if !stored_newer {
            return last_synced_text(l.revision, l.at_ms);
        }
    }
    sync_status_line(status)
}

pub fn describe_sync_error(e: &SyncError) -> (String, bool, bool) {
    describe_sync_error_at(e, None)
}

/// [`describe_sync_error`], naming the sync file (its file name, not the folder) where the message
/// is about the file itself.
pub fn describe_sync_error_at(e: &SyncError, file: Option<&str>) -> (String, bool, bool) {
    let (raw, locked, can_reload) = match e {
        SyncError::EmptyPath => ("Choose a sync file path first.".into(), false, false),
        SyncError::LiveDatabase => (
            "That is the NekoTerm database itself. Choose another file.".into(),
            false,
            false,
        ),
        SyncError::RemoteNotFound => ("Sync file does not exist yet.".into(), false, false),
        SyncError::FileTooLarge => (
            "That sync file is larger than 16 MiB and was refused.".into(),
            false,
            false,
        ),
        SyncError::InvalidFile(m) => (format!("Invalid sync file: {m}"), false, false),
        SyncError::Damaged(_) => (damaged_file_text(file), false, false),
        SyncError::WrongPassphrase => (
            "Wrong sync passphrase. Check it and try again.".into(),
            false,
            false,
        ),
        SyncError::Tampered => (
            "The sync file failed authentication (it was corrupted or modified).".into(),
            false,
            false,
        ),
        SyncError::RemoteChangedDuringReview => (
            "The sync file changed while you were reviewing conflicts. Reload and review again."
                .into(),
            false,
            true,
        ),
        SyncError::LocalChangedDuringReview => (
            "Local data changed while you were reviewing sync changes. Reload and review again."
                .into(),
            false,
            true,
        ),
        SyncError::EmptyPassphrase => ("Enter your sync passphrase.".into(), false, false),
        SyncError::KeychainRestoreFailed { .. } => (e.to_string(), false, false),
        SyncError::Store(se) => {
            let locked = matches!(
                se,
                StoreError::VaultLocked
                    | StoreError::VaultNotInitialised
                    | StoreError::VaultChanged
            );
            (describe_store_error(se), locked, false)
        }
    };
    (message_text(&raw), locked, can_reload)
}

/// Pure validation of passphrase input before kicking off `prepare_sync`.
pub fn validate_passphrase_inputs(
    path: &str,
    is_new_file: bool,
    passphrase: &str,
    confirm: &str,
) -> Result<(), String> {
    if path.trim().is_empty() {
        return Err("Choose a sync file path first.".into());
    }
    if passphrase.is_empty() {
        return Err("Enter a sync passphrase.".into());
    }
    if is_new_file {
        if passphrase.chars().count() < MIN_NEW_PASSPHRASE_CHARS {
            return Err(format!(
                "The sync passphrase needs at least {MIN_NEW_PASSPHRASE_CHARS} characters."
            ));
        }
        if passphrase != confirm {
            return Err("The two passphrase entries do not match.".into());
        }
    }
    Ok(())
}

/// Why "Remember passphrase" could not be carried out. Text only, never an error from the store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RememberWhy {
    VaultLocked,
    VaultNotSetUp,
    LockedDuringSync,
    Unavailable,
    Failed,
}

impl RememberWhy {
    fn text(self) -> &'static str {
        match self {
            RememberWhy::VaultLocked => "the vault is locked",
            RememberWhy::VaultNotSetUp => "the vault has not been set up",
            RememberWhy::LockedDuringSync => "the vault was locked while syncing",
            RememberWhy::Unavailable => "the secret store could not be opened",
            RememberWhy::Failed => "the secret store reported an error",
        }
    }
}

/// What happened to the remembered sync passphrase after an apply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RememberOutcome {
    /// Nothing was stored before and none was asked for.
    Unchanged,
    Saved,
    Forgotten,
    NotSaved(RememberWhy),
    NotForgotten(RememberWhy),
    /// Unticked, the store could not be read or written, and it may still hold one.
    MaybeNotForgotten(RememberWhy),
    /// Unticked, the store was read and held nothing (the state was not known before).
    NothingThere,
}

impl RememberOutcome {
    /// The line the Done step shows when the choice did not take effect.
    pub fn notice(&self) -> Option<String> {
        match self {
            RememberOutcome::NotSaved(w) => {
                Some(format!("The passphrase was not saved: {}.", w.text()))
            }
            RememberOutcome::NotForgotten(w) => Some(format!(
                "The saved passphrase could not be removed: {}. Automatic sync may keep using it.",
                w.text()
            )),
            RememberOutcome::MaybeNotForgotten(w) => Some(format!(
                "A saved passphrase may still be remembered: it could not be removed because {}. Automatic sync may keep using it.",
                w.text()
            )),
            _ => None,
        }
    }
}

/// Whether a passphrase is stored in the secret store after an apply, given what was before.
pub(crate) fn next_remembered_before(prev: Remembered, outcome: RememberOutcome) -> Remembered {
    match outcome {
        RememberOutcome::Saved => Remembered::Yes,
        RememberOutcome::Forgotten | RememberOutcome::NothingThere => Remembered::No,
        _ => prev,
    }
}

/// What reading the remembered passphrase found.
pub(crate) enum RememberedRead {
    Found(SecretString, nekoterm_store::lease::LockToken),
    Absent,
    /// The store could not be read: it may hold one.
    Unreadable(RememberWhy),
    /// The lock moved on while reading; the result says nothing.
    Stale,
}

/// Read the remembered sync passphrase from the secret store. Blocking: call off the UI thread.
/// Never reports an unreadable store as "nothing remembered".
pub(crate) fn read_remembered(
    svc: &Services,
    lock_tok: nekoterm_store::lease::LockToken,
) -> RememberedRead {
    let Ok(sec) = open_secret_store(svc) else {
        return RememberedRead::Unreadable(RememberWhy::Unavailable);
    };
    match sec.state() {
        Ok(BackendState::Ready) => {}
        Ok(BackendState::Locked) => return RememberedRead::Unreadable(RememberWhy::VaultLocked),
        // No vault yet: nothing can have been stored.
        Ok(BackendState::NotInitialised) => return RememberedRead::Absent,
        Err(_) => return RememberedRead::Unreadable(RememberWhy::Unavailable),
    }
    let Ok(pid) = svc.store().profile_id() else {
        return RememberedRead::Unreadable(RememberWhy::Unavailable);
    };
    match sec.get(&sync_passphrase_key(&pid)) {
        Ok(Some(secret)) if lock_tok.is_current() => RememberedRead::Found(secret, lock_tok),
        Ok(Some(_)) => RememberedRead::Stale,
        Ok(None) => RememberedRead::Absent,
        Err(_) => RememberedRead::Unreadable(RememberWhy::Failed),
    }
}

/// Whether a sync passphrase is stored for this profile, as far as this dialog has read it.
/// "Could not read" is its own state: it is not "nothing is remembered".
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) enum Remembered {
    /// Not read yet.
    #[default]
    Unread,
    Yes,
    No,
    /// The store could not be read (locked, unavailable, an error): it may hold one.
    Unknown(RememberWhy),
}

/// The line under the "Remember" box when the stored state could not be read.
pub(crate) fn remembered_note(r: Remembered) -> Option<String> {
    match r {
        Remembered::Unknown(why) => Some(format!(
            "NekoTerm could not tell whether a passphrase is already remembered: {}.",
            why.text()
        )),
        _ => None,
    }
}

/// [`describe_sync_error_at`], naming the remembered passphrase when that is the one the sync file
/// rejected (`from_remembered`: the passphrase of the attempt came from the store, untouched).
/// `file` is the sync file's name, for the messages that are about it.
pub fn describe_sync_error_for_file(
    e: &SyncError,
    from_remembered: bool,
    file: Option<&str>,
) -> (String, bool, bool) {
    if from_remembered && matches!(e, SyncError::WrongPassphrase) {
        return (
            "The remembered sync passphrase was rejected by the sync file. Type the right one; ticking Remember replaces the old one."
                .into(),
            false,
            false,
        );
    }
    describe_sync_error_at(e, file)
}

/// The message for a sync file that cannot be read as one: not JSON, cut short, or garbled. The
/// parser's own text is not shown (it says "line 1 column 1" and means nothing to the user).
pub fn damaged_file_text(file: Option<&str>) -> String {
    match file.map(str::trim).filter(|f| !f.is_empty()) {
        Some(f) => format!(
            "The sync file is damaged or incomplete: {f}. Wait for your cloud folder to finish copying it, or restore an earlier copy."
        ),
        None => "The sync file is damaged or incomplete. Wait for your cloud folder to finish copying it, or restore an earlier copy.".into(),
    }
}

/// The file name of a path typed in the dialog, for messages.
fn file_name_of(path: &str) -> Option<String> {
    Path::new(path.trim())
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
}

/// What the manual-sync completion handler does once the background apply has returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) struct CompletionEffects {
    /// Tell the hub the write was ours (remote stamp, revision) so auto-sync does not see it as external.
    pub notify_hub: bool,
    /// Reload bookmarks, layouts and themes (sidebar).
    pub refresh: bool,
    /// Show the "synced" toast.
    pub toast: bool,
    /// Move the dialog to Done/Failed and update its remember state; needs the dialog to still be
    /// the one that started the apply (the vault lock resets it).
    pub update_dialog: bool,
}

/// The warning for a failed bookkeeping write after an apply (the sync file path and the pruned
/// shortcut trust records), or `None` when it was stored. The error text stays out of it.
pub(crate) fn bookkeeping_warning(res: &Result<Vec<String>, StoreError>) -> Option<String> {
    res.is_err().then(|| {
        "The data was applied, but NekoTerm could not remember the sync file or clean up \
         shortcut approvals. Automatic sync may not find this sync file."
            .to_string()
    })
}

/// Remember `path` as the sync file and prune stale shortcut trust records, in one settings
/// write. Returns the warning to show when the write failed.
pub(crate) fn record_applied_sync(store: &nekoterm_store::Store, path: &str) -> Option<String> {
    bookkeeping_warning(&store.update_settings(|st| {
        st.extra
            .insert(SYNC_PATH_KEY.to_string(), path.to_string().into());
        crate::binding_trust::apply(st, &[]);
    }))
}

/// `applied` is true when `apply_sync` returned Ok, `dialog_current` is false when the dialog's
/// generation moved on while the apply ran (the vault was locked). What was written stays written,
/// so the bookkeeping for it does not depend on the dialog; only the dialog update does.
pub(crate) fn completion_effects(applied: bool, dialog_current: bool) -> CompletionEffects {
    CompletionEffects {
        notify_hub: applied,
        refresh: applied,
        toast: applied,
        update_dialog: dialog_current,
    }
}

/// Saves or removes the remembered sync passphrase according to the checkbox and says what happened.
/// `store` is `None` when the secret store could not be opened, `key` is `None` when the profile id
/// could not be read, `token_current` is false when the vault was locked since the apply began (the
/// token must be taken when the apply starts). `was_remembered` says whether a passphrase was stored
/// before this apply (loaded, or saved earlier in this dialog); only a known `Yes` makes a failed
/// removal matter (an unreadable store is never deleted from blindly).
pub(crate) fn apply_remember(
    store: Option<&dyn SecretStore>,
    token_current: bool,
    key: Option<&nekoterm_store::SecretKey>,
    remember: bool,
    was_remembered: Remembered,
    touched: bool,
    pass: &str,
) -> RememberOutcome {
    // An unticked box is a request to forget only when the user made it, or when a passphrase is
    // known to be stored: for a store that was not read it is just the default.
    if !remember && !touched && was_remembered != Remembered::Yes {
        return RememberOutcome::Unchanged;
    }
    let unread = matches!(was_remembered, Remembered::Unread | Remembered::Unknown(_));
    let fail = |why| {
        if remember {
            RememberOutcome::NotSaved(why)
        } else if was_remembered == Remembered::Yes {
            RememberOutcome::NotForgotten(why)
        } else if unread {
            RememberOutcome::MaybeNotForgotten(why)
        } else {
            // Nothing was stored as far as we know, so nothing was left behind.
            RememberOutcome::Unchanged
        }
    };
    let (Some(store), Some(key)) = (store, key) else {
        return fail(RememberWhy::Unavailable);
    };
    match store.state() {
        Ok(BackendState::Ready) => {}
        Ok(BackendState::Locked) => return fail(RememberWhy::VaultLocked),
        // No vault yet: nothing can be stored, so there is nothing to forget.
        Ok(BackendState::NotInitialised) if !remember => {
            return if unread {
                RememberOutcome::NothingThere
            } else {
                RememberOutcome::Unchanged
            };
        }
        Ok(BackendState::NotInitialised) => return fail(RememberWhy::VaultNotSetUp),
        Err(_) => return fail(RememberWhy::Unavailable),
    }
    if !token_current {
        return fail(RememberWhy::LockedDuringSync);
    }
    if remember {
        match store.set(key, &SecretString::new(pass)) {
            Ok(()) => RememberOutcome::Saved,
            Err(_) => fail(RememberWhy::Failed),
        }
    } else {
        match store.delete(key) {
            Ok(true) => RememberOutcome::Forgotten,
            Ok(false) if unread => RememberOutcome::NothingThere,
            Ok(false) => RememberOutcome::Unchanged,
            Err(_) => fail(RememberWhy::Failed),
        }
    }
}
/// The auto-sync value to show once the settings write has finished: what the store holds when it
/// could be read back, else the requested value if the write succeeded, else the old one.
/// Whether a click on the auto-sync checkbox may start a write (not while one is in flight).
pub(crate) fn may_toggle_auto_sync(pending: bool) -> bool {
    !pending
}

/// Whether the "Remember sync passphrase" checkbox should be checked when a stored passphrase
/// finishes loading: respect an explicit user click (`touched`) rather than clobbering it.
pub(crate) fn remembered_checkbox_on_load(current: bool, touched: bool) -> bool {
    if touched { current } else { true }
}

pub(crate) fn settled_auto_sync(
    prev: bool,
    next: bool,
    write_ok: bool,
    stored: Option<bool>,
) -> bool {
    stored.unwrap_or(if write_ok { next } else { prev })
}
pub fn sync_toast_text(o: &SyncOutcome) -> String {
    let mut parts = Vec::new();
    if o.pushed > 0 {
        parts.push(format!("{} pushed", o.pushed));
    }
    if o.pulled > 0 {
        parts.push(format!("{} pulled", o.pulled));
    }
    if o.deleted_local + o.deleted_remote > 0 {
        parts.push(format!("{} deleted", o.deleted_local + o.deleted_remote));
    }
    if o.conflicts_resolved > 0 {
        parts.push(format!("{} conflict(s) resolved", o.conflicts_resolved));
    }
    if parts.is_empty() {
        format!("Sync complete (revision {})", o.revision)
    } else {
        format!("Synced (rev {}): {}", o.revision, parts.join(", "))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TargetKind {
    Empty,
    Checking,
    NewFile,
    Existing(SyncHeader),
    Invalid(String),
}

pub(crate) fn can_close_dialog(stage: &SyncStage) -> bool {
    !matches!(stage, SyncStage::Applying)
}

#[derive(Clone, Debug, PartialEq)]
pub enum SyncStage {
    Passphrase,
    Checking,
    Preview,
    Applying,
    Done(SyncOutcome, RememberOutcome),
    Failed {
        message: String,
        locked: bool,
        remote_changed: bool,
    },
}

fn inspect_target(path: &Path) -> TargetKind {
    if path.as_os_str().is_empty() {
        return TargetKind::Empty;
    }
    match inspect_sync_header(path) {
        Ok((header, _)) => TargetKind::Existing(header),
        Err(SyncError::RemoteNotFound) => TargetKind::NewFile,
        Err(e) => {
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
            TargetKind::Invalid(describe_sync_error_at(&e, name.as_deref()).0)
        }
    }
}

pub struct SyncDialog {
    path_field: Entity<TextField>,
    pass_field: Entity<TextField>,
    confirm_field: Entity<TextField>,
    temporary: bool,
    include_secrets: bool,
    remember_passphrase: bool,
    /// The user clicked the Remember box in this dialog (its state is a choice, not a default).
    remember_touched: bool,
    auto_sync: bool,
    remembered_loaded: bool,
    /// A passphrase is stored for this profile as far as this dialog knows (loaded or saved here).
    remembered_before: Remembered,
    /// The passphrase of the last check came from the store and was not edited: if the sync
    /// file rejects it, the message names it as the remembered one.
    attempt_from_remembered: bool,
    auto_sync_pending: bool,
    pass_from_remembered: bool,
    target: TargetKind,
    inspected_path: Option<String>,
    inspecting_path: Option<String>,
    pending_check: bool,
    stage: SyncStage,
    plan: Option<Arc<SyncPlan>>,
    preview_entered_at: Option<std::time::Instant>,
    key_notes: Vec<String>,
    active_passphrase: Zeroizing<String>,
    error: Option<(String, bool)>,
    op_gen: u64,
    inspect_gen: u64,
    _inspect_task: Option<gpui::Task<()>>,
    scroll: ScrollHandle,
    focus: FocusHandle,
    kdf: KdfParams,
    _subs: Vec<Subscription>,
}

impl EventEmitter<AppRequest> for SyncDialog {}

impl Focusable for SyncDialog {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Drop for SyncDialog {
    fn drop(&mut self) {
        self.active_passphrase = Zeroizing::new(String::new());
    }
}

impl SyncDialog {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let temporary = is_sync_disabled(cx);
        let init_settings = crate::app::settings(cx);
        let init_path = sync_path_of(&init_settings);
        let init_auto_sync = sync_auto_sync_of(&init_settings);
        let path_field = cx.new(|cx| {
            let mut f = TextField::new("sync-path", cx)
                .placeholder("Path to .nekosync file (OneDrive, iCloud, Dropbox, Syncthing, Git)")
                .with_text(&init_path);
            if temporary {
                f.set_enabled(false, cx);
            }
            f
        });
        let pass_field = cx.new(|cx| {
            let mut f = TextField::new("sync-passphrase", cx)
                .masked()
                .placeholder("Sync passphrase");
            if temporary {
                f.set_enabled(false, cx);
            }
            f
        });
        let confirm_field = cx.new(|cx| {
            let mut f = TextField::new("sync-passphrase-confirm", cx)
                .masked()
                .placeholder("Confirm sync passphrase");
            if temporary {
                f.set_enabled(false, cx);
            }
            f
        });

        let mut subs = Vec::new();
        subs.push(cx.subscribe_in(
            &path_field,
            window,
            |this, _f, ev: &FieldEvent, window, cx| match ev {
                FieldEvent::Changed => {
                    this.on_path_edited(window, cx);
                }
                FieldEvent::Submit => this.start_check(window, cx),
                FieldEvent::Cancel => this.close(cx),
            },
        ));
        subs.push(cx.subscribe_in(
            &pass_field,
            window,
            |this, _f, ev: &FieldEvent, window, cx| match ev {
                FieldEvent::Changed => {
                    this.pass_from_remembered = false;
                    this.error = None;
                    cx.notify();
                }
                FieldEvent::Submit => this.start_check(window, cx),
                FieldEvent::Cancel => this.close(cx),
            },
        ));
        subs.push(cx.subscribe_in(
            &confirm_field,
            window,
            |this, _f, ev: &FieldEvent, window, cx| match ev {
                FieldEvent::Changed => {
                    this.error = None;
                    cx.notify();
                }
                FieldEvent::Submit => this.start_check(window, cx),
                FieldEvent::Cancel => this.close(cx),
            },
        ));

        let kdf = if cfg!(test) {
            KdfParams::weak_for_tests()
        } else {
            KdfParams::default()
        };

        let mut dialog = Self {
            path_field,
            pass_field,
            confirm_field,
            temporary,
            include_secrets: false,
            remember_passphrase: false,
            remember_touched: false,
            auto_sync: init_auto_sync,
            remembered_loaded: false,
            remembered_before: Remembered::Unread,
            attempt_from_remembered: false,
            auto_sync_pending: false,
            pass_from_remembered: false,
            target: TargetKind::Empty,
            inspected_path: None,
            inspecting_path: None,
            pending_check: false,
            stage: SyncStage::Passphrase,
            plan: None,
            preview_entered_at: None,
            key_notes: Vec::new(),
            active_passphrase: Zeroizing::new(String::new()),
            error: None,
            op_gen: 0,
            inspect_gen: 0,
            _inspect_task: None,
            scroll: ScrollHandle::new(),
            focus: cx.focus_handle(),
            kdf,
            _subs: subs,
        };
        if !temporary {
            if init_path.is_empty() {
                dialog.path_field.update(cx, |f, _| f.focus(window));
            } else {
                dialog.pass_field.update(cx, |f, _| f.focus(window));
                dialog.inspect_now(window, cx);
            }
            dialog.load_remembered_passphrase(cx);
        }
        dialog
    }

    fn load_remembered_passphrase(&mut self, cx: &mut Context<Self>) {
        if self.temporary {
            return;
        }
        let Some(svc) = services(cx) else {
            return;
        };
        if state_dir_for(&svc).is_none() {
            return;
        }
        let op_gen = self.op_gen;
        let lock_tok = svc.store().lock_token();
        crate::app::bg(
            cx,
            move || read_remembered(&svc, lock_tok),
            move |this, r, cx| {
                if this.op_gen != op_gen || !matches!(this.stage, SyncStage::Passphrase) {
                    return;
                }
                match r {
                    // The lock moved on while this ran: what was read says nothing now.
                    RememberedRead::Stale => {}
                    RememberedRead::Absent => {
                        this.remembered_before = Remembered::No;
                        cx.notify();
                    }
                    RememberedRead::Unreadable(why) => {
                        this.remembered_before = Remembered::Unknown(why);
                        cx.notify();
                    }
                    RememberedRead::Found(secret, tok) => {
                        if !tok.is_current() {
                            return;
                        }
                        this.remember_passphrase = remembered_checkbox_on_load(
                            this.remember_passphrase,
                            this.remember_touched,
                        );
                        this.remembered_loaded = true;
                        this.remembered_before = Remembered::Yes;
                        // Never overwrite a passphrase the user already typed.
                        if this.pass_field.read(cx).text().is_empty() {
                            this.pass_from_remembered = true;
                            this.pass_field
                                .update(cx, |f, cx| f.set_text(secret.expose(), cx));
                            if matches!(this.target, TargetKind::NewFile)
                                && this.confirm_field.read(cx).text().is_empty()
                            {
                                this.confirm_field
                                    .update(cx, |f, cx| f.set_text(secret.expose(), cx));
                            }
                        }
                        cx.notify();
                    }
                }
            },
        );
    }

    fn clear_passphrases(&mut self, cx: &mut Context<Self>) {
        self.attempt_from_remembered = false;
        self.active_passphrase = Zeroizing::new(String::new());
        self.pass_field
            .update(cx, |f, cx| drop(Zeroizing::new(f.take_text(cx))));
        self.confirm_field
            .update(cx, |f, cx| drop(Zeroizing::new(f.take_text(cx))));
        self.remembered_loaded = false;
        self.pass_from_remembered = false;
    }

    pub fn vault_unlocked(&mut self, cx: &mut Context<Self>) {
        self.error = None;
        if matches!(self.stage, SyncStage::Failed { locked: true, .. }) {
            self.stage = SyncStage::Passphrase;
        }
        if self.pass_field.read(cx).text().is_empty() {
            self.load_remembered_passphrase(cx);
        }
        cx.notify();
    }

    pub fn vault_locked(&mut self, cx: &mut Context<Self>) {
        self.op_gen = self.op_gen.wrapping_add(1);
        self.pending_check = false;
        self.clear_passphrases(cx);
        if matches!(
            self.stage,
            SyncStage::Checking | SyncStage::Applying | SyncStage::Preview
        ) {
            self.plan = None;
            self.preview_entered_at = None;
            self.key_notes.clear();
            self.stage = SyncStage::Passphrase;
        }
        cx.notify();
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        if !can_close_dialog(&self.stage) {
            return;
        }
        self.op_gen = self.op_gen.wrapping_add(1);
        self.pending_check = false;
        self.clear_passphrases(cx);
        self.plan = None;
        self.preview_entered_at = None;
        cx.emit(AppRequest::CloseDialog);
    }

    fn on_path_edited(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.error = None;
        self.pending_check = false;
        self.inspected_path = None;
        self.inspecting_path = None;
        let empty = self.path_field.read(cx).text().trim().is_empty();
        self.target = if empty {
            TargetKind::Empty
        } else {
            TargetKind::Checking
        };
        self.inspect_gen = self.inspect_gen.wrapping_add(1);
        let g = self.inspect_gen;
        if empty {
            self._inspect_task = None;
        } else {
            self._inspect_task = Some(cx.spawn_in(window, async move |this, cx| {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(300))
                    .await;
                let _ = this.update_in(cx, |d, window, cx| {
                    if d.inspect_gen == g {
                        d.inspect_now(window, cx);
                    }
                });
            }));
        }
        cx.notify();
    }

    fn inspect_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self._inspect_task = None;
        self.inspect_gen = self.inspect_gen.wrapping_add(1);
        let g = self.inspect_gen;
        let path_str = self.path_field.read(cx).text().trim().to_string();
        if path_str.is_empty() {
            self.target = TargetKind::Empty;
            self.inspected_path = Some(String::new());
            self.inspecting_path = None;
            cx.notify();
            return;
        }
        self.target = TargetKind::Checking;
        self.inspecting_path = Some(path_str.clone());
        let path = PathBuf::from(&path_str);
        crate::app::bg_in(
            window,
            cx,
            move || inspect_target(&path),
            move |this, res, window, cx| {
                if this.inspect_gen != g {
                    return;
                }
                this.inspecting_path = None;
                this.inspected_path = Some(path_str);
                this.target = res;
                if matches!(this.target, TargetKind::NewFile)
                    && this.pass_from_remembered
                    && this.confirm_field.read(cx).text().is_empty()
                {
                    let remembered = Zeroizing::new(this.pass_field.read(cx).text().to_string());
                    if !remembered.is_empty() {
                        this.confirm_field
                            .update(cx, |f, cx| f.set_text(&remembered, cx));
                    }
                }
                if this.pending_check {
                    this.pending_check = false;
                    this.continue_check(window, cx);
                } else {
                    cx.notify();
                }
            },
        );
    }

    fn browse(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.temporary || matches!(self.stage, SyncStage::Checking | SyncStage::Applying) {
            return;
        }
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: true,
            multiple: false,
            prompt: Some("Choose sync file or folder".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await
                && let Some(p) = paths.into_iter().next()
            {
                let chosen = if p.is_dir() {
                    p.join("nekoterm.nekosync")
                } else {
                    p
                };
                let s = chosen.to_string_lossy().to_string();
                let _ = this.update_in(cx, |d, window, cx| {
                    d.path_field.update(cx, |f, cx| f.set_text(&s, cx));
                    d.error = None;
                    d.pending_check = false;
                    d.inspect_now(window, cx);
                });
            }
        })
        .detach();
    }

    fn start_check(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.stage, SyncStage::Checking | SyncStage::Applying) {
            return;
        }
        if self.temporary {
            self.error = Some(("Sync is disabled in temporary sessions.".into(), false));
            cx.notify();
            return;
        }
        let path_str = self.path_field.read(cx).text().trim().to_string();
        if path_str.is_empty() {
            self.error = Some(("Choose a sync file path first.".into(), false));
            cx.notify();
            return;
        }
        // Never validate before debounce/inspection completes for the current path, otherwise
        // pressing Enter within 300 ms could bypass NewFile passphrase length & confirm rules.
        if self._inspect_task.is_some()
            || matches!(self.target, TargetKind::Checking)
            || self.inspected_path.as_deref() != Some(path_str.as_str())
        {
            self.pending_check = true;
            if self.inspecting_path.as_deref() != Some(path_str.as_str()) {
                self.inspect_now(window, cx);
            }
            cx.notify();
            return;
        }
        self.continue_check(window, cx);
    }

    fn continue_check(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.stage, SyncStage::Checking | SyncStage::Applying) {
            return;
        }
        if self.temporary {
            self.error = Some(("Sync is disabled in temporary sessions.".into(), false));
            cx.notify();
            return;
        }
        let path_str = self.path_field.read(cx).text().trim().to_string();
        let pass = Zeroizing::new(self.pass_field.read(cx).text().to_string());
        let confirm = Zeroizing::new(self.confirm_field.read(cx).text().to_string());
        let is_new = matches!(self.target, TargetKind::NewFile);

        if let Err(msg) = validate_passphrase_inputs(&path_str, is_new, &pass, &confirm) {
            self.stage = SyncStage::Passphrase;
            self.error = Some((msg, false));
            cx.notify();
            return;
        }
        let Some(svc) = services(cx) else {
            self.stage = SyncStage::Passphrase;
            self.error = Some(("The data store is not open.".into(), false));
            cx.notify();
            return;
        };
        let Some(state_dir) = state_dir_for(&svc) else {
            self.stage = SyncStage::Passphrase;
            self.error = Some(("Sync is disabled in temporary sessions.".into(), false));
            cx.notify();
            return;
        };

        self.op_gen = self.op_gen.wrapping_add(1);
        let op_gen = self.op_gen;
        self.error = None;
        self.plan = None;
        self.preview_entered_at = None;
        self.key_notes.clear();
        self.active_passphrase = pass.clone();
        self.attempt_from_remembered = self.pass_from_remembered;
        self.stage = SyncStage::Checking;

        let path = PathBuf::from(&path_str);
        let include_secrets = self.include_secrets;
        let file_name = file_name_of(&path_str);
        let kdf = self.kdf;
        crate::app::bg_in(
            window,
            cx,
            move || {
                let sec = if include_secrets {
                    Some(open_secret_store(&svc)?)
                } else {
                    None
                };
                let plan = prepare_sync(
                    svc.store(),
                    &SyncOptions {
                        sync_path: &path,
                        state_dir: &state_dir,
                        passphrase: &pass,
                        include_secrets,
                        secret_store: sec.as_deref(),
                        kdf,
                    },
                )?;
                Ok::<_, SyncError>(plan)
            },
            move |this, res, _w, cx| {
                if this.op_gen != op_gen {
                    return;
                }
                match res {
                    Ok(plan) => {
                        this.enter_preview(plan, cx);
                    }
                    Err(e) => {
                        let (msg, locked, remote_changed) = describe_sync_error_for_file(
                            &e,
                            this.attempt_from_remembered,
                            file_name.as_deref(),
                        );
                        this.active_passphrase = Zeroizing::new(String::new());
                        if remote_changed {
                            this.inspected_path = None;
                            this.inspecting_path = None;
                            this.target = TargetKind::Checking;
                        }
                        this.stage = SyncStage::Failed {
                            message: msg.clone(),
                            locked,
                            remote_changed,
                        };
                        this.error = Some((msg, locked));
                    }
                }
                cx.notify();
            },
        );
        cx.notify();
    }

    fn enter_preview(&mut self, plan: SyncPlan, _cx: &mut Context<Self>) {
        self.key_notes = plan
            .keybindings_after()
            .as_ref()
            .map(keybinding_notes)
            .unwrap_or_default();
        self.plan = Some(Arc::new(plan));
        self.preview_entered_at = Some(std::time::Instant::now());
        self.stage = SyncStage::Preview;
    }

    fn start_apply(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.stage, SyncStage::Preview) {
            return;
        }
        let Some(plan) = self.plan.clone() else {
            return;
        };
        if plan.is_dangerous()
            && self.preview_entered_at.is_some_and(|t| {
                crate::confirm::confirm_click_in_grace(true, t, std::time::Instant::now())
            })
        {
            return;
        }
        let Some(svc) = services(cx) else {
            self.error = Some(("The data store is not open.".into(), false));
            cx.notify();
            return;
        };
        if self.temporary || state_dir_for(&svc).is_none() {
            self.error = Some(("Sync is disabled in temporary sessions.".into(), false));
            cx.notify();
            return;
        }
        let pass = self.active_passphrase.clone();
        if pass.is_empty() {
            self.stage = SyncStage::Passphrase;
            self.error = Some(("Enter your sync passphrase.".into(), false));
            cx.notify();
            return;
        }

        // Taken now, when the apply begins: the remember step checks it, so a lock during the apply is seen.
        let start_tok = svc.store().lock_token();
        let lock_tok = plan.include_secrets.then(|| start_tok.clone());
        self.op_gen = self.op_gen.wrapping_add(1);
        let op_gen = self.op_gen;
        self.stage = SyncStage::Applying;
        self.error = None;
        let run_seq = crate::window_hub::on_manual_sync_started(cx);
        let remember = self.remember_passphrase;
        let was_remembered = self.remembered_before;
        let touched = self.remember_touched;
        let path_str = plan.sync_path.to_string_lossy().to_string();
        let applied_path = path_str.clone();
        let file_name = file_name_of(&path_str);

        cx.spawn(async move |this, cx| {
            let res = cx
                .background_spawn(async move {
                    let sec = if plan.include_secrets {
                        Some(open_secret_store(&svc)?)
                    } else {
                        open_secret_store(&svc).ok()
                    };
                    let outcome = apply_sync(svc.store(), &plan, &pass, sec.as_deref(), lock_tok)?;
                    // Persist sync_path & prune stale shortcut trust records. A failed write is
                    // a warning on the Done step, not a silent "done".
                    let path_warning = record_applied_sync(svc.store(), &path_str);
                    let mut outcome = outcome;
                    outcome.warnings.extend(path_warning.clone());
                    // Optionally save or remove remembered sync passphrase in SecretStore.
                    let key = svc
                        .store()
                        .profile_id()
                        .ok()
                        .map(|pid| sync_passphrase_key(&pid));
                    let remembered = apply_remember(
                        sec.as_deref(),
                        start_tok.is_current(),
                        key.as_ref(),
                        remember,
                        was_remembered,
                        touched,
                        pass.as_str(),
                    );
                    let stamp = inspect_sync_header(Path::new(&path_str))
                        .ok()
                        .map(|(_, st)| (st.len, st.modified_ms));
                    Ok::<_, SyncError>((outcome, stamp, remembered, path_warning))
                })
                .await;
            let applied = res.is_ok();
            // The dialog only owns its own stage. Everything about the written data goes through
            // app-level state below, so it runs even when the dialog was reset or closed meanwhile.
            let dialog_current = this
                .update(cx, |this, cx| {
                    let current = this.op_gen == op_gen;
                    match &res {
                        Ok((outcome, _, remembered, _)) => {
                            // Describes the secret store, not the dialog: always follows the outcome.
                            this.remembered_before =
                                next_remembered_before(this.remembered_before, *remembered);
                            if current {
                                this.clear_passphrases(cx);
                                this.stage = SyncStage::Done(outcome.clone(), *remembered);
                            }
                        }
                        Err(e) if current => {
                            let (msg, locked, remote_changed) = describe_sync_error_for_file(
                                e,
                                this.attempt_from_remembered,
                                file_name.as_deref(),
                            );
                            if remote_changed {
                                this.inspected_path = None;
                                this.inspecting_path = None;
                                this.target = TargetKind::Checking;
                            } else {
                                this.clear_passphrases(cx);
                            }
                            this.stage = SyncStage::Failed {
                                message: msg.clone(),
                                locked,
                                remote_changed,
                            };
                            this.error = Some((msg, locked));
                        }
                        Err(_) => {}
                    }
                    cx.notify();
                    current
                })
                .unwrap_or(false);
            let fx = completion_effects(applied, dialog_current);
            if let Ok((outcome, stamp, remembered, path_warning)) = res {
                let _ = cx.update(|cx| {
                    // Applied: the updates the status bar and Settings were waiting on are in.
                    // (The next check says so again if the file is still newer.)
                    crate::sync_auto::update_waiting(cx, |w| w.applied(outcome.revision));
                    // The hub's helpers need the app runtime; without it (a dialog hosted
                    // outside the app, as in the gpui tests) there is nothing to record or
                    // refresh.
                    if !cx.has_global::<crate::window_hub::AppRuntime>() {
                        return;
                    }
                    if fx.notify_hub {
                        crate::window_hub::on_manual_sync_completed(
                            &applied_path,
                            run_seq,
                            outcome.revision,
                            stamp,
                            cx,
                        );
                    }
                    crate::window_hub::on_manual_sync_finished(cx);
                    if fx.refresh {
                        crate::window_hub::broadcast_bookmarks_changed(cx);
                        crate::window_hub::broadcast_layouts_changed(None, cx);
                        crate::window_hub::reload_all(true, None, cx);
                    }
                    if fx.toast {
                        let mut text = sync_toast_text(&outcome);
                        // The Done step shows the passphrase note; without it, say it here.
                        if !fx.update_dialog
                            && let Some(note) = remembered.notice()
                        {
                            text.push(' ');
                            text.push_str(&note);
                        }
                        // The Done step shows the path warning; without it, say it here.
                        let level = match path_warning.as_deref() {
                            Some(w) if !fx.update_dialog => {
                                text.push(' ');
                                text.push_str(w);
                                ToastLevel::Warning
                            }
                            _ => ToastLevel::Success,
                        };
                        crate::window_hub::toast_active(level, text, cx);
                    }
                });
            } else {
                let _ = cx.update(crate::window_hub::on_manual_sync_finished);
            }
        })
        .detach();
        cx.notify();
    }

    fn set_conflict(&mut self, idx: usize, choice: ConflictChoice, cx: &mut Context<Self>) {
        if let Some(plan) = self.plan.as_mut() {
            let plan = Arc::make_mut(plan);
            plan.set_conflict_resolution(idx, choice);
            self.key_notes = plan
                .keybindings_after()
                .as_ref()
                .map(keybinding_notes)
                .unwrap_or_default();
            cx.notify();
        }
    }

    fn set_all_conflicts(&mut self, choice: ConflictChoice, cx: &mut Context<Self>) {
        if let Some(plan) = self.plan.as_mut() {
            let plan = Arc::make_mut(plan);
            plan.set_all_conflicts(choice);
            self.key_notes = plan
                .keybindings_after()
                .as_ref()
                .map(keybinding_notes)
                .unwrap_or_default();
            cx.notify();
        }
    }

    fn back_to_passphrase(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.op_gen = self.op_gen.wrapping_add(1);
        self.pending_check = false;
        self.plan = None;
        self.preview_entered_at = None;
        self.key_notes.clear();
        self.error = None;
        self.active_passphrase = Zeroizing::new(String::new());
        self.stage = SyncStage::Passphrase;
        if matches!(self.target, TargetKind::Checking) && self.inspecting_path.is_none() {
            self.inspect_now(window, cx);
        } else {
            cx.notify();
        }
    }

    fn toggle_auto_sync(&mut self, cx: &mut Context<Self>) {
        if !may_toggle_auto_sync(self.auto_sync_pending) {
            return;
        }
        let prev = self.auto_sync;
        let next = !prev;
        self.auto_sync_pending = true;
        self.auto_sync = next;
        cx.notify();
        let Some(svc) = services(cx) else {
            self.auto_sync = prev;
            self.auto_sync_pending = false;
            self.error = Some(("The data store is not open.".into(), false));
            cx.notify();
            return;
        };
        let op_gen = self.op_gen;
        crate::app::bg(
            cx,
            move || {
                let write = svc.store().update_settings(|st| {
                    if next {
                        st.extra.insert(SYNC_AUTO_SYNC_KEY.to_string(), true.into());
                    } else {
                        st.extra.remove(SYNC_AUTO_SYNC_KEY);
                    }
                });
                let settings = svc.store().settings().ok();
                (write.map(|_| ()), settings)
            },
            move |this, (write, settings), cx| {
                this.auto_sync_pending = false;
                // The shown value follows what the store holds, never the optimistic flip, even
                // when the dialog moved on to another step meanwhile.
                this.auto_sync = settled_auto_sync(
                    prev,
                    next,
                    write.is_ok(),
                    settings.as_ref().map(sync_auto_sync_of),
                );
                if let Err(e) = &write
                    && this.op_gen == op_gen
                {
                    this.error = Some((describe_store_error(e), false));
                }
                if let Some(settings) = settings {
                    crate::window_hub::update_settings_optimistic(Arc::new(settings), cx);
                    if write.is_ok() {
                        crate::window_hub::on_sync_auto_settings_changed(cx);
                    }
                }
                cx.notify();
            },
        );
    }
    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.stage, SyncStage::Preview)
            && self.plan.as_ref().is_some_and(|p| p.is_dangerous())
            && self.preview_entered_at.is_some_and(|t| {
                crate::confirm::key_in_grace(
                    true,
                    false,
                    &ev.keystroke.key,
                    t,
                    std::time::Instant::now(),
                )
            })
        {
            cx.stop_propagation();
            return;
        }
        if dialog_key(ev, window, cx) == Some(ModalKey::Cancel) {
            if can_close_dialog(&self.stage) {
                self.close(cx);
            }
            cx.stop_propagation();
        }
    }

    // ------------------------------------------------------------------ rendering

    fn render_passphrase_step(&mut self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let busy = matches!(self.stage, SyncStage::Checking);
        let disabled = self.temporary || busy;
        let is_new = matches!(self.target, TargetKind::NewFile);
        // No `w_full` on the column or the field holders: a percentage width under a parent whose width is
        // still being worked out leaves the box as wide as its content, and the fields then showed at
        // their 120 px minimum. Without it the column stretches its children to the dialog width.
        let mut col = div().vbox().gap(px(8.0));

        col = col
            .child(div().text_color(hsla(p.text_dim)).child(
                "Sync bookmarks, groups, profiles, themes, quick commands, layouts, pinned folders, and portable settings through an encrypted .nekosync file in OneDrive, iCloud Drive, Dropbox, Syncthing, or Git.",
            ));
        if self.temporary {
            col = col.child(message("Sync is disabled in temporary sessions.", p.warn));
        }
        col = col
            .child(div().text_size(px(T_SMALL)).child("Sync file"))
            .child(
                div()
                    .hbox_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .debug_selector(|| "sync-path-field".to_string())
                            .flex_1()
                            .min_w(px(0.0))
                            .child(self.path_field.clone()),
                    )
                    .child(
                        Btn::secondary("sync-dialog-browse", "Browse...", p)
                            .enabled(!disabled)
                            .on(cx.listener(|this, _e, window, cx| this.browse(window, cx))),
                    ),
            );

        match &self.target {
            TargetKind::Empty => {}
            TargetKind::Checking => {
                col = col.child(
                    div()
                        .text_size(px(T_SMALL))
                        .text_color(hsla(p.text_dim))
                        .child("Checking sync file..."),
                );
            }
            TargetKind::NewFile => {
                col = col.child(
                    div()
                        .text_size(px(T_SMALL))
                        .text_color(hsla(p.accent_fg))
                        .child("New sync file: choose a strong passphrase to encrypt it."),
                );
            }
            TargetKind::Existing(h) => {
                let age = format_relative_age(h.updated_at_ms, nekoterm_store::util::now_ms());
                col = col.child(
                    div()
                        .text_size(px(T_SMALL))
                        .text_color(hsla(p.text_dim))
                        .child(format!(
                            "Existing sync file (revision {}, updated {age}).",
                            h.revision
                        )),
                );
            }
            TargetKind::Invalid(msg) => {
                col = col.child(message(message_text(msg), p.danger));
            }
        }

        col = col
            .child(div().text_size(px(T_SMALL)).child("Sync passphrase"))
            .child(
                div()
                    .debug_selector(|| "sync-pass-field".to_string())
                    .child(self.pass_field.clone()),
            );

        if is_new {
            col = col
                .child(div().text_size(px(T_SMALL)).child("Confirm passphrase"))
                .child(div().child(self.confirm_field.clone()));
        }

        col = col
            .child(checkbox(
                "sync-include-secrets",
                "Include saved passwords (encrypted with this passphrase; vault must be unlocked)",
                self.include_secrets,
                !disabled,
                p,
                cx.listener(|this, _e, _w, cx| {
                    if this.temporary {
                        return;
                    }
                    this.include_secrets = !this.include_secrets;
                    this.error = None;
                    cx.notify();
                }),
            ))
            .child(checkbox(
                "sync-remember-pass",
                "Remember sync passphrase in secret storage",
                self.remember_passphrase,
                !disabled,
                p,
                cx.listener(|this, _e, _w, cx| {
                    if this.temporary {
                        return;
                    }
                    this.remember_passphrase = !this.remember_passphrase;
                    this.remember_touched = true;
                    cx.notify();
                }),
            ));
        if let Some(note) = remembered_note(self.remembered_before) {
            col = col.child(
                div()
                    .pl(px(22.0))
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(p.text_dim))
                    .child(note),
            );
        }

        if !self.path_field.read(cx).text().trim().is_empty() {
            col = col
                .child(checkbox(
                    "sync-auto-sync",
                    "Automatically sync when files or settings change",
                    self.auto_sync,
                    !disabled && !self.auto_sync_pending,
                    p,
                    cx.listener(|this, _e, _w, cx| {
                        if this.temporary {
                            return;
                        }
                        this.toggle_auto_sync(cx);
                    }),
                ))
                .child(
                    div()
                        .pl(px(22.0))
                        .text_size(px(T_CAPTION))
                        .text_color(hsla(p.text_dim))
                        .child(
                            "Requires a remembered passphrase and unlocked secrets; pauses to review conflicts.",
                        ),
                );
        }

        col.into_any_element()
    }

    /// The error (or the working note) of the passphrase step. It sits below the scrolling body, next
    /// to the buttons, so it is on screen however long the form is: below the check boxes it was cut
    /// off, and "Check & preview" seemed to do nothing.
    fn render_status_line(&self, p: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        let busy = matches!(self.stage, SyncStage::Checking);
        let mut col = div()
            .debug_selector(|| "sync-status-line".to_string())
            .vbox()
            .flex_none()
            .gap(px(6.0))
            .pt(px(8.0))
            .pr(px(12.0));
        let mut any = false;
        if let Some((err, locked)) = &self.error {
            any = true;
            col = col.child(message(message_text(err), p.danger));
            if *locked {
                col = col.child(div().flex().child(
                    Btn::secondary("sync-unlock", "Unlock vault...", p).on(cx.listener(
                        |_this, _e, _w, cx| {
                            cx.emit(AppRequest::Open(DialogKind::Unlock {
                                reason: "Unlock the password vault to sync saved passwords.".into(),
                            }));
                        },
                    )),
                ));
            }
        }
        if busy {
            any = true;
            col = col.child(
                div()
                    .text_color(hsla(p.accent_fg))
                    .child("Decrypting and comparing changes..."),
            );
        }
        any.then(|| col.into_any_element())
    }

    fn render_preview_step(&mut self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let Some(plan) = &self.plan else {
            return div().into_any_element();
        };
        let applying = matches!(self.stage, SyncStage::Applying);
        let mut col = div().vbox().w_full().gap(px(8.0));

        let summary = format!(
            "Push: {}  ·  Pull: {}  ·  Delete local: {}  ·  Delete remote: {}  ·  Conflicts: {}",
            plan.push_count(),
            plan.pull_count(),
            plan.delete_local_count(),
            plan.delete_remote_count(),
            plan.conflict_count(),
        );
        col = col.child(
            div()
                .px(px(8.0))
                .py(px(6.0))
                .rounded(px(R_CONTROL))
                .border_1()
                .border_color(hsla(p.border))
                .bg(hsla(p.panel))
                .text_size(px(T_SMALL))
                .child(summary),
        );

        if plan.remote_had_secrets && !plan.include_secrets {
            col = col.child(message(
                "The remote sync file contains encrypted passwords, which will be preserved untouched because \"Include saved passwords\" is unchecked.",
                p.warn,
            ));
        }

        if !plan.risk_warnings.is_empty() {
            let mut risk_box = div()
                .vbox()
                .gap(px(4.0))
                .p(px(8.0))
                .rounded(px(R_CONTROL))
                .border_1()
                .border_color(hsla(p.danger))
                .bg(hsla(p.panel))
                .child(
                    div()
                        .text_size(px(T_SMALL))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(hsla(p.danger))
                        .child("Review before applying:"),
                );
            for w in &plan.risk_warnings {
                risk_box = risk_box.child(
                    div()
                        .text_size(px(T_SMALL))
                        .text_color(hsla(p.warn))
                        .child(display_text(w, 200)),
                );
            }
            col = col.child(risk_box);
        }

        if !plan.conflicts.is_empty() {
            let header = div()
                .hbox_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(T_BODY))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(format!("Conflicts ({})", plan.conflicts.len())),
                )
                .child(
                    div()
                        .flex()
                        .gap(px(6.0))
                        .child(
                            Btn::secondary("sync-all-local", "All local", p)
                                .enabled(!applying)
                                .on(cx.listener(|this, _e, _w, cx| {
                                    this.set_all_conflicts(ConflictChoice::KeepLocal, cx)
                                })),
                        )
                        .child(
                            Btn::secondary("sync-all-remote", "All remote", p)
                                .enabled(!applying)
                                .on(cx.listener(|this, _e, _w, cx| {
                                    this.set_all_conflicts(ConflictChoice::KeepRemote, cx)
                                })),
                        ),
                );
            col = col.child(header);

            let mut clist = div().vbox().gap(px(6.0));
            for (idx, c) in plan.conflicts.iter().enumerate() {
                // A password-only question decides the saved password and nothing else: the
                // title and other fields of the bookmark still merge.
                let (local_label, remote_label, kind_label) = if c.secret_only {
                    (
                        "Keep this computer's password",
                        "Keep the file's password",
                        "Saved password",
                    )
                } else {
                    ("Keep local", "Keep remote", c.kind.label())
                };
                let mut segs = vec![
                    segment(
                        ("c-loc", idx),
                        local_label,
                        c.resolution == ConflictChoice::KeepLocal,
                        p,
                        cx.listener(move |this, _e, _w, cx| {
                            this.set_conflict(idx, ConflictChoice::KeepLocal, cx)
                        }),
                    ),
                    segment(
                        ("c-rem", idx),
                        remote_label,
                        c.resolution == ConflictChoice::KeepRemote,
                        p,
                        cx.listener(move |this, _e, _w, cx| {
                            this.set_conflict(idx, ConflictChoice::KeepRemote, cx)
                        }),
                    ),
                ];
                if c.supports_keep_both() {
                    segs.push(segment(
                        ("c-both", idx),
                        "Keep both",
                        c.resolution == ConflictChoice::KeepBoth,
                        p,
                        cx.listener(move |this, _e, _w, cx| {
                            this.set_conflict(idx, ConflictChoice::KeepBoth, cx)
                        }),
                    ));
                }
                let row = div()
                    .p(px(8.0))
                    .rounded(px(R_CONTROL))
                    .border_1()
                    .border_color(hsla(p.border))
                    .bg(hsla(p.panel))
                    .vbox()
                    .gap(px(4.0))
                    .child(
                        div()
                            .flex_items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .truncate()
                                    .text_size(px(T_SMALL))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child(format!(
                                        "[{}] {}",
                                        kind_label,
                                        display_text(&c.label, 80)
                                    )),
                            )
                            .child(segmented_fit(("c-seg", idx), p, segs)),
                    )
                    .child(
                        div()
                            .text_size(px(T_CAPTION))
                            .text_color(hsla(p.text_dim))
                            .child(format!("Local: {}", display_text(&c.local_summary, 100))),
                    )
                    .child(
                        div()
                            .text_size(px(T_CAPTION))
                            .text_color(hsla(p.text_dim))
                            .child(format!("Remote: {}", display_text(&c.remote_summary, 100))),
                    );
                clist = clist.child(row);
            }
            col = col.child(clist);
        }

        if !plan.actions.is_empty() {
            col = col.child(
                div()
                    .text_size(px(T_BODY))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(format!("Changes ({})", plan.actions.len())),
            );
            let mut alist = div()
                .vbox()
                .gap(px(3.0))
                .p(px(6.0))
                .rounded(px(R_CONTROL))
                .border_1()
                .border_color(hsla(p.border))
                .bg(hsla(p.panel));
            for a in plan.actions.iter().take(200) {
                let (verb, color, kind, label) = match a {
                    SyncAction::PushToRemote { kind, label, .. } => {
                        ("push", p.accent_fg, kind.label(), label)
                    }
                    SyncAction::PullToLocal { kind, label, .. } => {
                        ("pull", p.ok, kind.label(), label)
                    }
                    SyncAction::DeleteLocal { kind, label, .. } => {
                        ("del local", p.danger, kind.label(), label)
                    }
                    SyncAction::DeleteRemote { kind, label, .. } => {
                        ("del remote", p.warn, kind.label(), label)
                    }
                };
                alist = alist.child(
                    div()
                        .flex_items_center()
                        .gap(px(8.0))
                        .text_size(px(T_SMALL))
                        .child(
                            div()
                                .w(px(76.0))
                                .flex_none()
                                .text_color(hsla(color))
                                .child(verb),
                        )
                        .child(
                            div()
                                .w(px(96.0))
                                .flex_none()
                                .text_color(hsla(p.text_dim))
                                .child(kind),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.0))
                                .truncate()
                                .child(display_text(label, 80)),
                        ),
                );
            }
            if plan.actions.len() > 200 {
                alist = alist.child(
                    div()
                        .text_size(px(T_CAPTION))
                        .text_color(hsla(p.text_dim))
                        .child(format!("... and {} more", plan.actions.len() - 200)),
                );
            }
            col = col.child(alist);
        } else if plan.conflicts.is_empty() {
            let status_msg = if plan.remote_doc_missing() {
                "Ready to initialize the remote sync file."
            } else if plan.secrets_push_count() > 0 || plan.secrets_pull_count() > 0 {
                "Saved passwords differ and will be synced."
            } else {
                "Everything is already in sync."
            };
            col = col.child(message(status_msg, p.ok));
        }

        if let Some(line) =
            nekoterm_store::sync::kept_deleted_line(plan.secrets_kept_deleted_count())
        {
            col = col.child(
                div()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.text_dim))
                    .child(line),
            );
        }

        if !self.key_notes.is_empty() {
            let mut notes = div().vbox().gap(px(2.0));
            for n in &self.key_notes {
                notes = notes.child(
                    div()
                        .text_size(px(T_CAPTION))
                        .text_color(hsla(p.warn))
                        .child(display_text(n, 200)),
                );
            }
            col = col.child(notes);
        }

        if applying {
            col = col.child(
                div()
                    .text_color(hsla(p.accent_fg))
                    .child("Applying sync changes..."),
            );
        }

        col.into_any_element()
    }

    fn render_done_step(
        &self,
        outcome: &SyncOutcome,
        remembered: &RememberOutcome,
        p: &Palette,
        _cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut col = div().vbox().w_full().gap(px(6.0));
        col = col.child(message(sync_toast_text(outcome), p.ok));
        if outcome.secrets_imported > 0 || outcome.secrets_exported > 0 {
            col = col.child(
                div()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.text_dim))
                    .child(format!(
                        "Secrets synced: {} imported, {} exported.",
                        outcome.secrets_imported, outcome.secrets_exported
                    )),
            );
        }
        if let Some(line) = nekoterm_store::sync::kept_deleted_line(outcome.secrets_kept_deleted) {
            col = col.child(
                div()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.text_dim))
                    .child(line),
            );
        }
        if outcome.quick_unreviewed > 0 {
            col = col.child(message(
                format!(
                    "{} quick command(s) came from sync and will ask for review before their first run.",
                    outcome.quick_unreviewed
                ),
                p.warn,
            ));
        }
        for w in &outcome.warnings {
            col = col.child(message(display_text(w, 200), p.warn));
        }
        if let Some(note) = remembered.notice() {
            col = col.child(message(note, p.warn));
        }
        col.into_any_element()
    }

    fn render_failed_step(
        &self,
        msg: &str,
        locked: bool,
        remote_changed: bool,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut col = div().vbox().w_full().gap(px(8.0));
        col = col.child(message(message_text(msg), p.danger));
        if locked {
            col = col.child(div().flex().child(
                Btn::secondary("sync-fail-unlock", "Unlock vault...", p).on(cx.listener(
                    |_this, _e, _w, cx| {
                        cx.emit(AppRequest::Open(DialogKind::Unlock {
                            reason: "Unlock the password vault to continue syncing.".into(),
                        }));
                    },
                )),
            ));
        }
        if remote_changed {
            col = col.child(
                div().flex().child(
                    Btn::primary("sync-reload-review", "Reload & review again", p)
                        .on(cx.listener(|this, _e, window, cx| this.start_check(window, cx))),
                ),
            );
        }
        col.into_any_element()
    }
}

trait PlanExt {
    fn remote_doc_missing(&self) -> bool;
}
impl PlanExt for SyncPlan {
    fn remote_doc_missing(&self) -> bool {
        self.remote_header.is_none()
    }
}

impl Render for SyncDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        for f in [&self.path_field, &self.pass_field, &self.confirm_field] {
            f.update(cx, |f, _| f.set_palette(p));
        }

        let step_body = match &self.stage {
            SyncStage::Passphrase | SyncStage::Checking => self.render_passphrase_step(&p, cx),
            SyncStage::Preview | SyncStage::Applying => self.render_preview_step(&p, cx),
            SyncStage::Done(outcome, remembered) => {
                self.render_done_step(outcome, remembered, &p, cx)
            }
            SyncStage::Failed {
                message,
                locked,
                remote_changed,
            } => self.render_failed_step(message, *locked, *remote_changed, &p, cx),
        };
        let scroll_body = scroll_container("sync-body-scroll", &self.scroll, &p)
            .debug_selector(|| "sync-body-scroll".to_string())
            .flex_1()
            .min_h_0()
            .w_full()
            .pr(px(12.0))
            .child(step_body);
        let status = match &self.stage {
            SyncStage::Passphrase | SyncStage::Checking => self.render_status_line(&p, cx),
            _ => None,
        };
        let body = match status {
            Some(status) => div()
                .vbox()
                .flex_1()
                .min_h_0()
                .w_full()
                .child(scroll_body)
                .child(status)
                .into_any_element(),
            None => scroll_body.into_any_element(),
        };

        let footer =
            match &self.stage {
                SyncStage::Passphrase | SyncStage::Checking => {
                    let busy = matches!(self.stage, SyncStage::Checking);
                    div()
                        .debug_selector(|| "sync-modal-footer".to_string())
                        .flex()
                        .justify_end()
                        .gap(px(8.0))
                        .child(
                            Btn::secondary("sync-cancel", "Cancel", &p)
                                .on(cx.listener(|this, _e, _w, cx| this.close(cx))),
                        )
                        .child(
                            Btn::primary(
                                "sync-check",
                                if busy {
                                    "Checking..."
                                } else {
                                    "Check & preview"
                                },
                                &p,
                            )
                            .enabled(!busy && !self.temporary)
                            .on(cx.listener(|this, _e, window, cx| this.start_check(window, cx))),
                        )
                        .into_any_element()
                }
                SyncStage::Preview | SyncStage::Applying => {
                    let applying = matches!(self.stage, SyncStage::Applying);
                    let has_changes = self.plan.as_ref().is_some_and(|pl| pl.has_changes());
                    let dangerous = self.plan.as_ref().is_some_and(|pl| pl.is_dangerous());
                    let mut f = div()
                        .debug_selector(|| "sync-modal-footer".to_string())
                        .flex()
                        .justify_between()
                        .gap(px(8.0))
                        .child(
                            Btn::secondary("sync-back", "Back", &p)
                                .enabled(!applying)
                                .on(cx.listener(|this, _e, window, cx| {
                                    this.back_to_passphrase(window, cx)
                                })),
                        );
                    let mut right = div().flex().gap(px(8.0)).child(
                        Btn::secondary("sync-cancel-preview", "Cancel", &p)
                            .enabled(!applying)
                            .on(cx.listener(|this, _e, _w, cx| this.close(cx))),
                    );
                    if has_changes {
                        right = right.child(button(
                            "sync-apply",
                            if applying {
                                "Applying..."
                            } else {
                                "Apply sync"
                            },
                            if dangerous {
                                ButtonKind::Danger
                            } else {
                                ButtonKind::Primary
                            },
                            !applying,
                            &p,
                            cx.listener(|this, _e, window, cx| this.start_apply(window, cx)),
                        ));
                    }
                    f = f.child(right);
                    f.into_any_element()
                }
                SyncStage::Done(..) => div()
                    .debug_selector(|| "sync-modal-footer".to_string())
                    .flex()
                    .justify_end()
                    .child(
                        Btn::primary("sync-done-close", "Done", &p)
                            .on(cx.listener(|this, _e, _w, cx| this.close(cx))),
                    )
                    .into_any_element(),
                SyncStage::Failed { .. } => div()
                    .debug_selector(|| "sync-modal-footer".to_string())
                    .flex()
                    .justify_between()
                    .gap(px(8.0))
                    .child(Btn::secondary("sync-fail-back", "Back", &p).on(
                        cx.listener(|this, _e, window, cx| this.back_to_passphrase(window, cx)),
                    ))
                    .child(
                        Btn::secondary("sync-fail-close", "Close", &p)
                            .on(cx.listener(|this, _e, _w, cx| this.close(cx))),
                    )
                    .into_any_element(),
            };

        dialog_root("sync-dialog-root", &self.focus, cx.listener(Self::on_key)).child(
            modal_frame(&p, window, "Encrypted Sync", 680.0, body, Some(footer))
                .debug_selector(|| "sync-modal-frame".to_string()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_synced_reads_the_newer_of_the_state_file_and_the_auto_sync_state() {
        use crate::sync_auto::LastSynced;
        let now = nekoterm_store::util::now_ms();
        let st = SyncStatus {
            device_id: "d".into(),
            sync_path: None,
            last_synced_revision: 3,
            last_synced_at_ms: now - 3_600_000 * 5,
        };
        let auto = LastSynced {
            revision: 5,
            at_ms: now - 60_000,
            note: None,
        };
        let line = last_synced_line(Some(&st), Some(&auto));
        assert!(line.contains("revision 5"), "{line}");
        assert!(!line.contains("revision 3"), "{line}");
        // Nothing from auto-sync: the state file's line.
        let line = last_synced_line(Some(&st), None);
        assert!(line.contains("revision 3"), "{line}");
        // A manual sync newer than the auto-sync state wins.
        let newer = SyncStatus {
            last_synced_revision: 6,
            last_synced_at_ms: now,
            ..st
        };
        let line = last_synced_line(Some(&newer), Some(&auto));
        assert!(line.contains("revision 6"), "{line}");
        // Neither knows anything.
        assert_eq!(last_synced_line(None, None), "Not synced yet.");
    }
    #[test]
    fn a_damaged_sync_file_says_so_with_its_name_and_not_the_parsers_text() {
        let e = SyncError::Damaged(
            "not a NekoTerm sync file: expected value at line 1 column 1".into(),
        );
        let (msg, locked, reload) = describe_sync_error_at(&e, Some("neko.nekosync"));
        assert!(
            msg.starts_with("The sync file is damaged or incomplete"),
            "{msg}"
        );
        assert!(msg.contains("neko.nekosync"), "{msg}");
        assert!(
            !msg.contains("line 1") && !msg.contains("expected value"),
            "{msg}"
        );
        assert!(!locked && !reload);
        // Without a name (the automatic sync) it is still the same sentence.
        let (plain, _, _) = describe_sync_error(&e);
        assert!(
            plain.starts_with("The sync file is damaged or incomplete."),
            "{plain}"
        );
        // The name is shown as text: control characters in it are removed like any other.
        let (msg, _, _) = describe_sync_error_at(&e, Some("a\u{202E}b\x07.nekosync"));
        assert!(!msg.contains('\u{202E}') && !msg.contains('\x07'), "{msg}");
        // The other file messages keep their own words.
        let (v, _, _) = describe_sync_error_at(
            &SyncError::InvalidFile("sync format version 9 is newer".into()),
            Some("x"),
        );
        assert!(v.contains("newer"), "{v}");
        assert_eq!(
            file_name_of("/tmp/cloud/neko.nekosync").as_deref(),
            Some("neko.nekosync")
        );
        assert_eq!(file_name_of("  "), None);
    }

    #[test]
    fn passphrase_validation_covers_empty_short_mismatch_and_existing() {
        assert!(validate_passphrase_inputs("", true, "longenough", "longenough").is_err());
        assert!(validate_passphrase_inputs("/tmp/a.nekosync", true, "", "").is_err());
        assert!(validate_passphrase_inputs("/tmp/a.nekosync", true, "short", "short").is_err());
        assert!(
            validate_passphrase_inputs("/tmp/a.nekosync", true, "longenough", "different").is_err()
        );
        assert!(
            validate_passphrase_inputs("/tmp/a.nekosync", true, "longenough", "longenough").is_ok()
        );
        // Existing files don't use confirm field.
        assert!(validate_passphrase_inputs("/tmp/a.nekosync", false, "pw", "").is_ok());
    }

    #[test]
    fn a_lock_during_the_apply_still_runs_the_bookkeeping_for_what_was_written() {
        let e = completion_effects(true, false);
        assert!(e.notify_hub, "hub must record our own write: {e:?}");
        assert!(e.refresh, "sidebar must reload: {e:?}");
        assert!(e.toast, "the sync must be announced: {e:?}");
        assert!(
            !e.update_dialog,
            "the reset dialog must stay as it is: {e:?}"
        );
    }

    #[test]
    fn a_normal_completion_runs_everything_and_a_failure_only_updates_the_dialog() {
        let ok = completion_effects(true, true);
        assert!(ok.notify_hub && ok.refresh && ok.toast && ok.update_dialog);
        let failed = completion_effects(false, true);
        assert_eq!(
            failed,
            CompletionEffects {
                update_dialog: true,
                ..Default::default()
            }
        );
        assert_eq!(
            completion_effects(false, false),
            CompletionEffects::default()
        );
    }

    #[test]
    fn remembered_state_follows_the_outcome_even_for_a_reset_dialog() {
        use Remembered::{No, Yes};
        assert_eq!(next_remembered_before(No, RememberOutcome::Saved), Yes);
        assert_eq!(next_remembered_before(Yes, RememberOutcome::Forgotten), No);
        assert_eq!(next_remembered_before(Yes, RememberOutcome::Unchanged), Yes);
        assert_eq!(
            next_remembered_before(No, RememberOutcome::NotSaved(RememberWhy::LockedDuringSync)),
            No
        );
        // A state that could not be read stays unknown until something settles it.
        let unknown = Remembered::Unknown(RememberWhy::VaultLocked);
        assert_eq!(
            next_remembered_before(unknown, RememberOutcome::Unchanged),
            unknown
        );
        assert_eq!(next_remembered_before(unknown, RememberOutcome::Saved), Yes);
    }

    /// The dialog does not say "not remembered" for a store it could not read, and a passphrase
    /// the sync file rejected is named as the remembered one.
    #[test]
    fn an_unreadable_store_is_not_reported_as_nothing_remembered() {
        let locked = Remembered::Unknown(RememberWhy::VaultLocked);
        assert_eq!(remembered_note(Remembered::No), None);
        assert_eq!(remembered_note(Remembered::Yes), None);
        assert_eq!(remembered_note(Remembered::Unread), None);
        let n = remembered_note(locked).expect("a note");
        assert!(n.contains("could not tell"), "{n}");
        assert!(n.contains("the vault is locked"), "{n}");
        // Unticking with an unknown state never tries to delete something it cannot see.
        let key = sync_passphrase_key("profile-test");
        let (_s, v, _) = vault_store();
        v.lock();
        assert_eq!(
            apply_remember(Some(&v), true, Some(&key), false, locked, false, PASS),
            RememberOutcome::Unchanged
        );
        // The same, readable now: a passphrase that is stored is not deleted by an apply the user
        // never touched the box for (an unticked box can just be the default of an unread store).
        let (_s, v, key) = vault_store();
        v.set(&key, &SecretString::new(PASS)).unwrap();
        for was in [Remembered::Unread, locked] {
            assert_eq!(
                apply_remember(Some(&v), true, Some(&key), false, was, false, PASS),
                RememberOutcome::Unchanged
            );
            assert_eq!(stored(&v, &key).as_deref(), Some(PASS), "{was:?}");
        }
        // Unticked on purpose with an unknown state: it is deleted, and a failed delete says the
        // passphrase may still be remembered.
        assert_eq!(
            apply_remember(
                Some(&FailingStore),
                true,
                Some(&key),
                false,
                locked,
                true,
                PASS
            ),
            RememberOutcome::MaybeNotForgotten(RememberWhy::Failed)
        );
        assert_eq!(
            apply_remember(Some(&v), true, Some(&key), false, locked, true, PASS),
            RememberOutcome::Forgotten
        );
        // Nothing there after all: the state becomes known.
        let out = apply_remember(Some(&v), true, Some(&key), false, locked, true, PASS);
        assert_eq!(out, RememberOutcome::NothingThere);
        assert_eq!(next_remembered_before(locked, out), Remembered::No);
        assert_eq!(
            apply_remember(
                Some(&v),
                true,
                Some(&key),
                false,
                Remembered::No,
                true,
                PASS
            ),
            RememberOutcome::Unchanged
        );
        assert!(
            RememberOutcome::MaybeNotForgotten(RememberWhy::Failed)
                .notice()
                .is_some_and(|n| n.contains("may still be remembered"))
        );
        let wrong = describe_sync_error_for_file(&SyncError::WrongPassphrase, true, None).0;
        assert!(
            wrong.starts_with("The remembered sync passphrase was rejected"),
            "{wrong}"
        );
        let typed = describe_sync_error_for_file(&SyncError::WrongPassphrase, false, None).0;
        assert!(typed.starts_with("Wrong sync passphrase"), "{typed}");
        let other = describe_sync_error_for_file(&SyncError::Tampered, true, None).0;
        assert_eq!(other, describe_sync_error(&SyncError::Tampered).0);
    }

    #[test]
    fn applying_stage_blocks_dialog_cancel() {
        assert!(can_close_dialog(&SyncStage::Passphrase));
        assert!(can_close_dialog(&SyncStage::Checking));
        assert!(can_close_dialog(&SyncStage::Preview));
        assert!(!can_close_dialog(&SyncStage::Applying));
        assert!(can_close_dialog(&SyncStage::Failed {
            message: "err".into(),
            locked: false,
            remote_changed: false,
        }));
    }

    // ---- "Remember passphrase" outcome ----

    use nekoterm_store::secrets::{BackendKind, SecretKey};
    use nekoterm_store::{Store, vault::Vault};

    const PASS: &str = "sync-pass-never-shown-9f3";

    fn vault_store() -> (Store, Vault, SecretKey) {
        let s = Store::open_in_memory().unwrap();
        let v = s.vault().with_params(KdfParams::weak_for_tests());
        v.init("master-pw").unwrap();
        let key = sync_passphrase_key("profile-test");
        (s, v, key)
    }

    fn stored(v: &Vault, key: &SecretKey) -> Option<String> {
        v.get(key).unwrap().map(|s| s.expose().to_string())
    }

    /// A store whose writes fail, to model a delete or save that errors.
    #[derive(Debug)]
    struct FailingStore;

    impl SecretStore for FailingStore {
        fn kind(&self) -> BackendKind {
            BackendKind::Keychain
        }
        fn state(&self) -> nekoterm_store::Result<BackendState> {
            Ok(BackendState::Ready)
        }
        fn set(&self, _: &SecretKey, _: &SecretString) -> nekoterm_store::Result<()> {
            Err(StoreError::Invalid("boom".into()))
        }
        fn get(&self, _: &SecretKey) -> nekoterm_store::Result<Option<SecretString>> {
            Ok(None)
        }
        fn delete(&self, _: &SecretKey) -> nekoterm_store::Result<bool> {
            Err(StoreError::Invalid("boom".into()))
        }
    }

    #[test]
    fn remember_saves_and_forgets_when_the_vault_is_ready() {
        let (_s, v, key) = vault_store();
        assert_eq!(
            apply_remember(
                Some(&v),
                true,
                Some(&key),
                true,
                Remembered::Yes,
                true,
                PASS
            ),
            RememberOutcome::Saved
        );
        assert_eq!(stored(&v, &key).as_deref(), Some(PASS));
        assert_eq!(
            apply_remember(
                Some(&v),
                true,
                Some(&key),
                false,
                Remembered::Yes,
                true,
                PASS
            ),
            RememberOutcome::Forgotten
        );
        assert_eq!(stored(&v, &key), None);
        assert_eq!(
            apply_remember(
                Some(&v),
                true,
                Some(&key),
                false,
                Remembered::Yes,
                true,
                PASS
            ),
            RememberOutcome::Unchanged,
            "nothing stored, nothing to forget"
        );
    }

    #[test]
    fn unticking_remember_on_a_locked_vault_reports_not_forgotten() {
        let (_s, v, key) = vault_store();
        v.set(&key, &SecretString::new(PASS)).unwrap();
        v.lock();
        let out = apply_remember(
            Some(&v),
            true,
            Some(&key),
            false,
            Remembered::Yes,
            true,
            PASS,
        );
        assert_eq!(out, RememberOutcome::NotForgotten(RememberWhy::VaultLocked));
        let note = out.notice().expect("a line for the Done step");
        assert!(note.contains("could not be removed"), "{note}");
        assert!(note.contains("vault is locked"), "{note}");
        assert!(!note.contains(PASS));
    }

    #[test]
    fn ticking_remember_on_a_locked_vault_reports_not_saved() {
        let (_s, v, key) = vault_store();
        v.lock();
        let out = apply_remember(
            Some(&v),
            true,
            Some(&key),
            true,
            Remembered::Yes,
            true,
            PASS,
        );
        assert_eq!(out, RememberOutcome::NotSaved(RememberWhy::VaultLocked));
        assert_eq!(
            out.notice().as_deref(),
            Some("The passphrase was not saved: the vault is locked.")
        );
    }

    #[test]
    fn a_stale_lock_token_leaves_the_store_alone_and_says_so() {
        let (_s, v, key) = vault_store();
        v.set(&key, &SecretString::new(PASS)).unwrap();
        let out = apply_remember(
            Some(&v),
            false,
            Some(&key),
            false,
            Remembered::Yes,
            true,
            PASS,
        );
        assert_eq!(
            out,
            RememberOutcome::NotForgotten(RememberWhy::LockedDuringSync)
        );
        assert_eq!(stored(&v, &key).as_deref(), Some(PASS), "left untouched");
        assert_eq!(
            apply_remember(
                Some(&v),
                false,
                Some(&key),
                true,
                Remembered::Yes,
                true,
                PASS
            ),
            RememberOutcome::NotSaved(RememberWhy::LockedDuringSync)
        );
    }

    #[test]
    fn a_failing_save_or_delete_is_reported_without_the_error_text() {
        let f = FailingStore;
        let key = sync_passphrase_key("profile-test");
        let del = apply_remember(
            Some(&f),
            true,
            Some(&key),
            false,
            Remembered::Yes,
            true,
            PASS,
        );
        assert_eq!(del, RememberOutcome::NotForgotten(RememberWhy::Failed));
        let save = apply_remember(
            Some(&f),
            true,
            Some(&key),
            true,
            Remembered::Yes,
            true,
            PASS,
        );
        assert_eq!(save, RememberOutcome::NotSaved(RememberWhy::Failed));
        for o in [del, save] {
            let note = o.notice().unwrap();
            assert!(!note.contains("boom") && !note.contains(PASS), "{note}");
        }
    }

    #[test]
    fn a_missing_store_or_key_is_reported_not_skipped() {
        let key = sync_passphrase_key("profile-test");
        assert_eq!(
            apply_remember(None, true, Some(&key), true, Remembered::Yes, true, PASS),
            RememberOutcome::NotSaved(RememberWhy::Unavailable)
        );
        let (_s, v, _) = vault_store();
        assert_eq!(
            apply_remember(Some(&v), true, None, false, Remembered::Yes, true, PASS),
            RememberOutcome::NotForgotten(RememberWhy::Unavailable)
        );
    }

    #[test]
    fn only_failed_outcomes_have_a_notice() {
        assert_eq!(RememberOutcome::Unchanged.notice(), None);
        assert_eq!(RememberOutcome::Saved.notice(), None);
        assert_eq!(RememberOutcome::Forgotten.notice(), None);
    }

    #[test]
    fn unticking_when_nothing_was_remembered_never_warns() {
        let key = sync_passphrase_key("profile-test");
        let (_s, v, _) = vault_store();
        v.lock();
        assert_eq!(
            apply_remember(
                Some(&v),
                true,
                Some(&key),
                false,
                Remembered::No,
                true,
                PASS
            ),
            RememberOutcome::Unchanged,
            "locked vault"
        );
        assert_eq!(
            apply_remember(None, true, Some(&key), false, Remembered::No, true, PASS),
            RememberOutcome::Unchanged,
            "store not opened"
        );
        assert_eq!(
            apply_remember(Some(&v), true, None, false, Remembered::No, true, PASS),
            RememberOutcome::Unchanged,
            "no profile id"
        );
        assert_eq!(
            apply_remember(
                Some(&FailingStore),
                true,
                Some(&key),
                false,
                Remembered::No,
                true,
                PASS
            ),
            RememberOutcome::Unchanged,
            "failing delete"
        );
        // Ticking still reports a failed save.
        assert_eq!(
            apply_remember(Some(&v), true, Some(&key), true, Remembered::No, true, PASS),
            RememberOutcome::NotSaved(RememberWhy::VaultLocked)
        );
    }

    #[test]
    fn a_lock_and_unlock_after_the_apply_started_makes_the_token_stale() {
        let (s, v, key) = vault_store();
        v.set(&key, &SecretString::new(PASS)).unwrap();
        let started = s.lock_token(); // taken when the apply begins
        v.lock();
        v.unlock("master-pw").unwrap();
        // Ready again, but the token from the start is stale.
        let out = apply_remember(
            Some(&v),
            started.is_current(),
            Some(&key),
            false,
            Remembered::Yes,
            true,
            PASS,
        );
        assert_eq!(
            out,
            RememberOutcome::NotForgotten(RememberWhy::LockedDuringSync)
        );
        assert_eq!(stored(&v, &key).as_deref(), Some(PASS));
    }

    #[test]
    fn sync_apply_reports_a_failed_path_write() {
        // The applied data is in; the write that remembers the file and prunes the shortcut
        // trust records failed: the Done step says so (and not the error text).
        let warn = bookkeeping_warning(&Err(StoreError::Invalid("secret-detail".into())))
            .expect("a failed write is reported");
        assert!(warn.contains("sync file"), "{warn}");
        assert!(!warn.contains("secret-detail"), "{warn}");
        assert_eq!(bookkeeping_warning(&Ok(Vec::new())), None);
    }

    #[test]
    fn the_applied_path_is_stored_and_reported_clean() {
        let s = Store::open_in_memory().unwrap();
        assert_eq!(record_applied_sync(&s, "/tmp/sync.neko"), None);
        let st = s.settings().unwrap();
        assert_eq!(
            st.extra.get(SYNC_PATH_KEY).and_then(|v| v.as_str()),
            Some("/tmp/sync.neko")
        );
    }

    #[test]
    fn auto_sync_toggle_is_ignored_while_a_write_is_in_flight() {
        assert!(may_toggle_auto_sync(false));
        assert!(!may_toggle_auto_sync(true));
    }

    // ---- auto-sync toggle ----

    #[test]
    fn failed_auto_sync_write_reverts_and_stored_value_wins() {
        // Write failed, stored value unreadable: back to the old value.
        assert!(!settled_auto_sync(false, true, false, None));
        assert!(settled_auto_sync(true, false, false, None));
        // Write failed but the store can be read: the store decides.
        assert!(!settled_auto_sync(false, true, false, Some(false)));
        // Write succeeded: stored value, else the requested one.
        assert!(settled_auto_sync(false, true, true, Some(true)));
        assert!(settled_auto_sync(false, true, true, None));
        // Someone else changed it meanwhile: do not trust the optimistic flip.
        assert!(!settled_auto_sync(false, true, true, Some(false)));
    }

    #[test]
    fn remembered_load_respects_user_checkbox_choice() {
        assert!(remembered_checkbox_on_load(false, false));
        assert!(!remembered_checkbox_on_load(false, true));
        assert!(remembered_checkbox_on_load(true, true));
    }
}

#[cfg(all(test, not(windows)))]
mod gpui_tests {
    use super::*;
    use crate::ui::modal::backdrop;
    use gpui::{TestAppContext, VisualTestContext, size};
    use nekoterm_store::Store;
    use nekoterm_store::model::Bookmark;

    /// `prepare_sync` without secrets; panics on error.
    fn prep(
        store: &Store,
        file: &std::path::Path,
        dir: &std::path::Path,
        pass: &str,
    ) -> nekoterm_store::sync::SyncPlan {
        let opts = SyncOptions {
            sync_path: file,
            state_dir: dir,
            passphrase: pass,
            include_secrets: false,
            secret_store: None,
            kdf: KdfParams::weak_for_tests(),
        };
        prepare_sync(store, &opts).unwrap()
    }

    struct Host {
        dialog: Entity<SyncDialog>,
    }

    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .relative()
                .child(backdrop(self.dialog.clone(), 0))
        }
    }

    #[gpui::test]
    fn focus_handle_invariant_and_conflict_toggles(cx: &mut TestAppContext) {
        let tmp = tempfile::tempdir().unwrap();
        let sync_file = tmp.path().join("test.nekosync");
        let dir_a = tmp.path().join("state-a");
        let dir_b = tmp.path().join("state-b");

        let store_a = Store::open_in_memory().unwrap();
        let bm = store_a
            .create_bookmark(Bookmark::ssh("Server", "a.example", "u"))
            .unwrap();
        store_a.update_settings(|s| s.font_size = 16.0).unwrap();
        let p_a = prep(&store_a, &sync_file, &dir_a, "sync-pass-1");
        apply_sync(&store_a, &p_a, "sync-pass-1", None, None).unwrap();

        let store_b = Store::open_in_memory().unwrap();
        let mut bm_b = bm.clone();
        bm_b.title = "Server Local".into();
        store_b.create_bookmark(bm_b).unwrap();
        store_b.update_settings(|s| s.font_size = 18.0).unwrap();
        let plan_b = prep(&store_b, &sync_file, &dir_b, "sync-pass-1");

        let (host, vcx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
            let dialog = cx.new(|cx| SyncDialog::new(window, cx));
            Host { dialog }
        });
        vcx.simulate_resize(size(px(1000.0), px(640.0)));
        vcx.run_until_parked();

        let dialog = host.read_with(vcx, |h, _| h.dialog.clone());
        dialog.update(vcx, |d, cx| {
            // Focus invariant: dialog's focus_handle must be container `d.focus`, not a child field.
            let container_focus = d.focus_handle(cx);
            assert_eq!(container_focus, d.focus);
            assert_ne!(container_focus, d.path_field.read(cx).focus_handle(cx));
            assert_ne!(container_focus, d.pass_field.read(cx).focus_handle(cx));
            assert_ne!(container_focus, d.confirm_field.read(cx).focus_handle(cx));

            d.plan = Some(Arc::new(plan_b));
            d.stage = SyncStage::Preview;
            d.active_passphrase = Zeroizing::new("sync-pass-1".into());
            assert_eq!(d.plan.as_ref().unwrap().conflicts.len(), 2);

            // Toggle first conflict (bookmark) to KeepBoth, second (setting) ignores KeepBoth.
            let bm_idx = d
                .plan
                .as_ref()
                .unwrap()
                .conflicts
                .iter()
                .position(|c| c.kind == nekoterm_store::sync::SyncEntityKind::Bookmark)
                .unwrap();
            let set_idx = d
                .plan
                .as_ref()
                .unwrap()
                .conflicts
                .iter()
                .position(|c| c.kind == nekoterm_store::sync::SyncEntityKind::Setting)
                .unwrap();

            d.set_conflict(bm_idx, ConflictChoice::KeepBoth, cx);
            d.set_conflict(set_idx, ConflictChoice::KeepBoth, cx);
            assert_eq!(
                d.plan.as_ref().unwrap().conflicts[bm_idx].resolution,
                ConflictChoice::KeepBoth
            );
            assert_eq!(
                d.plan.as_ref().unwrap().conflicts[set_idx].resolution,
                ConflictChoice::KeepLocal
            );

            d.set_all_conflicts(ConflictChoice::KeepRemote, cx);
            assert_eq!(
                d.plan.as_ref().unwrap().conflicts[bm_idx].resolution,
                ConflictChoice::KeepRemote
            );
            assert_eq!(
                d.plan.as_ref().unwrap().conflicts[set_idx].resolution,
                ConflictChoice::KeepRemote
            );

            // Vault lock clears passphrases and exits Preview cleanly.
            d.vault_locked(cx);
            assert!(d.active_passphrase.is_empty());
            assert!(d.pass_field.read(cx).text().is_empty());
            assert!(matches!(d.stage, SyncStage::Passphrase));
            assert!(d.plan.is_none());
        });
    }

    #[gpui::test]
    fn dialog_stages_and_error_mappings_render_cleanly(cx: &mut TestAppContext) {
        let (_msg, locked, remote_changed) =
            describe_sync_error(&SyncError::RemoteChangedDuringReview);
        assert!(!locked);
        assert!(remote_changed);

        let (_msg, locked, remote_changed) =
            describe_sync_error(&SyncError::Store(StoreError::VaultLocked));
        assert!(locked);
        assert!(!remote_changed);

        let (wp_msg, locked, remote_changed) = describe_sync_error(&SyncError::WrongPassphrase);
        assert!(!locked);
        assert!(!remote_changed);
        assert!(!wp_msg.contains("secret"));

        let tmp = tempfile::tempdir().unwrap();
        let sync_file = tmp.path().join("stages.nekosync");
        let dir_a = tmp.path().join("state-a");
        let store_a = Store::open_in_memory().unwrap();
        store_a
            .create_bookmark(Bookmark::ssh("Alpha", "a.example", "u"))
            .unwrap();
        let plan = prep(&store_a, &sync_file, &dir_a, "sync-pass-1");

        let (host, vcx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
            let dialog = cx.new(|cx| SyncDialog::new(window, cx));
            Host { dialog }
        });
        vcx.simulate_resize(size(px(1000.0), px(640.0)));
        vcx.run_until_parked();

        let dialog = host.read_with(vcx, |h, _| h.dialog.clone());
        for stage in [
            SyncStage::Passphrase,
            SyncStage::Checking,
            SyncStage::Preview,
            SyncStage::Applying,
            SyncStage::Done(
                SyncOutcome {
                    revision: 3,
                    pushed: 2,
                    pulled: 1,
                    deleted_local: 0,
                    deleted_remote: 0,
                    conflicts_resolved: 1,
                    duplicated: 0,
                    secrets_imported: 0,
                    secrets_exported: 0,
                    secrets_kept_deleted: 0,
                    quick_unreviewed: 1,
                    remote_written: true,
                    warnings: vec!["one warning".into()],
                },
                RememberOutcome::Unchanged,
            ),
            SyncStage::Failed {
                message: "Vault is locked.".into(),
                locked: true,
                remote_changed: false,
            },
            SyncStage::Failed {
                message: "Remote changed during review.".into(),
                locked: false,
                remote_changed: true,
            },
        ] {
            let plan_clone = Arc::new(plan.clone());
            dialog.update(vcx, |d, cx| {
                d.plan = Some(plan_clone);
                d.stage = stage;
                cx.notify();
            });
            vcx.run_until_parked();
        }

        dialog.update_in(vcx, |d, window, cx| {
            d.stage = SyncStage::Failed {
                message: "Vault is locked.".into(),
                locked: true,
                remote_changed: false,
            };
            d.vault_unlocked(cx);
            assert!(matches!(d.stage, SyncStage::Passphrase));

            d.stage = SyncStage::Failed {
                message: "Remote changed.".into(),
                locked: false,
                remote_changed: true,
            };
            d.back_to_passphrase(window, cx);
            assert!(matches!(d.stage, SyncStage::Passphrase));
            assert!(d.plan.is_none());
        });
    }

    #[gpui::test]
    fn temporary_store_has_no_state_dir_and_disables_sync_dialog(cx: &mut TestAppContext) {
        let mem_store = Store::open_in_memory().unwrap();
        let svc = Services::new(mem_store);
        assert_eq!(state_dir_for(&svc), None);

        let tmp_dir = tempfile::tempdir().unwrap();
        let disk_store = Store::open_in_dir(tmp_dir.path()).unwrap();
        let disk_svc = Services::new(disk_store);
        assert_eq!(state_dir_for(&disk_svc), Some(tmp_dir.path().to_path_buf()));

        cx.update(|cx| {
            cx.set_global(crate::app::TemporaryProfile);
            cx.set_global(svc);
        });
        let (host, vcx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
            let dialog = cx.new(|cx| SyncDialog::new(window, cx));
            Host { dialog }
        });
        vcx.run_until_parked();
        let dialog = host.read_with(vcx, |h, _| h.dialog.clone());
        dialog.update_in(vcx, |d, window, cx| {
            assert!(d.temporary);
            d.start_check(window, cx);
            assert!(matches!(d.stage, SyncStage::Passphrase));
            assert!(d.error.is_some());
        });
    }

    #[test]
    fn describe_sync_error_sanitizes_bidi_and_control_characters() {
        let crafted = SyncError::InvalidFile("bad\u{202E}file\x07\x1b[31mname".into());
        let (msg, _, _) = describe_sync_error(&crafted);
        assert!(!msg.contains('\u{202E}'));
        assert!(!msg.contains('\x07'));
        assert!(!msg.contains('\x1b'));
        assert!(msg.contains("badfile"));
    }

    #[gpui::test]
    fn start_apply_keeps_plan_intact_and_enforces_danger_grace(cx: &mut TestAppContext) {
        let tmp = tempfile::tempdir().unwrap();
        let sync_file = tmp.path().join("apply.nekosync");
        let dir_a = tmp.path().join("state-a");
        let dir_b = tmp.path().join("state-b");

        // Create a remote bookmark with ProxyCommand so plan.is_dangerous() == true.
        let store_a = Store::open_in_dir(&dir_a).unwrap();
        let mut bm = Bookmark::ssh("Risky", "risky.example", "ops");
        if let nekoterm_store::model::Session::Ssh(ref mut s) = bm.session {
            s.proxy = Some(nekoterm_store::model::Proxy::Command {
                command: "nc %h %p".into(),
            });
        }
        store_a.create_bookmark(bm).unwrap();
        let pa = prep(&store_a, &sync_file, &dir_a, "sync-pass-1");
        apply_sync(&store_a, &pa, "sync-pass-1", None, None).unwrap();

        let store_b = Store::open_in_dir(&dir_b).unwrap();
        let plan_b = prep(&store_b, &sync_file, &dir_b, "sync-pass-1");
        assert!(plan_b.is_dangerous());

        cx.update(|cx| cx.set_global(Services::new(store_b.clone())));
        let (host, vcx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
            let dialog = cx.new(|cx| SyncDialog::new(window, cx));
            Host { dialog }
        });
        vcx.simulate_resize(size(px(1000.0), px(640.0)));
        vcx.run_until_parked();

        let dialog = host.read_with(vcx, |h, _| h.dialog.clone());
        dialog.update_in(vcx, |d, window, cx| {
            d.active_passphrase = Zeroizing::new("sync-pass-1".into());
            d.enter_preview(plan_b, cx);
            // Within DANGER_GRACE (0ms elapsed), start_apply must be blocked!
            d.start_apply(window, cx);
            assert!(matches!(d.stage, SyncStage::Preview));
            assert!(d.plan.is_some());

            // Advance past DANGER_GRACE: start_apply enters Applying AND keeps self.plan Some!
            d.preview_entered_at = Some(
                std::time::Instant::now()
                    - crate::confirm::DANGER_GRACE
                    - std::time::Duration::from_millis(10),
            );
            d.start_apply(window, cx);
            assert!(matches!(d.stage, SyncStage::Applying));
            assert!(d.plan.is_some(), "SyncStage::Applying must keep self.plan");
            cx.notify();
        });
        vcx.update(|window, _| window.refresh());
        vcx.run_until_parked();
    }

    #[gpui::test]
    fn submitting_before_debounce_does_not_bypass_new_file_validation(cx: &mut TestAppContext) {
        let tmp = tempfile::tempdir().unwrap();
        let new_sync = tmp.path().join("brand-new.nekosync");
        let dir_a = tmp.path().join("state-a");
        let store_a = Store::open_in_dir(&dir_a).unwrap();
        cx.update(|cx| cx.set_global(Services::new(store_a)));

        let (host, vcx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
            let dialog = cx.new(|cx| SyncDialog::new(window, cx));
            Host { dialog }
        });
        vcx.run_until_parked();

        let dialog = host.read_with(vcx, |h, _| h.dialog.clone());
        dialog.update_in(vcx, |d, window, cx| {
            d.path_field.update(cx, |f, cx| {
                f.set_text(&new_sync.to_string_lossy(), cx);
            });
            d.on_path_edited(window, cx);
            // Type a too-short 3-char passphrase and submit IMMEDIATELY before 300ms debounce!
            d.pass_field.update(cx, |f, cx| f.set_text("abc", cx));
            d.start_check(window, cx);
            assert!(matches!(d.stage, SyncStage::Passphrase));
        });
        vcx.run_until_parked();
        dialog.read_with(vcx, |d, _| {
            assert!(matches!(d.target, TargetKind::NewFile));
            assert!(matches!(d.stage, SyncStage::Passphrase));
            assert!(d.error.is_some(), "short passphrase must be rejected");
            assert!(
                !new_sync.exists(),
                "must not create file with short passphrase"
            );
        });
    }

    #[gpui::test]
    fn twenty_conflicts_fit_and_scroll_inside_640x480_without_overflow(cx: &mut TestAppContext) {
        let tmp = tempfile::tempdir().unwrap();
        let sync_file = tmp.path().join("many.nekosync");
        let dir_a = tmp.path().join("state-a");
        let dir_b = tmp.path().join("state-b");

        let store_a = Store::open_in_memory().unwrap();
        let store_b = Store::open_in_memory().unwrap();
        for i in 0..20 {
            let mut bm = Bookmark::ssh(format!("Host {i}"), format!("h{i}.example"), "u");
            bm.description = "A".into();
            let bm = store_a.create_bookmark(bm).unwrap();
            let mut bm_b = bm.clone();
            bm_b.description = "B".into();
            store_b.create_bookmark(bm_b).unwrap();
        }
        let pa = prep(&store_a, &sync_file, &dir_a, "pw");
        apply_sync(&store_a, &pa, "pw", None, None).unwrap();

        let plan_b = prep(&store_b, &sync_file, &dir_b, "pw");
        assert_eq!(plan_b.conflicts.len(), 20);

        let (host, vcx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
            let dialog = cx.new(|cx| SyncDialog::new(window, cx));
            Host { dialog }
        });
        vcx.simulate_resize(size(px(640.0), px(480.0)));
        vcx.run_until_parked();

        let dialog = host.read_with(vcx, |h, _| h.dialog.clone());
        dialog.update(vcx, |d, cx| {
            d.enter_preview(plan_b, cx);
            cx.notify();
        });
        vcx.run_until_parked();
        vcx.update(|window, _| window.refresh());
        vcx.run_until_parked();

        let frame = vcx
            .debug_bounds("sync-modal-frame")
            .expect("frame laid out");
        let scroll = vcx
            .debug_bounds("sync-body-scroll")
            .expect("scroll laid out");
        let footer = vcx
            .debug_bounds("sync-modal-footer")
            .expect("footer laid out");
        assert!(
            frame.top() >= px(-0.5) && frame.bottom() <= px(480.5),
            "frame vertical overflow: {frame:?}"
        );
        assert!(
            frame.left() >= px(-0.5) && frame.right() <= px(640.5),
            "frame horizontal overflow: {frame:?}"
        );
        assert!(
            footer.bottom() <= frame.bottom() + px(0.5),
            "footer clipped: {footer:?} vs {frame:?}"
        );
        assert!(footer.size.height > px(20.0), "footer squeezed: {footer:?}");
        assert!(
            scroll.bottom() <= footer.top() + px(12.0),
            "scroll overlapped footer: {scroll:?} vs {footer:?}"
        );
    }

    #[gpui::test]
    fn b7_remote_changed_clears_inspected_path_and_enforces_new_file_validation_on_reload(
        cx: &mut TestAppContext,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let sync_file = tmp.path().join("b7.nekosync");
        let dir_a = tmp.path().join("state-a");
        let dir_b = tmp.path().join("state-b");

        let store_a = Store::open_in_dir(&dir_a).unwrap();
        store_a
            .create_bookmark(Bookmark::ssh("Alpha", "a.example", "u"))
            .unwrap();
        let pa = prep(&store_a, &sync_file, &dir_a, "pw");
        apply_sync(&store_a, &pa, "pw", None, None).unwrap();

        let store_b = Store::open_in_dir(&dir_b).unwrap();
        let plan_b = prep(&store_b, &sync_file, &dir_b, "pw");

        cx.update(|cx| cx.set_global(Services::new(store_b)));
        let (host, vcx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
            let dialog = cx.new(|cx| SyncDialog::new(window, cx));
            Host { dialog }
        });
        vcx.run_until_parked();

        let path_str = sync_file.to_string_lossy().to_string();
        let dialog = host.read_with(vcx, |h, _| h.dialog.clone());
        dialog.update_in(vcx, |d, window, cx| {
            d.path_field.update(cx, |f, cx| f.set_text(&path_str, cx));
            d.pass_field.update(cx, |f, cx| f.set_text("pw", cx));
            d.inspect_now(window, cx);
        });
        vcx.run_until_parked();

        dialog.update_in(vcx, |d, window, cx| {
            assert!(matches!(d.target, TargetKind::Existing(_)));
            assert_eq!(d.inspected_path.as_deref(), Some(path_str.as_str()));
            d.active_passphrase = Zeroizing::new("pw".into());
            d.enter_preview(plan_b, cx);
            d.preview_entered_at = Some(
                std::time::Instant::now()
                    - crate::confirm::DANGER_GRACE
                    - std::time::Duration::from_millis(10),
            );
            // Delete remote file before start_apply -> apply_sync fails with RemoteChangedDuringReview!
            std::fs::remove_file(&sync_file).unwrap();
            d.start_apply(window, cx);
        });
        vcx.run_until_parked();

        dialog.read_with(vcx, |d, _| {
            assert!(
                matches!(
                    d.stage,
                    SyncStage::Failed {
                        remote_changed: true,
                        ..
                    }
                ),
                "expected Failed {{ remote_changed: true }}, got {:?}",
                d.stage
            );
            assert!(
                d.inspected_path.is_none(),
                "remote_changed must clear inspected_path"
            );
            assert!(
                matches!(d.target, TargetKind::Checking),
                "remote_changed must reset target to TargetKind::Checking"
            );
        });

        // Clicking "Reload & review again" (start_check) must re-inspect the missing path as
        // NewFile and reject the short 2-char passphrase rather than creating a new file!
        dialog.update_in(vcx, |d, window, cx| {
            d.start_check(window, cx);
        });
        vcx.run_until_parked();

        dialog.read_with(vcx, |d, _| {
            assert!(matches!(d.target, TargetKind::NewFile));
            assert!(matches!(d.stage, SyncStage::Passphrase));
            assert!(d.error.is_some(), "short passphrase must be rejected");
            assert!(
                !sync_file.exists(),
                "must not recreate deleted sync file with short passphrase"
            );
        });
    }

    #[gpui::test]
    fn back_to_passphrase_retriggers_inspection_when_target_is_checking_without_inflight_task(
        cx: &mut TestAppContext,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let new_file = tmp.path().join("recheck.nekosync");
        let (host, vcx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
            let dialog = cx.new(|cx| SyncDialog::new(window, cx));
            Host { dialog }
        });
        vcx.run_until_parked();

        let path_str = new_file.to_string_lossy().to_string();
        let dialog = host.read_with(vcx, |h, _| h.dialog.clone());
        dialog.update_in(vcx, |d, window, cx| {
            d.path_field.update(cx, |f, cx| f.set_text(&path_str, cx));
            d.stage = SyncStage::Failed {
                message: "Remote changed.".into(),
                locked: false,
                remote_changed: true,
            };
            d.inspected_path = None;
            d.inspecting_path = None;
            d.target = TargetKind::Checking;
            d.pending_check = true;
            d.back_to_passphrase(window, cx);
            assert!(!d.pending_check);
            assert_eq!(d.inspecting_path.as_deref(), Some(path_str.as_str()));
        });
        vcx.run_until_parked();
        dialog.read_with(vcx, |d, _| {
            assert!(matches!(d.stage, SyncStage::Passphrase));
            assert!(matches!(d.target, TargetKind::NewFile));
            assert_eq!(d.inspected_path.as_deref(), Some(path_str.as_str()));
        });
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn the_error_line_is_on_screen_and_the_fields_use_the_dialog_width(cx: &mut TestAppContext) {
        let (host, vcx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
            let dialog = cx.new(|cx| SyncDialog::new(window, cx));
            Host { dialog }
        });
        vcx.simulate_resize(size(px(1000.0), px(480.0)));
        vcx.run_until_parked();
        let dialog = host.read_with(vcx, |h, _| h.dialog.clone());
        dialog.update(vcx, |d, cx| {
            d.target = TargetKind::NewFile;
            d.error = Some(("The two passphrases do not match.".into(), false));
            cx.notify();
        });
        vcx.run_until_parked();
        vcx.update(|window, _| window.refresh());
        vcx.run_until_parked();

        let frame = vcx.debug_bounds("sync-modal-frame").expect("frame");
        let footer = vcx.debug_bounds("sync-modal-footer").expect("footer");
        let status = vcx
            .debug_bounds("sync-status-line")
            .expect("the error line is drawn outside the scrolling form");
        assert!(
            status.top() >= frame.top() && status.bottom() <= footer.top() + px(0.5),
            "the error must sit between the form and the buttons: {status:?} vs {footer:?}"
        );
        for id in ["sync-path-field", "sync-pass-field"] {
            let f = vcx.debug_bounds(id).expect("field laid out");
            let want = if id == "sync-path-field" { 0.6 } else { 0.8 };
            assert!(
                f.size.width >= frame.size.width * want,
                "{id} is {:?} wide in a dialog {:?} wide",
                f.size.width,
                frame.size.width
            );
        }
    }
}
