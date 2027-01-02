//! Saved secrets for a connection and the prompter that supplies them, so the user is
//! only asked for what is missing.
//!
//! Nothing here logs or prints a secret: `Secret` redacts its `Debug` output and zeroises
//! on drop, and `SavedSecrets` / `TypedCapture` only hold `Secret`s.

use super::mapping::ConnectPlan;
use crate::ext_connect::{Attempt, Use};
use futures::future::BoxFuture;
use nekoterm_core::ssh::{
    AuthMethod, ChangedHostKey, ConnectOptions, KbdIntRequest, PassphraseRequest, PasswordRequest,
    Progress, Prompter, Proxy, ProxyPasswordRequest, Secret, UnknownHost, UserRequest,
};
use nekoterm_store::lease::{Leased, LockToken};
use nekoterm_store::secrets::slots;
use nekoterm_store::{Bookmark, SecretKey, SecretRead, SecretStore, Store};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// Passwords and passphrases keyed by hop index (jump hops first, the target last, as in
/// `ConnectPlan::hops`).
#[derive(Debug, Default, Clone)]
pub struct SecretSet {
    pub passwords: HashMap<usize, Secret>,
    pub passphrases: HashMap<usize, Secret>,
    pub proxy_password: Option<Secret>,
}

impl SecretSet {
    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.passwords.is_empty() && self.passphrases.is_empty() && self.proxy_password.is_none()
    }
}

/// Secrets for one connection attempt. The part that came out of the vault (`stored`) lives in a
/// lease (`nekoterm_store::lease`, invariant 1): it is wiped when the vault locks and can only
/// be read while the lock generation it was decrypted under is current, so every accessor here
/// checks it at the moment of use. What the user typed into a form (`typed`) is not vault
/// material and is not tied to the lock.
#[derive(Debug, Default, Clone)]
pub struct SavedSecrets {
    stored: Option<Arc<Leased<SecretSet>>>,
    typed: SecretSet,
}

impl SavedSecrets {
    pub fn none() -> SavedSecrets {
        SavedSecrets::default()
    }

    pub fn from_lease(stored: Arc<Leased<SecretSet>>) -> SavedSecrets {
        SavedSecrets {
            stored: Some(stored),
            typed: SecretSet::default(),
        }
    }

    /// Values the user typed (the connection test of an editor form).
    pub fn typed_mut(&mut self) -> &mut SecretSet {
        &mut self.typed
    }

    fn pick<R>(&self, f: impl Fn(&SecretSet) -> Option<R>) -> Option<R> {
        f(&self.typed).or_else(|| {
            self.stored
                .as_ref()
                .and_then(|l| l.with(|s| f(s)))
                .flatten()
        })
    }

    pub fn password(&self, hop: usize) -> Option<Secret> {
        self.pick(|s| s.passwords.get(&hop).cloned())
    }

    pub fn passphrase(&self, hop: usize) -> Option<Secret> {
        self.pick(|s| s.passphrases.get(&hop).cloned())
    }

    pub fn proxy_password(&self) -> Option<Secret> {
        self.pick(|s| s.proxy_password.clone())
    }

    /// The vault-derived part was wiped because the vault locked after it was decrypted.
    pub fn is_stale(&self) -> bool {
        self.stored.as_ref().is_some_and(|l| l.was_wiped_by_lock())
    }

    /// Drop everything now (login complete, attempt over).
    pub fn release(&mut self) {
        if let Some(l) = self.stored.take() {
            l.release();
        }
        self.typed = SecretSet::default();
    }

    /// Non-secret cryptographic digest of all currently available saved/typed credentials for
    /// connection-sharing identity checks. Plaintext secrets are hashed immediately and never stored.
    pub fn auth_material(&self) -> nekoterm_core::ssh::AuthMaterial {
        let mut mat = nekoterm_core::ssh::AuthMaterial::new();
        let collect = |set: &SecretSet, mat: &mut nekoterm_core::ssh::AuthMaterial| {
            for (hop, pw) in &set.passwords {
                mat.set_hop_password(*hop, pw.expose().as_bytes());
            }
            for (hop, pp) in &set.passphrases {
                mat.set_hop_passphrase(*hop, pp.expose().as_bytes());
            }
            if let Some(proxy) = &set.proxy_password {
                mat.set_proxy_password(proxy.expose().as_bytes());
            }
        };
        if let Some(lease) = &self.stored {
            lease.with(|s| collect(s, &mut mat));
        }
        // Typed values take precedence over stored values for any matching hop/slot.
        collect(&self.typed, &mut mat);
        mat
    }

    /// Non-secret cryptographic digest of all currently available saved/typed credentials, scoped
    /// to `bookmark_id` (or `"quick-connect"` when `None`), so distinct bookmarks with empty
    /// saved secrets never cross-pool while splits/Files of the same bookmark share.
    pub fn auth_material_for_bookmark(
        &self,
        bookmark_id: Option<&str>,
    ) -> nekoterm_core::ssh::AuthMaterial {
        let mat = self.auth_material();
        match bookmark_id {
            Some(id) => mat.with_identity_tag(format!("bookmark:{id}")),
            None => mat.with_identity_tag("quick-connect"),
        }
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.typed.is_empty()
            && self
                .stored
                .as_ref()
                .and_then(|l| l.with(SecretSet::is_empty))
                .unwrap_or(true)
    }
}

fn to_secret(s: nekoterm_store::SecretString) -> Option<Secret> {
    (!s.is_empty()).then(|| Secret::new(s.expose()))
}

/// Why a saved secret that is neither absent nor for another destination cannot be used
/// (`SecretRead::Unrecorded`): nothing proves where it belongs, for any of several reasons.
pub const UNVERIFIED_WHY: &str = "it could not be verified: it was saved before this version recorded where it belongs, its key is gone, a save was interrupted, or it changed since it was saved";

/// What loading the saved secrets of a plan found.
pub struct Loaded {
    pub saved: SavedSecrets,
    /// Saved secrets that were not used because they were saved for another destination.
    pub unbound: Vec<String>,
}

/// Read the saved secrets of a plan (blocking: call off the UI thread). `token` is the lock
/// generation taken **before** this call; the result is a lease on it (invariant 1). Every
/// destination-bound secret is read through `Store::read_secret`, which refuses one that was
/// saved for another destination (invariant 2). `form`: an unsaved version of `b` whose
/// destinations are the ones to check against (the editor's connection test).
/// A locked vault returns the store's error unchanged. Missing secrets are absent.
pub fn load_saved_secrets(
    store: &Store,
    secrets: &dyn SecretStore,
    token: LockToken,
    b: &Bookmark,
    plan: &ConnectPlan,
) -> Result<Loaded, nekoterm_store::Error> {
    load_saved_secrets_except(store, secrets, token, b, plan, &|_, _| false)
}

/// [`load_saved_secrets`] that leaves out the slots `skip(owner, slot)` names: those of other
/// bookmarks that take their secret from an external password manager. The slots of `b` that do
/// are always left out.
pub fn load_saved_secrets_except(
    store: &Store,
    secrets: &dyn SecretStore,
    token: LockToken,
    b: &Bookmark,
    plan: &ConnectPlan,
    skip: &dyn Fn(&str, &str) -> bool,
) -> Result<Loaded, nekoterm_store::Error> {
    let skip = |key: &SecretKey| {
        (key.owner == b.id && b.external_refs.contains_key(&key.slot))
            || skip(&key.owner, &key.slot)
    };
    let mut out = SecretSet::default();
    let mut unbound = Vec::new();
    // The destination each secret is checked against is the one the plan resolved (`HopRef::dest`),
    // never a second ssh_config lookup: what is checked is what is connected to.
    let mut read = |key: &SecretKey,
                    label: &str,
                    what: &str,
                    against: Option<&Bookmark>,
                    dest: Option<&nekoterm_store::Destination>|
     -> Result<Option<Secret>, nekoterm_store::Error> {
        if skip(key) {
            return Ok(None);
        }
        Ok(match store.read_secret_at(secrets, key, against, dest)? {
            SecretRead::Value(v) => to_secret(v),
            SecretRead::Absent => None,
            SecretRead::Unbound => {
                unbound.push(format!("The saved {what} for {label} was not used: it was saved for a different address. Enter it again."));
                None
            }
            SecretRead::Unrecorded => {
                unbound.push(format!(
                    "The saved {what} for {label} was not used: {UNVERIFIED_WHY}. Enter it once more to keep using it."
                ));
                None
            }
        })
    };
    for hop in &plan.hops {
        // A jump host that came from ssh_config has no owner and no saved secrets.
        if hop.owner.is_empty() {
            continue;
        }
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
        let against = (hop.owner == b.id).then_some(b);
        if let Some(s) = read(&pw, &hop.label, "password", against, hop.dest.as_ref())? {
            out.passwords.insert(hop.index, s);
        }
        if let Some(s) = read(&pp, &hop.label, "key passphrase", against, None)? {
            out.passphrases.insert(hop.index, s);
        }
    }
    if matches!(
        plan.options.proxy,
        Some(Proxy::Socks5 { .. } | Proxy::HttpConnect { .. })
    ) {
        let owner = plan.proxy_owner.as_deref().unwrap_or(&b.id);
        let against = (owner == b.id).then_some(b);
        out.proxy_password = read(
            &SecretKey::proxy_password(owner),
            "the proxy",
            "proxy password",
            against,
            None,
        )?;
    }
    Ok(Loaded {
        saved: SavedSecrets::from_lease(store.lease(token, out)),
        unbound,
    })
}

