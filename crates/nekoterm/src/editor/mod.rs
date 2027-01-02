//! The bookmark editor dialog (feature 3). `form.rs` holds the pure model and validation;
//! this file is the gpui view: text fields created from the model, read back on change,
//! save / test-connection on background threads, secrets only through the store's API.
#![allow(clippy::result_large_err)]

pub mod form;
mod inherit;
mod ref_form;
#[cfg(all(test, not(windows)))]
mod ref_tests;
mod ref_ui;
mod stream_ui;

use crate::app::{
    self, AppRequest, ConfirmSpec, DialogKind, EditTarget, bg, bg_in, describe_store_error,
};
use crate::connect::{
    PlanDefaults, SavedSecrets, TestReport, describe_failure, load_saved_secrets,
    plan_from_bookmark, start_test,
};
use crate::edit_merge::{Pick, merge_bookmark, secrets_bound_elsewhere};
use crate::ui::flex::LayoutExt;
use crate::ui::modal::{ModalKey, dialog_footer, dialog_key, dialog_root, modal_frame};
use crate::ui::palette::{self, Palette, hsla};
use crate::ui::scale::{R_CARD, T_BODY, T_CAPTION};
use crate::ui::scroll::scroll_container;
use crate::ui::select::{Select, SelectEvent, SelectOption};
use crate::ui::text_buffer::Charset;
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::toast::ToastLevel;
use crate::ui::widgets::{
    Btn, RowFocusPool, badge, checkbox, collapsible_header, form_row, message, scroll_on_focus,
    section_title, segment, segmented, segmented_fit,
};
use form::{
    AuthEntry, FieldError, Fold, FormModel, FwdForm, FwdKind, HopForm, Kind, ProxyChoice, Severity,
    auth_label, first_blocking, has_blocking, validate_form_with, visible_errors,
};
use gpui::{
    AppContext, ClickEvent, Context, ElementId, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement, IntoElement, KeyDownEvent, ParentElement, PathPromptOptions, Render,
    ScrollHandle, Styled, Subscription, Window, div, px,
};
use nekoterm_core::ssh::Secret;
use nekoterm_store::Store;
use nekoterm_store::lease::LockToken;
use nekoterm_store::model::SshSession;
use nekoterm_store::secrets::slots;
use nekoterm_store::{Bookmark, Group, SecretKey, SecretString, Session};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use zeroize::Zeroizing;

/// Stable key for a touched field so dynamic list mutations (remove/reorder) do not misattribute
/// touched validation state to a neighbouring row.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum TouchedKey {
    Static(String),
    Jump(u64, String),
    Fwd(u64, String),
    Env(u64, String),
}

/// Tracks which fields the user has edited, mapping dynamic list rows (`jump.i.*`, `fwd.i.*`,
/// `env.i.*`) onto stable row IDs so removing or reordering rows keeps touched state attached to
/// the row that was actually edited.
#[derive(Clone, Debug, Default)]
struct TouchedFields {
    keys: HashSet<TouchedKey>,
    next_id: u64,
    jumps: Vec<u64>,
    fwds: Vec<u64>,
    env: Vec<u64>,
}

impl TouchedFields {
    fn new(jumps: usize, fwds: usize, env: usize) -> Self {
        let mut t = Self::default();
        t.reset(jumps, fwds, env);
        t
    }

