//! Saved-password UI: create / unlock the master password, lock now, change it, list
//! which bookmarks have saved secrets, delete them, and reveal one only after the master
//! password was entered again. Every blocking call (Argon2, SQLite, keychain) runs through
//! `app::bg`; secrets live in zeroising types and are never logged or put in toasts.
#![allow(clippy::type_complexity)]

use crate::app::{
    AppRequest, ConfirmSpec, DialogKind, Services, bg, describe_store_error,
    describe_store_error_for, services,
};
use crate::ui::flex::LayoutExt;
use crate::ui::list::virtual_list;
use crate::ui::modal::{ModalKey, dialog_key, dialog_root, modal_frame};
use crate::ui::palette::{self, Palette, hsla};
use crate::ui::scale::{R_CONTROL, T_SMALL};
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::toast::ToastLevel;
use crate::ui::widgets::{Btn, message};
use gpui::{
    AnyElement, AppContext, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement, IntoElement, KeyDownEvent, ParentElement, Render, Styled, Subscription,
    UniformListScrollHandle, Window, div, px,
};
use nekoterm_store::Error as StoreError;
use nekoterm_store::secrets::{
    BackendKind, BackendState, SecretKey, SecretString, secret_keys_for_bookmark,
};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

// ------------------------------------------------------------------ pure helpers

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Strength {
    None,
    Weak,
    Fair,
    Good,
    Strong,
}

impl Strength {
    pub fn label(self) -> &'static str {
        match self {
            Strength::None => "",
            Strength::Weak => "Weak",
            Strength::Fair => "Fair",
            Strength::Good => "Good",
            Strength::Strong => "Strong",
        }
    }

    pub fn hint(self) -> &'static str {
        match self {
            Strength::None => "Choose a master password. It protects every saved password.",
            Strength::Weak => {
                "Too easy to guess. 8 characters is the minimum; 12 or more, ideally a few unrelated words, is much safer."
            }
            Strength::Fair => {
                "Acceptable, but longer is better. Add length or mix letters, digits and symbols."
            }
            Strength::Good => "Good. A longer passphrase would make it stronger still.",
            Strength::Strong => "Long and varied enough that guessing it is not practical.",
        }
    }

    /// Filled bars out of four.
    pub fn bars(self) -> usize {
        match self {
            Strength::None => 0,
            Strength::Weak => 1,
            Strength::Fair => 2,
            Strength::Good => 3,
            Strength::Strong => 4,
        }
    }
}

const COMMON: &[&str] = &[
    "password",
    "12345678",
    "123456789",
    "1234567890",
    "qwertyui",
    "qwerty123",
    "iloveyou",
    "11111111",
    "abc12345",
    "password1",
    "letmein1",
    "adminadmin",
    "welcome1",
    "passw0rd",
    "00000000",
    "administrator",
];

pub fn password_strength(pw: &str) -> Strength {
    if pw.is_empty() {
        return Strength::None;
    }
    let len = pw.chars().count();
    let lower = pw.chars().any(char::is_lowercase);
    let upper = pw.chars().any(char::is_uppercase);
    let digit = pw.chars().any(|c| c.is_ascii_digit());
    let other = pw.chars().any(|c| !c.is_alphanumeric());
    let classes = [lower, upper, digit, other].iter().filter(|b| **b).count();
    let folded = pw.to_lowercase();
    if len < 8 || COMMON.contains(&folded.as_str()) || (classes == 1 && len < 12) {
        return Strength::Weak;
    }
    if len >= 14 && classes >= 3 || len >= 20 {
        Strength::Strong
    } else if len >= 12 && classes >= 2 {
        Strength::Good
    } else {
        Strength::Fair
    }
}

/// What to add to the "master password changed" message when some saved data could not be
/// re-encrypted (it did not open before the change either, and stays unreadable). `titles` are
/// the bookmarks the damaged passwords belong to, as far as they could be found; no ids and no
/// secret values are shown.
fn unreadable_note(left: &[SecretKey], titles: &[String], internal: usize) -> String {
    let mut out = String::new();
    if !left.is_empty() {
        let n = left.len();
        let what = if n == 1 {
            "One saved password could not be re-encrypted (it was damaged) and stays unreadable"
                .to_string()
        } else {
            format!(
                "{n} saved passwords could not be re-encrypted (they were damaged) and stay unreadable"
            )
        };
        out.push(' ');
        out.push_str(&what);
        if !titles.is_empty() {
            let shown: Vec<String> = titles
                .iter()
                .take(5)
                .map(|t| format!("\"{}\"", crate::ui::display::display_text(t, 40)))
                .collect();
            out.push_str(&format!(": {}", shown.join(", ")));
            if titles.len() > 5 {
                out.push_str(&format!(" and {} more", titles.len() - 5));
            }
        }
        out.push_str(". Enter them again.");
    }
    if internal > 0 {
        out.push_str(&format!(
            " {internal} internal record(s) of the application were damaged too and stay unreadable."
        ));
    }
    out
}

/// What is wrong with a new master password, if anything.
pub fn master_password_error(pw: &str, confirm: &str) -> Option<String> {
    if pw.chars().count() < 8 {
        return Some("The master password needs at least 8 characters.".into());
    }
    if pw != confirm {
        return Some("The two entries do not match.".into());
    }
    None
}

/// The keychain backend has no app-level password to re-check, so revealing a saved secret needs an
/// explicit second step instead; the vault backend re-verifies the master password.
pub fn reveal_needs_confirmation(vault_backend: bool, already_confirmed: bool) -> bool {
    !vault_backend && !already_confirmed
}

/// Resolve the vault auto-lock idle duration from `minutes` (`0` means never).
/// When enabled (`minutes > 0`), `override_secs` (from `NEKOTERM_AUTOLOCK_SECONDS` in
/// `test-hooks` builds) replaces `minutes * 60`.
pub fn auto_lock_duration(minutes: u32, override_secs: Option<u64>) -> Option<Duration> {
    if minutes == 0 {
        return None;
    }
    let secs = override_secs
        .filter(|&s| s >= 1)
        .unwrap_or_else(|| u64::from(minutes) * 60);
    Some(Duration::from_secs(secs))
}

/// Whether the vault should lock now for a resolved idle duration. `None` means never.
pub fn auto_lock_due(last_activity: Instant, now: Instant, limit: Option<Duration>) -> bool {
    limit.is_some_and(|d| now.saturating_duration_since(last_activity) >= d)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VaultInfo {
    pub backend: BackendKind,
    pub initialised: bool,
    pub unlocked: bool,
}

/// BLOCKING. For the keychain `initialised` and `unlocked` are true.
pub fn probe_vault(services: &Services) -> Result<VaultInfo, StoreError> {
    let once = || -> Result<VaultInfo, StoreError> {
        let s = services.secret_store()?;
        // `state()` checks that the cached handle is still for the storage chosen in Settings
        // (BackendChanged otherwise). `kind()` alone does not, so without this a switch from the
        // keychain to the vault kept showing "kept in the system keychain" until a restart.
        let state = s.state()?;
        Ok(match s.kind() {
            BackendKind::Keychain => VaultInfo {
                backend: BackendKind::Keychain,
                initialised: true,
                unlocked: true,
            },
            BackendKind::Vault => match state {
                BackendState::Ready => VaultInfo {
                    backend: BackendKind::Vault,
                    initialised: true,
                    unlocked: true,
                },
                BackendState::Locked => VaultInfo {
                    backend: BackendKind::Vault,
                    initialised: true,
                    unlocked: false,
                },
                BackendState::NotInitialised => VaultInfo {
                    backend: BackendKind::Vault,
                    initialised: false,
                    unlocked: false,
                },
            },
        })
    };
    match once() {
        Err(StoreError::BackendChanged) => {
            services.forget_secret_store();
            once()
        }
        r => r,
    }
}

/// What the window says after the switch to the vault: where the old passwords are and how to
/// bring them over. The label is the real one in Settings > Security.
pub fn switched_to_vault_note(n: nekoterm_core::platform::KeychainNames) -> String {
    format!(
        "Now using the encrypted vault. Passwords already in {} stay there; move them with Settings > Security > \"Move N saved passwords to the encrypted vault\" once the vault exists.",
        n.store
    )
}

/// Human name of a secret slot.
pub fn slot_kind(slot: &str) -> &'static str {
    match slot {
        "password" => "password",
        "passphrase" => "key passphrase",
        "proxy.password" => "proxy password",
        s if s.starts_with("hop.") && s.ends_with(".password") => "jump host password",
        s if s.starts_with("hop.") && s.ends_with(".passphrase") => "jump host passphrase",
        _ => "secret",
    }
}

/// One bookmark with saved secrets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecretRow {
    pub owner: String,
    pub title: String,
    pub kinds: Vec<&'static str>,
    pub keys: Vec<SecretKey>,
    /// Keys whose secret will never be used as it is: saved for another address, or saved before
    /// this version recorded where it belongs (`nekoterm_store::binding`). Entering them again
    /// (in the bookmark editor) or deleting them fixes it.
    pub unusable: Vec<SecretKey>,
    /// Keys that could not be read at all (a stored value that does not open, a keychain item
    /// that fails). The row stays in the list and can still be deleted.
    pub unreadable: Vec<SecretKey>,
}

impl SecretRow {
    pub fn kinds_text(&self) -> String {
        self.kinds.join(", ")
    }

    /// The note shown next to a row that holds secrets which will not be used.
    pub fn unusable_note(&self) -> Option<String> {
        if !self.unreadable.is_empty() {
            return Some(match self.unreadable.len() {
                n if n == self.keys.len() => {
                    "cannot be read: delete it and enter it again".to_string()
                }
                n => format!("{n} cannot be read: delete it and enter it again"),
            });
        }
        match self.unusable.len() {
            0 => None,
            n if n == self.keys.len() => {
                Some("not used: other address, or not verified or changed since saved".to_string())
            }
            n => Some(format!(
                "{n} not used: other address, or not verified or changed since saved"
            )),
        }
    }
}

/// Is this error about one stored value (it does not open, or is malformed), not about the
/// store as a whole (locked, not answering, the vault key wrong: `WrongPassword` would be the
/// same for every row)? Only the first kind may mark one row.
pub fn is_row_error(e: &StoreError) -> bool {
    matches!(
        e,
        StoreError::Tampered | StoreError::Crypto(_) | StoreError::Invalid(_)
    )
}

/// Ask `read` about every key of every row: `Ok(true)` marks the key unusable, an error that is
/// about the one value ([`is_row_error`]) marks it unreadable and the scan goes on; any other
/// error ends the scan. Pure apart from `read`.
pub fn mark_rows(
    rows: &mut [SecretRow],
    mut read: impl FnMut(&SecretKey) -> Result<bool, StoreError>,
) -> Result<(), StoreError> {
    for row in rows {
        for k in &row.keys {
            match read(k) {
                Ok(true) => row.unusable.push(k.clone()),
                Ok(false) => {}
                Err(e) if is_row_error(&e) => row.unreadable.push(k.clone()),
                Err(e) => return Err(e),
            }
        }
    }
    Ok(())
}

/// Which of `candidates` a keychain holds: `exists` answers per key. A key whose read fails
/// for a reason about that one item is kept (it is there, and unreadable), so the row can be
/// listed and deleted; other errors end the scan.
pub fn keychain_keys(
    candidates: Vec<SecretKey>,
    mut exists: impl FnMut(&SecretKey) -> Result<bool, StoreError>,
) -> Result<Vec<SecretKey>, StoreError> {
    let mut keys = Vec::new();
    for k in candidates {
        match exists(&k) {
            Ok(true) => keys.push(k),
            Ok(false) => {}
            Err(e) if is_row_error(&e) => keys.push(k),
            Err(e) => return Err(e),
        }
    }
    Ok(keys)
}