/// What the user typed (and the inner prompter returned) for the target host. The app
/// offers "save password?" from this after a successful login, then drops it.
#[derive(Debug, Default)]
pub struct TypedCapture {
    pub password: Option<Secret>,
    /// The method `password` was typed for: "password", or "keyboard-interactive" (one hidden
    /// password prompt, see [`single_password_prompt`]). The save offer needs it to be the method
    /// that logged in. Always set together with `password`.
    pub password_via: Option<&'static str>,
    pub passphrase: Option<Secret>,
    /// A saved (or looked-up) password was offered and the server refused it.
    pub saved_password_refused: bool,
    /// Set with `saved_password_refused` when the password came from an external password manager.
    pub refused_manager: Option<&'static str>,
    /// Hidden password rounds of keyboard-interactive answered since `password` was last set by the
    /// password method: by the user, or from the vault and not refused. More than one (an expiry
    /// flow, two PAM modules): which answer is the account password is unknown, so nothing is
    /// offered for saving.
    pub kbd_password_rounds: u32,
}

impl TypedCapture {
    /// Move everything out, leaving this capture empty. Dropping the result zeroises it.
    pub fn take(&mut self) -> TypedCapture {
        std::mem::take(self)
    }

    /// The method the captured password may be offered for, if any (see `should_offer_save`).
    pub fn offer_via(&self) -> Option<&'static str> {
        self.password.as_ref()?;
        match self.password_via {
            Some(VIA_KBD) if self.kbd_password_rounds > 1 => None,
            via => via,
        }
    }
}

pub type SharedCapture = Arc<Mutex<TypedCapture>>;

#[derive(Default)]
struct Offered {
    /// Hops whose saved password went out in this attempt, by either method: never twice.
    passwords: HashSet<usize>,
    /// Hops whose saved password went out as the answer to the password method.
    passwords_by_method: HashSet<usize>,
    /// Hops whose saved password went out as a keyboard-interactive answer, with the prompt text
    /// it answered: the same prompt asked again is a refusal, another one is not.
    passwords_by_kbd: HashMap<usize, String>,
    /// Last target keyboard-interactive password prompt answered by the user per hop, so a typo
    /// retry on the same prompt replaces the mistyped capture instead of counting as a second
    /// distinct password prompt or offering the mistyped password to save.
    typed_kbd_prompts: HashMap<usize, String>,
    passphrases: HashSet<(usize, PathBuf)>,
}

/// The method names the core announces (`Progress::Authenticating`).
pub const VIA_PASSWORD: &str = "password";
pub const VIA_KBD: &str = "keyboard-interactive";

/// What `Untrusted` puts where it cut server text short.
const CUT: char = '\u{2026}';

/// A keyboard-interactive round that asks for the account password and nothing else: exactly one
/// prompt, hidden (not echoed), not cut short, whose text names a password and does not look like
/// a one-time code, a new password or anything else (see [`looks_like_password_prompt`]), and
/// whose name and instructions hold none of the words of [`NOT_THE_PASSWORD`] either. Only such a
/// round may get the saved password, and only its typed answer is captured as the password.
pub(crate) fn is_single_password_prompt(req: &KbdIntRequest) -> bool {
    single_password_prompt(req)
}

fn single_password_prompt(req: &KbdIntRequest) -> bool {
    let [p] = req.prompts.as_slice() else {
        return false;
    };
    !p.echo
        && !p.text.as_str().contains(CUT)
        && looks_like_password_prompt(p.text.as_str())
        && [req.name.as_str(), req.instructions.as_str()]
            .iter()
            .all(|t| !t.contains(CUT) && !has_denied_word(&t.to_lowercase()))
}

fn has_denied_word(lower: &str) -> bool {
    lower
        .split(|c: char| !c.is_alphanumeric())
        .any(|w| NOT_THE_PASSWORD.contains(&w))
}

/// Words that make a prompt something other than the account password: one-time codes and second
/// factors, a password change, a confirmation. A prompt with any of them goes to the user.
const NOT_THE_PASSWORD: &[&str] = &[
    "tokencode",
    "radius",
    "securid",
    "oath",
    "rsa",
    "existing",
    "code",
    "codes",
    "otp",
    "totp",
    "hotp",
    "token",
    "verification",
    "verify",
    "pin",
    "passcode",
    "2fa",
    "mfa",
    "factor",
    "authenticator",
    "yubikey",
    "duo",
    "sms",
    "challenge",
    "response",
    "one",
    "onetime",
    "time",
    "new",
    "old",
    "current",
    "retype",
    "re",
    "reenter",
    "again",
    "confirm",
    "repeat",
];

/// `user@host`: one `@` with something on both sides, no spaces, only name characters.
fn is_account(s: &str) -> bool {
    s.matches('@').count() == 1
        && !s.starts_with('@')
        && !s.ends_with('@')
        && s.chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '.' | '-' | '_' | '@'))
}

/// The prompt (lowercase, trimmed) without the account part, in exactly these forms:
/// `(user@host) rest`, `user@host's rest`, and the whole of `password for user@host:`. Any other
/// text, including other words with an `@`, is returned as it is and checked word by word.
fn without_account(lower: &str) -> &str {
    let mut t = lower.trim();
    if let Some(rest) = t.strip_prefix('(')
        && let Some((acct, rest)) = rest.split_once(')')
        && is_account(acct)
    {
        t = rest.trim_start();
    } else if let Some((first, rest)) = t.split_once(char::is_whitespace)
        && let Some(acct) = first.strip_suffix("'s")
        && is_account(acct)
    {
        t = rest.trim_start();
    }
    if let Some(x) = t.strip_prefix("password for ")
        && is_account(x.strip_suffix(':').unwrap_or(x).trim_end())
    {
        return "password:";
    }
    t
}

/// The (server-controlled) prompt text asks for the account password: `Password:`,
/// `(user@host) Password:`, `Password for user@host:`, `user@host's password:`. Only the account
/// part of those exact forms is left out before the check; everything else, any word with an `@`
/// included, must name a password and hold no word of [`NOT_THE_PASSWORD`]. A false answer only
/// means the user is asked.
pub fn looks_like_password_prompt(text: &str) -> bool {
    let lower = text.to_lowercase();
    let rest = without_account(&lower);
    rest.split(|c: char| !c.is_alphanumeric())
        .any(|w| matches!(w, "password" | "passwd"))
        && !has_denied_word(rest)
}

/// Supplies saved secrets during one connection attempt, and **forgets them when the login is
/// complete**: the core keeps this prompter alive inside the session's handler for the whole life of
/// the connection (host-key callbacks), so without the wipe a locked vault would still leave the
/// decrypted passwords in an open session.
pub struct SavedSecretsPrompter {
    inner: Arc<dyn Prompter>,
    saved: Mutex<SavedSecrets>,
    offered: Mutex<Offered>,
    capture: SharedCapture,
    /// Hops whose authentication methods include the password method ([`password_hops`]). Only
    /// these may have their saved password sent as a keyboard-interactive answer: a hop where the
    /// user or ssh_config switched the password method off never gets it that way either.
    password_hops: HashSet<usize>,
    /// The external password manager lookups of this attempt. A slot it has a reference for is
    /// asked there; what the user types for such a slot is never captured for saving.
    external: Option<Arc<Attempt>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The hop indexes (jump hosts first, the target last, as in `Hop::index`) whose method list in
/// `opts` includes the password method.
pub fn password_hops(opts: &ConnectOptions) -> HashSet<usize> {
    opts.jumps
        .iter()
        .chain(std::iter::once(&opts.target))
        .enumerate()
        .filter(|(_, ep)| ep.auth.contains(&AuthMethod::Password))
        .map(|(i, _)| i)
        .collect()
}

impl SavedSecretsPrompter {
    /// `password_hops`: from [`password_hops`] on the options this attempt connects with.
    pub fn new(
        inner: Arc<dyn Prompter>,
        saved: SavedSecrets,
        capture: SharedCapture,
        password_hops: HashSet<usize>,
    ) -> SavedSecretsPrompter {
        SavedSecretsPrompter {
            inner,
            saved: Mutex::new(saved),
            offered: Mutex::new(Offered::default()),
            capture,
            password_hops,
            external: None,
        }
    }

    pub fn with_external(mut self, external: Option<Arc<Attempt>>) -> SavedSecretsPrompter {
        self.external = external;
        self
    }

    /// The attempt's lookups, when `use_` has a reference.
    fn lookup_for(&self, use_: Use) -> Option<Arc<Attempt>> {
        self.external.clone().filter(|e| e.has(use_))
    }

    /// The server wants something of `hop` again. If the manager's password was the latest answer
    /// and the server did not say that it took it ([`Progress::PartialSuccess`]), it was refused;
    /// the save offer and the kept password are about the target's only.
    fn note_refused(&self, attempt: &Attempt, hop: usize, is_target: bool) {
        if let Some(manager) = attempt.refused(Use::Password(hop))
            && is_target
        {
            let mut c = lock(&self.capture);
            c.saved_password_refused = true;
            c.refused_manager = Some(manager);
        }
    }

