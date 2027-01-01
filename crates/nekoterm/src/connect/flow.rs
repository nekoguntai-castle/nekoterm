//! The blocking half of "connect from a bookmark": load the bookmark, build the plan,
//! fetch saved secrets (asking for an unlock only when this bookmark really has secrets in
//! a locked vault), and the local-shell launch spec. Run `prepare_ssh` on a background
//! thread.

use super::prompter::load_saved_secrets_except;
use super::{ConnectPlan, PlanDefaults, PlanError, SavedSecrets, plan_from_bookmark};
use crate::app::Services;
use crate::binding_trust::{self, Trust};
use crate::ext_connect::{ExtRef, ExtRefs, External};
use crate::remote_desktop_view::RemoteDesktopPlan;
use nekoterm_core::SpawnSpec;
use nekoterm_store::model::{LocalSession, Session};
use nekoterm_store::secrets::{BackendKind, BackendState};
use nekoterm_store::settings::AppSettings;
use nekoterm_store::util::has_control_chars;
use nekoterm_store::{Bookmark, Error as StoreError, SecretKey, SecretRead};
use std::ffi::OsString;
use std::sync::Arc;
use zeroize::Zeroizing;

/// Result of preparing a bookmark for connecting.
pub enum Prepared {
    Ssh {
        bookmark: Box<Bookmark>,
        plan: Box<ConnectPlan>,
        saved: SavedSecrets,
        notes: Vec<String>,
        /// The pointer to a password left in the other store (see `left_behind_note`), kept apart
        /// from `notes` because it is claimed (shown once per session) where it is displayed, not
        /// here: a connect that is prepared twice (an unlock in between) shows it once.
        left_behind: LeftBehind,
        /// True when secret reading failed or rejected an unbound/unrecorded secret, so this
        /// connection must not pool or borrow pooled transports.
        degraded_secrets: bool,
        /// What was fingerprinted (and, for a confirmation, shown) for this very connection.
        trust: Box<Trust>,
        /// References to external password managers (nothing is looked up here).
        external: Box<External>,
    },
    Local {
        bookmark: Box<Bookmark>,
        trust: Box<Trust>,
    },
    /// A telnet or serial bookmark (`streams::plan`).
    Stream(Box<crate::streams::StreamPlan>),
    /// An RDP or VNC remote desktop bookmark.
    RemoteDesktop(Box<RemoteDesktopPlan>),
    /// The vault holds secrets for this bookmark but is locked.
    NeedsUnlock {
        bookmark_title: String,
    },
    /// The bookmark ID was not found in the store (deleted before connect ran).
    BookmarkNotFound(String),
    Failed(String),
}

impl Prepared {
    /// What was fingerprinted for this connection (`None` when nothing was prepared).
    pub fn trust(&self) -> Option<&Trust> {
        match self {
            Prepared::Ssh { trust, .. } | Prepared::Local { trust, .. } => Some(trust),
            Prepared::Stream(plan) => plan.trust.as_deref(),
            Prepared::RemoteDesktop(plan) => plan.trust.as_deref(),
            Prepared::NeedsUnlock { .. } | Prepared::BookmarkNotFound(_) | Prepared::Failed(_) => {
                None
            }
        }
    }
}

impl Prepared {
    /// The external references the user has to allow before this connects.
    pub fn approval(&self) -> &[ExtRef] {
        match self {
            Prepared::Ssh { external, .. } => &external.approval,
            Prepared::Stream(plan) => &plan.external.approval,
            Prepared::RemoteDesktop(plan) => &plan.external.approval,
            _ => &[],
        }
    }
}

/// Put the references of a connection on what was prepared. A locked vault needs an unlock for
/// them only when a manager's token is in it.
fn attach_external(
    services: &Services,
    refs: ExtRefs,
    title: &str,
    prepared: Prepared,
) -> Prepared {
    if refs.is_empty() {
        return prepared;
    }
    let token_locked = refs.needs_token_from_vault(services)
        && services.secret_store().is_ok_and(|s| {
            s.kind() == BackendKind::Vault && matches!(s.state(), Ok(BackendState::Locked))
        });
    let waiting = || Prepared::NeedsUnlock {
        bookmark_title: title.to_string(),
    };
    let found = External {
        approval: refs.unapproved(services),
        refs: Arc::new(refs),
        unattended: false,
    };
    match prepared {
        Prepared::Ssh { .. } | Prepared::Stream(_) | Prepared::RemoteDesktop(_) if token_locked => {
            waiting()
        }
        mut p => {
            match &mut p {
                Prepared::Ssh { external, .. } => **external = found,
                Prepared::Stream(plan) => plan.external = found,
                Prepared::RemoteDesktop(plan) => plan.external = found,
                _ => {}
            }
            p
        }
    }
}

/// Pure part of the secret check: do any of `owners` have a stored secret?
pub fn has_stored_secret(keys: &[nekoterm_store::SecretKey], owners: &[&str]) -> bool {
    keys.iter().any(|k| owners.contains(&k.owner.as_str()))
}

/// The keychain works again (a successful "Try again" or read): the lasting status goes, and the
/// next failure is news again.
pub fn reset_keychain_note() {
    crate::lasting_status::keychain_ok();
}

/// The note for a connection whose saved passwords could not be used. A keychain that does not
/// answer (or whose wait was cancelled) is the same story for every connection of the session: it
/// becomes the lasting status every password prompt shows (`lasting_status`), and the note
/// itself is made once. Any other error is specific to this connection and always shown.
fn keychain_note(what: &str, services: &Services, e: &StoreError) -> Option<String> {
    let text = crate::app::keychain_brief(e)
        .map(str::to_string)
        .unwrap_or_else(|| crate::app::describe_store_error_for(services, e));
    // A probe started for the keychain can answer after the person chose the vault: not news.
    let vault = services
        .store()
        .settings()
        .map(|s| crate::lasting_status::vault_in_use(s.secret_backend, s.secret_backend_resolved))
        .unwrap_or(false);
    crate::lasting_status::with_global(|k| note_for(k, what, &text, e, vault))
}