/// Group stored keys by owner and name the owners. Pure.
pub fn rows_from_keys(keys: Vec<SecretKey>, titles: &BTreeMap<String, String>) -> Vec<SecretRow> {
    let mut by: BTreeMap<String, Vec<SecretKey>> = BTreeMap::new();
    for k in keys {
        by.entry(k.owner.clone()).or_default().push(k);
    }
    let mut rows: Vec<SecretRow> = by
        .into_iter()
        .map(|(owner, keys)| {
            let title = titles
                .get(&owner)
                .cloned()
                .unwrap_or_else(|| "(bookmark no longer exists)".to_string());
            let mut kinds: Vec<&'static str> = keys.iter().map(|k| slot_kind(&k.slot)).collect();
            kinds.dedup();
            SecretRow {
                owner,
                title,
                kinds,
                keys,
                unusable: Vec::new(),
                unreadable: Vec::new(),
            }
        })
        .collect();
    rows.sort_by(|a, b| {
        a.title
            .to_lowercase()
            .cmp(&b.title.to_lowercase())
            .then_with(|| a.owner.cmp(&b.owner))
    });
    rows
}

// --------------------------------------------------------------------- widgets

fn masked_field<T: 'static>(
    id: &'static str,
    placeholder: &str,
    cx: &mut Context<T>,
) -> Entity<TextField> {
    let ph = placeholder.to_string();
    cx.new(|cx| TextField::new(id, cx).masked().placeholder(ph))
}

fn strength_meter(s: Strength, p: &Palette) -> AnyElement {
    let color = match s {
        Strength::None => p.border,
        Strength::Weak => p.danger,
        Strength::Fair => p.warn,
        Strength::Good | Strength::Strong => p.ok,
    };
    let mut bars = div().flex().gap(px(3.0)).items_center();
    for i in 0..4 {
        bars = bars.child(
            div()
                .w(px(36.0))
                .h(px(5.0))
                .rounded(px(2.0))
                .bg(hsla(if i < s.bars() { color } else { p.border })),
        );
    }
    div()
        .vbox()
        .gap(px(2.0))
        .child(
            div().flex().gap(px(8.0)).items_center().child(bars).child(
                div()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(color))
                    .child(s.label()),
            ),
        )
        .child(
            div()
                .text_size(px(T_SMALL))
                .text_color(hsla(p.text_dim))
                .child(s.hint()),
        )
        .into_any_element()
}

fn services_or_error(cx: &gpui::App) -> Result<Services, String> {
    services(cx).ok_or_else(|| "The data store is not open.".to_string())
}

/// Keep the field subscriptions of a dialog in one place.
fn subscribe_field<D: 'static>(
    field: &Entity<TextField>,
    window: &mut Window,
    cx: &mut Context<D>,
    on_submit: fn(&mut D, &mut Window, &mut Context<D>),
    on_cancel: fn(&mut D, &mut Window, &mut Context<D>),
) -> Subscription {
    cx.subscribe_in(
        field,
        window,
        move |this, _f, ev: &FieldEvent, window, cx| match ev {
            FieldEvent::Submit => on_submit(this, window, cx),
            FieldEvent::Cancel => on_cancel(this, window, cx),
            FieldEvent::Changed => cx.notify(),
        },
    )
}

// ---------------------------------------------------------------- UnlockDialog

/// Why the Unlock dialog is open: one entry per thing waiting for the vault.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UnlockPurpose {
    /// A connection that needs the saved password of this bookmark.
    Use(String),
    /// A tab's "save this password" offer for this bookmark.
    Save(String),
}

/// The sentence at the top of the Unlock / Create dialog for what is waiting. `creating`: the
/// vault has no master password yet, so "unlock" would be the wrong word.
pub fn purposes_text(purposes: &[UnlockPurpose], creating: bool) -> String {
    let Some(first) = purposes.first() else {
        return String::new();
    };
    let lead = if creating {
        "Create a master password"
    } else {
        "Unlock the password vault"
    };
    let first = match first {
        UnlockPurpose::Use(t) => format!("{lead} to use the saved password for \"{t}\""),
        UnlockPurpose::Save(t) => format!("{lead} to save the password you just typed for \"{t}\""),
    };
    match purposes.len() {
        1 => format!("{first}."),
        n => format!(
            "{first}, and {} more {} waiting.",
            n - 1,
            if n == 2 { "thing is" } else { "things are" }
        ),
    }
}

/// The line above the password field. When the dialog already says what is waiting for the
/// unlock ("Unlock the password vault to use ..."), it is not said a second time.
fn unlock_instruction(already_explained: bool) -> Option<&'static str> {
    (!already_explained).then_some("Enter the master password to use saved passwords.")
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum UnlockPhase {
    Probing,
    Create,
    Unlock,
    Working,
    /// Nothing to do: keychain backend or already unlocked.
    NotNeeded(String),
    /// The probe failed.
    Broken(String),
}

fn is_retryable_keychain_error(e: &StoreError) -> bool {
    matches!(
        e,
        StoreError::KeychainNotAnswering
            | StoreError::KeychainNotRunning
            | StoreError::KeychainStillWaiting
            | StoreError::KeychainCancelled
    )
}

fn phase_after_probe_error(e: &StoreError) -> (UnlockPhase, bool) {
    (
        UnlockPhase::Broken(describe_store_error(e)),
        matches!(e, StoreError::Tampered),
    )
}

fn phase_after_submit_error(creating: bool, e: &StoreError) -> (UnlockPhase, Option<String>, bool) {
    let can_reset = matches!(e, StoreError::Tampered);
    match e {
        StoreError::WrongPassword => (
            UnlockPhase::Unlock,
            Some("Wrong master password.".to_string()),
            can_reset,
        ),
        StoreError::VaultAlreadyInitialised => (
            UnlockPhase::Unlock,
            Some(describe_store_error(e)),
            can_reset,
        ),
        // A lock (the idle timer, "Lock now") landed while the key was being derived: the vault
        // stays locked, so ask again instead of showing a dead end.
        StoreError::VaultLocked if !creating => (
            UnlockPhase::Unlock,
            Some(
                "The vault was locked while it was unlocking. Enter the master password again."
                    .to_string(),
            ),
            can_reset,
        ),
        // The vault was created, then locked before it could stay unlocked.
        StoreError::VaultLocked => (
            UnlockPhase::Unlock,
            Some(
                "The vault was created, then locked. Enter the master password to unlock it."
                    .to_string(),
            ),
            can_reset,
        ),
        StoreError::VaultNotInitialised => (
            UnlockPhase::Create,
            Some(describe_store_error(e)),
            can_reset,
        ),
        StoreError::Invalid(_) if creating => (
            UnlockPhase::Create,
            Some(describe_store_error(e)),
            can_reset,
        ),
        other => (
            UnlockPhase::Broken(describe_store_error(other)),
            None,
            can_reset,
        ),
    }
}

#[cfg(test)]
fn delete_row_keys(svc: &Services, keys: &[SecretKey]) -> Result<(), StoreError> {
    delete_row_keys_noting(svc, keys).map(|_| ())
}

/// [`delete_row_keys`], and the sentence for a copy that stayed in the system keychain (it is on the
/// pending list then, which the lasting status shows until Retry or Forget).
pub(crate) fn delete_row_keys_noting(
    svc: &Services,
    keys: &[SecretKey],
) -> Result<Option<String>, StoreError> {
    // Copies in the keychain this profile saved (they have a binding record, which the delete
    // below forgets): taken out of the keychain too when it may hold some, whichever backend
    // the row was listed from.
    let proven = svc.store().keys_with_binding(keys)?;
    let delete_all = || -> Result<(), StoreError> {
        let s = svc.secret_store()?;
        for k in keys {
            svc.store().delete_secret(&*s, k)?;
        }
        Ok(())
    };
    let r = match delete_all() {
        Err(StoreError::BackendChanged) => {
            svc.forget_secret_store();
            delete_all()
        }
        r => r,
    };
    let mut warning = None;
    if r.is_ok() {
        let purge = svc.store().keychain_keys_of_deleted(keys, &proven);
        if let Err(e) = svc.store().purge_keychain_keys(&purge) {
            eprintln!("nekoterm: a deleted password stayed in the system keychain: {e}");
            // Retry and Forget exist only for copies that are on the pending list: a store error
            // may have kept the key off it.
            let pending = svc.store().keychain_purge_pending();
            let queued = purge.iter().any(|k| pending.contains(k));
            warning = Some(purge_failed_text(&describe_store_error(&e), queued));
        }
    }
    r.map(|()| warning)
}

/// What the person is told when a deleted password could not be removed from the system keychain.
fn purge_failed_text(why: &str, queued: bool) -> String {
    let next = if queued {
        "Settings > Security has Retry and Forget."
    } else {
        "It was not queued for another try, so it stays in the keychain until removed there."
    };
    format!(
        "The password was deleted here, but a copy could not be removed from the system keychain ({why}). {next}"
    )
}

pub struct UnlockDialog {
    reason: String,
    /// What is waiting (when the queue opened this dialog); takes the place of `reason`.
    purposes: Vec<UnlockPurpose>,
    phase: UnlockPhase,
    error: Option<String>,
    /// Offer "Reset vault" (forgotten password / damaged data).
    can_reset: bool,
    pw: Entity<TextField>,
    confirm: Entity<TextField>,
    focus: FocusHandle,
    _subs: Vec<Subscription>,
}

impl EventEmitter<AppRequest> for UnlockDialog {}

impl Focusable for UnlockDialog {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl UnlockDialog {
    pub fn new(reason: String, window: &mut Window, cx: &mut Context<Self>) -> UnlockDialog {
        let pw = masked_field("unlock-pw", "Master password", cx);
        let confirm = masked_field("unlock-confirm", "Repeat the master password", cx);
        let subs = vec![
            subscribe_field(&pw, window, cx, Self::submit, Self::cancel),
            subscribe_field(&confirm, window, cx, Self::submit, Self::cancel),
        ];
        let mut d = UnlockDialog {
            reason,
            purposes: Vec::new(),
            phase: UnlockPhase::Probing,
            error: None,
            can_reset: false,
            pw,
            confirm,
            focus: cx.focus_handle(),
            _subs: subs,
        };
        d.probe(window, cx);
        d
    }

    fn cancel(&mut self, _w: &mut Window, cx: &mut Context<Self>) {
        cx.emit(AppRequest::CloseDialog);
    }

    /// What is waiting for this dialog now (the root keeps it in step with its queue).
    pub fn set_purposes(&mut self, purposes: Vec<UnlockPurpose>, cx: &mut Context<Self>) {
        if self.purposes != purposes {
            self.purposes = purposes;
            cx.notify();
        }
    }

