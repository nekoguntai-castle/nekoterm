//! The lock generation and leases on decrypted secrets.
//!
//! # Invariant 1: nothing decrypted outlives the lock it was decrypted under
//!
//! The store keeps one **lock generation** (a counter). It goes up every time the vault
//! drops its key: [`crate::Vault::lock`], an idle lock, a reset, a key that no longer matches
//! the database. A decrypted secret, or anything derived from one (an attempt that was handed
//! it, a result of `flow::prepare`, a connection test), is held only
//!
//! * with the [`LockToken`] that was taken **before** it was decrypted (so a lock that happens
//!   while the work is running is noticed), and
//! * inside a [`Leased`] cell obtained from [`Store::lease`], whose value can be read only
//!   through [`Leased::with`], which compares the token with the current generation **at the
//!   moment of use** and answers `None` (and drops the value, which zeroises it) when the
//!   generation has moved on.
//!
//! On top of the check at use, every live lease is **wiped the moment the vault locks**
//! (the lock itself calls the observers: the `Vault::lock` call that took the key returns only after
//! it has called every observer registered before it, whatever other threads deliver; a second `lock`
//! at the same time finds no key and returns at once; a once-only watch callback that
//! another thread already took may still be running on that thread), and anything that must stop, such as a running
//! connection test, can register a [`LockWatch`]. The check is the guarantee (it also covers
//! a value that was decrypted before the lock and delivered after it); the immediate wipe and
//! the watches are so memory and tasks do not wait for the next use. An observer acts only if its
//! token is stale, so a lease or watch made after a lock (current token) is not touched by that
//! lock's delivery. A new unlock never revives an old lease: leases are single-generation.
//!
//! A lock can be noticed **inside a database transaction** (the vault checks its key in the
//! transaction that uses it), so locking only moves the generation and queues the observers;
//! `Store::with_conn` / `with_tx` run them once the connection is released (`Vault::lock` right
//! away). A watch may therefore touch the store, and no observer is ever called with the connection
//! held. Nothing decrypted is exempt from the lease: the proxy password is handed to the engine at
//! the moment it dials the proxy (`Prompter::proxy_password`), not copied into the connection options.
//!
//! Enforced here (the one place that implements the rule) and used by
//! `nekoterm::connect` (`SavedSecrets`, `flow::prepare`, the connection test) and by the
//! tab's "save password" offer. Unit tests below and in `nekoterm::connect`.

// Sync shim for the loom model checker (`RUSTFLAGS="--cfg nekoterm_loom"`, tests in `lease_loom_tests.rs`):
// under `cfg(nekoterm_loom)` the atomics and mutexes below come from loom, so every interleaving of the
// generation / lease / watch code is explored; otherwise they are std's, unchanged. `Arc` and
// `Weak` stay std's in both builds (they carry no ordering this module relies on).
#[cfg(nekoterm_loom)]
use loom::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(nekoterm_loom)]
use loom::sync::{Mutex, MutexGuard};
#[cfg(not(nekoterm_loom))]
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
#[cfg(not(nekoterm_loom))]
use std::sync::{Mutex, MutexGuard};

use crate::store::Store;

pub(crate) trait LockObserver: Send + Sync {
    fn locked(&self);
}

#[derive(Default)]
pub(crate) struct LockState {
    generation: AtomicU64,
    /// The generation that the latest lock *caused by another handle* (a re-keyed or reset
    /// vault, noticed in `key_on`) produced; 0 when there was none.
    changed_at: AtomicU64,
    /// A lock happened whose observers have not been told yet (see [`LockState::bump`]).
    pending: AtomicBool,
    /// How many times `Vault::lock` was called, whether or not it found a key to drop. Taken
    /// before a key derivation and compared before the key is stored, so that a lock requested
    /// during an unlock is not lost (see `Vault::unlock`).
    lock_requests: AtomicU64,
    /// How many key operations (`unlock`, `init`, `change_master_password`) are running now.
    key_ops: AtomicU64,
    observers: Mutex<Vec<Weak<dyn LockObserver>>>,
}