/// The decision of [`keychain_note`] on a given status (pure, so it is tested without the global).
fn note_for(
    status: &mut crate::lasting_status::KeychainStatus,
    what: &str,
    text: &str,
    e: &StoreError,
    vault_chosen: bool,
) -> Option<String> {
    if matches!(
        e,
        StoreError::KeychainNotAnswering
            | StoreError::KeychainCancelled
            | StoreError::KeychainStillWaiting
            | StoreError::KeychainNotRunning
    ) && !status.note(text, vault_chosen)
    {
        return None;
    }
    Some(format!("{what}: {text}"))
}

/// `defaults` are read from ssh_config **once** by the caller (on this worker thread: see
/// `PlanDefaults::from_ssh_config_with_settings`). From the plan on, every destination is the one the plan
/// resolved: saved secrets are checked against `HopRef::dest` (not a second lookup), and the
/// save offer after login carries `ConnectPlan::target_destination`, so a config edit while
/// this runs cannot make a secret be used or saved for a host the connection does not go to.
///
/// The bookmark and every bookmark it reaches through jump hosts are read once
/// ([`binding_trust::resolve`]); the connection is planned from that same snapshot and the
/// `Trust` it carries is its fingerprint. With `expect` (the fingerprint the user confirmed), a
/// bookmark or hop that no longer matches is refused: what was confirmed is what runs.
pub fn prepare(
    services: &Services,
    bookmark_id: &str,
    defaults: &PlanDefaults,
    expect: Option<&str>,
) -> Prepared {
    let store = services.store();
    // Invariant 1 (nekoterm_store::lease): the lock generation is taken before anything is decrypted.
    let token = store.lock_token();
    let bookmark = match store.get_bookmark(bookmark_id) {
        Ok(b) => b,
        Err(e @ StoreError::NotFound { .. }) => {
            return Prepared::BookmarkNotFound(crate::app::describe_store_error(&e));
        }
        Err(e) => return Prepared::Failed(crate::app::describe_store_error(&e)),
    };
    let resolved = binding_trust::resolve(&bookmark, &|id| store.get_bookmark(id).ok());
    let trust = Box::new(Trust::of_with(
        services.trust_key(),
        &resolved,
        defaults.config.as_deref(),
    ));
    if let Some(want) = expect
        && want != trust.fingerprint
    {
        return Prepared::Failed(format!(
            "\"{}\" (or a jump host it uses) changed after you confirmed it, so it was not started. Use the shortcut again to review it.",
            crate::ui::display::title_text(&bookmark.title, "this bookmark")
        ));
    }
    match &bookmark.session {
        Session::Local(l) => {
            if l.start_directory.as_deref().is_some_and(has_control_chars)
                || l.startup_input.as_deref().is_some_and(has_control_chars)
            {
                return Prepared::Failed(format!(
                    "\"{}\": the start directory and startup input must be one line of plain text (no control characters).",
                    bookmark.title
                ));
            }
            return Prepared::Local {
                bookmark: Box::new(bookmark),
                trust,
            };
        }
        Session::Ssh(_) => {}
        Session::Telnet(_) | Session::Serial(_) => {
            let refs = ExtRefs::of_single(&bookmark);
            let title = bookmark.title.clone();
            let prepared = match crate::streams::plan::prepare(services, bookmark, token) {
                Prepared::Stream(mut plan) => {
                    plan.trust = Some(trust);
                    Prepared::Stream(plan)
                }
                other => other,
            };
            return attach_external(services, refs, &title, prepared);
        }
        Session::Rdp(_) | Session::Vnc(_) => {
            let refs = ExtRefs::of_single(&bookmark);
            let title = bookmark.title.clone();
            let prepared = prepare_remote_desktop(services, bookmark, token, trust);
            return attach_external(services, refs, &title, prepared);
        }
        other => {
            return Prepared::Failed(format!(
                "{} sessions are not supported by this version; this bookmark is shown for reference only.",
                other.kind_str()
            ));
        }
    }
    let lookup = |id: &str| resolved.lookup(id);
    let plan = match plan_from_bookmark(&bookmark, &lookup, defaults) {
        Ok(p) => p,
        Err(e @ PlanError::DanglingJump { .. }) => {
            return Prepared::Failed(format!(
                "{e}. Edit the bookmark and pick another jump host."
            ));
        }
        Err(e) => return Prepared::Failed(e.to_string()),
    };
    let refs = ExtRefs::of_ssh(&bookmark, &lookup, &plan);
    let title = bookmark.title.clone();
    let prepared = prepare_ssh_secrets(services, bookmark, plan, token, trust, &refs);
    attach_external(services, refs, &title, prepared)
}