    fn probe(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let svc = match services_or_error(cx) {
            Ok(s) => s,
            Err(e) => {
                self.phase = UnlockPhase::Broken(e);
                return;
            }
        };
        self.phase = UnlockPhase::Probing;
        crate::app::bg_in(
            window,
            cx,
            move || probe_vault(&svc),
            |this, r, window, cx| {
                match r {
                    Ok(info) if info.backend == BackendKind::Keychain => {
                        this.phase = UnlockPhase::NotNeeded(format!(
                            "Your passwords are in {}; no master password is needed.",
                            nekoterm_core::platform::keychain_names().store
                        ));
                    }
                    Ok(info) if info.unlocked => {
                        this.phase =
                            UnlockPhase::NotNeeded("The vault is already unlocked.".into());
                        cx.emit(AppRequest::VaultUnlocked);
                    }
                    Ok(info) if !info.initialised => {
                        this.phase = UnlockPhase::Create;
                        this.pw.update(cx, |f, _| f.focus(window));
                    }
                    Ok(_) => {
                        this.phase = UnlockPhase::Unlock;
                        this.pw.update(cx, |f, _| f.focus(window));
                    }
                    Err(e) => {
                        let (phase, can_reset) = phase_after_probe_error(&e);
                        this.can_reset = can_reset;
                        this.error = None;
                        this.phase = phase;
                    }
                }
                cx.notify();
            },
        );
        cx.notify();
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let creating = match self.phase {
            UnlockPhase::Create => true,
            UnlockPhase::Unlock => false,
            _ => return,
        };
        let svc = match services_or_error(cx) {
            Ok(s) => s,
            Err(e) => {
                self.error = Some(e);
                cx.notify();
                return;
            }
        };
        let pw = Zeroizing::new(self.pw.read(cx).text().to_string());
        if creating {
            let confirm = Zeroizing::new(self.confirm.read(cx).text().to_string());
            if let Some(e) = master_password_error(&pw, &confirm) {
                self.error = Some(e);
                cx.notify();
                return;
            }
        } else if pw.is_empty() {
            self.error = Some("Enter the master password.".into());
            cx.notify();
            return;
        }
        // The text now lives only in `pw` (zeroised on drop); clear the fields.
        self.pw
            .update(cx, |f, cx| drop(Zeroizing::new(f.take_text(cx))));
        self.confirm
            .update(cx, |f, cx| drop(Zeroizing::new(f.take_text(cx))));
        self.error = None;
        self.phase = UnlockPhase::Working;
        crate::app::bg_in(
            window,
            cx,
            move || {
                let vault = svc.store().vault();
                let r = if creating {
                    vault.init(&pw)
                } else {
                    vault.unlock(&pw)
                };
                crate::alloc_tuning::trim();
                r
            },
            move |this, r, window, cx| {
                match r {
                    Ok(()) => {
                        cx.emit(AppRequest::VaultUnlocked);
                        cx.emit(AppRequest::CloseDialog);
                    }
                    Err(e) => {
                        let (phase, error, can_reset) = phase_after_submit_error(creating, &e);
                        this.can_reset = can_reset;
                        this.error = error;
                        let focus_pw = matches!(phase, UnlockPhase::Create | UnlockPhase::Unlock);
                        this.phase = phase;
                        if focus_pw {
                            this.pw.update(cx, |f, _| f.focus(window));
                        }
                    }
                }
                cx.notify();
            },
        );
        cx.notify();
    }

    fn ask_reset(&mut self, cx: &mut Context<Self>) {
        let me = cx.entity().downgrade();
        let then: Rc<dyn Fn(&mut Window, &mut gpui::App)> = Rc::new(move |window, cx| {
            if let Some(d) = me.upgrade() {
                d.update(cx, |d, cx| d.reset(window, cx));
            }
        });
        cx.emit(AppRequest::Open(DialogKind::Confirm(ConfirmSpec {
            title: "Reset the password vault?".into(),
            message: "This permanently deletes every saved password and key passphrase. Bookmarks are kept. This cannot be undone.".into(),
            confirm_label: "Delete saved passwords".into(),
            cancel_label: None,
            danger: true,
            starts_on_confirm: false,
            unattended: false,
            quiet_period: false,
            alt: None,
            details: Vec::new(),
            require_phrase: None,
            then,
        })));
    }

    fn reset(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Ok(svc) = services_or_error(cx) else {
            return;
        };
        self.phase = UnlockPhase::Working;
        crate::app::bg_in(
            window,
            cx,
            move || svc.store().vault().reset(),
            |this, r, window, cx| {
                match r {
                    Ok(()) => {
                        this.error = None;
                        this.can_reset = false;
                        this.phase = UnlockPhase::Create;
                        cx.emit(AppRequest::Toast(
                            ToastLevel::Info,
                            "The vault was reset. Create a new master password.".into(),
                        ));
                    }
                    Err(e) => {
                        this.error = Some(describe_store_error(&e));
                        this.phase = UnlockPhase::Unlock;
                    }
                }
                this.pw.update(cx, |f, _| f.focus(window));
                cx.notify();
            },
        );
        cx.notify();
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if dialog_key(ev, window, cx) == Some(ModalKey::Cancel) {
            cx.emit(AppRequest::CloseDialog);
            cx.stop_propagation();
        }
    }
}

impl Render for UnlockDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        for f in [&self.pw, &self.confirm] {
            f.update(cx, |f, _| f.set_palette(p));
        }
        let busy = matches!(self.phase, UnlockPhase::Working | UnlockPhase::Probing);
        let enabled = !busy;
        self.pw.update(cx, |f, cx| f.set_enabled(enabled, cx));
        self.confirm.update(cx, |f, cx| f.set_enabled(enabled, cx));
        let (title, footer_primary): (&str, Option<&str>) = match &self.phase {
            UnlockPhase::Create => ("Create master password", Some("Create")),
            UnlockPhase::Unlock => ("Unlock saved passwords", Some("Unlock")),
            _ => ("Saved passwords", None),
        };
        let mut body = div().vbox().gap(px(8.0));
        // "Unlock the vault to ..." is the wrong sentence for a dialog that creates the master password:
        // there, the explanation below the title says what the password is for.
        let creating = matches!(self.phase, UnlockPhase::Create);
        let why = if !self.purposes.is_empty() {
            purposes_text(&self.purposes, creating)
        } else if creating {
            String::new()
        } else {
            self.reason.clone()
        };
        let has_why = !why.is_empty();
        if has_why {
            body = body.child(div().text_color(hsla(p.text_dim)).child(why));
        }
        match &self.phase {
            UnlockPhase::Probing => body = body.child("Checking the password store..."),
            UnlockPhase::Working => {
                body = body.child(
                    div()
                        .text_color(hsla(p.accent_fg))
                        .child("Working... (deriving the key takes a moment)"),
                )
            }
            UnlockPhase::NotNeeded(t) | UnlockPhase::Broken(t) => body = body.child(t.clone()),
            UnlockPhase::Create => {
                let s = password_strength(self.pw.read(cx).text());
                body = body
                    .child("Saved passwords are encrypted with a master password that you enter once per session.")
                    .child(self.pw.clone())
                    .child(self.confirm.clone())
                    .child(strength_meter(s, &p))
                    .child(message("There is no way to recover a forgotten master password. If you lose it, saved passwords must be deleted.", p.warn));
            }
            UnlockPhase::Unlock => {
                if let Some(line) = unlock_instruction(has_why) {
                    body = body.child(line);
                }
                body = body.child(self.pw.clone());
            }
        }
        if matches!(
            self.phase,
            UnlockPhase::Unlock | UnlockPhase::Create | UnlockPhase::Working
        ) {
            // Reserve the error's room up front so the dialog keeps its size when a message appears.
            body = body.child(crate::ui::widgets::message_slot(
                self.error.as_ref().map(|e| (e.clone().into(), p.danger)),
                3,
            ));
        } else if let Some(e) = &self.error {
            body = body.child(message(e.clone(), p.danger));
        }
        let mut footer = div().flex().gap(px(8.0));
        if self.can_reset && !busy {
            footer = footer.child(
                Btn::danger("reset", "Reset vault...", &p)
                    .on(cx.listener(|this, _e, _w, cx| this.ask_reset(cx))),
            );
        }
        if self.error.is_some()
            && matches!(self.phase, UnlockPhase::Unlock | UnlockPhase::Create)
            && !busy
        {
            footer = footer.child(Btn::secondary("retry", "Try again", &p).on(cx.listener(
                |this, _e, window, cx| {
                    this.error = None;
                    this.pw.update(cx, |f, _| f.focus(window));
                    cx.notify();
                },
            )));
        }
        let cancel_label = if footer_primary.is_some() {
            "Cancel"
        } else {
            "Close"
        };
        footer = footer.child(
            Btn::secondary("cancel", cancel_label, &p)
                .on(cx.listener(|_t, _e, _w, cx| cx.emit(AppRequest::CloseDialog))),
        );
        if let Some(label) = footer_primary {
            footer = footer.child(
                Btn::primary("go", label, &p)
                    .enabled(!busy)
                    .on(cx.listener(|this, _e, window, cx| this.submit(window, cx))),
            );
        }
        dialog_root("unlock-dialog", &self.focus, cx.listener(Self::on_key)).child(modal_frame(
            &p,
            window,
            title,
            460.0,
            body.into_any_element(),
            Some(footer.into_any_element()),
        ))
    }
}

// ---------------------------------------------------------- SecretsManagerDialog

#[derive(Clone, Debug, PartialEq, Eq)]
enum Scan {
    Loading,
    /// The vault is locked: nothing is listed until it is unlocked.
    NeedUnlock,
    NoStore,
    Done,
    Failed(String),
}

enum Mode {
    Main,
    ChangePassword,
    /// Re-enter the master password (vault) or confirm (keychain) to reveal the secrets of `owner`.
    Reveal {
        owner: String,
    },
}

/// What a reveal decrypted. The items are in a lease (`nekoterm_store::lease`, invariant 1): a
/// lock wipes them at once and they are unreadable once the lock generation they were decrypted
/// under has passed, so a value that arrives after a lock is never shown. Owns the auto-hide
/// timer so dropping or replacing `revealed` always cancels the timer.
struct Revealed {
    owner: String,
    items: std::sync::Arc<nekoterm_store::lease::Leased<Vec<(&'static str, SecretString)>>>,
    shown: bool,
    _hide_task: gpui::Task<()>,
}

const ROW_H: f32 = 34.0;
/// The dialog body has one fixed height, so the dialog keeps its size and never re-centres or moves its buttons when
/// a panel (reveal, change master password: up to about 232 px) opens. The list has its natural height (its rows
/// and nothing more, so no blank band inside the frame) and gives room back to an open panel down to `LIST_MIN_H`
/// (two rows).
const BODY_H: f32 = 450.0;
const LIST_MIN_H: f32 = 72.0;
const REVEAL_SECS: u64 = 10;

/// Whether a completed scan should clear revealed secrets and active reveal/change panels:
/// whenever no unlocked rows are shown (`Scan::NeedUnlock`) or the active backend changed.
fn should_clear_secret_views_on_refresh(
    prev_backend: Option<BackendKind>,
    next_backend: BackendKind,
    has_rows: bool,
) -> bool {
    !has_rows || prev_backend.is_some_and(|prev| prev != next_backend)
}

/// The height of the list frame for `rows` rows: the rows and the 1 px frame, no spare room.
fn list_height(rows: usize) -> f32 {
    rows as f32 * ROW_H + 2.0
}

pub struct SecretsManagerDialog {
    info: Option<VaultInfo>,
    scan: Scan,
    rows: Vec<SecretRow>,
    mode: Mode,
    status: Option<(bool, String)>,
    /// The generation token of the active background change/reveal operation, if any.
    busy_op: Option<u64>,
    /// True while a background `change_master_password` call is still running, preventing a second
    /// concurrent re-encryption even if the panel was dismissed.
    change_in_flight: bool,
    /// Numbers background `refresh` / `retry_keychain` scans so stale scans are discarded.
    refresh_checks: crate::bg_image::Latest,
    /// Numbers foreground modal operations (change, reveal, cancel, lock) so stale completions
    /// cannot mutate a different mode or display a cancelled reveal.
    op_checks: crate::bg_image::Latest,
    /// Numbers row deletion operations separately from `op_checks` so deleting a row does not
    /// invalidate an in-flight change-password or reveal operation.
    delete_checks: crate::bg_image::Latest,
    /// The last scan failed because the system keychain did not answer: offer "Try again".
    keychain_silent: bool,
    /// Automatic choice not made yet and the keychain is silent: the built-in vault is in use for
    /// now. Shown as a notice with "Try again".
    auto_silent: bool,
    /// "Use a master password instead..." is writing the storage choice.
    switching: bool,
    revealed: Option<Revealed>,
    /// Keychain backend: the user has acknowledged that the OS session is the only protection.
    reveal_confirmed: bool,
    reveal_pw: Entity<TextField>,
    old_pw: Entity<TextField>,
    new_pw: Entity<TextField>,
    confirm_pw: Entity<TextField>,
    list: UniformListScrollHandle,
    focus: FocusHandle,
    _subs: Vec<Subscription>,
}

impl EventEmitter<AppRequest> for SecretsManagerDialog {}

impl Focusable for SecretsManagerDialog {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl SecretsManagerDialog {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> SecretsManagerDialog {
        let reveal_pw = masked_field("reveal-pw", "Master password", cx);
        let old_pw = masked_field("old-pw", "Current master password", cx);
        let new_pw = masked_field("new-pw", "New master password", cx);
        let confirm_pw = masked_field("confirm-pw", "Repeat the new master password", cx);
        let subs = vec![
            subscribe_field(&reveal_pw, window, cx, Self::do_reveal, Self::back),
            subscribe_field(&old_pw, window, cx, Self::do_change, Self::back),
            subscribe_field(&new_pw, window, cx, Self::do_change, Self::back),
            subscribe_field(&confirm_pw, window, cx, Self::do_change, Self::back),
        ];
        let mut d = SecretsManagerDialog {
            info: None,
            scan: Scan::Loading,
            rows: Vec::new(),
            mode: Mode::Main,
            status: None,
            busy_op: None,
            change_in_flight: false,
            refresh_checks: Default::default(),
            op_checks: Default::default(),
            delete_checks: Default::default(),
            keychain_silent: false,
            auto_silent: false,
            switching: false,
            revealed: None,
            reveal_confirmed: false,
            reveal_pw,
            old_pw,
            new_pw,
            confirm_pw,
            list: UniformListScrollHandle::new(),
            focus: cx.focus_handle(),
            _subs: subs,
        };
        d.refresh(cx);
        d
    }

