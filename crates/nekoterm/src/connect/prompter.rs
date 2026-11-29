//! Saved secrets for a connection and the prompter that supplies them, so the user is
//! only asked for what is missing.
//!
//! Nothing here logs or prints a secret: `Secret` redacts its `Debug` output and zeroises
//! on drop, and `SavedSecrets` / `TypedCapture` only hold `Secret`s.

use super::mapping::ConnectPlan;
use futures::future::BoxFuture;
use nekoterm_core::ssh::{
    ChangedHostKey, KbdIntRequest, PassphraseRequest, PasswordRequest, Progress, Prompter, Proxy,
    ProxyPasswordRequest, Secret, UnknownHost, UserRequest,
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
    let mut out = SecretSet::default();
    let mut unbound = Vec::new();
    // The destination each secret is checked against is the one the plan resolved (`HopRef::dest`),
    // never a second ssh_config lookup: what is checked is what is connected to.
    let mut read = |key: &SecretKey,
                    label: &str,
                    what: &str,
                    dest: Option<&nekoterm_store::Destination>|
     -> Result<Option<Secret>, nekoterm_store::Error> {
        Ok(match store.read_secret_at(secrets, key, Some(b), dest)? {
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
        if let Some(s) = read(&pw, &hop.label, "password", hop.dest.as_ref())? {
            out.passwords.insert(hop.index, s);
        }
        if let Some(s) = read(&pp, &hop.label, "key passphrase", None)? {
            out.passphrases.insert(hop.index, s);
        }
    }
    if matches!(
        plan.options.proxy,
        Some(Proxy::Socks5 { .. } | Proxy::HttpConnect { .. })
    ) {
        out.proxy_password = read(
            &SecretKey::proxy_password(&b.id),
            "the proxy",
            "proxy password",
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
    pub passphrase: Option<Secret>,
    /// A saved password was offered and the server refused it.
    pub saved_password_refused: bool,
}

impl TypedCapture {
    /// Move everything out, leaving this capture empty. Dropping the result zeroises it.
    pub fn take(&mut self) -> TypedCapture {
        std::mem::take(self)
    }
}

pub type SharedCapture = Arc<Mutex<TypedCapture>>;

#[derive(Default)]
struct Offered {
    passwords: HashSet<usize>,
    passphrases: HashSet<(usize, PathBuf)>,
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
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl SavedSecretsPrompter {
    pub fn new(
        inner: Arc<dyn Prompter>,
        saved: SavedSecrets,
        capture: SharedCapture,
    ) -> SavedSecretsPrompter {
        SavedSecretsPrompter {
            inner,
            saved: Mutex::new(saved),
            offered: Mutex::new(Offered::default()),
            capture,
        }
    }
}

impl Prompter for SavedSecretsPrompter {
    fn password(&self, req: PasswordRequest) -> BoxFuture<'_, Option<Secret>> {
        let idx = req.hop.index;
        let is_target = req.hop.index + 1 == req.hop.total;
        if req.attempt <= 1
            && lock(&self.offered).passwords.insert(idx)
            && let Some(s) = lock(&self.saved).password(idx)
        {
            return Box::pin(async move { Some(s) });
        }
        if req.attempt > 1 && is_target && lock(&self.saved).password(idx).is_some() {
            // The saved password was offered first and refused; never offer it again.
            lock(&self.capture).saved_password_refused = true;
        }
        Box::pin(async move {
            let ans = self.inner.password(req).await;
            if is_target && let Some(a) = ans.as_ref().filter(|a| !a.is_empty()) {
                lock(&self.capture).password = Some(a.clone());
            }
            ans
        })
    }

    fn key_passphrase(&self, req: PassphraseRequest) -> BoxFuture<'_, Option<Secret>> {
        let idx = req.hop.index;
        let is_target = req.hop.index + 1 == req.hop.total;
        if req.attempt <= 1
            && lock(&self.offered)
                .passphrases
                .insert((idx, req.key_path.clone()))
            && let Some(s) = lock(&self.saved).passphrase(idx)
        {
            return Box::pin(async move { Some(s) });
        }
        Box::pin(async move {
            let ans = self.inner.key_passphrase(req).await;
            if is_target && let Some(a) = ans.as_ref().filter(|a| !a.is_empty()) {
                lock(&self.capture).passphrase = Some(a.clone());
            }
            ans
        })
    }

    /// The proxy password is handed over at the moment the proxy is dialled and nowhere else: it
    /// never sits in `ConnectOptions`, so it cannot outlive the lease it came from (a lock
    /// before the dial means no password, not a stale one).
    fn proxy_password(&self, _req: ProxyPasswordRequest) -> BoxFuture<'_, Option<Secret>> {
        let pw = lock(&self.saved).proxy_password();
        Box::pin(async move { pw })
    }

    fn keyboard_interactive(&self, req: KbdIntRequest) -> BoxFuture<'_, Option<Vec<Secret>>> {
        self.inner.keyboard_interactive(req)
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

    fn progress(&self, p: Progress) {
        if matches!(p, Progress::Connected) {
            // Logged in: nothing will ask for a saved secret again. Dropping zeroises them.
            lock(&self.saved).release();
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
    }
    impl Typed {
        fn new(answer: Option<&'static str>) -> Arc<Typed> {
            Arc::new(Typed {
                answer,
                asked: AtomicUsize::new(0),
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
        fn keyboard_interactive(&self, _: KbdIntRequest) -> BoxFuture<'_, Option<Vec<Secret>>> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Some(vec![Secret::new("kbd")]) })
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
        let cap: SharedCapture = Arc::default();
        (SavedSecretsPrompter::new(inner, s, cap.clone()), cap)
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
            passphrase: None,
            saved_password_refused: false,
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
}