impl LockState {
    /// The vault dropped its key: advance the generation first (so any check made from now on
    /// fails) and remember that the observers have to be told.
    ///
    /// This can run **inside a database transaction** (`Vault::clear_if` is called from
    /// `key_on`, which runs in the transaction that uses the key), so it never calls an
    /// observer: a watch that touched the store would deadlock on the connection. The observers
    /// are told by [`LockState::deliver`], which `Store::with_conn` / `with_tx` call after the
    /// connection is released and `Vault::lock` calls straight away. Rule for callers of `bump`:
    /// either be a place that delivers afterwards, or be inside such a wrapper.
    pub(crate) fn bump(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.pending.store(true, Ordering::SeqCst);
    }

    /// As [`LockState::bump`] for a lock that happened because the vault was changed or reset by
    /// another handle or process.
    pub(crate) fn bump_changed(&self) {
        let g = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        self.changed_at.store(g, Ordering::SeqCst);
        self.pending.store(true, Ordering::SeqCst);
    }

    /// Count a `Vault::lock` call (call it under the key slot's mutex, with the key's removal).
    pub(crate) fn count_lock_request(&self) {
        self.lock_requests.fetch_add(1, Ordering::SeqCst);
    }

    pub(crate) fn lock_requests(&self) -> u64 {
        self.lock_requests.load(Ordering::SeqCst)
    }

    /// Mark a key operation as running until the returned guard drops.
    pub(crate) fn key_op(&self) -> KeyOp<'_> {
        self.key_ops.fetch_add(1, Ordering::SeqCst);
        KeyOp(self)
    }

    pub(crate) fn key_ops_running(&self) -> bool {
        self.key_ops.load(Ordering::SeqCst) > 0
    }

    /// Tell every live holder to let go, if a lock happened since the last delivery. Must not be
    /// called while the connection mutex is held. Another thread's `deliver` may have taken the
    /// flag and still be running; the caller does not wait for it (see [`LockState::deliver_all`]).
    pub(crate) fn deliver(&self) {
        if !self.pending.swap(false, Ordering::SeqCst) {
            return;
        }
        self.run_observers();
    }

    /// Tell every live holder to let go, whatever the flag says. `Vault::lock` uses it after its own
    /// `bump`: the snapshot is taken after the generation moved, so every observer registered
    /// before it is called (and acts, because its token is stale) before `lock` returns, even when
    /// another thread's `deliver` already swapped the flag. The flag is left as `bump` set it, so
    /// the next `with_conn` calls the observers once more, which changes nothing (an observer
    /// acts only on a stale token, and a watch runs once). A once-only callback that another
    /// thread has already taken may still be running on that thread. Must not be called while the
    /// connection mutex is held.
    pub(crate) fn deliver_all(&self) {
        debug_assert!(
            !crate::secrets::store_lock_held(),
            "observers must not be called while this thread holds the connection mutex"
        );
        self.run_observers();
    }

    fn run_observers(&self) {
        let live: Vec<Arc<dyn LockObserver>> = {
            let mut g = self.observers.lock().unwrap_or_else(|e| e.into_inner());
            g.retain(|w| w.strong_count() > 0);
            g.iter().filter_map(Weak::upgrade).collect()
        };
        for o in live {
            o.locked();
        }
    }

    fn register(&self, o: Weak<dyn LockObserver>) {
        let mut g = self.observers.lock().unwrap_or_else(|e| e.into_inner());
        g.retain(|w| w.strong_count() > 0);
        g.push(o);
    }
}

/// Marks a key operation as running (see `LockState::key_op`).
pub(crate) struct KeyOp<'a>(&'a LockState);

