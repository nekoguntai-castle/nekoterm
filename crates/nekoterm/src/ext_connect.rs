//! Passwords from external password managers while connecting: which references a connection has
//! in play ([`ExtRefs`], collected in `prepare` without any lookup), which of them still need the
//! user's approval, and the lookups of one connection attempt ([`Attempt`]).
//!
//! A slot that has a reference never uses a password saved in NekoTerm. A lookup runs only when
//! the secret is asked for, off the UI thread, after the approval is checked again; its result is
//! held in a lease like a saved secret.

use crate::app::Services;
use crate::binding_trust::{DetailLine, quote};
use crate::connect::ConnectPlan;
use crate::ext_secrets_bridge::{self as bridge, BridgeError};
use crate::ext_secrets_dest::approval_targets;
use nekoterm_core::ext_secrets::{Cancel, Manager};
use nekoterm_core::ssh::{AuthMaterial, Proxy, Secret, SshError};
use nekoterm_store::lease::{Leased, LockToken};
use nekoterm_store::model::JumpHost;
use nekoterm_store::secrets::slots;
use nekoterm_store::{
    Bookmark, Destination, ExternalRef, ExternalSecretsSettings, ExternalToken, Session,
};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use zeroize::Zeroizing;

/// How a lookup reaches the manager. Tests put a fake here.
pub trait ExtLookup: Send + Sync {
    fn lookup(
        &self,
        services: &Services,
        reference: &str,
        cancel: &Cancel,
    ) -> Result<Zeroizing<String>, BridgeError>;
}

pub struct BridgeLookup;

impl ExtLookup for BridgeLookup {
    fn lookup(
        &self,
        services: &Services,
        reference: &str,
        cancel: &Cancel,
    ) -> Result<Zeroizing<String>, BridgeError> {
        bridge::lookup(services, reference, cancel)
    }
}

/// Which question of the connection a reference answers. Hop indexes are those of
/// `ConnectPlan::hops`; telnet, RDP and VNC are `Password(0)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Use {
    Password(usize),
    Passphrase(usize),
    ProxyPassword,
}

/// One reference in play.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtRef {
    /// The bookmark that holds the reference, and the slot in it.
    pub owner: String,
    pub slot: String,
    pub reference: String,
    /// The destination an approval is bound to.
    pub dest: String,
    pub use_: Use,
    /// What would receive the secret, for people. Bookmark text inside is quoted.
    pub receiver: String,
}

impl ExtRef {
    fn manager(&self) -> Option<Manager> {
        ExternalRef::parse(&self.reference)
            .ok()
            .map(|r| bridge::manager(r.provider()))
    }

    pub fn manager_label(&self) -> &'static str {
        self.manager()
            .map_or("another password manager", Manager::label)
    }
}

/// The references of one connection, and every slot of its bookmarks that has one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExtRefs {
    items: Vec<ExtRef>,
    /// `(bookmark, slot)`: nothing saved in NekoTerm is used for these.
    blocked: HashSet<(String, String)>,
}

impl ExtRefs {
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn get(&self, use_: Use) -> Option<&ExtRef> {
        self.items.iter().find(|i| i.use_ == use_)
    }

    /// A saved secret of this bookmark slot must not be used.
    pub fn blocks(&self, owner: &str, slot: &str) -> bool {
        self.blocked
            .contains(&(owner.to_string(), slot.to_string()))
    }

    fn block(&mut self, b: &Bookmark) {
        for slot in b.external_refs.keys() {
            self.blocked.insert((b.id.clone(), slot.clone()));
        }
    }

    /// The reference of `slot` in `owner`, with the destination the editor approves it for too.
    /// A slot with no destination (no proxy, a removed hop) has none, and is never looked up.
    fn add(
        &mut self,
        owner: &Bookmark,
        resolved: Option<&Destination>,
        slot: &str,
        use_: Use,
        receiver: String,
    ) {
        if let Some(t) = approval_targets(owner, resolved)
            .into_iter()
            .find(|t| t.slot == slot)
        {
            self.items.push(ExtRef {
                owner: owner.id.clone(),
                slot: t.slot,
                reference: t.reference,
                dest: t.dest,
                use_,
                receiver,
            });
        }
    }