    /// Look `use_` up, for an answer that goes out at once.
    async fn from_manager(attempt: &Arc<Attempt>, use_: Use) -> Option<Secret> {
        let s = attempt.clone().fetch(use_).await?.ok()?;
        attempt.note_sent(use_);
        Some(s)
    }
}

impl Prompter for SavedSecretsPrompter {
    fn password(&self, req: PasswordRequest) -> BoxFuture<'_, Option<Secret>> {
        let idx = req.hop.index;
        let is_target = req.hop.index + 1 == req.hop.total;
        let external = self.lookup_for(Use::Password(idx));
        let first = req.attempt <= 1 && lock(&self.offered).passwords.insert(idx);
        // A slot with a reference never takes anything else, whatever `saved` holds.
        if first
            && external.is_none()
            && let Some(s) = lock(&self.saved).password(idx)
        {
            lock(&self.offered).passwords_by_method.insert(idx);
            return Box::pin(async move { Some(s) });
        }
        let sent_here = lock(&self.offered).passwords_by_method.contains(&idx);
        if !first && let Some(e) = &external {
            self.note_refused(e, idx, is_target);
        } else if req.attempt > 1 && sent_here && is_target && external.is_none() {
            // The password method sent the saved password and asks again: refused; never
            // offer it again. (Sent as a keyboard-interactive answer and asked for here is a
            // change of method, possibly a partial success: not taken as a refusal.)
            lock(&self.capture).saved_password_refused = true;
        }
        Box::pin(async move {
            if let Some(e) = &external {
                if first && let Some(s) = Self::from_manager(e, Use::Password(idx)).await {
                    lock(&self.offered).passwords_by_method.insert(idx);
                    return Some(s);
                }
                if e.unattended() {
                    return None;
                }
            }
            let ans = self.inner.password(req).await;
            if is_target
                && external.is_none()
                && let Some(a) = ans.as_ref().filter(|a| !a.is_empty())
            {
                let mut c = lock(&self.capture);
                c.password = Some(a.clone());
                c.password_via = Some(VIA_PASSWORD);
                c.kbd_password_rounds = 0;
            }
            ans
        })
    }