/// The saved secrets of a planned SSH connection.
fn prepare_ssh_secrets(
    services: &Services,
    bookmark: Bookmark,
    plan: ConnectPlan,
    token: nekoterm_store::lease::LockToken,
    trust: Box<Trust>,
    refs: &ExtRefs,
) -> Prepared {
    let store = services.store();
    let mut notes = Vec::new();
    let mut left_behind = LeftBehind::default();
    let secrets = match services.secret_store() {
        Ok(s) => s,
        Err(e) => {
            notes.extend(keychain_note(
                "Saved passwords are unavailable",
                services,
                &e,
            ));
            return Prepared::Ssh {
                bookmark: Box::new(bookmark),
                plan: Box::new(plan),
                saved: SavedSecrets::default(),
                notes,
                left_behind,
                degraded_secrets: true,
                trust,
                external: Default::default(),
            };
        }
    };
    // A password saved while the keychain was in use stays there after a switch to the vault:
    // say so, instead of only asking for it. Names and records only, never the keychain.
    left_behind.kind = Some(secrets.kind());
    if secrets.kind() == BackendKind::Vault && !bookmark.id.is_empty() {
        // The password, the key passphrase, the proxy password and each jump host's secrets:
        // the note names what is missing, not only the main password.
        let found: Vec<(String, nekoterm_store::secrets::SecretLocation)> =
            left_behind_candidates(&bookmark, &plan.hops)
                .into_iter()
                .filter(|(_, key)| !refs.blocks(&key.owner, &key.slot))
                .filter_map(|(label, key)| {
                    store
                        .secret_location(&key, &*secrets, None)
                        .ok()
                        .map(|loc| (label, loc))
                })
                .collect();
        left_behind.note = left_behind_note(
            &bookmark.title,
            &found,
            nekoterm_core::platform::keychain_names(),
        );
    }
    // With the vault backend, look at the key *names* first: an unlock is only needed when
    // this connection actually has something stored.
    let mut state_err = false;
    if secrets.kind() == BackendKind::Vault {
        let owners: Vec<&str> = plan
            .hops
            .iter()
            .map(|h| h.owner.as_str())
            .chain(std::iter::once(bookmark.id.as_str()))
            .collect();
        match store.vault().list_keys() {
            Ok(mut keys) => {
                keys.retain(|k| !refs.blocks(&k.owner, &k.slot));
                if !has_stored_secret(&keys, &owners) {
                    return Prepared::Ssh {
                        bookmark: Box::new(bookmark),
                        plan: Box::new(plan),
                        saved: SavedSecrets::default(),
                        notes,
                        left_behind,
                        degraded_secrets: false,
                        trust,
                        external: Default::default(),
                    };
                }
            }
            Err(e) => {
                state_err = true;
                notes.push(crate::app::describe_store_error(&e));
            }
        }
        match secrets.state() {
            Ok(BackendState::Ready) => {}
            Ok(BackendState::Locked) => {
                return Prepared::NeedsUnlock {
                    bookmark_title: bookmark.title.clone(),
                };
            }
            Ok(BackendState::NotInitialised) => {
                return Prepared::Ssh {
                    bookmark: Box::new(bookmark),
                    plan: Box::new(plan),
                    saved: SavedSecrets::default(),
                    notes,
                    left_behind,
                    degraded_secrets: state_err,
                    trust,
                    external: Default::default(),
                };
            }
            Err(e) => {
                state_err = true;
                notes.push(crate::app::describe_store_error(&e));
            }
        }
    }
    let skip = |owner: &str, slot: &str| refs.blocks(owner, slot);
    match load_saved_secrets_except(store, secrets.as_ref(), token, &bookmark, &plan, &skip) {
        // The vault was locked while this ran: what was decrypted is already wiped. Ask again.
        Ok(l) if l.saved.is_stale() => Prepared::NeedsUnlock {
            bookmark_title: bookmark.title.clone(),
        },
        Ok(l) => {
            // The keychain answered: a later failure is news again (the once-per-session note).
            if secrets.kind() == BackendKind::Keychain {
                reset_keychain_note();
            }
            let degraded_secrets = state_err || !l.unbound.is_empty();
            notes.extend(l.unbound);
            Prepared::Ssh {
                bookmark: Box::new(bookmark),
                plan: Box::new(plan),
                saved: l.saved,
                notes,
                left_behind,
                degraded_secrets,
                trust,
                external: Default::default(),
            }
        }
        Err(StoreError::VaultLocked | StoreError::VaultChanged) => Prepared::NeedsUnlock {
            bookmark_title: bookmark.title.clone(),
        },
        Err(e) => {
            if matches!(e, StoreError::BackendChanged) {
                services.forget_secret_store();
            }
            notes.extend(keychain_note(
                "Saved passwords could not be read",
                services,
                &e,
            ));
            Prepared::Ssh {
                bookmark: Box::new(bookmark),
                plan: Box::new(plan),
                saved: SavedSecrets::default(),
                notes,
                left_behind,
                degraded_secrets: true,
                trust,
                external: Default::default(),
            }
        }
    }
}

/// Prepare an RDP or VNC bookmark for connecting, loading its destination-bound password into a
/// lease if stored.
fn prepare_remote_desktop(
    services: &Services,
    bookmark: Bookmark,
    token: nekoterm_store::lease::LockToken,
    trust: Box<Trust>,
) -> Prepared {
    let title = bookmark.title.clone();
    let label = if title.is_empty() {
        "remote desktop".to_string()
    } else {
        title.clone()
    };
    let id = bookmark.id.clone();
    let mut plan = match &bookmark.session {
        Session::Rdp(r) => {
            if let Some(why) = r.problem() {
                return Prepared::Failed(format!("\"{title}\": {why}."));
            }
            RemoteDesktopPlan::from_rdp(label.clone(), Some(id.clone()), r, None)
        }
        Session::Vnc(v) => {
            if let Some(why) = v.problem() {
                return Prepared::Failed(format!("\"{title}\": {why}."));
            }
            RemoteDesktopPlan::from_vnc(label.clone(), Some(id.clone()), v, None)
        }
        _ => return Prepared::Failed("This bookmark is not an RDP or VNC session.".into()),
    };
    plan.trust = Some(trust);
    plan.terminal = crate::appearance::Layers::of(&bookmark);
    if bookmark
        .external_refs
        .contains_key(nekoterm_store::secrets::slots::PASSWORD)
    {
        return Prepared::RemoteDesktop(Box::new(plan));
    }

    let store = services.store();
    let secrets = match services.secret_store() {
        Ok(s) => s,
        Err(e) => {
            plan.notices.extend(keychain_note(
                "Saved passwords are unavailable",
                services,
                &e,
            ));
            return Prepared::RemoteDesktop(Box::new(plan));
        }
    };
    if secrets.kind() == BackendKind::Vault {
        match store.vault().list_keys() {
            Ok(keys) => {
                if !keys
                    .iter()
                    .any(|k| k.owner == id && k.slot == nekoterm_store::secrets::slots::PASSWORD)
                {
                    return Prepared::RemoteDesktop(Box::new(plan));
                }
            }
            Err(e) => {
                plan.notices.push(crate::app::describe_store_error(&e));
            }
        }
        match secrets.state() {
            Ok(BackendState::Ready) => {}
            Ok(BackendState::Locked) => {
                return Prepared::NeedsUnlock {
                    bookmark_title: title,
                };
            }
            Ok(BackendState::NotInitialised) => return Prepared::RemoteDesktop(Box::new(plan)),
            Err(e) => plan.notices.push(crate::app::describe_store_error(&e)),
        }
    }
    match store.read_secret(secrets.as_ref(), &SecretKey::password(&id), Some(&bookmark)) {
        Ok(SecretRead::Value(v)) if !v.is_empty() => {
            if secrets.kind() == BackendKind::Keychain {
                reset_keychain_note();
            }
            plan.password = Some(store.lease(token, Zeroizing::new(v.expose().to_string())));
            if plan.is_stale() {
                return Prepared::NeedsUnlock {
                    bookmark_title: title,
                };
            }
        }
        Ok(SecretRead::Unbound) => plan.notices.push(format!(
            "The saved password for {label} was not used: it was saved for a different address or user name. Enter it again."
        )),
        Ok(_) => {}
        Err(StoreError::VaultLocked | StoreError::VaultChanged) => {
            return Prepared::NeedsUnlock {
                bookmark_title: title,
            };
        }
        Err(e) => {
            if matches!(e, StoreError::BackendChanged) {
                services.forget_secret_store();
            }
            plan.notices.extend(keychain_note(
                "Saved passwords could not be read",
                services,
                &e,
            ));
        }
    }
    Prepared::RemoteDesktop(Box::new(plan))
}