    /// The sharing identity of a connection with references. The secrets are not looked up yet, so
    /// the references stand in for them: two different ones never share a connection.
    pub fn tag_material(&self, material: AuthMaterial, bookmark_id: Option<&str>) -> AuthMaterial {
        if self.items.is_empty() {
            return material;
        }
        let refs: Vec<_> = self
            .items
            .iter()
            .map(|i| (format!("{:?}", i.use_), &i.owner, &i.slot, &i.reference))
            .collect();
        material.with_identity_tag(
            serde_json::json!(["bookmark", bookmark_id, "external", refs]).to_string(),
        )
    }

    /// The references of a telnet, RDP or VNC bookmark. A telnet bookmark without automatic
    /// login never sends a password.
    pub fn of_single(b: &Bookmark) -> ExtRefs {
        let mut out = ExtRefs::default();
        out.block(b);
        let sends = match &b.session {
            Session::Telnet(t) => t.login.is_some(),
            Session::Rdp(_) | Session::Vnc(_) => true,
            _ => false,
        };
        if sends {
            let d = Destination::of_session(&b.session);
            out.add(
                b,
                None,
                slots::PASSWORD,
                Use::Password(0),
                quote(&d.describe(), 200),
            );
        }
        out
    }

    /// The references of an SSH connection. `lookup` is the snapshot the plan was made from.
    pub fn of_ssh(
        b: &Bookmark,
        lookup: &dyn Fn(&str) -> Option<Bookmark>,
        plan: &ConnectPlan,
    ) -> ExtRefs {
        let mut out = ExtRefs::default();
        out.block(b);
        let owner_of = |id: &str| {
            if id == b.id {
                Some(b.clone())
            } else {
                lookup(id)
            }
        };
        for hop in &plan.hops {
            let Some(owner) = owner_of(&hop.owner).filter(|_| !hop.owner.is_empty()) else {
                continue;
            };
            out.block(&owner);
            let (pw, pp) = match &hop.inline_id {
                Some(id) => (slots::hop_password(id), slots::hop_passphrase(id)),
                None => (slots::PASSWORD.to_string(), slots::PASSPHRASE.to_string()),
            };
            let who = match &hop.dest {
                Some(d) => quote(&d.describe(), 200),
                None => quote(&hop.label, 200),
            };
            let via = if hop.index + 1 == plan.hops.len() {
                String::new()
            } else if owner.id == b.id {
                "jump host ".to_string()
            } else {
                format!("jump host (bookmark {}) ", quote(&owner.title, 40))
            };
            out.add(
                &owner,
                hop.dest.as_ref(),
                &pw,
                Use::Password(hop.index),
                format!("{via}{who}"),
            );
            // The key file as the bookmark writes it: what the approval covers.
            let named = match written_key_path(&owner, hop.inline_id.as_deref()) {
                Some(k) => format!("key file {}", quote(k, 200)),
                None => "the key your ssh_config names, or your default key files".to_string(),
            };
            out.add(
                &owner,
                hop.dest.as_ref(),
                &pp,
                Use::Passphrase(hop.index),
                format!("{named}, to sign in to {via}{who}"),
            );
        }
        // The proxy password is only asked for when the proxy has a user name.
        let proxy = match &plan.options.proxy {
            Some(Proxy::Socks5 {
                host,
                port,
                username: Some(u),
                ..
            })
            | Some(Proxy::HttpConnect {
                host,
                port,
                username: Some(u),
                ..
            }) if !u.is_empty() => Some((host, *port)),
            _ => None,
        };
        if let Some((host, port)) = proxy
            && let Some(owner) = plan.proxy_owner.as_deref().and_then(owner_of)
        {
            out.block(&owner);
            out.add(
                &owner,
                None,
                slots::PROXY_PASSWORD,
                Use::ProxyPassword,
                format!("proxy {}", quote(&format!("{host}:{port}"), 200)),
            );
        }
        out
    }

    /// The references this computer has not approved, once per bookmark slot. One whose manager
    /// is off, or that cannot be read, asks nothing: its lookup fails before anything is
    /// contacted. BLOCKING.
    pub fn unapproved(&self, services: &Services) -> Vec<ExtRef> {
        let settings = manager_settings(services);
        let mut seen = HashSet::new();
        self.items
            .iter()
            .filter(|i| {
                i.manager().is_some_and(|m| enabled(&settings, m))
                    && seen.insert((i.owner.clone(), i.slot.clone()))
                    && !bridge::is_approved(services, &i.owner, &i.slot, &i.reference, &i.dest)
            })
            .cloned()
            .collect()
    }