impl Drop for KeyOp<'_> {
    fn drop(&mut self) {
        self.0.key_ops.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A snapshot of the lock generation. Take it **before** decrypting.
#[derive(Clone)]
pub struct LockToken {
    generation: u64,
    state: Arc<LockState>,
}

impl LockToken {
    /// Has the vault not been locked since this token was taken?
    pub fn is_current(&self) -> bool {
        self.state.generation.load(Ordering::SeqCst) == self.generation
    }

    /// Was the vault locked since this token was taken because another handle or process
    /// changed or reset it (as opposed to a lock the user or the idle timer asked for)?
    pub fn lost_to_another_handle(&self) -> bool {
        self.state.changed_at.load(Ordering::SeqCst) > self.generation
    }
}

impl std::fmt::Debug for LockToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "LockToken(gen {}, current: {})",
            self.generation,
            self.is_current()
        )
    }
}

enum Slot<T> {
    Held(T),
    /// Dropped because the vault locked.
    Wiped,
    /// Dropped on purpose (login complete, offer answered).
    Released,
}

/// A value that exists only while the lock generation it was created under is current.
pub struct Leased<T> {
    token: LockToken,
    slot: Mutex<Slot<T>>,
}

impl<T> Leased<T> {
    fn guard(&self) -> MutexGuard<'_, Slot<T>> {
        self.slot.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Use the value if the vault has not been locked since the lease was taken. Otherwise the
    /// value is dropped (zeroised) and `None` is returned. The check and the use happen under
    /// the cell's mutex, which the lock's wipe also takes.
    pub fn with<R>(&self, f: impl FnOnce(&T) -> R) -> Option<R> {
        let mut g = self.guard();
        if !self.token.is_current() && matches!(*g, Slot::Held(_)) {
            *g = Slot::Wiped;
        }
        match &*g {
            Slot::Held(v) => Some(f(v)),
            _ => None,
        }
    }

    /// Drop the value now (it is not needed any more). Not a lock: `was_wiped_by_lock` stays false.
    pub fn release(&self) {
        let mut g = self.guard();
        if matches!(*g, Slot::Held(_)) {
            *g = Slot::Released;
        }
    }

    /// The value is there and the lock generation is current.
    pub fn is_live(&self) -> bool {
        self.with(|_| ()).is_some()
    }

    /// The value was dropped because the vault locked (as opposed to released on purpose).
    pub fn was_wiped_by_lock(&self) -> bool {
        let mut g = self.guard();
        if !self.token.is_current() && matches!(*g, Slot::Held(_)) {
            *g = Slot::Wiped;
        }
        matches!(*g, Slot::Wiped)
    }
}

impl<T: Send + 'static> LockObserver for Leased<T> {
    /// Wipe the value, but only if the lock generation has moved past this lease's token: a lease
    /// registered after a bump but before the delivery snapshot has a current token and is kept.
    fn locked(&self) {
        let mut g = self.guard();
        if !self.token.is_current() && matches!(*g, Slot::Held(_)) {
            *g = Slot::Wiped;
        }
    }
}

impl<T> std::fmt::Debug for Leased<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = match &*self.guard() {
            Slot::Held(_) => "held",
            Slot::Wiped => "wiped by lock",
            Slot::Released => "released",
        };
        write!(f, "Leased([{state}])")
    }
}

/// Runs a callback once, when the vault locks. Dropping it cancels the callback.
pub struct LockWatch {
    token: LockToken,
    f: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl LockObserver for LockWatch {
    /// Run the callback, but only if the lock generation has moved past the watch's token.
    fn locked(&self) {
        if self.token.is_current() {
            return;
        }
        let f = self.f.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(f) = f {
            f();
        }
    }
}

impl Store {
    /// The current lock generation. Take it before decrypting anything.
    pub fn lock_token(&self) -> LockToken {
        LockToken {
            generation: self.inner.lock_state.generation.load(Ordering::SeqCst),
            state: self.inner.lock_state.clone(),
        }
    }