    fn alloc(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn reset(&mut self, jumps: usize, fwds: usize, env: usize) {
        self.keys.clear();
        self.jumps = (0..jumps).map(|_| self.alloc()).collect();
        self.fwds = (0..fwds).map(|_| self.alloc()).collect();
        self.env = (0..env).map(|_| self.alloc()).collect();
    }

    fn parse_indexed(id: &str) -> Option<(&str, usize, &str)> {
        let mut parts = id.splitn(3, '.');
        let prefix = parts.next()?;
        let idx = parts.next()?.parse::<usize>().ok()?;
        let field = parts.next()?;
        Some((prefix, idx, field))
    }

    fn key_for(&self, id: &str) -> TouchedKey {
        match Self::parse_indexed(id) {
            Some(("jump", i, f)) => self
                .jumps
                .get(i)
                .map(|&row| TouchedKey::Jump(row, f.to_string())),
            Some(("fwd", i, f)) => self
                .fwds
                .get(i)
                .map(|&row| TouchedKey::Fwd(row, f.to_string())),
            Some(("env", i, f)) => self
                .env
                .get(i)
                .map(|&row| TouchedKey::Env(row, f.to_string())),
            _ => None,
        }
        .unwrap_or_else(|| TouchedKey::Static(id.to_string()))
    }

    fn mark(&mut self, id: &str) {
        let key = self.key_for(id);
        self.keys.insert(key);
    }

    fn is_touched(&self, id: &str) -> bool {
        self.keys.contains(&self.key_for(id))
    }

    fn positional_set(&self) -> HashSet<String> {
        let mut out = HashSet::with_capacity(self.keys.len());
        for key in &self.keys {
            match key {
                TouchedKey::Static(id) => {
                    out.insert(id.clone());
                }
                TouchedKey::Jump(row, f) => {
                    if let Some(i) = self.jumps.iter().position(|id| id == row) {
                        out.insert(format!("jump.{i}.{f}"));
                    }
                }
                TouchedKey::Fwd(row, f) => {
                    if let Some(i) = self.fwds.iter().position(|id| id == row) {
                        out.insert(format!("fwd.{i}.{f}"));
                    }
                }
                TouchedKey::Env(row, f) => {
                    if let Some(i) = self.env.iter().position(|id| id == row) {
                        out.insert(format!("env.{i}.{f}"));
                    }
                }
            }
        }
        out
    }

    fn push_jump(&mut self) {
        let id = self.alloc();
        self.jumps.push(id);
    }

    fn remove_jump(&mut self, i: usize) {
        if i < self.jumps.len() {
            let row = self.jumps.remove(i);
            self.keys
                .retain(|k| !matches!(k, TouchedKey::Jump(r, _) if *r == row));
        }
    }

    fn swap_jumps(&mut self, i: usize, j: usize) {
        if i < self.jumps.len() && j < self.jumps.len() {
            self.jumps.swap(i, j);
        }
    }

    fn push_fwd(&mut self) {
        let id = self.alloc();
        self.fwds.push(id);
    }

    fn remove_fwd(&mut self, i: usize) {
        if i < self.fwds.len() {
            let row = self.fwds.remove(i);
            self.keys
                .retain(|k| !matches!(k, TouchedKey::Fwd(r, _) if *r == row));
        }
    }

    fn push_env(&mut self) {
        let id = self.alloc();
        self.env.push(id);
    }

    fn remove_env(&mut self, i: usize) {
        if i < self.env.len() {
            let row = self.env.remove(i);
            self.keys
                .retain(|k| !matches!(k, TouchedKey::Env(r, _) if *r == row));
        }
    }
}

const SWATCHES: [&str; 10] = [
    "#ef4444", "#f97316", "#eab308", "#22c55e", "#14b8a6", "#3b82f6", "#6366f1", "#a855f7",
    "#ec4899", "#94a3b8",
];

fn eid(s: impl Into<String>) -> ElementId {
    ElementId::Name(s.into().into())
}

/// Group options for the Select: tree order, indented by depth, top level first.
pub fn group_options(groups: &[Group]) -> Vec<(String, String)> {
    fn walk(
        groups: &[Group],
        parent: Option<&str>,
        depth: usize,
        seen: &mut Vec<String>,
        out: &mut Vec<(String, String)>,
    ) {
        let mut kids: Vec<&Group> = groups
            .iter()
            .filter(|g| g.parent_id.as_deref() == parent)
            .collect();
        kids.sort_by(|a, b| {
            a.sort_order
                .cmp(&b.sort_order)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        for g in kids {
            if seen.contains(&g.id) {
                continue;
            }
            seen.push(g.id.clone());
            out.push((
                g.id.clone(),
                format!("{}{}", "\u{2003}".repeat(depth), g.name),
            ));
            walk(groups, Some(&g.id), depth + 1, seen, out);
        }
    }
    let mut out = vec![(String::new(), "(top level)".to_string())];
    let mut seen = Vec::new();
    walk(groups, None, 0, &mut seen, &mut out);
    // Groups the walk did not reach (cycles, missing parents) are still offered.
    for g in groups {
        if !seen.contains(&g.id) {
            out.push((g.id.clone(), g.name.clone()));
        }
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Saved {
    Unknown,
    /// Saved and usable for this bookmark's destination.
    Yes,
    No,
    /// Something is saved but it will never be used: it was saved for another address.
    Elsewhere,
    /// Something is saved but nothing proves where it belongs (saved before this version recorded
    /// that, or changed since).
    Unverified,
    /// None in the storage in use, but one is in the other storage (a switch left it behind).
    OtherStore(nekoterm_store::secrets::BackendKind),
    /// None in the storage in use; the other one may still hold it (this profile used it), and
    /// it was not asked.
    OtherUnchecked(nekoterm_store::secrets::BackendKind),
}

impl Saved {
    /// Something is saved under this slot (usable or not), so the row that holds its Remove
    /// switch stays shown.
    fn is_stored(self) -> bool {
        matches!(self, Saved::Yes | Saved::Elsewhere | Saved::Unverified)
    }

    /// Nothing is saved in the storage in use (whether or not the other one holds something).
    fn none_here(self) -> bool {
        matches!(
            self,
            Saved::No | Saved::OtherStore(_) | Saved::OtherUnchecked(_)
        )
    }
}

/// What the storage in use lacks, as the editor shows it: where the other storage stands.
fn saved_when_absent(loc: nekoterm_store::secrets::SecretLocation) -> Saved {
    use nekoterm_store::secrets::SecretLocation as L;
    match loc {
        L::OtherStore(k) => Saved::OtherStore(k),
        L::OtherNotChecked(k) => Saved::OtherUnchecked(k),
        L::Current | L::Nowhere => Saved::No,
    }
}

/// The hint under every secret field's label (password, key passphrase, proxy password): short, and
/// true for all of them. It replaces a long line that sat under "Show what I type".
const SECRET_HINT: &str = "Kept outside the bookmark.";
const EXTERNAL_HINT: &str = "Looked up when needed.";

/// The user name may be left empty only when ssh_config names a user for this host: a match that
/// sets only a port, a key or a jump host does not supply one.
fn config_supplies_user(hint: Option<&crate::connect::mapping::ConfigHint>) -> bool {
    hint.is_some_and(|h| !h.user.is_empty())
}

/// The line under a secret field. `store` is the storage in use (`None` when it was not read).
fn saved_status_text(
    saved: Saved,
    store: Option<nekoterm_store::secrets::BackendKind>,
    n: nekoterm_core::platform::KeychainNames,
) -> String {
    use crate::settings_ui::secrets_where::store_name;
    let here = store.map(|k| format!(" in {}", store_name(k, n)));
    let here = here.as_deref().unwrap_or("");
    match saved {
        Saved::Yes => "A saved one exists. Leave empty to keep it.".into(),
        Saved::No => format!("None saved{here}."),
        Saved::OtherStore(k) => format!(
            "None saved{here}. One is saved in {}, from before the storage was switched, and is not used until it is moved (Settings > Security).",
            store_name(k, n)
        ),
        Saved::OtherUnchecked(k) => format!(
            "None saved{here}. One may still be in {}, from before the storage was switched; Settings > Security can look and move it.",
            store_name(k, n)
        ),
        Saved::Elsewhere => "A saved one exists for a different address and will not be used. Enter it again to use one here.".into(),
        Saved::Unverified => "A saved one exists but cannot be used: it could not be verified (saved by an older version, its key is gone, a save was interrupted, or it changed since it was saved). Enter it once more to keep using it.".into(),
        Saved::Unknown => String::new(),
    }
}

struct SecretStatus {
    password: Saved,
    passphrase: Saved,
    proxy: Saved,
    /// The storage the statuses were read from.
    store: Option<nekoterm_store::secrets::BackendKind>,
    /// Why the status could not be read (vault locked, ...).
    problem: Option<String>,
    /// The vault must be made or unlocked first (the button that says which).
    unlock: Option<VaultNeed>,
    /// Saved jump host passwords and passphrases, by slot. Empty until they were asked for
    /// (`BookmarkEditor::hops_wanted`).
    hops: HashMap<String, Saved>,
}

/// A shown test result is stale when the form was edited after the run started.
fn result_is_stale(ran_gen: u64, form_gen: u64, has_result: bool) -> bool {
    has_result && ran_gen != form_gen
}

enum TestState {
    Idle,
    Running,
    Done(TestReport, Vec<String>),
    Failed(String),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
enum SaveRetry {
    #[default]
    None,
    AfterUnlock {
        connect: bool,
        need: VaultNeed,
    },
}

/// What the background half of "Test connection" hands back: options, secrets, notes, whether the
/// vault was locked, and the store with the lock token the secrets were decrypted under.
type TestPrep = (
    nekoterm_core::ssh::ConnectOptions,
    SavedSecrets,
    Vec<String>,
    bool,
    Option<(Store, LockToken)>,
);

#[derive(Debug)]
struct SaveErr {
    saved: Option<Bookmark>,
    message: String,
    unlock: Option<VaultNeed>,
    /// Fields changed both in this editor and in the stored bookmark since it opened (labels).
    /// Non-empty: nothing was saved, the user is asked which to keep.
    conflicts: Vec<String>,
    /// A typed or removed saved password was refused because the destination moved: the stored
    /// bookmark and the user's edits laid over it. The editor takes both as its new base and form.
    rebase: Option<(Bookmark, Bookmark)>,
}

/// What a save needs to lay the user's edits over the bookmark as stored now (see
/// `crate::edit_merge`): the bookmark as it was when the editor opened, what the untouched form
/// would have saved, and how to settle a field changed on both sides.
#[derive(Clone)]
struct Stale {
    opened: Bookmark,
    seen: Bookmark,
    pick: Pick,
}

/// The bookmark is written but a password manager approval is not.
const APPROVAL_NOT_RECORDED: &str = "The bookmark was saved, but its password manager approval could not be recorded, so NekoTerm will ask at the next connection.";

/// Typed secrets, zeroised on drop.
#[derive(Default)]
struct TypedSecrets {
    password: Option<Zeroizing<String>>,
    passphrase: Option<Zeroizing<String>>,
    proxy_password: Option<Zeroizing<String>>,
    /// (inline hop id, password)
    hops: Vec<(String, Zeroizing<String>)>,
    /// Jump host slots whose saved secret is to be removed.
    remove_hops: Vec<String>,
}

type SecretFor<'a> = &'a dyn Fn(
    &crate::app::Services,
) -> Result<
    std::sync::Arc<dyn nekoterm_store::secrets::SecretStore>,
    nekoterm_store::Error,
>;

/// Shown when a bookmark names a profile that does not exist (an import or a sync brought the
/// id, or it was deleted); such a bookmark uses the default profile.
pub const PROFILE_NOT_FOUND: &str = "Profile not found (uses the default)";

/// Does the bookmark name a profile that is not in the list?
fn profile_missing(id: Option<&str>, profiles: &[nekoterm_store::profiles::Profile]) -> bool {
    id.is_some_and(|id| !profiles.iter().any(|p| p.id == id))
}

/// After a save that stored the bookmark but then failed (a keychain that did not answer): the
/// form model to show now, or `None` when the form already says what is stored. The stored
/// bookmark is what the merge made of the user's edits and the stored one; a form that still
/// held the user's own values for fields they did not edit, or the values they gave up in a
/// conflict, would make a retry write those back.
fn form_to_reload(form: &FormModel, saved: &Bookmark) -> Option<FormModel> {
    let persisted = FormModel::from_bookmark(saved);
    (persisted != *form).then_some(persisted)
}

/// Shown when a save would bind a typed (or removed) secret to a destination other than the one
/// the form showed.
const SECRET_DESTINATION_MOVED: &str = "Nothing was saved. This bookmark's host, user, port, proxy or jump hosts were changed somewhere else while you were editing it. The form now shows what is stored, with your other edits kept. A password you typed was cleared, and a password removal you asked for was not applied: type the password again for the new destination (or remove it again), then Save.";

/// [`form_to_reload`] for a form that kept being edited while the save ran: `sent` is the
/// bookmark the save was given, `now` what the form builds now. What the user changed since
/// `sent` stays theirs; everything else becomes what is stored (`saved`). `None` when the form
/// already shows that.
fn reload_keeping_edits(
    form: &FormModel,
    sent: &Bookmark,
    now: &Bookmark,
    saved: &Bookmark,
) -> Option<FormModel> {
    let target = match merge_bookmark(sent, sent, now, saved, Pick::Mine) {
        Ok(m) => FormModel::from_bookmark(&m.value),
        Err(_) => return form_to_reload(form, saved),
    };
    (target != *form).then_some(target)
}

/// The bookmark the editor shows after a refused secret save: `merged` (the user's edits over
/// what is stored), plus whatever was typed while the save ran (`now` against `sent`).
fn rebased_bookmark(sent: &Bookmark, now: &Bookmark, merged: &Bookmark) -> Bookmark {
    merge_bookmark(sent, sent, now, merged, Pick::Mine)
        .map(|m| m.value)
        .unwrap_or_else(|_| merged.clone())
}

/// Shown when the bookmark was saved but moved again before a typed password could be stored.
const SECRET_MOVED_AFTER_SAVE: &str = "The bookmark was saved, but its host, user, port, proxy or jump hosts were changed somewhere else a moment later, so the password you typed was not stored: it would have belonged to the old place. Type it again for the new destination.";

/// The saved secrets this save writes or removes: the keys of what the user typed and of the
/// "remove" choices (a key passphrase is not bound to a destination).
fn touched_secret_keys(
    id: &str,
    typed: &TypedSecrets,
    (rm_pw, _rm_pp, rm_proxy): (bool, bool, bool),
) -> Vec<SecretKey> {
    let mut keys = Vec::new();
    if typed.password.is_some() || rm_pw {
        keys.push(SecretKey::password(id));
    }
    if typed.proxy_password.is_some() || rm_proxy {
        keys.push(SecretKey::proxy_password(id));
    }
    for (hid, _) in &typed.hops {
        keys.push(SecretKey::new(id, slots::hop_password(hid)));
    }
    for slot in &typed.remove_hops {
        keys.push(SecretKey::new(id, slot.clone()));
    }
    keys
}

/// The profile a saved bookmark names. `edited` is what the editor's Profile choice holds and
/// `opened` what it held when the editor opened. A choice the user changed is theirs: it is kept
/// when that profile exists and dropped when it does not. A choice left as it was is not the
/// editor's decision: the id comes from the stored bookmark as it is now (a profile deleted while
/// the editor was open has been cleared there), and an id that names no profile any more is
/// dropped. A read that fails keeps what the editor holds rather than losing the choice.
fn profile_id_on_save(
    st: &nekoterm_store::Store,
    id: &str,
    edited: Option<String>,
    opened: Option<&str>,
) -> Option<String> {
    let exists = |p: &str| matches!(st.find_profile(p), Ok(Some(_)) | Err(_));
    if edited.as_deref() != opened {
        return edited.filter(|p| exists(p));
    }
    let current = match st.get_bookmark(id) {
        Ok(b) => b.profile_id,
        Err(_) => return edited.filter(|p| exists(p)),
    }?;
    match st.find_profile(&current) {
        Ok(None) => None,
        _ => Some(current),
    }
}

/// The blocking part of a bookmark save: the database write, then the saved-password updates
/// through `secret`. Runs on the background executor. When the secret store does not answer
/// (a hung system keychain), the bookmark stays saved and the error says the passwords were not.
#[allow(clippy::too_many_arguments)]
fn save_blocking(
    svc: Option<crate::app::Services>,
    mut bookmark: Bookmark,
    existing: bool,
    opened_profile: Option<String>,
    stale: Option<Stale>,
    typed: TypedSecrets,
    (rm_pw, rm_pp, rm_proxy): (bool, bool, bool),
    secret: SecretFor<'_>,
) -> Result<(Bookmark, usize, bool), SaveErr> {
    let svc = svc.ok_or_else(|| SaveErr {
        saved: None,
        message: "The data store is not open.".into(),
        unlock: None,
        conflicts: Vec::new(),
        rebase: None,
    })?;
    let st = svc.store();
    let plain = |e: nekoterm_store::Error| SaveErr {
        saved: None,
        message: describe_store_error(&e),
        unlock: None,
        conflicts: Vec::new(),
        rebase: None,
    };
    let (saved, keys, proven) = if let (true, Some(stale)) = (existing, stale) {
        // Lay the user's edits over the bookmark as it is stored *now*, inside the write
        // transaction (nothing can land between the read and the write): a field they did not
        // touch keeps its stored value (a folder it was moved to, a sort order, a title sync
        // changed), one they changed is theirs, and one changed on both sides is a question.
        let mine = bookmark;
        let touched = touched_secret_keys(&mine.id, &typed, (rm_pw, rm_pp, rm_proxy));
        let id = mine.id.clone();
        st.update_bookmark_merged_proven(&id, |stored, profile_exists| {
            let fail = |message: String, conflicts: Vec<String>| SaveErr {
                saved: None,
                message,
                unlock: None,
                conflicts,
                rebase: None,
            };
            let m = merge_bookmark(&stale.opened, &stale.seen, &mine, stored, stale.pick).map_err(
                |e| {
                    fail(
                        format!("The bookmark could not be merged with its stored version: {e}"),
                        Vec::new(),
                    )
                },
            )?;
            if stale.pick == Pick::Ask && !m.conflicts.is_empty() {
                return Err(fail(String::new(), m.conflicts));
            }
            let mut merged = m.value;
            if secrets_bound_elsewhere(&mine, &merged, &touched) {
                let mut e = fail(SECRET_DESTINATION_MOVED.into(), Vec::new());
                e.rebase = Some((stored.clone(), merged));
                return Err(e);
            }
            // A profile that is gone (deleted while the editor was open) is dropped, whether the
            // choice is the user's or the stored one.
            merged.profile_id = merged.profile_id.take().filter(|p| profile_exists(p));
            Ok(merged)
        })
        .map_err(plain)??
    } else {
        bookmark.profile_id = profile_id_on_save(
            st,
            &bookmark.id,
            bookmark.profile_id.take(),
            opened_profile.as_deref(),
        );
        if existing {
            st.update_bookmark_with_proven(&bookmark).map_err(plain)?
        } else {
            (
                st.create_bookmark(bookmark).map_err(plain)?,
                Vec::new(),
                Vec::new(),
            )
        }
    };
    let mut ops: Vec<(SecretKey, Option<SecretString>)> = Vec::new();
    let mut put = |key: SecretKey, v: &Option<Zeroizing<String>>, remove: bool| {
        if let Some(v) = v {
            ops.push((key, Some(SecretString::new(v.as_str()))));
        } else if remove {
            ops.push((key, None));
        }
    };
    put(SecretKey::password(&saved.id), &typed.password, rm_pw);
    put(SecretKey::passphrase(&saved.id), &typed.passphrase, rm_pp);
    put(
        SecretKey::proxy_password(&saved.id),
        &typed.proxy_password,
        rm_proxy,
    );
    for (hid, v) in &typed.hops {
        ops.push((
            SecretKey::new(&saved.id, slots::hop_password(hid)),
            Some(SecretString::new(v.as_str())),
        ));
    }
    for slot in &typed.remove_hops {
        ops.push((SecretKey::new(&saved.id, slot.clone()), None));
    }
    // Saved secrets the new destination must not inherit, and that were not typed again.
    let lost = keys
        .iter()
        .filter(|k| !ops.iter().any(|(o, v)| o == *k && v.is_some()))
        .count();
    if ops.is_empty() && keys.is_empty() {
        return Ok((saved, 0, false));
    }
    let typed_count = ops.iter().filter(|(_, v)| v.is_some()).count();
    let only_password = typed_count == 1
        && ops
            .iter()
            .any(|(k, v)| v.is_some() && *k == SecretKey::password(&saved.id));
    let fail = |e: nekoterm_store::Error, saved: &Bookmark| SaveErr {
        saved: Some(saved.clone()),
        conflicts: Vec::new(),
        rebase: None,
        message: if keychain_wait_ended(&e) {
            // One coherent message for a cancelled wait (the describe text for it says "nothing
            // was changed", which is not true of a save that wrote the bookmark).
            let why = if matches!(e, nekoterm_store::Error::KeychainStillWaiting) {
                "the system keychain is still waiting for its unlock dialog"
            } else {
                "waiting for the system keychain was cancelled"
            };
            if typed_count == 0 {
                format!(
                    "The bookmark was saved. Its old saved passwords could not be cleaned up, because {why}; they will not be used."
                )
            } else {
                format!(
                    "The bookmark was saved. Its {} not saved, because {why}.",
                    if only_password {
                        "password was"
                    } else {
                        "passwords were"
                    }
                )
            }
        } else {
            format!(
                "The bookmark was saved, but its saved passwords were not updated. {}",
                describe_store_error(&e)
            )
        },
        unlock: VaultNeed::of(&e),
    };
    // Copies of the dropped keys in the OS keychain that the current backend does not cover (a
    // profile that switched to the vault left some there): taken out as a bookmark delete does,
    // or queued while the keychain is down. With the keychain as the backend the loop below
    // deletes them (with its moved-again guard). Only when there is something to take out, so an
    // unrelated save never retries the pending list against the keychain. Before the typed
    // values are saved, so a new password under the same key is never the one removed.
    let mut left_behind = false;
    if !st.keychain_is_current_backend()
        && !proven.is_empty()
        && st.purge_keychain_keys(&proven).is_err()
    {
        left_behind = true;
    }
    let ss = secret(&svc).map_err(|e| fail(e, &saved))?;
    // Housekeeping only: a secret that stays behind (a keychain that refuses the delete)
    // is already unusable because its recorded destination no longer matches
    // (nekoterm_store::binding), so this never blocks the new values below. A cancelled wait
    // ends the whole save at once, with one message: every later call would only be refused.
    for k in &keys {
        match st.delete_secret_for(&*ss, k, &saved) {
            Ok(_) => {}
            Err(e) if keychain_wait_ended(&e) => return Err(fail(e, &saved)),
            Err(_) => left_behind = true,
        }
    }
    for (k, v) in ops {
        match v {
            Some(v) => st
                .save_secret_for(&*ss, &k, &v, &saved)
                .map_err(|e| match e {
                    nekoterm_store::Error::DestinationChanged { .. } => {
                        let mut f = fail(e, &saved);
                        f.message = SECRET_MOVED_AFTER_SAVE.into();
                        // Show where the bookmark is now, not the old place the typed password
                        // was for. Everything the user edited is in `saved` already.
                        f.rebase = st
                            .get_bookmark(&saved.id)
                            .ok()
                            .map(|now| (now.clone(), now));
                        f
                    }
                    e => fail(e, &saved),
                })?,
            None => {
                st.delete_secret_for(&*ss, &k, &saved)
                    .map_err(|e| fail(e, &saved))?;
            }
        }
    }
    Ok((saved, lost, left_behind))
}

/// The user cancelled the wait for the keychain (or it ran out, or its dialog was closed, or an
/// earlier dialog is still open): nothing more is asked of it.
fn keychain_wait_ended(e: &nekoterm_store::Error) -> bool {
    use nekoterm_store::Error as E;
    matches!(e, E::KeychainCancelled | E::KeychainStillWaiting)
}

/// Which typed secrets belong to a bookmark of this kind: SSH has all of them, a telnet bookmark
/// has only its login password, and only while "automatic login" is ticked (the field is hidden
/// otherwise, so a secret in it is never saved); nothing else has any.
fn secrets_belong(kind: &Kind, telnet_login: bool) -> (bool, bool, bool, bool) {
    match kind {
        Kind::Ssh => (true, true, true, true),
        Kind::Telnet => (telnet_login, false, false, false),
        Kind::Rdp | Kind::Vnc => (true, false, false, false),
        _ => (false, false, false, false),
    }
}

/// SSH and telnet use the same password field, but a password typed for one kind is not the
/// other's: switching between kinds clears it.
fn password_survives_switch(from: &Kind, to: &Kind) -> bool {
    from == to
}

impl TypedSecrets {
    /// Drop what does not belong to a bookmark of `kind`: a secret typed for one kind is never saved
    /// under another.
    fn retain_for(&mut self, kind: &Kind, telnet_login: bool) {
        let (pw, pp, proxy, hops) = secrets_belong(kind, telnet_login);
        if !pw {
            self.password = None;
        }
        if !pp {
            self.passphrase = None;
        }
        if !proxy {
            self.proxy_password = None;
        }
        if !hops {
            self.hops.clear();
            self.remove_hops.clear();
        }
    }
}

/// What the password vault needs before a password can be saved or read: there is none yet
/// (a master password is made), or it is locked (the master password is typed).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VaultNeed {
    Create,
    Unlock,
}

impl VaultNeed {
    fn of(e: &nekoterm_store::Error) -> Option<VaultNeed> {
        use nekoterm_store::Error as E;
        match e {
            E::VaultNotInitialised => Some(VaultNeed::Create),
            E::VaultLocked | E::VaultChanged => Some(VaultNeed::Unlock),
            _ => None,
        }
    }

    /// The button that opens the dialog for it: it names what will happen.
    fn button(self) -> &'static str {
        match self {
            VaultNeed::Create => "Create master password...",
            VaultNeed::Unlock => "Unlock...",
        }
    }

    fn reason(self) -> &'static str {
        match self {
            VaultNeed::Create => "Create a master password to save passwords for this bookmark.",
            VaultNeed::Unlock => "Unlock the vault to save or read passwords for this bookmark.",
        }
    }
}

/// What closing the editor asks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CloseAsk {
    /// Nothing is lost: close at once.
    No,
    /// "Discard changes?": the form or a typed password was not saved.
    Discard,
    /// The bookmark was saved and only its typed password waits for the vault: closing drops that
    /// password, so it is said so (not "unsaved changes", which the screen contradicts).
    PasswordNotSaved,
}

fn close_ask(form_changed: bool, typed_secrets: bool, password_save_waiting: bool) -> CloseAsk {
    match (form_changed, typed_secrets, password_save_waiting) {
        (false, false, _) => CloseAsk::No,
        (false, true, true) => CloseAsk::PasswordNotSaved,
        _ => CloseAsk::Discard,
    }
}

/// The question for `ask` (none for `CloseAsk::No`): both start on "Keep editing".
fn close_question(ask: CloseAsk, then: crate::app::ConfirmThen) -> Option<ConfirmSpec> {
    match ask {
        CloseAsk::No => None,
        CloseAsk::Discard => Some(ConfirmSpec::leave_form(
            "Discard changes?",
            "This bookmark has unsaved changes. Close the editor and lose them?",
            "Discard",
            then,
        )),
        CloseAsk::PasswordNotSaved => Some(ConfirmSpec::leave_form(
            "Close without the password?",
            "The bookmark is saved. Its password was not saved. Close anyway?",
            "Close anyway",
            then,
        )),
    }
}

/// `hops`: also those of the typed-in jump hosts (two reads for each).
fn probe_secret_status(svc: &crate::app::Services, b: &Bookmark, hops: bool) -> SecretStatus {
    let st = svc.store();
    let mut status = SecretStatus {
        hops: HashMap::new(),
        password: Saved::Unknown,
        passphrase: Saved::Unknown,
        proxy: Saved::Unknown,
        store: None,
        problem: None,
        unlock: None,
    };
    match svc.secret_store() {
        Ok(ss) => {
            status.store = Some(ss.kind());
            let probe = |k: SecretKey| -> Result<Saved, nekoterm_store::Error> {
                // Through the same check a connection uses, so the editor never promises a
                // saved secret that will not be used.
                Ok(match st.read_secret(&*ss, &k, Some(b))? {
                    nekoterm_store::SecretRead::Value(v) if !v.is_empty() => Saved::Yes,
                    nekoterm_store::SecretRead::Value(_) => Saved::No,
                    // Nothing here: say where one may be. The keychain is never asked from here
                    // (it can raise an unlock prompt); Settings, Security looks when asked to.
                    nekoterm_store::SecretRead::Absent => st
                        .secret_location(&k, &*ss, None)
                        .map_or(Saved::No, saved_when_absent),
                    nekoterm_store::SecretRead::Unbound => Saved::Elsewhere,
                    nekoterm_store::SecretRead::Unrecorded => Saved::Unverified,
                })
            };
            let r = (|| -> Result<(), nekoterm_store::Error> {
                status.password = probe(SecretKey::password(&b.id))?;
                status.passphrase = probe(SecretKey::passphrase(&b.id))?;
                status.proxy = probe(SecretKey::proxy_password(&b.id))?;
                if let Session::Ssh(s) = &b.session
                    && hops
                {
                    for j in &s.jump_chain {
                        let nekoterm_store::model::JumpHost::Inline(h) = j else {
                            continue;
                        };
                        for slot in [slots::hop_password(&h.id), slots::hop_passphrase(&h.id)] {
                            let v = probe(SecretKey::new(&b.id, slot.clone()))?;
                            status.hops.insert(slot, v);
                        }
                    }
                }
                Ok(())
            })();
            if let Err(e) = r {
                status.unlock = VaultNeed::of(&e);
                status.problem = Some(describe_store_error(&e));
            }
        }
        Err(e) => {
            status.unlock = VaultNeed::of(&e);
            status.problem = Some(describe_store_error(&e));
        }
    }
    status
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum LoadState {
    Loading,
    Ready,
    Failed(String),
}

fn strip_removed_saved_secrets(
    mut saved: SavedSecrets,
    plan: &crate::connect::ConnectPlan,
    target: usize,
    (rm_pw, rm_pp, rm_proxy): (bool, bool, bool),
    store: &nekoterm_store::Store,
    token: nekoterm_store::lease::LockToken,
) -> SavedSecrets {
    if !rm_pw && !rm_pp && !rm_proxy {
        return saved;
    }
    let mut filtered = crate::connect::prompter::SecretSet::default();
    for hop in &plan.hops {
        if !(rm_pw && hop.index == target)
            && let Some(pw) = saved.password(hop.index)
        {
            filtered.passwords.insert(hop.index, pw);
        }
        if !(rm_pp && hop.index == target)
            && let Some(pp) = saved.passphrase(hop.index)
        {
            filtered.passphrases.insert(hop.index, pp);
        }
    }
    if !rm_proxy {
        filtered.proxy_password = saved.proxy_password();
    }
    saved.release();
    SavedSecrets::from_lease(store.lease(token, filtered))
}

/// The saved secrets without those of the jump host slots the form is removing.
fn without_removed_hops(
    mut saved: SavedSecrets,
    plan: &crate::connect::ConnectPlan,
    b: &Bookmark,
    removed: &[String],
    store: &nekoterm_store::Store,
    token: LockToken,
) -> SavedSecrets {
    let mut set = crate::connect::prompter::SecretSet::default();
    for hop in &plan.hops {
        let id = hop.inline_id.as_deref().filter(|_| hop.owner == b.id);
        if let Some(v) = saved
            .password(hop.index)
            .filter(|_| !id.is_some_and(|i| removed.contains(&slots::hop_password(i))))
        {
            set.passwords.insert(hop.index, v);
        }
        if let Some(v) = saved
            .passphrase(hop.index)
            .filter(|_| !id.is_some_and(|i| removed.contains(&slots::hop_passphrase(i))))
        {
            set.passphrases.insert(hop.index, v);
        }
    }
    set.proxy_password = saved.proxy_password();
    saved.release();
    SavedSecrets::from_lease(store.lease(token, set))
}

pub struct BookmarkEditor {
    focus: FocusHandle,
    target: EditTarget,
    base: Option<Bookmark>,
    m: FormModel,
    initial: FormModel,
    fields: HashMap<String, Entity<TextField>>,
    field_subs: Vec<Subscription>,
    password: Entity<TextField>,
    passphrase: Entity<TextField>,
    proxy_password: Entity<TextField>,
    hop_pw: HashMap<String, Entity<TextField>>,
    hop_pw_subs: HashMap<String, Subscription>,
    reveal: bool,
    group_select: Entity<Select>,
    theme_select: Entity<Select>,
    profile_select: Entity<Select>,
    hop_selects: Vec<Option<Entity<Select>>>,
    /// The picker of the jump host row in Basics while there is no jump host (choosing a saved
    /// bookmark adds it as the first hop).
    via_select: Option<Entity<Select>>,
    select_subs: Vec<Subscription>,
    ssh_choices: Vec<(String, String)>,
    errors: Vec<FieldError>,
    /// Fields the user has edited: only these are judged before Save or Test is pressed.
    touched: TouchedFields,
    /// Save or Test was pressed: every field is judged from now on.
    attempted: bool,
    load_state: LoadState,
    status: SecretStatus,
    /// Invalidates stale secret-status probes across vault unlock / load transitions.
    status_checks: crate::bg_image::Latest,
    /// The Jump hosts section has been open: the saved secrets of its hosts are read too. Each is
    /// a decryption that most visits to the editor have no use for.
    hops_wanted: bool,
    remove_password: bool,
    remove_passphrase: bool,
    remove_proxy_password: bool,
    /// Jump host slots whose saved secret is to be removed.
    remove_hops: HashSet<String>,
    /// "Test lookup" per slot.
    lookups: HashMap<String, ref_ui::LookupTest>,
    lookup_checks: crate::bg_image::Latest,
    /// Why the last "Paste a reference" gave nothing, and where.
    paste_error: Option<(String, String)>,
    /// Stops the lookups of the running connection test.
    test_cancel: Option<ref_ui::CancelOnDrop>,
    save_error: Option<String>,
    save_retry: SaveRetry,
    saving: bool,
    test: TestState,
    /// The running connection test: dropping it (the editor closes, a new test starts) aborts it.
    test_guard: Option<crate::connect::test_conn::TestGuard>,
    _test_wait: Option<gpui::Task<()>>,
    /// Invalidates stale SSH test prep / result callbacks when a test is aborted or superseded.
    test_checks: crate::bg_image::Latest,
    /// The last test ran without saved passwords because the vault is locked.
    test_needs_unlock: bool,
    /// Bumped on every edit of the form; a test result is only current for the generation it ran with.
    test_gen: u64,
    /// What ssh_config contributes to the host typed in the form (see `refresh_config_hint`).
    config_hint: Option<crate::connect::ConfigHint>,
    hint_key: Option<String>,
    /// Invalidates out-of-order ssh_config hint lookups when the host or kind changes.
    hint_checks: crate::bg_image::Latest,
    /// Generation-guarded background inspection of the SSH key file (FIDO2 hardware key detection).
    key_inspect: form::KeyInspectState,
    test_ran_gen: u64,
    /// The folding sections that are open.
    folds: std::collections::HashSet<Fold>,
    /// Keeps the focused row in view while tabbing.
    row_focus: RowFocusPool,
    scroll: ScrollHandle,
    palette: Palette,
    /// The serial port combo (telnet, serial and logging sections live in `stream_ui.rs`).
    st_ui: stream_ui::StreamUi,
    _subs: Vec<Subscription>,
}

impl EventEmitter<AppRequest> for BookmarkEditor {}

impl Focusable for BookmarkEditor {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl BookmarkEditor {
    pub fn new(target: EditTarget, window: &mut Window, cx: &mut Context<Self>) -> BookmarkEditor {
        let p = palette::current(cx);
        let (m, base) = match &target {
            EditTarget::New { group_id, prefill } => match prefill {
                Some(b) => (FormModel::from_prefill(b), None),
                None => (FormModel::new_ssh(group_id.clone()), None),
            },
            EditTarget::Existing(_) => (FormModel::new_ssh(None), None),
        };
        let mut m = m;
        if let EditTarget::New {
            group_id,
            prefill: Some(_),
        } = &target
        {
            m.group_id = group_id.clone().or(m.group_id.take());
        }
        let secret = |id: &'static str, cx: &mut Context<Self>| {
            cx.new(|cx| {
                let mut f = TextField::new(id, cx).masked();
                f.set_palette(p);
                f
            })
        };
        let password = secret("secret-password", cx);
        let passphrase = secret("secret-passphrase", cx);
        let proxy_password = secret("secret-proxy-password", cx);
        let group_select = cx.new(|cx| {
            Select::new(
                vec![SelectOption::new("", "(top level)")],
                Some(String::new()),
                p,
                cx,
            )
        });
        let theme_select = cx.new(|cx| {
            Select::new(
                vec![SelectOption::new("", inherit::INHERITED)],
                Some(String::new()),
                p,
                cx,
            )
        });
        let profile_select = cx.new(|cx| {
            Select::new(
                vec![SelectOption::new("", inherit::INHERITED)],
                Some(String::new()),
                p,
                cx,
            )
        });
        let mut subs = Vec::new();
        for f in [&password, &passphrase, &proxy_password] {
            subs.push(cx.subscribe_in(
                f,
                window,
                |this, _f, ev: &FieldEvent, window, cx| match ev {
                    FieldEvent::Changed => this.on_changed(cx),
                    FieldEvent::Submit => this.try_save(window, cx),
                    FieldEvent::Cancel => this.request_close(window, cx),
                },
            ));
        }
        subs.push(
            cx.subscribe(&group_select, |this, _s, ev: &SelectEvent, cx| {
                let SelectEvent::Changed(v) = ev;
                this.m.group_id = (!v.is_empty()).then(|| v.clone());
                this.on_changed(cx);
            }),
        );
        subs.push(
            cx.subscribe(&theme_select, |this, _s, ev: &SelectEvent, cx| {
                let SelectEvent::Changed(v) = ev;
                this.m.theme_id = (!v.is_empty()).then(|| v.clone());
                this.on_changed(cx);
            }),
        );
        subs.push(
            cx.subscribe(&profile_select, |this, _s, ev: &SelectEvent, cx| {
                let SelectEvent::Changed(v) = ev;
                this.m.profile_id = (!v.is_empty()).then(|| v.clone());
                // What the empty Theme and font rows inherit depends on the profile chosen.
                this.refresh_inherited(cx);
                this.on_changed(cx);
            }),
        );
        subs.push(cx.observe_global::<app::ProfilesGlobal>(|this, cx| {
            let profiles = app::profiles(cx);
            this.fill_profile_select(&profiles, cx);
            this.refresh_inherited(cx);
            cx.notify();
        }));
        // A change of the password managers' settings makes a lookup's result stale.
        let mut managers = app::settings(cx)
            .extra
            .get(crate::ext_secrets_bridge::SETTING_KEY)
            .cloned();
        subs.push(cx.observe_global::<app::SettingsGlobal>(move |this, cx| {
            let now = app::settings(cx)
                .extra
                .get(crate::ext_secrets_bridge::SETTING_KEY)
                .cloned();
            if now != managers {
                managers = now;
                this.lookups.clear();
                cx.notify();
            }
        }));
        let touched = TouchedFields::new(m.jumps.len(), m.forwards.len(), m.env.len());
        let st_ui = stream_ui::StreamUi::new(p, cx);
        let mut ed = BookmarkEditor {
            st_ui,
            focus: cx.focus_handle(),
            target,
            base,
            initial: m.clone(),
            m,
            fields: HashMap::new(),
            field_subs: Vec::new(),
            password,
            passphrase,
            proxy_password,
            hop_pw: HashMap::new(),
            hop_pw_subs: HashMap::new(),
            reveal: false,
            group_select,
            theme_select,
            profile_select,
            hop_selects: Vec::new(),
            via_select: None,
            select_subs: Vec::new(),
            ssh_choices: Vec::new(),
            errors: Vec::new(),
            touched,
            attempted: false,
            load_state: LoadState::Loading,
            status: SecretStatus {
                hops: HashMap::new(),
                password: Saved::Unknown,
                passphrase: Saved::Unknown,
                proxy: Saved::Unknown,
                store: None,
                problem: None,
                unlock: None,
            },
            status_checks: crate::bg_image::Latest::default(),
            hops_wanted: false,
            remove_password: false,
            remove_passphrase: false,
            remove_proxy_password: false,
            remove_hops: HashSet::new(),
            lookups: HashMap::new(),
            lookup_checks: crate::bg_image::Latest::default(),
            paste_error: None,
            test_cancel: None,
            save_error: None,
            save_retry: SaveRetry::None,
            saving: false,
            test: TestState::Idle,
            test_guard: None,
            _test_wait: None,
            test_checks: crate::bg_image::Latest::default(),
            test_needs_unlock: false,
            test_gen: 0,
            config_hint: None,
            hint_key: None,
            hint_checks: crate::bg_image::Latest::default(),
            key_inspect: form::KeyInspectState::default(),
            test_ran_gen: 0,
            folds: Default::default(),
            row_focus: RowFocusPool::default(),
            scroll: ScrollHandle::new(),
            palette: p,
            _subs: subs,
        };
        ed.folds = form::initial_folds(&ed.m, matches!(ed.target, EditTarget::New { .. }));
        ed.rebuild(window, cx);
        ed.load(window, cx);
        if let Some(t) = ed.fields.get("title") {
            t.read(cx).focus(window);
        }
        ed
    }

    // ------------------------------------------------------------- loading

    fn load(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let existing = match &self.target {
            EditTarget::Existing(id) => Some(id.clone()),
            _ => None,
        };
        let status_tok = self.status_checks.next();
        let svc = app::services(cx);
        bg_in(
            window,
            cx,
            move || {
                let svc = svc.ok_or_else(|| "The data store is not open.".to_string())?;
                let st = svc.store();
                let b = match &existing {
                    Some(id) => Some(st.get_bookmark(id).map_err(|e| describe_store_error(&e))?),
                    None => None,
                };
                let groups = st.list_groups().map_err(|e| describe_store_error(&e))?;
                let ssh: Vec<(String, String)> = st
                    .list_summaries()
                    .map_err(|e| describe_store_error(&e))?
                    .into_iter()
                    .filter(|s| s.kind == "ssh")
                    .map(|s| (s.id, format!("{} ({}@{})", s.title, s.username, s.host)))
                    .collect();
                let status = match &b {
                    Some(b) => probe_secret_status(&svc, b, false),
                    None => SecretStatus {
                        hops: HashMap::new(),
                        password: Saved::Unknown,
                        passphrase: Saved::Unknown,
                        proxy: Saved::Unknown,
                        store: None,
                        problem: None,
                        unlock: None,
                    },
                };
                Ok::<_, String>((b, groups, ssh, status))
            },
            move |this, r, window, cx| {
                match r {
                    Err(e) => this.load_state = LoadState::Failed(e),
                    Ok((b, groups, ssh, status)) => {
                        this.load_state = LoadState::Ready;
                        if let Some(b) = b {
                            this.m = FormModel::from_bookmark(&b);
                            this.initial = this.m.clone();
                            this.touched.reset(
                                this.m.jumps.len(),
                                this.m.forwards.len(),
                                this.m.env.len(),
                            );
                            this.folds = form::initial_folds(&this.m, false);
                            this.base = Some(b);
                        } else if let EditTarget::New {
                            prefill: Some(p),
                            group_id,
                        } = &this.target
                        {
                            let _ = (p, group_id);
                        }
                        if this.status_checks.is_current(status_tok) {
                            this.status = status;
                        } else if this.base.is_some() {
                            // The vault unlocked while load() was in flight: re-probe now that we have the bookmark.
                            this.refresh_secret_status(window, cx);
                        }
                        this.ssh_choices = ssh;
                        let opts: Vec<SelectOption> = group_options(&groups)
                            .into_iter()
                            .map(|(v, l)| SelectOption::new(v, l))
                            .collect();
                        let gid = this.m.group_id.clone().unwrap_or_default();
                        this.group_select.update(cx, |s, cx| {
                            s.set_options(opts, cx);
                            s.set_selected(Some(&gid), cx);
                        });
                        let profiles = app::profiles(cx);
                        this.fill_profile_select(&profiles, cx);
                        this.refresh_inherited(cx);
                        this.rebuild(window, cx);
                        // rebuild() recreates the fields: keep the keyboard on the first one.
                        if let Some(t) = this.fields.get("title") {
                            t.read(cx).focus(window);
                        }
                    }
                }
                cx.notify();
            },
        );
    }

    /// The text of a row's empty choice: the one word for it and what it resolves to now, for
    /// the profile the form shows.
    fn inherited_text(&self, field: inherit::Field, cx: &gpui::App) -> String {
        inherit::text_for(
            field,
            self.m.profile_id.as_deref(),
            &app::settings(cx),
            &app::profiles(cx),
            &app::themes(cx),
        )
    }

    /// The Theme choice and the font rows say what leaving them empty gives; read again when the
    /// profile choice, the profile list or the themes change.
    fn refresh_inherited(&mut self, cx: &mut Context<Self>) {
        let mut topts = vec![SelectOption::new(
            "",
            self.inherited_text(inherit::Field::Theme, cx),
        )];
        topts.extend(
            app::themes(cx)
                .iter()
                .map(|t| SelectOption::new(t.id.clone(), t.name.clone())),
        );
        let tid = self.m.theme_id.clone().unwrap_or_default();
        self.theme_select.update(cx, |s, cx| {
            s.set_options(topts, cx);
            s.set_selected(Some(&tid), cx);
        });
        for (id, field) in [
            ("font_family", inherit::Field::FontFamily),
            ("font_size", inherit::Field::FontSize),
        ] {
            let text = self.inherited_text(field, cx);
            if let Some(f) = self.fields.get(id) {
                f.update(cx, |f, cx| f.set_placeholder(text, cx));
            }
        }
    }

    /// Fill the Profile choice from the app's profile list. An id that names no profile shows
    /// the "not found" text instead of a name (and is dropped when the editor saves unchanged).
    fn fill_profile_select(
        &mut self,
        profiles: &[nekoterm_store::profiles::Profile],
        cx: &mut Context<Self>,
    ) {
        let mut opts = vec![SelectOption::new(
            "",
            inherit::no_profile_text(&app::settings(cx), profiles),
        )];
        opts.extend(
            profiles
                .iter()
                .map(|p| SelectOption::new(p.id.clone(), p.name.clone())),
        );
        let missing = profile_missing(self.m.profile_id.as_deref(), profiles);
        let sel = if missing {
            None
        } else {
            Some(self.m.profile_id.clone().unwrap_or_default())
        };
        self.profile_select.update(cx, |s, cx| {
            s.set_placeholder(PROFILE_NOT_FOUND);
            s.set_options(opts, cx);
            s.set_selected(sel.as_deref(), cx);
        });
    }

    /// Sync the header Select widgets (`group_select`, `profile_select`, `theme_select`) and
    /// inherited placeholders to `self.m` (after a reload or rebase replaces `self.m`).
    fn sync_header_selects(&mut self, cx: &mut Context<Self>) {
        let gid = self.m.group_id.clone().unwrap_or_default();
        self.group_select.update(cx, |s, cx| {
            s.set_selected(Some(&gid), cx);
        });
        let profiles = app::profiles(cx);
        self.fill_profile_select(&profiles, cx);
        self.refresh_inherited(cx);
    }

    // --------------------------------------------------------- field plumbing

    fn placeholder(id: &str) -> &'static str {
        match id {
            "title" => "A name for this bookmark",
            "host" => "host name or address",
            "user" => "login name",
            "key_path" | "cert_path" => "path to the file",
            "agent_path" => "empty = SSH_AUTH_SOCK",
            "proxy_host" => "proxy host",
            "proxy_user" => "optional",
            "proxy_command" => "e.g. nc -X 5 -x proxy:1080 %h %p",
            "keepalive_interval" => "empty = default (0 = off)",
            "keepalive_max" => "empty = default",
            "mosh_ports" => "empty = 60000:61000",
            "et_port" => "empty = 2022",
            "server_path" => "empty = found on the host",
            "session_address" => "empty = the address SSH reaches",
            "start_dir" => "empty = the login directory",
            "startup_input" => "one line, typed into the shell after login",
            "s_port" => "/dev/ttyUSB0 or COM3",
            "s_baud" => "115200",
            "t_connect_timeout" => "empty = 15 s default",
            "t_keepalive" => "empty = 60 s default (0 = off)",
            "rdp_domain" => "optional (e.g. CORP)",
            "rdp_width" => "1280",
            "rdp_height" => "720",
            "shell" => "empty = the default shell",
            i if i.starts_with("jump.") && i.ends_with(".port") => "22",
            "color" => "#rrggbb",
            "tags" => "comma separated",
            "description" => "notes about this host",
            i if i.ends_with("bind_host") => "empty = loopback only",
            i if i.ends_with(".name") => "name (optional)",
            i if i.ends_with("dest_host") => "destination host",
            i if i.ends_with(".k") => "NAME",
            i if i.ends_with(".v") => "value",
            _ => "",
        }
    }

    fn is_numeric_id(id: &str) -> bool {
        matches!(
            id,
            "port"
                | "proxy_port"
                | "keepalive_interval"
                | "keepalive_max"
                | "et_port"
                | "t_connect_timeout"
                | "t_keepalive"
                | "s_baud"
                | "rdp_width"
                | "rdp_height"
        ) || id.ends_with(".port")
            || id.ends_with("bind_port")
            || id.ends_with("dest_port")
    }

    /// Read the jump hosts' statuses the first time their section is on screen, however it was
    /// opened.
    fn probe_shown_hops(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let shown = matches!(self.m.kind, Kind::Ssh)
            && self.folds.contains(&Fold::Advanced)
            && self.folds.contains(&Fold::Jumps);
        if shown && !self.hops_wanted && self.base.is_some() {
            self.hops_wanted = true;
            self.refresh_secret_status(window, cx);
        }
    }

    /// Re-probe saved-secret statuses for the loaded bookmark after the vault unlocks.
    fn refresh_secret_status(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(bookmark) = self.base.clone() else {
            return;
        };
        let Some(svc) = app::services(cx) else {
            return;
        };
        let hops = self.hops_wanted;
        let tok = self.status_checks.next();
        bg_in(
            window,
            cx,
            move || probe_secret_status(&svc, &bookmark, hops),
            move |this, status, _window, cx| {
                if !this.status_checks.is_current(tok) {
                    return;
                }
                this.status = status;
                if this.status.password.none_here() {
                    this.remove_password = false;
                }
                if this.status.passphrase.none_here() {
                    this.remove_passphrase = false;
                }
                if this.status.proxy.none_here() {
                    this.remove_proxy_password = false;
                }
                let status = &this.status;
                this.remove_hops
                    .retain(|s| status.hops.get(s).is_some_and(|v| !v.none_here()));
                cx.notify();
            },
        );
    }

    pub(super) fn mark_touched(&mut self, id: &str) {
        self.touched.mark(id);
    }

    fn make_field(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<TextField> {
        let text = self.m.get_text(id).unwrap_or_default();
        // The usual SSH port is shown, not typed in: typing then replaces it (an empty port is 22).
        let ph: String = match id {
            "port" if self.m.kind == Kind::Ssh => "22".into(),
            "font_family" => self.inherited_text(inherit::Field::FontFamily, cx),
            "font_size" => self.inherited_text(inherit::Field::FontSize, cx),
            _ => match form::parse_field_id(id) {
                Some((slot, i)) => self
                    .m
                    .refs
                    .get(slot)
                    .and_then(|r| r.fields().into_iter().find(|(n, ..)| *n == i))
                    .map_or("", |(.., ph)| ph)
                    .into(),
                None => Self::placeholder(id).into(),
            },
        };
        let idc = id.to_string();
        let multiline = id == "description";
        let numeric = Self::is_numeric_id(id);
        let p = self.palette;
        let ent = cx.new(|cx| {
            let mut f = TextField::new(format!("editor-{idc}"), cx).placeholder(ph);
            f.set_palette(p);
            if multiline {
                f = f.multiline(3);
            }
            if numeric {
                f = f.with_charset(Charset::Digits).with_max_chars(6);
            }
            f.with_text(&text)
        });
        let touched_id = id.to_string();
        self.field_subs.push(cx.subscribe_in(
            &ent,
            window,
            move |this, _f, ev: &FieldEvent, window, cx| match ev {
                FieldEvent::Changed => {
                    this.mark_touched(&touched_id);
                    this.on_changed(cx)
                }
                FieldEvent::Submit => this.try_save(window, cx),
                FieldEvent::Cancel => this.request_close(window, cx),
            },
        ));
        ent
    }

    /// Recreate every text field and list-row select from the model.
    fn rebuild(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.fields.clear();
        self.field_subs.clear();
        for id in self.m.text_ids() {
            let e = self.make_field(&id, window, cx);
            self.fields.insert(id, e);
        }
        let live_hops: HashSet<&str> = self.m.jumps.iter().map(|h| h.id.as_str()).collect();
        self.hop_pw.retain(|id, _| live_hops.contains(id.as_str()));
        self.hop_pw_subs
            .retain(|id, _| live_hops.contains(id.as_str()));
        self.rebuild_selects(window, cx);
        // New fields start without the "from ssh_config" placeholders; put them back and look the host up again.
        self.apply_hint_placeholders(cx);
        self.hint_key = None;
        self.refresh_config_hint(cx);
        self.refresh_key_info(cx);
        self.revalidate(cx);
        cx.notify();
    }

    fn rebuild_selects(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.select_subs.clear();
        self.hop_selects.clear();
        self.via_select = None;
        let p = self.palette;
        let choices = self.ssh_choices.clone();
        let own = self.base.as_ref().map(|b| b.id.clone());
        if self.m.kind == Kind::Ssh && form::via_row(&self.m.jumps) == form::ViaRow::None {
            let mut opts = vec![SelectOption::new("", "(none)")];
            opts.extend(
                choices
                    .iter()
                    .filter(|(id, _)| Some(id) != own.as_ref())
                    .map(|(id, l)| SelectOption::new(id.clone(), l.clone())),
            );
            let s = cx.new(|cx| Select::new(opts, Some(String::new()), p, cx));
            self.select_subs.push(cx.subscribe_in(
                &s,
                window,
                move |_this, _s, ev: &SelectEvent, window, cx| {
                    let SelectEvent::Changed(v) = ev;
                    if v.is_empty() {
                        return;
                    }
                    let v = v.clone();
                    // Rebuilding drops this subscription: do it after the event.
                    cx.defer_in(window, move |this, window, cx| {
                        this.mutate(window, cx, |m, t| {
                            if form::via_row(&m.jumps) == form::ViaRow::None {
                                let mut h = HopForm::new_ref();
                                h.bookmark_id = v;
                                m.jumps.push(h);
                                t.push_jump();
                            }
                        });
                        this.on_changed(cx);
                    });
                },
            ));
            self.via_select = Some(s);
        }
        for (i, h) in self.m.jumps.clone().iter().enumerate() {
            if !h.is_ref {
                self.hop_selects.push(None);
                continue;
            }
            let mut opts = vec![SelectOption::new("", "(choose a bookmark)")];
            opts.extend(
                choices
                    .iter()
                    .filter(|(id, _)| Some(id) != own.as_ref())
                    .map(|(id, l)| SelectOption::new(id.clone(), l.clone())),
            );
            let sel = h.bookmark_id.clone();
            let s = cx.new(|cx| Select::new(opts, Some(sel), p, cx));
            self.select_subs.push(cx.subscribe_in(
                &s,
                window,
                move |this, _s, ev: &SelectEvent, _w, cx| {
                    let SelectEvent::Changed(v) = ev;
                    if let Some(h) = this.m.jumps.get_mut(i) {
                        h.bookmark_id = v.clone();
                    }
                    this.on_changed(cx);
                },
            ));
            self.hop_selects.push(Some(s));
        }
    }

    /// Copy text from the fields into the model.
    fn sync(&mut self, cx: &gpui::App) {
        for (id, f) in &self.fields {
            let t = f.read(cx).text().to_string();
            self.m.set_text(id, &t);
        }
    }

    fn revalidate(&mut self, cx: &mut Context<Self>) {
        self.sync(cx);
        self.errors = validate_form_with(&self.m, config_supplies_user(self.config_hint.as_ref()));
        let touched = self.touched.positional_set();
        let bad: Vec<String> = visible_errors(&self.errors, &touched, self.attempted)
            .into_iter()
            .filter(|e| e.severity == Severity::Error)
            .map(|e| e.id.clone())
            .collect();
        for (id, f) in &self.fields {
            let invalid = bad.contains(id);
            f.update(cx, |f, cx| f.set_invalid(invalid, cx));
        }
    }

    /// A login choice that hides the password or passphrase row: what was typed there is cleared
    /// (it would be saved without being shown), with one line saying so.
    fn clear_hidden_secrets(&mut self, cx: &mut Context<Self>) {
        // The model must be what the fields hold now (a cleared Key file changes the rows).
        self.sync(cx);
        if self.m.kind != Kind::Ssh {
            return;
        }
        let shown = self.shown_secret_rows();
        let (pw, pp) = form::secrets_hidden_by(
            &shown,
            !self.password.read(cx).text().is_empty(),
            !self.passphrase.read(cx).text().is_empty(),
        );
        if pw {
            self.password.update(cx, |f, cx| f.clear(cx));
        }
        if pp {
            self.passphrase.update(cx, |f, cx| f.clear(cx));
        }
        if let Some(msg) = form::hidden_secrets_toast(pw, pp) {
            cx.emit(AppRequest::Toast(ToastLevel::Info, msg.into()));
        }
    }

    fn on_changed(&mut self, cx: &mut Context<Self>) {
        self.test_gen = self.test_gen.wrapping_add(1);
        self.save_error = None;
        self.save_retry = SaveRetry::None;
        self.revalidate(cx);
        // After revalidate: it reads the fields into the model, and which rows are shown
        // depends on it.
        self.clear_hidden_secrets(cx);
        self.refresh_config_hint(cx);
        self.refresh_key_info(cx);
        cx.notify();
    }

    /// Inspect `m.key_path` off the UI thread (bounded 64 KiB, no passphrase prompt) to surface
    /// inline FIDO2 hardware security key guidance. Uses a monotonic `key_inspect_gen` so stale
    /// callbacks from earlier paths are ignored.
    fn refresh_key_info(&mut self, cx: &mut Context<Self>) {
        let Some((inspect_gen, path)) = self
            .key_inspect
            .begin_for(matches!(self.m.kind, Kind::Ssh), &self.m.key_path)
        else {
            return;
        };
        bg(
            cx,
            move || {
                let info = nekoterm_core::ssh::inspect_key_file(std::path::Path::new(&path)).ok();
                (inspect_gen, path, info)
            },
            move |this, (done_gen, done_path, info), cx| {
                if this.key_inspect.apply(
                    done_gen,
                    &done_path,
                    matches!(this.m.kind, Kind::Ssh),
                    &this.m.key_path,
                    info,
                ) {
                    cx.notify();
                }
            },
        );
    }

    /// Look the host up in ssh_config (in the background) and show what it would contribute:
    /// a line under the host, and "from ssh_config: ..." as the placeholder of the user and key
    /// fields. Only when the host changed since the last look.
    fn refresh_config_hint(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.m.kind, Kind::Ssh) {
            self.hint_checks.next();
            self.hint_key = None;
            if self.config_hint.take().is_some() {
                self.apply_hint_placeholders(cx);
                self.revalidate(cx);
            }
            return;
        }
        let host = self.m.host.trim().to_string();
        if self.hint_key.as_ref() == Some(&host) {
            return;
        }
        self.hint_key = Some(host.clone());
        // Clear any hint belonging to the previous host immediately so validation does not treat
        // the new host as an ssh_config alias while the background lookup is in flight.
        if self.config_hint.take().is_some() {
            self.apply_hint_placeholders(cx);
            self.revalidate(cx);
        }
        let tok = self.hint_checks.next();
        bg(
            cx,
            move || {
                let hint = crate::connect::config_hint(&host);
                (host, hint)
            },
            move |this, (host, hint), cx| {
                if !this.hint_checks.is_current(tok)
                    || !matches!(this.m.kind, Kind::Ssh)
                    || this.m.host.trim() != host
                {
                    return;
                }
                if this.config_hint == hint {
                    return;
                }
                this.config_hint = hint;
                this.apply_hint_placeholders(cx);
                this.revalidate(cx);
                cx.notify();
            },
        );
    }

    /// "from ssh_config: ..." as the placeholder of the user and key fields while the config has a value for them.
    fn apply_hint_placeholders(&mut self, cx: &mut Context<Self>) {
        let (u, k) = match &self.config_hint {
            Some(h) => (
                format!("from ssh_config: {}", h.user),
                h.identity_file
                    .as_ref()
                    .map(|i| format!("from ssh_config: {i}")),
            ),
            None => (Self::placeholder("user").to_string(), None),
        };
        let kp = k.unwrap_or_else(|| Self::placeholder("key_path").to_string());
        if let Some(f) = self.fields.get("user") {
            f.update(cx, |f, cx| f.set_placeholder(u, cx));
        }
        if let Some(f) = self.fields.get("key_path") {
            f.update(cx, |f, cx| f.set_placeholder(kp, cx));
        }
    }

    /// Change the model's structure (add / remove / reorder rows) and rebuild the fields.
    fn mutate(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut FormModel, &mut TouchedFields),
    ) {
        self.sync(cx);
        f(&mut self.m, &mut self.touched);
        self.m.prune_refs();
        let slots = self.m.ref_slots();
        self.remove_hops.retain(|s| slots.contains(s));
        self.rebuild(window, cx);
        self.test_gen = self.test_gen.wrapping_add(1);
        self.save_error = None;
        self.save_retry = SaveRetry::None;
    }

    /// Abort any in-flight SSH connection test and clear its state.
    fn abort_test(&mut self) {
        self.test_checks.next();
        self.test = TestState::Idle;
        self.test_guard = None;
        self.test_cancel = None;
        self._test_wait = None;
        self.test_needs_unlock = false;
        self.test_gen = self.test_gen.wrapping_add(1);
    }

    /// The login rows Basics shows now (an SSH bookmark): what is typed into a row that is not
    /// here is never saved. A saved password or passphrase keeps its row, for its Remove switch.
    fn shown_secret_rows(&self) -> Vec<&'static str> {
        if self.m.kind != Kind::Ssh {
            return vec!["password", "passphrase"];
        }
        // A row with a password manager entry stays, as one with a saved password does.
        form::auth_rows_for(
            &self.m,
            self.status.password.is_stored() || self.has_ref(slots::PASSWORD),
            self.status.passphrase.is_stored() || self.has_ref(slots::PASSPHRASE),
        )
    }