/// `SpawnSpec` for a local bookmark (or the plain "new tab" when `l` is `None`), honouring
/// the bookmark's shell/arguments/directory/environment and, below them, the app-wide
/// default shell and arguments. Portable: paths are only passed through, never joined by hand.
pub fn local_spawn_spec(
    l: Option<&LocalSession>,
    settings: &AppSettings,
    cols: u16,
    rows: u16,
) -> SpawnSpec {
    let mut spec = SpawnSpec::default_shell(cols, rows);
    let shell = l
        .and_then(|l| l.shell.clone())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            settings
                .default_shell
                .clone()
                .filter(|s| !s.trim().is_empty())
        });
    if let Some(s) = shell {
        spec.exec = s;
    }
    let args = match l {
        Some(l) if l.shell.as_deref().is_some_and(|s| !s.trim().is_empty()) => l.args.clone(),
        Some(l) if !l.args.is_empty() => l.args.clone(),
        _ => settings.default_shell_args.clone(),
    };
    spec.args = args;
    if let Some(dir) = l
        .and_then(|l| l.start_directory.clone())
        .filter(|d| !d.trim().is_empty())
    {
        spec.cwd = Some(std::path::PathBuf::from(dir));
    }
    if let Some(l) = l {
        for (k, v) in &l.env {
            spec.env.retain(|(ek, _)| ek != &OsString::from(k));
            spec.env.push((k.into(), v.into()));
        }
    }
    spec
}

/// The text typed into a local shell after it starts (the bookmark's startup input). Input with
/// control characters is never typed (`prepare` refuses such a bookmark; this is the second guard).
pub fn local_post_input(l: &LocalSession) -> Option<String> {
    l.startup_input
        .as_ref()
        .filter(|c| !has_control_chars(c))
        .map(|c| c.trim())
        .filter(|c| !c.is_empty())
        .map(|c| format!("{c}\r"))
}

/// Claims (bookmark and the storage in use) whose left-behind note was already shown in this app
/// session: the note is a one-time pointer, not something every connect and reconnect repeats.
/// Cleared when the storage changes (`reset_left_behind`).
static LEFT_BEHIND_SHOWN: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> =
    std::sync::LazyLock::new(Default::default);

fn shown_notes() -> std::sync::MutexGuard<'static, std::collections::HashSet<String>> {
    LEFT_BEHIND_SHOWN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The claim key of bookmark `id` under storage `kind`.
fn claim_key(id: &str, kind: BackendKind) -> String {
    let k = match kind {
        BackendKind::Keychain => "keychain",
        BackendKind::Vault => "vault",
    };
    format!("{id}|{k}")
}

/// Forget every shown note: where passwords are kept changed, so what was left behind is news again.
pub(crate) fn reset_left_behind() {
    shown_notes().clear();
}

/// What `prepare` found about secrets left in the other storage: the storage in use when it
/// looked (`None`: it never got that far) and the note, if there is one.
#[derive(Default)]
pub struct LeftBehind {
    pub kind: Option<BackendKind>,
    pub note: Option<String>,
}

/// The note to show now for bookmark `id`, from what `prepare` found (`Prepared::Ssh::left_behind`):
/// call it where the note is displayed, once per connect.
pub(crate) fn claim_left_behind(id: &str, found: LeftBehind) -> Option<String> {
    let kind = found.kind?;
    if note_claim(
        &mut shown_notes(),
        &claim_key(id, kind),
        found.note.is_some(),
    ) {
        found.note
    } else {
        None
    }
}

/// Whether to show the note for bookmark `id` now: when there is one and it was not shown yet
/// (recorded here). A bookmark with nothing to point at is forgotten, so a later switch shows
/// the note again.
fn note_claim(shown: &mut std::collections::HashSet<String>, key: &str, has_note: bool) -> bool {
    if has_note {
        shown.insert(key.to_string())
    } else {
        shown.remove(key);
        false
    }
}

/// The secrets a connect of `b` looks for in the other storage, with the words that name each
/// one in the note: every hop of the plan (the target last; an inline jump host's secrets live
/// under `hop.<id>.*` of its bookmark, a bookmark jump host's under its own id, one from
/// ssh_config has none), then the target's proxy password.
pub(crate) fn left_behind_candidates(
    b: &Bookmark,
    hops: &[super::mapping::HopRef],
) -> Vec<(String, SecretKey)> {
    use nekoterm_store::secrets::slots;
    let mut v = Vec::new();
    for hop in hops {
        if hop.owner.is_empty() {
            continue;
        }
        let is_target = hop.owner == b.id && hop.inline_id.is_none() && hop.bookmark_id.is_none();
        let (pw, pp) = match &hop.inline_id {
            Some(id) => (
                SecretKey::new(&hop.owner, slots::hop_password(id)),
                SecretKey::new(&hop.owner, slots::hop_passphrase(id)),
            ),
            None => (
                SecretKey::password(&hop.owner),
                SecretKey::passphrase(&hop.owner),
            ),
        };
        let (pw_label, pp_label) = if is_target {
            ("password".to_string(), "key passphrase".to_string())
        } else {
            (
                format!("password for jump host {}", hop.label),
                format!("key passphrase for jump host {}", hop.label),
            )
        };
        v.push((pw_label, pw));
        v.push((pp_label, pp));
    }
    if let Session::Ssh(s) = &b.session
        && s.proxy.as_ref().is_some_and(|p| p.endpoint().is_some())
    {
        v.push((
            "proxy password".to_string(),
            SecretKey::proxy_password(&b.id),
        ));
    }
    v
}

