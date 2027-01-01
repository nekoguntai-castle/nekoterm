//! Secret storage abstraction: the `SecretStore` trait, key naming, the
//! zeroising `SecretString`, backend resolution and migration between
//! backends. Backends: [`crate::vault::Vault`] and [`crate::keychain::Keychain`].

use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::error::{Error, Result};
use crate::model::{Bookmark, JumpHost, Session};
use crate::settings::SecretBackendChoice;
use crate::store::Store;

/// A secret text value. Zeroised on drop; `Debug` never prints it; there is no
/// `Display` or `Serialize`. Call [`SecretString::expose`] at the point of use.
#[derive(Clone)]
pub struct SecretString(Zeroizing<String>);

impl SecretString {
    pub fn new(s: impl Into<String>) -> Self {
        SecretString(Zeroizing::new(s.into()))
    }
    pub fn expose(&self) -> &str {
        &self.0
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}
impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretString([REDACTED])")
    }
}
impl From<String> for SecretString {
    fn from(s: String) -> Self {
        SecretString::new(s)
    }
}
impl From<&str> for SecretString {
    fn from(s: &str) -> Self {
        SecretString::new(s)
    }
}
impl PartialEq for SecretString {
    fn eq(&self, other: &Self) -> bool {
        // Not constant-time; only used in tests and for change detection.
        self.0.as_bytes() == other.0.as_bytes()
    }
}

/// Where a secret lives: an owner (bookmark id, `sync`, ...) and a slot name.
/// Names are not secret and are visible in the vault table.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SecretKey {
    pub owner: String,
    pub slot: String,
}

/// Slot names used for bookmarks.
pub mod slots {
    pub const PASSWORD: &str = "password";
    pub const PASSPHRASE: &str = "passphrase";
    pub const PROXY_PASSWORD: &str = "proxy.password";
    /// Is a secret in `slot` bound to a destination (does saving it write binding rows)? The
    /// one rule: `binding::binding_for_at` and the location lookup both go by it. Key
    /// passphrases (and the sync passphrase and AI key, which have no bookmark slot) are not.
    pub fn is_bound(slot: &str) -> bool {
        slot == PASSWORD
            || slot == PROXY_PASSWORD
            || (slot.starts_with("hop.") && slot.ends_with(".password"))
    }
    /// Inline jump hosts are keyed by their stable `id`, not by position, so
    /// reordering or removing hops never hands a password to another host.
    pub fn hop_password(hop_id: &str) -> String {
        format!("hop.{hop_id}.password")
    }
    pub fn hop_passphrase(hop_id: &str) -> String {
        format!("hop.{hop_id}.passphrase")
    }
}

impl SecretKey {
    pub fn new(owner: impl Into<String>, slot: impl Into<String>) -> Self {
        SecretKey {
            owner: owner.into(),
            slot: slot.into(),
        }
    }
    pub fn password(bookmark_id: &str) -> Self {
        Self::new(bookmark_id, slots::PASSWORD)
    }
    pub fn passphrase(bookmark_id: &str) -> Self {
        Self::new(bookmark_id, slots::PASSPHRASE)
    }
    pub fn proxy_password(bookmark_id: &str) -> Self {
        Self::new(bookmark_id, slots::PROXY_PASSWORD)
    }
}