    fn key_passphrase(&self, req: PassphraseRequest) -> BoxFuture<'_, Option<Secret>> {
        let idx = req.hop.index;
        let is_target = req.hop.index + 1 == req.hop.total;
        let external = self.lookup_for(Use::Passphrase(idx));
        let first = req.attempt <= 1
            && lock(&self.offered)
                .passphrases
                .insert((idx, req.key_path.clone()));
        if first
            && external.is_none()
            && let Some(s) = lock(&self.saved).passphrase(idx)
        {
            return Box::pin(async move { Some(s) });
        }
        Box::pin(async move {
            if let Some(e) = &external {
                if first && let Some(s) = Self::from_manager(e, Use::Passphrase(idx)).await {
                    return Some(s);
                }
                if e.unattended() {
                    return None;
                }
            }
            let ans = self.inner.key_passphrase(req).await;
            if is_target
                && external.is_none()
                && let Some(a) = ans.as_ref().filter(|a| !a.is_empty())
            {
                lock(&self.capture).passphrase = Some(a.clone());
            }
            ans
        })
    }

    /// The proxy password is handed over at the moment the proxy is dialled and nowhere else: it
    /// never sits in `ConnectOptions`, so it cannot outlive the lease it came from (a lock
    /// before the dial means no password, not a stale one).
    /// A lookup that failed fails the connection: nobody is asked, and the proxy gets nothing.
    fn proxy_password(
        &self,
        _req: ProxyPasswordRequest,
    ) -> BoxFuture<'_, Result<Option<Secret>, String>> {
        let external = self.lookup_for(Use::ProxyPassword);
        Box::pin(async move {
            match external {
                Some(e) => e.fetch(Use::ProxyPassword).await.transpose(),
                None => Ok(lock(&self.saved).proxy_password()),
            }
        })
    }

    /// Many servers (PAM) ask for the account password through keyboard-interactive. The saved
    /// password answers such a round **only** when all of these hold:
    /// * it is the target host (a jump host's prompt is never answered from the vault here);
    /// * the hop's methods include the password method (`password_hops`): if the bookmark or
    ///   ssh_config switched it off, the saved password does not go out this way either;
    /// * the round is [`single_password_prompt`]: one hidden prompt, not cut short, that names a
    ///   password, with no word of a one-time code, a second factor or a password change in the
    ///   prompt, the name or the instructions;
    /// * a saved password for this hop is in `saved`: it came through `load_saved_secrets`, so it
    ///   passed the same destination binding as for the password method, and the lease is still
    ///   current (a lock since then means none);
    /// * it has not gone out yet in this attempt, by either method (`Offered::passwords`).
    ///
    /// Anything else goes to the user. Only the same prompt asked again after it was sent here is
    /// taken as a refusal (the refused notice is set).
    fn keyboard_interactive(&self, req: KbdIntRequest) -> BoxFuture<'_, Option<Vec<Secret>>> {
        let idx = req.hop.index;
        let is_target = req.hop.index + 1 == req.hop.total;
        let password_round = is_target && single_password_prompt(&req);
        let prompt = req
            .prompts
            .first()
            .map(|p| p.text.as_str().to_string())
            .unwrap_or_default();
        let external = self.lookup_for(Use::Password(idx));
        let may_send = password_round && self.password_hops.contains(&idx);
        // One lock at a time (the guard is dropped at the end of this statement).
        let saved = if may_send && external.is_none() {
            lock(&self.saved).password(idx)
        } else {
            None
        };
        Box::pin(async move {
            // A looked-up password follows the same rule as a saved one (cached: one lookup).
            let saved = match (saved, &external) {
                (_, Some(e)) if may_send => e
                    .clone()
                    .fetch(Use::Password(idx))
                    .await
                    .and_then(Result::ok),
                (saved, _) => saved,
            };
            if let Some(s) = saved {
                let (first, same_prompt_again) = {
                    let mut offered = lock(&self.offered);
                    let first = offered.passwords.insert(idx);
                    if first {
                        offered.passwords_by_kbd.insert(idx, prompt.clone());
                    }
                    let again = offered.passwords_by_kbd.get(&idx) == Some(&prompt);
                    if !first && again {
                        offered.passwords_by_kbd.remove(&idx);
                    }
                    (first, !first && again)
                };
                if first {
                    // A password round, answered from the vault (counts for the save offer).
                    lock(&self.capture).kbd_password_rounds += 1;
                    if let Some(e) = &external {
                        e.note_sent(Use::Password(idx));
                    }
                    return Some(vec![s]);
                }
                if same_prompt_again {
                    // Sent here, and the same prompt comes again: refused. That round does not count.
                    match &external {
                        Some(e) => self.note_refused(e, idx, is_target),
                        None => lock(&self.capture).saved_password_refused = true,
                    }
                    let mut c = lock(&self.capture);
                    c.kbd_password_rounds = c.kbd_password_rounds.saturating_sub(1);
                }
            }
            if let Some(e) = &external {
                // The manager does not answer this one, so its outcome says nothing about it.
                if lock(&self.offered).passwords_by_method.contains(&idx) {
                    self.note_refused(e, idx, is_target);
                } else {
                    // Sent in this exchange, and the server went on to another question: it may
                    // well have taken the password.
                    e.not_refused(Use::Password(idx));
                }
                if password_round && e.unattended() {
                    return None;
                }
            }
            let ans = self.inner.keyboard_interactive(req).await;
            if password_round
                && external.is_none()
                && let Some([a]) = ans.as_deref()
                && !a.is_empty()
            {
                // Keep the first typed answer across distinct prompts (an expiry flow, two PAM
                // modules: more than one round offers nothing), but replace the mistyped answer
                // when the user retries the exact same prompt.
                let same_typed_prompt = {
                    let mut offered = lock(&self.offered);
                    let prev = offered.typed_kbd_prompts.insert(idx, prompt);
                    prev.as_deref() == offered.typed_kbd_prompts.get(&idx).map(String::as_str)
                };
                let mut c = lock(&self.capture);
                if c.password_via != Some(VIA_KBD) {
                    c.password = Some(a.clone());
                    c.password_via = Some(VIA_KBD);
                    c.kbd_password_rounds += 1;
                } else if same_typed_prompt && c.kbd_password_rounds == 1 {
                    c.password = Some(a.clone());
                } else {
                    c.kbd_password_rounds += 1;
                }
            }
            ans
        })
    }

    fn user_name(&self, req: UserRequest) -> BoxFuture<'_, Option<String>> {
        self.inner.user_name(req)
    }

    fn confirm_unknown_host(&self, info: UnknownHost) -> BoxFuture<'_, bool> {
        self.inner.confirm_unknown_host(info)
    }

    fn confirm_changed_host_key(&self, info: ChangedHostKey) -> BoxFuture<'_, bool> {
        self.inner.confirm_changed_host_key(info)
    }

    fn is_interactive(&self) -> bool {
        self.inner.is_interactive()
    }

    fn progress(&self, p: Progress) {
        if let Progress::PartialSuccess { hop, method } = &p
            && let Some(e) = &self.external
        {
            match method {
                AuthMethod::Password | AuthMethod::KeyboardInteractive => {
                    e.accepted(Use::Password(hop.index));
                }
                AuthMethod::PublicKey | AuthMethod::Agent => {
                    e.accepted(Use::Passphrase(hop.index));
                }
            }
        }
        if matches!(p, Progress::Connected) {
            // Logged in: nothing will ask for a saved secret again. Dropping zeroises them.
            lock(&self.saved).release();
            if let Some(e) = &self.external {
                e.release();
            }
        }
        self.inner.progress(p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::executor::block_on;
    use nekoterm_core::ssh::{Hop, KbdPrompt, Untrusted};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Answers with a fixed typed secret and counts the questions.
    struct Typed {
        answer: Option<&'static str>,
        asked: AtomicUsize,
        kbd_asked: AtomicUsize,
    }
    impl Typed {
        fn new(answer: Option<&'static str>) -> Arc<Typed> {
            Arc::new(Typed {
                answer,
                asked: AtomicUsize::new(0),
                kbd_asked: AtomicUsize::new(0),
            })
        }
    }
    impl Prompter for Typed {
        fn password(&self, _: PasswordRequest) -> BoxFuture<'_, Option<Secret>> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            let a = self.answer.map(Secret::new);
            Box::pin(async move { a })
        }
        fn key_passphrase(&self, _: PassphraseRequest) -> BoxFuture<'_, Option<Secret>> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            let a = self.answer.map(Secret::new);
            Box::pin(async move { a })
        }
        fn keyboard_interactive(&self, r: KbdIntRequest) -> BoxFuture<'_, Option<Vec<Secret>>> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            let n = r.prompts.len();
            // "kbd" for the first round, then "kbd2", "kbd3", ...
            let k = self.kbd_asked.fetch_add(1, Ordering::SeqCst);
            let a = if k == 0 {
                "kbd".to_string()
            } else {
                format!("kbd{}", k + 1)
            };
            Box::pin(async move { Some((0..n).map(|_| Secret::new(a.as_str())).collect()) })
        }
        fn user_name(&self, _: nekoterm_core::ssh::UserRequest) -> BoxFuture<'_, Option<String>> {
            Box::pin(async { Some("typed-user".to_string()) })
        }
        fn confirm_unknown_host(&self, _: UnknownHost) -> BoxFuture<'_, bool> {
            Box::pin(async { true })
        }
        fn confirm_changed_host_key(&self, _: ChangedHostKey) -> BoxFuture<'_, bool> {
            Box::pin(async { false })
        }
    }

    fn hop(index: usize, total: usize) -> Hop {
        Hop {
            host: "h".into(),
            port: 22,
            user: "u".into(),
            index,
            total,
        }
    }
    fn pw(index: usize, total: usize, attempt: u32) -> PasswordRequest {
        PasswordRequest {
            hop: hop(index, total),
            attempt,
            refused_before: None,
        }
    }
    fn pp(index: usize, total: usize, attempt: u32, path: &str) -> PassphraseRequest {
        PassphraseRequest {
            hop: hop(index, total),
            key_path: PathBuf::from(path),
            attempt,
        }
    }
    fn text(s: &Option<Secret>) -> Option<String> {
        s.as_ref().map(|s| s.expose().to_string())
    }
    fn saved(pairs: &[(usize, &str)], phrases: &[(usize, &str)]) -> SavedSecrets {
        let mut s = SavedSecrets::none();
        for (i, p) in pairs {
            s.typed_mut().passwords.insert(*i, Secret::new(*p));
        }
        for (i, p) in phrases {
            s.typed_mut().passphrases.insert(*i, Secret::new(*p));
        }
        s
    }
    fn make(inner: Arc<Typed>, s: SavedSecrets) -> (SavedSecretsPrompter, SharedCapture) {
        // Every hop has the password method.
        make_hops(inner, s, (0..8).collect())
    }
    fn make_hops(
        inner: Arc<Typed>,
        s: SavedSecrets,
        password_hops: HashSet<usize>,
    ) -> (SavedSecretsPrompter, SharedCapture) {
        let cap: SharedCapture = Arc::default();
        (
            SavedSecretsPrompter::new(inner, s, cap.clone(), password_hops),
            cap,
        )
    }

    #[test]
    fn saved_secrets_are_forgotten_once_the_login_is_complete() {
        let inner = Typed::new(Some("typed"));
        let (p, _) = make(inner.clone(), saved(&[(0, "saved")], &[(0, "phrase")]));
        assert!(!lock(&p.saved).is_empty());
        p.progress(Progress::Authenticating {
            user: "u".into(),
            method: "password",
        });
        assert!(
            !lock(&p.saved).is_empty(),
            "still needed while authenticating"
        );
        p.progress(Progress::Connected);
        assert!(
            lock(&p.saved).is_empty(),
            "nothing is kept in a live session"
        );
    }

    #[test]
    fn saved_password_answers_without_asking() {
        let inner = Typed::new(Some("typed"));
        let (p, cap) = make(inner.clone(), saved(&[(0, "saved")], &[]));
        assert_eq!(
            text(&block_on(p.password(pw(0, 1, 1)))).as_deref(),
            Some("saved")
        );
        assert_eq!(inner.asked.load(Ordering::SeqCst), 0);
        assert!(
            lock(&cap).password.is_none(),
            "a saved value is not 'typed'"
        );
    }

    #[test]
    fn a_refused_saved_password_is_not_retried_and_the_typed_one_is_captured() {
        let inner = Typed::new(Some("typed"));
        let (p, cap) = make(inner.clone(), saved(&[(0, "saved")], &[]));
        assert_eq!(
            text(&block_on(p.password(pw(0, 1, 1)))).as_deref(),
            Some("saved")
        );
        assert_eq!(
            text(&block_on(p.password(pw(0, 1, 2)))).as_deref(),
            Some("typed")
        );
        assert_eq!(inner.asked.load(Ordering::SeqCst), 1);
        let got = lock(&cap).take();
        assert_eq!(text(&got.password).as_deref(), Some("typed"));
        assert!(got.saved_password_refused);
        assert!(lock(&cap).password.is_none(), "take() empties the capture");
        assert!(!lock(&cap).saved_password_refused);
    }

    #[test]
    fn a_second_first_attempt_does_not_reuse_the_saved_password() {
        // The server re-asks on attempt 1 again (for example after a keyboard-interactive round).
        let inner = Typed::new(Some("typed"));
        let (p, _) = make(inner.clone(), saved(&[(0, "saved")], &[]));
        assert_eq!(
            text(&block_on(p.password(pw(0, 1, 1)))).as_deref(),
            Some("saved")
        );
        assert_eq!(
            text(&block_on(p.password(pw(0, 1, 1)))).as_deref(),
            Some("typed")
        );
        assert_eq!(inner.asked.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn missing_secret_asks_the_user_and_captures_only_the_target() {
        let inner = Typed::new(Some("typed"));
        let (p, cap) = make(inner.clone(), SavedSecrets::default());
        // A jump hop (index 0 of 2): asked, but not captured.
        assert_eq!(
            text(&block_on(p.password(pw(0, 2, 1)))).as_deref(),
            Some("typed")
        );
        assert!(lock(&cap).password.is_none());
        // The target (index 1 of 2).
        assert_eq!(
            text(&block_on(p.password(pw(1, 2, 1)))).as_deref(),
            Some("typed")
        );
        assert_eq!(text(&lock(&cap).password).as_deref(), Some("typed"));
        assert_eq!(inner.asked.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn cancelled_or_empty_answers_are_not_captured() {
        let (p, cap) = make(Typed::new(None), SavedSecrets::default());
        assert!(block_on(p.password(pw(0, 1, 1))).is_none());
        let (p2, cap2) = make(Typed::new(Some("")), SavedSecrets::default());
        assert!(block_on(p2.password(pw(0, 1, 1))).is_some());
        assert!(lock(&cap).password.is_none() && lock(&cap2).password.is_none());
    }

    #[test]
    fn hop_secrets_are_matched_by_index() {
        let inner = Typed::new(Some("typed"));
        let (p, _) = make(
            inner.clone(),
            saved(&[(0, "jump-pw"), (1, "target-pw")], &[]),
        );
        assert_eq!(
            text(&block_on(p.password(pw(1, 2, 1)))).as_deref(),
            Some("target-pw")
        );
        assert_eq!(
            text(&block_on(p.password(pw(0, 2, 1)))).as_deref(),
            Some("jump-pw")
        );
        assert_eq!(inner.asked.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn passphrase_is_offered_once_per_key_and_never_again_after_refusal() {
        let inner = Typed::new(Some("typed-phrase"));
        let (p, cap) = make(inner.clone(), saved(&[], &[(0, "saved-phrase")]));
        assert_eq!(
            text(&block_on(p.key_passphrase(pp(0, 1, 1, "/k/a")))).as_deref(),
            Some("saved-phrase")
        );
        // Refused: attempt 2 for the same key goes to the user.
        assert_eq!(
            text(&block_on(p.key_passphrase(pp(0, 1, 2, "/k/a")))).as_deref(),
            Some("typed-phrase")
        );
        // A different key gets the saved passphrase once.
        assert_eq!(
            text(&block_on(p.key_passphrase(pp(0, 1, 1, "/k/b")))).as_deref(),
            Some("saved-phrase")
        );
        assert_eq!(inner.asked.load(Ordering::SeqCst), 1);
        assert_eq!(
            text(&lock(&cap).take().passphrase).as_deref(),
            Some("typed-phrase")
        );
    }

    #[test]
    fn the_user_name_question_goes_to_the_real_prompter() {
        let inner = Typed::new(None);
        let (p, _) = make(inner.clone(), SavedSecrets::default());
        let req = nekoterm_core::ssh::UserRequest {
            hop: hop(0, 1),
            suggestion: "me".into(),
        };
        assert_eq!(block_on(p.user_name(req)).as_deref(), Some("typed-user"));
    }

    #[test]
    fn everything_else_is_delegated() {
        let inner = Typed::new(None);
        let (p, _) = make(inner.clone(), SavedSecrets::default());
        let kbd = KbdIntRequest {
            hop: hop(0, 1),
            name: Untrusted::line("n", 80),
            instructions: Untrusted::line("i", 80),
            prompts: vec![KbdPrompt {
                text: Untrusted::line("Code:", 80),
                echo: false,
            }],
        };
        let r = block_on(p.keyboard_interactive(kbd)).expect("answers");
        assert_eq!(r[0].expose(), "kbd");
        assert_eq!(inner.asked.load(Ordering::SeqCst), 1);
        let info = UnknownHost {
            hop: hop(0, 1),
            key_type: "ssh-ed25519".into(),
            fingerprint: "SHA256:x".into(),
            other_known_types: vec![],
            session_only: false,
        };
        assert!(block_on(p.confirm_unknown_host(info)));
    }

    /// One keyboard-interactive round on hop `index` of `total`: `(prompt text, echo)` per prompt.
    fn kbd(index: usize, total: usize, prompts: &[(&str, bool)]) -> KbdIntRequest {
        KbdIntRequest {
            hop: hop(index, total),
            name: Untrusted::line("", 80),
            instructions: Untrusted::line("", 80),
            prompts: prompts
                .iter()
                .map(|(t, echo)| KbdPrompt {
                    text: Untrusted::line(t, 200),
                    echo: *echo,
                })
                .collect(),
        }
    }
    fn answers(a: Option<Vec<Secret>>) -> Vec<String> {
        a.unwrap_or_default()
            .iter()
            .map(|s| s.expose().to_string())
            .collect()
    }

    /// Owner report (rc.4): a PAM server (the built-in macOS sshd among them) asks for the password
    /// through keyboard-interactive, one hidden "Password:" or "(user@host) Password:" prompt. The
    /// saved password answers it once, without asking the user.
    #[test]
    fn one_hidden_password_prompt_gets_the_saved_password_once() {
        for prompt in [
            "Password:",
            "Password: ",
            "(u@h) Password:",
            "(tester@host.example) Password:",
            "Password for u@h:",
            "u@h's password:",
        ] {
            let inner = Typed::new(Some("typed"));
            let (p, cap) = make(inner.clone(), saved(&[(0, "saved")], &[]));
            let got = answers(block_on(p.keyboard_interactive(kbd(
                0,
                1,
                &[(prompt, false)],
            ))));
            assert_eq!(got, vec!["saved"], "{prompt}");
            assert_eq!(inner.asked.load(Ordering::SeqCst), 0, "{prompt}");
            assert!(lock(&cap).password.is_none(), "a saved value is not typed");
            // A second round asking the same: the saved one was refused. The user is asked, and
            // the notice is set.
            let got = answers(block_on(p.keyboard_interactive(kbd(
                0,
                1,
                &[(prompt, false)],
            ))));
            assert_eq!(got, vec!["kbd"], "{prompt}");
            assert_eq!(inner.asked.load(Ordering::SeqCst), 1, "{prompt}");
            let c = lock(&cap).take();
            assert!(c.saved_password_refused, "{prompt}");
            assert_eq!(text(&c.password).as_deref(), Some("kbd"), "{prompt}");
            assert_eq!(
                c.offer_via(),
                Some(VIA_KBD),
                "the refused round does not count"
            );
        }
    }

    /// Once the saved password went out through keyboard-interactive, the password method does not
    /// send it again in the same attempt: the user is asked. And the other way round. The method
    /// changed, so this is not taken as a refusal (it can be a partial success, for example
    /// `AuthenticationMethods password,keyboard-interactive`): no refused notice.
    #[test]
    fn the_saved_password_goes_out_once_across_both_methods() {
        // Keyboard-interactive first (PreferredAuthentications in ssh_config), then password.
        let inner = Typed::new(Some("typed"));
        let (p, cap) = make(inner.clone(), saved(&[(0, "saved")], &[]));
        let got = answers(block_on(p.keyboard_interactive(kbd(
            0,
            1,
            &[("Password:", false)],
        ))));
        assert_eq!(got, vec!["saved"]);
        assert_eq!(
            text(&block_on(p.password(pw(0, 1, 1)))).as_deref(),
            Some("typed")
        );
        assert_eq!(inner.asked.load(Ordering::SeqCst), 1);
        let c = lock(&cap).take();
        assert!(!c.saved_password_refused, "another method asked");
        assert_eq!(text(&c.password).as_deref(), Some("typed"));

        // Password first (the store's order), then keyboard-interactive.
        let inner = Typed::new(Some("typed"));
        let (p, cap) = make(inner.clone(), saved(&[(0, "saved")], &[]));
        assert_eq!(
            text(&block_on(p.password(pw(0, 1, 1)))).as_deref(),
            Some("saved")
        );
        let got = answers(block_on(p.keyboard_interactive(kbd(
            0,
            1,
            &[("Password:", false)],
        ))));
        assert_eq!(got, vec!["kbd"], "not sent a second time");
        assert_eq!(inner.asked.load(Ordering::SeqCst), 1);
        assert!(
            !lock(&cap).saved_password_refused,
            "sent by the password method; keyboard-interactive asking is not a refusal"
        );
    }

    /// Review of 0db4cf3: a later keyboard-interactive round with a different password-looking
    /// prompt (an expiry flow asking for the existing password, a second PAM module) is not a
    /// refusal of the saved one. Only the same prompt asked again is.
    #[test]
    fn a_different_second_password_round_is_not_a_refusal() {
        let inner = Typed::new(Some("typed"));
        let (p, cap) = make(inner.clone(), saved(&[(0, "saved")], &[]));
        let got = answers(block_on(p.keyboard_interactive(kbd(
            0,
            1,
            &[("Password:", false)],
        ))));
        assert_eq!(got, vec!["saved"]);
        let got = answers(block_on(p.keyboard_interactive(kbd(
            0,
            1,
            &[("Enter login password:", false)],
        ))));
        assert_eq!(got, vec!["kbd"], "the user is asked");
        let c = lock(&cap).take();
        assert!(!c.saved_password_refused);
        assert_eq!(
            c.offer_via(),
            None,
            "two password rounds: the typed one may not be the account password"
        );
    }

    /// Review of 0db4cf3: a hop whose methods do not include the password method (switched off in
    /// the bookmark or by ssh_config) never gets its saved password through keyboard-interactive.
    #[test]
    fn no_password_method_means_no_saved_password_for_keyboard_interactive() {
        let inner = Typed::new(Some("typed"));
        let (p, _) = make_hops(inner.clone(), saved(&[(0, "saved")], &[]), HashSet::new());
        let got = answers(block_on(p.keyboard_interactive(kbd(
            0,
            1,
            &[("Password:", false)],
        ))));
        assert_eq!(got, vec!["kbd"]);
        assert_eq!(inner.asked.load(Ordering::SeqCst), 1);
        // Hop 1 of 2 is the target; only hop 0 (the jump) has the password method.
        let inner = Typed::new(Some("typed"));
        let (p, _) = make_hops(inner.clone(), saved(&[(1, "saved")], &[]), [0].into());
        let got = answers(block_on(p.keyboard_interactive(kbd(
            1,
            2,
            &[("Password:", false)],
        ))));
        assert_eq!(got, vec!["kbd"]);
    }

    #[test]
    fn password_hops_follow_each_hops_methods() {
        let mut o = ConnectOptions {
            jumps: vec![
                nekoterm_core::ssh::Endpoint::new("j1", 22, "u"),
                nekoterm_core::ssh::Endpoint::new("j2", 22, "u"),
            ],
            ..ConnectOptions::default()
        };
        o.jumps[1].auth = vec![AuthMethod::PublicKey];
        o.target.auth = vec![AuthMethod::KeyboardInteractive, AuthMethod::Password];
        assert_eq!(password_hops(&o), [0, 2].into());
        o.target.auth = vec![AuthMethod::Agent, AuthMethod::KeyboardInteractive];
        assert_eq!(password_hops(&o), [0].into());
    }

    /// Review of 0db4cf3: the name and instructions of the round are checked too, and a prompt
    /// that was cut short is never answered from the vault.
    #[test]
    fn name_instructions_and_truncation_stop_the_saved_password() {
        let mut with_name = kbd(0, 1, &[("Password:", false)]);
        with_name.name = Untrusted::line("RADIUS challenge", 80);
        let mut with_instr = kbd(0, 1, &[("Password:", false)]);
        with_instr.instructions = Untrusted::text("Enter your SecurID tokencode", 12);
        let mut with_otp = kbd(0, 1, &[("Password:", false)]);
        with_otp.instructions = Untrusted::text("Use your one-time code", 12);
        let long = format!("Password:{}", " ".repeat(10) + &"x".repeat(300));
        let cut = kbd(0, 1, &[(long.as_str(), false)]);
        for (what, req) in [
            ("name", with_name),
            ("instructions", with_instr),
            ("otp instructions", with_otp),
            ("truncated", cut),
        ] {
            let inner = Typed::new(Some("typed"));
            let (p, _) = make(inner.clone(), saved(&[(0, "saved")], &[]));
            let got = answers(block_on(p.keyboard_interactive(req)));
            assert_eq!(got, vec!["kbd"], "{what}");
        }
    }

    /// Review of 0db4cf3: with two hidden password rounds answered by the user, the first answer
    /// stays captured, and nothing is offered for saving (which one logged in is unknown).
    #[test]
    fn two_typed_password_rounds_keep_the_first_and_offer_nothing() {
        let inner = Typed::new(Some("typed"));
        let (p, cap) = make(inner.clone(), SavedSecrets::none());
        for prompt in ["Password:", "Enter login password:"] {
            block_on(p.keyboard_interactive(kbd(0, 1, &[(prompt, false)])));
        }
        let c = lock(&cap).take();
        assert_eq!(
            text(&c.password).as_deref(),
            Some("kbd"),
            "the first answer"
        );
        assert_eq!(c.offer_via(), None);
        // One round: offered for keyboard-interactive.
        let (p, cap) = make(Typed::new(Some("typed")), SavedSecrets::none());
        block_on(p.keyboard_interactive(kbd(0, 1, &[("Password:", false)])));
        assert_eq!(lock(&cap).take().offer_via(), Some(VIA_KBD));
        // A password-method answer after keyboard-interactive rounds is its own capture.
        let (p, cap) = make(Typed::new(Some("typed")), SavedSecrets::none());
        for _ in 0..2 {
            block_on(p.keyboard_interactive(kbd(0, 1, &[("Password:", false)])));
        }
        block_on(p.password(pw(0, 1, 1)));
        let c = lock(&cap).take();
        assert_eq!(text(&c.password).as_deref(), Some("typed"));
        assert_eq!(c.offer_via(), Some(VIA_PASSWORD));
    }

    /// The saved password never answers more than one prompt, an echoed prompt, a prompt that
    /// looks like a one-time code, or a jump host's prompt. Those go to the user.
    #[test]
    fn the_saved_password_never_answers_other_keyboard_interactive_prompts() {
        let cases: Vec<(&str, KbdIntRequest)> = vec![
            (
                "two prompts",
                kbd(0, 1, &[("Password:", false), ("Password:", false)]),
            ),
            ("echoed", kbd(0, 1, &[("Password:", true)])),
            ("code", kbd(0, 1, &[("Verification code:", false)])),
            ("otp", kbd(0, 1, &[("One-time password:", false)])),
            ("otp2", kbd(0, 1, &[("Password + OTP:", false)])),
            ("token", kbd(0, 1, &[("Enter your token password:", false)])),
            ("passcode", kbd(0, 1, &[("Passcode:", false)])),
            ("2fa", kbd(0, 1, &[("2FA password:", false)])),
            ("pin", kbd(0, 1, &[("PIN:", false)])),
            ("new", kbd(0, 1, &[("New password:", false)])),
            ("retype", kbd(0, 1, &[("Retype new password:", false)])),
            ("not a password", kbd(0, 1, &[("Response:", false)])),
            ("empty", kbd(0, 1, &[("", false)])),
            ("jump hop", kbd(0, 2, &[("Password:", false)])),
        ];
        for (what, req) in cases {
            let inner = Typed::new(Some("typed"));
            // Both hops have a saved password: the jump hop's must not go out either.
            let (p, cap) = make(inner.clone(), saved(&[(0, "saved"), (1, "saved1")], &[]));
            let got = answers(block_on(p.keyboard_interactive(req)));
            assert!(got.iter().all(|a| a == "kbd"), "{what}: {got:?}");
            assert_eq!(inner.asked.load(Ordering::SeqCst), 1, "{what}");
            let c = lock(&cap).take();
            assert!(!c.saved_password_refused, "{what}");
            assert!(
                c.password.is_none(),
                "{what}: only a password prompt is captured"
            );
        }
    }

    /// Without a saved password the user's answer to one hidden password prompt on the target is
    /// captured as the password (for the save offer).
    #[test]
    fn a_typed_keyboard_interactive_password_is_captured() {
        let inner = Typed::new(Some("typed"));
        let (p, cap) = make(inner.clone(), SavedSecrets::none());
        let got = answers(block_on(p.keyboard_interactive(kbd(
            0,
            1,
            &[("(u@h) Password:", false)],
        ))));
        assert_eq!(got, vec!["kbd"]);
        let c = lock(&cap).take();
        assert_eq!(text(&c.password).as_deref(), Some("kbd"));
        assert_eq!(c.password_via, Some(VIA_KBD));
        assert!(!c.saved_password_refused);
        // A jump hop's answer is not captured.
        block_on(p.keyboard_interactive(kbd(0, 2, &[("Password:", false)])));
        assert!(lock(&cap).take().password.is_none());
        // The password method marks its own.
        block_on(p.password(pw(0, 1, 1)));
        let c = lock(&cap).take();
        assert_eq!(text(&c.password).as_deref(), Some("typed"));
        assert_eq!(c.password_via, Some(VIA_PASSWORD));
    }

    #[test]
    fn password_prompt_texts() {
        for t in [
            "Password:",
            "password: ",
            "(alice@code-server.example) Password:",
            "Password for root@new.example:",
            "bob@pin-host's password:",
            "Passwd:",
        ] {
            assert!(looks_like_password_prompt(t), "{t}");
        }
        for t in [
            "",
            "Verification code:",
            "Enter passphrase for key:",
            "(current) UNIX password:",
            "Re-enter password:",
            "Password (again):",
            "Confirm password:",
            "One time password:",
            "Duo two-factor login",
            "Response:",
            // Review of 0db4cf3: words with an @ outside the exact account forms are checked.
            "Password and code@now:",
            "Password or token@example:",
            "(u@h) Password + otp@x:",
            "Enter tokencode password:",
            "RADIUS password:",
            "SecurID password:",
            "OATH password:",
            "RSA password:",
            "Enter existing login password:",
        ] {
            assert!(!looks_like_password_prompt(t), "{t}");
        }
    }

    #[test]
    fn debug_output_never_shows_secrets() {
        let s = saved(&[(0, "hunter2")], &[(0, "correct horse")]);
        let d = format!("{s:?}");
        assert!(
            !d.contains("hunter2") && !d.contains("correct horse"),
            "{d}"
        );
        let c = TypedCapture {
            password: Some(Secret::new("hunter2")),
            password_via: Some(VIA_PASSWORD),
            passphrase: None,
            saved_password_refused: false,
            refused_manager: None,
            kbd_password_rounds: 0,
        };
        assert!(!format!("{c:?}").contains("hunter2"));
    }

    #[test]
    fn the_proxy_password_is_handed_over_on_request_and_is_never_in_the_options() {
        let mut s = SavedSecrets::none();
        s.typed_mut().proxy_password = Some(Secret::new("pxpw"));
        let (p, _) = make(Typed::new(None), s);
        let req = || ProxyPasswordRequest {
            proxy_host: "p".into(),
            proxy_port: 1,
            username: "x".into(),
        };
        assert_eq!(
            block_on(p.proxy_password(req()))
                .expect("no lookup")
                .map(|x| x.expose().to_string())
                .as_deref(),
            Some("pxpw")
        );
    }

    // ---- loading from a store, and the lock (invariants 1 and 2)

    fn weak_store() -> Store {
        let store = Store::open_in_memory().expect("store");
        store
            .update_settings(|s| {
                s.secret_backend = nekoterm_store::settings::SecretBackendChoice::Vault
            })
            .expect("settings");
        store
            .vault()
            .with_params(nekoterm_store::crypto::KdfParams::weak_for_tests())
            .init("pw")
            .expect("init");
        store
    }

    fn save(store: &Store, key: SecretKey, v: &str) {
        let vault = store.vault();
        store
            .save_secret(&vault, &key, &nekoterm_store::SecretString::new(v), None)
            .expect("save");
    }

    #[test]
    fn load_follows_the_plan_hops_and_owners() {
        use super::super::mapping::{PlanDefaults, plan_from_bookmark};
        use nekoterm_store::Session;
        use nekoterm_store::model::{InlineHost, JumpHost};
        let store = weak_store();
        let bastion = store
            .create_bookmark(Bookmark::ssh("bastion", "b", "ops"))
            .expect("bastion");
        let mut b = Bookmark::ssh("t", "h", "u");
        let Session::Ssh(s) = &mut b.session else {
            panic!()
        };
        s.proxy = Some(nekoterm_store::model::Proxy::Socks5 {
            host: "px".into(),
            port: 1,
            username: None,
        });
        s.jump_chain = vec![
            JumpHost::Bookmark {
                bookmark_id: bastion.id.clone(),
            },
            JumpHost::Inline(InlineHost {
                id: "ih".into(),
                host: "inl".into(),
                port: 22,
                username: "i".into(),
                auth_order: vec![],
                key_path: None,
                use_agent: true,
                extra: Default::default(),
            }),
        ];
        let b = store.create_bookmark(b).expect("bookmark");
        let bc = bastion.clone();
        let lookup = move |id: &str| (id == bc.id).then(|| bc.clone());
        let plan = plan_from_bookmark(&b, &lookup, &PlanDefaults::default()).expect("plan");
        save(&store, SecretKey::password(&bastion.id), "bastion-pw");
        save(
            &store,
            SecretKey::new(&b.id, slots::hop_password("ih")),
            "inline-pw",
        );
        save(&store, SecretKey::password(&b.id), "target-pw");
        save(&store, SecretKey::passphrase(&b.id), "target-phrase");
        save(&store, SecretKey::proxy_password(&b.id), "proxy-pw");
        let vault = store.vault();
        let got = load_saved_secrets(&store, &vault, store.lock_token(), &b, &plan).expect("load");
        assert!(got.unbound.is_empty());
        let s = got.saved;
        assert_eq!(
            s.password(0).map(|x| x.expose().to_string()).as_deref(),
            Some("bastion-pw")
        );
        assert_eq!(
            s.password(1).map(|x| x.expose().to_string()).as_deref(),
            Some("inline-pw")
        );
        assert_eq!(
            s.password(2).map(|x| x.expose().to_string()).as_deref(),
            Some("target-pw")
        );
        assert_eq!(
            s.passphrase(2).map(|x| x.expose().to_string()).as_deref(),
            Some("target-phrase")
        );
        assert!(s.passphrase(0).is_none() && s.passphrase(1).is_none());
        assert_eq!(
            s.proxy_password()
                .map(|x| x.expose().to_string())
                .as_deref(),
            Some("proxy-pw")
        );
        // Nothing saved: all empty, no error.
        let other = store
            .create_bookmark(Bookmark::ssh("o", "oh", "ou"))
            .expect("other");
        let plan2 =
            plan_from_bookmark(&other, &|_: &str| None, &PlanDefaults::default()).expect("plan");
        assert!(
            load_saved_secrets(&store, &vault, store.lock_token(), &other, &plan2)
                .expect("load")
                .saved
                .is_empty()
        );
        // A locked vault passes the store's error through.
        vault.lock();
        assert!(matches!(
            load_saved_secrets(&store, &vault, store.lock_token(), &b, &plan),
            Err(nekoterm_store::Error::VaultLocked)
        ));
    }

    #[test]
    fn locking_while_an_attempt_is_running_stops_the_saved_password_being_used() {
        // The reproduced bug: lock the vault while the host-key prompt is up, then answer.
        use super::super::mapping::{PlanDefaults, plan_from_bookmark};
        let store = weak_store();
        let b = store
            .create_bookmark(Bookmark::ssh("t", "h", "u"))
            .expect("bookmark");
        save(&store, SecretKey::password(&b.id), "saved-pw");
        let plan = plan_from_bookmark(&b, &|_: &str| None, &PlanDefaults::default()).expect("plan");
        let vault = store.vault();
        let loaded =
            load_saved_secrets(&store, &vault, store.lock_token(), &b, &plan).expect("load");
        let inner = Typed::new(Some("typed-after-lock"));
        let (p, _) = make(inner.clone(), loaded.saved);
        // The attempt is in flight (nothing asked for a password yet) and the user locks.
        vault.lock();
        let got = block_on(p.password(pw(0, 1, 1)));
        assert_eq!(
            text(&got).as_deref(),
            Some("typed-after-lock"),
            "the saved password was not offered; the user was asked"
        );
        assert_eq!(inner.asked.load(Ordering::SeqCst), 1);
        assert!(lock(&p.saved).is_stale());
    }

    #[test]
    fn a_prepare_result_from_before_the_lock_is_stale_on_arrival() {
        use super::super::mapping::{PlanDefaults, plan_from_bookmark};
        let store = weak_store();
        let b = store
            .create_bookmark(Bookmark::ssh("t", "h", "u"))
            .expect("bookmark");
        save(&store, SecretKey::password(&b.id), "saved-pw");
        let plan = plan_from_bookmark(&b, &|_: &str| None, &PlanDefaults::default()).expect("plan");
        let vault = store.vault();
        let token = store.lock_token();
        let loaded = load_saved_secrets(&store, &vault, token, &b, &plan).expect("load");
        assert!(!loaded.saved.is_stale());
        vault.lock();
        assert!(loaded.saved.is_stale());
        assert!(loaded.saved.password(0).is_none());
        assert!(loaded.saved.proxy_password().is_none());
    }

    #[test]
    fn the_unverified_text_names_every_way_a_secret_ends_up_unrecorded() {
        for part in [
            "before this version",
            "key is gone",
            "interrupted",
            "changed since it was saved",
        ] {
            assert!(
                UNVERIFIED_WHY.contains(part),
                "{part} missing from {UNVERIFIED_WHY}"
            );
        }
    }

    #[test]
    fn auth_material_distinguishes_credentials_without_exposing_secrets() {
        let mut a = SavedSecrets::default();
        a.typed_mut().passwords.insert(0, Secret::new("alpha-pw"));
        a.typed_mut()
            .passphrases
            .insert(0, Secret::new("alpha-phrase"));
        a.typed_mut().proxy_password = Some(Secret::new("alpha-proxy"));

        let mut b = SavedSecrets::default();
        b.typed_mut().passwords.insert(0, Secret::new("beta-pw"));
        b.typed_mut()
            .passphrases
            .insert(0, Secret::new("alpha-phrase"));
        b.typed_mut().proxy_password = Some(Secret::new("alpha-proxy"));

        let ma = a.auth_material();
        let mb = b.auth_material();
        assert_ne!(ma.fingerprint(), mb.fingerprint());

        let mut a2 = SavedSecrets::default();
        a2.typed_mut().passwords.insert(0, Secret::new("alpha-pw"));
        a2.typed_mut()
            .passphrases
            .insert(0, Secret::new("alpha-phrase"));
        a2.typed_mut().proxy_password = Some(Secret::new("alpha-proxy"));
        assert_eq!(ma.fingerprint(), a2.auth_material().fingerprint());

        let dbg = format!("{ma:?}");
        assert!(!dbg.contains("alpha-pw"));
        assert!(!dbg.contains("alpha-phrase"));
        assert!(!dbg.contains("alpha-proxy"));
    }

    #[test]
    fn distinct_bookmarks_with_empty_secrets_produce_distinct_share_keys() {
        use nekoterm_core::ssh::{ConnectOptions, SshShareKey};

        let mut opts = ConnectOptions::new("example.com", 22, "alice");
        opts.known_hosts = Some(PathBuf::from("/tmp/kh_test"));

        let empty = SavedSecrets::default();
        let key_bm_a1 =
            SshShareKey::from_options(&opts, &empty.auth_material_for_bookmark(Some("bm-a")))
                .unwrap();
        let key_bm_a2 =
            SshShareKey::from_options(&opts, &empty.auth_material_for_bookmark(Some("bm-a")))
                .unwrap();
        let key_bm_b =
            SshShareKey::from_options(&opts, &empty.auth_material_for_bookmark(Some("bm-b")))
                .unwrap();
        let key_quick =
            SshShareKey::from_options(&opts, &empty.auth_material_for_bookmark(None)).unwrap();

        assert_eq!(key_bm_a1, key_bm_a2, "same bookmark must share");
        assert_ne!(
            key_bm_a1, key_bm_b,
            "distinct bookmarks must not cross-pool"
        );
        assert_ne!(
            key_bm_a1, key_quick,
            "bookmark and quick-connect must not cross-pool"
        );
    }

    #[test]
    fn three_round_kbd_int_refusal_then_typo_then_real_password_never_offers_typo() {
        // Round 1: saved wrong password -> Round 2: user mistypes "kbd" -> Round 3: user enters "kbd2".
        let inner = Typed::new(None);
        let (p, cap) = make(inner.clone(), saved(&[(0, "wrong-saved")], &[]));

        let r1 = answers(block_on(p.keyboard_interactive(kbd(
            0,
            1,
            &[("Password:", false)],
        ))));
        assert_eq!(r1, vec!["wrong-saved"]);
        assert_eq!(inner.asked.load(Ordering::SeqCst), 0);

        let r2 = answers(block_on(p.keyboard_interactive(kbd(
            0,
            1,
            &[("Password:", false)],
        ))));
        assert_eq!(r2, vec!["kbd"]);
        assert_eq!(inner.asked.load(Ordering::SeqCst), 1);

        let r3 = answers(block_on(p.keyboard_interactive(kbd(
            0,
            1,
            &[("Password:", false)],
        ))));
        assert_eq!(r3, vec!["kbd2"]);
        assert_eq!(inner.asked.load(Ordering::SeqCst), 2);

        let c = lock(&cap).take();
        assert!(c.saved_password_refused);
        assert_eq!(
            text(&c.password).as_deref(),
            Some("kbd2"),
            "mistyped Round 2 password must be replaced by Round 3 retry on the same prompt"
        );
        assert_eq!(c.kbd_password_rounds, 1);
        assert_eq!(c.offer_via(), Some(VIA_KBD));

        // If Round 3 asks a distinct second password prompt instead, offer_via() must be None
        // (and refusal accounting still ran only once).
        let inner2 = Typed::new(None);
        let (p2, cap2) = make(inner2, saved(&[(0, "wrong-saved")], &[]));
        assert_eq!(
            answers(block_on(p2.keyboard_interactive(kbd(
                0,
                1,
                &[("Password:", false)],
            )))),
            vec!["wrong-saved"]
        );
        assert_eq!(
            answers(block_on(p2.keyboard_interactive(kbd(
                0,
                1,
                &[("Password:", false)],
            )))),
            vec!["kbd"]
        );
        assert_eq!(
            answers(block_on(p2.keyboard_interactive(kbd(
                0,
                1,
                &[("Enter login password:", false)],
            )))),
            vec!["kbd2"]
        );
        let c2 = lock(&cap2).take();
        assert!(c2.saved_password_refused);
        assert_eq!(c2.kbd_password_rounds, 2);
        assert_eq!(c2.offer_via(), None);
    }

    /// A prompter for one target whose password is a reference, allowed on this computer.
    fn referenced(
        fake: &Arc<crate::ext_connect::fakes::Fake>,
        inner: Arc<Typed>,
        unattended: bool,
    ) -> (SavedSecretsPrompter, SharedCapture) {
        let session = nekoterm_store::Session::Ssh(nekoterm_store::model::SshSession {
            host: "one.example".into(),
            username: "u".into(),
            ..Default::default()
        });
        let (services, ready) = crate::ext_connect::fakes::approved(fake, session);
        let crate::connect::flow::Prepared::Ssh { external, .. } = ready else {
            panic!("ssh");
        };
        let attempt = Attempt::new(&services, &external.refs, unattended, |_| {});
        let (p, cap) = make(inner, SavedSecrets::none());
        (p.with_external(attempt), cap)
    }

    #[test]
    fn a_referenced_password_is_looked_up_once_or_asked_and_never_offered_for_saving() {
        use crate::ext_connect::fakes::Fake;
        let run = |f: &mut dyn FnMut() -> std::pin::Pin<Box<dyn Future<Output = ()>>>| {
            nekoterm_core::ssh::runtime::handle()
                .expect("runtime")
                .block_on(f())
        };
        run(&mut || {
            Box::pin(async {
                // Given: the keyboard-interactive password prompt takes it, a code prompt
                // does not, and the same prompt again means it was refused.
                let fake = Fake::giving("looked-up");
                let inner = Typed::new(Some("typed"));
                let (p, cap) = referenced(&fake, inner.clone(), false);
                p.keyboard_interactive(kbd(0, 1, &[("Code:", false)])).await;
                assert_eq!(fake.count(), 0);
                let a = p
                    .keyboard_interactive(kbd(0, 1, &[("Password:", false)]))
                    .await
                    .expect("answer");
                assert_eq!(a[0].expose(), "looked-up");
                p.keyboard_interactive(kbd(0, 1, &[("Password:", false)]))
                    .await;
                assert_eq!(fake.count(), 1);
                let c = cap.lock().expect("capture");
                assert!(c.saved_password_refused && c.refused_manager.is_some());
                assert!(c.password.is_none(), "nothing to offer for saving");
            })
        });
        run(&mut || {
            Box::pin(async {
                // Failed: a person is asked, and what they type is not captured.
                let fake = Arc::new(Fake::default());
                let inner = Typed::new(Some("typed"));
                let (p, cap) = referenced(&fake, inner.clone(), false);
                assert_eq!(
                    text(&p.password(pw(0, 1, 1)).await).as_deref(),
                    Some("typed")
                );
                assert_eq!(
                    text(&p.password(pw(0, 1, 2)).await).as_deref(),
                    Some("typed")
                );
                assert_eq!(fake.count(), 1);
                assert!(cap.lock().expect("capture").password.is_none());
                // Nobody there: no question.
                let inner = Typed::new(Some("typed"));
                let (p, _) = referenced(&fake, inner.clone(), true);
                assert!(p.password(pw(0, 1, 1)).await.is_none());
                assert_eq!(inner.asked.load(Ordering::SeqCst), 0);
            })
        });
    }

    fn on_runtime<T>(f: impl Future<Output = T>) -> T {
        nekoterm_core::ssh::runtime::handle()
            .expect("runtime")
            .block_on(f)
    }

    /// A password kept for the tab (or anything else in `saved`) never answers for a reference,
    /// and the manager is not blamed for what the user typed.
    #[test]
    fn only_the_managers_own_password_answers_for_it_and_only_that_is_blamed_on_it() {
        use crate::ext_connect::fakes::Fake;
        let typed = |fake: &Arc<Fake>| {
            let inner = Typed::new(Some("typed"));
            let (p, cap) = referenced(fake, inner, false);
            lock(&p.saved)
                .typed_mut()
                .passwords
                .insert(0, Secret::new("kept earlier"));
            (p, cap)
        };
        let login_failed = |p: &SavedSecretsPrompter| {
            let e = p.external.clone().expect("lookups");
            let failed = nekoterm_core::ssh::SshError::AuthFailed { tried: Vec::new() };
            e.login_failed(&failed, 0);
            e.failure_for(&failed, 0)
        };
        on_runtime(async {
            let fake = Fake::giving("looked-up");
            let (p, cap) = typed(&fake);
            let got = text(&p.password(pw(0, 1, 1)).await);
            assert_eq!(got.as_deref(), Some("looked-up"));
            // Refused: said once. Then it is the typed one that is refused.
            assert_eq!(
                text(&p.password(pw(0, 1, 2)).await).as_deref(),
                Some("typed")
            );
            let c = lock(&cap).take();
            assert!(c.saved_password_refused && c.refused_manager.is_some());
            p.password(pw(0, 1, 3)).await;
            let c = lock(&cap).take();
            assert!(!c.saved_password_refused && c.refused_manager.is_none());

            // The same through keyboard-interactive.
            let (p, _) = typed(&fake);
            let round = || kbd(0, 1, &[("Password:", false)]);
            let a = p.keyboard_interactive(round()).await.expect("answer");
            assert_eq!(a[0].expose(), "looked-up");

            // The lookup gave nothing and a wrong password was typed: why the lookup failed is
            // all there is to say about the manager.
            let (p, cap) = typed(&Arc::new(Fake::default()));
            assert_eq!(
                text(&p.password(pw(0, 1, 1)).await).as_deref(),
                Some("typed")
            );
            let why = login_failed(&p).expect("the lookup failed");
            assert!(why.contains("could not give"), "{why}");
            assert!(!lock(&cap).saved_password_refused);

            // Sent, and the server ends the login without asking again.
            let (p, _) = typed(&fake);
            p.password(pw(0, 1, 1)).await;
            let why = login_failed(&p).expect("refused");
            assert!(why.contains("was refused by the server"), "{why}");
        });
    }

    /// What [`Attempt::failure_for`] says when the login at `hop` of `hops` is turned down now.
    fn blame(p: &SavedSecretsPrompter, hop: usize, hops: usize) -> Option<String> {
        use nekoterm_core::ssh::SshError;
        let e = p.external.clone().expect("lookups");
        let mut failed = SshError::AuthFailed { tried: Vec::new() };
        if hop + 1 < hops {
            failed = SshError::Jump {
                hop,
                host: "jump.example".into(),
                source: Box::new(failed),
            };
        }
        e.login_failed(&failed, hops - 1);
        e.failure_for(&failed, hops - 1)
    }

    fn took(p: &SavedSecretsPrompter, index: usize, total: usize, method: AuthMethod) {
        p.progress(Progress::PartialSuccess {
            hop: hop(index, total),
            method,
        });
    }

    /// Two steps: the server takes the manager's password, then the code is wrong or not given.
    #[test]
    fn a_wrong_or_denied_code_is_not_blamed_on_the_accepted_password() {
        use crate::ext_connect::fakes::{Fake, chained};
        let code = || [("Verification code:", false)];
        on_runtime(async {
            for typed in [Some("000000"), None] {
                for unattended in [false, true] {
                    // The password method, then keyboard-interactive.
                    let fake = Fake::giving("right");
                    let (p, _) = referenced(&fake, Typed::new(typed), unattended);
                    p.password(pw(0, 1, 1)).await;
                    took(&p, 0, 1, AuthMethod::Password);
                    p.keyboard_interactive(kbd(0, 1, &code())).await;
                    assert_eq!(blame(&p, 0, 1), None, "{typed:?} {unattended}");

                    // Both steps within one keyboard-interactive login: the server says nothing
                    // between them.
                    let (p, _) = referenced(&fake, Typed::new(typed), unattended);
                    p.keyboard_interactive(kbd(0, 1, &[("Password:", false)]))
                        .await
                        .expect("answer");
                    p.keyboard_interactive(kbd(0, 1, &code())).await;
                    assert_eq!(blame(&p, 0, 1), None, "{typed:?} {unattended}");

                    // Keyboard-interactive took it, and the password method wants another one.
                    let (p, _) = referenced(&fake, Typed::new(typed), unattended);
                    p.keyboard_interactive(kbd(0, 1, &[("Password:", false)]))
                        .await
                        .expect("answer");
                    took(&p, 0, 1, AuthMethod::KeyboardInteractive);
                    p.password(pw(0, 1, 1)).await;
                    assert_eq!(blame(&p, 0, 1), None, "{typed:?} {unattended}");

                    // At a jump host.
                    let (services, refs) = chained(&fake);
                    let (p, _) = make(Typed::new(typed), SavedSecrets::none());
                    let p = p.with_external(Attempt::new(&services, &refs, unattended, |_| {}));
                    p.password(pw(0, 2, 1)).await;
                    took(&p, 0, 2, AuthMethod::Password);
                    p.keyboard_interactive(kbd(0, 2, &code())).await;
                    assert_eq!(blame(&p, 0, 2), None, "{typed:?} {unattended}");
                }
            }
        });
    }

    #[test]
    fn a_refused_password_is_blamed_through_every_method() {
        use crate::ext_connect::fakes::Fake;
        on_runtime(async {
            let fake = Fake::giving("wrong");
            let said = |p: &SavedSecretsPrompter| {
                blame(p, 0, 1).is_some_and(|t| t.contains("was refused by the server"))
            };
            let password = || kbd(0, 1, &[("Password:", false)]);
            // Keyboard-interactive, and the login ends.
            let (p, _) = referenced(&fake, Typed::new(Some("typed")), true);
            p.keyboard_interactive(password()).await.expect("answer");
            assert!(said(&p));
            // The same question again.
            let (p, cap) = referenced(&fake, Typed::new(Some("typed")), false);
            p.keyboard_interactive(password()).await.expect("answer");
            p.keyboard_interactive(password()).await.expect("answer");
            assert!(said(&p) && lock(&cap).saved_password_refused);
            // Refused by the password method (no word of success), then a code is asked for.
            let (p, cap) = referenced(&fake, Typed::new(None), false);
            p.password(pw(0, 1, 1)).await;
            p.keyboard_interactive(kbd(0, 1, &[("Verification code:", false)]))
                .await;
            assert!(said(&p) && lock(&cap).saved_password_refused);
            // A key was taken: that says nothing about the password.
            let (p, _) = referenced(&fake, Typed::new(None), true);
            p.password(pw(0, 1, 1)).await;
            took(&p, 0, 1, AuthMethod::PublicKey);
            assert!(said(&p));
        });
    }

    #[test]
    fn a_refused_jump_host_password_says_nothing_about_the_targets() {
        use crate::ext_connect::fakes::{Fake, chained};
        let (services, refs) = chained(&Fake::giving("looked-up"));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let events = seen.clone();
        let attempt = Attempt::new(&services, &refs, false, move |e| lock(&events).push(e));
        let (p, cap) = make(Typed::new(Some("typed")), SavedSecrets::none());
        let p = p.with_external(attempt);
        on_runtime(async {
            p.password(pw(0, 2, 1)).await;
            p.password(pw(0, 2, 2)).await;
            let c = lock(&cap).take();
            assert!(!c.saved_password_refused && c.refused_manager.is_none());
            let told = |hop| {
                lock(&seen).iter().any(
                    |e| matches!(e, crate::ext_connect::ExtEvent::Refused(Use::Password(h), _) if *h == hop),
                )
            };
            assert!(told(0), "the jump host's refusal is still said");
            p.password(pw(1, 2, 1)).await;
            p.password(pw(1, 2, 2)).await;
            assert!(lock(&cap).saved_password_refused && told(1));
        });
    }

    #[test]
    fn a_proxy_password_lookup_that_fails_gives_the_reason_instead_of_nothing() {
        use crate::ext_connect::fakes::{Fake, chained};
        let (services, refs) = chained(&Arc::new(Fake::default()));
        let inner = Typed::new(Some("typed"));
        let mut s = SavedSecrets::none();
        s.typed_mut().proxy_password = Some(Secret::new("saved"));
        let (p, _) = make(inner.clone(), s);
        let p = p.with_external(Attempt::new(&services, &refs, false, |_| {}));
        let req = ProxyPasswordRequest {
            proxy_host: "proxy.example".into(),
            proxy_port: 1080,
            username: "p".into(),
        };
        let why = on_runtime(p.proxy_password(req)).expect_err("no password");
        assert!(why.contains("could not give the password"), "{why}");
        assert_eq!(inner.asked.load(Ordering::SeqCst), 0);
    }
}