    fn typed_secrets(&self, cx: &gpui::App) -> TypedSecrets {
        let get = |e: &Entity<TextField>| {
            let t = e.read(cx).text();
            (!t.is_empty()).then(|| Zeroizing::new(t.to_string()))
        };
        let shown = self.shown_secret_rows();
        let mut t = TypedSecrets {
            password: get(&self.password)
                .filter(|_| shown.contains(&"password") && !self.has_ref(slots::PASSWORD)),
            passphrase: get(&self.passphrase)
                .filter(|_| shown.contains(&"passphrase") && !self.has_ref(slots::PASSPHRASE)),
            proxy_password: get(&self.proxy_password)
                .filter(|_| !self.has_ref(slots::PROXY_PASSWORD)),
            hops: Vec::new(),
            remove_hops: self.remove_hops.iter().cloned().collect(),
        };
        for h in &self.m.jumps {
            if h.is_ref || self.has_ref(&slots::hop_password(&h.id)) {
                continue;
            }
            if let Some(v) = self.hop_pw.get(&h.id).and_then(get) {
                t.hops.push((h.id.clone(), v));
            }
        }
        t.retain_for(&self.m.kind, self.m.st.login);
        t
    }

    /// Choose another kind for a new bookmark. Typed secrets that do not belong to it (an SSH password
    /// or passphrase, a proxy or jump host password) are cleared, with one line saying so.
    fn switch_kind(&mut self, k: Kind, window: &mut Window, cx: &mut Context<Self>) {
        self.sync(cx);
        let changed = self.m.kind != k;
        let (pw, pp, proxy, hops) = secrets_belong(&k, self.m.st.login);
        // SSH and telnet share the password field, but a password typed for one is not the other's.
        let pw = pw && password_survives_switch(&self.m.kind, &k);
        let mut cleared = false;
        for (keep, f) in [
            (pw, &self.password),
            (pp, &self.passphrase),
            (proxy, &self.proxy_password),
        ] {
            if !keep && !f.read(cx).text().is_empty() {
                f.update(cx, |f, cx| f.clear(cx));
                cleared = true;
            }
        }
        if !hops {
            for f in self.hop_pw.values() {
                if !f.read(cx).text().is_empty() {
                    f.update(cx, |f, cx| f.clear(cx));
                    cleared = true;
                }
            }
        }
        if changed {
            self.abort_test();
            self.save_error = None;
            self.save_retry = SaveRetry::None;
            self.config_hint = None;
            self.hint_key = None;
            self.hint_checks.next();
        }
        self.m.set_kind(k);
        self.m.prune_refs();
        self.folds = form::initial_folds(&self.m, matches!(self.target, EditTarget::New { .. }));
        self.rebuild(window, cx);
        if cleared {
            cx.emit(AppRequest::Toast(
                ToastLevel::Info,
                "Typed passwords and passphrases were cleared: they belong to the other type of bookmark."
                    .into(),
            ));
        }
    }

    /// "Automatic login" was unticked: its password field is hidden, so what is typed in it is
    /// cleared (it would otherwise be saved without being shown), with one line saying so.
    fn login_unticked(&mut self, cx: &mut Context<Self>) {
        if self.m.kind != Kind::Telnet
            || self.m.st.login
            || self.password.read(cx).text().is_empty()
        {
            return;
        }
        self.password.update(cx, |f, cx| f.clear(cx));
        cx.emit(AppRequest::Toast(
            ToastLevel::Info,
            "The typed password was cleared: it is only used with automatic login.".into(),
        ));
    }

    fn secrets_dirty(&self, cx: &gpui::App) -> bool {
        let t = self.typed_secrets(cx);
        t.password.is_some()
            || t.passphrase.is_some()
            || t.proxy_password.is_some()
            || !t.hops.is_empty()
            || self.remove_password
            || self.remove_passphrase
            || self.remove_proxy_password
            || !t.remove_hops.is_empty()
    }

    // ------------------------------------------------------------- actions

    fn request_close(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        self.sync(cx);
        let waiting = matches!(self.save_retry, SaveRetry::AfterUnlock { .. });
        let ask = close_ask(
            self.m.differs_from(&self.initial),
            self.secrets_dirty(cx),
            waiting,
        );
        let me = cx.entity();
        let then: crate::app::ConfirmThen = Rc::new(move |_w, cx| {
            me.update(cx, |_, cx| cx.emit(AppRequest::CloseDialog));
        });
        match close_question(ask, then) {
            Some(spec) if !matches!(self.m.kind, Kind::Other(_)) => {
                cx.emit(AppRequest::Open(DialogKind::Confirm(spec)));
            }
            _ => cx.emit(AppRequest::CloseDialog),
        }
    }

    fn build_bookmark(&self) -> Bookmark {
        let mut b = match &self.base {
            Some(b) => b.clone(),
            None => match &self.target {
                EditTarget::New {
                    prefill: Some(p), ..
                } => {
                    let mut b = (**p).clone();
                    b.id = nekoterm_store::util::new_id();
                    b
                }
                _ => Bookmark::new("", Session::Ssh(SshSession::default())),
            },
        };
        self.m.apply_to(&mut b);
        b
    }