    /// A manager in play keeps its token in the vault, so the vault has to be open. Names only.
    /// BLOCKING.
    pub fn needs_token_from_vault(&self, services: &Services) -> bool {
        if self.items.is_empty() {
            return false;
        }
        let settings = manager_settings(services);
        let Ok(stored) = services.store().vault().list_keys() else {
            return false;
        };
        self.items
            .iter()
            .filter_map(ExtRef::manager)
            .filter(|m| enabled(&settings, *m))
            .filter_map(|m| match m {
                Manager::Bitwarden => Some(ExternalToken::BitwardenSession),
                Manager::KeePassXc => Some(ExternalToken::KeePassXcPassword),
                Manager::HashiCorpVault => Some(ExternalToken::VaultToken),
                Manager::OnePassword | Manager::Pass => None,
            })
            .any(|t| {
                services
                    .store()
                    .ext_secret_token_key(t)
                    .is_ok_and(|k| stored.contains(&k))
            })
    }
}

/// What `prepare` found for a connection.
#[derive(Clone, Debug, Default)]
pub struct External {
    pub refs: Arc<ExtRefs>,
    /// The references the user has to allow before this connects.
    pub approval: Vec<ExtRef>,
    /// An automatic reconnect: a failed lookup ends it instead of asking.
    pub unattended: bool,
}

fn written_key_path<'a>(owner: &'a Bookmark, inline_id: Option<&str>) -> Option<&'a str> {
    let Session::Ssh(s) = &owner.session else {
        return None;
    };
    match inline_id {
        None => s.key_path.as_deref(),
        Some(id) => s.jump_chain.iter().find_map(|j| match j {
            JumpHost::Inline(h) if h.id == id => h.key_path.as_deref(),
            _ => None,
        }),
    }
    .filter(|k| !k.is_empty())
}

fn manager_settings(services: &Services) -> ExternalSecretsSettings {
    services
        .store()
        .settings()
        .map(|s| ExternalSecretsSettings::from_settings(&s))
        .unwrap_or_default()
}

fn enabled(s: &ExternalSecretsSettings, m: Manager) -> bool {
    use nekoterm_store::ExternalProvider as P;
    P::ALL
        .into_iter()
        .any(|p| bridge::manager(p) == m && s.is_enabled(p))
}

/// The lines of the approval question.
pub fn question_lines(refs: &[ExtRef]) -> Vec<DetailLine> {
    let line = |label: String, text: String| DetailLine {
        label,
        text,
        danger: false,
    };
    refs.iter()
        .flat_map(|r| {
            [
                line(
                    format!("{} entry", r.manager_label()),
                    quote(&r.reference, nekoterm_store::ext_secrets::MAX_REF_CHARS),
                ),
                line("Would be given to".to_string(), r.receiver.clone()),
            ]
        })
        .collect()
}

/// The managers of `refs`, for a sentence: `1Password and pass`.
pub fn managers_of(refs: &[ExtRef]) -> String {
    let mut names: Vec<&str> = Vec::new();
    for r in refs {
        if !names.contains(&r.manager_label()) {
            names.push(r.manager_label());
        }
    }
    names.join(" and ")
}

/// What the question is about, with the number of entries when there are more than one: the list
/// under it may scroll.
pub fn what_is_asked(refs: &[ExtRef]) -> String {
    let phrases = refs
        .iter()
        .filter(|r| matches!(r.use_, Use::Passphrase(_)))
        .count();
    match (refs.len(), phrases) {
        (0 | 1, 0) => "a password".into(),
        (0 | 1, _) => "a key passphrase".into(),
        (n, 0) => format!("{n} passwords"),
        (n, p) if n == p => format!("{n} key passphrases"),
        (n, _) => format!("{n} passwords and key passphrases"),
    }
}

/// Record the user's yes for exactly the references that were shown: a bookmark that changed
/// since then is still not approved, and is asked about again. BLOCKING.
pub fn approve(services: &Services, shown: &[ExtRef]) -> Result<(), String> {
    for r in shown {
        bridge::approve(services, &r.owner, &r.slot, &r.reference, &r.dest)
            .map_err(|e| crate::app::describe_store_error(&e))?;
    }
    Ok(())
}