    fn is_busy(&self) -> bool {
        self.busy_op
            .is_some_and(|tok| self.op_checks.is_current(tok))
    }

    fn clear_password_fields(&mut self, cx: &mut Context<Self>) {
        for f in [
            &self.reveal_pw,
            &self.old_pw,
            &self.new_pw,
            &self.confirm_pw,
        ] {
            f.update(cx, |f, cx| drop(Zeroizing::new(f.take_text(cx))));
        }
    }

    /// Clear any revealed secret, in-flight reveal/change panel, and entered master passwords.
    fn clear_active_secret_views(&mut self, cx: &mut Context<Self>) {
        self.op_checks.next();
        self.busy_op = None;
        self.drop_revealed();
        self.mode = Mode::Main;
        self.clear_password_fields(cx);
    }

    /// Return explicitly to the main list without ever closing the dialog.
    fn return_to_main(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.mode = Mode::Main;
        self.busy_op = None;
        self.status = None;
        self.clear_password_fields(cx);
        self.focus.focus(window);
        cx.notify();
    }

    /// The explicit "try again" after the system keychain did not answer. It closes the circuit
    /// breaker and asks the service whether it is alive with the non-prompting liveness call on a
    /// fresh bus connection (there is no probe otherwise when the keychain is the persisted
    /// choice); the cached handle is dropped and the list scanned again only if it answers. The
    /// `keyring` crate serialises its calls behind one process-wide lock that a stuck call
    /// keeps, which a new connection cannot free: while one is stuck the answer stays "not
    /// answering" and the message says to restart NekoTerm if the keychain was restarted.
    fn retry_keychain(&mut self, cx: &mut Context<Self>) {
        let Ok(svc) = services_or_error(cx) else {
            return;
        };
        let refresh_tok = self.refresh_checks.next();
        svc.forget_secret_store();
        self.scan = Scan::Loading;
        self.keychain_silent = false;
        self.auto_silent = false;
        bg(
            cx,
            move || {
                nekoterm_store::keychain::Keychain::retry_probe()
                    .map_err(|e| (describe_store_error_for(&svc, &e), e))
            },
            move |this, r, cx| {
                if !this.refresh_checks.is_current(refresh_tok) {
                    return;
                }
                match r {
                    Ok(()) => {
                        // It answers again: the next failure is worth telling the user about again.
                        crate::connect::flow::reset_keychain_note();
                        this.refresh(cx)
                    }
                    Err((msg, e)) => {
                        this.keychain_silent = is_retryable_keychain_error(&e);
                        this.scan = Scan::Failed(msg);
                        cx.notify();
                    }
                }
            },
        );
        cx.notify();
    }

    /// Probe the backend and rescan the saved secrets, in the background.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        let refresh_tok = self.refresh_checks.next();
        self.keychain_silent = false;
        self.auto_silent = false;
        let svc = match services_or_error(cx) {
            Ok(s) => s,
            Err(_) => {
                self.scan = Scan::NoStore;
                return;
            }
        };
        let lock_tok = svc.store().lock_token();
        self.scan = Scan::Loading;
        bg(
            cx,
            move || -> Result<(VaultInfo, Option<Vec<SecretRow>>, bool), (StoreError, String)> {
                let scan = || -> Result<(VaultInfo, Option<Vec<SecretRow>>, bool), StoreError> {
                    let info = probe_vault(&svc)?;
                    let auto_silent = svc.store().auto_choice_waiting_for_keychain();
                    if !info.unlocked {
                        return Ok((info, None, auto_silent));
                    }
                    let store = svc.store();
                    let titles: BTreeMap<String, String> = store
                        .list_summaries()?
                        .into_iter()
                        .map(|s| (s.id, s.title))
                        .collect();
                    let mut rows = match info.backend {
                        BackendKind::Vault => rows_from_keys(store.vault().list_keys()?, &titles),
                        BackendKind::Keychain => {
                            // Keychains cannot be listed: ask for every key a bookmark can have.
                            let secret = svc.secret_store()?;
                            let mut candidates = Vec::new();
                            for b in store.list_bookmarks()? {
                                candidates.extend(secret_keys_for_bookmark(&b));
                            }
                            let keys = keychain_keys(candidates, |k| Ok(secret.get(k)?.is_some()))?;
                            rows_from_keys(keys, &titles)
                        }
                    };
                    // Which of them would a connection actually use? The same check it makes.
                    let secret = svc.secret_store()?;
                    mark_rows(&mut rows, |k| {
                        Ok(matches!(
                            store.read_secret(&*secret, k, None)?,
                            nekoterm_store::SecretRead::Unbound
                                | nekoterm_store::SecretRead::Unrecorded
                        ))
                    })?;
                    Ok((info, Some(rows), auto_silent))
                };
                scan().map_err(|e| {
                    let msg = describe_store_error_for(&svc, &e);
                    (e, msg)
                })
            },
            move |this, r, cx| {
                if !this.refresh_checks.is_current(refresh_tok) {
                    return;
                }
                match r {
                    Ok((mut info, rows, auto_silent)) => {
                        this.auto_silent = auto_silent;
                        let prev_backend = this.info.map(|prev| prev.backend);
                        if info.backend == BackendKind::Vault
                            && rows.is_some()
                            && !lock_tok.is_current()
                        {
                            // The vault locked while the scan was running: never display the
                            // stale unlocked list.
                            info.unlocked = false;
                            this.info = Some(info);
                            this.rows.clear();
                            this.scan = Scan::NeedUnlock;
                            this.clear_active_secret_views(cx);
                        } else {
                            this.info = Some(info);
                            if should_clear_secret_views_on_refresh(
                                prev_backend,
                                info.backend,
                                rows.is_some(),
                            ) {
                                this.clear_active_secret_views(cx);
                            }
                            match rows {
                                Some(rows) => {
                                    this.rows = rows;
                                    this.scan = Scan::Done;
                                }
                                None => {
                                    this.rows.clear();
                                    this.scan = Scan::NeedUnlock;
                                }
                            }
                        }
                    }
                    Err((e, msg)) => {
                        this.keychain_silent = is_retryable_keychain_error(&e);
                        this.scan = Scan::Failed(msg);
                    }
                }
                cx.notify();
            },
        );
        cx.notify();
    }

    fn back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.mode {
            Mode::Main => cx.emit(AppRequest::CloseDialog),
            _ => {
                self.op_checks.next();
                self.return_to_main(window, cx);
            }
        }
    }

    fn lock_now(&mut self, cx: &mut Context<Self>) {
        if let Ok(svc) = services_or_error(cx) {
            svc.store().vault().lock();
        }
        self.delete_checks.next();
        self.clear_active_secret_views(cx);
        self.status = None;
        cx.emit(AppRequest::VaultLocked);
        cx.emit(AppRequest::Toast(
            ToastLevel::Info,
            "Saved passwords are locked.".into(),
        ));
        self.refresh(cx);
    }

    fn drop_revealed(&mut self) {
        self.revealed = None;
        self.reveal_confirmed = false;
    }

    /// The vault was locked (from anywhere): nothing decrypted stays on this dialog, and no
    /// half-entered master password or reveal step survives.
    pub fn vault_locked(&mut self, cx: &mut Context<Self>) {
        self.delete_checks.next();
        self.clear_active_secret_views(cx);
        self.status = None;
        self.refresh(cx);
    }

    /// "Use a master password instead...": the storage choice becomes the encrypted vault (the
    /// same write as Settings > Security > "Encrypted vault"), then the create-master-password
    /// step opens. Passwords already in the system keychain are not moved.
    fn use_master_password(&mut self, cx: &mut Context<Self>) {
        if crate::app::is_temporary(cx) {
            self.status = Some((
                false,
                "The temporary data folder always uses the in-memory vault; the storage cannot be changed.".into(),
            ));
            cx.notify();
            return;
        }
        if !crate::settings_ui::secrets_where::may_start_switch(self.switching) {
            return;
        }
        let svc = match services_or_error(cx) {
            Ok(s) => s,
            Err(e) => {
                self.status = Some((false, e));
                cx.notify();
                return;
            }
        };
        self.switching = true;
        self.clear_active_secret_views(cx);
        self.status = Some((true, "Switching to the encrypted vault...".into()));
        bg(
            cx,
            move || {
                svc.store()
                    .update_settings(|s| {
                        s.secret_backend = nekoterm_store::settings::SecretBackendChoice::Vault
                    })
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            },
            move |this, r, cx| {
                this.switching = false;
                match r {
                    Ok(()) => {
                        this.clear_active_secret_views(cx);
                        this.status = Some((
                            true,
                            switched_to_vault_note(nekoterm_core::platform::keychain_names()),
                        ));
                        // `refresh` probes again: the stale keychain handle is detected there.
                        this.refresh(cx);
                        this.open_unlock(cx);
                    }
                    Err(e) => {
                        this.status = Some((false, format!("Could not change the storage: {e}")));
                        cx.notify();
                    }
                }
            },
        );
        cx.notify();
    }

    fn open_unlock(&mut self, cx: &mut Context<Self>) {
        cx.emit(AppRequest::Open(DialogKind::Unlock {
            reason: String::new(),
        }));
    }

    /// Called by the root after the unlock dialog succeeded.
    pub fn vault_unlocked(&mut self, cx: &mut Context<Self>) {
        self.refresh(cx);
    }

    fn start_change(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.change_in_flight {
            return;
        }
        self.op_checks.next();
        self.busy_op = None;
        self.drop_revealed();
        self.clear_password_fields(cx);
        self.mode = Mode::ChangePassword;
        self.status = None;
        self.old_pw.update(cx, |f, _| f.focus(window));
        cx.notify();
    }