    /// The storage in use changed, or saved passwords were moved: where one is has changed, so
    /// read the statuses again.
    pub fn storage_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.base.is_some() {
            self.refresh_secret_status(window, cx);
        }
    }

    /// The vault was unlocked or created: retry the save that was waiting for it, or re-probe
    /// saved-secret statuses for an existing bookmark.
    pub fn vault_unlocked(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.status.problem = None;
        self.status.unlock = None;
        self.test_needs_unlock = false;
        self.status_checks.next();
        if let SaveRetry::AfterUnlock { connect, .. } = std::mem::take(&mut self.save_retry) {
            self.save_error = None;
            self.try_save_with(window, cx, connect);
            if !self.saving && self.base.is_some() {
                self.refresh_secret_status(window, cx);
            }
        } else if self.base.is_some() {
            self.refresh_secret_status(window, cx);
        }
        cx.notify();
    }

    fn is_ready(&self) -> bool {
        matches!(self.load_state, LoadState::Ready)
    }

    fn try_save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.try_save_with(window, cx, false);
    }

    fn try_save_with(&mut self, window: &mut Window, cx: &mut Context<Self>, connect: bool) {
        if !self.is_ready() || self.saving || matches!(self.m.kind, Kind::Other(_)) {
            return;
        }
        self.attempted = true;
        self.revalidate(cx);
        self.folds
            .extend(form::folds_with_errors(&self.m.kind, &self.errors));
        if has_blocking(&self.errors) {
            cx.notify();
            return;
        }
        self.save(connect, Pick::Ask, window, cx);
    }

    fn save(&mut self, connect: bool, pick: Pick, window: &mut Window, cx: &mut Context<Self>) {
        let bookmark = self.build_bookmark();
        let sent = bookmark.clone();
        let chosen_profile = bookmark.profile_id.clone();
        let existing = self.base.is_some();
        let opened_profile = self.initial.profile_id.clone();
        let stale = self.base.as_ref().map(|opened| {
            let mut seen = opened.clone();
            self.initial.apply_to(&mut seen);
            Stale {
                opened: opened.clone(),
                seen,
                pick,
            }
        });
        let typed = self.typed_secrets(cx);
        let (rm_pw, rm_pp, rm_proxy) = (
            self.remove_password,
            self.remove_passphrase,
            self.remove_proxy_password,
        );
        let svc = app::services(cx);
        // What was on screen when Save was pressed, for the password manager approvals.
        let mine = bookmark.clone();
        let shown = self.shown_ref_slots();
        self.saving = true;
        self.save_error = None;
        self.save_retry = SaveRetry::None;
        cx.notify();
        bg_in(
            window,
            cx,
            move || {
                let r = save_blocking(
                    svc.clone(),
                    bookmark,
                    existing,
                    opened_profile,
                    stale,
                    typed,
                    (rm_pw, rm_pp, rm_proxy),
                    &|svc| svc.secret_store(),
                );
                let written = match &r {
                    Ok((b, ..)) => Some(b),
                    Err(e) => e.saved.as_ref(),
                };
                let approved = match (&svc, written) {
                    (Some(svc), Some(b)) => ref_ui::approve_shown(&mine, b, &shown, &|t| {
                        crate::ext_secrets_bridge::approve(
                            svc,
                            &b.id,
                            &t.slot,
                            &t.reference,
                            &t.dest,
                        )
                        .is_ok()
                    }),
                    _ => true,
                };
                (r, approved)
            },
            move |this, (r, approved), window, cx| {
                this.saving = false;
                if !approved {
                    cx.emit(AppRequest::Toast(
                        ToastLevel::Warning,
                        APPROVAL_NOT_RECORDED.into(),
                    ));
                }
                match r {
                    Ok((saved, lost, left_behind)) => {
                        let id = saved.id.clone();
                        let title = saved.title.clone();
                        if chosen_profile.is_some() && saved.profile_id != chosen_profile {
                            cx.emit(AppRequest::Toast(
                                ToastLevel::Warning,
                                format!("Saved \"{title}\". The profile it named no longer exists, so it uses the default profile."),
                            ));
                        }
                        for f in [&this.password, &this.passphrase, &this.proxy_password]
                            .into_iter()
                            .chain(this.hop_pw.values())
                        {
                            f.update(cx, |f, cx| f.clear(cx));
                        }
                        this.remove_hops.clear();
                        cx.emit(AppRequest::BookmarksChanged);
                        if left_behind {
                            cx.emit(AppRequest::Toast(
                                ToastLevel::Warning,
                                format!("Saved \"{title}\". An old saved password could not be removed from the secret store; it will not be used, because it was saved for a different address."),
                            ));
                        } else if lost > 0 {
                            cx.emit(AppRequest::Toast(
                                ToastLevel::Warning,
                                format!("Saved \"{title}\". It now points somewhere else, so {lost} saved password(s) for the old place were removed; enter them again."),
                            ));
                        } else {
                            cx.emit(AppRequest::Toast(
                                ToastLevel::Success,
                                format!("Saved \"{title}\""),
                            ));
                        }
                        if connect {
                            cx.emit(AppRequest::Connect {
                                bookmark_id: id,
                                new_tab: true,
                            });
                        }
                        cx.emit(AppRequest::CloseDialog);
                    }
                    Err(e) => {
                        this.apply_save_error(e, sent, connect, window, cx);
                    }
                }
                cx.notify();
            },
        );
    }

    fn apply_save_error(
        &mut self,
        e: SaveErr,
        sent: Bookmark,
        connect: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some((stored, merged)) = e.rebase {
            self.rebase_after_refusal(sent, stored, merged, e.message, window, cx);
            return;
        }
        if !e.conflicts.is_empty() {
            self.ask_stale(e.conflicts, connect, cx);
            return;
        }
        if let Some(saved) = e.saved {
            // The bookmark exists now: a retry updates it instead of creating a second one,
            // and `initial` reflects what is actually persisted. The form shows it too
            // (a folder, a title or a host taken from the stored bookmark by the merge, or
            // the stored value chosen for a conflict): left as it was, a retry would read
            // the difference as new edits and put the user's old values back.
            self.sync(cx);
            // Fields edited while the save ran are kept (rebased over what is
            // stored), not replaced.
            let now = self.build_bookmark();
            let reload = reload_keeping_edits(&self.m, &sent, &now, &saved);
            self.initial = FormModel::from_bookmark(&saved);
            self.target = EditTarget::Existing(saved.id.clone());
            self.base = Some(saved);
            if let Some(m) = reload {
                self.m = m;
                self.touched
                    .reset(self.m.jumps.len(), self.m.forwards.len(), self.m.env.len());
                self.rebuild(window, cx);
                self.sync_header_selects(cx);
            }
            cx.emit(AppRequest::BookmarksChanged);
        }
        self.save_retry = match e.unlock {
            Some(need) => SaveRetry::AfterUnlock { connect, need },
            None => SaveRetry::None,
        };
        self.save_error = Some(e.message);
        match e.unlock {
            // The bookmark is saved and only its password waits for the vault: ask for it now,
            // so Save & Connect goes on to connect once it is there (no second click).
            Some(need) => self.unlock(need, cx),
            None if self.base.is_some() => self.refresh_secret_status(window, cx),
            None => {}
        }
    }

    /// A typed or removed saved password was refused because the destination moved. Take the
    /// stored bookmark as the base and show it with the user's edits laid over it (those from
    /// before the save, in `merged`, and those typed while it ran, `now` against `sent`), clear
    /// the typed passwords and their removal choices, and say so: the next Save has nothing left
    /// to refuse. A key passphrase is not bound to a destination: it and its removal choice stay.
    fn rebase_after_refusal(
        &mut self,
        sent: Bookmark,
        stored: Bookmark,
        merged: Bookmark,
        message: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sync(cx);
        let now = self.build_bookmark();
        let shown = rebased_bookmark(&sent, &now, &merged);
        for f in [&self.password, &self.proxy_password]
            .into_iter()
            .chain(self.hop_pw.values())
        {
            f.update(cx, |f, cx| f.clear(cx));
        }
        self.remove_password = false;
        self.remove_proxy_password = false;
        self.remove_hops.retain(|s| !s.ends_with(".password"));
        self.m = FormModel::from_bookmark(&shown);
        self.initial = FormModel::from_bookmark(&stored);
        self.touched
            .reset(self.m.jumps.len(), self.m.forwards.len(), self.m.env.len());
        self.target = EditTarget::Existing(stored.id.clone());
        self.base = Some(stored);
        self.save_retry = SaveRetry::None;
        self.save_error = Some(message);
        self.rebuild(window, cx);
        self.sync_header_selects(cx);
        cx.emit(AppRequest::BookmarksChanged);
        self.refresh_secret_status(window, cx);
        cx.notify();
    }

    /// The bookmark changed elsewhere while this editor was open, in fields this editor also
    /// changed. Nothing was saved. Ask which version of those fields to keep; every other field
    /// is merged either way (the ones changed only elsewhere are kept as they are now).
    fn ask_stale(&mut self, fields: Vec<String>, connect: bool, cx: &mut Context<Self>) {
        let me = cx.entity();
        let alt_me = me.clone();
        let list = fields
            .iter()
            .map(|f| crate::ui::display::display_text(f, 60))
            .collect::<Vec<_>>()
            .join(", ");
        cx.emit(AppRequest::Open(DialogKind::Confirm(ConfirmSpec {
            title: "Changed elsewhere".into(),
            message: format!(
                "This bookmark was changed somewhere else while you were editing it: {list}. \
                 Keep your values for these, or take the ones stored now? Everything else you \
                 did not change stays as it is stored."
            ),
            confirm_label: "Keep mine".into(),
            cancel_label: None,
            danger: false,
            starts_on_confirm: false,
            unattended: false,
            quiet_period: false,
            alt: Some(app::ConfirmAlt {
                label: "Use the stored ones".into(),
                then: Rc::new(move |window, cx| {
                    alt_me.update(cx, |ed, cx| {
                        ed.try_save_picked(connect, Pick::Stored, window, cx)
                    });
                }),
            }),
            details: Vec::new(),
            require_phrase: None,
            then: Rc::new(move |window, cx| {
                me.update(cx, |ed, cx| {
                    ed.try_save_picked(connect, Pick::Mine, window, cx)
                });
            }),
        })));
    }

    fn try_save_picked(
        &mut self,
        connect: bool,
        pick: Pick,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.is_ready() || self.saving || matches!(self.m.kind, Kind::Other(_)) {
            return;
        }
        self.save(connect, pick, window, cx);
    }

    fn unlock(&mut self, need: VaultNeed, cx: &mut Context<Self>) {
        cx.emit(AppRequest::Open(DialogKind::Unlock {
            reason: need.reason().into(),
        }));
    }

    fn run_test(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.is_ready()
            || !matches!(self.m.kind, Kind::Ssh)
            || matches!(self.test, TestState::Running)
        {
            return;
        }
        self.attempted = true;
        self.revalidate(cx);
        self.folds
            .extend(form::folds_with_errors(&self.m.kind, &self.errors));
        if has_blocking(&self.errors) {
            cx.notify();
            return;
        }
        // A test sends the entry's password to the destination on screen: it must be on screen.
        if self.reveal_unseen_refs() {
            self.abort_test();
            self.test = TestState::Failed(
                "A password manager entry is under Advanced, now open. Check it, then press Test connection again."
                    .into(),
            );
            cx.notify();
            return;
        }
        let b = self.build_bookmark();
        let typed = self.typed_secrets(cx);
        let (rm_pw, rm_pp, rm_proxy) = (
            self.remove_password,
            self.remove_passphrase,
            self.remove_proxy_password,
        );
        let svc = app::services(cx);
        let settings = app::settings(cx);
        self.test = TestState::Running;
        self.test_needs_unlock = false;
        self.test_guard = None;
        self._test_wait = None;
        let test_tok = self.test_checks.next();
        self.test_ran_gen = self.test_gen;
        let cancel = nekoterm_core::ext_secrets::Cancel::new();
        self.test_cancel = Some(ref_ui::CancelOnDrop(cancel.clone()));
        cx.notify();
        bg_in(
            window,
            cx,
            move || -> Result<TestPrep, ref_ui::Refusal> {
                let not_run = |why: String| ref_ui::Refusal { why, locked: false };
                let mut all: HashMap<String, Bookmark> = HashMap::new();
                if let Some(svc) = &svc
                    && let Ok(v) = svc.store().list_bookmarks()
                {
                    all = v.into_iter().map(|b| (b.id.clone(), b)).collect();
                }
                let lookup = |id: &str| all.get(id).cloned();
                let plan = plan_from_bookmark(
                    &b,
                    &lookup,
                    &PlanDefaults::from_ssh_config_with_settings(&settings),
                )
                .map_err(|e| not_run(e.to_string()))?;
                let mut saved = SavedSecrets::none();
                let mut warnings = plan.warnings.clone();
                let mut locked = false;
                let mut lock = None;
                if let Some(svc) = &svc {
                    // Invariant 1: the token is taken before anything is decrypted. Invariant 2: the
                    // saved secrets are read against the form being tested, so a form that now points
                    // somewhere else (host, port, user, proxy, a jump host) gets none of them.
                    let token = svc.store().lock_token();
                    lock = Some((svc.store().clone(), token.clone()));
                    match svc.secret_store() {
                        Ok(ss) => match load_saved_secrets(svc.store(), &*ss, token, &b, &plan) {
                            Ok(l) => {
                                saved = l.saved;
                                warnings.extend(l.unbound);
                            }
                            Err(
                                nekoterm_store::Error::VaultLocked
                                | nekoterm_store::Error::VaultChanged,
                            ) => {
                                locked = true;
                                warnings.push("The password vault is locked, so the test did not use any saved password.".into());
                            }
                            Err(e) => warnings.push(format!(
                                "Saved passwords could not be read: {}",
                                describe_store_error(&e)
                            )),
                        },
                        Err(e) => warnings.push(format!(
                            "Saved passwords are unavailable: {}",
                            describe_store_error(&e)
                        )),
                    }
                }
                let target = plan.hops.len().saturating_sub(1);
                if (rm_pw || rm_pp || rm_proxy)
                    && let Some((store, token)) = lock.as_ref()
                {
                    saved = strip_removed_saved_secrets(
                        saved,
                        &plan,
                        target,
                        (rm_pw, rm_pp, rm_proxy),
                        store,
                        token.clone(),
                    );
                }
                if let Some(svc) = &svc
                    && let Some((store, token)) = lock.as_ref()
                {
                    // A saved jump host secret the form is removing is not used.
                    if !typed.remove_hops.is_empty() {
                        saved = without_removed_hops(
                            saved,
                            &plan,
                            &b,
                            &typed.remove_hops,
                            store,
                            token.clone(),
                        );
                    }
                    let external = ref_ui::external_for_test(svc, &b, &all, &plan, &cancel)?;
                    if !external.is_empty() {
                        saved = external.apply(saved, &plan, store, token.clone());
                    }
                }
                if let Some(p) = &typed.password {
                    saved
                        .typed_mut()
                        .passwords
                        .insert(target, Secret::new(p.as_str()));
                }
                if let Some(p) = &typed.passphrase {
                    saved
                        .typed_mut()
                        .passphrases
                        .insert(target, Secret::new(p.as_str()));
                }
                if let Some(p) = &typed.proxy_password {
                    saved.typed_mut().proxy_password = Some(Secret::new(p.as_str()));
                }
                for hop in &plan.hops {
                    if let Some(iid) = &hop.inline_id
                        && hop.owner == b.id
                        && let Some((_, p)) = typed.hops.iter().find(|(h, _)| h == iid)
                    {
                        saved
                            .typed_mut()
                            .passwords
                            .insert(hop.index, Secret::new(p.as_str()));
                    }
                }
                let options = plan.options.clone();
                Ok((options, saved, warnings, locked, lock))
            },
            move |this, r, window, cx| {
                if !this.test_checks.is_current(test_tok) || !matches!(this.m.kind, Kind::Ssh) {
                    return;
                }
                match r {
                    Err(e) => {
                        this.test_needs_unlock = e.locked;
                        this.test = TestState::Failed(e.why);
                        this.scroll.scroll_to_bottom();
                        cx.notify();
                    }
                    Ok((options, saved, warnings, locked, lock)) => {
                        this.test_needs_unlock = locked;
                        let run =
                            start_test(options, saved, lock.as_ref().map(|(s, t)| (s, t.clone())));
                        let stopped_by_lock = run.stopped_by_lock.clone();
                        let (rx, guard) = run.into_parts();
                        this.test_guard = Some(guard);
                        this._test_wait = Some(cx.spawn_in(window, async move |this, cx| {
                            let rep = rx.await;
                            let _ = this.update(cx, |v, cx| {
                                if !v.test_checks.is_current(test_tok) {
                                    return;
                                }
                                v.test = match rep {
                                    Ok(r) => TestState::Done(r, warnings),
                                    Err(_)
                                        if stopped_by_lock
                                            .load(std::sync::atomic::Ordering::SeqCst) =>
                                    {
                                        TestState::Failed(
                                            "The test was stopped because the password vault was locked."
                                                .into(),
                                        )
                                    }
                                    Err(_) => {
                                        TestState::Failed("The test was interrupted.".into())
                                    }
                                };
                                v.test_guard = None;
                                // The result is the last thing in the scrolling body: show it.
                                v.scroll.scroll_to_bottom();
                                cx.notify();
                            });
                        }));
                    }
                }
            },
        );
    }

    fn browse(&mut self, id: String, folder: bool, window: &mut Window, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: !folder,
            directories: folder,
            multiple: false,
            prompt: None,
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await
                && let Some(p) = paths.first()
            {
                let s = p.to_string_lossy().to_string();
                let _ = this.update(cx, |v, cx| {
                    if let Some(f) = v.fields.get(&id) {
                        f.update(cx, |f, cx| f.set_text(&s, cx));
                    }
                    v.mark_touched(&id);
                    v.on_changed(cx);
                });
            }
        })
        .detach();
    }

    fn hop_pw_field(
        &mut self,
        hop_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<TextField> {
        if let Some(e) = self.hop_pw.get(hop_id) {
            return e.clone();
        }
        let id = hop_id.to_string();
        let p = self.palette;
        let reveal = self.reveal;
        let e = cx.new(|cx| {
            let mut f = TextField::new(format!("hop-pw-{id}"), cx)
                .masked()
                .placeholder("password (optional)");
            f.set_palette(p);
            f.set_reveal(reveal, cx);
            f
        });
        let sub = cx.subscribe_in(
            &e,
            window,
            |this, _f, ev: &FieldEvent, window, cx| match ev {
                FieldEvent::Changed => this.on_changed(cx),
                FieldEvent::Submit => this.try_save(window, cx),
                FieldEvent::Cancel => this.request_close(window, cx),
            },
        );
        self.hop_pw.insert(hop_id.to_string(), e.clone());
        self.hop_pw_subs.insert(hop_id.to_string(), sub);
        e
    }

    // ------------------------------------------------------------- drawing

    fn push_palette(&mut self, p: Palette, cx: &mut Context<Self>) {
        if p == self.palette {
            return;
        }
        self.palette = p;
        for f in self
            .fields
            .values()
            .chain([&self.password, &self.passphrase, &self.proxy_password])
            .chain(self.hop_pw.values())
        {
            f.update(cx, |f, _| f.set_palette(p));
        }
        for s in [
            &self.group_select,
            &self.theme_select,
            &self.profile_select,
            &self.st_ui.port_select,
        ]
        .into_iter()
        .chain(self.hop_selects.iter().flatten())
        {
            s.update(cx, |s, _| s.set_palette(p));
        }
    }

    fn msgs(&self, id: &str) -> Vec<gpui::Div> {
        let p = &self.palette;
        if !self.attempted && !self.touched.is_touched(id) {
            return Vec::new();
        }
        self.errors
            .iter()
            .filter(|e| e.id == id)
            .map(|e| {
                message(
                    e.message.clone(),
                    if e.severity == Severity::Error {
                        p.danger
                    } else {
                        p.warn
                    },
                )
            })
            .collect()
    }

    fn field(&self, id: &str) -> gpui::AnyElement {
        let mut col = div().vbox().gap(px(2.0));
        if let Some(f) = self.fields.get(id) {
            col = col.child(f.clone());
        }
        for m in self.msgs(id) {
            col = col.child(m);
        }
        col.into_any_element()
    }

    fn row(&self, label: &str, id: &str, hint: Option<&str>) -> gpui::Div {
        form_row(
            label.to_string(),
            hint.map(|h| h.to_string().into()),
            self.field(id),
            &self.palette,
        )
    }

    fn with_msgs(&self, id: &str, el: impl IntoElement) -> gpui::AnyElement {
        let mut col = div().vbox().gap(px(2.0)).child(el);
        for m in self.msgs(id) {
            col = col.child(m);
        }
        col.into_any_element()
    }

    fn check(
        &self,
        id: String,
        label: &str,
        checked: bool,
        cx: &mut Context<Self>,
        flip: impl Fn(&mut FormModel) + 'static,
    ) -> gpui::AnyElement {
        // `checked` is only what is drawn; a click flips the model as it is at the click.
        checkbox(
            eid(id),
            label.to_string(),
            checked,
            true,
            &self.palette,
            cx.listener(move |this, _e: &ClickEvent, _w, cx| {
                this.sync(cx);
                flip(&mut this.m);
                this.on_changed(cx);
            }),
        )
        .into_any_element()
    }

    fn browse_row(&self, label: &str, id: &str, cx: &mut Context<Self>) -> gpui::Div {
        self.browse_row_of(label, id, false, cx)
    }

    /// A text field with a Browse button that picks a file (or, with `folder`, a folder).
    fn browse_row_of(
        &self,
        label: &str,
        id: &str,
        folder: bool,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let idc = id.to_string();
        let ctl =
            div()
                .flex()
                .gap(px(6.0))
                .items_start()
                .child(div().flex_1().child(self.field(id)))
                .child(
                    Btn::secondary(eid(format!("browse-{id}")), "Browse...", &self.palette).on(
                        cx.listener(move |this, _e, w, cx| this.browse(idc.clone(), folder, w, cx))
                    ),
                );
        form_row(label.to_string(), None, ctl, &self.palette)
    }

    fn auth_list(
        &self,
        id_prefix: &str,
        entries: &[AuthEntry],
        cx: &mut Context<Self>,
        edit: impl Fn(&mut FormModel, &dyn Fn(&mut Vec<AuthEntry>)) + Clone + 'static,
    ) -> gpui::AnyElement {
        // `entries` is only what is drawn: each click edits the list in the model as it is at
        // the click (`edit` hands it over), so two quick clicks both count.
        let p = &self.palette;
        let mut col = div().vbox().gap(px(2.0));
        for (i, (a, on)) in entries.iter().enumerate() {
            let (a, on) = (*a, *on);
            let (s1, s2, s3) = (edit.clone(), edit.clone(), edit.clone());
            let up = Btn::ghost(eid(format!("{id_prefix}-up-{i}")), "\u{25b2}", p)
                .enabled(i > 0)
                .on(cx.listener(move |this, _e, _w, cx| {
                    this.sync(cx);
                    s1(&mut this.m, &|v| {
                        if i > 0 && i < v.len() {
                            v.swap(i, i - 1);
                        }
                    });
                    this.on_changed(cx);
                }));
            let down = Btn::ghost(eid(format!("{id_prefix}-down-{i}")), "\u{25bc}", p)
                .enabled(i + 1 < entries.len())
                .on(cx.listener(move |this, _e, _w, cx| {
                    this.sync(cx);
                    s2(&mut this.m, &|v| {
                        if i + 1 < v.len() {
                            v.swap(i, i + 1);
                        }
                    });
                    this.on_changed(cx);
                }));
            let cb = checkbox(
                eid(format!("{id_prefix}-on-{i}")),
                auth_label(a),
                on,
                true,
                p,
                cx.listener(move |this, _e: &ClickEvent, _w, cx| {
                    this.sync(cx);
                    s3(&mut this.m, &|v| {
                        if let Some(e) = v.get_mut(i) {
                            e.1 = !e.1;
                        }
                    });
                    this.on_changed(cx);
                }),
            );
            col = col.child(
                div()
                    .flex_items_center()
                    .gap(px(6.0))
                    .child(div().w(px(220.0)).child(cb))
                    .child(up)
                    .child(down),
            );
        }
        col.into_any_element()
    }

    fn secret_row(
        &self,
        (label, slot): (&str, &str),
        field: &Entity<TextField>,
        saved: Saved,
        remove: bool,
        cx: &mut Context<Self>,
        toggle_remove: impl Fn(&mut Self) + 'static,
    ) -> gpui::Div {
        let p = &self.palette;
        let mut col = div().vbox().gap(px(2.0));
        if self.has_ref(slot) {
            col = col
                .child(self.ref_panel(slot, cx))
                .children(self.unused_saved(slot, saved, remove, cx, toggle_remove));
            return form_row(label.to_string(), Some(EXTERNAL_HINT.into()), col, p);
        }
        col = col.child(field.clone());
        let status = saved_status_text(
            saved,
            self.status.store,
            nekoterm_core::platform::keychain_names(),
        );
        if !status.is_empty() {
            col = col.child(message(status, p.text_dim));
        }
        if matches!(saved, Saved::OtherStore(_) | Saved::OtherUnchecked(_)) {
            col = col.child(
                div().flex().child(
                    Btn::secondary(
                        eid(format!("move-{label}")),
                        "Open Settings > Security...",
                        p,
                    )
                    .on(cx.listener(|_this, _e: &ClickEvent, _w, cx| {
                        cx.emit(AppRequest::Open(DialogKind::Settings(
                            crate::app::SettingsSection::Secrets,
                        )));
                    })),
                ),
            );
        }
        if matches!(saved, Saved::Yes | Saved::Elsewhere | Saved::Unverified) {
            col = col.child(checkbox(
                eid(format!("rm-{label}")),
                "Remove the saved one",
                remove,
                true,
                p,
                cx.listener(move |this, _e: &ClickEvent, _w, cx| {
                    toggle_remove(this);
                    this.on_changed(cx);
                }),
            ));
        }
        col = col.child(self.use_manager_button(slot, cx));
        form_row(label.to_string(), Some(SECRET_HINT.into()), col, p)
    }

    /// The password and key passphrase of a typed-in jump host.
    fn hop_secrets(
        &mut self,
        hop_id: &str,
        has_key: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let p = self.palette;
        let pw = self.hop_pw_field(hop_id, window, cx);
        let mut col = div().vbox();
        for (label, slot, field) in [
            ("Password", slots::hop_password(hop_id), Some(pw)),
            ("Key passphrase", slots::hop_passphrase(hop_id), None),
        ] {
            let saved = self
                .status
                .hops
                .get(&slot)
                .copied()
                .unwrap_or(Saved::Unknown);
            let external = self.has_ref(&slot);
            if field.is_none() && !has_key && !external && !saved.is_stored() {
                continue;
            }
            let remove = self.remove_hops.contains(&slot);
            let toggled = slot.clone();
            let toggle = move |this: &mut Self| {
                if !this.remove_hops.remove(&toggled) {
                    this.remove_hops.insert(toggled.clone());
                }
            };
            let mut c = div().vbox().gap(px(2.0));
            let hint = if external {
                c = c
                    .child(self.ref_panel(&slot, cx))
                    .children(self.unused_saved(&slot, saved, remove, cx, toggle));
                EXTERNAL_HINT
            } else if let Some(f) = field {
                c = c.child(f);
                "Saved for this hop; leave empty to keep."
            } else {
                c = c.child(message(
                    "NekoTerm asks for it when the key needs it.",
                    p.text_dim,
                ));
                SECRET_HINT
            };
            if !external {
                c = c.child(self.use_manager_button(&slot, cx));
            }
            col = col.child(form_row(label, Some(hint.into()), c, &p));
        }
        col
    }

    fn swatches(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = &self.palette;
        let cur = form::normalize_hex(&self.m.color).unwrap_or_default();
        let none_sel = self.m.color.trim().is_empty();
        // The swatches are one radio group: one stop for Tab, arrows move and choose.
        let items: Vec<crate::ui::widgets::SwatchItem> = std::iter::once("")
            .chain(SWATCHES)
            .enumerate()
            .map(|(i, v)| {
                let id = eid(if v.is_empty() {
                    "swatch-none".to_string()
                } else {
                    format!("swatch-{}", i - 1)
                });
                let color =
                    (!v.is_empty()).then(|| nekoterm_store::Color::parse(v).unwrap_or_default());
                let selected = if v.is_empty() { none_sel } else { cur == v };
                let val = v.to_string();
                let on_pick: crate::ui::widgets::PickFn = Rc::new(
                    cx.listener(move |this, _e: &ClickEvent, _w, cx| this.set_color(&val, cx)),
                );
                crate::ui::widgets::SwatchItem {
                    id,
                    color,
                    selected,
                    tooltip: None,
                    on_pick,
                }
            })
            .collect();
        crate::ui::widgets::color_swatch_strip(crate::ui::widgets::SwatchShape::Circle, items, p)
            .into_any_element()
    }

    /// The environment label choice: None, the built-in labels and the user's own.
    fn env_label_choices(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = self.palette;
        let all = nekoterm_store::env_label::labels(
            app::settings(cx)
                .extra
                .get(nekoterm_store::env_label::SETTING_KEY),
        );
        let current = self.m.env_label.as_deref();
        let mut segs: Vec<crate::ui::widgets::Seg> = Vec::new();
        segs.push(segment(
            "env-label-none",
            "None",
            current.is_none(),
            &p,
            cx.listener(|this, _e, _w, cx| {
                this.m.env_label = None;
                this.on_changed(cx);
            }),
        ));
        for l in &all {
            let id = l.id.clone();
            segs.push(segment(
                eid(format!("env-label-{}", l.id)),
                l.name.clone(),
                current == Some(l.id.as_str()),
                &p,
                cx.listener(move |this, _e, _w, cx| {
                    this.m.env_label = Some(id.clone());
                    this.on_changed(cx);
                }),
            ));
        }
        let row = segmented("env-label", &p, segs);
        // A label that was deleted since: said, so a save does not look like it kept a label.
        if let Some(c) = current.filter(|c| !all.iter().any(|l| l.id == *c)) {
            let _ = c;
            return div()
                .vbox()
                .gap(px(4.0))
                .child(row)
                .child(message(
                    "This bookmark's label no longer exists; choose another or None.",
                    p.warn,
                ))
                .into_any_element();
        }
        row.into_any_element()
    }

    fn set_color(&mut self, c: &str, cx: &mut Context<Self>) {
        if let Some(f) = self.fields.get("color") {
            f.update(cx, |f, cx| f.set_text(c, cx));
        }
        self.on_changed(cx);
    }

    /// A section that folds: a header bar (arrow, title, and what is inside while it is closed)
    /// and the content only while it is open.
    fn fold_section(
        &self,
        fold: Fold,
        inner: impl IntoElement,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let open = self.folds.contains(&fold);
        let header = collapsible_header(
            eid(format!("fold-{}", fold.title())),
            fold.title(),
            form::fold_summary(fold, &self.m).map(Into::into),
            open,
            &self.palette,
            cx.listener(move |this, _e, _w, cx| {
                if !this.folds.remove(&fold) {
                    this.folds.insert(fold);
                }
                cx.notify();
            }),
        );
        let mut c = div().vbox().child(scroll_on_focus(header));
        if open {
            c = c.child(inner);
        }
        c.into_any_element()
    }

    fn identity(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = self.palette;
        let new = matches!(self.target, EditTarget::New { .. });
        let mut c = div().vbox();
        c = c.child(self.row("Title", "title", None));
        c = c.child(form_row(
            "Type",
            None,
            {
                if new {
                    segmented_fit(
                        "kind",
                        &p,
                        vec![
                            segment(
                                "kind-ssh",
                                "SSH",
                                self.m.kind == Kind::Ssh,
                                &p,
                                cx.listener(|this, _e, w, cx| {
                                    this.switch_kind(Kind::Ssh, w, cx);
                                }),
                            ),
                            segment(
                                "kind-local",
                                "Local shell",
                                self.m.kind == Kind::Local,
                                &p,
                                cx.listener(|this, _e, w, cx| {
                                    this.switch_kind(Kind::Local, w, cx);
                                }),
                            ),
                            segment(
                                "kind-telnet",
                                "Telnet",
                                self.m.kind == Kind::Telnet,
                                &p,
                                cx.listener(|this, _e, w, cx| {
                                    this.switch_kind(Kind::Telnet, w, cx);
                                }),
                            ),
                            segment(
                                "kind-serial",
                                "Serial",
                                self.m.kind == Kind::Serial,
                                &p,
                                cx.listener(|this, _e, w, cx| {
                                    this.switch_kind(Kind::Serial, w, cx);
                                }),
                            ),
                            segment(
                                "kind-rdp",
                                "RDP",
                                self.m.kind == Kind::Rdp,
                                &p,
                                cx.listener(|this, _e, w, cx| {
                                    this.switch_kind(Kind::Rdp, w, cx);
                                }),
                            ),
                            segment(
                                "kind-vnc",
                                "VNC",
                                self.m.kind == Kind::Vnc,
                                &p,
                                cx.listener(|this, _e, w, cx| {
                                    this.switch_kind(Kind::Vnc, w, cx);
                                }),
                            ),
                        ],
                    )
                    .into_any_element()
                } else {
                    let name = match self.m.kind {
                        Kind::Ssh => "SSH",
                        Kind::Telnet => "Telnet",
                        Kind::Serial => "Serial",
                        Kind::Rdp => "RDP",
                        Kind::Vnc => "VNC",
                        _ => "Local shell",
                    };
                    div()
                        .text_color(hsla(p.text))
                        .child(name)
                        .into_any_element()
                }
            },
            &p,
        ));
        c.into_any_element()
    }

    /// Group, profile, colour tag, environment label, description and tags: they describe the
    /// bookmark and are rarely what a first connection needs, so they sit below the connection.
    fn details(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = self.palette;
        let mut c = div().vbox();
        c = c.child(form_row("Group", None, self.group_select.clone(), &p));
        let mut profile_col = div().vbox().gap(px(2.0)).child(self.profile_select.clone());
        if profile_missing(self.m.profile_id.as_deref(), &app::profiles(cx)) {
            profile_col = profile_col.child(message(PROFILE_NOT_FOUND, p.warn));
        }
        c = c.child(form_row(
            "Profile",
            Some(
                "Theme, font, cursor and scrollback; this bookmark's own appearance below wins"
                    .into(),
            ),
            profile_col,
            &p,
        ));
        let colour = div()
            .vbox()
            .gap(px(4.0))
            .child(self.swatches(cx))
            .child(div().w(px(160.0)).child(self.field("color")));
        c = c.child(form_row(
            "Colour tag",
            Some("Colours this bookmark's tab and its dot in the sidebar.".into()),
            colour,
            &p,
        ));
        c = c.child(form_row(
            "Environment label",
            Some(
                "Marks this host's tab with a bar and a badge (PROD, STG, DEV or your own). A bookmark's label beats its group's and its profile's. Manage your own labels in Settings > Connections"
                    .into(),
            ),
            self.env_label_choices(cx),
            &p,
        ));
        c = c.child(self.row("Description", "description", None));
        c = c.child(self.row("Tags", "tags", None));
        c.into_any_element()
    }

    /// Host, port and user: what a connection needs first, right under the title and type.
    fn ssh_connection(&mut self) -> gpui::AnyElement {
        let p = self.palette;
        let mut c = div().vbox();
        c = c.child(self.row("Host", "host", None));
        if let Some(h) = &self.config_hint {
            c = c.child(form_row(
                "",
                None,
                message(h.describe(self.m.host.trim()), p.text_dim),
                &p,
            ));
        }
        c = c.child(form_row(
            "Port",
            None,
            div().w(px(110.0)).child(self.field("port")),
            &p,
        ));
        c = c.child(self.row(
            "User name",
            "user",
            Some(form::user_hint(config_supplies_user(
                self.config_hint.as_ref(),
            ))),
        ));
        c.into_any_element()
    }

    /// "Show what I type", under a password row.
    fn reveal_row(&self, id: &'static str, cx: &mut Context<Self>) -> gpui::Div {
        let p = self.palette;
        form_row(
            "",
            None,
            checkbox(
                id,
                "Show what I type",
                self.reveal,
                true,
                &p,
                cx.listener(|this, _e: &ClickEvent, _w, cx| {
                    this.reveal = !this.reveal;
                    let r = this.reveal;
                    let hop: Vec<_> = this.hop_pw.values().cloned().collect();
                    for f in [&this.password, &this.passphrase, &this.proxy_password]
                        .into_iter()
                        .chain(hop.iter())
                    {
                        f.update(cx, |f, cx| {
                            f.set_masked(true, cx);
                            f.set_reveal(r, cx);
                        });
                    }
                    cx.notify();
                }),
            ),
            &p,
        )
    }

    /// The warning that the saved passwords are locked or unavailable, with its Unlock button.
    fn secrets_problem(&self, id: &'static str, cx: &mut Context<Self>) -> Option<gpui::Div> {
        let p = self.palette;
        let pr = self.status.problem.as_ref()?;
        let mut warn = div()
            .flex_items_center()
            .gap(px(8.0))
            .child(message(pr.clone(), p.warn));
        if let Some(need) = self.status.unlock {
            warn = warn.child(
                Btn::secondary(id, need.button(), &p)
                    .on(cx.listener(move |this, _e, _w, cx| this.unlock(need, cx))),
            );
        }
        Some(warn)
    }

    /// How to log in, in Basics: one choice (Automatic, Password, Key file, SSH agent) and the
    /// rows that choice needs. The full ordered list of methods is under Advanced.
    fn ssh_login(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = self.palette;
        let m = self.m.clone();
        let chosen = form::auth_choice(&m);
        let mut c = div().vbox();
        let segs: Vec<crate::ui::widgets::Seg> = form::AUTH_CHOICES
            .iter()
            .map(|&ch| {
                segment(
                    eid(format!("auth-choice-{}", ch.label())),
                    ch.label(),
                    chosen == Some(ch),
                    &p,
                    cx.listener(move |this, _e, _w, cx| {
                        this.sync(cx);
                        form::set_auth_choice(&mut this.m, ch);
                        this.on_changed(cx);
                    }),
                )
            })
            .collect();
        let mut pick = div()
            .vbox()
            .gap(px(2.0))
            .child(segmented("auth-choice", &p, segs));
        if form::auth_is_custom(&m) {
            pick = pick.child(message(
                "A custom order of methods is set under Advanced.",
                p.text_dim,
            ));
        }
        c = c.child(form_row(
            "Log in with",
            Some(
                match chosen {
                    Some(form::AuthChoice::Automatic) => {
                        "Tries your keys and the SSH agent, then the password."
                    }
                    Some(form::AuthChoice::Password) => "Uses the password only.",
                    Some(form::AuthChoice::KeyFile) => "Uses the key file only.",
                    Some(form::AuthChoice::Agent) => {
                        "Tries your SSH agent, then the key file if one is set."
                    }
                    None => "",
                }
                .into(),
            ),
            self.with_msgs("auth", pick),
            &p,
        ));
        let rows = self.shown_secret_rows();
        if (rows.contains(&"password") || rows.contains(&"passphrase"))
            && let Some(w) = self.secrets_problem("unlock", cx)
        {
            c = c.child(w);
        }
        let shown_has_secret = rows.iter().any(|r| matches!(*r, "password" | "passphrase"));
        for id in rows {
            match id {
                "password" => {
                    let pw = self.password.clone();
                    c = c.child(self.secret_row(
                        ("Password", slots::PASSWORD),
                        &pw,
                        self.status.password,
                        self.remove_password,
                        cx,
                        |t| t.remove_password = !t.remove_password,
                    ));
                }
                "key_path" => {
                    c = c.child(self.browse_row("Key file", "key_path", cx));
                    if let Some(notice) =
                        form::security_key_notice(self.key_inspect.info.as_ref(), m.use_agent)
                    {
                        let mut notes = div().vbox().gap(px(4.0)).child(
                            div().flex_items_center().child(badge(
                                notice.info,
                                p.panel,
                                p.accent_fg,
                            )),
                        );
                        if let Some(warn) = notice.agent_warning {
                            notes = notes.child(message(warn, p.warn));
                        }
                        c = c.child(form_row("", None, notes, &p));
                    }
                }
                "passphrase" => {
                    let pp = self.passphrase.clone();
                    c = c.child(self.secret_row(
                        ("Key passphrase", slots::PASSPHRASE),
                        &pp,
                        self.status.passphrase,
                        self.remove_passphrase,
                        cx,
                        |t| t.remove_passphrase = !t.remove_passphrase,
                    ));
                }
                _ => {}
            }
        }
        if shown_has_secret {
            c = c.child(self.reveal_row("reveal", cx));
        }
        c = c.child(self.via_ui(cx));
        c.into_any_element()
    }

    /// The Advanced fold of an SSH bookmark: the rest of the login (method order, certificate,
    /// agent, a passphrase that is not in Basics), jump hosts, proxy, options, startup, port
    /// forwarding.
    fn ssh_advanced(&mut self, window: &mut Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = self.palette;
        let m = self.m.clone();
        let mut c = div().vbox();
        c = c.child(section_title("Login", &p));
        // The choice, the password and the key passphrase are in Basics; this is the way in to
        // any other order (keyboard-interactive first, a method switched off), always shown.
        c = c.child(form_row(
            "Login methods and order",
            Some("Tried top to bottom. The choice under Basics sets this list.".into()),
            self.with_msgs(
                "auth",
                self.auth_list("auth", &m.auth, cx, |m, f| f(&mut m.auth)),
            ),
            &p,
        ));
        c = c.child(self.browse_row("Certificate", "cert_path", cx));
        c = c.child(form_row(
            "SSH agent",
            None,
            self.check(
                "use-agent".into(),
                "Offer keys from the SSH agent",
                m.use_agent,
                cx,
                |m| m.use_agent = !m.use_agent,
            ),
            &p,
        ));
        c = c.child(self.row("Agent socket", "agent_path", None));
        // Jump hosts: one saved bookmark is chosen in Basics; this section is for anything else.
        if form::via_row(&m.jumps) == form::ViaRow::Many {
            let outer = std::mem::replace(&mut c, div().vbox());
            c = c.child(self.jumps_ui(window, cx));
            let inner = std::mem::replace(&mut c, outer);
            c = c.child(self.fold_section(Fold::Jumps, inner, cx));
        }
        // Proxy
        c = c.child(section_title("Proxy", &p));
        let pc = |label: &'static str, v: ProxyChoice, cx: &mut Context<Self>| {
            segment(
                eid(format!("proxy-{label}")),
                label,
                m.proxy == v,
                &p,
                cx.listener(move |this, _e, _w, cx| {
                    this.sync(cx);
                    this.m.proxy = v;
                    this.on_changed(cx);
                }),
            )
        };
        c = c.child(form_row(
            // Under the "Proxy" heading: the row says what it chooses, not the heading again.
            "Type",
            None,
            segmented(
                "proxy",
                &p,
                vec![
                    pc("None", ProxyChoice::None, cx),
                    pc("SOCKS5", ProxyChoice::Socks5, cx),
                    pc("HTTP", ProxyChoice::Http, cx),
                    pc("Command", ProxyChoice::Command, cx),
                ],
            ),
            &p,
        ));
        for mm in self.msgs("proxy") {
            c = c.child(mm);
        }
        if m.proxy == ProxyChoice::Command {
            c = c.child(self.row("ProxyCommand", "proxy_command", Some("Runs through the shell; %h %p %r are filled in. Applies to the first connection.")));
        } else if m.proxy != ProxyChoice::None {
            c = c.child(self.row("Proxy host", "proxy_host", None));
            c = c.child(form_row(
                "Proxy port",
                None,
                div().w(px(110.0)).child(self.field("proxy_port")),
                &p,
            ));
            c = c.child(self.row("Proxy user", "proxy_user", None));
            let ppw = self.proxy_password.clone();
            c = c.child(self.secret_row(
                ("Proxy password", slots::PROXY_PASSWORD),
                &ppw,
                self.status.proxy,
                self.remove_proxy_password,
                cx,
                |t| t.remove_proxy_password = !t.remove_proxy_password,
            ));
        }
        // Options
        c = c.child(section_title("Options", &p));
        c = c.child(self.session_rows(cx));
        c = c.child(self.row("Keepalive interval (s)", "keepalive_interval", None));
        c = c.child(self.row(
            "Keepalive count",
            "keepalive_max",
            Some("Unanswered keepalives before the connection is dropped."),
        ));
        c = c.child(form_row(
            "Compatibility",
            None,
            self.check(
                "legacy".into(),
                "Allow legacy algorithms (old servers and devices)",
                m.legacy,
                cx,
                |m| m.legacy = !m.legacy,
            ),
            &p,
        ));
        // X11 forwarding: three choices, one plain sentence each on what they let the host do.
        let x11_pick =
            |label: &'static str, v: nekoterm_store::model::X11Mode, cx: &mut Context<Self>| {
                segment(
                    eid(format!("x11-{label}")),
                    label,
                    m.x11 == v,
                    &p,
                    cx.listener(move |this, _e, _w, cx| {
                        this.sync(cx);
                        this.m.x11 = v;
                        this.on_changed(cx);
                    }),
                )
            };
        if let Some(why) = crate::x11::platform_reason() {
            // Not offered on this platform: the control is shown disabled (not clickable, dim) and
            // the stored setting is left as it is.
            c = c.child(form_row(
                "X11 forwarding",
                None,
                div()
                    .id("x11-unavailable")
                    .px(px(10.0))
                    .py(px(4.0))
                    .text_size(px(T_BODY))
                    .text_color(hsla(p.text_dim))
                    .child("Off"),
                &p,
            ));
            c = c.child(
                div()
                    .pl(px(202.0))
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(p.text_dim))
                    .child(format!("{why}.")),
            );
        } else {
            c = c.child(form_row(
                "X11 forwarding",
                None,
                segmented(
                    "x11",
                    &p,
                    vec![
                        x11_pick("Off", nekoterm_store::model::X11Mode::Off, cx),
                        x11_pick("Restricted", nekoterm_store::model::X11Mode::Restricted, cx),
                        x11_pick("Trusted", nekoterm_store::model::X11Mode::Trusted, cx),
                    ],
                ),
                &p,
            ));
            for mode in [
                nekoterm_store::model::X11Mode::Off,
                nekoterm_store::model::X11Mode::Restricted,
                nekoterm_store::model::X11Mode::Trusted,
            ] {
                let on = m.x11 == mode;
                c = c.child(
                    div()
                        .pl(px(202.0))
                        .text_size(px(T_CAPTION))
                        .text_color(hsla(if on { p.text } else { p.text_dim }))
                        .child(crate::x11::mode_sentence(mode)),
                );
            }
        }
        c = c.child(form_row(
            "Agent forwarding",
            Some(crate::agent_fwd::EDITOR_NOTE.into()),
            self.check(
                "agent-forwarding".into(),
                "Forward local SSH agent keys to this host",
                m.agent_forwarding,
                cx,
                |m| m.agent_forwarding = !m.agent_forwarding,
            ),
            &p,
        ));
        c = c.child(self.term_row(cx));
        c = c.child(section_title("Startup", &p));
        c = c.child(self.row(
            "Start directory",
            "start_dir",
            Some("Plain text, one line."),
        ));
        c = c.child(self.row(
            "Startup input",
            "startup_input",
            Some("Typed into the shell after login, then Enter. Plain text, one line."),
        ));
        c = c.child(self.env_ui(cx));
        let outer = std::mem::replace(&mut c, div().vbox());
        c = c.child(self.forwards_ui(cx));
        let inner = std::mem::replace(&mut c, outer);
        c = c.child(self.fold_section(Fold::Forwards, inner, cx));
        c.into_any_element()
    }

    /// "Session" and what only the chosen one needs.
    fn session_rows(&mut self, cx: &mut Context<Self>) -> gpui::Div {
        use nekoterm_store::model::SshTransport;
        let p = self.palette;
        let m = &self.m;
        let pick = |label: &'static str, v: SshTransport, cx: &mut Context<Self>| {
            segment(
                eid(format!("session-{}", v.tag())),
                label,
                m.transport == v,
                &p,
                cx.listener(move |this, _e, _w, cx| {
                    this.sync(cx);
                    this.m.transport = v.clone();
                    this.on_changed(cx);
                }),
            )
        };
        let segs = vec![
            pick("SSH", SshTransport::Ssh, cx),
            pick("Mosh", SshTransport::Mosh, cx),
            pick("Eternal Terminal", SshTransport::EternalTerminal, cx),
        ];
        let mut col = div().vbox().gap(px(8.0)).child(form_row(
            "Session",
            None,
            segmented("session", &p, segs),
            &p,
        ));
        let note = |text: String| {
            div()
                .pl(px(202.0))
                .text_size(px(T_CAPTION))
                .text_color(hsla(p.text_dim))
                .child(text)
        };
        let name = match &m.transport {
            SshTransport::Ssh => return col,
            SshTransport::Unknown(_) => {
                return col.child(note(crate::resilient::NEEDS_NEWER.to_string()));
            }
            SshTransport::Mosh => {
                col = col.child(self.row("UDP ports", "mosh_ports", None));
                "Mosh"
            }
            SshTransport::EternalTerminal => {
                col = col.child(self.row("Server port", "et_port", None));
                "Eternal Terminal"
            }
        };
        col = col
            .child(self.row(
                "Server program",
                "server_path",
                Some("Only when it is not found by itself."),
            ))
            .child(self.row("Session address", "session_address", None))
            .child(note(format!(
                "SSH only starts the {name} session. Port, X11 and agent forwarding are off in it; Files still work, over SSH."
            )));
        if self.m.transport == SshTransport::Mosh && !self.m.env.is_empty() {
            col = col.child(note(
                "Environment variables of a Mosh session can be seen in the server's process list."
                    .to_string(),
            ));
        }
        col
    }

    /// The jump host row in Basics: no jump host (a picker of saved bookmarks), one saved
    /// bookmark (its picker and Remove), or a host typed in / several hops (set under Advanced).
    fn via_ui(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = self.palette;
        let kind = form::via_row(&self.m.jumps);
        let none_available = self.ssh_choices.is_empty();
        let open_advanced = |this: &mut Self, cx: &mut Context<Self>| {
            this.folds.insert(Fold::Advanced);
            this.folds.insert(Fold::Jumps);
            cx.notify();
        };
        let body = match kind {
            form::ViaRow::None => {
                let mut r = div().flex_items_center().gap(px(8.0));
                match (&self.via_select, none_available) {
                    (Some(s), false) => r = r.child(div().flex_1().min_w(px(0.0)).child(s.clone())),
                    _ => {
                        r = r.child(
                            div()
                                .flex_1()
                                .text_color(hsla(p.text_dim))
                                .child("No other saved SSH bookmark to go through"),
                        )
                    }
                }
                r.child(
                    Btn::secondary("via-typed", "Type a host", &p).on(cx.listener(
                        move |this, _e, w, cx| {
                            this.mutate(w, cx, |m, t| {
                                m.jumps.push(HopForm::new_inline());
                                t.push_jump();
                            });
                            open_advanced(this, cx);
                        },
                    )),
                )
                .into_any_element()
            }
            form::ViaRow::One => {
                let mut r = div().flex_items_center().gap(px(8.0));
                if let Some(Some(s)) = self.hop_selects.first() {
                    r = r.child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .child(self.with_msgs("jump.0.ref", s.clone())),
                    );
                }
                r.child(
                    Btn::secondary("via-more", "Add another", &p).on(cx.listener(
                        move |this, _e, w, cx| {
                            this.mutate(w, cx, |m, t| {
                                m.jumps.push(HopForm::new_ref());
                                t.push_jump();
                            });
                            open_advanced(this, cx);
                        },
                    )),
                )
                .child(Btn::secondary("via-remove", "Remove", &p).on(cx.listener(
                    |this, _e, w, cx| {
                        this.mutate(w, cx, |m, t| {
                            m.jumps.clear();
                            t.remove_jump(0);
                        })
                    },
                )))
                .into_any_element()
            }
            form::ViaRow::Many => {
                let n = self.m.jumps.len();
                div()
                    .flex_items_center()
                    .gap(px(8.0))
                    .child(div().flex_1().text_color(hsla(p.text_dim)).child(format!(
                        "{n} jump host{}, under Advanced",
                        if n == 1 { "" } else { "s" }
                    )))
                    .child(
                        Btn::secondary("via-open", "Show", &p)
                            .on(cx.listener(move |this, _e, _w, cx| open_advanced(this, cx))),
                    )
                    .into_any_element()
            }
        };
        form_row(
            "Jump host",
            Some("Connect through another saved bookmark first.".into()),
            body,
            &p,
        )
        .into_any_element()
    }

    fn jumps_ui(&mut self, window: &mut Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = self.palette;
        let jumps = self.m.jumps.clone();
        let n = jumps.len();
        let mut col = div().vbox().gap(px(8.0));
        for (i, h) in jumps.iter().enumerate() {
            let mut card = div()
                .vbox()
                .gap(px(4.0))
                .p(px(8.0))
                .rounded(px(R_CARD))
                .border_1()
                .border_color(hsla(p.border));
            let head =
                div()
                    .flex_items_center()
                    .gap(px(6.0))
                    .child(badge(format!("Hop {}", i + 1), p.accent, p.accent_text))
                    .child(
                        div()
                            .flex_1()
                            .text_color(hsla(p.text_dim))
                            .child(if h.is_ref {
                                "saved bookmark"
                            } else {
                                "inline host"
                            }),
                    )
                    .child(
                        Btn::ghost(eid(format!("hop-up-{i}")), "\u{25b2}", &p)
                            .enabled(i > 0)
                            .on(cx.listener(move |this, _e, w, cx| {
                                this.mutate(w, cx, |m, t| {
                                    m.jumps.swap(i, i - 1);
                                    t.swap_jumps(i, i - 1);
                                })
                            })),
                    )
                    .child(
                        Btn::ghost(eid(format!("hop-down-{i}")), "\u{25bc}", &p)
                            .enabled(i + 1 < n)
                            .on(cx.listener(move |this, _e, w, cx| {
                                this.mutate(w, cx, |m, t| {
                                    m.jumps.swap(i, i + 1);
                                    t.swap_jumps(i, i + 1);
                                })
                            })),
                    )
                    .child(Btn::secondary(eid(format!("hop-rm-{i}")), "Remove", &p).on(
                        cx.listener(move |this, _e, w, cx| {
                            this.mutate(w, cx, |m, t| {
                                m.jumps.remove(i);
                                t.remove_jump(i);
                            })
                        }),
                    ));
            card = card.child(head);
            if h.is_ref {
                if let Some(Some(s)) = self.hop_selects.get(i) {
                    card = card.child(self.with_msgs(&format!("jump.{i}.ref"), s.clone()));
                }
            } else {
                let f = |name: &str| self.field(&format!("jump.{i}.{name}"));
                card = card
                    .child(form_row("Host", None, f("host"), &p))
                    .child(form_row(
                        "Port",
                        None,
                        div().w(px(110.0)).child(f("port")),
                        &p,
                    ))
                    .child(form_row("User name", None, f("user"), &p))
                    .child(form_row("Key file", None, f("key"), &p));
                let hid = h.id.clone();
                let hid2 = h.id.clone();
                card = card.child(form_row(
                    "SSH agent",
                    None,
                    self.check(
                        format!("hop-agent-{i}"),
                        "Offer keys from the SSH agent",
                        h.use_agent,
                        cx,
                        move |m| {
                            if let Some(x) = m.jumps.iter_mut().find(|x| x.id == hid) {
                                x.use_agent = !x.use_agent;
                            }
                        },
                    ),
                    &p,
                ));
                card = card.child(form_row(
                    "Log in with",
                    None,
                    self.with_msgs(
                        &format!("jump.{i}.auth"),
                        self.auth_list(&format!("hopauth{i}"), &h.auth, cx, move |m, f| {
                            if let Some(x) = m.jumps.iter_mut().find(|x| x.id == hid2) {
                                f(&mut x.auth);
                            }
                        }),
                    ),
                    &p,
                ));
                let has_key = !h.key_path.trim().is_empty();
                card = card.child(self.hop_secrets(&h.id, has_key, window, cx));
            }
            col = col.child(card);
        }
        col =
            col.child(
                div()
                    .flex()
                    .gap(px(8.0))
                    .child(
                        Btn::secondary("add-hop-ref", "Add saved bookmark", &p)
                            .enabled(!self.ssh_choices.is_empty())
                            .on(cx.listener(|this, _e, w, cx| {
                                this.mutate(w, cx, |m, t| {
                                    m.jumps.push(HopForm::new_ref());
                                    t.push_jump();
                                })
                            })),
                    )
                    .child(Btn::secondary("add-hop-inline", "Add inline host", &p).on(
                        cx.listener(|this, _e, w, cx| {
                            this.mutate(w, cx, |m, t| {
                                m.jumps.push(HopForm::new_inline());
                                t.push_jump();
                            })
                        }),
                    )),
            );
        col.into_any_element()
    }

    fn env_ui(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = self.palette;
        let mut col = div().vbox().gap(px(4.0));
        for i in 0..self.m.env.len() {
            col = col.child(
                div()
                    .flex()
                    .gap(px(6.0))
                    .items_start()
                    .child(div().w(px(180.0)).child(self.field(&format!("env.{i}.k"))))
                    .child(div().flex_1().child(self.field(&format!("env.{i}.v"))))
                    .child(Btn::secondary(eid(format!("env-rm-{i}")), "Remove", &p).on(
                        cx.listener(move |this, _e, w, cx| {
                            this.mutate(w, cx, |m, t| {
                                m.env.remove(i);
                                t.remove_env(i);
                            })
                        }),
                    )),
            );
        }
        col =
            col.child(div().child(
                Btn::secondary("env-add", "Add variable", &p).on(cx.listener(|this, _e, w, cx| {
                    this.mutate(w, cx, |m, t| {
                        m.env.push((String::new(), String::new()));
                        t.push_env();
                    })
                })),
            ));
        form_row(
            "Environment",
            Some("Sent to the server, which applies only the names it allows (sshd: AcceptEnv). Refused names are reported when the tab opens.".into()),
            col,
            &p,
        )
        .into_any_element()
    }

    fn forwards_ui(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = self.palette;
        let fwds = self.m.forwards.clone();
        let mut col = div().vbox().gap(px(8.0));
        for (i, f) in fwds.iter().enumerate() {
            let kind = |label: &'static str, k: FwdKind, cx: &mut Context<Self>| {
                segment(
                    eid(format!("fwd-{i}-{label}")),
                    label,
                    f.kind == k,
                    &p,
                    cx.listener(move |this, _e, _w, cx| {
                        this.sync(cx);
                        if let Some(x) = this.m.forwards.get_mut(i) {
                            x.kind = k;
                        }
                        this.on_changed(cx);
                    }),
                )
            };
            let mut card = div()
                .vbox()
                .gap(px(4.0))
                .p(px(8.0))
                .rounded(px(R_CARD))
                .border_1()
                .border_color(hsla(p.border));
            card = card.child(
                div()
                    .flex_items_center()
                    .gap(px(6.0))
                    .child(segmented_fit(
                        eid(format!("fwd-kind-{i}")),
                        &p,
                        vec![
                            kind("Local", FwdKind::Local, cx),
                            kind("Remote", FwdKind::Remote, cx),
                            kind("Dynamic", FwdKind::Dynamic, cx),
                        ],
                    ))
                    .child(div().flex_1())
                    .child(Btn::secondary(eid(format!("fwd-rm-{i}")), "Remove", &p).on(
                        cx.listener(move |this, _e, w, cx| {
                            this.mutate(w, cx, |m, t| {
                                m.forwards.remove(i);
                                t.remove_fwd(i);
                            })
                        }),
                    )),
            );
            for mm in self.msgs(&format!("fwd.{i}.kind")) {
                card = card.child(mm);
            }
            let fld = |n: &str| self.field(&format!("fwd.{i}.{n}"));
            card = card.child(form_row("Name", None, fld("name"), &p));
            // The validator adds the "not loopback" warning under the field itself.
            card = card.child(form_row(
                "Bind address",
                Some("Empty keeps it on this computer only.".into()),
                fld("bind_host"),
                &p,
            ));
            card = card.child(form_row(
                "Bind port",
                None,
                div().w(px(110.0)).child(fld("bind_port")),
                &p,
            ));
            if matches!(f.kind, FwdKind::Local | FwdKind::Remote) {
                card = card.child(form_row("Destination host", None, fld("dest_host"), &p));
                card = card.child(form_row(
                    "Destination port",
                    None,
                    div().w(px(110.0)).child(fld("dest_port")),
                    &p,
                ));
            }
            col = col.child(card);
        }
        col = col.child(
            div().child(Btn::secondary("fwd-add", "Add forward", &p).on(cx.listener(
                |this, _e, w, cx| {
                    this.mutate(w, cx, |m, t| {
                        m.forwards.push(FwdForm::new());
                        t.push_fwd();
                    })
                },
            ))),
        );
        col.into_any_element()
    }

    fn remote_desktop_section(&mut self, is_rdp: bool, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = self.palette;
        let m = self.m.clone();
        let mut c = div().vbox();
        c = c.child(section_title(
            if is_rdp {
                "RDP Connection"
            } else {
                "VNC Connection"
            },
            &p,
        ));
        c = c.child(self.row("Host", "host", None));
        c = c.child(form_row(
            "Port",
            None,
            div().w(px(110.0)).child(self.field("port")),
            &p,
        ));
        if is_rdp {
            c = c.child(self.row("User name", "user", Some("Optional; prompted if omitted.")));
            c = c.child(self.row("Domain", "rdp_domain", None));
        } else {
            c = c.child(self.row(
                "User name",
                "user",
                Some("Only for servers that ask for a user name and a password (VeNCrypt). With a user name set, a server that offers both logins gets the user name and password; leave it empty to use the VNC password."),
            ));
        }
        if let Some(pr) = &self.status.problem {
            let mut warn = div()
                .flex_items_center()
                .gap(px(8.0))
                .child(message(pr.clone(), p.warn));
            if let Some(need) = self.status.unlock {
                warn = warn.child(
                    Btn::secondary("unlock-rd", need.button(), &p)
                        .on(cx.listener(move |this, _e, _w, cx| this.unlock(need, cx))),
                );
            }
            c = c.child(warn);
        }
        let pw = self.password.clone();
        c = c.child(self.secret_row(
            ("Password", slots::PASSWORD),
            &pw,
            self.status.password,
            self.remove_password,
            cx,
            |t| t.remove_password = !t.remove_password,
        ));
        c = c.child(form_row(
            "",
            None,
            checkbox(
                "reveal-rd",
                "Show what I type",
                self.reveal,
                true,
                &p,
                cx.listener(|this, _e: &ClickEvent, _w, cx| {
                    this.reveal = !this.reveal;
                    let r = this.reveal;
                    let hop: Vec<_> = this.hop_pw.values().cloned().collect();
                    for f in [&this.password, &this.passphrase, &this.proxy_password]
                        .into_iter()
                        .chain(hop.iter())
                    {
                        f.update(cx, |f, cx| {
                            f.set_masked(true, cx);
                            f.set_reveal(r, cx);
                        });
                    }
                    cx.notify();
                }),
            ),
            &p,
        ));
        c = c.child(section_title("Display & Input", &p));
        c = c.child(form_row(
            "Scale",
            None,
            self.check(
                "rd-scale-to-fit".into(),
                "Scale desktop to fit pane",
                m.rd_scale_to_fit,
                cx,
                |m| m.rd_scale_to_fit = !m.rd_scale_to_fit,
            ),
            &p,
        ));
        c = c.child(form_row(
            "View-only",
            None,
            self.check(
                "rd-view-only".into(),
                "Disable keyboard and mouse input",
                m.rd_view_only,
                cx,
                |m| m.rd_view_only = !m.rd_view_only,
            ),
            &p,
        ));
        if is_rdp {
            let res = div()
                .flex_items_center()
                .gap(px(6.0))
                .child(div().w(px(90.0)).child(self.field("rdp_width")))
                .child(div().text_color(hsla(p.text_dim)).child("x"))
                .child(div().w(px(90.0)).child(self.field("rdp_height")));
            c = c.child(form_row(
                "Resolution",
                Some("Initial requested desktop size (up to 4096x2048).".into()),
                res,
                &p,
            ));
            c = c.child(form_row(
                "Dynamic resize",
                Some("Resize the remote desktop automatically when the pane resizes (requires DisplayControl support on the server).".into()),
                self.check(
                    "rdp-dynamic-resize".into(),
                    "Match remote desktop to pane size",
                    m.rdp_dynamic_resize,
                    cx,
                    |m| m.rdp_dynamic_resize = !m.rdp_dynamic_resize,
                ),
                &p,
            ));
            c = c.child(form_row(
                "Graphics pipeline",
                Some(
                    "Uses the RDP graphics pipeline (RemoteFX Progressive, ClearCodec, Planar; no H.264). Off by default until verified against Windows; turn off if a server sends an unsupported format."
                        .into(),
                ),
                self.check(
                    "rdp-gfx".into(),
                    "Use graphics pipeline (faster, experimental)",
                    m.rdp_gfx
                        .unwrap_or(crate::remote_desktop_view::DEFAULT_RDP_GFX),
                    cx,
                    |m| {
                        let cur = m
                            .rdp_gfx
                            .unwrap_or(crate::remote_desktop_view::DEFAULT_RDP_GFX);
                        m.rdp_gfx = Some(!cur);
                    },
                ),
                &p,
            ));
            let sec_pick = |label: &'static str,
                            v: nekoterm_store::model::RdpSecurityMode,
                            cx: &mut Context<Self>| {
                segment(
                    eid(format!("rdp-sec-{label}")),
                    label,
                    m.rdp_security_mode == v,
                    &p,
                    cx.listener(move |this, _e, _w, cx| {
                        this.sync(cx);
                        this.m.rdp_security_mode = v;
                        this.on_changed(cx);
                    }),
                )
            };
            c = c.child(form_row(
                "Security",
                None,
                div()
                    .vbox()
                    .gap(px(4.0))
                    .child(segmented(
                        "rdp-security-mode",
                        &p,
                        vec![
                            sec_pick(
                                "Auto (NLA / TLS)",
                                nekoterm_store::model::RdpSecurityMode::Auto,
                                cx,
                            ),
                            sec_pick(
                                "NLA only",
                                nekoterm_store::model::RdpSecurityMode::NlaOnly,
                                cx,
                            ),
                            sec_pick(
                                "TLS only",
                                nekoterm_store::model::RdpSecurityMode::TlsOnly,
                                cx,
                            ),
                        ],
                    ))
                    .child(message(RDP_TLS_ONLY_NOTE, p.text_dim)),
                &p,
            ));
            let clip_pick = |label: &'static str,
                             v: nekoterm_store::model::RdpClipboardMode,
                             cx: &mut Context<Self>| {
                segment(
                    eid(format!("rdp-clip-{label}")),
                    label,
                    m.rdp_clipboard_mode == v,
                    &p,
                    cx.listener(move |this, _e, _w, cx| {
                        this.sync(cx);
                        this.m.rdp_clipboard_mode = v;
                        if v == nekoterm_store::model::RdpClipboardMode::Off {
                            this.m.rdp_clipboard_images = false;
                        }
                        this.on_changed(cx);
                    }),
                )
            };
            let mut clip_col = div().vbox().gap(px(4.0)).child(segmented(
                "rdp-clipboard-mode",
                &p,
                vec![
                    clip_pick("Off", nekoterm_store::model::RdpClipboardMode::Off, cx),
                    clip_pick(
                        "Manual",
                        nekoterm_store::model::RdpClipboardMode::Manual,
                        cx,
                    ),
                    clip_pick(
                        "Bidirectional",
                        nekoterm_store::model::RdpClipboardMode::Bidirectional,
                        cx,
                    ),
                ],
            ));
            if m.rdp_clipboard_mode != nekoterm_store::model::RdpClipboardMode::Off {
                clip_col = clip_col
                    .child(self.check(
                        "rdp-clip-images".into(),
                        "Also share images",
                        m.rdp_clipboard_images,
                        cx,
                        |m| m.rdp_clipboard_images = !m.rdp_clipboard_images,
                    ))
                    .child(message(
                        "Images are fetched only when you click Copy remote image. Private tabs keep clipboard manual.",
                        p.text_dim,
                    ));
            }
            c = c.child(form_row(
                "Clipboard",
                Some("Private tabs limit clipboard to Manual; View-only disables outbound clipboard.".into()),
                clip_col,
                &p,
            ));
            c = c.child(form_row(
                "Sound",
                Some("Redirects uncompressed PCM audio from the remote session. Mute anytime from the session bar.".into()),
                self.check(
                    "rdp-play-sound".into(),
                    "Play remote audio",
                    m.rdp_play_sound,
                    cx,
                    |m| m.rdp_play_sound = !m.rdp_play_sound,
                ),
                &p,
            ));
            c = c.child(form_row(
                "TLS",
                Some("Enable only for trusted hosts with self-signed certificates. The first certificate is remembered for the host name exactly as typed here (a short name, the full name and an IP address are separate); a different one later is refused until you trust it. Remove it under Settings > Security.".into()),
                self.check(
                    "rdp-tls-self".into(),
                    "Accept self-signed certificates",
                    m.rdp_tls_accept_self_signed,
                    cx,
                    |m| m.rdp_tls_accept_self_signed = !m.rdp_tls_accept_self_signed,
                ),
                &p,
            ));
        }
        if !is_rdp {
            let quality_pick = |q: nekoterm_core::remote_desktop::VncQuality,
                                cx: &mut Context<Self>| {
                segment(
                    eid(format!("vnc-quality-{}", q.as_str())),
                    q.label(),
                    m.vnc_quality == q,
                    &p,
                    cx.listener(move |this, _e, _w, cx| {
                        this.sync(cx);
                        this.m.vnc_quality = q;
                        this.on_changed(cx);
                    }),
                )
            };
            c = c.child(form_row(
                "Quality",
                Some(
                    "High uses JPEG for photos while keeping text sharp; Lossless uses no JPEG."
                        .into(),
                ),
                segmented(
                    "vnc-quality",
                    &p,
                    vec![
                        quality_pick(nekoterm_core::remote_desktop::VncQuality::Lossless, cx),
                        quality_pick(nekoterm_core::remote_desktop::VncQuality::High, cx),
                        quality_pick(nekoterm_core::remote_desktop::VncQuality::Medium, cx),
                        quality_pick(nekoterm_core::remote_desktop::VncQuality::Low, cx),
                    ],
                ),
                &p,
            ));
            c = c.child(form_row(
                "Resize",
                Some(
                    "Off by default: resizing a VNC desktop changes it for everyone connected. Only works with single-screen servers that support ExtendedDesktopSize."
                        .into(),
                ),
                self.check(
                    "vnc-dynamic-resize".into(),
                    "Resize remote desktop to fit pane",
                    m.vnc_dynamic_resize,
                    cx,
                    |m| m.vnc_dynamic_resize = !m.vnc_dynamic_resize,
                ),
                &p,
            ));
            c = c.child(form_row(
                "TLS",
                Some("For servers that offer VeNCrypt (TLS with a certificate). Enable only for trusted hosts with self-signed certificates: the first certificate is remembered for the host name exactly as typed here, and a different one later is refused until you trust it. Remove it under Settings > Security. With this on, a server that offers both TLS and a plain VNC password is connected over TLS, and a server that offers no TLS is refused.".into()),
                self.check(
                    "vnc-tls-self".into(),
                    nekoterm_core::remote_desktop::VNC_TLS_LABEL,
                    m.rdp_tls_accept_self_signed,
                    cx,
                    |m| m.rdp_tls_accept_self_signed = !m.rdp_tls_accept_self_signed,
                ),
                &p,
            ));
        }
        c.into_any_element()
    }

    /// The local shell in Basics: which shell.
    fn local_basics(&mut self) -> gpui::AnyElement {
        div()
            .vbox()
            .child(self.row("Shell", "shell", None))
            .into_any_element()
    }

    /// The local shell's Advanced fold: arguments, start directory, startup input, environment.
    fn local_advanced(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let mut c = div().vbox();
        c = c.child(self.args_row(cx));
        c = c.child(self.browse_row_of("Start directory", "start_dir", true, cx));
        c = c.child(self.row(
            "Startup input",
            "startup_input",
            Some("Typed into the shell after it starts, then Enter. Plain text, one line."),
        ));
        c = c.child(self.env_ui(cx));
        c.into_any_element()
    }

    /// The local shell's arguments: a summary and a button that opens the same one-per-row list
    /// window Settings uses for its shell arguments.
    fn args_row(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = self.palette;
        let summary = crate::list_edit::summary(
            &self.m.args,
            crate::list_edit::ARGUMENTS,
            crate::settings_ui::SUMMARY_CHARS,
        );
        form_row(
            "Arguments",
            Some("One per row, passed to the shell in this order.".into()),
            crate::settings_ui::list_control(
                "args-edit",
                summary,
                &p,
                cx.listener(|this, _e, w, cx| this.edit_args(w, cx)),
            ),
            &p,
        )
        .into_any_element()
    }

    fn edit_args(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        crate::list_edit::open_list_editor(
            crate::list_edit::ListEditSpec {
                title: "Shell arguments".into(),
                hint:
                    "One argument per row, passed to the shell in this order when the tab starts."
                        .into(),
                placeholder: "an argument, for example -NoLogo".into(),
                add_label: "Add an argument".into(),
                items: self.m.args.clone(),
                rules: crate::settings_ui::ARGS_RULES,
                preview: Some(crate::settings_ui::args_preview),
            },
            |this: &mut BookmarkEditor, items, cx| {
                this.m.args = items;
                this.mark_touched("args");
                this.on_changed(cx);
            },
            window,
            cx,
        );
    }

    /// Terminal type: the usual names to pick from, and the field for any other.
    fn term_row(&self, cx: &mut Context<Self>) -> gpui::Div {
        let p = self.palette;
        let cur = self
            .fields
            .get("term")
            .map(|f| f.read(cx).text().trim().to_string())
            .unwrap_or_default();
        let segs: Vec<crate::ui::widgets::Seg> = form::TERM_CHOICES
            .iter()
            .map(|&t| {
                segment(
                    eid(format!("term-{t}")),
                    t,
                    cur == t,
                    &p,
                    cx.listener(move |this, _e, _w, cx| {
                        if let Some(f) = this.fields.get("term") {
                            f.update(cx, |f, cx| f.set_text(t, cx));
                        }
                        this.mark_touched("term");
                        this.on_changed(cx);
                    }),
                )
            })
            .collect();
        form_row(
            "Terminal type",
            Some("Pick one, or type another name below. Empty uses the default.".into()),
            div()
                .vbox()
                .gap(px(4.0))
                .child(segmented_fit("term-choices", &p, segs))
                .child(self.field("term")),
            &p,
        )
    }

    fn overrides(&self) -> gpui::AnyElement {
        let p = self.palette;
        let mut c = div().vbox();
        c = c.child(form_row("Theme", None, self.theme_select.clone(), &p));
        c = c.child(self.row("Font family", "font_family", None));
        c = c.child(form_row(
            "Font size",
            None,
            div().w(px(300.0)).child(self.field("font_size")),
            &p,
        ));
        c.into_any_element()
    }

    fn read_only(&self) -> gpui::AnyElement {
        let p = self.palette;
        let kind = match &self.m.kind {
            Kind::Other(k) => k.clone(),
            _ => String::new(),
        };
        let mut c = div().vbox().gap(px(6.0)).child(message(
            format!("This session type ({kind}) is not supported by this version."),
            p.warn,
        ));
        c = c.child(div().text_color(hsla(p.text_dim)).child("It is kept exactly as saved and listed in the sidebar, but it is shown read-only: it cannot be edited, opened or rewritten by this version."));
        c = c.child(form_row(
            "Title",
            None,
            div().text_color(hsla(p.text)).child(self.m.title.clone()),
            &p,
        ));
        for (k, v) in &self.m.other_info {
            c = c.child(form_row(
                k.clone(),
                None,
                div().text_color(hsla(p.text)).child(v.clone()),
                &p,
            ));
        }
        if !self.m.description.is_empty() {
            c = c.child(form_row(
                "Description",
                None,
                div()
                    .text_color(hsla(p.text))
                    .child(self.m.description.clone()),
                &p,
            ));
        }
        if !self.m.tags.is_empty() {
            c = c.child(form_row(
                "Tags",
                None,
                div().text_color(hsla(p.text)).child(self.m.tags.clone()),
                &p,
            ));
        }
        c.into_any_element()
    }

    /// The shown test result was produced from an older state of the form.
    fn test_stale(&self) -> bool {
        result_is_stale(
            self.test_ran_gen,
            self.test_gen,
            matches!(self.test, TestState::Done(..) | TestState::Failed(_)),
        )
    }

    fn test_panel(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let p = self.palette;
        let mut col = div()
            .vbox()
            .gap(px(2.0))
            .p(px(8.0))
            .rounded(px(R_CARD))
            .border_1()
            .border_color(hsla(p.border));
        if self.test_stale() {
            col = col.child(message("The form changed after this test ran, so the result below may not apply. Run the test again.", p.warn));
        }
        match &self.test {
            TestState::Idle => return None,
            TestState::Running => {
                col = col.child(
                    div()
                        .text_color(hsla(p.text_dim))
                        .child("Testing the connection..."),
                )
            }
            TestState::Failed(e) => {
                col = col.child(message(format!("Test not run: {e}"), p.danger));
                if self.test_needs_unlock {
                    col =
                        col.child(div().flex().child(
                            Btn::secondary("unlock-test", "Unlock the vault...", &p).on(
                                cx.listener(|this, _e, _w, cx| this.unlock(VaultNeed::Unlock, cx)),
                            ),
                        ));
                }
            }
            TestState::Done(r, warnings) => {
                col = col.child(message(
                    if r.ok {
                        format!("Connection test succeeded in {} ms.", r.elapsed_ms)
                    } else {
                        format!("Connection test failed after {} ms.", r.elapsed_ms)
                    },
                    if r.ok { p.ok } else { p.danger },
                ));
                if !r.ok {
                    col = col.child(message(describe_failure(r), p.danger));
                }
                if let Some(h) = &r.host_key {
                    col = col.child(message(format!("Host key {h} was not trusted by the test. Connect once from a tab to accept it."), p.warn));
                }
                for n in &r.needs {
                    col = col.child(message(format!("Needs: {n}"), p.warn));
                }
                for (d, o) in &r.forwards {
                    col = col.child(message(format!("Forward {d}: {o}"), p.text_dim));
                }
                for w in warnings {
                    col = col.child(message(w.clone(), p.warn));
                }
                if self.test_needs_unlock {
                    col =
                        col.child(div().flex().child(
                            Btn::secondary("unlock-test", "Unlock the vault...", &p).on(
                                cx.listener(|this, _e, _w, cx| this.unlock(VaultNeed::Unlock, cx)),
                            ),
                        ));
                }
                for s in &r.steps {
                    col = col.child(
                        div()
                            .text_size(px(T_CAPTION))
                            .text_color(hsla(p.text_dim))
                            .child(s.clone()),
                    );
                }
            }
        }
        Some(col.into_any_element())
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if dialog_key(ev, window, cx) == Some(ModalKey::Cancel) {
            self.request_close(window, cx);
            cx.stop_propagation();
            return;
        }
        let m = ev.keystroke.modifiers;
        if ev.keystroke.key == "enter" && m.control {
            self.try_save(window, cx);
            cx.stop_propagation();
        }
    }
}