    /// Hold `value` (decrypted under `token`'s generation) in a lease. If the vault locked after
    /// the token was taken, the value is dropped here and the lease is born wiped.
    pub fn lease<T: Send + 'static>(&self, token: LockToken, value: T) -> Arc<Leased<T>> {
        let l = Arc::new(Leased {
            token,
            slot: Mutex::new(Slot::Held(value)),
        });
        let weak: Weak<dyn LockObserver> = Arc::downgrade(&l) as Weak<dyn LockObserver>;
        self.inner.lock_state.register(weak);
        // The lock may have happened between taking the token and now.
        l.with(|_| ());
        l
    }

    /// Call `f` once when the vault locks after `token` was taken (at once if it already has).
    /// Keep the returned guard alive for as long as `f` should be armed.
    pub fn watch_lock(
        &self,
        token: &LockToken,
        f: impl FnOnce() + Send + 'static,
    ) -> Arc<LockWatch> {
        let w = Arc::new(LockWatch {
            token: token.clone(),
            f: Mutex::new(Some(Box::new(f))),
        });
        let weak: Weak<dyn LockObserver> = Arc::downgrade(&w) as Weak<dyn LockObserver>;
        self.inner.lock_state.register(weak);
        if !token.is_current() {
            w.locked();
        }
        w
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn weak() -> crate::crypto::KdfParams {
        crate::crypto::KdfParams::weak_for_tests()
    }

    fn unlocked_store() -> Store {
        let s = Store::open_in_memory().expect("store");
        s.vault().with_params(weak()).init("pw").expect("init");
        s
    }

    #[test]
    fn locking_wipes_every_live_lease_at_once() {
        let s = unlocked_store();
        let a = s.lease(s.lock_token(), String::from("secret"));
        let b = s.lease(s.lock_token(), 7u32);
        assert_eq!(a.with(|v| v.clone()).as_deref(), Some("secret"));
        s.vault().lock();
        assert!(a.was_wiped_by_lock() && b.was_wiped_by_lock());
        assert_eq!(a.with(|v| v.clone()), None);
        assert_eq!(b.with(|v| *v), None);
    }

    #[test]
    fn a_value_decrypted_before_the_lock_and_delivered_after_it_is_dead_on_arrival() {
        let s = unlocked_store();
        let token = s.lock_token(); // taken before decrypting
        s.vault().lock(); // the lock lands while the work runs
        let l = s.lease(token, String::from("decrypted-before-the-lock"));
        assert!(l.was_wiped_by_lock());
        assert_eq!(l.with(|v| v.clone()), None);
    }

    #[test]
    fn an_unlock_never_revives_an_old_lease() {
        let s = unlocked_store();
        let l = s.lease(s.lock_token(), 1u8);
        s.vault().lock();
        s.vault().with_params(weak()).unlock("pw").expect("unlock");
        assert_eq!(l.with(|v| *v), None, "one generation per lease");
        let fresh = s.lease(s.lock_token(), 2u8);
        assert_eq!(fresh.with(|v| *v), Some(2));
    }

    #[test]
    fn release_is_not_a_lock() {
        let s = unlocked_store();
        let l = s.lease(s.lock_token(), 1u8);
        l.release();
        assert!(!l.is_live());
        assert!(!l.was_wiped_by_lock());
    }

    #[test]
    fn a_value_is_dropped_at_the_lock_itself_not_at_the_next_use() {
        struct Probe(Arc<AtomicBool>);
        impl Drop for Probe {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let s = unlocked_store();
        let dropped = Arc::new(AtomicBool::new(false));
        let l = s.lease(s.lock_token(), Probe(dropped.clone()));
        assert!(!dropped.load(Ordering::SeqCst));
        s.vault().lock();
        assert!(dropped.load(Ordering::SeqCst));
        drop(l);
    }

    #[test]
    fn watches_fire_once_on_lock_and_not_when_dropped() {
        let s = unlocked_store();
        let hits = Arc::new(AtomicU64::new(0));
        let h = hits.clone();
        let w = s.watch_lock(&s.lock_token(), move || {
            h.fetch_add(1, Ordering::SeqCst);
        });
        let h2 = hits.clone();
        let cancelled = s.watch_lock(&s.lock_token(), move || {
            h2.fetch_add(100, Ordering::SeqCst);
        });
        drop(cancelled);
        s.vault().lock();
        s.vault().with_params(weak()).unlock("pw").expect("unlock");
        s.vault().lock();
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        drop(w);
        // A watch on an already stale token fires immediately.
        let stale = s.lock_token();
        s.vault().with_params(weak()).unlock("pw").expect("unlock");
        s.vault().lock();
        let h3 = hits.clone();
        let _w = s.watch_lock(&stale, move || {
            h3.fetch_add(10, Ordering::SeqCst);
        });
        assert_eq!(hits.load(Ordering::SeqCst), 11);
    }

    #[test]
    fn an_observer_call_with_a_current_token_changes_nothing() {
        // A lease or watch registered after a bump but before the delivery snapshot has a current
        // token; the earlier lock's delivery must neither wipe nor fire it.
        let s = unlocked_store();
        let hits = Arc::new(AtomicU64::new(0));
        let h = hits.clone();
        let l = s.lease(s.lock_token(), 5u8);
        let w = s.watch_lock(&s.lock_token(), move || {
            h.fetch_add(1, Ordering::SeqCst);
        });
        l.locked();
        w.locked();
        assert_eq!(l.with(|v| *v), Some(5));
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        s.vault().lock();
        assert_eq!(l.with(|v| *v), None);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn locking_an_already_locked_vault_does_not_advance_the_generation() {
        let s = unlocked_store();
        s.vault().lock();
        let t = s.lock_token();
        s.vault().lock();
        assert!(t.is_current(), "nothing was dropped the second time");
    }

    #[test]
    fn a_watch_that_touches_the_store_is_called_after_the_transaction_not_inside_it() {
        use crate::secrets::{SecretKey, SecretStore, SecretString};
        let dir = tempfile::tempdir().expect("dir");
        let a = Store::open_in_dir(dir.path()).expect("a");
        let b = Store::open_in_dir(dir.path()).expect("b");
        let va = a.vault().with_params(weak());
        va.init("pw").expect("init");
        b.vault()
            .with_params(weak())
            .unlock("pw")
            .expect("unlock b");
        b.vault()
            .change_master_password("pw", "pw2")
            .expect("rekey");
        // The lock is noticed inside `a`'s write transaction (key_on); the watch reads the store.
        let seen = Arc::new(AtomicU64::new(0));
        let (s2, seen2) = (a.clone(), seen.clone());
        let _w = a.watch_lock(&a.lock_token(), move || {
            let n = s2.list_bookmarks().map(|v| v.len() as u64 + 1).unwrap_or(0);
            seen2.store(n, Ordering::SeqCst);
        });
        let r = va.set(&SecretKey::new("o", "s"), &SecretString::new("x"));
        assert!(matches!(r, Err(crate::Error::VaultChanged)));
        assert_eq!(
            seen.load(Ordering::SeqCst),
            1,
            "the watch ran, and could use the store"
        );
    }

    #[test]
    fn a_key_that_no_longer_matches_the_database_counts_as_a_lock() {
        use crate::secrets::{SecretKey, SecretStore, SecretString};
        let dir = tempfile::tempdir().expect("dir");
        let a = Store::open_in_dir(dir.path()).expect("a");
        let b = Store::open_in_dir(dir.path()).expect("b");
        let va = a.vault().with_params(weak());
        va.init("pw").expect("init");
        let l = a.lease(a.lock_token(), 1u8);
        // Another handle re-keys the vault: a's cached key is stale and gets dropped on its next use.
        b.vault()
            .with_params(weak())
            .unlock("pw")
            .expect("unlock b");
        b.vault()
            .change_master_password("pw", "pw2")
            .expect("rekey");
        let r = va.set(&SecretKey::new("o", "s"), &SecretString::new("x"));
        assert!(matches!(r, Err(crate::Error::VaultChanged)));
        assert_eq!(l.with(|v| *v), None);
    }

    #[test]
    fn a_lock_caused_by_another_handle_is_told_apart_from_an_ordinary_one() {
        use crate::secrets::{SecretKey, SecretStore, SecretString};
        let dir = tempfile::tempdir().expect("dir");
        let a = Store::open_in_dir(dir.path()).expect("a");
        let b = Store::open_in_dir(dir.path()).expect("b");
        let va = a.vault().with_params(weak());
        va.init("pw").expect("init");
        let plain = a.lock_token();
        va.lock();
        assert!(
            !plain.is_current() && !plain.lost_to_another_handle(),
            "an ordinary lock"
        );
        va.unlock("pw").expect("unlock");
        let token = a.lock_token();
        b.vault()
            .with_params(weak())
            .unlock("pw")
            .expect("unlock b");
        b.vault()
            .change_master_password("pw", "pw2")
            .expect("rekey");
        assert!(token.is_current(), "not noticed yet");
        let _ = va.set(&SecretKey::new("o", "s"), &SecretString::new("x"));
        assert!(!token.is_current() && token.lost_to_another_handle());
    }

    #[test]
    fn asking_the_state_of_a_vault_that_was_re_keyed_elsewhere_is_a_lock_too() {
        use crate::secrets::{BackendState, SecretStore};
        let dir = tempfile::tempdir().expect("dir");
        let a = Store::open_in_dir(dir.path()).expect("a");
        let b = Store::open_in_dir(dir.path()).expect("b");
        let va = a.vault().with_params(weak());
        va.init("pw").expect("init");
        let lease = a.lease(a.lock_token(), 7u8);
        let token = a.lock_token();
        let seen = Arc::new(AtomicU64::new(0));
        let s2 = seen.clone();
        let _w = a.watch_lock(&token, move || {
            s2.fetch_add(1, Ordering::SeqCst);
        });
        b.vault()
            .with_params(weak())
            .unlock("pw")
            .expect("unlock b");
        b.vault()
            .change_master_password("pw", "pw2")
            .expect("rekey");
        assert_eq!(
            va.state().expect("state"),
            BackendState::Locked,
            "the key a holds is stale"
        );
        assert_eq!(
            lease.with(|v| *v),
            None,
            "what was decrypted under the old key is wiped"
        );
        assert!(token.lost_to_another_handle());
        assert_eq!(seen.load(Ordering::SeqCst), 1, "watchers heard it once");
    }

    #[test]
    fn a_re_key_noticed_by_a_read_reaches_the_watchers_at_once() {
        use crate::secrets::{SecretKey, SecretStore, SecretString};
        let dir = tempfile::tempdir().expect("dir");
        let a = Store::open_in_dir(dir.path()).expect("a");
        let b = Store::open_in_dir(dir.path()).expect("b");
        let va = a.vault().with_params(weak());
        va.init("pw").expect("init");
        va.set(&SecretKey::new("o", "s"), &SecretString::new("x"))
            .expect("set");
        let lease = a.lease(a.lock_token(), 7u8);
        let token = a.lock_token();
        let seen = Arc::new(AtomicU64::new(0));
        let s2 = seen.clone();
        let _w = a.watch_lock(&token, move || {
            s2.fetch_add(1, Ordering::SeqCst);
        });
        b.vault()
            .with_params(weak())
            .unlock("pw")
            .expect("unlock b");
        b.vault()
            .change_master_password("pw", "pw2")
            .expect("rekey");
        // A read (Vault::get runs in a read transaction) notices the stale key.
        let _ = va.get(&SecretKey::new("o", "s"));
        assert!(!token.is_current());
        assert_eq!(
            seen.load(Ordering::SeqCst),
            1,
            "the watchers were told by the read itself"
        );
        assert_eq!(lease.with(|v| *v), None);
    }

    #[cfg(not(nekoterm_loom))]
    #[path = "../../lease_model_tests.rs"]
    mod model;
}

#[cfg(all(test, nekoterm_loom))]
#[path = "lease_loom_tests.rs"]
mod loom_tests;