/// The inline jump-host ids of an SSH bookmark.
pub(crate) fn inline_hop_ids(b: &Bookmark) -> Vec<String> {
    match &b.session {
        Session::Ssh(s) => s
            .jump_chain
            .iter()
            .filter_map(|j| match j {
                JumpHost::Inline(h) => Some(h.id.clone()),
                JumpHost::Bookmark { .. } => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// Every secret key this bookmark can have, given its current content.
pub fn secret_keys_for_bookmark(b: &Bookmark) -> Vec<SecretKey> {
    let mut v = vec![SecretKey::password(&b.id), SecretKey::passphrase(&b.id)];
    if matches!(&b.session, Session::Ssh(s) if s.proxy.as_ref().is_some_and(|p| p.endpoint().is_some()))
    {
        v.push(SecretKey::proxy_password(&b.id));
    }
    for hop in inline_hop_ids(b) {
        v.push(SecretKey::new(&b.id, slots::hop_password(&hop)));
        v.push(SecretKey::new(&b.id, slots::hop_passphrase(&hop)));
    }
    v
}

/// `(host, port, user)` a saved password is bound to. Host names compare case-insensitively.
pub(crate) fn destination(host: &str, port: u16, user: &str) -> (String, u16, String) {
    (host.trim().to_lowercase(), port, user.trim().to_string())
}

/// Turns the `(host, port, user)` written in an SSH bookmark into the one it really connects to
/// (the application installs it: ssh_config aliases, `HostName`, `User`, `Port`). The binding of
/// saved secrets is computed on the result, so what a saved password is bound to is where the
/// connection goes, not the alias that names it.
pub type DestinationResolver = dyn Fn(&str, u16, &str) -> (String, u16, String) + Send + Sync;

static RESOLVER: std::sync::RwLock<Option<Arc<DestinationResolver>>> = std::sync::RwLock::new(None);

/// Install (or remove, with `None`) the process-wide destination resolver. Without one the
/// bookmark's own host, port and user are the destination.
pub fn set_destination_resolver(f: Option<Arc<DestinationResolver>>) {
    *RESOLVER.write().unwrap_or_else(|e| e.into_inner()) = f;
}

thread_local! {
    /// True while this thread holds the store's connection mutex (set by `Store::lock`).
    pub(crate) static LOCK_HELD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Is the calling thread inside a database transaction of the store (holding its connection
/// mutex)? A destination resolver is called from there; it must not read or parse files then
/// (every other thread's store access waits behind it).
pub fn store_lock_held() -> bool {
    LOCK_HELD.with(std::cell::Cell::get)
}

/// Let the resolver refresh whatever it caches (an ssh_config parse) **now**, on this thread,
/// before the store's mutex is taken for an operation that resolves many destinations.
pub(crate) fn warm_resolver() {
    if !store_lock_held() {
        let _ = resolve_destination("nekoterm-warm.invalid", 22, "");
    }
}

fn resolve_destination(host: &str, port: u16, user: &str) -> (String, u16, String) {
    let r = RESOLVER.read().unwrap_or_else(|e| e.into_inner()).clone();
    match r {
        Some(f) => f(host, port, user),
        None => (host.to_string(), port, user.to_string()),
    }
}

/// Format an RDP user principal for secret destination binding, including normalized domain when set.
pub fn rdp_destination_user(domain: Option<&str>, user: &str) -> String {
    let user = user.trim();
    match domain.map(str::trim).filter(|d| !d.is_empty()) {
        Some(d) => format!("{}\\{user}", d.to_lowercase()),
        None => user.to_string(),
    }
}

pub(crate) fn session_destination(s: &Session) -> (String, u16, String) {
    match s {
        Session::Ssh(x) => {
            let (h, p, u) = resolve_destination(&x.host, x.port, &x.username);
            destination(&h, p, &u)
        }
        // Telnet, RDP and VNC never go through the ssh_config resolver.
        Session::Telnet(x) => destination(&x.host, x.port, x.login_user()),
        Session::Rdp(x) => destination(
            &x.host,
            x.port,
            &rdp_destination_user(x.domain.as_deref(), &x.username),
        ),
        Session::Vnc(x) => destination(&x.host, x.port, &x.username),
        other => destination(other.host(), 0, other.username()),
    }
}

/// `user@host:port` for messages.
pub fn describe_destination(host: &str, port: u16, user: &str) -> String {
    let user = user.trim();
    let at = if user.is_empty() {
        String::new()
    } else {
        format!("{user}@")
    };
    format!("{at}{}:{port}", host.trim())
}

/// `user@host:port` of a bookmark's session (no port for sessions without one).
pub fn describe_session_destination(s: &Session) -> String {
    match s {
        Session::Ssh(x) => {
            let (h, p, u) = resolve_destination(&x.host, x.port, &x.username);
            describe_destination(&h, p, &u)
        }
        Session::Telnet(x) => describe_destination(&x.host, x.port, x.login_user()),
        Session::Rdp(x) => describe_destination(
            &x.host,
            x.port,
            &rdp_destination_user(x.domain.as_deref(), &x.username),
        ),
        Session::Vnc(x) => describe_destination(&x.host, x.port, &x.username),
        other => {
            let u = other.username();
            if u.is_empty() {
                other.host().to_string()
            } else {
                format!("{u}@{}", other.host())
            }
        }
    }
}

pub(crate) type ProxyBinding = (&'static str, String, u16, String);

pub(crate) fn proxy_binding(p: &Option<crate::model::Proxy>) -> Option<ProxyBinding> {
    let p = p.as_ref()?;
    let (host, port, user) = p.endpoint()?;
    let kind = if matches!(p, crate::model::Proxy::Socks5 { .. }) {
        "socks5"
    } else {
        "http"
    };
    Some((
        kind,
        host.trim().to_lowercase(),
        port,
        user.unwrap_or("").to_string(),
    ))
}

/// Saved secrets are bound to the place they were given for. These are the keys of `old`
/// that must NOT survive turning it into `new`, because the secret would otherwise be sent to
/// a different destination:
/// * the bookmark password when (host, port, user) changes (or the type changes away from SSH);
/// * the proxy password when the proxy's (kind, host, port, user) changes or the proxy goes;
/// * an inline hop's password when that hop's (host, port, user) changes, and both of its
///   secrets when the hop is removed.
///
/// Key passphrases stay: they only unlock a local key file and are never sent to a host.
/// Used by the editor save, by import with Overwrite, and to decide whether a form being
/// tested may use the stored secrets at all.
pub fn unbound_secret_keys(old: &Bookmark, new: &Bookmark) -> Vec<SecretKey> {
    // One rule, in `binding::binding_for`: a bound secret survives only while the destination it
    // would be bound to is unchanged. The two secrets of a hop that no longer exists go, and so
    // does everything when the bookmark stops being an SSH one.
    let leaving = matches!(old.session, Session::Ssh(_)) && !matches!(new.session, Session::Ssh(_));
    let new_hops = inline_hop_ids(new);
    secret_keys_for_bookmark(old)
        .into_iter()
        .filter(|k| {
            if leaving {
                return true;
            }
            if let Some(hop) = k
                .slot
                .strip_prefix("hop.")
                .and_then(|r| r.strip_suffix(".passphrase"))
            {
                return !new_hops.iter().any(|h| h == hop);
            }
            match crate::binding::binding_for(old, k) {
                Some(was) => crate::binding::binding_for(new, k).as_deref() != Some(was.as_str()),
                None => false,
            }
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendKind {
    Keychain,
    Vault,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendState {
    Ready,
    /// Vault exists but the master password has not been entered (or the key
    /// this handle held no longer matches the vault).
    Locked,
    /// Vault has not been created yet.
    NotInitialised,
}

pub trait SecretStore: Send + Sync + fmt::Debug {
    fn kind(&self) -> BackendKind;
    /// Errors (for example a busy database) are reported, never mapped to a state.
    fn state(&self) -> Result<BackendState>;
    fn set(&self, key: &SecretKey, value: &SecretString) -> Result<()>;
    fn get(&self, key: &SecretKey) -> Result<Option<SecretString>>;
    /// Returns whether something was deleted.
    fn delete(&self, key: &SecretKey) -> Result<bool>;
    /// Delete several keys (for example the `secret_keys` returned by a bookmark deletion).
    fn delete_keys(&self, keys: &[SecretKey]) -> Result<()> {
        for k in keys {
            self.delete(k)?;
        }
        Ok(())
    }
    /// The in-database vault behind this store, if any. Imports use it to write
    /// secrets inside the same SQL transaction as the rest of the import.
    fn in_database_vault(&self) -> Option<&crate::vault::Vault> {
        None
    }
}

// ---------------------------------------------------------------------------
// Backend resolution
// ---------------------------------------------------------------------------

/// A handle returned by [`Store::secret_store`]. Every call first checks that
/// the store's configured backend is still the one it was created for, and
/// fails with [`Error::BackendChanged`] otherwise, so a long-lived `Arc` can
/// never quietly write to the wrong backend after a settings change.
struct Resolved {
    store: Store,
    own: BackendKind,
    inner: Arc<dyn SecretStore>,
}

impl fmt::Debug for Resolved {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedSecretStore")
            .field("backend", &self.own)
            .finish_non_exhaustive()
    }
}

impl Resolved {
    /// `check` below takes the store's connection mutex, and a keychain call can wait for the
    /// user for minutes: so no call through this handle may run while the thread holds the
    /// connection (inside `with_conn` / `with_tx`). A violation would deadlock; it panics in a
    /// debug build and fails with an error in a release build.
    fn check(&self) -> Result<()> {
        if store_lock_held() {
            debug_assert!(
                false,
                "a secret store call was made while the database connection is held"
            );
            return Err(Error::Invalid(
                "a secret store call was made while the database connection is held".into(),
            ));
        }
        let (choice, resolved) = self.store.backend_pointers()?;
        let current = match choice {
            SecretBackendChoice::Vault => BackendKind::Vault,
            SecretBackendChoice::Keychain => BackendKind::Keychain,
            SecretBackendChoice::Auto => resolved.unwrap_or(self.own),
        };
        if current == self.own {
            Ok(())
        } else {
            Err(Error::BackendChanged)
        }
    }
}

impl SecretStore for Resolved {
    fn kind(&self) -> BackendKind {
        self.own
    }
    fn state(&self) -> Result<BackendState> {
        self.check()?;
        self.inner.state()
    }
    fn set(&self, key: &SecretKey, value: &SecretString) -> Result<()> {
        self.check()?;
        self.inner.set(key, value)?;
        if self.own == BackendKind::Keychain {
            // The first successful write to the keychain: remember it for good, so a later switch
            // to the vault still removes these copies when their bookmark is deleted.
            if let Err(e) = self.store.mark_keychain_used() {
                // The write itself happened; failing it now would drop it from a caller's undo.
                eprintln!("nekoterm: could not record that the keychain holds passwords: {e}");
            }
            // A removal queued for this key must not take the password just saved.
            self.store.unqueue_keychain_purge(std::slice::from_ref(key));
        }
        Ok(())
    }
    fn get(&self, key: &SecretKey) -> Result<Option<SecretString>> {
        self.check()?;
        self.inner.get(key)
    }
    fn delete(&self, key: &SecretKey) -> Result<bool> {
        self.check()?;
        self.inner.delete(key)
    }
    fn in_database_vault(&self) -> Option<&crate::vault::Vault> {
        self.inner.in_database_vault()
    }
}

/// `Auto` with nothing resolved yet, and a vault is being created or written: the vault is where
/// secrets now live, so fix the choice **in the same transaction** as that write. Without this a
/// handle that fell back to the vault while the keychain was silent would leave the choice open
/// until some handle resolved again (the application keeps its first handle for the whole
/// process), and a keychain that answers at the next start would be chosen and the saved
/// passwords left behind in the vault.
pub(crate) fn pin_vault_if_unresolved(conn: &rusqlite::Connection) -> Result<bool> {
    let read = |key: &str| -> Result<Option<serde_json::Value>> {
        let raw: Option<String> = crate::theme::optional(conn.query_row(
            "SELECT value FROM settings WHERE key = ?1",
            [key],
            |r| r.get(0),
        ))?;
        Ok(raw.and_then(|r| serde_json::from_str(&r).ok()))
    };
    let choice: SecretBackendChoice = read("secret_backend")?
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    let resolved: Option<BackendKind> =
        read("secret_backend_resolved")?.and_then(|v| serde_json::from_value(v).ok());
    // Always: once the vault exists or is written to, it is where this profile's secrets live,
    // whatever a probe says (a slow keyring that answers later must not take over and leave the
    // saved passwords behind). `activation_pending` matters only while no vault exists.
    if choice == SecretBackendChoice::Auto && resolved.is_none() {
        conn.execute(
            "INSERT INTO settings(key, value, updated_at) VALUES ('secret_backend_resolved', ?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            rusqlite::params![
                serde_json::to_string(&BackendKind::Vault)?,
                crate::util::now_ms()
            ],
        )?;
        return Ok(true);
    }
    Ok(false)
}

/// Does this database already hold a vault: its metadata row, or any row in its secrets table?
fn vault_exists_on(conn: &rusqlite::Connection) -> Result<bool> {
    let meta: i64 = conn.query_row("SELECT COUNT(*) FROM vault_meta", [], |r| r.get(0))?;
    if meta > 0 {
        return Ok(true);
    }
    let any: i64 = conn.query_row("SELECT EXISTS(SELECT 1 FROM vault_secrets)", [], |r| {
        r.get(0)
    })?;
    Ok(any > 0)
}

/// What a move does with one secret that the source holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeyPlan {
    /// The target has none: copy it. The source copy goes only if it is proven to be this
    /// profile's (`delete_source`); an unproven one is left and counted.
    Copy { delete_source: bool },
    /// The copies differ and the source's is the one the binding vouches for: it replaces the
    /// target's stale copy, and the source copy goes.
    Replace,
    /// Both hold the same value and the source's is proven: the target's record is renewed and
    /// the source copy goes.
    DropSource,
    /// Both hold the same value but the source's is not proven to be this profile's: leave it.
    KeepUnproven,
    /// The copies differ and the binding does not single out the source's: nothing is touched.
    Differ,
}

/// The decision for one secret. `src_ok` / `tgt_ok`: the copy verifies under its own backend's
/// binding key for this profile's bookmark; `to_keychain`: the target is the (shared) system keychain. Pure.
pub(crate) fn plan_key(
    has_target: bool,
    equal: bool,
    src_ok: bool,
    tgt_ok: bool,
    to_keychain: bool,
) -> KeyPlan {
    if !has_target {
        return KeyPlan::Copy {
            delete_source: src_ok,
        };
    }
    if equal {
        return if src_ok {
            KeyPlan::DropSource
        } else {
            KeyPlan::KeepUnproven
        };
    }
    // The keychain names entries by bookmark id only, so an unproven copy there may be another
    // profile's: it is never overwritten. The vault belongs to this profile alone.
    if src_ok && !tgt_ok && !to_keychain {
        KeyPlan::Replace
    } else {
        KeyPlan::Differ
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MigrationReport {
    pub copied: usize,
    pub deleted_from_source: usize,
    /// Secrets whose copies in the two backends differ: left where they are, in both, because
    /// nothing says which is newer.
    pub differ: usize,
    /// Secrets that could not be shown to belong to this profile (no binding record, or one that
    /// does not verify): copied if the target lacked them, but the source copy is left, because
    /// another profile may own it.
    pub unproven: usize,
    /// Key passphrases kept in both places: a passphrase has no binding record to check it
    /// against, so a source copy of one is never deleted.
    pub no_record: usize,
    /// The chosen storage changed while the move ran: the copies were made but nothing was
    /// removed from the source.
    pub choice_changed: bool,
}

/// Per-backend counts for a group of extra named secrets (such as MCP server tokens).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ExtraSecretCounts {
    pub only_keychain: usize,
    pub only_vault: usize,
    pub both: usize,
}

impl ExtraSecretCounts {
    pub fn total(&self) -> usize {
        self.only_keychain + self.only_vault + self.both
    }
    pub fn is_held(&self) -> bool {
        self.total() > 0
    }
    /// How many entries in this group are held outside `target` (what a move to `target` brings over).
    pub fn outside(&self, target: BackendKind) -> usize {
        match target {
            BackendKind::Keychain => self.only_vault,
            BackendKind::Vault => self.only_keychain,
        }
    }
}

/// How many saved secrets (of the bookmarks) sit in each backend. A secret kept in both is
/// counted once, under `both`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SecretLocations {
    pub only_keychain: usize,
    pub only_vault: usize,
    pub both: usize,
    /// The profile's AI API key. Named, not counted as a bookmark password.
    pub ai_key: Held,
    /// The remembered sync passphrase. Named, not counted as a bookmark password.
    pub sync_passphrase: Held,
    /// Auth tokens for configured Streamable HTTP MCP servers, counted per backend so split
    /// tokens across backends never collapse into a misleading `Held::Both`.
    pub mcp_tokens: ExtraSecretCounts,
    /// API tokens for opt-in host discovery providers (Proxmox VE, NetBox), counted per backend.
    pub discovery_tokens: ExtraSecretCounts,
    /// Tokens of external password managers, counted per backend.
    pub external_tokens: ExtraSecretCounts,
}

/// Where one named secret (not a bookmark's) is held, by what each backend was asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Held {
    /// In neither backend that was looked at.
    #[default]
    Nowhere,
    OnlyKeychain,
    OnlyVault,
    Both,
}

impl Held {
    fn of(in_keychain: bool, in_vault: bool) -> Held {
        match (in_keychain, in_vault) {
            (true, true) => Held::Both,
            (true, false) => Held::OnlyKeychain,
            (false, true) => Held::OnlyVault,
            (false, false) => Held::Nowhere,
        }
    }
    /// Held somewhere, but not in `target`: what a move to `target` would bring over.
    pub fn outside(self, target: BackendKind) -> bool {
        matches!(
            (self, target),
            (Held::OnlyVault, BackendKind::Keychain) | (Held::OnlyKeychain, BackendKind::Vault)
        )
    }
    pub fn is_held(self) -> bool {
        self != Held::Nowhere
    }
}

/// Where one saved secret is, seen from the storage new secrets go to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretLocation {
    /// In the storage new secrets are saved to.
    Current,
    /// Not there, but in the other storage (a switch left it behind).
    OtherStore(BackendKind),
    /// Not in the current storage. The other one is the keychain, this profile has used it, and
    /// it was not asked (asking can wake it or ask the user to unlock it).
    OtherNotChecked(BackendKind),
    /// In no storage that was looked at.
    Nowhere,
}

impl SecretLocations {
    pub fn total(&self) -> usize {
        self.only_keychain + self.only_vault + self.both
    }
    pub fn in_keychain(&self) -> usize {
        self.only_keychain + self.both
    }
    pub fn in_vault(&self) -> usize {
        self.only_vault + self.both
    }
    /// How many are not in `target`: what a move to `target` would bring over.
    pub fn outside(&self, target: BackendKind) -> usize {
        match target {
            BackendKind::Keychain => self.only_vault,
            BackendKind::Vault => self.only_keychain,
        }
    }
}

/// Where each of `expected` is, given what each backend holds. Keys no bookmark owns are not
/// counted. Pure: names only, no values.
pub fn locate_secrets(
    expected: &[SecretKey],
    in_keychain: &std::collections::HashSet<SecretKey>,
    in_vault: &std::collections::HashSet<SecretKey>,
) -> SecretLocations {
    let mut seen = std::collections::HashSet::new();
    let mut out = SecretLocations::default();
    for k in expected {
        if !seen.insert(k) {
            continue;
        }
        match (in_keychain.contains(k), in_vault.contains(k)) {
            (true, true) => out.both += 1,
            (true, false) => out.only_keychain += 1,
            (false, true) => out.only_vault += 1,
            (false, false) => {}
        }
    }
    out
}

/// A keychain that is away or waiting for the user, as opposed to a refusal about one key.
fn keychain_error_is_transient(e: &Error) -> bool {
    matches!(
        e,
        Error::KeychainNotAnswering
            | Error::KeychainNotRunning
            | Error::KeychainCancelled
            | Error::KeychainStillWaiting
            | Error::KeychainUnavailable(_)
    )
}

const PENDING_SEP: char = '\u{1f}';

fn encode_pending(keys: &[SecretKey]) -> Vec<String> {
    keys.iter()
        .map(|k| format!("{}{PENDING_SEP}{}", k.owner, k.slot))
        .collect()
}

fn decode_pending(rows: &[String]) -> Vec<SecretKey> {
    rows.iter()
        .filter_map(|r| r.split_once(PENDING_SEP))
        .map(|(o, s)| SecretKey::new(o, s))
        .collect()
}
/// The keys kept per profile (the remembered sync passphrase, the AI key, MCP server tokens):
/// never bound to a bookmark destination, so there is no record of one and the only hint is that
/// the keychain was used.
fn is_profile_wide_key(key: &SecretKey) -> bool {
    key.owner == crate::sync::SYNC_SECRET_OWNER
        || key.owner == crate::binding::AI_META_OWNER
        || key.owner == crate::binding::MCP_META_OWNER
        || key.owner == crate::binding::DISCOVERY_META_OWNER
        || key.owner == crate::binding::EXT_SECRETS_META_OWNER
}

impl Store {
    /// Where one saved secret is, seen from the storage new secrets go to (`current`, the handle
    /// the application uses). Names only, never a value. The vault is read by name (it need not
    /// be unlocked). The keychain is asked only when it is `current` or the caller hands it over
    /// as `ask_keychain`; a profile that never used it is never asked (nothing can be there).
    /// When it may hold the secret but was not asked the answer says so
    /// ([`SecretLocation::OtherNotChecked`]) instead of guessing: for a key that has binding
    /// rows (a password) that needs a record that one was saved under it; the two profile-wide
    /// keys that never get one (the sync passphrase, the AI key) are pointed at whenever the
    /// profile used the keychain. A key passphrase has no record either, so it is reported as
    /// [`SecretLocation::Nowhere`] unless the keychain is asked (a documented limit).
    /// Blocking: call off the UI thread.
    pub fn secret_location(
        &self,
        key: &SecretKey,
        current: &dyn SecretStore,
        ask_keychain: Option<&dyn SecretStore>,
    ) -> Result<SecretLocation> {
        match current.kind() {
            BackendKind::Keychain => {
                if current.get(key)?.is_some() {
                    Ok(SecretLocation::Current)
                } else if self.vault().contains(key)? {
                    Ok(SecretLocation::OtherStore(BackendKind::Vault))
                } else {
                    Ok(SecretLocation::Nowhere)
                }
            }
            BackendKind::Vault => {
                if self.vault().contains(key)? {
                    return Ok(SecretLocation::Current);
                }
                if !self.keychain_used() {
                    return Ok(SecretLocation::Nowhere);
                }
                match ask_keychain {
                    // Not asked: a password needs a record that one was saved under it (it is
                    // not in the vault). The sync passphrase and the AI key are kept once per
                    // profile and have no record: they are pointed at. A key passphrase has
                    // neither, so it is never guessed at (a documented limit).
                    None if is_profile_wide_key(key) || self.has_binding(key)? => {
                        Ok(SecretLocation::OtherNotChecked(BackendKind::Keychain))
                    }
                    None => Ok(SecretLocation::Nowhere),
                    Some(kc) if kc.get(key)?.is_some() => {
                        Ok(SecretLocation::OtherStore(BackendKind::Keychain))
                    }
                    Some(_) => Ok(SecretLocation::Nowhere),
                }
            }
        }
    }

    /// Secret keys for MCP servers currently listed in machine-local `ui.mcp_servers`.
    fn mcp_server_token_keys(&self) -> Result<Vec<SecretKey>> {
        let settings = self.settings()?;
        let Some(raw) = settings
            .extra
            .get("ui.mcp_servers")
            .and_then(|v| v.as_str())
        else {
            return Ok(Vec::new());
        };
        let Ok(list) = serde_json::from_str::<Vec<serde_json::Value>>(raw) else {
            return Ok(Vec::new());
        };
        let profile = self.profile_id()?;
        let mut seen = std::collections::HashSet::new();
        let mut keys = Vec::new();
        for item in list {
            if let Some(id) = item.get("id").and_then(|v| v.as_str()) {
                if seen.insert(id.to_string()) {
                    if let Ok(key) = crate::binding::mcp_server_token_key_for(&profile, id) {
                        keys.push(key);
                    }
                }
            }
        }
        Ok(keys)
    }

    /// Secret keys for opt-in discovery providers (`proxmox`, `netbox`) in this profile.
    fn discovery_token_keys(&self) -> Result<Vec<SecretKey>> {
        let profile = self.profile_id()?;
        let mut keys = Vec::new();
        for provider in crate::binding::DISCOVERY_TOKEN_PROVIDERS {
            if let Ok(key) = crate::binding::discovery_token_key_for(&profile, provider) {
                keys.push(key);
            }
        }
        Ok(keys)
    }

    /// Secret keys for the external password manager tokens of this profile.
    fn ext_secret_token_keys(&self) -> Result<Vec<SecretKey>> {
        crate::ext_secrets::ExternalToken::ALL
            .iter()
            .map(|t| self.ext_secret_token_key(*t))
            .collect()
    }

    /// Where the bookmarks' saved secrets are. The vault is read by name only (it need not be
    /// unlocked). The keychain is asked only when `keychain` is given, one entry at a time (the
    /// caller decides whether this profile has used it at all, so a profile that never did is not
    /// made to wake or prompt the keychain). Values are never kept or shown.
    pub fn secret_locations(&self, keychain: Option<&dyn SecretStore>) -> Result<SecretLocations> {
        let mut expected = Vec::new();
        for b in self.list_bookmarks()? {
            expected.extend(secret_keys_for_bookmark(&b));
        }
        // The AI key, remembered sync passphrase, configured MCP server tokens, and discovery and
        // password manager tokens are kept per profile (their ids name the profile). They move with the passwords
        // but are named, not counted as bookmark passwords.
        let ai = self.ai_api_key_id()?;
        let sync = crate::sync::sync_passphrase_key(&self.profile_id()?);
        let mcp_keys = self.mcp_server_token_keys()?;
        let disc_keys = self.discovery_token_keys()?;
        let ext_keys = self.ext_secret_token_keys()?;
        let vault = self.vault();
        let mut in_vault: std::collections::HashSet<SecretKey> =
            vault.list_keys()?.into_iter().collect();
        for extra in [&ai, &sync]
            .into_iter()
            .chain(mcp_keys.iter())
            .chain(disc_keys.iter())
            .chain(ext_keys.iter())
        {
            if vault.contains(extra)? {
                in_vault.insert(extra.clone());
            }
        }
        let mut in_keychain = std::collections::HashSet::new();
        if let Some(kc) = keychain {
            for k in expected
                .iter()
                .chain([&ai, &sync])
                .chain(mcp_keys.iter())
                .chain(disc_keys.iter())
                .chain(ext_keys.iter())
            {
                if kc.get(k)?.is_some() {
                    in_keychain.insert(k.clone());
                }
            }
        }
        if !in_keychain.is_empty() {
            // Entries are really there: remember it (this finds leftovers of a profile that
            // switched before the record existed).
            self.mark_keychain_found();
        }
        let mut out = locate_secrets(&expected, &in_keychain, &in_vault);
        out.ai_key = Held::of(in_keychain.contains(&ai), in_vault.contains(&ai));
        out.sync_passphrase = Held::of(in_keychain.contains(&sync), in_vault.contains(&sync));
        let mut mcp_counts = ExtraSecretCounts::default();
        for k in &mcp_keys {
            match (in_keychain.contains(k), in_vault.contains(k)) {
                (true, true) => mcp_counts.both += 1,
                (true, false) => mcp_counts.only_keychain += 1,
                (false, true) => mcp_counts.only_vault += 1,
                (false, false) => {}
            }
        }
        out.mcp_tokens = mcp_counts;
        let mut ext_counts = ExtraSecretCounts::default();
        for k in &ext_keys {
            match (in_keychain.contains(k), in_vault.contains(k)) {
                (true, true) => ext_counts.both += 1,
                (true, false) => ext_counts.only_keychain += 1,
                (false, true) => ext_counts.only_vault += 1,
                (false, false) => {}
            }
        }
        out.external_tokens = ext_counts;
        let mut disc_counts = ExtraSecretCounts::default();
        for k in &disc_keys {
            match (in_keychain.contains(k), in_vault.contains(k)) {
                (true, true) => disc_counts.both += 1,
                (true, false) => disc_counts.only_keychain += 1,
                (false, true) => disc_counts.only_vault += 1,
                (false, false) => {}
            }
        }
        out.discovery_tokens = disc_counts;
        Ok(out)
    }

    /// Bring every saved secret into the `target` backend and remove the copies from the other
    /// one (`keychain` and `vault` are the two backends' handles). Only a secret that is missing
    /// from the target moves; a copy equal to the target's is simply dropped from the other
    /// backend; a secret whose two copies differ stays in both (nothing records which was saved
    /// last) and is counted in `differ`. The vault must be ready (`Error::VaultLocked`). The
    /// keychain has no non-prompting readiness check, so a keychain that fails or is cancelled
    /// aborts the move on its first error, and every copy is made before any is deleted.
    pub fn move_secrets_to(
        &self,
        target: BackendKind,
        keychain: &dyn SecretStore,
        vault: &dyn SecretStore,
    ) -> Result<MigrationReport> {
        let (to, from): (&dyn SecretStore, &dyn SecretStore) = match target {
            BackendKind::Keychain => (keychain, vault),
            BackendKind::Vault => (vault, keychain),
        };
        for s in [from, to] {
            if s.state()? != BackendState::Ready {
                return Err(Error::VaultLocked);
            }
        }
        // The storage choice as it was when the move began: if it is different before the
        // delete phase, the copies stay and nothing is removed.
        let before = self.backend_pointers()?;
        let wanted = || -> Result<bool> { Ok(self.backend_pointers()? == before) };
        let report = self.migrate_gated(from, to, true, Some(&wanted))?;
        let touched_keychain = match target {
            BackendKind::Keychain => report.copied > 0,
            BackendKind::Vault => {
                report.deleted_from_source + report.differ + report.unproven + report.no_record > 0
            }
        };
        if touched_keychain {
            self.mark_keychain_found();
        }
        Ok(report)
    }
}

impl Store {
    /// Resolve the configured backend (setting `secret_backend`) to a concrete
    /// one and return a handle for it.
    ///
    /// * `Vault`: the in-database vault (may be locked or not yet created).
    /// * `Keychain`: the OS keychain; an error if its probe fails the first time.
    /// * `Auto`: decided **once**: the first resolution probes the keychain and
    ///   persists the concrete choice in the machine-local setting
    ///   `secret_backend_resolved` (never exported or imported). Afterwards the
    ///   persisted backend is used without re-probing, so a transient keychain
    ///   failure cannot silently send new secrets to the vault and later reads to
    ///   the keychain: if the persisted backend is unavailable, operations fail
    ///   loudly. To switch, choose `Keychain` or `Vault` explicitly and run
    ///   [`Store::migrate_secrets`].
    ///
    /// Note: the `keyring` crate caches its one-time initialisation result for
    /// the lifetime of the process, so a keychain that failed to initialise
    /// stays failed until the application restarts.
    ///
    /// The probe talks to the OS and may prompt: call from a background thread. It is bounded
    /// (`keychain::PROBE_TIMEOUT`); a keychain that does not answer yields
    /// [`Error::KeychainNotAnswering`] (`Keychain` choice) or, in `Auto` mode, the vault, which is
    /// persisted once the vault is created or first written to (`Vault::init`, `Vault::set_on`:
    /// [`pin_vault_if_unresolved`], in the same transaction), whichever handle does it. A keychain
    /// that is alive but locked and whose unlock was cancelled or timed out gives
    /// [`Error::KeychainCancelled`] and decides nothing.
    pub fn secret_store(&self) -> Result<Arc<dyn SecretStore>> {
        self.secret_store_with_probe(&crate::keychain::Keychain::probe)
    }

    /// The handle the application gets from [`Store::secret_store`], around `inner` instead of
    /// the real keychain (for tests that must drive the wrapped handle without reaching the OS).
    /// The store's settings decide whether it is still current, as for the real one.
    #[doc(hidden)]
    pub fn wrap_secret_store_for_tests(&self, inner: Arc<dyn SecretStore>) -> Arc<dyn SecretStore> {
        Arc::new(Resolved {
            store: self.clone(),
            own: inner.kind(),
            inner,
        })
    }

    /// As [`Store::secret_store`] with a custom keychain probe (for tests).
    pub fn secret_store_with_probe(
        &self,
        probe: &dyn Fn() -> Result<()>,
    ) -> Result<Arc<dyn SecretStore>> {
        let mut s = self.settings()?;
        // `Auto`, nothing resolved, and a vault already exists: resolve to the vault and persist
        // that BEFORE any probe, so a keyring that answers now (or later in this run) cannot
        // take over from passwords already saved in the vault.
        if s.secret_backend == SecretBackendChoice::Auto && s.secret_backend_resolved.is_none() {
            let pinned = self.with_tx(|tx| {
                if vault_exists_on(tx)? {
                    return pin_vault_if_unresolved(tx);
                }
                Ok(false)
            })?;
            if pinned {
                self.notify(&crate::settings::SettingsChange {
                    keys: vec!["secret_backend_resolved".into()],
                });
                s = self.settings()?;
            }
        }
        let mut transient_vault = false;
        let resolved = match s.secret_backend {
            SecretBackendChoice::Vault => BackendKind::Vault,
            SecretBackendChoice::Keychain => {
                if s.secret_backend_resolved != Some(BackendKind::Keychain) {
                    probe()?;
                }
                BackendKind::Keychain
            }
            SecretBackendChoice::Auto => match s.secret_backend_resolved {
                Some(k) => k,
                None => match probe() {
                    Ok(()) => {
                        crate::keychain::set_not_running(false);
                        BackendKind::Keychain
                    }
                    // A keychain that hangs is not a reason to fix the choice for good: use the
                    // vault for now, but persist that only once the vault exists (and so may hold
                    // secrets), because a keychain that recovers later would otherwise take new
                    // secrets while the old ones sit in the vault.
                    // The same for a keychain that is not running (nothing owns its name on the
                    // bus; the probe never starts one): it may be started later.
                    // And for a keyring the bus can start on demand that did not start in time.
                    Err(Error::KeychainNotAnswering) => {
                        transient_vault = crate::keychain::activation_pending()
                            || matches!(self.vault().state(), Ok(BackendState::NotInitialised));
                        BackendKind::Vault
                    }
                    Err(Error::KeychainNotRunning) => {
                        crate::keychain::set_not_running(true);
                        transient_vault = crate::keychain::activation_pending()
                            || matches!(self.vault().state(), Ok(BackendState::NotInitialised));
                        BackendKind::Vault
                    }
                    // The service is alive but the user has not (or not yet) unlocked it: the
                    // choice is not made while an unlock is pending, and a cancel or a timeout
                    // fixes nothing for good (the question comes again next time) rather than
                    // quietly moving the user to the vault.
                    Err(e @ (Error::KeychainCancelled | Error::KeychainStillWaiting)) => {
                        return Err(e);
                    }
                    Err(_) => BackendKind::Vault,
                },
            },
        };
        // The keychain stopped answering earlier in this process: do not hand out a handle whose
        // every call would fail (or, for a persisted choice, was never probed).
        if resolved == BackendKind::Keychain && crate::keychain::not_answering() {
            return Err(Error::KeychainNotAnswering);
        }
        // The probe may have taken minutes (an unlock dialog): the user can have pinned the vault
        // or switched the choice meanwhile. Write the resolution only if both the choice and the
        // stored resolution are still what they were when the probe started, and decide that
        // inside the writing transaction; otherwise the probe's result is dropped and what is
        // stored wins.
        let mut resolved = resolved;
        if s.secret_backend_resolved != Some(resolved) && !transient_vault {
            let (choice0, resolved0) = (s.secret_backend, s.secret_backend_resolved);
            let mut stored = None;
            self.update_settings(|c| {
                stored = Some((c.secret_backend, c.secret_backend_resolved));
                if c.secret_backend == choice0 && c.secret_backend_resolved == resolved0 {
                    c.secret_backend_resolved = Some(resolved);
                }
            })?;
            if let Some((choice, res)) = stored {
                if (choice, res) != (choice0, resolved0) {
                    resolved = match choice {
                        SecretBackendChoice::Vault => BackendKind::Vault,
                        SecretBackendChoice::Keychain => BackendKind::Keychain,
                        SecretBackendChoice::Auto => res.unwrap_or(resolved),
                    };
                    if resolved == BackendKind::Keychain && crate::keychain::not_answering() {
                        return Err(Error::KeychainNotAnswering);
                    }
                }
            }
        }
        let inner: Arc<dyn SecretStore> = match resolved {
            BackendKind::Keychain => Arc::new(crate::keychain::Keychain::new()),
            BackendKind::Vault => Arc::new(self.vault()),
        };
        Ok(Arc::new(Resolved {
            store: self.clone(),
            own: resolved,
            inner,
        }))
    }

    /// May this profile have passwords in the OS keychain ([`crate::settings::keychain_seen`])?
    /// `true` also when that cannot be told: a purge that finds nothing is harmless, one skipped
    /// is not.
    pub fn keychain_used(&self) -> bool {
        self.settings()
            .map(|s| crate::settings::keychain_seen(&s))
            .unwrap_or(true)
    }

    /// Record that passwords really were written to the OS keychain (the latch; see
    /// `AppSettings::keychain_used`). Idempotent and cheap once set.
    pub(crate) fn mark_keychain_used(&self) -> Result<()> {
        if self.settings()?.keychain_used {
            return Ok(());
        }
        self.update_settings(|c| c.keychain_used = true)?;
        Ok(())
    }

    /// [`Store::mark_keychain_used`] where a failure must not turn into an error.
    fn mark_keychain_found(&self) {
        if let Err(e) = self.mark_keychain_used() {
            eprintln!("nekoterm: could not record that the keychain holds passwords: {e}");
        }
    }

    /// The keys whose keychain copies are waiting to be removed.
    pub fn keychain_purge_pending(&self) -> Vec<SecretKey> {
        self.settings()
            .map(|s| decode_pending(&s.keychain_purge_pending))
            .unwrap_or_default()
    }

    /// Change the pending list inside one settings transaction: the keys in `remove` leave it,
    /// those in `add` join it (no duplicates). Nothing else is touched, so a change made by
    /// another thread while a keychain call was running is not lost.
    fn edit_purge_pending(&self, remove: &[SecretKey], add: &[SecretKey]) -> Result<()> {
        if remove.is_empty() && add.is_empty() {
            return Ok(());
        }
        let (rm, ad) = (encode_pending(remove), encode_pending(add));
        self.update_settings(|c| {
            c.keychain_purge_pending.retain(|r| !rm.contains(r));
            for a in ad {
                if !c.keychain_purge_pending.contains(&a) {
                    c.keychain_purge_pending.push(a);
                }
            }
        })?;
        Ok(())
    }

    /// Put `keys` on the pending list without asking the keychain (for callers that must not
    /// wake it: the background auto-sync). Only when this profile may have keychain copies.
    pub fn queue_keychain_purge(&self, keys: &[SecretKey]) -> Result<()> {
        if keys.is_empty() || !self.keychain_used() {
            return Ok(());
        }
        // A key a binding row already covers was saved again (a bookmark that came back with its
        // old id): it is not ours to remove. A retarget forgets the row first, so it is queued.
        let queue: Vec<SecretKey> = keys
            .iter()
            .filter(|k| !self.in_use_in_keychain(k).unwrap_or(false))
            .cloned()
            .collect();
        self.edit_purge_pending(&[], &queue)
    }

    /// Does a binding row exist for `k`? (Every save writes one.)
    fn has_binding(&self, k: &SecretKey) -> Result<bool> {
        Ok(!self.keys_with_binding(std::slice::from_ref(k))?.is_empty())
    }

    /// Is the keychain where `k` is in use now: the keychain is the backend and a binding row
    /// covers it? A row written by a vault save says nothing about the keychain copy.
    fn in_use_in_keychain(&self, k: &SecretKey) -> Result<bool> {
        let (choice, resolved) = self.backend_pointers()?;
        if choice != SecretBackendChoice::Keychain && resolved != Some(BackendKind::Keychain) {
            return Ok(false);
        }
        self.has_binding(k)
    }

    /// A secret was saved under `key` through a handle that is not necessarily the keychain
    /// (the keychain handle unqueues by itself): unqueue only when the keychain is the backend,
    /// because a save to the vault leaves the old keychain copy to be removed.
    pub(crate) fn unqueue_after_save(&self, key: &SecretKey) {
        let keychain = match self.backend_pointers() {
            Ok((choice, resolved)) => {
                choice == SecretBackendChoice::Keychain || resolved == Some(BackendKind::Keychain)
            }
            Err(_) => true,
        };
        if keychain {
            self.unqueue_keychain_purge(std::slice::from_ref(key));
        }
    }

    /// Give up on the pending removals (the copies stay in the keychain until removed there): for
    /// a keychain that is gone for good.
    pub fn forget_keychain_purge(&self) -> Result<()> {
        self.update_settings(|c| c.keychain_purge_pending.clear())?;
        Ok(())
    }

    /// A secret was saved under `keys` again: a removal queued for them must never take it. The
    /// one place every save passes through calls this; a failure is logged, not returned (the
    /// save happened).
    pub(crate) fn unqueue_keychain_purge(&self, keys: &[SecretKey]) {
        match self.settings() {
            Ok(s) if s.keychain_purge_pending.is_empty() => {}
            _ => {
                if let Err(e) = self.edit_purge_pending(keys, &[]) {
                    eprintln!("nekoterm: could not update the pending keychain removals: {e}");
                }
            }
        }
    }

    /// The keys of deleted bookmarks to take out of the keychain, for a delete report: every key
    /// while the keychain is the current backend (as always), otherwise only those this profile
    /// proved it owns (they had a binding record), because the keychain is shared by name and a
    /// copy another profile saved is not ours to delete.
    pub fn keychain_keys_of_deleted(
        &self,
        all: &[SecretKey],
        proven: &[SecretKey],
    ) -> Vec<SecretKey> {
        match self.backend_pointers() {
            Ok((_, Some(BackendKind::Keychain))) => all.to_vec(),
            _ => proven.to_vec(),
        }
    }

    /// Is the OS keychain the current backend? (What [`Store::keychain_keys_of_deleted`] goes by.)
    pub fn keychain_is_current_backend(&self) -> bool {
        matches!(
            self.backend_pointers(),
            Ok((_, Some(BackendKind::Keychain)))
        )
    }

    /// Delete `keys` from the OS keychain, whichever backend is current, when this profile may
    /// have copies there; together with the keys still pending from earlier (except those saved
    /// again since). The keychain handle is obtained here, not through [`Store::secret_store`]:
    /// after a switch to the vault that handle is the vault and the copies would stay forever.
    /// Keys are deleted one by one; a key that failed stays pending, the others go. A keychain
    /// that is not running, not answering or cancelled stops the run (nothing more is asked of
    /// it) and is not an error. Another failure is returned only when it is for a key of this
    /// call, so a key that can never be deleted does not warn at every later delete. Call from a
    /// background thread (the keychain may block or prompt) and never inside `with_conn`.
    pub fn purge_keychain_keys(&self, keys: &[SecretKey]) -> Result<()> {
        let mut attempt: Vec<SecretKey> = self.keychain_purge_pending();
        for k in keys {
            if !attempt.contains(k) {
                attempt.push(k.clone());
            }
        }
        if attempt.is_empty() || !self.keychain_used() {
            return Ok(());
        }
        let injected = self
            .inner
            .keychain_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let kc: Arc<dyn SecretStore> =
            injected.unwrap_or_else(|| Arc::new(crate::keychain::Keychain::new()));
        let (mut done, mut failed) = (Vec::new(), Vec::new());
        let (mut hard, mut stop) = (None, false);
        for k in attempt {
            if stop {
                failed.push(k);
                continue;
            }
            if !keys.contains(&k) {
                // A pending key is ours to remove only while no password was saved to the
                // keychain under it again: a save takes it off the list (the only sign for a
                // passphrase) and writes a binding row (a second guard). Looked at right before
                // its delete; a save that lands between this look and the delete still loses its
                // password (the keychain offers no compare-and-delete), a window of one call. A
                // read error keeps the key pending without touching the keychain.
                if !self.keychain_purge_pending().contains(&k) {
                    continue;
                }
                match self.in_use_in_keychain(&k) {
                    Ok(false) => {}
                    Ok(true) => {
                        done.push(k);
                        continue;
                    }
                    Err(_) => {
                        failed.push(k);
                        continue;
                    }
                }
            }
            match kc.delete(&k) {
                Ok(_) => done.push(k),
                Err(e) => {
                    if keychain_error_is_transient(&e) {
                        stop = true;
                    } else if hard.is_none() && keys.contains(&k) {
                        hard = Some(e);
                    }
                    failed.push(k);
                }
            }
        }
        // Only a failed key of this call needs adding: a pending one is on the list already, or
        // a save took it off during the run and it must not come back.
        failed.retain(|k| keys.contains(k) && !self.in_use_in_keychain(k).unwrap_or(false));
        self.edit_purge_pending(&done, &failed)?;
        hard.map_or(Ok(()), Err)
    }

    /// Try the pending keychain removals again; returns how many are still pending.
    pub fn retry_keychain_purge(&self) -> Result<usize> {
        self.purge_keychain_keys(&[])?;
        Ok(self.keychain_purge_pending().len())
    }

    /// Of `keys`, those with a binding record: what this profile proved it saved.
    pub fn keys_with_binding(&self, keys: &[SecretKey]) -> Result<Vec<SecretKey>> {
        self.with_conn(|c| {
            let mut out = Vec::new();
            for k in keys {
                let has: bool = c.query_row(
                    "SELECT EXISTS(SELECT 1 FROM secret_bindings WHERE owner = ?1 AND slot = ?2)",
                    [&k.owner, &k.slot],
                    |r| r.get(0),
                )?;
                if has {
                    out.push(k.clone());
                }
            }
            Ok(out)
        })
    }
    /// Use `keychain` instead of the real OS keychain in [`Store::purge_keychain_keys`] (tests).
    #[doc(hidden)]
    pub fn set_keychain_for_tests(&self, keychain: Arc<dyn SecretStore>) {
        *self
            .inner
            .keychain_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(keychain);
    }
    /// May saved secrets already live in the system keychain? `true` also when that cannot be
    /// told (a database error): advice to switch to the vault is only safe when this is `false`,
    /// because switching splits the passwords between the two.
    pub fn secrets_may_be_in_keychain(&self) -> bool {
        self.keychain_used()
    }

    /// Automatic choice, still open, and the keychain is not answering, not running, or still
    /// activating in this process: the built-in vault is being used for now.
    pub fn auto_choice_waiting_for_keychain(&self) -> bool {
        matches!(
            self.backend_pointers(),
            Ok((SecretBackendChoice::Auto, None))
        ) && (crate::keychain::not_answering()
            || crate::keychain::activation_pending()
            || crate::keychain::not_running())
    }

    /// True when `Auto` is still unresolved (`secret_backend_resolved == None`), meaning any `Vault`
    /// fallback handle returned for it is transient and must not be permanently cached.
    pub fn is_transient_vault(&self) -> bool {
        matches!(
            self.backend_pointers(),
            Ok((SecretBackendChoice::Auto, None))
        )
    }

    /// Whether a handle resolved for `own` is still for the storage chosen in Settings. For a
    /// caller that caches the handle: `kind()` does not check this, every other call does. When
    /// the answer cannot be read (or the connection is held by this thread) it says "still
    /// current" and leaves the decision to the handle's own check on its next call.
    pub fn secret_handle_current(&self, own: BackendKind) -> bool {
        if store_lock_held() {
            return true;
        }
        match self.backend_pointers() {
            Ok((SecretBackendChoice::Vault, _)) => own == BackendKind::Vault,
            Ok((SecretBackendChoice::Keychain, _)) => own == BackendKind::Keychain,
            Ok((SecretBackendChoice::Auto, resolved)) => resolved.is_none_or(|r| r == own),
            Err(_) => true,
        }
    }

    /// The configured choice and the persisted resolution, read cheaply.
    pub(crate) fn backend_pointers(&self) -> Result<(SecretBackendChoice, Option<BackendKind>)> {
        self.with_conn(|c| {
            let read = |key: &str| -> Result<Option<serde_json::Value>> {
                let raw: Option<String> = crate::theme::optional(c.query_row(
                    "SELECT value FROM settings WHERE key = ?1",
                    [key],
                    |r| r.get(0),
                ))?;
                Ok(raw.and_then(|r| serde_json::from_str(&r).ok()))
            };
            let choice = read("secret_backend")?
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default();
            let resolved =
                read("secret_backend_resolved")?.and_then(|v| serde_json::from_value(v).ok());
            Ok((choice, resolved))
        })
    }

    /// Does the copy of `key` in `st` verify under that backend's binding key for this profile's
    /// bookmark? `false` when it cannot be shown (no such bookmark, a slot with no binding such
    /// as a key passphrase, no record, a digest that does not match).
    fn verified(&self, st: &dyn SecretStore, key: &SecretKey) -> Result<bool> {
        let Ok(b) = self.get_bookmark(&key.owner) else {
            return Ok(false);
        };
        if crate::binding::binding_for(&b, key).is_none() {
            return Ok(false);
        }
        Ok(matches!(
            self.read_secret(st, key, Some(&b))?,
            crate::binding::SecretRead::Value(_)
        ))
    }

    /// Copy every secret of every bookmark from `from`
    /// to `to`; with `delete_source`, remove them from `from` afterwards, only
    /// once all copies succeeded. Use after changing `secret_backend`.
    pub fn migrate_secrets(
        &self,
        from: &dyn SecretStore,
        to: &dyn SecretStore,
        delete_source: bool,
    ) -> Result<MigrationReport> {
        self.migrate_gated(from, to, delete_source, None)
    }

    /// [`Store::migrate_secrets`] with a last look before the delete phase: `still_wanted` says
    /// whether the move is still what the settings ask for; if not, nothing is removed.
    pub(crate) fn migrate_gated(
        &self,
        from: &dyn SecretStore,
        to: &dyn SecretStore,
        delete_source: bool,
        still_wanted: Option<&dyn Fn() -> Result<bool>>,
    ) -> Result<MigrationReport> {
        for s in [from, to] {
            if s.state()? != BackendState::Ready {
                return Err(Error::VaultLocked);
            }
        }
        // One saver or mover at a time: see `Inner::secret_lock`.
        let _guard = self
            .inner
            .secret_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut keys: Vec<SecretKey> = Vec::new();
        for b in self.list_bookmarks()? {
            keys.extend(secret_keys_for_bookmark(&b));
        }
        let mut copied = Vec::new();
        // The digest key travels with the secrets when the target has none. A key the target
        // already has is kept (it vouches for entries there); the migrated secrets are then
        // re-vouched under it, but only those whose digest was proven under the source's key.
        let (src_key, tgt_key) = crate::binding::carry_binding_key(self, from, to)?;
        let same_key = match (&src_key, &tgt_key) {
            (Some(a), Some(b)) => a[..] == b[..],
            _ => false,
        };
        let mut bound_keys: Vec<SecretKey> = Vec::new();
        let mut to_rebind: Vec<(SecretKey, SecretString)> = Vec::new();
        // Written to the target, left in the source for lack of proof, copies that differ.
        let mut written = 0usize;
        let mut differ = 0usize;
        let mut unproven = 0usize;
        let mut no_record = 0usize;
        for k in keys {
            let Some(v) = from.get(&k)? else { continue };
            if k.slot != slots::PASSPHRASE {
                bound_keys.push(k.clone());
            }
            // Keychain entries are keyed by bookmark id only, so a second profile that imported
            // the same bookmarks sees this one's entries (and the other way round). A source copy
            // is this profile's only if it verifies under this profile's binding key.
            let src_ok = self.verified(from, &k)?;
            let found = to.get(&k)?;
            let (equal, tgt_ok) = match &found {
                Some(t) => (*t == v, self.verified(to, &k)?),
                None => (false, false),
            };
            let plan = plan_key(
                found.is_some(),
                equal,
                src_ok,
                tgt_ok,
                to.kind() == BackendKind::Keychain,
            );
            // The record the source's digest made is under the source's key.
            let revouch = src_ok && !same_key;
            match plan {
                KeyPlan::Differ => {
                    differ += 1;
                    continue;
                }
                KeyPlan::KeepUnproven => {
                    if k.slot == slots::PASSPHRASE {
                        no_record += 1
                    } else {
                        unproven += 1
                    }
                    continue;
                }
                KeyPlan::Copy { delete_source } => {
                    put_checked(to, &k, &v)?;
                    written += 1;
                    if revouch && tgt_key.is_some() {
                        to_rebind.push((k.clone(), v));
                    }
                    if !delete_source {
                        if k.slot == slots::PASSPHRASE {
                            no_record += 1
                        } else {
                            unproven += 1
                        }
                        continue;
                    }
                }
                KeyPlan::Replace => {
                    put_checked(to, &k, &v)?;
                    written += 1;
                    if revouch && tgt_key.is_some() {
                        to_rebind.push((k.clone(), v));
                    }
                }
                KeyPlan::DropSource => {
                    if revouch && tgt_key.is_some() {
                        to_rebind.push((k.clone(), v));
                    }
                }
            }
            copied.push(k);
        }
        let ai_key_id = self.ai_api_key_id()?;
        let mut ai_copied = false;
        if let Some(v) = from.get(&ai_key_id)? {
            match to.get(&ai_key_id)? {
                Some(t) if t != v => differ += 1,
                Some(_) => ai_copied = true,
                None => {
                    put_checked(to, &ai_key_id, &v)?;
                    written += 1;
                    ai_copied = true;
                }
            }
        }
        let sync_key_id = crate::sync::sync_passphrase_key(&self.profile_id()?);
        let mut sync_copied = false;
        if let Some(v) = from.get(&sync_key_id)? {
            match to.get(&sync_key_id)? {
                Some(t) if t != v => differ += 1,
                Some(_) => sync_copied = true,
                None => {
                    put_checked(to, &sync_key_id, &v)?;
                    written += 1;
                    sync_copied = true;
                }
            }
        }
        let mcp_key_ids = self.mcp_server_token_keys()?;
        let mut mcp_copied = Vec::new();
        for mcp_key_id in &mcp_key_ids {
            if let Some(v) = from.get(mcp_key_id)? {
                match to.get(mcp_key_id)? {
                    Some(t) if t != v => differ += 1,
                    Some(_) => mcp_copied.push(mcp_key_id.clone()),
                    None => {
                        put_checked(to, mcp_key_id, &v)?;
                        written += 1;
                        mcp_copied.push(mcp_key_id.clone());
                    }
                }
            }
        }
        // Discovery and password manager tokens move the same way.
        let mut disc_key_ids = self.discovery_token_keys()?;
        disc_key_ids.extend(self.ext_secret_token_keys()?);
        let mut disc_copied = Vec::new();
        for disc_key_id in &disc_key_ids {
            if let Some(v) = from.get(disc_key_id)? {
                match to.get(disc_key_id)? {
                    Some(t) if t != v => differ += 1,
                    Some(_) => disc_copied.push(disc_key_id.clone()),
                    None => {
                        put_checked(to, disc_key_id, &v)?;
                        written += 1;
                        disc_copied.push(disc_key_id.clone());
                    }
                }
            }
        }
        let still_wanted_ok = match still_wanted {
            Some(f) => f()?,
            None => true,
        };
        let mut report = MigrationReport {
            copied: written,
            deleted_from_source: 0,
            differ,
            unproven,
            no_record,
            choice_changed: !still_wanted_ok,
        };
        if still_wanted_ok && !to_rebind.is_empty() {
            if let Some(tk) = &tgt_key {
                warm_resolver();
                self.with_tx(|tx| {
                    for (k, v) in &to_rebind {
                        if let Some(b) = crate::bookmarks::get_raw(tx, &k.owner)? {
                            crate::binding::bind_on(tx, &b, k, v, tk)?;
                        }
                    }
                    Ok(())
                })?;
            }
        }
        let delete_source = delete_source && still_wanted_ok;
        if delete_source {
            for k in &copied {
                if from.delete(k)? {
                    report.deleted_from_source += 1;
                }
            }
            if ai_copied && from.kind() != to.kind() && from.delete(&ai_key_id)? {
                report.deleted_from_source += 1;
            }
            if sync_copied && from.kind() != to.kind() && from.delete(&sync_key_id)? {
                report.deleted_from_source += 1;
            }
            for mcp_key_id in &mcp_copied {
                if from.kind() != to.kind() && from.delete(mcp_key_id)? {
                    report.deleted_from_source += 1;
                }
            }
            for disc_key_id in &disc_copied {
                if from.kind() != to.kind() && from.delete(disc_key_id)? {
                    report.deleted_from_source += 1;
                }
            }
            // The source's key goes only when nothing bound is left there that it vouches for,
            // and only when the source is not the same kind of store as the target (the same
            // keychain would lose the key the target now relies on).
            let mut left = false;
            for k in &bound_keys {
                if from.get(k)?.is_some() {
                    left = true;
                }
            }
            if !left && from.kind() != to.kind() {
                from.delete(&self.binding_key_id()?)?;
            }
        }
        Ok(report)
    }
}

/// Write `value` and read it back: a target that did not keep exactly this value is an error
/// before anything is deleted from the source.
fn put_checked(to: &dyn SecretStore, key: &SecretKey, value: &SecretString) -> Result<()> {
    to.set(key, value)?;
    match to.get(key)? {
        Some(back) if back.expose() == value.expose() => Ok(()),
        _ => Err(Error::Keychain(
            "the copy could not be read back; nothing was removed".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_key_covers_every_case() {
        use KeyPlan::*;
        // (has_target, equal, src_ok, tgt_ok, to_keychain)
        assert_eq!(
            plan_key(false, false, true, false, false),
            Copy {
                delete_source: true
            }
        );
        assert_eq!(
            plan_key(false, false, false, false, true),
            Copy {
                delete_source: false
            }
        );
        assert_eq!(plan_key(true, true, true, false, false), DropSource);
        assert_eq!(plan_key(true, true, true, true, true), DropSource);
        assert_eq!(plan_key(true, true, false, true, false), KeepUnproven);
        assert_eq!(plan_key(true, false, true, false, false), Replace);
        // Into the shared keychain an unproven target is never overwritten.
        assert_eq!(plan_key(true, false, true, false, true), Differ);
        assert_eq!(plan_key(true, false, true, true, false), Differ);
        assert_eq!(plan_key(true, false, false, true, false), Differ);
        assert_eq!(plan_key(true, false, false, false, false), Differ);
    }
    #[test]
    fn debug_never_shows_the_secret() {
        let s = SecretString::new("hunter2-very-secret");
        assert!(!format!("{s:?}").contains("hunter2"));
        assert!(!format!("{:#?}", Some(&s)).contains("hunter2"));
        assert_eq!(s.expose(), "hunter2-very-secret");
    }

    #[test]
    fn keys_for_bookmark_follow_hop_ids_not_positions() {
        use crate::model::{InlineHost, SshSession};
        let hop = |id: &str| {
            JumpHost::Inline(InlineHost {
                id: id.into(),
                host: "h".into(),
                port: 22,
                username: String::new(),
                auth_order: vec![],
                key_path: None,
                use_agent: true,
                extra: Default::default(),
            })
        };
        let mut b = Bookmark::ssh("t", "h", "u");
        b.id = "b".into();
        b.session = Session::Ssh(SshSession {
            host: "h".into(),
            jump_chain: vec![
                hop("x1"),
                JumpHost::Bookmark {
                    bookmark_id: "o".into(),
                },
                hop("x2"),
            ],
            ..Default::default()
        });
        let keys: Vec<String> = secret_keys_for_bookmark(&b)
            .into_iter()
            .map(|k| k.slot)
            .collect();
        assert!(keys.contains(&"hop.x1.password".to_string()));
        assert!(keys.contains(&"hop.x2.passphrase".to_string()));
        assert!(!keys.iter().any(|k| k == "hop.0.password"));
        b.session = Session::Ssh(SshSession {
            host: "h".into(),
            jump_chain: vec![hop("x2"), hop("x1")],
            ..Default::default()
        });
        let reordered: Vec<String> = secret_keys_for_bookmark(&b)
            .into_iter()
            .map(|k| k.slot)
            .collect();
        assert!(
            reordered.contains(&"hop.x1.password".to_string()),
            "same ids after reordering"
        );
    }

    fn ssh_with(f: impl FnOnce(&mut crate::model::SshSession)) -> Bookmark {
        let mut b = Bookmark::ssh("t", "Host.Example", "alice");
        b.id = "b".into();
        if let Session::Ssh(s) = &mut b.session {
            f(s);
        }
        b
    }

    #[test]
    fn secrets_are_bound_to_their_destination() {
        use crate::model::{InlineHost, Proxy};
        let hop = |id: &str, host: &str, port: u16| {
            JumpHost::Inline(InlineHost {
                id: id.into(),
                host: host.into(),
                port,
                username: "u".into(),
                auth_order: vec![],
                key_path: None,
                use_agent: true,
                extra: Default::default(),
            })
        };
        let socks = |host: &str| {
            Some(Proxy::Socks5 {
                host: host.into(),
                port: 1080,
                username: Some("pu".into()),
            })
        };
        let old = ssh_with(|s| {
            s.proxy = socks("p1");
            s.jump_chain = vec![hop("h1", "a", 22), hop("h2", "b", 22)];
        });
        // Nothing relevant changed (host case and a title edit do not count).
        let mut same = old.clone();
        same.title = "renamed".into();
        if let Session::Ssh(s) = &mut same.session {
            s.host = "HOST.example".into();
        }
        assert!(unbound_secret_keys(&old, &same).is_empty());
        // Host, port or user: the bookmark password goes, the passphrase stays.
        for edit in [0, 1, 2] {
            let mut n = old.clone();
            if let Session::Ssh(s) = &mut n.session {
                match edit {
                    0 => s.host = "evil.example".into(),
                    1 => s.port = 2222,
                    _ => s.username = "root".into(),
                }
            }
            assert_eq!(
                unbound_secret_keys(&old, &n),
                vec![SecretKey::password("b")],
                "edit {edit}"
            );
        }
        // Proxy moved or removed or turned into a command.
        for p in [
            socks("p2"),
            None,
            Some(Proxy::Command {
                command: "nc".into(),
            }),
        ] {
            let mut n = old.clone();
            if let Session::Ssh(s) = &mut n.session {
                s.proxy = p;
            }
            assert_eq!(
                unbound_secret_keys(&old, &n),
                vec![SecretKey::proxy_password("b")]
            );
        }
        // Hop h1 retargeted (same id!), h2 removed.
        let mut n = old.clone();
        if let Session::Ssh(s) = &mut n.session {
            s.jump_chain = vec![hop("h1", "elsewhere", 22)];
        }
        let got = unbound_secret_keys(&old, &n);
        assert!(got.contains(&SecretKey::new("b", "hop.h1.password")));
        assert!(!got.contains(&SecretKey::new("b", "hop.h1.passphrase")));
        assert!(
            got.contains(&SecretKey::new("b", "hop.h2.password"))
                && got.contains(&SecretKey::new("b", "hop.h2.passphrase"))
        );
        // Leaving SSH drops everything.
        let mut l = old.clone();
        l.session = Session::Local(Default::default());
        assert_eq!(
            unbound_secret_keys(&old, &l),
            secret_keys_for_bookmark(&old)
        );
    }

    #[derive(Debug, Default)]
    struct MockKeychainStore {
        map: std::sync::Mutex<std::collections::HashMap<SecretKey, SecretString>>,
    }

    impl SecretStore for MockKeychainStore {
        fn kind(&self) -> BackendKind {
            BackendKind::Keychain
        }
        fn state(&self) -> Result<BackendState> {
            Ok(BackendState::Ready)
        }
        fn set(&self, key: &SecretKey, value: &SecretString) -> Result<()> {
            self.map.lock().unwrap().insert(key.clone(), value.clone());
            Ok(())
        }
        fn get(&self, key: &SecretKey) -> Result<Option<SecretString>> {
            Ok(self.map.lock().unwrap().get(key).cloned())
        }
        fn delete(&self, key: &SecretKey) -> Result<bool> {
            Ok(self.map.lock().unwrap().remove(key).is_some())
        }
    }

    #[test]
    fn migrate_secrets_moves_ai_api_key_between_backends() {
        let s = Store::open_in_memory().expect("store");
        let vault = s
            .vault()
            .with_params(crate::crypto::KdfParams::weak_for_tests());
        vault.init("pw").expect("init");
        s.save_ai_api_key(&vault, &SecretString::new("sk-migrate-123"))
            .expect("save ai key");

        let target = MockKeychainStore::default();
        let report = s.migrate_secrets(&vault, &target, true).expect("migrate");
        assert_eq!((report.copied, report.deleted_from_source), (1, 1));
        assert!(
            s.lease_ai_api_key(&vault).expect("lease src").is_none(),
            "AI key should be removed from source when delete_source = true"
        );
        let tgt_lease = s
            .lease_ai_api_key(&target)
            .expect("lease tgt")
            .expect("AI key present in target");
        assert_eq!(
            tgt_lease.with(|v| v.as_str().to_string()).as_deref(),
            Some("sk-migrate-123")
        );

        // Same-kind migration must not delete the source key.
        let same_kind = MockKeychainStore::default();
        let same_report = s
            .migrate_secrets(&target, &same_kind, true)
            .expect("same-kind migrate");
        assert_eq!(
            (same_report.copied, same_report.deleted_from_source),
            (1, 0)
        );
        assert!(s
            .lease_ai_api_key(&target)
            .expect("still in target")
            .is_some());
        assert!(s
            .lease_ai_api_key(&same_kind)
            .expect("also in same_kind")
            .is_some());
    }

    #[test]
    fn migrate_secrets_moves_and_locates_mcp_server_tokens() {
        let s = Store::open_in_memory().expect("store");
        let vault = s
            .vault()
            .with_params(crate::crypto::KdfParams::weak_for_tests());
        vault.init("pw").expect("init");
        s.update_settings(|cfg| {
            cfg.extra.insert(
                "ui.mcp_servers".into(),
                serde_json::Value::String(
                    r#"[{"id":"http-srv-1","name":"Remote"},{"id":"http-srv-2","name":"Second"}]"#
                        .into(),
                ),
            );
        })
        .expect("settings");
        s.save_mcp_server_token(&vault, "http-srv-1", &SecretString::new("mcp-tok-1"))
            .expect("save mcp token");

        let target = MockKeychainStore::default();
        let before = s.secret_locations(Some(&target)).expect("locations before");
        assert_eq!(
            before.mcp_tokens,
            ExtraSecretCounts {
                only_keychain: 0,
                only_vault: 1,
                both: 0,
            }
        );

        let report = s.migrate_secrets(&vault, &target, true).expect("migrate");
        assert_eq!((report.copied, report.deleted_from_source), (1, 1));
        assert!(s
            .lease_mcp_server_token(&vault, "http-srv-1")
            .expect("src")
            .is_none());
        let tgt_lease = s
            .lease_mcp_server_token(&target, "http-srv-1")
            .expect("tgt")
            .expect("present in target");
        assert_eq!(
            tgt_lease.with(|v| v.as_str().to_string()).as_deref(),
            Some("mcp-tok-1")
        );

        let after = s.secret_locations(Some(&target)).expect("locations after");
        assert_eq!(
            after.mcp_tokens,
            ExtraSecretCounts {
                only_keychain: 1,
                only_vault: 0,
                both: 0,
            }
        );

        // Split tokens: server 1 only in Keychain, server 2 only in Vault. Both backends see 1 outside.
        s.save_mcp_server_token(&vault, "http-srv-2", &SecretString::new("mcp-tok-2"))
            .expect("save second token in vault");
        let split = s.secret_locations(Some(&target)).expect("split locations");
        assert_eq!(
            split.mcp_tokens,
            ExtraSecretCounts {
                only_keychain: 1,
                only_vault: 1,
                both: 0,
            }
        );
        assert_eq!(split.mcp_tokens.outside(BackendKind::Vault), 1);
        assert_eq!(split.mcp_tokens.outside(BackendKind::Keychain), 1);
    }

    #[test]
    fn migrate_secrets_moves_and_locates_discovery_tokens() {
        let s = Store::open_in_memory().expect("store");
        let vault = s
            .vault()
            .with_params(crate::crypto::KdfParams::weak_for_tests());
        vault.init("pw").expect("init");
        s.save_discovery_token(&vault, "proxmox", &SecretString::new("root@pam!t=sec1"))
            .expect("save proxmox");
        s.save_discovery_token(&vault, "netbox", &SecretString::new("nbt_sec2"))
            .expect("save netbox");

        let target = MockKeychainStore::default();
        let before = s.secret_locations(Some(&target)).expect("before");
        assert_eq!(
            before.discovery_tokens,
            ExtraSecretCounts {
                only_keychain: 0,
                only_vault: 2,
                both: 0,
            }
        );

        let report = s.migrate_secrets(&vault, &target, true).expect("migrate");
        assert_eq!((report.copied, report.deleted_from_source), (2, 2));
        assert!(s
            .lease_discovery_token(&vault, "proxmox")
            .expect("src")
            .is_none());
        let pve = s
            .lease_discovery_token(&target, "proxmox")
            .expect("tgt")
            .expect("present");
        assert_eq!(
            pve.with(|v| v.as_str().to_string()).as_deref(),
            Some("root@pam!t=sec1")
        );

        let after = s.secret_locations(Some(&target)).expect("after");
        assert_eq!(
            after.discovery_tokens,
            ExtraSecretCounts {
                only_keychain: 2,
                only_vault: 0,
                both: 0,
            }
        );

        // secret_location treats meta:discovery as a profile-wide key (parity with AI/MCP).
        let pve_key = s.discovery_token_key("proxmox").expect("key");
        assert_eq!(
            s.secret_location(&pve_key, &vault, None).expect("loc"),
            SecretLocation::OtherNotChecked(BackendKind::Keychain)
        );
        assert_eq!(
            s.secret_location(&pve_key, &vault, Some(&target))
                .expect("loc checked"),
            SecretLocation::OtherStore(BackendKind::Keychain)
        );
    }

    #[test]
    fn migrate_secrets_moves_and_locates_password_manager_tokens() {
        use crate::ext_secrets::ExternalToken;
        let s = Store::open_in_memory().expect("store");
        let vault = s
            .vault()
            .with_params(crate::crypto::KdfParams::weak_for_tests());
        vault.init("pw").expect("init");
        let server = crate::ext_secrets::VaultServer::new("https://v.example", "").expect("server");
        s.save_vault_token(&vault, &server, &SecretString::new("tok"))
            .expect("save");
        for t in [
            ExternalToken::BitwardenSession,
            ExternalToken::KeePassXcPassword,
        ] {
            s.save_ext_secret_token(&vault, t, &SecretString::new(t.name()))
                .expect("save");
        }
        let target = MockKeychainStore::default();
        let before = s.secret_locations(Some(&target)).expect("before");
        assert_eq!(before.external_tokens.only_vault, 3);
        let report = s.move_secrets_to(BackendKind::Keychain, &target, &vault);
        let report = report.expect("move");
        assert_eq!((report.copied, report.deleted_from_source), (3, 3));
        let after = s.secret_locations(Some(&target)).expect("after");
        assert_eq!((after.external_tokens.only_keychain, after.total()), (3, 0));
        let key = s
            .ext_secret_token_key(ExternalToken::VaultToken)
            .expect("key");
        assert_eq!(
            s.secret_location(&key, &vault, None).expect("loc"),
            SecretLocation::OtherNotChecked(BackendKind::Keychain)
        );
        let back = s
            .move_secrets_to(BackendKind::Vault, &target, &vault)
            .expect("back");
        assert_eq!((back.copied, back.deleted_from_source), (3, 3));
        assert!(target.map.lock().unwrap().is_empty());
    }

    #[test]
    fn migrate_secrets_moves_sync_passphrase_between_backends() {
        let s = Store::open_in_memory().expect("store");
        let vault = s
            .vault()
            .with_params(crate::crypto::KdfParams::weak_for_tests());
        vault.init("pw").expect("init");
        let sync_key = crate::sync::sync_passphrase_key(&s.profile_id().unwrap());
        vault
            .set(&sync_key, &SecretString::new("sync-secret-pass"))
            .expect("save sync passphrase");

        let target = MockKeychainStore::default();
        let report = s.migrate_secrets(&vault, &target, true).expect("migrate");
        assert_eq!((report.copied, report.deleted_from_source), (1, 1));
        assert!(
            vault.get(&sync_key).unwrap().is_none(),
            "sync passphrase must be removed from source when delete_source = true"
        );
        assert_eq!(
            target
                .get(&sync_key)
                .unwrap()
                .map(|v| v.expose().to_string())
                .as_deref(),
            Some("sync-secret-pass")
        );

        // Same-kind migration must not delete the source sync passphrase.
        let same_kind = MockKeychainStore::default();
        let same_report = s
            .migrate_secrets(&target, &same_kind, true)
            .expect("same-kind migrate");
        assert_eq!(
            (same_report.copied, same_report.deleted_from_source),
            (1, 0)
        );
        assert!(target.get(&sync_key).unwrap().is_some());
        assert!(same_kind.get(&sync_key).unwrap().is_some());

        // Differing sync passphrases in source and target must both stay untouched and increment `differ`.
        vault
            .set(&sync_key, &SecretString::new("other-sync-pass"))
            .expect("save differing sync passphrase");
        let diff_report = s.migrate_secrets(&vault, &target, true).expect("diff");
        assert_eq!(diff_report.differ, 1);
        assert_eq!(diff_report.deleted_from_source, 0);
        assert_eq!(
            vault
                .get(&sync_key)
                .unwrap()
                .map(|v| v.expose().to_string())
                .as_deref(),
            Some("other-sync-pass")
        );
        assert_eq!(
            target
                .get(&sync_key)
                .unwrap()
                .map(|v| v.expose().to_string())
                .as_deref(),
            Some("sync-secret-pass")
        );
    }

    #[test]
    fn migrate_secrets_commits_rebind_only_after_all_copies_succeed() {
        #[derive(Debug)]
        struct FailAfterOneBookmarkSet {
            inner: MockKeychainStore,
            sets: std::sync::atomic::AtomicUsize,
        }
        impl SecretStore for FailAfterOneBookmarkSet {
            fn kind(&self) -> BackendKind {
                BackendKind::Keychain
            }
            fn state(&self) -> Result<BackendState> {
                Ok(BackendState::Ready)
            }
            fn set(&self, key: &SecretKey, value: &SecretString) -> Result<()> {
                // Fail on the second bookmark secret written during migration.
                if !crate::binding::is_meta_owner(&key.owner)
                    && self.sets.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= 1
                {
                    return Err(Error::Keychain("simulated write failure".into()));
                }
                self.inner.set(key, value)
            }
            fn get(&self, key: &SecretKey) -> Result<Option<SecretString>> {
                self.inner.get(key)
            }
            fn delete(&self, key: &SecretKey) -> Result<bool> {
                self.inner.delete(key)
            }
        }

        let s = Store::open_in_memory().expect("store");
        let vault = s
            .vault()
            .with_params(crate::crypto::KdfParams::weak_for_tests());
        vault.init("pw").expect("init");
        // Pre-seed the target with its own distinct binding MAC key so `same_key == false`
        // and migrating `b1`/`b2` requires re-vouching (`revouch == true`).
        let b0 = s
            .create_bookmark(Bookmark::ssh("z", "z.example", "u"))
            .unwrap();
        let target_inner = MockKeychainStore::default();
        s.save_secret(
            &target_inner,
            &SecretKey::password(&b0.id),
            &SecretString::new("pw0"),
            None,
        )
        .unwrap();

        let b1 = s
            .create_bookmark(Bookmark::ssh("a", "a.example", "u"))
            .unwrap();
        let b2 = s
            .create_bookmark(Bookmark::ssh("b", "b.example", "u"))
            .unwrap();
        let k1 = SecretKey::password(&b1.id);
        let k2 = SecretKey::password(&b2.id);
        s.save_secret(&vault, &k1, &SecretString::new("pw1"), None)
            .unwrap();
        s.save_secret(&vault, &k2, &SecretString::new("pw2"), None)
            .unwrap();

        let failing_target = FailAfterOneBookmarkSet {
            inner: target_inner,
            sets: std::sync::atomic::AtomicUsize::new(0),
        };
        let err = s
            .migrate_secrets(&vault, &failing_target, true)
            .expect_err("partial migration must fail");
        assert!(matches!(err, Error::Keychain(_)), "{err:?}");

        // Source bindings and values must remain intact and verifiable under the source vault.
        assert!(matches!(
            s.read_secret(&vault, &k1, None).unwrap(),
            crate::binding::SecretRead::Value(v) if v.expose() == "pw1"
        ));
        assert!(matches!(
            s.read_secret(&vault, &k2, None).unwrap(),
            crate::binding::SecretRead::Value(v) if v.expose() == "pw2"
        ));
    }

    #[test]
    fn migrate_gated_skips_rebind_when_choice_changes() {
        let s = Store::open_in_memory().expect("store");
        let vault = s
            .vault()
            .with_params(crate::crypto::KdfParams::weak_for_tests());
        vault.init("pw").expect("init");
        // Give the target its own distinct binding MAC key so re-vouching would corrupt the
        // source binding if committed despite `still_wanted` returning `false`.
        let b0 = s
            .create_bookmark(Bookmark::ssh("z", "z.example", "u"))
            .unwrap();
        let target = MockKeychainStore::default();
        s.save_secret(
            &target,
            &SecretKey::password(&b0.id),
            &SecretString::new("pw0"),
            None,
        )
        .unwrap();

        let b1 = s
            .create_bookmark(Bookmark::ssh("a", "a.example", "u"))
            .unwrap();
        let k1 = SecretKey::password(&b1.id);
        s.save_secret(&vault, &k1, &SecretString::new("pw1"), None)
            .unwrap();

        let cancelled = || Ok(false);
        let report = s
            .migrate_gated(&vault, &target, true, Some(&cancelled))
            .expect("cancelled move returns Ok with choice_changed");
        assert!(report.choice_changed);
        assert_eq!(report.deleted_from_source, 0);
        // The source binding must still verify against the source vault's MAC key.
        assert!(matches!(
            s.read_secret(&vault, &k1, None).unwrap(),
            crate::binding::SecretRead::Value(v) if v.expose() == "pw1"
        ));
    }

    #[test]
    fn auto_choice_waiting_for_keychain_includes_not_running() {
        struct ResetNotRunning;
        impl Drop for ResetNotRunning {
            fn drop(&mut self) {
                crate::keychain::set_not_running(false);
            }
        }
        let _reset = ResetNotRunning;

        let s = Store::open_in_memory().unwrap();
        assert!(!s.auto_choice_waiting_for_keychain());
        assert!(s.is_transient_vault());

        let h = s
            .secret_store_with_probe(&|| Err(Error::KeychainNotRunning))
            .unwrap();
        assert_eq!(h.kind(), BackendKind::Vault);
        assert_eq!(s.settings().unwrap().secret_backend_resolved, None);
        assert!(s.auto_choice_waiting_for_keychain());
        assert!(s.is_transient_vault());

        // When the keychain answers on retry, both flags clear.
        let h2 = s.secret_store_with_probe(&|| Ok(())).unwrap();
        assert_eq!(h2.kind(), BackendKind::Keychain);
        assert!(!s.auto_choice_waiting_for_keychain());
        assert!(!s.is_transient_vault());
    }

    /// A keychain mock that counts its calls and can be taken down.
    #[derive(Debug, Default)]
    struct ScriptedKeychain {
        map: std::sync::Mutex<std::collections::HashMap<SecretKey, SecretString>>,
        calls: std::sync::atomic::AtomicUsize,
        down: std::sync::atomic::AtomicBool,
        /// A key the keychain refuses to delete (a refusal about one key, not an outage).
        refuse: std::sync::Mutex<Option<SecretKey>>,
        /// Run once, inside the first delete (a change made while a keychain call is running).
        during_delete: std::sync::Mutex<Option<Hook>>,
    }

    struct Hook(Box<dyn FnOnce() + Send>);

    impl std::fmt::Debug for Hook {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("Hook")
        }
    }

    impl ScriptedKeychain {
        fn enter(&self) -> Result<()> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.down.load(std::sync::atomic::Ordering::SeqCst) {
                Err(Error::KeychainNotRunning)
            } else {
                Ok(())
            }
        }
        fn calls(&self) -> usize {
            self.calls.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn set_down(&self, down: bool) {
            self.down.store(down, std::sync::atomic::Ordering::SeqCst);
        }
    }

    impl SecretStore for ScriptedKeychain {
        fn kind(&self) -> BackendKind {
            BackendKind::Keychain
        }
        fn state(&self) -> Result<BackendState> {
            Ok(BackendState::Ready)
        }
        fn set(&self, key: &SecretKey, value: &SecretString) -> Result<()> {
            self.enter()?;
            self.map.lock().unwrap().insert(key.clone(), value.clone());
            Ok(())
        }
        fn get(&self, key: &SecretKey) -> Result<Option<SecretString>> {
            self.enter()?;
            Ok(self.map.lock().unwrap().get(key).cloned())
        }
        fn delete(&self, key: &SecretKey) -> Result<bool> {
            self.enter()?;
            if let Some(f) = self.during_delete.lock().unwrap().take() {
                (f.0)();
            }
            if self.refuse.lock().unwrap().as_ref() == Some(key) {
                return Err(Error::Keychain("access denied".into()));
            }
            Ok(self.map.lock().unwrap().remove(key).is_some())
        }
    }

    /// A store with one bookmark whose password was saved in the (mock) keychain while the
    /// keychain was the resolved backend.
    fn store_with_a_keychain_password() -> (
        Store,
        Arc<ScriptedKeychain>,
        crate::model::Bookmark,
        SecretKey,
    ) {
        let s = Store::open_in_memory().unwrap();
        let kc = Arc::new(ScriptedKeychain::default());
        s.set_keychain_for_tests(kc.clone());
        s.update_settings(|c| {
            c.secret_backend = SecretBackendChoice::Keychain;
            c.secret_backend_resolved = Some(BackendKind::Keychain);
        })
        .unwrap();
        let b = s
            .create_bookmark(crate::model::Bookmark::ssh("Box", "box.example", "u"))
            .unwrap();
        let key = SecretKey::password(&b.id);
        s.save_secret(kc.as_ref(), &key, &"pw".into(), None)
            .unwrap();
        (s, kc, b, key)
    }

    fn switch_to_the_vault(s: &Store) {
        s.update_settings(|c| {
            c.secret_backend = SecretBackendChoice::Vault;
            c.secret_backend_resolved = Some(BackendKind::Vault);
        })
        .unwrap();
    }

    fn switch_to_the_keychain(s: &Store) {
        s.update_settings(|c| {
            c.secret_backend = SecretBackendChoice::Keychain;
            c.secret_backend_resolved = Some(BackendKind::Keychain);
        })
        .unwrap();
    }

    fn delete_and_purge(s: &Store, b: &crate::model::Bookmark) -> Result<()> {
        let report = s.delete_bookmark(&b.id).unwrap();
        let keys = s.keychain_keys_of_deleted(&report.secret_keys, &report.proven_secret_keys);
        s.purge_keychain_keys(&keys)
    }

    /// A profile that kept passwords in the keychain and then switched to the vault: the old
    /// copies are still in the keychain and deleting their bookmark must remove them.
    #[test]
    fn deleting_a_bookmark_after_a_switch_to_the_vault_removes_its_keychain_copy() {
        let (s, kc, b, key) = store_with_a_keychain_password();
        switch_to_the_vault(&s);
        assert!(
            s.settings().unwrap().keychain_used,
            "leaving the keychain with passwords bound latches it"
        );
        delete_and_purge(&s, &b).unwrap();
        assert!(
            kc.get(&key).unwrap().is_none(),
            "the keychain copy was left behind"
        );
    }

    /// `Auto` resolves to the keychain before any password is saved: that alone is not "used".
    #[test]
    fn auto_resolved_without_writes_is_not_latched() {
        let s = Store::open_in_memory().unwrap();
        let kc = Arc::new(ScriptedKeychain::default());
        s.set_keychain_for_tests(kc.clone());
        let h = s.secret_store_with_probe(&|| Ok(())).unwrap();
        assert_eq!(h.kind(), BackendKind::Keychain);
        assert!(!s.settings().unwrap().keychain_used);
        switch_to_the_vault(&s);
        assert!(
            !s.settings().unwrap().keychain_used,
            "nothing was ever saved there"
        );
        let b = s
            .create_bookmark(crate::model::Bookmark::ssh("Box", "box.example", "u"))
            .unwrap();
        delete_and_purge(&s, &b).unwrap();
        assert_eq!(
            kc.calls(),
            0,
            "a profile without keychain passwords never asks it"
        );
    }

    /// A profile that switched before the record existed has resolved = vault and no latch; the
    /// check of the keychain that finds entries sets it.
    #[test]
    fn an_upgraded_profile_that_already_switched_is_latched_by_the_keychain_check() {
        let s = Store::open_in_memory().unwrap();
        let kc = Arc::new(ScriptedKeychain::default());
        s.set_keychain_for_tests(kc.clone());
        switch_to_the_vault(&s);
        let b = s
            .create_bookmark(crate::model::Bookmark::ssh("Box", "box.example", "u"))
            .unwrap();
        let key = SecretKey::password(&b.id);
        // Saved by the older build, while the keychain was the backend: binding and copy exist.
        s.save_secret(kc.as_ref(), &key, &"pw".into(), None)
            .unwrap();
        assert!(!s.settings().unwrap().keychain_used);
        s.secret_locations(Some(kc.as_ref())).unwrap();
        assert!(
            s.settings().unwrap().keychain_used,
            "the check found the copy"
        );
        delete_and_purge(&s, &b).unwrap();
        assert!(kc.get(&key).unwrap().is_none());
    }

    /// A keychain that is not running does not warn on every delete: the keys wait on the pending
    /// list and go at the next try.
    #[test]
    fn a_keychain_that_is_not_running_keeps_the_keys_pending_without_a_warning_per_delete() {
        let (s, kc, b, key) = store_with_a_keychain_password();
        let b2 = s
            .create_bookmark(crate::model::Bookmark::ssh("Two", "two.example", "u"))
            .unwrap();
        let key2 = SecretKey::password(&b2.id);
        s.save_secret(kc.as_ref(), &key2, &"pw2".into(), None)
            .unwrap();
        switch_to_the_vault(&s);
        kc.set_down(true);
        delete_and_purge(&s, &b).expect("no error per delete");
        delete_and_purge(&s, &b2).expect("no error per delete");
        assert_eq!(s.keychain_purge_pending().len(), 2);
        assert_eq!(s.retry_keychain_purge().unwrap(), 2, "still down");
        kc.set_down(false);
        assert_eq!(s.retry_keychain_purge().unwrap(), 0);
        assert!(kc.get(&key).unwrap().is_none() && kc.get(&key2).unwrap().is_none());
    }

    /// Only copies this profile proved it saved (a binding record) leave the keychain once it is no
    /// longer the backend: the keychain is shared by name.
    #[test]
    fn a_copy_without_a_binding_record_is_not_ours_to_delete_after_a_switch() {
        let (s, kc, b, _key) = store_with_a_keychain_password();
        // Another profile's copy for the same owner id, in a slot this profile never bound.
        let other = SecretKey::new(&b.id, slots::PASSPHRASE);
        kc.set(&other, &"theirs".into()).unwrap();
        switch_to_the_vault(&s);
        delete_and_purge(&s, &b).unwrap();
        assert!(kc.get(&other).unwrap().is_some());
    }

    /// A removal queued by an auto-sync retarget, then the user saves a password under the same key:
    /// the queued removal must not take it.
    #[test]
    fn a_queued_removal_never_takes_a_password_saved_again() {
        let (s, kc, _b, key) = store_with_a_keychain_password();
        switch_to_the_vault(&s);
        s.with_conn(|c| crate::binding::forget_binding(c, &key))
            .unwrap();
        s.queue_keychain_purge(std::slice::from_ref(&key)).unwrap();
        assert_eq!(s.keychain_purge_pending().len(), 1);
        switch_to_the_keychain(&s);
        s.save_secret(kc.as_ref(), &key, &"new".into(), None)
            .unwrap();
        assert!(
            s.keychain_purge_pending().is_empty(),
            "the save dropped it from the list"
        );
        s.purge_keychain_keys(&[]).unwrap();
        assert_eq!(kc.get(&key).unwrap().unwrap().expose(), "new");
    }

    /// A retarget forgets the binding row, the old copy is queued while the keychain is down, and
    /// it is still there to remove when the keychain comes back (the bookmark itself still exists).
    #[test]
    fn a_retargeted_keys_copy_is_removed_after_the_keychain_comes_back() {
        let (s, kc, _b, key) = store_with_a_keychain_password();
        switch_to_the_vault(&s);
        s.with_conn(|c| crate::binding::forget_binding(c, &key))
            .unwrap();
        kc.set_down(true);
        s.queue_keychain_purge(std::slice::from_ref(&key)).unwrap();
        assert_eq!(s.retry_keychain_purge().unwrap(), 1, "still down");
        kc.set_down(false);
        assert_eq!(s.retry_keychain_purge().unwrap(), 0);
        assert!(kc.get(&key).unwrap().is_none(), "the old copy stayed");
    }

    /// A key a binding row covers (saved again, or a bookmark that came back) is not queued, and one
    /// that got on the list some other way is dropped at purge time, not deleted.
    #[test]
    fn a_bound_key_is_not_queued_and_a_bound_pending_key_is_dropped_not_deleted() {
        let (s, kc, _b, key) = store_with_a_keychain_password();
        switch_to_the_keychain(&s);
        s.queue_keychain_purge(std::slice::from_ref(&key)).unwrap();
        assert!(s.keychain_purge_pending().is_empty());
        let row = format!("{}\u{1f}{}", key.owner, key.slot);
        s.update_settings(|c| c.keychain_purge_pending = vec![row])
            .unwrap();
        s.purge_keychain_keys(&[]).unwrap();
        assert!(kc.get(&key).unwrap().is_some(), "the password was deleted");
        assert!(s.keychain_purge_pending().is_empty());
    }

    /// A read error on one pending key keeps it pending and does not stop the explicit keys.
    #[test]
    fn a_read_error_keeps_pending_keys_and_still_purges_the_given_ones() {
        let (s, kc, _b, key) = store_with_a_keychain_password();
        let other = SecretKey::password("someone-else");
        kc.set(&other, &"x".into()).unwrap();
        switch_to_the_vault(&s);
        s.with_conn(|c| crate::binding::forget_binding(c, &key))
            .unwrap();
        s.queue_keychain_purge(std::slice::from_ref(&key)).unwrap();
        switch_to_the_keychain(&s);
        s.with_conn(|c| {
            c.execute_batch("DROP TABLE secret_bindings")?;
            Ok(())
        })
        .unwrap();
        s.purge_keychain_keys(std::slice::from_ref(&other)).unwrap();
        assert!(kc.get(&other).unwrap().is_none(), "the given key goes");
        assert!(
            kc.get(&key).unwrap().is_some(),
            "the unreadable one is untouched"
        );
        assert_eq!(s.keychain_purge_pending(), vec![key]);
    }

    /// A save that lands while the run is at an earlier key spares the later one.
    #[test]
    fn a_save_during_a_purge_spares_the_pending_key_it_covers() {
        let (s, kc, b, key) = store_with_a_keychain_password();
        let b2 = s
            .create_bookmark(crate::model::Bookmark::ssh("Two", "two.example", "u"))
            .unwrap();
        let key2 = SecretKey::password(&b2.id);
        s.save_secret(kc.as_ref(), &key2, &"old2".into(), None)
            .unwrap();
        switch_to_the_vault(&s);
        for k in [&key, &key2] {
            s.with_conn(|c| crate::binding::forget_binding(c, k))
                .unwrap();
        }
        s.queue_keychain_purge(&[key.clone(), key2.clone()])
            .unwrap();
        let (s2, kc2, k2) = (s.clone(), kc.clone(), key2.clone());
        *kc.during_delete.lock().unwrap() = Some(Hook(Box::new(move || {
            switch_to_the_keychain(&s2);
            s2.save_secret(kc2.as_ref(), &k2, &"new2".into(), None)
                .unwrap();
        })));
        let _ = b;
        s.purge_keychain_keys(&[]).unwrap();
        assert!(kc.get(&key).unwrap().is_none());
        assert_eq!(kc.get(&key2).unwrap().unwrap().expose(), "new2");
        assert!(s.keychain_purge_pending().is_empty());
    }

    /// A failed key that a save unqueued during the run is not put back.
    #[test]
    fn a_failed_key_saved_again_during_the_run_is_not_re_added() {
        let (s, kc, _b, key) = store_with_a_keychain_password();
        switch_to_the_vault(&s);
        s.with_conn(|c| crate::binding::forget_binding(c, &key))
            .unwrap();
        s.queue_keychain_purge(std::slice::from_ref(&key)).unwrap();
        *kc.refuse.lock().unwrap() = Some(key.clone());
        let (s2, kc2, k2) = (s.clone(), kc.clone(), key.clone());
        *kc.during_delete.lock().unwrap() = Some(Hook(Box::new(move || {
            switch_to_the_keychain(&s2);
            s2.save_secret(kc2.as_ref(), &k2, &"new".into(), None)
                .unwrap();
        })));
        s.purge_keychain_keys(&[]).unwrap();
        assert!(
            s.keychain_purge_pending().is_empty(),
            "the new password was queued for removal"
        );
        assert_eq!(kc.get(&key).unwrap().unwrap().expose(), "new");
    }

    /// A vault profile: a retarget queued the old destination's keychain copy, then the user saved
    /// the new password into the vault. The vault save says nothing about the keychain copy.
    #[test]
    fn a_vault_save_does_not_unqueue_or_protect_the_keychain_copy() {
        let (s, kc, _b, key) = store_with_a_keychain_password();
        switch_to_the_vault(&s);
        s.with_conn(|c| crate::binding::forget_binding(c, &key))
            .unwrap();
        s.queue_keychain_purge(std::slice::from_ref(&key)).unwrap();
        let vault = ScriptedKeychain::default();
        s.save_secret(&vault, &key, &"new".into(), None).unwrap();
        assert_eq!(s.keychain_purge_pending(), vec![key.clone()]);
        s.purge_keychain_keys(&[]).unwrap();
        assert!(kc.get(&key).unwrap().is_none(), "the old copy stayed");
        assert!(s.keychain_purge_pending().is_empty());
        assert_eq!(vault.get(&key).unwrap().unwrap().expose(), "new");
    }

    /// A key passphrase has no binding row: only the pending list protects it, and the run must
    /// look at the list again right before each delete.
    #[test]
    fn a_passphrase_saved_to_the_keychain_during_a_run_is_not_deleted() {
        let (s, kc, b, key) = store_with_a_keychain_password();
        let pass = SecretKey::new(&b.id, slots::PASSPHRASE);
        kc.set(&pass, &"old".into()).unwrap();
        switch_to_the_vault(&s);
        s.with_conn(|c| crate::binding::forget_binding(c, &key))
            .unwrap();
        s.queue_keychain_purge(&[key.clone(), pass.clone()])
            .unwrap();
        let (s2, kc2, p2) = (s.clone(), kc.clone(), pass.clone());
        *kc.during_delete.lock().unwrap() = Some(Hook(Box::new(move || {
            switch_to_the_keychain(&s2);
            s2.save_secret(kc2.as_ref(), &p2, &"new".into(), None)
                .unwrap();
        })));
        s.purge_keychain_keys(&[]).unwrap();
        assert!(kc.get(&key).unwrap().is_none());
        assert_eq!(kc.get(&pass).unwrap().unwrap().expose(), "new");
        assert!(s.keychain_purge_pending().is_empty());
    }

    /// A key queued while a keychain call is running is not lost when the run writes its result.
    #[test]
    fn a_key_queued_during_a_purge_is_kept() {
        let (s, kc, b, key) = store_with_a_keychain_password();
        switch_to_the_vault(&s);
        let late = SecretKey::password("late-owner");
        let (s2, late2) = (s.clone(), late.clone());
        *kc.during_delete.lock().unwrap() = Some(Hook(Box::new(move || {
            s2.queue_keychain_purge(std::slice::from_ref(&late2))
                .unwrap();
        })));
        let report = s.delete_bookmark(&b.id).unwrap();
        let keys = s.keychain_keys_of_deleted(&report.secret_keys, &report.proven_secret_keys);
        s.purge_keychain_keys(&keys).unwrap();
        assert!(kc.get(&key).unwrap().is_none());
        assert_eq!(s.keychain_purge_pending(), vec![late]);
    }

    /// One key the keychain refuses does not stop the others, and does not warn at every later
    /// delete.
    #[test]
    fn one_refused_key_does_not_block_the_others_or_warn_forever() {
        let (s, kc, b, key) = store_with_a_keychain_password();
        let b2 = s
            .create_bookmark(crate::model::Bookmark::ssh("Two", "two.example", "u"))
            .unwrap();
        let key2 = SecretKey::password(&b2.id);
        s.save_secret(kc.as_ref(), &key2, &"pw2".into(), None)
            .unwrap();
        let b3 = s
            .create_bookmark(crate::model::Bookmark::ssh("Three", "three.example", "u"))
            .unwrap();
        let key3 = SecretKey::password(&b3.id);
        s.save_secret(kc.as_ref(), &key3, &"pw3".into(), None)
            .unwrap();
        switch_to_the_vault(&s);
        *kc.refuse.lock().unwrap() = Some(key.clone());
        assert!(
            delete_and_purge(&s, &b).is_err(),
            "the refusal is told once"
        );
        delete_and_purge(&s, &b2).expect("no warning for a key of an earlier delete");
        assert!(kc.get(&key2).unwrap().is_none(), "the others go");
        assert_eq!(s.keychain_purge_pending(), vec![key]);
        delete_and_purge(&s, &b3).expect("still no warning");
        assert!(kc.get(&key3).unwrap().is_none());
    }

    #[test]
    fn forgetting_the_pending_removals_empties_the_list() {
        let (s, _kc, _b, _key) = store_with_a_keychain_password();
        switch_to_the_vault(&s);
        s.queue_keychain_purge(&[SecretKey::password("gone")])
            .unwrap();
        assert_eq!(s.keychain_purge_pending().len(), 1);
        s.forget_keychain_purge().unwrap();
        assert!(s.keychain_purge_pending().is_empty());
    }

    #[test]
    fn the_keychain_record_settings_cannot_be_reset() {
        let (s, _kc, _b, _key) = store_with_a_keychain_password();
        switch_to_the_vault(&s);
        s.reset_setting("keychain_used").unwrap();
        assert!(s.settings().unwrap().keychain_used);
        s.queue_keychain_purge(&[SecretKey::password("x")]).unwrap();
        s.reset_setting("keychain_purge_pending").unwrap();
        assert_eq!(s.keychain_purge_pending().len(), 1);
    }

    #[test]
    fn nothing_can_clear_the_latch_once_set() {
        let s = Store::open_in_memory().unwrap();
        s.update_settings(|c| c.keychain_used = true).unwrap();
        s.update_settings(|c| c.keychain_used = false).unwrap();
        assert!(s.settings().unwrap().keychain_used);
    }

    fn init_vault(s: &Store) -> crate::vault::Vault {
        let v = s
            .vault()
            .with_params(crate::crypto::KdfParams::weak_for_tests());
        v.init("pw").unwrap();
        v
    }

    #[test]
    fn a_secret_is_located_in_the_current_store_the_other_or_nowhere() {
        let s = Store::open_in_memory().unwrap();
        let kc = Arc::new(ScriptedKeychain::default());
        s.set_keychain_for_tests(kc.clone());
        let vault = init_vault(&s);
        let b = s
            .create_bookmark(crate::model::Bookmark::ssh("Box", "box.example", "u"))
            .unwrap();
        let here = SecretKey::password(&b.id);
        let there = SecretKey::password("there");
        let none = SecretKey::password("none");
        // The keychain is current: the vault is read by name, never unlocked.
        s.save_secret(kc.as_ref(), &here, &"a".into(), None)
            .unwrap();
        vault.set(&there, &"b".into()).unwrap();
        vault.lock();
        let kcd: &dyn SecretStore = kc.as_ref();
        assert_eq!(
            s.secret_location(&here, kcd, None).unwrap(),
            SecretLocation::Current
        );
        assert_eq!(
            s.secret_location(&there, kcd, None).unwrap(),
            SecretLocation::OtherStore(BackendKind::Vault)
        );
        assert_eq!(
            s.secret_location(&none, kcd, None).unwrap(),
            SecretLocation::Nowhere
        );
        // The vault is current: the keychain is asked only when the caller hands it over.
        assert_eq!(
            s.secret_location(&there, &vault, None).unwrap(),
            SecretLocation::Current
        );
        s.mark_keychain_used().unwrap();
        let before = kc.calls();
        assert_eq!(
            s.secret_location(&here, &vault, None).unwrap(),
            SecretLocation::OtherNotChecked(BackendKind::Keychain)
        );
        assert_eq!(kc.calls(), before, "not asked");
        // No record that a password was saved under this key: nothing to point at.
        assert_eq!(
            s.secret_location(&none, &vault, None).unwrap(),
            SecretLocation::Nowhere
        );
        assert_eq!(
            s.secret_location(&here, &vault, Some(kcd)).unwrap(),
            SecretLocation::OtherStore(BackendKind::Keychain)
        );
        assert_eq!(
            s.secret_location(&none, &vault, Some(kcd)).unwrap(),
            SecretLocation::Nowhere
        );
    }

    /// The sync passphrase and the AI key never get binding rows and are kept once per profile:
    /// a profile that used the keychain is still pointed at it for them (not asked). A key
    /// passphrase is per bookmark and has no record either way, so it is never guessed at.
    #[test]
    fn an_unbound_key_left_in_the_keychain_is_pointed_at_without_asking() {
        let s = Store::open_in_memory().unwrap();
        let kc = Arc::new(ScriptedKeychain::default());
        s.set_keychain_for_tests(kc.clone());
        let vault = init_vault(&s);
        s.mark_keychain_used().unwrap();
        let sync = crate::sync::sync_passphrase_key(&s.profile_id().unwrap());
        let ai = s.ai_api_key_id().unwrap();
        let pass = SecretKey::passphrase("bm");
        for k in [&sync, &ai] {
            kc.set(k, &"x".into()).unwrap();
            assert_eq!(
                s.secret_location(k, &vault, None).unwrap(),
                SecretLocation::OtherNotChecked(BackendKind::Keychain),
                "{k:?}"
            );
        }
        // A key passphrase (any bookmark, with or without one) is not pointed at: nothing says
        // whether this bookmark ever had one.
        kc.set(&pass, &"x".into()).unwrap();
        for k in [&pass, &SecretKey::passphrase("other")] {
            assert_eq!(
                s.secret_location(k, &vault, None).unwrap(),
                SecretLocation::Nowhere,
                "{k:?}"
            );
        }
        assert_eq!(kc.calls(), 3, "only the three sets: nothing was asked");
        // A bound kind with no record still has nothing to point at.
        assert_eq!(
            s.secret_location(&SecretKey::password("none"), &vault, None)
                .unwrap(),
            SecretLocation::Nowhere
        );
    }

    #[test]
    fn a_profile_that_never_used_the_keychain_never_asks_it_where_a_secret_is() {
        let s = Store::open_in_memory().unwrap();
        let kc = Arc::new(ScriptedKeychain::default());
        s.set_keychain_for_tests(kc.clone());
        let vault = init_vault(&s);
        let key = SecretKey::password("x");
        assert_eq!(
            s.secret_location(&key, &vault, Some(kc.as_ref())).unwrap(),
            SecretLocation::Nowhere
        );
        assert_eq!(kc.calls(), 0);
    }

    #[test]
    fn a_remembered_sync_passphrase_and_the_ai_key_are_named_not_counted() {
        let s = Store::open_in_memory().unwrap();
        let kc = Arc::new(ScriptedKeychain::default());
        s.set_keychain_for_tests(kc.clone());
        let vault = init_vault(&s);
        let sync = crate::sync::sync_passphrase_key(&s.profile_id().unwrap());
        let ai = s.ai_api_key_id().unwrap();
        kc.set(&sync, &"p".into()).unwrap();
        vault.set(&ai, &"k".into()).unwrap();
        let l = s.secret_locations(Some(kc.as_ref())).unwrap();
        assert_eq!(l.sync_passphrase, Held::OnlyKeychain);
        assert_eq!(l.ai_key, Held::OnlyVault);
        assert_eq!(l.total(), 0, "neither is a bookmark password");
        assert!(l.sync_passphrase.outside(BackendKind::Vault));
        assert!(!l.sync_passphrase.outside(BackendKind::Keychain));
        // Without a keychain handle only the vault is read.
        let l = s.secret_locations(None).unwrap();
        assert_eq!(l.sync_passphrase, Held::Nowhere);
        assert_eq!(l.ai_key, Held::OnlyVault);
    }
}