impl Render for BookmarkEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        self.push_palette(p, cx);
        self.probe_shown_hops(window, cx);
        let title = match (&self.target, &self.m.kind) {
            (_, Kind::Other(_)) => "Bookmark (read only)".to_string(),
            (EditTarget::New { .. }, _) => "New bookmark".to_string(),
            _ => "Edit bookmark".to_string(),
        };
        let height = (f32::from(window.viewport_size().height) * 0.92 - 150.0).max(240.0);
        let other = matches!(self.m.kind, Kind::Other(_));
        self.row_focus.begin(&self.scroll, cx);
        let mut content = div().vbox().pr(px(10.0));
        match &self.load_state {
            LoadState::Loading => {
                content = content.child(div().text_color(hsla(p.text_dim)).child("Loading..."));
            }
            LoadState::Failed(e) => {
                content = content.child(message(e.clone(), p.danger));
            }
            LoadState::Ready if other => {
                content = content.child(self.read_only());
            }
            LoadState::Ready => {
                content = content.child(self.identity(cx));
                // The basics first: what a first connection needs. Telnet, serial, RDP and VNC
                // still show their whole connection section here.
                content = content.child(match self.m.kind {
                    Kind::Ssh => {
                        let conn = self.ssh_connection();
                        let login = self.ssh_login(cx);
                        div().vbox().child(conn).child(login).into_any_element()
                    }
                    Kind::Telnet => self.telnet_section(cx),
                    Kind::Serial => self.serial_section(window, cx),
                    Kind::Rdp => self.remote_desktop_section(true, cx),
                    Kind::Vnc => self.remote_desktop_section(false, cx),
                    _ => self.local_basics(),
                });
                // Everything else is folded, closed, each header saying what is set inside.
                for f in form::folds_of(&self.m.kind) {
                    let inner = match f {
                        Fold::Details => self.details(cx),
                        Fold::Appearance => self.overrides(),
                        Fold::Logging => self.logging_section(cx),
                        Fold::Advanced if self.m.kind == Kind::Ssh => self.ssh_advanced(window, cx),
                        Fold::Advanced => self.local_advanced(cx),
                        Fold::Jumps | Fold::Forwards => continue,
                    };
                    content = content.child(self.fold_section(f, inner, cx));
                }
            }
        }
        let blocking = has_blocking(&self.errors);
        // The test report lives at the end of the scrolling body (it can be long).
        if let Some(t) = self.test_panel(cx) {
            content = content.child(t);
        }
        self.row_focus.finish();
        // One line is always reserved, so a message appearing or going does not move the form.
        let mut status = div()
            .vbox()
            .gap(px(4.0))
            .pt(px(8.0))
            .min_h(px(STATUS_LINE_H));
        if let Some(e) = &self.save_error {
            let mut r = div()
                .flex_items_center()
                .gap(px(8.0))
                .child(message(e.clone(), p.danger).flex_shrink().min_w(px(0.0)));
            if let SaveRetry::AfterUnlock { need, .. } = self.save_retry {
                r = r.child(
                    Btn::secondary("unlock-save", need.button(), &p)
                        .on(cx.listener(move |this, _e, _w, cx| this.unlock(need, cx))),
                );
            }
            status = status.child(r);
        } else if blocking
            && !other
            && let Some(e) = {
                let touched = self.touched.positional_set();
                let vis: Vec<_> = visible_errors(&self.errors, &touched, self.attempted)
                    .into_iter()
                    .cloned()
                    .collect();
                first_blocking(&vis).cloned()
            }
        {
            status = status.child(message(
                format!("Fix this to save: {}", e.message),
                p.danger,
            ));
        }
        let body = div()
            .vbox()
            .child(
                scroll_container("editor-scroll", &self.scroll, &p)
                    .h(px(height))
                    .child(content),
            )
            .child(status)
            .into_any_element();
        let ready = self.is_ready();
        let footer = dialog_footer()
            .when_ssh(!other && self.m.kind == Kind::Ssh, |d| {
                d.child(
                    Btn::secondary(
                        "test-conn",
                        if matches!(self.test, TestState::Running) {
                            "Testing..."
                        } else {
                            "Test connection"
                        },
                        &p,
                    )
                    .enabled(!matches!(self.test, TestState::Running) && ready)
                    .on(cx.listener(|this, _e, w, cx| this.run_test(w, cx))),
                )
            })
            .child(
                Btn::secondary("editor-cancel", if other { "Close" } else { "Cancel" }, &p)
                    .on(cx.listener(|this, _e, w, cx| this.request_close(w, cx))),
            )
            .when_ssh(!other, |d| {
                d.child(
                    Btn::primary(
                        "editor-save",
                        if self.saving { "Saving..." } else { "Save" },
                        &p,
                    )
                    .enabled(!self.saving && ready)
                    .on(cx.listener(|this, _e, w, cx| this.try_save(w, cx))),
                )
                .child(
                    Btn::secondary("editor-save-connect", "Save & Connect", &p)
                        .enabled(!self.saving && ready)
                        .on(cx.listener(|this, _e, w, cx| this.try_save_with(w, cx, true))),
                )
            })
            .into_any_element();
        dialog_root("bookmark-editor", &self.focus, cx.listener(Self::on_key)).child(modal_frame(
            &p,
            window,
            title,
            680.0,
            body,
            Some(footer),
        ))
    }
}