/// What an attempt says while it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtEvent {
    /// A lookup begins. Said before anything that can take time; `Done` or `Failed` ends it.
    Started,
    /// Others are asking the manager: this lookup waits for its turn. `Waiting` or `Failed`
    /// follows.
    Queued(&'static str),
    /// The manager is being asked.
    Waiting(&'static str),
    Done,
    /// No secret came back; the text says why and holds none.
    Failed(Use, String),
    /// The server refused what the manager gave.
    Refused(Use, String),
}

pub fn refused_text(manager: &str) -> String {
    format!("The password from {manager} was refused by the server.")
}

type Held = Result<Arc<Leased<Secret>>, String>;
type HeldText = Result<Arc<Leased<Zeroizing<String>>>, String>;

const NOT_RUN: &str = "The lookup could not be run.";
const LOCKED: &str = "the vault was locked";
const CANCELLED: &str = "the lookup was cancelled";

/// Run `f` on a blocking thread of the runtime this is called on.
async fn on_blocking_thread<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(f)
        .await
        .unwrap_or_else(|_| Err(NOT_RUN.into()))
}

/// The lookups of one connection attempt: at most one per reference.
pub struct Attempt {
    services: Services,
    refs: Arc<ExtRefs>,
    /// Nobody is there to answer a question (automatic reconnect, multi-host runner).
    unattended: bool,
    token: LockToken,
    cancel: Cancel,
    report: Box<dyn Fn(ExtEvent) + Send + Sync>,
    held: Mutex<HashMap<(String, String), Held>>,
    /// Held from the look into `held` until the result is there: one lookup at a time.
    looking: tokio::sync::Mutex<()>,
    /// The questions whose latest answer was the manager's. Only for these does a refusal say
    /// anything about the manager.
    sent: Mutex<HashSet<Use>>,
    /// Why the latest answer for a question was none or a refused one. Each belongs to its own
    /// question: the connection may go on and end for another reason.
    failures: Mutex<HashMap<Use, String>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Cancels the attempt's lookups when dropped: whoever owns the attempt went away.
pub struct CancelOnDrop(Option<Cancel>);

impl CancelOnDrop {
    #[cfg(all(test, not(windows)))]
    pub(crate) fn cancel_handle(&self) -> Option<Cancel> {
        self.0.clone()
    }

    fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(c) = &self.0 {
            c.cancel();
        }
    }
}

impl Attempt {
    /// `None` when there is no reference.
    pub fn new(
        services: &Services,
        refs: &Arc<ExtRefs>,
        unattended: bool,
        report: impl Fn(ExtEvent) + Send + Sync + 'static,
    ) -> Option<Arc<Attempt>> {
        (!refs.is_empty()).then(|| {
            Arc::new(Attempt {
                services: services.clone(),
                refs: refs.clone(),
                unattended,
                token: services.store().lock_token(),
                cancel: Cancel::new(),
                report: Box::new(report),
                held: Mutex::new(HashMap::new()),
                looking: tokio::sync::Mutex::new(()),
                sent: Mutex::new(HashSet::new()),
                failures: Mutex::new(HashMap::new()),
            })
        })
    }

    pub fn has(&self, use_: Use) -> bool {
        self.refs.get(use_).is_some()
    }

    pub fn unattended(&self) -> bool {
        self.unattended
    }

    pub fn canceller(&self) -> CancelOnDrop {
        CancelOnDrop(Some(self.cancel.clone()))
    }

    /// What a password manager has to do with the connection ending in `e`: why the lookup for the
    /// login (or proxy, or key) that `e` is about gave nothing, or that the server refused what it
    /// gave. `None` when `e` is about anything else, such as a changed host key. `target` is the
    /// target's hop index.
    pub fn failure_for(&self, e: &SshError, target: usize) -> Option<String> {
        let (hop, e) = match e {
            SshError::Jump { hop, source, .. } => (*hop, &**source),
            e => (target, e),
        };
        let uses = match e {
            SshError::Proxy(_) => vec![Use::ProxyPassword],
            SshError::AuthFailed { .. } | SshError::Cancelled => {
                vec![Use::Password(hop), Use::Passphrase(hop)]
            }
            SshError::KeyLoad { .. } => vec![Use::Passphrase(hop)],
            _ => return None,
        };
        let failures = lock(&self.failures);
        uses.iter().find_map(|u| failures.get(u).cloned())
    }