    fn do_change(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.mode, Mode::ChangePassword) || self.is_busy() || self.change_in_flight {
            return;
        }
        let Ok(svc) = services_or_error(cx) else {
            return;
        };
        let old = Zeroizing::new(self.old_pw.read(cx).text().to_string());
        let new = Zeroizing::new(self.new_pw.read(cx).text().to_string());
        let conf = Zeroizing::new(self.confirm_pw.read(cx).text().to_string());
        if old.is_empty() {
            self.status = Some((false, "Enter the current master password.".into()));
        } else if let Some(e) = master_password_error(&new, &conf) {
            self.status = Some((false, e));
        } else {
            let op_tok = self.op_checks.next();
            self.busy_op = Some(op_tok);
            self.change_in_flight = true;
            self.status = Some((true, "Working... (re-encrypting saved passwords)".into()));
            // The lock generation at the start: a lock that lands while the passwords are being
            // re-encrypted stands (the store keeps the vault locked), and the dialog says so.
            let token = svc.store().lock_token();
            crate::app::bg_in(
                window,
                cx,
                move || {
                    let r = svc
                        .store()
                        .vault()
                        .change_master_password_full(&old, &new)
                        .map(|(unlocked, rep)| {
                            let titles: Vec<String> = rep
                                .unreadable
                                .iter()
                                .filter_map(|k| svc.store().get_bookmark(&k.owner).ok())
                                .map(|b| b.title)
                                .collect();
                            (unlocked, rep, titles)
                        });
                    crate::alloc_tuning::trim();
                    r
                },
                move |this, r, window, cx| {
                    this.change_in_flight = false;
                    if this.busy_op == Some(op_tok) {
                        this.busy_op = None;
                    }
                    let same_op = this.op_checks.is_current(op_tok);
                    match r {
                        Ok((unlocked, left, titles)) if !unlocked || !token.is_current() => {
                            // The data is under the new password but the vault is locked: it was
                            // locked before the change was submitted, or meanwhile.
                            cx.emit(AppRequest::Toast(
                                ToastLevel::Info,
                                format!(
                                    "Master password changed. The vault is locked: unlock it with the new password.{}",
                                    unreadable_note(&left.unreadable, &titles, left.internal_unreadable)
                                ),
                            ));
                            if same_op {
                                this.return_to_main(window, cx);
                            }
                            this.refresh(cx);
                        }
                        Ok((_, left, titles)) => {
                            let level =
                                if left.unreadable.is_empty() && left.internal_unreadable == 0 {
                                    ToastLevel::Success
                                } else {
                                    ToastLevel::Warning
                                };
                            cx.emit(AppRequest::Toast(
                                level,
                                format!(
                                    "Master password changed.{}",
                                    unreadable_note(
                                        &left.unreadable,
                                        &titles,
                                        left.internal_unreadable
                                    )
                                ),
                            ));
                            if same_op {
                                this.return_to_main(window, cx);
                            }
                            this.refresh(cx);
                        }
                        Err(StoreError::WrongPassword) => {
                            if same_op {
                                this.status =
                                    Some((false, "The current master password is wrong.".into()));
                            }
                        }
                        Err(e) => {
                            if same_op {
                                this.status = Some((false, describe_store_error(&e)));
                            }
                        }
                    }
                    cx.notify();
                },
            );
        }
        cx.notify();
    }

    fn start_reveal(&mut self, owner: String, window: &mut Window, cx: &mut Context<Self>) {
        self.op_checks.next();
        self.busy_op = None;
        self.drop_revealed();
        self.clear_password_fields(cx);
        self.status = None;
        self.mode = Mode::Reveal { owner };
        if self.info.is_some_and(|i| i.backend == BackendKind::Vault) {
            self.reveal_pw.update(cx, |f, _| f.focus(window));
        }
        cx.notify();
    }

    fn do_reveal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Mode::Reveal { owner } = &self.mode else {
            return;
        };
        if self.is_busy() {
            return;
        }
        let owner = owner.clone();
        let Ok(svc) = services_or_error(cx) else {
            return;
        };
        let Some(row) = self.rows.iter().find(|r| r.owner == owner).cloned() else {
            return;
        };
        let vault = self.info.is_some_and(|i| i.backend == BackendKind::Vault);
        let pw = Zeroizing::new(if vault {
            self.reveal_pw.read(cx).text().to_string()
        } else {
            String::new()
        });
        if vault && pw.is_empty() {
            self.status = Some((
                false,
                "Enter the master password to reveal a saved password.".into(),
            ));
            cx.notify();
            return;
        }
        // The keychain has no app-level password to check: an explicit second step stands in for it.
        // The protection is the OS session (whoever is logged in can read the keychain), not NekoTerm.
        if reveal_needs_confirmation(vault, self.reveal_confirmed) {
            self.reveal_confirmed = true;
            self.status = Some((false, "Nothing protects this beyond your operating system login. Press the button again to show the password.".into()));
            cx.notify();
            return;
        }
        self.reveal_pw
            .update(cx, |f, cx| drop(Zeroizing::new(f.take_text(cx))));
        let op_tok = self.op_checks.next();
        self.busy_op = Some(op_tok);
        self.status = Some((true, "Checking...".into()));
        // Taken before anything is decrypted. The master password is only *checked* (never used to
        // unlock): a vault that was locked meanwhile stays locked and nothing is revealed.
        let token = svc.store().lock_token();
        let tk = token.clone();
        crate::app::bg_in(
            window,
            cx,
            move || -> Result<Vec<(&'static str, SecretString)>, StoreError> {
                if vault {
                    let r = svc.store().vault().verify_password(&pw);
                    crate::alloc_tuning::trim();
                    r?;
                }
                let s = svc.secret_store()?;
                let mut out = Vec::new();
                for k in &row.keys {
                    if let Some(v) = s.get(k)? {
                        out.push((slot_kind(&k.slot), v));
                    }
                }
                Ok(out)
            },
            move |this, r, window, cx| {
                if this.busy_op == Some(op_tok) {
                    this.busy_op = None;
                }
                if !this.op_checks.is_current(op_tok) {
                    cx.notify();
                    return;
                }
                let Some(svc) = services(cx) else { return };
                match r {
                    Ok(_) if !tk.is_current() => {
                        this.status = Some((
                            false,
                            "The vault was locked while this was being read. Nothing was revealed."
                                .into(),
                        ));
                    }
                    Ok(items) => {
                        this.mode = Mode::Main;
                        this.status = Some((true, format!("Shown for {REVEAL_SECS} seconds.")));
                        let items = svc.store().lease(token, items);
                        let hide_task = cx.spawn_in(window, async move |this, cx| {
                            cx.background_executor()
                                .timer(Duration::from_secs(REVEAL_SECS))
                                .await;
                            let _ = this.update(cx, |d, cx| {
                                d.revealed = None;
                                if d.op_checks.is_current(op_tok) {
                                    d.status = None;
                                }
                                cx.notify();
                            });
                        });
                        this.revealed = Some(Revealed {
                            owner,
                            items,
                            shown: false,
                            _hide_task: hide_task,
                        });
                    }
                    Err(StoreError::WrongPassword) => {
                        this.status =
                            Some((false, "Wrong master password. Nothing was revealed.".into()))
                    }
                    Err(e) => this.status = Some((false, describe_store_error(&e))),
                }
                cx.notify();
            },
        );
        cx.notify();
    }

    fn ask_delete(&mut self, owner: String, cx: &mut Context<Self>) {
        let Some(row) = self.rows.iter().find(|r| r.owner == owner).cloned() else {
            return;
        };
        let me = cx.entity().downgrade();
        let then: Rc<dyn Fn(&mut Window, &mut gpui::App)> = Rc::new(move |_window, cx| {
            if let Some(d) = me.upgrade() {
                let row = row.clone();
                d.update(cx, |d, cx| d.delete_row(row, cx));
            }
        });
        cx.emit(AppRequest::Open(DialogKind::Confirm(ConfirmSpec {
            title: "Delete saved passwords?".into(),
            message: format!("Delete the saved {} for \"{}\"? You will be asked for them again at the next login.", self.rows.iter().find(|r| r.owner == owner).map_or(String::new(), SecretRow::kinds_text), self.rows.iter().find(|r| r.owner == owner).map_or("", |r| r.title.as_str())),
            confirm_label: "Delete".into(),
            cancel_label: None,
            danger: true,
            starts_on_confirm: true,
            unattended: false,
            quiet_period: false,
            alt: None,
            details: Vec::new(),
            require_phrase: None,
            then,
        })));
    }

    fn delete_row(&mut self, row: SecretRow, cx: &mut Context<Self>) {
        let Ok(svc) = services_or_error(cx) else {
            return;
        };
        let del_tok = self.delete_checks.next();
        if self.revealed.as_ref().is_some_and(|r| r.owner == row.owner) {
            self.revealed = None;
        }
        if matches!(&self.mode, Mode::Reveal { owner } if owner == &row.owner) {
            self.op_checks.next();
            self.busy_op = None;
            self.mode = Mode::Main;
            self.status = None;
            self.clear_password_fields(cx);
        }
        bg(
            cx,
            move || delete_row_keys_noting(&svc, &row.keys),
            move |this, r, cx| {
                match r {
                    Ok(warning) => {
                        cx.emit(AppRequest::Toast(
                            if warning.is_some() {
                                ToastLevel::Warning
                            } else {
                                ToastLevel::Info
                            },
                            warning.unwrap_or_else(|| "Saved passwords deleted.".into()),
                        ));
                        this.refresh(cx);
                    }
                    Err(e) => {
                        if this.delete_checks.is_current(del_tok) {
                            this.status = Some((false, describe_store_error(&e)));
                        }
                    }
                }
                cx.notify();
            },
        );
    }

    fn rows_in(
        &mut self,
        range: std::ops::Range<usize>,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let p = palette::current(cx);
        let mut out = Vec::new();
        for ix in range {
            let Some(row) = self.rows.get(ix) else {
                continue;
            };
            let owner = row.owner.clone();
            let o2 = owner.clone();
            let reveal_ok = true;
            let unusable = !row.unusable.is_empty() || !row.unreadable.is_empty();
            let o3 = owner.clone();
            out.push(
                div()
                    .id(("secret-row", ix))
                    .w_full()
                    .h(px(ROW_H))
                    .px(px(8.0))
                    .flex_items_center()
                    .gap(px(8.0))
                    .border_b_1()
                    .border_color(hsla(p.border))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .vbox()
                            .child(div().truncate().child(row.title.clone()))
                            .children(row.unusable_note().map(|n| {
                                div()
                                    .truncate()
                                    .text_size(px(T_SMALL))
                                    .text_color(hsla(p.warn))
                                    .child(n)
                            })),
                    )
                    .child(
                        div()
                            .w(px(110.0))
                            .truncate()
                            .text_size(px(T_SMALL))
                            .text_color(hsla(p.text_dim))
                            .child(row.kinds_text()),
                    )
                    .children(unusable.then(|| {
                        // The way out of a "will not be used" row: open the connection, enter the password once more.
                        Btn::secondary(("edit-conn", ix), "Edit connection", &p).on(cx.listener(
                            move |_this, _e, _w, cx| {
                                cx.emit(AppRequest::Open(DialogKind::Editor(
                                    crate::app::EditTarget::Existing(o3.clone()),
                                )));
                            },
                        ))
                    }))
                    .child(
                        Btn::secondary(("reveal", ix), "Reveal", &p)
                            .enabled(reveal_ok)
                            .on(cx.listener(move |this, _e, window, cx| {
                                this.start_reveal(owner.clone(), window, cx)
                            })),
                    )
                    .child(
                        Btn::danger(("delete", ix), "Delete", &p)
                            .on(cx
                                .listener(move |this, _e, _w, cx| this.ask_delete(o2.clone(), cx))),
                    )
                    .into_any_element(),
            );
        }
        out
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if dialog_key(ev, window, cx) == Some(ModalKey::Cancel) {
            self.back(window, cx);
            cx.stop_propagation();
        }
    }

    fn status_line(&self, p: &Palette) -> Option<AnyElement> {
        // Always present (two lines tall) so a status message does not push the list around.
        Some(
            crate::ui::widgets::message_slot(
                self.status
                    .as_ref()
                    .map(|(ok, t)| (t.clone().into(), if *ok { p.text_dim } else { p.danger })),
                2,
            )
            .into_any_element(),
        )
    }
}