/// Height reserved under the form for one message line (the save error or the first blocking
/// field), so it does not make the dialog grow when it appears.
const STATUS_LINE_H: f32 = 30.0;

/// Helper note shown under the RDP Security option in the bookmark editor (non-focusable).
const RDP_TLS_ONLY_NOTE: &str = "Auto negotiates CredSSP/NLA (recommended for Windows) or TLS; use TLS only for non-NLA hosts such as xrdp. Plaintext RDP is never allowed.";

/// Tiny conditional-builder helper (gpui's `when` needs the `FluentBuilder` trait import).
trait WhenSsh: Sized {
    fn when_ssh(self, cond: bool, f: impl FnOnce(Self) -> Self) -> Self {
        if cond { f(self) } else { self }
    }
}
impl WhenSsh for gpui::Div {}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_store::Group;

    #[test]
    fn rdp_tls_only_note_mentions_tls_only_and_credssp_nla() {
        assert!(RDP_TLS_ONLY_NOTE.contains("CredSSP/NLA"));
        assert!(RDP_TLS_ONLY_NOTE.contains("TLS only"));
        assert!(RDP_TLS_ONLY_NOTE.contains("Plaintext RDP is never allowed"));
    }

    /// The editor opened a bookmark while it named profile P. P is deleted (the store clears the
    /// bookmark), then the editor saves. It used to write P's id back, leaving a dangling id.
    #[test]
    fn saving_does_not_bring_back_a_deleted_profile() {
        let st = nekoterm_store::Store::open_in_memory().unwrap();
        let p = st.create_profile("p", Default::default()).unwrap();
        let mut b = Bookmark::ssh("b", "h", "u");
        b.profile_id = Some(p.id.clone());
        let b = st.create_bookmark(b).unwrap();
        let opened_with = b.profile_id.clone();
        assert_eq!(opened_with, Some(p.id.clone()));
        // Still named by the stored bookmark: kept.
        assert_eq!(
            profile_id_on_save(&st, &b.id, opened_with.clone(), opened_with.as_deref()),
            Some(p.id.clone())
        );
        st.delete_profile(&p.id).unwrap();
        assert_eq!(
            profile_id_on_save(&st, &b.id, opened_with.clone(), opened_with.as_deref()),
            None
        );
        // A stored id that names nothing (an import) is dropped too.
        let mut stale = st.get_bookmark(&b.id).unwrap();
        stale.profile_id = Some("gone".into());
        st.update_bookmark(&stale).unwrap();
        assert_eq!(
            profile_id_on_save(&st, &b.id, opened_with.clone(), opened_with.as_deref()),
            None
        );
    }

    /// The Profile choice in the editor: a choice the user changed is kept when the profile
    /// exists; one left as it was follows the stored bookmark.
    #[test]
    fn a_changed_profile_choice_is_kept_if_the_profile_exists() {
        let st = nekoterm_store::Store::open_in_memory().unwrap();
        let a = st.create_profile("a", Default::default()).unwrap();
        let b2 = st.create_profile("b", Default::default()).unwrap();
        let bm = st.create_bookmark(Bookmark::ssh("x", "h", "u")).unwrap();
        // None -> a: the user's choice.
        assert_eq!(
            profile_id_on_save(&st, &bm.id, Some(a.id.clone()), None),
            Some(a.id.clone())
        );
        // a -> b, and back to "Default profile".
        assert_eq!(
            profile_id_on_save(&st, &bm.id, Some(b2.id.clone()), Some(a.id.as_str())),
            Some(b2.id.clone())
        );
        assert_eq!(
            profile_id_on_save(&st, &bm.id, None, Some(a.id.as_str())),
            None
        );
        // A choice that names nothing (the profile was deleted meanwhile) is dropped.
        assert_eq!(
            profile_id_on_save(&st, &bm.id, Some("gone".into()), None),
            None
        );
        // A new bookmark, choice left as it opened (a copy of a bookmark that named a profile
        // that is gone): dropped too.
        assert_eq!(
            profile_id_on_save(&st, "new-id", Some("gone".into()), Some("gone")),
            None
        );
        // A new bookmark has no stored row: the choice stands.
        assert_eq!(
            profile_id_on_save(&st, "new-id", Some(a.id.clone()), None),
            Some(a.id)
        );
    }

    #[test]
    fn a_profile_id_that_names_nothing_is_reported() {
        let p = |id: &str| nekoterm_store::profiles::Profile {
            id: id.into(),
            name: id.into(),
            sort_order: 0,
            values: Default::default(),
            created_at: 0,
            updated_at: 0,
        };
        assert!(!profile_missing(None, &[]));
        assert!(!profile_missing(Some("a"), &[p("a")]));
        assert!(profile_missing(Some("gone"), &[p("a")]));
        assert_eq!(PROFILE_NOT_FOUND, "Profile not found (uses the default)");
    }

    fn g(id: &str, name: &str, parent: Option<&str>, order: i64) -> Group {
        Group {
            id: id.into(),
            name: name.into(),
            parent_id: parent.map(str::to_string),
            color: None,
            sort_order: order,
            created_at: 0,
            updated_at: 0,
            extra: Default::default(),
        }
    }

    /// A profile that kept passwords in the keychain and then switched to the vault: the editor
    /// no longer says only "None saved." but where one may still be, and how to move it.
    #[test]
    fn the_editor_names_a_password_left_in_the_other_store_after_a_switch() {
        use nekoterm_store::secrets::{BackendKind, SecretLocation};
        let names = nekoterm_core::platform::keychain_names();
        // The probe the editor runs: the vault is in use, the profile used the keychain before,
        // and the keychain is not asked.
        let store = nekoterm_store::Store::open_in_memory().unwrap();
        let b = store
            .create_bookmark(nekoterm_store::Bookmark::ssh(
                "web",
                "web.example.com",
                "deploy",
            ))
            .unwrap();
        // A password was saved for it while the keychain was in use (the record stays after a
        // switch); the vault has none.
        store.update_settings(|s| s.keychain_used = true).unwrap();
        let vault = store
            .vault()
            .with_params(nekoterm_store::crypto::KdfParams::weak_for_tests());
        vault.init("pw").unwrap();
        let key = SecretKey::password(&b.id);
        store.save_secret(&vault, &key, &"pw".into(), None).unwrap();
        nekoterm_store::SecretStore::delete(&vault, &key).unwrap();
        let svc = crate::app::Services::new(store);
        let status = probe_secret_status(&svc, &b, true);
        assert_eq!(status.store, Some(BackendKind::Vault));
        assert_eq!(
            status.password,
            Saved::OtherUnchecked(BackendKind::Keychain)
        );
        let text = saved_status_text(status.password, status.store, names);
        assert!(text.contains("None saved in the encrypted vault"), "{text}");
        assert!(text.contains(names.store), "{text}");
        assert!(text.contains("Settings > Security"), "{text}");
        // A profile that never used the keychain has nothing to point at.
        let store = nekoterm_store::Store::open_in_memory().unwrap();
        store
            .vault()
            .with_params(nekoterm_store::crypto::KdfParams::weak_for_tests())
            .init("pw")
            .unwrap();
        let svc = crate::app::Services::new(store);
        let b = svc
            .store()
            .create_bookmark(nekoterm_store::Bookmark::ssh(
                "web",
                "web.example.com",
                "deploy",
            ))
            .unwrap();
        assert_eq!(probe_secret_status(&svc, &b, true).password, Saved::No);
        // When the other storage was read and holds one, the line says so as a fact.
        let found = saved_when_absent(SecretLocation::OtherStore(BackendKind::Keychain));
        let text = saved_status_text(found, Some(BackendKind::Vault), names);
        assert!(
            text.contains(&format!("One is saved in {}", names.store)),
            "{text}"
        );
        assert!(found.none_here() && !Saved::Yes.none_here());
        assert_eq!(saved_when_absent(SecretLocation::Nowhere), Saved::No);
        assert_eq!(
            saved_status_text(Saved::No, Some(BackendKind::Keychain), names),
            format!("None saved in {}.", names.store)
        );
    }

    #[test]
    fn only_a_config_entry_with_a_user_lets_the_user_name_stay_empty() {
        use crate::connect::mapping::ConfigHint;
        let with = |user: &str| ConfigHint {
            hostname: "build.example.com".to_string(),
            user: user.to_string(),
            port: 2222,
            identity_file: None,
            jump: Vec::new(),
            proxy_command: false,
            strict: Default::default(),
        };
        assert!(!config_supplies_user(None));
        assert!(!config_supplies_user(Some(&with(""))));
        assert!(config_supplies_user(Some(&with("deploy"))));
        assert!(form::user_hint(config_supplies_user(Some(&with("")))).starts_with("Required"));
    }

    #[test]
    fn the_secret_hint_is_one_short_line() {
        assert!(
            SECRET_HINT.len() <= 30 && !SECRET_HINT.contains('\n'),
            "{SECRET_HINT}"
        );
    }

    #[test]
    fn saving_with_a_silent_keychain_ends_with_an_error_and_keeps_the_bookmark() {
        let svc = crate::app::Services::new(nekoterm_store::Store::open_in_memory().unwrap());
        let b = nekoterm_store::Bookmark::ssh("web", "web.example.com", "deploy");
        let typed = TypedSecrets {
            remove_hops: Vec::new(),
            password: Some(Zeroizing::new("hunter2".to_string())),
            ..Default::default()
        };
        let t = std::time::Instant::now();
        let r = save_blocking(
            Some(svc.clone()),
            b,
            false,
            None,
            None,
            typed,
            (false, false, false),
            &|_| Err(nekoterm_store::Error::KeychainNotAnswering),
        );
        assert!(t.elapsed() < std::time::Duration::from_secs(5));
        let Err(e) = r else {
            panic!("the save must report the keychain");
        };
        assert!(e.message.contains("did not answer"), "{}", e.message);
        assert!(e.message.contains("bookmark was saved"), "{}", e.message);
        assert_eq!(e.unlock, None);
        let saved = e.saved.expect("the bookmark itself was saved");
        assert!(svc.store().get_bookmark(&saved.id).is_ok());
    }

    #[test]
    fn a_cancelled_keychain_wait_ends_the_whole_save_with_one_coherent_message() {
        let svc = crate::app::Services::new(nekoterm_store::Store::open_in_memory().unwrap());
        let b = nekoterm_store::Bookmark::ssh("web", "web.example.com", "deploy");
        let typed = TypedSecrets {
            remove_hops: Vec::new(),
            password: Some(Zeroizing::new("hunter2".to_string())),
            ..Default::default()
        };
        let r = save_blocking(
            Some(svc.clone()),
            b,
            false,
            None,
            None,
            typed,
            (false, false, false),
            &|_| Err(nekoterm_store::Error::KeychainCancelled),
        );
        let Err(e) = r else {
            panic!("the save must report the cancelled wait");
        };
        assert_eq!(
            e.message,
            "The bookmark was saved. Its password was not saved, because waiting for the system keychain was cancelled."
        );
        assert!(
            !e.message.contains("Nothing was changed"),
            "no clash: {}",
            e.message
        );
        assert!(e.saved.is_some());
    }

    fn stale_setup() -> (crate::app::Services, nekoterm_store::Bookmark, String) {
        let svc = crate::app::Services::new(nekoterm_store::Store::open_in_memory().unwrap());
        let st = svc.store();
        let opened = st
            .create_bookmark(nekoterm_store::Bookmark::ssh(
                "web",
                "web.example.com",
                "deploy",
            ))
            .unwrap();
        let g = st.create_group("prod", None).unwrap();
        (svc.clone(), opened, g.id)
    }

    fn stale_for(opened: &Bookmark, pick: Pick) -> Stale {
        // The editor's form is untouched except for what the test changes in `mine`.
        Stale {
            opened: opened.clone(),
            seen: opened.clone(),
            pick,
        }
    }

    fn save_edit(
        svc: &crate::app::Services,
        mine: Bookmark,
        stale: Option<Stale>,
    ) -> Result<(Bookmark, usize, bool), SaveErr> {
        save_blocking(
            Some(svc.clone()),
            mine,
            true,
            None,
            stale,
            TypedSecrets::default(),
            (false, false, false),
            &|svc| svc.secret_store(),
        )
    }

    #[test]
    fn save_does_not_move_a_bookmark_back_from_the_folder_it_was_moved_to() {
        let (svc, opened, group) = stale_setup();
        let st = svc.store();
        // The editor opened; the bookmark is then moved to a folder.
        let mut moved = opened.clone();
        moved.group_id = Some(group.clone());
        st.update_bookmark(&moved).unwrap();
        // The user edits the title and saves what the editor holds (the old folder).
        let mut mine = opened.clone();
        mine.title = "web (edited)".into();
        let (saved, _, _) = save_edit(&svc, mine, Some(stale_for(&opened, Pick::Ask))).unwrap();
        assert_eq!(saved.title, "web (edited)");
        assert_eq!(saved.group_id.as_deref(), Some(group.as_str()));
        assert_eq!(
            st.get_bookmark(&opened.id).unwrap().group_id.as_deref(),
            Some(group.as_str())
        );
    }

    /// A secret store with nothing in it that accepts everything (the current backend of a
    /// profile that switched to the vault).
    #[derive(Debug)]
    struct EmptyVault;
    impl nekoterm_store::SecretStore for EmptyVault {
        fn kind(&self) -> nekoterm_store::secrets::BackendKind {
            nekoterm_store::secrets::BackendKind::Vault
        }
        fn state(&self) -> nekoterm_store::Result<nekoterm_store::secrets::BackendState> {
            Ok(nekoterm_store::secrets::BackendState::Ready)
        }
        fn set(
            &self,
            _: &SecretKey,
            _: &nekoterm_store::SecretString,
        ) -> nekoterm_store::Result<()> {
            Ok(())
        }
        fn get(
            &self,
            _: &SecretKey,
        ) -> nekoterm_store::Result<Option<nekoterm_store::SecretString>> {
            Ok(None)
        }
        fn delete(&self, _: &SecretKey) -> nekoterm_store::Result<bool> {
            Ok(false)
        }
    }

    #[derive(Debug, Default)]
    struct MapKeychain(
        std::sync::Mutex<std::collections::HashMap<SecretKey, nekoterm_store::SecretString>>,
        std::sync::atomic::AtomicUsize,
    );
    impl nekoterm_store::SecretStore for MapKeychain {
        fn kind(&self) -> nekoterm_store::secrets::BackendKind {
            nekoterm_store::secrets::BackendKind::Keychain
        }
        fn state(&self) -> nekoterm_store::Result<nekoterm_store::secrets::BackendState> {
            Ok(nekoterm_store::secrets::BackendState::Ready)
        }
        fn set(
            &self,
            k: &SecretKey,
            v: &nekoterm_store::SecretString,
        ) -> nekoterm_store::Result<()> {
            self.0.lock().unwrap().insert(k.clone(), v.clone());
            Ok(())
        }
        fn get(
            &self,
            k: &SecretKey,
        ) -> nekoterm_store::Result<Option<nekoterm_store::SecretString>> {
            Ok(self.0.lock().unwrap().get(k).cloned())
        }
        fn delete(&self, k: &SecretKey) -> nekoterm_store::Result<bool> {
            self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(self.0.lock().unwrap().remove(k).is_some())
        }
    }

    /// A profile that kept its passwords in the keychain and then switched to the vault: an
    /// editor save that moves the bookmark to another host drops the password bound to the old
    /// one, and its keychain copy must go too (the current backend, the vault, never held it).
    #[test]
    fn an_editor_save_that_drops_a_secret_purges_its_keychain_copy_after_a_switch_to_the_vault() {
        use nekoterm_store::SecretStore;
        use nekoterm_store::secrets::BackendKind;
        use nekoterm_store::settings::SecretBackendChoice;
        for merged in [false, true] {
            let store = nekoterm_store::Store::open_in_memory().unwrap();
            let kc = std::sync::Arc::new(MapKeychain::default());
            store.set_keychain_for_tests(kc.clone());
            store
                .update_settings(|c| {
                    c.secret_backend = SecretBackendChoice::Keychain;
                    c.secret_backend_resolved = Some(BackendKind::Keychain);
                })
                .unwrap();
            let opened = store
                .create_bookmark(nekoterm_store::Bookmark::ssh(
                    "web",
                    "web.example.com",
                    "deploy",
                ))
                .unwrap();
            let key = SecretKey::password(&opened.id);
            store
                .save_secret(
                    kc.as_ref(),
                    &key,
                    &nekoterm_store::SecretString::new("pw"),
                    None,
                )
                .unwrap();
            store
                .update_settings(|c| {
                    c.secret_backend = SecretBackendChoice::Vault;
                    c.secret_backend_resolved = Some(BackendKind::Vault);
                })
                .unwrap();
            let svc = crate::app::Services::new(store.clone());
            let mut mine = opened.clone();
            if let nekoterm_store::model::Session::Ssh(s) = &mut mine.session {
                s.host = "elsewhere.example.com".into();
            }
            let stale = merged.then(|| stale_for(&opened, Pick::Ask));
            save_blocking(
                Some(svc),
                mine,
                true,
                None,
                stale,
                TypedSecrets::default(),
                (false, false, false),
                &|_| Ok(std::sync::Arc::new(EmptyVault)),
            )
            .unwrap();
            assert!(
                kc.get(&key).unwrap().is_none(),
                "the keychain copy stayed behind (merged={merged})"
            );
        }
    }

    /// A save on the vault backend that drops nothing never touches the OS keychain, whatever is
    /// waiting on the pending list (an unrelated save must not retry it, and may block on it).
    #[test]
    fn a_save_that_drops_no_secret_makes_no_keychain_call_even_with_pending_keys() {
        use nekoterm_store::secrets::BackendKind;
        use nekoterm_store::settings::SecretBackendChoice;
        let store = nekoterm_store::Store::open_in_memory().unwrap();
        let kc = std::sync::Arc::new(MapKeychain::default());
        store.set_keychain_for_tests(kc.clone());
        store
            .update_settings(|c| {
                c.secret_backend = SecretBackendChoice::Keychain;
                c.secret_backend_resolved = Some(BackendKind::Keychain);
            })
            .unwrap();
        let b = store
            .create_bookmark(nekoterm_store::Bookmark::ssh(
                "web",
                "web.example.com",
                "deploy",
            ))
            .unwrap();
        let other = SecretKey::password("someone-else");
        // The keychain holds a password (so it counts as in use), then the profile moves on.
        store
            .save_secret(
                kc.as_ref(),
                &SecretKey::password(&b.id),
                &nekoterm_store::SecretString::new("x"),
                None,
            )
            .unwrap();
        store
            .update_settings(|c| {
                c.secret_backend = SecretBackendChoice::Vault;
                c.secret_backend_resolved = Some(BackendKind::Vault);
                c.keychain_purge_pending = vec![format!("{}\u{1f}{}", other.owner, other.slot)];
            })
            .unwrap();
        let before = kc.1.load(std::sync::atomic::Ordering::SeqCst);
        let svc = crate::app::Services::new(store.clone());
        let typed = TypedSecrets {
            remove_hops: Vec::new(),
            password: Some(Zeroizing::new("new".to_string())),
            ..Default::default()
        };
        save_blocking(
            Some(svc),
            b,
            true,
            None,
            None,
            typed,
            (false, false, false),
            &|_| Ok(std::sync::Arc::new(EmptyVault)),
        )
        .unwrap();
        assert_eq!(
            kc.1.load(std::sync::atomic::Ordering::SeqCst),
            before,
            "the save asked the keychain"
        );
    }

    /// On the keychain backend a password typed again under a key the save drops survives it (the
    /// old copy goes, the new one is written after).
    #[test]
    fn a_password_typed_again_under_a_dropped_key_survives_on_the_keychain_backend() {
        use nekoterm_store::SecretStore;
        use nekoterm_store::secrets::BackendKind;
        use nekoterm_store::settings::SecretBackendChoice;
        let store = nekoterm_store::Store::open_in_memory().unwrap();
        let kc = std::sync::Arc::new(MapKeychain::default());
        store.set_keychain_for_tests(kc.clone());
        store
            .update_settings(|c| {
                c.secret_backend = SecretBackendChoice::Keychain;
                c.secret_backend_resolved = Some(BackendKind::Keychain);
            })
            .unwrap();
        let opened = store
            .create_bookmark(nekoterm_store::Bookmark::ssh(
                "web",
                "web.example.com",
                "deploy",
            ))
            .unwrap();
        let key = SecretKey::password(&opened.id);
        store
            .save_secret(
                kc.as_ref(),
                &key,
                &nekoterm_store::SecretString::new("old"),
                None,
            )
            .unwrap();
        let svc = crate::app::Services::new(store.clone());
        let mut mine = opened.clone();
        if let nekoterm_store::model::Session::Ssh(s) = &mut mine.session {
            s.host = "elsewhere.example.com".into();
        }
        let typed = TypedSecrets {
            remove_hops: Vec::new(),
            password: Some(Zeroizing::new("new".to_string())),
            ..Default::default()
        };
        let kc2 = kc.clone();
        save_blocking(
            Some(svc),
            mine,
            true,
            None,
            None,
            typed,
            (false, false, false),
            &move |_| Ok(kc2.clone()),
        )
        .unwrap();
        assert_eq!(
            kc.get(&key).unwrap().expect("the new password").expose(),
            "new"
        );
    }

    #[test]
    fn save_without_the_merge_moves_it_back() {
        // What the editor did before: the open-time snapshot is written whole.
        let (svc, opened, group) = stale_setup();
        let st = svc.store();
        let mut moved = opened.clone();
        moved.group_id = Some(group);
        st.update_bookmark(&moved).unwrap();
        let mut mine = opened.clone();
        mine.title = "web (edited)".into();
        let (saved, _, _) = save_edit(&svc, mine, None).unwrap();
        assert_eq!(saved.group_id, None, "the old path undoes the move");
    }

    #[test]
    fn save_asks_about_a_field_changed_both_here_and_elsewhere_and_writes_nothing() {
        let (svc, opened, _g) = stale_setup();
        let st = svc.store();
        let mut theirs = opened.clone();
        theirs.title = "renamed elsewhere".into();
        st.update_bookmark(&theirs).unwrap();
        let mut mine = opened.clone();
        mine.title = "renamed here".into();
        let Err(e) = save_edit(&svc, mine.clone(), Some(stale_for(&opened, Pick::Ask))) else {
            panic!("a conflict must ask");
        };
        assert_eq!(e.conflicts, vec!["Name".to_string()]);
        assert_eq!(
            st.get_bookmark(&opened.id).unwrap().title,
            "renamed elsewhere"
        );
        // The user's choice settles it.
        let (kept, _, _) =
            save_edit(&svc, mine.clone(), Some(stale_for(&opened, Pick::Mine))).unwrap();
        assert_eq!(kept.title, "renamed here");
        st.update_bookmark(&{
            let mut b = st.get_bookmark(&opened.id).unwrap();
            b.title = "third".into();
            b
        })
        .unwrap();
        let (taken, _, _) = save_edit(&svc, mine, Some(stale_for(&opened, Pick::Stored))).unwrap();
        assert_eq!(taken.title, "third");
    }

    fn host_of(b: &Bookmark) -> String {
        match &b.session {
            Session::Ssh(s) => s.host.clone(),
            _ => String::new(),
        }
    }

    fn typed_password() -> TypedSecrets {
        TypedSecrets {
            remove_hops: Vec::new(),
            password: Some(Zeroizing::new("hunter2".to_string())),
            ..Default::default()
        }
    }

    fn move_host_underneath(st: &nekoterm_store::Store, opened: &Bookmark, host: &str) {
        let mut theirs = opened.clone();
        if let Session::Ssh(s) = &mut theirs.session {
            s.host = host.into();
        }
        st.update_bookmark(&theirs).unwrap();
    }

    #[test]
    fn a_typed_password_is_not_saved_for_a_host_changed_underneath() {
        let (svc, opened, _g) = stale_setup();
        let st = svc.store();
        move_host_underneath(st, &opened, "other.example.com");
        let mut mine = opened.clone();
        mine.title = "web (edited)".into();
        for pick in [Pick::Ask, Pick::Mine, Pick::Stored] {
            let r = save_blocking(
                Some(svc.clone()),
                mine.clone(),
                true,
                None,
                Some(stale_for(&opened, pick)),
                typed_password(),
                (false, false, false),
                &|svc| svc.secret_store(),
            );
            let Err(e) = r else {
                panic!(
                    "{pick:?}: a password typed for the old host must not be bound to the new one"
                );
            };
            assert!(e.conflicts.is_empty(), "{pick:?}");
            assert!(e.message.contains("password"), "{}", e.message);
            let now = st.get_bookmark(&opened.id).unwrap();
            assert_eq!(
                (now.title.as_str(), host_of(&now).as_str()),
                ("web", "other.example.com")
            );
        }
    }

    #[test]
    fn a_password_is_not_written_when_the_host_moves_after_the_merge_committed() {
        // The keychain wait sits between the commit and the write: a sync (or another window)
        // can move the bookmark there.
        let (svc, opened, _g) = stale_setup();
        let st = svc.store();
        let mut mine = opened.clone();
        mine.title = "web (edited)".into();
        let moved = std::cell::Cell::new(false);
        let r = save_blocking(
            Some(svc.clone()),
            mine,
            true,
            None,
            Some(stale_for(&opened, Pick::Ask)),
            typed_password(),
            (false, false, false),
            &|svc| {
                // Another window changes the host of what the save just stored.
                let mut theirs = svc.store().get_bookmark(&opened.id).unwrap();
                if let Session::Ssh(s) = &mut theirs.session {
                    s.host = "other.example.com".into();
                }
                svc.store().update_bookmark(&theirs).unwrap();
                moved.set(true);
                svc.secret_store()
            },
        );
        assert!(moved.get());
        let Err(e) = r else {
            panic!("the password of the old host must not be saved for the new one");
        };
        assert!(
            e.message.contains("changed somewhere else"),
            "{}",
            e.message
        );
        assert!(e.message.contains("Type"), "{}", e.message);
        assert!(e.saved.is_some(), "the bookmark itself was saved");
        // The editor must show where the bookmark is now (not the old host the password was
        // typed for) and drop the typed secrets: the message says to type it again.
        let (stored, merged) = e
            .rebase
            .expect("the form is rebased onto the stored bookmark");
        assert_eq!(host_of(&stored), "other.example.com");
        assert_eq!(host_of(&merged), "other.example.com");
        assert_eq!(merged.title, "web (edited)", "the saved edit is kept");
        let key = SecretKey::password(&opened.id);
        assert!(
            st.secret_binding(&key).unwrap().is_none(),
            "no binding was recorded for the new host"
        );
    }

    #[test]
    fn a_refused_secret_save_rebases_the_form_so_the_next_save_succeeds() {
        let (svc, opened, _g) = stale_setup();
        let st = svc.store();
        move_host_underneath(st, &opened, "other.example.com");
        let mut mine = opened.clone();
        mine.title = "web (edited)".into();
        let r = save_blocking(
            Some(svc.clone()),
            mine,
            true,
            None,
            Some(stale_for(&opened, Pick::Ask)),
            TypedSecrets::default(),
            (true, false, false),
            &|svc| svc.secret_store(),
        );
        let Err(e) = r else {
            panic!("a removal for a moved destination is refused");
        };
        assert!(e.message.contains("not applied"), "{}", e.message);
        let (stored, merged) = e.rebase.expect("the form can be rebased");
        assert_eq!(host_of(&stored), "other.example.com");
        assert_eq!(host_of(&merged), "other.example.com");
        assert_eq!(merged.title, "web (edited)", "the non-secret edit is kept");
        // The editor now holds the stored bookmark as its base; the second Save, with the
        // secret fields cleared, goes through.
        let (saved, _, _) = save_edit(&svc, merged, Some(stale_for(&stored, Pick::Ask)))
            .expect("the second save succeeds");
        assert_eq!(saved.title, "web (edited)");
        assert_eq!(host_of(&saved), "other.example.com");
    }

    #[test]
    fn a_rebase_keeps_what_was_typed_while_the_save_ran() {
        let (_svc, opened, _g) = stale_setup();
        let sent = opened.clone();
        // Typed after the save started.
        let mut now = sent.clone();
        now.title = "typed during the save".into();
        // What is stored now: the host moved elsewhere.
        let mut merged = sent.clone();
        if let Session::Ssh(s) = &mut merged.session {
            s.host = "other.example.com".into();
        }
        let b = rebased_bookmark(&sent, &now, &merged);
        assert_eq!(b.title, "typed during the save");
        assert_eq!(host_of(&b), "other.example.com");
        // Nothing typed: exactly the merge.
        assert_eq!(rebased_bookmark(&sent, &sent, &merged), merged);
    }

    #[test]
    fn edits_made_while_a_save_ran_survive_the_reload() {
        let (svc, opened, _g) = stale_setup();
        let mut sent = opened.clone();
        sent.title = "sent".into();
        // The stored bookmark after the save: the merge changed the notes underneath.
        let mut saved = sent.clone();
        saved.description = "from the merge".into();
        // Typed after the save started.
        let mut now = sent.clone();
        now.title = "typed during the save".into();
        let m = reload_keeping_edits(&FormModel::from_bookmark(&now), &sent, &now, &saved)
            .expect("differs from stored");
        assert_eq!(m.title, "typed during the save");
        let mut back = saved.clone();
        m.apply_to(&mut back);
        assert_eq!(back.description, "from the merge");
        // Nothing typed meanwhile: exactly what is stored.
        let m = reload_keeping_edits(&FormModel::from_bookmark(&sent), &sent, &sent, &saved)
            .expect("differs from stored");
        assert_eq!(m, FormModel::from_bookmark(&saved));
        let _ = svc;
    }

    #[test]
    fn a_removed_proxy_password_is_not_applied_to_a_proxy_changed_underneath() {
        let (svc, opened, _g) = stale_setup();
        let st = svc.store();
        let mut theirs = st.get_bookmark(&opened.id).unwrap();
        if let Session::Ssh(s) = &mut theirs.session {
            s.proxy = Some(nekoterm_store::model::Proxy::Socks5 {
                host: "proxy.example".into(),
                port: 1080,
                username: None,
            });
        }
        st.update_bookmark(&theirs).unwrap();
        let mut mine = opened.clone();
        mine.title = "web (edited)".into();
        let r = save_blocking(
            Some(svc.clone()),
            mine,
            true,
            None,
            Some(stale_for(&opened, Pick::Ask)),
            TypedSecrets::default(),
            (false, false, true),
            &|svc| svc.secret_store(),
        );
        assert!(
            r.is_err(),
            "removing the proxy password of a proxy the user never saw"
        );
    }

    #[test]
    fn a_host_changed_underneath_is_kept_when_no_secret_is_involved() {
        let (svc, opened, _g) = stale_setup();
        let st = svc.store();
        move_host_underneath(st, &opened, "other.example.com");
        let mut mine = opened.clone();
        mine.title = "web (edited)".into();
        let (saved, _, _) = save_edit(&svc, mine, Some(stale_for(&opened, Pick::Ask))).unwrap();
        assert_eq!(host_of(&saved), "other.example.com");
        assert_eq!(saved.title, "web (edited)");
    }

    #[test]
    fn a_retry_after_a_partial_save_keeps_the_choice_made_for_a_conflict() {
        // The user's title lost to the stored one ("Use the stored ones"); the save stored the
        // bookmark but the keychain failed, so the editor stays open for a retry.
        let (svc, opened, _g) = stale_setup();
        let st = svc.store();
        let mut theirs = opened.clone();
        theirs.title = "renamed elsewhere".into();
        st.update_bookmark(&theirs).unwrap();
        let mut form = FormModel::from_bookmark(&opened);
        form.title = "renamed here".into();
        let mut mine = opened.clone();
        form.apply_to(&mut mine);
        let initial = opened.clone();
        let (saved, _, _) = save_edit(
            &svc,
            mine,
            Some(Stale {
                opened: opened.clone(),
                seen: initial,
                pick: Pick::Stored,
            }),
        )
        .unwrap();
        assert_eq!(saved.title, "renamed elsewhere");
        // The form still says "renamed here": it has to be reloaded from what is stored.
        let reloaded = form_to_reload(&form, &saved).expect("the form differs from what is stored");
        assert_eq!(reloaded.title, "renamed elsewhere");
        assert!(form_to_reload(&reloaded, &saved).is_none());
        // The retry, from the reloaded form, writes nothing new over the stored bookmark.
        let mut again = saved.clone();
        reloaded.apply_to(&mut again);
        let mut seen = saved.clone();
        reloaded.apply_to(&mut seen);
        let (retried, _, _) = save_edit(
            &svc,
            again,
            Some(Stale {
                opened: saved.clone(),
                seen,
                pick: Pick::Ask,
            }),
        )
        .unwrap();
        assert_eq!(retried.title, "renamed elsewhere");
        // Without the reload the old form is read as a fresh edit and undoes the choice.
        let mut stale_form_bookmark = saved.clone();
        form.apply_to(&mut stale_form_bookmark);
        let mut seen = saved.clone();
        FormModel::from_bookmark(&saved).apply_to(&mut seen);
        let (undone, _, _) = save_edit(
            &svc,
            stale_form_bookmark,
            Some(Stale {
                opened: saved.clone(),
                seen,
                pick: Pick::Ask,
            }),
        )
        .unwrap();
        assert_eq!(undone.title, "renamed here", "what the reload prevents");
    }

    #[test]
    fn a_keychain_still_waiting_for_its_dialog_says_so_not_cancelled() {
        let svc = crate::app::Services::new(nekoterm_store::Store::open_in_memory().unwrap());
        let b = nekoterm_store::Bookmark::ssh("web", "web.example.com", "deploy");
        let typed = TypedSecrets {
            remove_hops: Vec::new(),
            password: Some(Zeroizing::new("hunter2".to_string())),
            ..Default::default()
        };
        let r = save_blocking(
            Some(svc.clone()),
            b,
            false,
            None,
            None,
            typed,
            (false, false, false),
            &|_| Err(nekoterm_store::Error::KeychainStillWaiting),
        );
        let Err(e) = r else {
            panic!("the save must report the waiting keychain");
        };
        assert_eq!(
            e.message,
            "The bookmark was saved. Its password was not saved, because the system keychain is still waiting for its unlock dialog."
        );
        assert!(e.saved.is_some());
    }

    #[test]
    fn typed_secrets_that_do_not_belong_to_the_kind_are_not_kept() {
        let mk = || TypedSecrets {
            remove_hops: Vec::new(),
            password: Some(Zeroizing::new("pw".into())),
            passphrase: Some(Zeroizing::new("pp".into())),
            proxy_password: Some(Zeroizing::new("px".into())),
            hops: vec![("h".into(), Zeroizing::new("hp".into()))],
        };
        let mut t = mk();
        t.retain_for(&Kind::Ssh, false);
        assert!(
            t.password.is_some()
                && t.passphrase.is_some()
                && t.proxy_password.is_some()
                && t.hops.len() == 1
        );
        let mut t = mk();
        t.retain_for(&Kind::Telnet, true);
        assert!(t.password.is_some(), "a telnet login password is its own");
        assert!(t.passphrase.is_none() && t.proxy_password.is_none() && t.hops.is_empty());
        let mut t = mk();
        t.retain_for(&Kind::Telnet, false);
        assert!(
            t.password.is_none(),
            "no automatic login: the password field is hidden, nothing is saved"
        );
        for k in [Kind::Rdp, Kind::Vnc] {
            let mut t = mk();
            t.retain_for(&k, false);
            assert!(
                t.password.is_some()
                    && t.passphrase.is_none()
                    && t.proxy_password.is_none()
                    && t.hops.is_empty(),
                "{k:?}"
            );
        }
        for k in [Kind::Serial, Kind::Local] {
            let mut t = mk();
            t.retain_for(&k, true);
            assert!(
                t.password.is_none()
                    && t.passphrase.is_none()
                    && t.proxy_password.is_none()
                    && t.hops.is_empty(),
                "{k:?}"
            );
        }
    }

    #[test]
    fn a_typed_password_does_not_cross_from_ssh_to_telnet_or_back() {
        assert!(!password_survives_switch(&Kind::Ssh, &Kind::Telnet));
        assert!(!password_survives_switch(&Kind::Telnet, &Kind::Ssh));
        assert!(password_survives_switch(&Kind::Ssh, &Kind::Ssh));
    }

    #[test]
    fn a_test_result_is_stale_once_the_form_changes() {
        assert!(!result_is_stale(3, 3, true));
        assert!(result_is_stale(3, 4, true), "edited after the test started");
        assert!(
            !result_is_stale(3, 4, false),
            "nothing shown, nothing stale"
        );
    }

    #[test]
    fn group_options_are_in_tree_order_and_indented() {
        let groups = vec![
            g("c", "child", Some("b"), 0),
            g("b", "Beta", None, 1),
            g("a", "alpha", None, 0),
            g("d", "deep", Some("c"), 0),
        ];
        let o = group_options(&groups);
        let labels: Vec<String> = o
            .iter()
            .map(|(_, l)| l.trim_start_matches('\u{2003}').to_string())
            .collect();
        assert_eq!(
            labels,
            vec!["(top level)", "alpha", "Beta", "child", "deep"]
        );
        assert_eq!(o[0].0, "");
        assert!(o[3].1.starts_with('\u{2003}') && o[4].1.starts_with("\u{2003}\u{2003}"));
    }

    #[test]
    fn group_options_keep_unreachable_groups() {
        let groups = vec![g("x", "cyc-a", Some("y"), 0), g("y", "cyc-b", Some("x"), 0)];
        let o = group_options(&groups);
        assert_eq!(o.len(), 3);
    }

    #[test]
    fn unlock_errors_are_recognised() {
        use nekoterm_store::Error as E;
        assert_eq!(VaultNeed::of(&E::VaultLocked), Some(VaultNeed::Unlock));
        assert_eq!(VaultNeed::of(&E::VaultChanged), Some(VaultNeed::Unlock));
        assert_eq!(VaultNeed::of(&E::WrongPassword), None);
    }

    /// Scrub 3 A3-7: with no vault yet the button says what it does (there is nothing to unlock).
    #[test]
    fn no_vault_yet_says_create_a_master_password_not_unlock() {
        let need = VaultNeed::of(&nekoterm_store::Error::VaultNotInitialised);
        assert_eq!(need, Some(VaultNeed::Create));
        assert_eq!(VaultNeed::Create.button(), "Create master password...");
        assert_eq!(VaultNeed::Unlock.button(), "Unlock...");
        assert!(
            VaultNeed::Create
                .reason()
                .contains("Create a master password")
        );
    }

    /// Scrub 3 A3-7: right after "The bookmark was saved" with only the password waiting for the
    /// vault, closing does not say "unsaved changes" but still asks, naming the password; it never
    /// drops a typed password silently.
    #[test]
    fn closing_with_the_password_waiting_for_the_vault_still_asks_and_names_it() {
        assert_eq!(close_ask(false, true, true), CloseAsk::PasswordNotSaved);
        assert_eq!(close_ask(false, true, false), CloseAsk::Discard);
        assert_eq!(close_ask(true, false, false), CloseAsk::Discard);
        assert_eq!(close_ask(true, true, true), CloseAsk::Discard);
        assert_eq!(close_ask(false, false, false), CloseAsk::No);
        assert_eq!(close_ask(false, false, true), CloseAsk::No);
        let then: crate::app::ConfirmThen = Rc::new(|_w, _cx| {});
        assert!(close_question(CloseAsk::No, then.clone()).is_none());
        let pw = close_question(CloseAsk::PasswordNotSaved, then.clone()).expect("asks");
        assert!(
            pw.message
                .contains("Its password was not saved. Close anyway?")
        );
        let d = close_question(CloseAsk::Discard, then).expect("asks");
        assert_eq!(d.title, "Discard changes?");
        for q in [&pw, &d] {
            assert_eq!(q.cancel_text(), "Keep editing");
            assert!(!q.starts_on_confirm, "starts on Keep editing");
            assert!(q.danger);
        }
    }

    #[test]
    fn touched_fields_follow_rows_across_remove_and_reorder() {
        let mut t = TouchedFields::new(2, 2, 2);
        t.mark("host");
        t.mark("jump.0.host");
        t.mark("fwd.1.bind_port");
        t.mark("env.0.k");

        // Removing jump 0 drops its touched state instead of attributing it to the former jump 1.
        t.remove_jump(0);
        let pos = t.positional_set();
        assert!(pos.contains("host") && t.is_touched("host"));
        assert!(!pos.contains("jump.0.host") && !t.is_touched("jump.0.host"));
        assert!(pos.contains("fwd.1.bind_port") && t.is_touched("fwd.1.bind_port"));
        assert!(pos.contains("env.0.k") && t.is_touched("env.0.k"));

        // Adding a jump and swapping moves touched state with the swapped row.
        t.push_jump();
        t.mark("jump.0.user");
        t.swap_jumps(0, 1);
        let pos = t.positional_set();
        assert!(!pos.contains("jump.0.user") && !t.is_touched("jump.0.user"));
        assert!(pos.contains("jump.1.user") && t.is_touched("jump.1.user"));

        // Removing fwd 0 shifts fwd 1's touched key down to fwd 0.
        t.remove_fwd(0);
        let pos = t.positional_set();
        assert!(pos.contains("fwd.0.bind_port") && t.is_touched("fwd.0.bind_port"));
        assert!(!pos.contains("fwd.1.bind_port") && !t.is_touched("fwd.1.bind_port"));

        // Removing env 0 drops env.0.k rather than leaking onto the shifted row.
        t.remove_env(0);
        let pos = t.positional_set();
        assert!(!pos.contains("env.0.k") && !t.is_touched("env.0.k"));
    }
}