/// The note at connect when saved secrets of the bookmark are not in the storage in use but a
/// record says they were saved elsewhere (`None` when there is nothing to point at). `found` is
/// each secret's words (`left_behind_candidates`) and where it is.
pub(crate) fn left_behind_note(
    title: &str,
    found: &[(String, nekoterm_store::secrets::SecretLocation)],
    n: nekoterm_core::platform::KeychainNames,
) -> Option<String> {
    use crate::settings_ui::secrets_where::store_name;
    use nekoterm_store::secrets::SecretLocation as L;
    let mut labels: Vec<&str> = Vec::new();
    let mut other = None;
    for (label, loc) in found {
        if let L::OtherStore(k) | L::OtherNotChecked(k) = loc {
            labels.push(label);
            other.get_or_insert(*k);
        }
    }
    let k = other?;
    let (vault, from) = (store_name(BackendKind::Vault, n), store_name(k, n));
    Some(if let [one] = labels.as_slice() {
        format!(
            "No saved {one} for {title} in {vault}; one may still be in {from}, from before the storage was switched. Look and move it in Settings > Security."
        )
    } else {
        format!(
            "No saved secrets for {title} in {vault}: {}. They may still be in {from}, from before the storage was switched. Look and move them in Settings > Security.",
            labels.join("; ")
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_store::model::SshSession;
    use nekoterm_store::{SecretKey, SecretString, Store};

    fn services_with_vault() -> (Services, Store) {
        let store = Store::open_in_memory().expect("store");
        store
            .update_settings(|s| {
                s.secret_backend = nekoterm_store::settings::SecretBackendChoice::Vault
            })
            .expect("settings");
        (Services::new(store.clone()), store)
    }

    #[test]
    fn connect_names_a_password_left_in_the_other_store() {
        use nekoterm_store::secrets::SecretLocation as L;
        let n = nekoterm_core::platform::keychain_names();
        let one = [(
            "password".to_string(),
            L::OtherNotChecked(BackendKind::Keychain),
        )];
        let t = left_behind_note("web", &one, n).expect("a note");
        assert!(
            t.contains("No saved password for web in the encrypted vault"),
            "{t}"
        );
        assert!(
            t.contains(n.store) && t.contains("Settings > Security"),
            "{t}"
        );
        let nothing = [
            ("password".to_string(), L::Nowhere),
            ("proxy password".to_string(), L::Current),
        ];
        assert_eq!(left_behind_note("web", &nothing, n), None);
        assert_eq!(left_behind_note("web", &[], n), None);
    }

    #[test]
    fn the_left_behind_note_names_every_kind_of_secret_left_in_the_other_store() {
        use nekoterm_store::secrets::SecretLocation as L;
        let n = nekoterm_core::platform::keychain_names();
        let other = L::OtherNotChecked(BackendKind::Keychain);
        let found = [
            ("password".to_string(), L::Current),
            ("password for jump host gate".to_string(), other),
            ("proxy password".to_string(), other),
        ];
        let t = left_behind_note("web", &found, n).expect("a note");
        assert!(
            t.contains(": password for jump host gate; proxy password."),
            "{t}"
        );
        assert!(
            !t.contains("No saved password for web"),
            "the main password is not missing: {t}"
        );
    }

    #[test]
    fn the_secrets_a_connect_looks_for_cover_hops_passphrase_and_proxy() {
        use nekoterm_store::model::{InlineHost, JumpHost, Proxy};
        let mut b = Bookmark::ssh("web", "web.example", "me");
        b.id = "bk".into();
        let Session::Ssh(s) = &mut b.session else {
            panic!("ssh")
        };
        s.proxy = Some(Proxy::Socks5 {
            host: "proxy.example".into(),
            port: 1080,
            username: None,
        });
        s.jump_chain.push(JumpHost::Inline(InlineHost {
            id: "h1".into(),
            host: "gate.example".into(),
            port: 22,
            username: "me".into(),
            auth_order: vec![],
            key_path: None,
            use_agent: false,
            extra: Default::default(),
        }));
        use crate::connect::mapping::HopRef;
        let hop = |owner: &str, inline: Option<&str>, bm: Option<&str>, label: &str| HopRef {
            index: 0,
            owner: owner.into(),
            inline_id: inline.map(str::to_string),
            bookmark_id: bm.map(str::to_string),
            label: label.into(),
            dest: None,
        };
        let hops = [
            hop("bk", Some("h1"), None, "me@gate.example"),
            hop("jb", None, Some("jb"), "Bastion"),
            hop("", None, None, "from-ssh-config"),
            hop("bk", None, None, "web"),
        ];
        let c = left_behind_candidates(&b, &hops);
        let labels: Vec<&str> = c.iter().map(|(l, _)| l.as_str()).collect();
        assert_eq!(
            labels,
            [
                "password for jump host me@gate.example",
                "key passphrase for jump host me@gate.example",
                "password for jump host Bastion",
                "key passphrase for jump host Bastion",
                "password",
                "key passphrase",
                "proxy password",
            ]
        );
        assert_eq!(c[0].1, SecretKey::new("bk", "hop.h1.password"));
        assert_eq!(
            c[2].1,
            SecretKey::password("jb"),
            "a bookmark jump host's password is under its own id"
        );
        assert_eq!(c[6].1, SecretKey::proxy_password("bk"));
    }

    #[test]
    fn the_left_behind_note_is_shown_once_per_bookmark_and_storage_per_session() {
        let mut shown = std::collections::HashSet::new();
        let v = claim_key("a", BackendKind::Vault);
        assert!(note_claim(&mut shown, &v, true), "first connect");
        assert!(!note_claim(&mut shown, &v, true), "reconnect");
        assert!(!note_claim(&mut shown, &v, true), "next connect");
        assert!(
            note_claim(&mut shown, &claim_key("b", BackendKind::Vault), true),
            "another bookmark"
        );
        // Another storage in use is another claim.
        assert!(
            note_claim(&mut shown, &claim_key("a", BackendKind::Keychain), true),
            "the same bookmark, the other storage"
        );
        // Nothing to point at (moved, or a password saved again): forgotten, so a later switch
        // that leaves one behind again is shown again.
        assert!(!note_claim(&mut shown, &v, false));
        assert!(note_claim(&mut shown, &v, true));
    }

    #[test]
    fn a_storage_switch_makes_the_left_behind_note_news_again() {
        // The process-wide set, with an id no other test uses.
        let found = || LeftBehind {
            kind: Some(BackendKind::Vault),
            note: Some("n".into()),
        };
        let id = "storage-switch-test-bookmark";
        assert!(claim_left_behind(id, found()).is_some(), "first connect");
        assert!(claim_left_behind(id, found()).is_none(), "reconnect");
        reset_left_behind();
        assert!(
            claim_left_behind(id, found()).is_some(),
            "after a storage switch"
        );
        // A prepare that never got to the storage claims nothing.
        assert!(claim_left_behind(id, LeftBehind::default()).is_none());
    }

    #[test]
    fn the_keychain_note_is_shown_once_per_session_but_other_errors_always() {
        // A local status, not the process-wide one: other tests read that one.
        use crate::lasting_status::KeychainStatus;
        let mut st = KeychainStatus::default();
        let did_not_answer = "The system keychain did not answer.";
        let first = note_for(
            &mut st,
            "Saved passwords are unavailable",
            did_not_answer,
            &StoreError::KeychainNotAnswering,
            false,
        );
        assert!(first.is_some_and(|n| n.contains("did not answer")));
        for _ in 0..3 {
            assert!(
                note_for(
                    &mut st,
                    "x",
                    did_not_answer,
                    &StoreError::KeychainNotAnswering,
                    false
                )
                .is_none(),
                "not again on every connection"
            );
            assert!(
                note_for(
                    &mut st,
                    "x",
                    "cancelled",
                    &StoreError::KeychainCancelled,
                    false
                )
                .is_none()
            );
        }
        // The toast is made once, but the reason stays for every later tab's password prompt.
        let line = crate::lasting_status::keychain_prompt_line(st.reason());
        assert!(
            line.is_some_and(|l| l.starts_with("Saved passwords are not being used: ")
                && l.contains("cancelled")),
            "the lasting status stays after the one-time note"
        );
        assert!(
            note_for(
                &mut st,
                "x",
                "boom",
                &StoreError::Keychain("boom".into()),
                false
            )
            .is_some(),
            "an error specific to this connection is always shown"
        );
        // A successful "Try again" makes the next failure news again.
        st.clear();
        assert_eq!(st.reason(), None, "cleared when it answers");
        assert!(
            note_for(
                &mut st,
                "x",
                did_not_answer,
                &StoreError::KeychainNotAnswering,
                false
            )
            .is_some()
        );
        assert!(
            note_for(
                &mut st,
                "x",
                did_not_answer,
                &StoreError::KeychainNotAnswering,
                false
            )
            .is_none()
        );
    }

    #[test]
    fn a_keychain_error_after_choosing_the_vault_records_nothing() {
        use crate::lasting_status::KeychainStatus;
        let mut st = KeychainStatus::default();
        assert!(
            note_for(
                &mut st,
                "x",
                "late",
                &StoreError::KeychainNotAnswering,
                true
            )
            .is_none()
        );
        assert_eq!(
            st.reason(),
            None,
            "the line would never go away in Vault mode"
        );
    }

    fn weak_vault(store: &Store) -> nekoterm_store::Vault {
        store
            .vault()
            .with_params(nekoterm_store::crypto::KdfParams::weak_for_tests())
    }

    #[test]
    fn stored_secret_check_matches_owners_only() {
        let keys = vec![
            SecretKey::password("a"),
            SecretKey::new("b", "hop.x.password"),
        ];
        assert!(has_stored_secret(&keys, &["a"]));
        assert!(has_stored_secret(&keys, &["zz", "b"]));
        assert!(!has_stored_secret(&keys, &["c"]));
        assert!(!has_stored_secret(&[], &["a"]));
    }

    #[test]
    fn a_bookmark_without_secrets_never_needs_an_unlock() {
        let (svc, store) = services_with_vault();
        weak_vault(&store)
            .init("correct horse battery")
            .expect("init");
        weak_vault(&store).lock();
        let b = store
            .create_bookmark(Bookmark::ssh("web", "web.example.com", "deploy"))
            .expect("create");
        match prepare(&svc, &b.id, &PlanDefaults::default(), None) {
            Prepared::Ssh {
                saved,
                plan,
                degraded_secrets,
                ..
            } => {
                assert!(saved.is_empty());
                assert!(!degraded_secrets);
                assert_eq!(plan.options.target.host, "web.example.com");
            }
            _ => panic!("expected an SSH plan without an unlock"),
        }
    }

    #[test]
    fn a_locked_vault_with_a_saved_password_asks_for_the_unlock_then_supplies_it() {
        let (svc, store) = services_with_vault();
        let v = weak_vault(&store);
        v.init("correct horse battery").expect("init");
        let b = store
            .create_bookmark(Bookmark::ssh("web", "web.example.com", "deploy"))
            .expect("create");
        store
            .save_secret(
                &v,
                &SecretKey::password(&b.id),
                &SecretString::new("s3cret"),
                None,
            )
            .expect("set");
        v.lock();
        assert!(matches!(
            prepare(&svc, &b.id, &PlanDefaults::default(), None),
            Prepared::NeedsUnlock { .. }
        ));
        v.unlock("correct horse battery").expect("unlock");
        match prepare(&svc, &b.id, &PlanDefaults::default(), None) {
            Prepared::Ssh { saved, plan, .. } => {
                assert_eq!(
                    saved
                        .password(plan.hops.len() - 1)
                        .map(|s| s.expose().to_string())
                        .as_deref(),
                    Some("s3cret")
                );
            }
            _ => panic!("expected the saved password after unlocking"),
        }
    }

    #[test]
    fn a_saved_password_for_another_destination_is_not_used_and_the_user_is_told() {
        let (svc, store) = services_with_vault();
        let v = weak_vault(&store);
        v.init("correct horse battery").expect("init");
        let b = store
            .create_bookmark(Bookmark::ssh("web", "web.example.com", "deploy"))
            .expect("create");
        store
            .save_secret(
                &v,
                &SecretKey::password(&b.id),
                &SecretString::new("s3cret"),
                None,
            )
            .expect("set");
        // The bookmark moves (here by rewriting the row, as a sync or a hand edit could).
        store
            .with_raw_for_tests(|c| {
                c.execute("UPDATE secret_bindings SET dest = 'old-place'", [])
                    .map(|_| ())
            })
            .expect("tamper");
        match prepare(&svc, &b.id, &PlanDefaults::default(), None) {
            Prepared::Ssh {
                saved,
                notes,
                degraded_secrets,
                ..
            } => {
                assert!(saved.password(0).is_none());
                assert!(
                    degraded_secrets,
                    "unbound secret must mark degraded_secrets so pooling is disabled"
                );
                assert!(
                    notes.iter().any(|n| n.contains("different address")),
                    "{notes:?}"
                );
            }
            _ => panic!("expected a plan without the secret"),
        }
    }

    #[test]
    fn dangling_jump_reference_is_a_clear_failure() {
        let (svc, store) = services_with_vault();
        let mut b = Bookmark::ssh("inner", "10.0.0.5", "me");
        if let Session::Ssh(SshSession { jump_chain, .. }) = &mut b.session {
            jump_chain.push(nekoterm_store::model::JumpHost::Bookmark {
                bookmark_id: "gone".into(),
            });
        }
        let b = store.create_bookmark(b).expect("create");
        match prepare(&svc, &b.id, &PlanDefaults::default(), None) {
            Prepared::Failed(m) => assert!(
                m.contains("gone") || m.to_lowercase().contains("jump"),
                "{m}"
            ),
            _ => panic!("expected a failure"),
        }
    }

    #[test]
    fn unknown_bookmarks_are_explained_not_connected() {
        let (svc, store) = services_with_vault();
        let raw = serde_json::json!({"type": "spice", "host": "h", "port": 5900});
        let b = store
            .create_bookmark(Bookmark::new("spice box", Session::Unknown(raw.clone())))
            .expect("create");
        assert!(
            matches!(prepare(&svc, &b.id, &PlanDefaults::default(), None), Prepared::Failed(m) if m.contains("not supported by this version"))
        );
        assert!(matches!(
            prepare(&svc, "missing", &PlanDefaults::default(), None),
            Prepared::BookmarkNotFound(_)
        ));
        // Nothing was rewritten by trying.
        assert_eq!(
            serde_json::to_value(store.get_bookmark(&b.id).expect("get").session).expect("json"),
            raw
        );
    }

    #[test]
    fn rdp_and_vnc_bookmarks_bind_passwords_and_respect_vault_lock() {
        let (svc, store) = services_with_vault();
        let v = weak_vault(&store);
        v.init("correct horse battery").expect("init");
        let rdp = store
            .create_bookmark(Bookmark::rdp("win", "win.example", "alice"))
            .expect("rdp");
        store
            .save_secret(
                &v,
                &SecretKey::password(&rdp.id),
                &SecretString::new("rdp-pw"),
                None,
            )
            .expect("save");
        v.lock();
        assert!(matches!(
            prepare(&svc, &rdp.id, &PlanDefaults::default(), None),
            Prepared::NeedsUnlock { .. }
        ));
        v.unlock("correct horse battery").expect("unlock");
        match prepare(&svc, &rdp.id, &PlanDefaults::default(), None) {
            Prepared::RemoteDesktop(plan) => {
                assert_eq!(
                    plan.protocol,
                    nekoterm_core::remote_desktop::RemoteDesktopProtocol::Rdp
                );
                assert_eq!(plan.host, "win.example");
                assert_eq!(plan.port, 3389);
                assert_eq!(
                    plan.password
                        .as_ref()
                        .and_then(|p| p.with(|s| s.as_str().to_string()))
                        .as_deref(),
                    Some("rdp-pw")
                );
            }
            _ => panic!("expected RemoteDesktop plan"),
        }
        // Changing the RDP host invalidates the binding without using the old secret.
        let mut moved = store.get_bookmark(&rdp.id).expect("get");
        if let Session::Rdp(ref mut s) = moved.session {
            s.host = "other.example".into();
        }
        let mut b2 = store.get_bookmark(&rdp.id).expect("get");
        b2.session = moved.session;
        let _ = store.with_raw_for_tests(|c| {
            c.execute("UPDATE secret_bindings SET dest = 'wrong-dest'", [])
                .map(|_| ())
        });
        match prepare(&svc, &rdp.id, &PlanDefaults::default(), None) {
            Prepared::RemoteDesktop(plan) => {
                assert!(plan.password.is_none());
                assert!(!plan.notices.is_empty());
            }
            _ => panic!("expected RemoteDesktop plan"),
        }
        let vnc = store
            .create_bookmark(Bookmark::vnc("mac-vnc", "mac.example"))
            .expect("vnc");
        match prepare(&svc, &vnc.id, &PlanDefaults::default(), None) {
            Prepared::RemoteDesktop(plan) => {
                assert_eq!(
                    plan.protocol,
                    nekoterm_core::remote_desktop::RemoteDesktopProtocol::Vnc
                );
                assert_eq!(plan.port, 5900);
            }
            _ => panic!("expected VNC RemoteDesktop plan"),
        }
    }

    #[test]
    fn a_local_bookmark_with_control_characters_is_refused() {
        let (svc, store) = services_with_vault();
        let b = store
            .create_bookmark(Bookmark::new(
                "sh",
                Session::Local(LocalSession {
                    startup_input: Some("ls".into()),
                    ..Default::default()
                }),
            ))
            .expect("create");
        assert!(matches!(
            prepare(&svc, &b.id, &PlanDefaults::default(), None),
            Prepared::Local { .. }
        ));
        // Written behind the store's back (an old file, a hand edit): the launch still refuses it.
        store
            .with_raw_for_tests(|c| {
                c.execute("UPDATE bookmarks SET data = replace(data, 'ls', 'ls\\nrm -rf ~') WHERE id = ?1", [&b.id]).map(|_| ())
            })
            .expect("edit");
        assert!(
            matches!(prepare(&svc, &b.id, &PlanDefaults::default(), None), Prepared::Failed(m) if m.contains("control characters"))
        );
        let l = LocalSession {
            startup_input: Some("ls\u{15}x".into()),
            ..Default::default()
        };
        assert_eq!(local_post_input(&l), None);
    }

    /// What was confirmed is what runs: a bookmark, or a jump host it uses, changed after the
    /// confirmation is refused by `prepare` (time of check against time of use).
    #[test]
    fn a_changed_bookmark_or_hop_is_refused_when_a_fingerprint_was_expected() {
        use nekoterm_store::model::JumpHost;
        let (svc, store) = services_with_vault();
        let hop = store
            .create_bookmark(Bookmark::ssh("hop", "hop.example", "me"))
            .expect("hop");
        let mut t = Bookmark::ssh("target", "t.example", "me");
        if let Session::Ssh(s) = &mut t.session {
            s.jump_chain.push(JumpHost::Bookmark {
                bookmark_id: hop.id.clone(),
            });
        }
        let t = store.create_bookmark(t).expect("target");
        let fp = match prepare(&svc, &t.id, &PlanDefaults::default(), None) {
            Prepared::Ssh { trust, .. } => trust.fingerprint,
            Prepared::Failed(m) => panic!("{m}"),
            _ => panic!("expected an SSH plan"),
        };
        assert!(
            matches!(
                prepare(&svc, &t.id, &PlanDefaults::default(), Some(&fp)),
                Prepared::Ssh { .. }
            ),
            "unchanged: runs"
        );
        let mut h = store.get_bookmark(&hop.id).expect("get");
        if let Session::Ssh(s) = &mut h.session {
            s.proxy = Some(nekoterm_store::model::Proxy::Command {
                command: "touch /tmp/x".into(),
            });
        }
        store.update_bookmark(&h).expect("update");
        assert!(
            matches!(
                prepare(&svc, &t.id, &PlanDefaults::default(), Some(&fp)),
                Prepared::Failed(m) if m.contains("changed after you confirmed")
            ),
            "a changed jump host: refused"
        );
    }

    #[test]
    fn local_spec_layers_bookmark_over_settings_over_default() {
        let mut settings = AppSettings::default();
        let base = local_spawn_spec(None, &settings, 80, 24);
        let custom_shell = if base.exec == "/bin/zsh" {
            "/bin/bash"
        } else {
            "/bin/zsh"
        };
        settings.default_shell = Some(custom_shell.into());
        settings.default_shell_args = vec!["-l".into()];
        let s = local_spawn_spec(None, &settings, 80, 24);
        assert_eq!(
            (s.exec.as_str(), s.args.clone()),
            (custom_shell, vec!["-l".to_string()])
        );
        assert_ne!(base.exec, s.exec);
        let l = LocalSession {
            shell: Some("/bin/fish".into()),
            args: vec!["-i".into()],
            start_directory: Some("/tmp".into()),
            env: [("FOO".to_string(), "bar".to_string())].into(),
            ..Default::default()
        };
        let s = local_spawn_spec(Some(&l), &settings, 100, 30);
        assert_eq!(s.exec, "/bin/fish");
        assert_eq!(s.args, vec!["-i".to_string()]);
        assert_eq!(s.cwd.as_deref(), Some(std::path::Path::new("/tmp")));
        assert_eq!((s.cols, s.rows), (100, 30));
        assert!(s.env.iter().any(|(k, v)| k == "FOO" && v == "bar"));
        // A bookmark without a shell but with args keeps the app default shell.
        let l2 = LocalSession {
            args: vec!["--x".into()],
            ..Default::default()
        };
        let s2 = local_spawn_spec(Some(&l2), &settings, 80, 24);
        assert_eq!(
            (s2.exec.as_str(), s2.args),
            (custom_shell, vec!["--x".to_string()])
        );
    }

    #[test]
    fn startup_input_is_typed_with_a_carriage_return() {
        let l = LocalSession {
            startup_input: Some(" htop ".into()),
            ..Default::default()
        };
        assert_eq!(local_post_input(&l).as_deref(), Some("htop\r"));
        assert_eq!(local_post_input(&LocalSession::default()), None);
        let blank = LocalSession {
            startup_input: Some("  ".into()),
            ..Default::default()
        };
        assert_eq!(local_post_input(&blank), None);
    }

    #[test]
    fn missing_bookmark_returns_typed_bookmark_not_found() {
        let store = Store::open_in_memory().unwrap();
        let svc = Services::new(store);
        assert!(matches!(
            prepare(&svc, "no-such-bookmark", &PlanDefaults::default(), None),
            Prepared::BookmarkNotFound(_)
        ));
    }

    #[test]
    fn list_keys_error_records_note_and_marks_degraded_secrets_instead_of_skipping() {
        let (svc, store) = services_with_vault();
        let v = weak_vault(&store);
        v.init("correct horse battery").expect("init");
        let ssh_b = store
            .create_bookmark(Bookmark::ssh("web", "web.example.com", "deploy"))
            .expect("create ssh");
        let rdp_b = store
            .create_bookmark(Bookmark::rdp("win", "win.example.com", "alice"))
            .expect("create rdp");

        store
            .with_raw_for_tests(|c| c.execute("DROP TABLE vault_secrets", []).map(|_| ()))
            .expect("drop vault_secrets");

        // When vault is Ready and list_keys fails, SSH must mark degraded_secrets and surface note,
        // and RDP must record the store error in notices.
        match prepare(&svc, &ssh_b.id, &PlanDefaults::default(), None) {
            Prepared::Ssh {
                degraded_secrets,
                notes,
                ..
            } => {
                assert!(
                    degraded_secrets,
                    "list_keys error must mark degraded_secrets"
                );
                assert!(!notes.is_empty(), "list_keys error must record store note");
            }
            other => panic!("expected Prepared::Ssh, got {}", other_kind(&other)),
        }
        match prepare(&svc, &rdp_b.id, &PlanDefaults::default(), None) {
            Prepared::RemoteDesktop(plan) => {
                assert!(
                    !plan.notices.is_empty(),
                    "RDP list_keys error must record notice"
                );
            }
            other => panic!(
                "expected Prepared::RemoteDesktop, got {}",
                other_kind(&other)
            ),
        }

        // When vault is Locked and list_keys fails, we must still prompt to unlock rather than
        // assuming no secrets exist.
        v.lock();
        assert!(matches!(
            prepare(&svc, &ssh_b.id, &PlanDefaults::default(), None),
            Prepared::NeedsUnlock { .. }
        ));
        assert!(matches!(
            prepare(&svc, &rdp_b.id, &PlanDefaults::default(), None),
            Prepared::NeedsUnlock { .. }
        ));
    }

    fn other_kind(p: &Prepared) -> &'static str {
        match p {
            Prepared::Local { .. } => "Local",
            Prepared::Stream { .. } => "Stream",
            Prepared::RemoteDesktop(_) => "RemoteDesktop",
            Prepared::Ssh { .. } => "Ssh",
            Prepared::NeedsUnlock { .. } => "NeedsUnlock",
            Prepared::BookmarkNotFound(_) => "BookmarkNotFound",
            Prepared::Failed(_) => "Failed",
        }
    }
}