impl Render for SecretsManagerDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        for f in [
            &self.reveal_pw,
            &self.old_pw,
            &self.new_pw,
            &self.confirm_pw,
        ] {
            f.update(cx, |f, _| f.set_palette(p));
        }
        let info = self.info;
        let backend_text = match info {
            None => "Checking the password store...".to_string(),
            Some(i) if i.backend == BackendKind::Keychain => {
                crate::settings_ui::secrets_where::keychain_window_text(
                    nekoterm_core::platform::keychain_names(),
                )
            }
            Some(i) if !i.initialised => {
                "Saved passwords use the encrypted vault. No master password has been created yet."
                    .to_string()
            }
            Some(i) if i.unlocked => {
                "Saved passwords use the encrypted vault: unlocked.".to_string()
            }
            Some(_) => "Saved passwords use the encrypted vault: locked.".to_string(),
        };
        let mut body = div()
            .vbox()
            .gap(px(8.0))
            .h(px(BODY_H))
            .child(div().text_color(hsla(p.text)).child(backend_text));

        if matches!(info, Some(i) if i.backend == BackendKind::Keychain)
            && !crate::app::is_temporary(cx)
        {
            body = body.child(
                div().flex().gap(px(8.0)).child(
                    Btn::secondary(
                        "use-master-password",
                        "Use a master password instead...",
                        &p,
                    )
                    .enabled(crate::settings_ui::secrets_where::may_start_switch(
                        self.switching,
                    ))
                    .on(cx.listener(|this, _e, _w, cx| this.use_master_password(cx))),
                ),
            );
        }

        if matches!(info, Some(i) if i.backend == BackendKind::Vault) {
            body = body.child(message(
                crate::settings_ui::secrets_where::VAULT_PORTABILITY,
                p.text_dim,
            ));
            let i = info.unwrap_or(VaultInfo {
                backend: BackendKind::Vault,
                initialised: false,
                unlocked: false,
            });
            if !i.initialised && !crate::app::is_temporary(cx) {
                body = body.child(message(
                    crate::settings_ui::secrets_where::earlier_passwords_note(
                        nekoterm_core::platform::keychain_names(),
                    ),
                    p.text_dim,
                ));
            }
            let mut actions = div().flex().gap(px(8.0));
            if i.unlocked {
                actions = actions.child(
                    Btn::secondary("lock", "Lock now", &p)
                        .on(cx.listener(|this, _e, _w, cx| this.lock_now(cx))),
                );
                actions = actions.child(
                    Btn::secondary("change", "Change master password...", &p)
                        .enabled(matches!(self.mode, Mode::Main) && !self.change_in_flight)
                        .on(cx.listener(|this, _e, window, cx| this.start_change(window, cx))),
                );
            } else {
                let label = if i.initialised {
                    "Unlock..."
                } else {
                    "Create master password..."
                };
                actions = actions.child(
                    Btn::primary("unlock", label, &p)
                        .on(cx.listener(|this, _e, _w, cx| this.open_unlock(cx))),
                );
            }
            body = body.child(actions);
        }

        // The panel area (reveal, change password, revealed secret) sits under the list and takes its room from
        // the list (the body has a fixed height), so opening a panel moves nothing above it.
        let mut slot = div().vbox().flex_none().gap(px(6.0));
        match &self.mode {
            Mode::ChangePassword => {
                let s = password_strength(self.new_pw.read(cx).text());
                slot = slot
                    .child(
                        div()
                            .text_color(hsla(p.accent_fg))
                            .child("Change master password"),
                    )
                    .child(self.old_pw.clone())
                    .child(self.new_pw.clone())
                    .child(self.confirm_pw.clone())
                    .child(strength_meter(s, &p))
                    .child(
                        div()
                            .flex()
                            .gap(px(8.0))
                            .child(
                                Btn::secondary("chg-cancel", "Cancel", &p)
                                    .enabled(!self.is_busy())
                                    .on(cx.listener(|this, _e, window, cx| this.back(window, cx))),
                            )
                            .child(
                                Btn::primary("chg-go", "Change", &p)
                                    .enabled(!self.is_busy())
                                    .on(cx.listener(|this, _e, window, cx| {
                                        this.do_change(window, cx)
                                    })),
                            ),
                    );
            }
            Mode::Reveal { owner } => {
                let title = self
                    .rows
                    .iter()
                    .find(|r| &r.owner == owner)
                    .map_or("", |r| r.title.as_str())
                    .to_string();
                let vault = info.is_some_and(|i| i.backend == BackendKind::Vault);
                let mut panel = div()
                    .vbox()
                    .gap(px(6.0))
                    .p(px(8.0))
                    .border_1()
                    .border_color(hsla(p.warn))
                    .rounded(px(R_CONTROL))
                    .child(format!("Reveal the saved password for \"{title}\""));
                if vault {
                    panel = panel
                        .child("For safety, enter the master password again.")
                        .child(self.reveal_pw.clone());
                } else {
                    panel = panel.child(message("The system keychain hands the secret to NekoTerm without asking for a password: the only protection is your operating system login. It will be shown on screen for a few seconds.", p.warn));
                }
                panel = panel.child(
                    div()
                        .flex()
                        .gap(px(8.0))
                        .child(
                            Btn::secondary("rev-cancel", "Cancel", &p)
                                .enabled(!self.is_busy())
                                .on(cx.listener(|this, _e, window, cx| this.back(window, cx))),
                        )
                        .child(
                            Btn::primary(
                                "rev-go",
                                if !vault && self.reveal_confirmed {
                                    "Yes, show it"
                                } else {
                                    "Reveal"
                                },
                                &p,
                            )
                            .enabled(!self.is_busy())
                            .on(cx.listener(|this, _e, window, cx| this.do_reveal(window, cx))),
                        ),
                );
                slot = slot.child(panel);
            }
            Mode::Main => {}
        }

        if let Some(r) = &self.revealed {
            let title = self
                .rows
                .iter()
                .find(|x| x.owner == r.owner)
                .map_or("", |x| x.title.as_str())
                .to_string();
            let mut panel = div()
                .vbox()
                .gap(px(4.0))
                .p(px(8.0))
                .border_1()
                .border_color(hsla(p.accent))
                .rounded(px(R_CONTROL))
                .child(format!(
                    "Saved for \"{title}\" (hides itself after {REVEAL_SECS} seconds)"
                ));
            let shown_now = r.shown;
            let lines: Vec<(&'static str, String)> = r
                .items
                .with(|items| {
                    items
                        .iter()
                        .map(|(kind, secret)| {
                            (
                                *kind,
                                if shown_now {
                                    secret.expose().to_string()
                                } else {
                                    "\u{2022}".repeat(secret.expose().chars().count().min(32))
                                },
                            )
                        })
                        .collect()
                })
                .unwrap_or_default();
            for (kind, shown) in lines {
                panel = panel.child(
                    div()
                        .flex()
                        .gap(px(8.0))
                        .child(div().w(px(140.0)).text_color(hsla(p.text_dim)).child(kind))
                        .child(div().flex_1().child(shown)),
                );
            }
            panel = panel.child(
                Btn::secondary("rev-toggle", if r.shown { "Hide" } else { "Show" }, &p).on(cx
                    .listener(|this, _e, _w, cx| {
                        if let Some(r) = this.revealed.as_mut() {
                            r.shown = !r.shown;
                        }
                        cx.notify();
                    })),
            );
            slot = slot.child(panel);
        }

        body = body.child(
            div()
                .pt(px(6.0))
                .text_color(hsla(p.accent_fg))
                .text_size(px(T_SMALL))
                .child("Bookmarks with saved passwords"),
        );
        let list_box = div()
            .flex_1()
            .min_h(px(LIST_MIN_H.min(ROW_H * 2.0)))
            .border_1()
            .border_color(hsla(p.border))
            .rounded(px(R_CONTROL));
        let list: AnyElement = match &self.scan {
            Scan::Loading => list_box
                .p(px(8.0))
                .text_color(hsla(p.text_dim))
                .child(if nekoterm_store::keychain::waiting_for().is_some() {
                    crate::lasting_status::KEYCHAIN_WAIT_LINE
                } else {
                    "Looking for saved passwords..."
                })
                .into_any_element(),
            Scan::NeedUnlock => list_box
                .p(px(8.0))
                .text_color(hsla(p.text_dim))
                .child("Unlock to see which bookmarks have saved passwords.")
                .into_any_element(),
            Scan::NoStore => list_box
                .p(px(8.0))
                .child(message("The data store is not open.", p.danger))
                .into_any_element(),
            Scan::Failed(e) => {
                let mut b = list_box
                    .p(px(8.0))
                    .vbox()
                    .gap(px(8.0))
                    .child(message(e.clone(), p.danger));
                if self.keychain_silent {
                    b = b.child(
                        Btn::secondary("keychain-retry", "Try again", &p)
                            .on(cx.listener(|this, _e, _w, cx| this.retry_keychain(cx))),
                    );
                }
                b.into_any_element()
            }
            Scan::Done if self.rows.is_empty() => list_box
                .p(px(8.0))
                .text_color(hsla(p.text_dim))
                .child("No bookmark has a saved password.")
                .into_any_element(),
            Scan::Done => {
                let this = cx.entity();
                let n = self.rows.len();
                // Natural height (rows plus the frame), shrinking only when a panel needs the room.
                // (A box of its own: `flex_1` above sets a zero flex basis that would override the height.)
                div()
                    .min_h(px(LIST_MIN_H.min(ROW_H * 2.0)))
                    .flex_shrink()
                    .h(px(list_height(n)))
                    .border_1()
                    .border_color(hsla(p.border))
                    .rounded(px(R_CONTROL))
                    .child(virtual_list(
                        "secret-list",
                        n,
                        &self.list,
                        &p,
                        move |range, _w, cx| this.update(cx, |d, cx| d.rows_in(range, cx)),
                    ))
                    .into_any_element()
            }
        };
        if self.auto_silent {
            body = body.child(
                div()
                    .vbox()
                    .gap(px(6.0))
                    .py(px(6.0))
                    .child(message(
                        "The system keychain did not answer, so the built-in vault is used for now. Nothing is decided yet: when the keychain answers again NekoTerm uses it, unless you create the vault first.",
                        p.warn,
                    ))
                    .child(Btn::secondary("keychain-retry-auto", "Try again", &p).on(cx.listener(|this, _e, _w, cx| this.retry_keychain(cx)))),
            );
        }
        body = body.child(list);
        // Below the list: whatever appears here (panels, messages) never moves the controls above it.
        body = body.child(slot);
        if let Some(s) = self.status_line(&p) {
            body = body.child(s);
        }
        let footer = Btn::primary("close", "Close", &p)
            .on(cx.listener(|_t, _e, _w, cx| cx.emit(AppRequest::CloseDialog)))
            .into_any_element();
        dialog_root("secrets-dialog", &self.focus, cx.listener(Self::on_key)).child(modal_frame(
            &p,
            window,
            "Saved passwords",
            780.0,
            body.into_any_element(),
            Some(footer),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_unreadable_note_names_the_bookmarks_and_counts_the_internal_rows() {
        let keys = vec![SecretKey::password("id-1"), SecretKey::password("id-2")];
        let titles = vec!["Build box".to_string(), "Router".to_string()];
        let n = unreadable_note(&keys, &titles, 1);
        assert!(n.contains("Build box") && n.contains("Router"), "{n}");
        assert!(n.contains("2 saved passwords"), "{n}");
        assert!(!n.contains("id-1"), "an id is not shown: {n}");
        // Internal rows only: the note still says something.
        let n = unreadable_note(&[], &[], 2);
        assert!(n.contains("2 internal"), "{n}");
        assert_eq!(unreadable_note(&[], &[], 0), "");
    }

    #[test]
    fn the_list_frame_is_as_tall_as_its_rows() {
        assert_eq!(list_height(1), ROW_H + 2.0);
        assert_eq!(list_height(3), 3.0 * ROW_H + 2.0);
        assert!(
            list_height(2) <= BODY_H,
            "a short list never needs more than the body"
        );
    }

    #[test]
    fn strength_levels() {
        assert_eq!(password_strength(""), Strength::None);
        assert_eq!(password_strength("abc"), Strength::Weak);
        assert_eq!(password_strength("password"), Strength::Weak);
        assert_eq!(
            password_strength("PASSWORD"),
            Strength::Weak,
            "common list is case-insensitive"
        );
        assert_eq!(
            password_strength("abcdefgh"),
            Strength::Weak,
            "one class under 12"
        );
        assert_eq!(password_strength("abcd1234"), Strength::Fair);
        assert_eq!(password_strength("abcdefgh1234"), Strength::Good);
        assert_eq!(password_strength("Abcdefgh1234!x"), Strength::Strong);
        assert_eq!(
            password_strength("correct horse battery staple"),
            Strength::Strong
        );
        assert!(Strength::Weak < Strength::Strong);
        assert_eq!(Strength::Good.bars(), 3);
        assert!(!Strength::Weak.hint().is_empty());
        // The hint shown next to the length error names the same minimum, not a different one.
        assert!(
            Strength::Weak
                .hint()
                .contains("8 characters is the minimum")
        );
    }

    #[test]
    fn master_password_rules() {
        assert!(
            master_password_error("short", "short")
                .unwrap()
                .contains("8 characters")
        );
        assert!(
            master_password_error("longenough1", "different1")
                .unwrap()
                .contains("do not match")
        );
        assert_eq!(master_password_error("longenough1", "longenough1"), None);
        // Eight characters, counted as characters not bytes.
        assert_eq!(
            master_password_error(
                "\u{65e5}\u{672c}\u{8a9e}\u{6587}\u{5b57}\u{5217}\u{3067}\u{3059}",
                "\u{65e5}\u{672c}\u{8a9e}\u{6587}\u{5b57}\u{5217}\u{3067}\u{3059}"
            ),
            None
        );
    }

    #[test]
    fn a_keychain_reveal_needs_its_own_confirmation_step() {
        assert!(
            reveal_needs_confirmation(false, false),
            "keychain: first press only warns"
        );
        assert!(
            !reveal_needs_confirmation(false, true),
            "keychain: second press reveals"
        );
        assert!(
            !reveal_needs_confirmation(true, false),
            "vault: the master password check is the confirmation"
        );
    }

    #[test]
    fn auto_lock_timing() {
        let t0 = Instant::now();
        let later = t0 + Duration::from_secs(5 * 60);
        assert!(auto_lock_due(t0, later, auto_lock_duration(5, None)));
        assert!(!auto_lock_due(
            t0,
            later - Duration::from_secs(1),
            auto_lock_duration(5, None),
        ));
        assert!(
            !auto_lock_due(t0, later, auto_lock_duration(0, None)),
            "0 means never"
        );
        assert!(
            !auto_lock_due(later, t0, auto_lock_duration(5, None)),
            "clock going backwards does not lock"
        );
    }

    #[test]
    fn auto_lock_override_applies_only_when_enabled() {
        assert_eq!(auto_lock_duration(0, None), None);
        assert_eq!(
            auto_lock_duration(0, Some(5)),
            None,
            "auto_lock_minutes == 0 stays disabled even with override"
        );
        assert_eq!(auto_lock_duration(1, None), Some(Duration::from_secs(60)));
        assert_eq!(auto_lock_duration(1, Some(5)), Some(Duration::from_secs(5)));
        assert_eq!(
            auto_lock_duration(15, Some(5)),
            Some(Duration::from_secs(5))
        );
        assert_eq!(
            auto_lock_duration(1, Some(0)),
            Some(Duration::from_secs(60)),
            "0 override falls back to minutes"
        );

        let t0 = Instant::now();
        let disabled = auto_lock_duration(0, Some(5));
        assert!(!auto_lock_due(t0, t0 + Duration::from_secs(600), disabled));

        let overridden = auto_lock_duration(1, Some(5));
        assert!(!auto_lock_due(t0, t0 + Duration::from_secs(4), overridden));
        assert!(auto_lock_due(t0, t0 + Duration::from_secs(5), overridden));
    }

    #[test]
    fn slot_names_are_explained() {
        assert_eq!(slot_kind("password"), "password");
        assert_eq!(slot_kind("hop.abc.password"), "jump host password");
        assert_eq!(slot_kind("hop.abc.passphrase"), "jump host passphrase");
        assert_eq!(slot_kind("proxy.password"), "proxy password");
        assert_eq!(slot_kind("zzz"), "secret");
    }

    #[test]
    fn rows_group_by_owner_and_name_them() {
        let keys = vec![
            SecretKey::new("b2", "password"),
            SecretKey::new("b1", "passphrase"),
            SecretKey::new("b1", "password"),
            SecretKey::new("gone", "password"),
        ];
        let mut titles = BTreeMap::new();
        titles.insert("b1".to_string(), "Zeta".to_string());
        titles.insert("b2".to_string(), "alpha".to_string());
        let rows = rows_from_keys(keys, &titles);
        let names: Vec<&str> = rows.iter().map(|r| r.title.as_str()).collect();
        assert_eq!(names, vec!["(bookmark no longer exists)", "alpha", "Zeta"]);
        let z = rows.iter().find(|r| r.owner == "b1").unwrap();
        assert_eq!(z.keys.len(), 2);
        assert_eq!(z.kinds_text(), "key passphrase, password");
    }

    #[test]
    fn the_unlock_dialog_does_not_say_the_same_thing_twice() {
        assert_eq!(
            unlock_instruction(true),
            None,
            "a purpose is listed: one sentence"
        );
        assert!(unlock_instruction(false).is_some());
    }

    #[test]
    fn the_unlock_dialog_says_what_waits_for_it_and_uses_the_right_verb() {
        use UnlockPurpose::*;
        assert_eq!(purposes_text(&[], false), "");
        assert_eq!(
            purposes_text(&[Use("web".into())], false),
            "Unlock the password vault to use the saved password for \"web\"."
        );
        assert_eq!(
            purposes_text(&[Save("web".into())], true),
            "Create a master password to save the password you just typed for \"web\".",
            "no vault yet: nothing to unlock, so the dialog does not say so"
        );
        let t = purposes_text(&[Use("a".into()), Save("b".into()), Use("c".into())], false);
        assert!(
            t.starts_with("Unlock the password vault to use the saved password for \"a\"")
                && t.ends_with("and 2 more things are waiting."),
            "{t}"
        );
        assert!(
            purposes_text(&[Use("a".into()), Use("b".into())], false)
                .ends_with("and 1 more thing is waiting.")
        );
    }

    #[test]
    fn a_row_with_secrets_that_will_not_be_used_says_so() {
        let titles: BTreeMap<String, String> = [("b".to_string(), "web".to_string())].into();
        let mut rows = rows_from_keys(
            vec![
                SecretKey::new("b", "password"),
                SecretKey::new("b", "passphrase"),
            ],
            &titles,
        );
        assert_eq!(rows[0].unusable_note(), None);
        rows[0].unusable.push(SecretKey::new("b", "password"));
        assert_eq!(
            rows[0].unusable_note().as_deref(),
            Some("1 not used: other address, or not verified or changed since saved")
        );
        rows[0].unusable.push(SecretKey::new("b", "passphrase"));
        assert_eq!(
            rows[0].unusable_note().as_deref(),
            Some("not used: other address, or not verified or changed since saved")
        );
    }

    /// Scrub 2 A1g-8: one stored value that does not open used to fail the whole scan, so no
    /// row was listed and the damaged one could not be deleted.
    #[test]
    fn one_unreadable_secret_marks_its_row_and_the_others_still_list() {
        let titles: BTreeMap<String, String> = [
            ("a".to_string(), "alpha".to_string()),
            ("b".to_string(), "beta".to_string()),
            ("c".to_string(), "gamma".to_string()),
        ]
        .into();
        let keys = vec![
            SecretKey::new("a", "password"),
            SecretKey::new("b", "password"),
            SecretKey::new("c", "password"),
        ];
        let mut rows = rows_from_keys(keys, &titles);
        mark_rows(&mut rows, |k| match k.owner.as_str() {
            "b" => Err(StoreError::Tampered),
            "c" => Ok(true),
            _ => Ok(false),
        })
        .expect("a damaged value is a row problem, not a scan failure");
        assert_eq!(rows.len(), 3);
        assert!(rows[0].unreadable.is_empty() && rows[0].unusable.is_empty());
        assert_eq!(rows[1].unreadable, vec![SecretKey::new("b", "password")]);
        assert_eq!(
            rows[1].unusable_note().as_deref(),
            Some("cannot be read: delete it and enter it again")
        );
        assert_eq!(rows[2].unusable, vec![SecretKey::new("c", "password")]);
        // A locked store still fails the whole scan.
        let mut rows = rows_from_keys(vec![SecretKey::new("a", "password")], &titles);
        assert!(matches!(
            mark_rows(&mut rows, |_| Err(StoreError::VaultLocked)),
            Err(StoreError::VaultLocked)
        ));
        // A wrong vault key is the same for every row: a scan error, not one row to delete.
        assert!(matches!(
            mark_rows(&mut rows, |_| Err(StoreError::WrongPassword)),
            Err(StoreError::WrongPassword)
        ));
    }

    #[test]
    fn a_keychain_item_that_fails_to_read_is_still_listed() {
        let cands = vec![
            SecretKey::new("a", "password"),
            SecretKey::new("b", "password"),
            SecretKey::new("c", "password"),
        ];
        let keys = keychain_keys(cands.clone(), |k| match k.owner.as_str() {
            "a" => Ok(true),
            "b" => Err(StoreError::Crypto("bad item".into())),
            _ => Ok(false),
        })
        .expect("one bad item does not fail the scan");
        assert_eq!(keys, cands[..2].to_vec());
        assert!(
            keychain_keys(cands, |_| Err(StoreError::KeychainNotAnswering)).is_err(),
            "a keychain that does not answer fails the scan"
        );
    }

    #[test]
    fn retryable_keychain_errors_show_try_again() {
        for err in [
            StoreError::KeychainNotAnswering,
            StoreError::KeychainNotRunning,
            StoreError::KeychainStillWaiting,
            StoreError::KeychainCancelled,
        ] {
            assert!(
                is_retryable_keychain_error(&err),
                "{err:?} should offer Try again"
            );
        }
        assert!(!is_retryable_keychain_error(&StoreError::VaultLocked));
        assert!(!is_retryable_keychain_error(
            &StoreError::KeychainUnavailable("none".into())
        ));
    }

    #[test]
    fn unlock_dialog_probe_and_submit_error_transitions() {
        let (phase, can_reset) = phase_after_probe_error(&StoreError::KeychainNotAnswering);
        assert!(matches!(phase, UnlockPhase::Broken(_)));
        assert!(!can_reset);

        let (phase, can_reset) = phase_after_probe_error(&StoreError::Tampered);
        assert!(matches!(phase, UnlockPhase::Broken(_)));
        assert!(can_reset);

        let (phase, err, can_reset) =
            phase_after_submit_error(false, &StoreError::VaultNotInitialised);
        assert_eq!(phase, UnlockPhase::Create);
        assert!(err.is_some());
        assert!(!can_reset);

        let (phase, err, can_reset) = phase_after_submit_error(false, &StoreError::WrongPassword);
        assert_eq!(phase, UnlockPhase::Unlock);
        assert_eq!(err.as_deref(), Some("Wrong master password."));
        assert!(!can_reset);

        let (phase, err, can_reset) = phase_after_submit_error(false, &StoreError::VaultLocked);
        assert_eq!(phase, UnlockPhase::Unlock);
        assert!(err.is_some());
        assert!(!can_reset);

        let (phase, err, can_reset) = phase_after_submit_error(false, &StoreError::Tampered);
        assert!(matches!(phase, UnlockPhase::Broken(_)));
        assert!(err.is_none());
        assert!(can_reset);
    }

    #[test]
    fn delete_row_keys_clears_secret_and_binding() {
        use nekoterm_store::SecretStore;

        let store = nekoterm_store::Store::open_in_memory().unwrap();
        let vault = store
            .vault()
            .with_params(nekoterm_store::crypto::KdfParams::weak_for_tests());
        vault.init("master").unwrap();
        let b = store
            .create_bookmark(nekoterm_store::Bookmark::ssh("srv", "h.example", "alice"))
            .unwrap();
        let key = SecretKey::password(&b.id);
        store
            .save_secret(&vault, &key, &SecretString::new("pw"), None)
            .unwrap();
        assert!(store.secret_binding(&key).unwrap().is_some());

        let svc = Services::new(store.clone());
        delete_row_keys(&svc, std::slice::from_ref(&key)).unwrap();
        assert!(vault.get(&key).unwrap().is_none());
        assert!(
            store.secret_binding(&key).unwrap().is_none(),
            "delete_row_keys must clear secret_bindings via Store::delete_secret"
        );
    }

    #[derive(Debug, Default)]
    struct MockKeychain {
        map: std::sync::Mutex<std::collections::HashMap<SecretKey, SecretString>>,
    }

    impl nekoterm_store::SecretStore for MockKeychain {
        fn kind(&self) -> nekoterm_store::secrets::BackendKind {
            nekoterm_store::secrets::BackendKind::Keychain
        }
        fn state(&self) -> Result<nekoterm_store::secrets::BackendState, StoreError> {
            Ok(nekoterm_store::secrets::BackendState::Ready)
        }
        fn set(&self, key: &SecretKey, value: &SecretString) -> Result<(), StoreError> {
            self.map.lock().unwrap().insert(key.clone(), value.clone());
            Ok(())
        }
        fn get(&self, key: &SecretKey) -> Result<Option<SecretString>, StoreError> {
            Ok(self.map.lock().unwrap().get(key).cloned())
        }
        fn delete(&self, key: &SecretKey) -> Result<bool, StoreError> {
            Ok(self.map.lock().unwrap().remove(key).is_some())
        }
    }

    #[derive(Debug)]
    struct FailingKeychain;

    impl nekoterm_store::SecretStore for FailingKeychain {
        fn kind(&self) -> nekoterm_store::secrets::BackendKind {
            nekoterm_store::secrets::BackendKind::Keychain
        }
        fn state(&self) -> Result<nekoterm_store::secrets::BackendState, StoreError> {
            Ok(nekoterm_store::secrets::BackendState::Ready)
        }
        fn set(&self, _: &SecretKey, _: &SecretString) -> Result<(), StoreError> {
            Ok(())
        }
        fn get(&self, _: &SecretKey) -> Result<Option<SecretString>, StoreError> {
            Ok(None)
        }
        fn delete(&self, _: &SecretKey) -> Result<bool, StoreError> {
            Err(StoreError::Invalid("boom".into()))
        }
    }

    #[test]
    fn the_purge_warning_promises_retry_only_for_a_queued_copy() {
        assert!(purge_failed_text("x", true).contains("Retry and Forget"));
        let not_queued = purge_failed_text("x", false);
        assert!(!not_queued.contains("Retry") && not_queued.contains("not queued"));
    }

    /// A row delete whose keychain removal fails says so (it used to be stderr only).
    #[test]
    fn deleting_a_row_whose_keychain_copy_stays_returns_a_warning() {
        use nekoterm_store::secrets::BackendKind;
        use nekoterm_store::settings::SecretBackendChoice;

        let store = nekoterm_store::Store::open_in_memory().unwrap();
        store.set_keychain_for_tests(std::sync::Arc::new(FailingKeychain));
        let kc_ok = MockKeychain::default();
        store
            .update_settings(|c| {
                c.secret_backend = SecretBackendChoice::Keychain;
                c.secret_backend_resolved = Some(BackendKind::Keychain);
            })
            .unwrap();
        let b = store
            .create_bookmark(nekoterm_store::Bookmark::ssh("srv", "h.example", "alice"))
            .unwrap();
        let key = SecretKey::password(&b.id);
        store
            .save_secret(&kc_ok, &key, &SecretString::new("pw"), None)
            .unwrap();
        store
            .update_settings(|c| {
                c.secret_backend = SecretBackendChoice::Vault;
                c.secret_backend_resolved = Some(BackendKind::Vault);
            })
            .unwrap();
        store
            .vault()
            .with_params(nekoterm_store::crypto::KdfParams::weak_for_tests())
            .init("master")
            .unwrap();
        let svc = Services::new(store.clone());
        let warning = delete_row_keys_noting(&svc, std::slice::from_ref(&key)).unwrap();
        let text = warning.expect("a warning");
        assert!(
            text.contains("could not be removed") && text.contains("Retry and Forget"),
            "{text}"
        );
        assert!(store.keychain_purge_pending().contains(&key));
    }

    /// Deleting a row in "Saved passwords" also takes the keychain copy a profile left there when
    /// it switched to the vault.
    #[test]
    fn deleting_a_saved_password_also_purges_the_keychain_copy() {
        use nekoterm_store::SecretStore;
        use nekoterm_store::secrets::BackendKind;
        use nekoterm_store::settings::SecretBackendChoice;

        let store = nekoterm_store::Store::open_in_memory().unwrap();
        let kc = std::sync::Arc::new(MockKeychain::default());
        store.set_keychain_for_tests(kc.clone());
        store
            .update_settings(|c| {
                c.secret_backend = SecretBackendChoice::Keychain;
                c.secret_backend_resolved = Some(BackendKind::Keychain);
            })
            .unwrap();
        let b = store
            .create_bookmark(nekoterm_store::Bookmark::ssh("srv", "h.example", "alice"))
            .unwrap();
        let key = SecretKey::password(&b.id);
        store
            .save_secret(kc.as_ref(), &key, &SecretString::new("pw"), None)
            .unwrap();
        store
            .update_settings(|c| {
                c.secret_backend = SecretBackendChoice::Vault;
                c.secret_backend_resolved = Some(BackendKind::Vault);
            })
            .unwrap();
        store
            .vault()
            .with_params(nekoterm_store::crypto::KdfParams::weak_for_tests())
            .init("master")
            .unwrap();

        let svc = Services::new(store.clone());
        delete_row_keys(&svc, std::slice::from_ref(&key)).unwrap();
        assert!(kc.get(&key).unwrap().is_none(), "the keychain copy stayed");
    }

    #[test]
    fn refresh_clears_secret_views_on_need_unlock_or_backend_switch() {
        assert!(should_clear_secret_views_on_refresh(
            Some(BackendKind::Vault),
            BackendKind::Vault,
            false
        ));
        assert!(should_clear_secret_views_on_refresh(
            Some(BackendKind::Keychain),
            BackendKind::Vault,
            true
        ));
        assert!(should_clear_secret_views_on_refresh(
            Some(BackendKind::Vault),
            BackendKind::Keychain,
            true
        ));
        assert!(!should_clear_secret_views_on_refresh(
            Some(BackendKind::Vault),
            BackendKind::Vault,
            true
        ));
        assert!(!should_clear_secret_views_on_refresh(
            None,
            BackendKind::Keychain,
            true
        ));
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn backend_switch_and_need_unlock_clear_revealed_and_reveal_mode(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::VisualTestContext;
        struct Host {
            dialog: Entity<SecretsManagerDialog>,
        }
        impl Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().child(self.dialog.clone())
            }
        }
        let store = nekoterm_store::Store::open_in_memory().unwrap();
        store
            .update_settings(|s| {
                s.secret_backend = nekoterm_store::settings::SecretBackendChoice::Vault;
            })
            .unwrap();
        let svc = Services::new(store.clone());
        cx.update(|app| app.set_global(svc));

        let (host, vcx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| Host {
            dialog: cx.new(|cx| SecretsManagerDialog::new(window, cx)),
        });
        vcx.run_until_parked();

        let dialog = host.read_with(vcx, |h, _| h.dialog.clone());

        // Case 1: Scan::NeedUnlock clears active revealed secret, Reveal mode, busy_op, and password fields.
        dialog.update(vcx, |d, cx| {
            let tok = d.op_checks.next();
            d.busy_op = Some(tok);
            d.info = Some(VaultInfo {
                backend: BackendKind::Vault,
                initialised: true,
                unlocked: true,
            });
            d.mode = Mode::Reveal {
                owner: "bm-1".into(),
            };
            d.reveal_confirmed = true;
            d.reveal_pw.update(cx, |f, cx| f.set_text("typed-pw", cx));
            let lease_tok = store.lock_token();
            d.revealed = Some(Revealed {
                owner: "bm-1".into(),
                items: store.lease(lease_tok, vec![("password", SecretString::new("s"))]),
                shown: true,
                _hide_task: cx.spawn(async move |_, _| {}),
            });
            d.refresh(cx);
        });
        vcx.run_until_parked();

        dialog.read_with(vcx, |d, cx| {
            assert!(matches!(d.scan, Scan::NeedUnlock));
            assert!(d.revealed.is_none());
            assert!(!d.reveal_confirmed);
            assert!(matches!(d.mode, Mode::Main));
            assert!(d.busy_op.is_none());
            assert!(d.reveal_pw.read(cx).text().is_empty());
        });

        // Case 2: Backend switch (Keychain -> unlocked Vault) also clears revealed secret and Reveal mode.
        store
            .vault()
            .with_params(nekoterm_store::crypto::KdfParams::weak_for_tests())
            .init("master-pass")
            .unwrap();
        dialog.update(vcx, |d, cx| {
            let tok = d.op_checks.next();
            d.busy_op = Some(tok);
            d.info = Some(VaultInfo {
                backend: BackendKind::Keychain,
                initialised: true,
                unlocked: true,
            });
            d.mode = Mode::Reveal {
                owner: "bm-1".into(),
            };
            d.reveal_confirmed = true;
            let lease_tok = store.lock_token();
            d.revealed = Some(Revealed {
                owner: "bm-1".into(),
                items: store.lease(lease_tok, vec![("password", SecretString::new("s"))]),
                shown: true,
                _hide_task: cx.spawn(async move |_, _| {}),
            });
            d.refresh(cx);
        });
        vcx.run_until_parked();

        dialog.read_with(vcx, |d, _| {
            assert!(matches!(d.scan, Scan::Done));
            assert!(d.revealed.is_none());
            assert!(!d.reveal_confirmed);
            assert!(matches!(d.mode, Mode::Main));
            assert!(d.busy_op.is_none());
        });
    }
}