    fn set_failure(&self, use_: Use, text: String) {
        lock(&self.failures).insert(use_, text);
    }

    #[cfg(test)]
    pub(crate) fn any_failure(&self) -> Option<String> {
        lock(&self.failures).values().next().cloned()
    }

    /// The looked-up secret goes out as the answer for `use_`.
    pub fn note_sent(&self, use_: Use) {
        lock(&self.sent).insert(use_);
    }

    /// The server asks something else after the manager's answer for `use_`: from here on a
    /// refusal is not about that answer.
    pub fn not_refused(&self, use_: Use) {
        lock(&self.sent).remove(&use_);
    }

    /// The server took an answer for `use_`, whoever gave it: neither that nor an earlier failed
    /// lookup for it is why the login fails later.
    pub fn accepted(&self, use_: Use) {
        lock(&self.sent).remove(&use_);
        lock(&self.failures).remove(&use_);
    }

    /// The server refused the latest answer for `use_`. Returns the manager if that answer was
    /// its; once per answer.
    pub fn refused(&self, use_: Use) -> Option<&'static str> {
        if !lock(&self.sent).remove(&use_) {
            return None;
        }
        let m = self.refs.get(use_)?.manager_label();
        let text = refused_text(m);
        self.set_failure(use_, text.clone());
        (self.report)(ExtEvent::Refused(use_, text));
        Some(m)
    }

    /// The connection ended with `e`; `target` is the target's hop index. If a login was turned
    /// down right after a looked-up password went out there, that is the reason to show: a
    /// server that stops offering the method never asks again.
    pub fn login_failed(&self, e: &SshError, target: usize) {
        let hop = match e {
            SshError::AuthFailed { .. } => target,
            SshError::Jump { hop, source, .. }
                if matches!(**source, SshError::AuthFailed { .. }) =>
            {
                *hop
            }
            _ => return,
        };
        self.refused(Use::Password(hop));
    }

    /// Drop the held secrets (the login is complete).
    pub fn release(&self) {
        for lease in lock(&self.held).values().flatten() {
            lease.release();
        }
    }

    /// The secret for `use_`, looking it up the first time. `None`: no reference for it. Runs on
    /// the tokio runtime; a blocking thread is taken only for the work itself, never for waiting.
    async fn fetch_lease(self: Arc<Self>, use_: Use) -> Option<Held> {
        let item = self.refs.get(use_)?.clone();
        let key = (item.owner.clone(), item.slot.clone());
        let _looking = self.looking.lock().await;
        let known = lock(&self.held).get(&key).cloned();
        if let Some(r) = known {
            if let Err(text) = &r {
                self.set_failure(use_, text.clone());
            }
            return Some(r);
        }
        (self.report)(ExtEvent::Started);
        let result = self.look_up(&item).await.map_err(|why| {
            format!(
                "{} could not give the password: {}.",
                item.manager_label(),
                why.trim_end_matches('.')
            )
        });
        lock(&self.held).insert(key, result.clone());
        match &result {
            Ok(_) => (self.report)(ExtEvent::Done),
            Err(text) => {
                self.set_failure(use_, text.clone());
                (self.report)(ExtEvent::Failed(use_, text.clone()));
            }
        }
        Some(result)
    }

    fn live(&self) -> Result<(), String> {
        if !self.token.is_current() {
            return Err(LOCKED.into());
        }
        if self.cancel.is_cancelled() {
            return Err(CANCELLED.into());
        }
        Ok(())
    }

    /// BLOCKING.
    fn may_ask(&self, item: &ExtRef, manager: Manager) -> Result<(), String> {
        if !enabled(&manager_settings(&self.services), manager) {
            return Err("it is turned off on this computer".to_string());
        }
        if !bridge::is_approved(
            &self.services,
            &item.owner,
            &item.slot,
            &item.reference,
            &item.dest,
        ) {
            return Err(
                "this entry has not been allowed for this host on this computer".to_string(),
            );
        }
        Ok(())
    }

    async fn look_up(self: &Arc<Self>, item: &ExtRef) -> Held {
        self.live()?;
        let parsed = ExternalRef::parse(&item.reference).map_err(|e| e.to_string())?;
        let manager = bridge::manager(parsed.provider());
        let (this, asked) = (self.clone(), item.clone());
        on_blocking_thread(move || this.may_ask(&asked, manager)).await?;
        let cancel = self.cancel.clone();
        // Before the wait: locking the vault ends that too.
        let watch = self
            .services
            .store()
            .watch_lock(&self.token, move || cancel.cancel());
        let mut waited = false;
        let turn = self
            .services
            .ext_turns()
            .take(manager, &self.cancel, || {
                waited = true;
                (self.report)(ExtEvent::Queued(manager.label()));
            })
            .await;
        self.live()?;
        let Some(turn) = turn else {
            return Err(CANCELLED.into());
        };
        let (this, item) = (self.clone(), item.clone());
        on_blocking_thread(move || {
            // The turn lives as long as the lookup, also when nobody awaits this any more.
            let (_turn, _watch) = (turn, watch);
            if waited {
                // It may have been turned off or changed meanwhile.
                this.may_ask(&item, manager)?;
            }
            (this.report)(ExtEvent::Waiting(manager.label()));
            let value =
                this.services
                    .ext_lookup()
                    .lookup(&this.services, &item.reference, &this.cancel);
            this.live()?;
            let value = value.map_err(|e| e.to_string())?;
            Ok(this
                .services
                .store()
                .lease(this.token.clone(), Secret::new(value.as_str())))
        })
        .await
    }

    #[cfg(test)]
    pub(crate) fn fetch_blocking(self: &Arc<Self>, use_: Use) -> Option<Held> {
        nekoterm_core::ssh::runtime::handle()
            .expect("runtime")
            .block_on(self.clone().fetch_lease(use_))
    }

    /// The secret as the text a telnet login or a remote desktop takes, leased under the same lock
    /// generation, after `before` on a blocking thread (a check that the host answers). May be
    /// awaited anywhere. Not on gpui's background threads: there are only a few, and a manager can
    /// take a minute.
    pub async fn fetch_text_after<E: Send + 'static>(
        self: Arc<Self>,
        use_: Use,
        before: impl FnOnce() -> Result<(), E> + Send + 'static,
    ) -> Result<Option<HeldText>, E> {
        let failed = || Ok(Some(Err(NOT_RUN.to_string())));
        let Ok(handle) = nekoterm_core::ssh::runtime::handle() else {
            return failed();
        };
        let work = async move {
            match tokio::task::spawn_blocking(before).await {
                Ok(checked) => checked?,
                Err(_) => return Ok(Some(Err(NOT_RUN.to_string()))),
            }
            let Some(held) = self.clone().fetch_lease(use_).await else {
                return Ok(None);
            };
            Ok(Some(held.and_then(|lease| {
                lease
                    .with(|s| Zeroizing::new(s.expose().to_string()))
                    .map(|v| self.services.store().lease(self.token.clone(), v))
                    .ok_or_else(|| "The vault was locked.".to_string())
            })))
        };
        handle.spawn(work).await.unwrap_or_else(|_| failed())
    }

    /// The secret for the SSH side. May be awaited anywhere; dropping the future cancels the
    /// lookup.
    pub async fn fetch(self: Arc<Self>, use_: Use) -> Option<Result<Secret, String>> {
        if !self.has(use_) {
            return None;
        }
        let Ok(handle) = nekoterm_core::ssh::runtime::handle() else {
            return Some(Err(NOT_RUN.into()));
        };
        let dropped = self.canceller();
        let result = handle.spawn(self.fetch_lease(use_)).await;
        // The lookup is over: nothing to cancel.
        dropped.disarm();
        Some(match result.ok().flatten() {
            Some(Ok(lease)) => lease
                .with(Secret::clone)
                .ok_or_else(|| "The vault was locked.".to_string()),
            Some(Err(why)) => Err(why),
            None => Err(NOT_RUN.into()),
        })
    }
}

impl std::fmt::Debug for Attempt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Attempt")
            .field("refs", &self.refs.items.len())
            .field("unattended", &self.unattended)
            .finish()
    }
}

#[cfg(test)]
pub(crate) mod fakes;
#[cfg(test)]
mod tests;