#[cfg(all(test, not(windows)))]
mod gpui_tests {
    use super::*;
    use gpui::{Subscription, TestAppContext, VisualTestContext};

    struct ModalHost {
        editor: Entity<BookmarkEditor>,
        sub: Option<Subscription>,
        events: Vec<AppRequest>,
    }

    impl ModalHost {
        fn new(target: EditTarget, window: &mut Window, cx: &mut Context<Self>) -> Self {
            let editor = cx.new(|cx| BookmarkEditor::new(target, window, cx));
            let sub = cx.subscribe_in(&editor, window, |this, _, req: &AppRequest, _, _| {
                this.events.push(req.clone());
                if matches!(req, AppRequest::CloseDialog) {
                    // Mirror Root::push_modal: closing removes the modal entry and drops its Subscription.
                    this.sub = None;
                }
            });
            Self {
                editor,
                sub: Some(sub),
                events: Vec::new(),
            }
        }
    }

    impl Render for ModalHost {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.editor.clone()
        }
    }

    fn open_editor(
        cx: &mut TestAppContext,
        locked_vault: bool,
    ) -> (Entity<ModalHost>, &mut VisualTestContext) {
        let store = nekoterm_store::Store::open_in_memory().expect("store");
        if locked_vault {
            let v = store
                .vault()
                .with_params(nekoterm_store::crypto::KdfParams::weak_for_tests());
            v.init("correct horse battery").expect("init");
            v.lock();
        }
        let svc = crate::app::Services::new(store);
        cx.update(|app| {
            app.set_global(svc);
        });
        let target = EditTarget::New {
            group_id: None,
            prefill: Some(Box::new(Bookmark::ssh("web", "web.example.com", "deploy"))),
        };
        let (host, cx): (_, &mut VisualTestContext) =
            cx.add_window_view(|window, cx| ModalHost::new(target, window, cx));
        cx.run_until_parked();
        (host, cx)
    }

    #[gpui::test]
    fn save_and_connect_emits_connect_before_close_dialog(cx: &mut TestAppContext) {
        let (host, cx) = open_editor(cx, false);
        let editor = host.read_with(cx, |h, _| h.editor.clone());
        cx.update(|window, app| {
            editor.update(app, |ed, cx| ed.try_save_with(window, cx, true));
        });
        cx.run_until_parked();
        host.read_with(cx, |h, _| {
            assert!(h.sub.is_none(), "CloseDialog should drop the subscription");
            let connect_idx = h
                .events
                .iter()
                .position(|r| matches!(r, AppRequest::Connect { new_tab: true, .. }))
                .expect("Connect must be observed before subscription is dropped");
            let close_idx = h
                .events
                .iter()
                .position(|r| matches!(r, AppRequest::CloseDialog))
                .expect("CloseDialog must be observed");
            assert!(connect_idx < close_idx);
        });
    }

    #[gpui::test]
    fn duplicate_try_save_in_flight_does_not_cancel_save_and_connect(cx: &mut TestAppContext) {
        let (host, cx) = open_editor(cx, false);
        let editor = host.read_with(cx, |h, _| h.editor.clone());
        cx.update(|window, app| {
            editor.update(app, |ed, cx| {
                ed.try_save_with(window, cx, true);
                assert!(ed.saving, "save should be in flight");
                // Simulate a duplicate Enter / Save while Save & Connect is still running.
                ed.try_save(window, cx);
            });
        });
        cx.run_until_parked();
        host.read_with(cx, |h, _| {
            assert!(
                h.events
                    .iter()
                    .any(|r| matches!(r, AppRequest::Connect { new_tab: true, .. })),
                "Connect must still be emitted after duplicate try_save while saving"
            );
        });
    }

    /// Scrub 3 A3-7: Save & Connect with a typed password and no vault yet saves the bookmark and
    /// asks for the master password at once (the connect follows the unlock, see `vault_unlocked`);
    /// the editor stays, it does not close on a half-done save.
    #[gpui::test]
    fn save_and_connect_with_no_vault_asks_to_create_one_at_once(cx: &mut TestAppContext) {
        let (host, cx) = open_editor(cx, false);
        let editor = host.read_with(cx, |h, _| h.editor.clone());
        cx.update(|window, app| {
            editor.update(app, |ed, cx| {
                ed.password.update(cx, |f, cx| f.set_text("secret-pw", cx));
                ed.try_save_with(window, cx, true);
            });
        });
        cx.run_until_parked();
        editor.read_with(cx, |ed, _| {
            assert_eq!(
                ed.save_retry,
                SaveRetry::AfterUnlock {
                    connect: true,
                    need: VaultNeed::Create
                }
            );
        });
        host.read_with(cx, |h, _| {
            assert!(
                h.events
                    .iter()
                    .any(|r| matches!(r, AppRequest::Open(DialogKind::Unlock { .. }))),
                "the master password dialog opens by itself"
            );
            assert!(
                !h.events
                    .iter()
                    .any(|r| matches!(r, AppRequest::Connect { .. } | AppRequest::CloseDialog)),
                "no connect and no close before the password is stored"
            );
        });
    }

    #[gpui::test]
    fn editing_form_after_locked_save_and_connect_clears_retry_state(cx: &mut TestAppContext) {
        let (host, cx) = open_editor(cx, true);
        let editor = host.read_with(cx, |h, _| h.editor.clone());
        cx.update(|window, app| {
            editor.update(app, |ed, cx| {
                ed.password.update(cx, |f, cx| f.set_text("secret-pw", cx));
                ed.try_save_with(window, cx, true);
            });
        });
        cx.run_until_parked();
        editor.update(cx, |ed, cx| {
            assert_eq!(
                ed.save_retry,
                SaveRetry::AfterUnlock {
                    connect: true,
                    need: VaultNeed::Unlock
                }
            );
            ed.fields
                .get("title")
                .expect("title field")
                .update(cx, |f, cx| f.insert_text("-edited", cx));
        });
        cx.run_until_parked();
        editor.read_with(cx, |ed, _| {
            assert_eq!(ed.save_retry, SaveRetry::None);
        });
    }

    #[test]
    fn strip_removed_saved_secrets_drops_target_slots_and_preserves_jump_secrets() {
        let store = nekoterm_store::Store::open_in_memory().unwrap();
        let jump = Bookmark::ssh("jump", "jump.example.com", "jumpu");
        let jump = store.create_bookmark(jump).unwrap();
        let mut target_bm = Bookmark::ssh("web", "web.example.com", "deploy");
        if let nekoterm_store::Session::Ssh(ref mut ssh) = target_bm.session {
            ssh.jump_chain = vec![nekoterm_store::model::JumpHost::Bookmark {
                bookmark_id: jump.id.clone(),
            }];
            ssh.proxy = Some(nekoterm_store::model::Proxy::Socks5 {
                host: "127.0.0.1".into(),
                port: 1080,
                username: Some("px".into()),
            });
        }
        let target_bm = store.create_bookmark(target_bm).unwrap();

        let lookup = |id: &str| (id == jump.id).then(|| jump.clone());
        let plan = plan_from_bookmark(&target_bm, &lookup, &PlanDefaults::default()).unwrap();
        let target_hop = plan.hops.len() - 1;
        assert_eq!(target_hop, 1);

        let token = store.lock_token();
        let mut set = crate::connect::prompter::SecretSet::default();
        set.passwords
            .insert(0, nekoterm_core::ssh::Secret::new("jump-pw"));
        set.passwords
            .insert(1, nekoterm_core::ssh::Secret::new("target-pw"));
        set.passphrases
            .insert(0, nekoterm_core::ssh::Secret::new("jump-pp"));
        set.passphrases
            .insert(1, nekoterm_core::ssh::Secret::new("target-pp"));
        set.proxy_password = Some(nekoterm_core::ssh::Secret::new("proxy-pw"));

        let saved = SavedSecrets::from_lease(store.lease(token.clone(), set));
        let stripped = strip_removed_saved_secrets(
            saved,
            &plan,
            target_hop,
            (true, true, true),
            &store,
            token,
        );
        assert_eq!(
            stripped.password(0).as_ref().map(|s| s.expose()),
            Some("jump-pw")
        );
        assert_eq!(
            stripped.passphrase(0).as_ref().map(|s| s.expose()),
            Some("jump-pp")
        );
        assert!(stripped.password(1).is_none());
        assert!(stripped.passphrase(1).is_none());
        assert!(stripped.proxy_password().is_none());
    }

    #[gpui::test]
    fn load_state_failed_and_loading_block_save_save_connect_test_and_ctrl_enter(
        cx: &mut TestAppContext,
    ) {
        let store = nekoterm_store::Store::open_in_memory().expect("store");
        let svc = crate::app::Services::new(store);
        cx.update(|app| app.set_global(svc));
        // Missing bookmark ID puts BookmarkEditor into LoadState::Failed after load().
        let target = EditTarget::Existing("missing-bookmark-id".into());
        let (host, cx): (_, &mut VisualTestContext) =
            cx.add_window_view(|window, cx| ModalHost::new(target, window, cx));
        cx.run_until_parked();
        let editor = host.read_with(cx, |h, _| h.editor.clone());

        cx.update(|window, app| {
            editor.update(app, |ed, cx| {
                assert!(matches!(ed.load_state, LoadState::Failed(_)));
                ed.try_save(window, cx);
                assert!(!ed.saving);
                ed.try_save_with(window, cx, true);
                assert!(!ed.saving);
                ed.try_save_picked(false, Pick::Mine, window, cx);
                assert!(!ed.saving);
                ed.run_test(window, cx);
                assert!(matches!(ed.test, TestState::Idle));

                // Loading state also blocks all actions.
                ed.load_state = LoadState::Loading;
                ed.try_save(window, cx);
                ed.try_save_with(window, cx, true);
                ed.try_save_picked(false, Pick::Mine, window, cx);
                ed.run_test(window, cx);
                assert!(!ed.saving);
                assert!(matches!(ed.test, TestState::Idle));
                window.focus(&ed.focus);
            });
        });
        cx.simulate_keystrokes("ctrl-enter");
        cx.run_until_parked();
        editor.read_with(cx, |ed, _| {
            assert!(!ed.saving);
        });
        host.read_with(cx, |h, _| {
            assert!(h.events.is_empty());
        });
    }

    #[gpui::test]
    fn save_error_refreshes_secret_status_even_when_password_was_saved_yes(
        cx: &mut TestAppContext,
    ) {
        let store = nekoterm_store::Store::open_in_memory().expect("store");
        store
            .update_settings(|s| {
                s.secret_backend = nekoterm_store::settings::SecretBackendChoice::Vault
            })
            .unwrap();
        let v = store
            .vault()
            .with_params(nekoterm_store::crypto::KdfParams::weak_for_tests());
        v.init("correct horse battery").expect("init");
        let bm = store
            .create_bookmark(Bookmark::ssh("web", "web.example.com", "deploy"))
            .unwrap();
        let svc = crate::app::Services::new(store);
        {
            let ss = svc.secret_store().unwrap();
            let pw_key = SecretKey::password(&bm.id);
            let pp_key = SecretKey::passphrase(&bm.id);
            svc.store()
                .save_secret(
                    &*ss,
                    &pw_key,
                    &nekoterm_store::SecretString::new("pw"),
                    None,
                )
                .unwrap();
            svc.store()
                .save_secret(
                    &*ss,
                    &pp_key,
                    &nekoterm_store::SecretString::new("pp"),
                    None,
                )
                .unwrap();
        }
        cx.update(|app| app.set_global(svc.clone()));

        let (host, cx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
            ModalHost::new(EditTarget::Existing(bm.id.clone()), window, cx)
        });
        cx.run_until_parked();
        let editor = host.read_with(cx, |h, _| h.editor.clone());

        editor.read_with(cx, |ed, _| {
            assert_eq!(ed.status.password, Saved::Yes);
            assert_eq!(ed.status.passphrase, Saved::Yes);
        });

        // Delete the password externally (simulating partial deletion before a non-unlock error),
        // then trigger a non-unlock secret error on save().
        {
            let ss = svc.secret_store().unwrap();
            svc.store()
                .delete_secret(&*ss, &SecretKey::password(&bm.id))
                .unwrap();
        }
        #[derive(Debug)]
        struct FailSetStore;
        impl nekoterm_store::secrets::SecretStore for FailSetStore {
            fn kind(&self) -> nekoterm_store::secrets::BackendKind {
                nekoterm_store::secrets::BackendKind::Vault
            }
            fn state(&self) -> nekoterm_store::Result<nekoterm_store::secrets::BackendState> {
                Ok(nekoterm_store::secrets::BackendState::Ready)
            }
            fn get(
                &self,
                _key: &SecretKey,
            ) -> nekoterm_store::Result<Option<nekoterm_store::SecretString>> {
                Ok(None)
            }
            fn set(
                &self,
                _key: &SecretKey,
                _v: &nekoterm_store::SecretString,
            ) -> nekoterm_store::Result<()> {
                Err(nekoterm_store::Error::Invalid("disk full".into()))
            }
            fn delete(&self, _key: &SecretKey) -> nekoterm_store::Result<bool> {
                Err(nekoterm_store::Error::Invalid("disk full".into()))
            }
        }
        let saved_bm = editor.read_with(cx, |ed, _| ed.build_bookmark());
        let res = save_blocking(
            Some(svc.clone()),
            saved_bm.clone(),
            true,
            None,
            None,
            TypedSecrets {
                remove_hops: Vec::new(),
                password: None,
                passphrase: Some(Zeroizing::new("new-pp".into())),
                proxy_password: None,
                hops: Vec::new(),
            },
            (false, false, false),
            &|_| Ok(std::sync::Arc::new(FailSetStore)),
        );
        assert!(res.is_err());

        cx.update(|window, app| {
            editor.update(app, |ed, cx| {
                ed.apply_save_error(
                    SaveErr {
                        message: "disk full".into(),
                        unlock: None,
                        saved: Some(saved_bm.clone()),
                        conflicts: Vec::new(),
                        rebase: None,
                    },
                    saved_bm,
                    false,
                    window,
                    cx,
                );
            });
        });
        cx.run_until_parked();
        editor.read_with(cx, |ed, _| {
            assert_eq!(
                ed.status.password,
                Saved::No,
                "status.password must be refreshed from Saved::Yes to Saved::No after non-unlock save error"
            );
            assert_eq!(ed.status.passphrase, Saved::Yes);
        });
    }

    #[gpui::test]
    fn header_selects_and_touched_resync_after_save_error_reload_and_rebase(
        cx: &mut TestAppContext,
    ) {
        let store = nekoterm_store::Store::open_in_memory().expect("store");
        let grp = store.create_group("Prod", None).expect("group");
        let prof = store
            .create_profile("Ops", Default::default())
            .expect("profile");
        let themes = nekoterm_store::theme::builtin_themes();
        let theme_id = themes[0].id.clone();
        let bm = store
            .create_bookmark(Bookmark::ssh("web", "web.example.com", "deploy"))
            .expect("bookmark");
        let svc = crate::app::Services::new(store);
        cx.update(|app| {
            app.set_global(svc);
            app.set_global(crate::app::ProfilesGlobal(std::sync::Arc::new(vec![
                prof.clone(),
            ])));
            app.set_global(crate::app::ThemesGlobal(std::sync::Arc::new(themes)));
        });

        let (host, cx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
            ModalHost::new(EditTarget::Existing(bm.id.clone()), window, cx)
        });
        cx.run_until_parked();
        let editor = host.read_with(cx, |h, _| h.editor.clone());

        editor.read_with(cx, |ed, app| {
            assert_eq!(ed.group_select.read(app).selected(), Some(""));
            assert_eq!(ed.profile_select.read(app).selected(), Some(""));
            assert_eq!(ed.theme_select.read(app).selected(), Some(""));
            assert!(ed.touched.jumps.is_empty());
        });

        let mk_hop = |id: &str, host: &str| {
            nekoterm_store::model::JumpHost::Inline(nekoterm_store::model::InlineHost {
                id: id.into(),
                host: host.into(),
                port: 22,
                username: "jump".into(),
                auth_order: Vec::new(),
                key_path: None,
                use_agent: true,
                extra: Default::default(),
            })
        };

        // 1. Reload via apply_save_error updates header selects and realigns touched row vectors.
        let mut merged_saved = bm.clone();
        merged_saved.group_id = Some(grp.id.clone());
        merged_saved.profile_id = Some(prof.id.clone());
        merged_saved.set_override("theme_id", Some(serde_json::Value::from(theme_id.clone())));
        if let Session::Ssh(ref mut ssh) = merged_saved.session {
            ssh.jump_chain = vec![mk_hop("h1", "j1.example"), mk_hop("h2", "j2.example")];
        }
        cx.update(|window, app| {
            editor.update(app, |ed, cx| {
                ed.touched.mark("title");
                ed.apply_save_error(
                    SaveErr {
                        saved: Some(merged_saved.clone()),
                        message: "keychain error".into(),
                        unlock: None,
                        conflicts: Vec::new(),
                        rebase: None,
                    },
                    bm.clone(),
                    false,
                    window,
                    cx,
                );
            });
        });
        cx.run_until_parked();
        editor.update(cx, |ed, cx| {
            assert_eq!(ed.group_select.read(cx).selected(), Some(grp.id.as_str()));
            assert_eq!(
                ed.profile_select.read(cx).selected(),
                Some(prof.id.as_str())
            );
            assert_eq!(ed.theme_select.read(cx).selected(), Some(theme_id.as_str()));
            assert_eq!(ed.touched.jumps.len(), 2);
            assert!(ed.touched.positional_set().is_empty());
            // Realigned row IDs track remove_jump accurately.
            ed.touched.mark("jump.1.host");
            ed.touched.remove_jump(0);
            assert!(ed.touched.is_touched("jump.0.host"));
        });

        // 2. rebase_after_refusal also resyncs header selects and resets touched vectors.
        let mut rebased = bm.clone();
        if let Session::Ssh(ref mut ssh) = rebased.session {
            ssh.host = "moved.example.com".into();
            ssh.jump_chain = vec![mk_hop("h3", "j3.example")];
        }
        cx.update(|window, app| {
            editor.update(app, |ed, cx| {
                ed.rebase_after_refusal(
                    merged_saved.clone(),
                    rebased.clone(),
                    rebased.clone(),
                    "destination moved".into(),
                    window,
                    cx,
                );
            });
        });
        cx.run_until_parked();
        editor.read_with(cx, |ed, app| {
            assert_eq!(ed.group_select.read(app).selected(), Some(""));
            assert_eq!(ed.profile_select.read(app).selected(), Some(""));
            assert_eq!(ed.theme_select.read(app).selected(), Some(""));
            assert_eq!(ed.touched.jumps.len(), 1);
            assert!(ed.touched.positional_set().is_empty());
        });
    }
}
