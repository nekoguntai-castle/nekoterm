//! Randomized model-based test of the lock generation and leases.
//!
//! Mirrors the actions of `specs/SecretsLease.tla` against the real `Store`, `Vault` and lease
//! API: several threads take tokens, lease values, read them, release them, register lock
//! watches, run store calls that can notice a lock inside a transaction (another handle re-keys
//! the vault), lock and unlock. Work is done in rounds: the threads run a few random actions
//! each, then all are joined and the spec's quiet-state invariant is checked; the safety
//! invariants are checked inside the actions as they happen.
//!
//! The random choices of each thread are fixed by the sequence number, the interleaving of the
//! threads is not (so a failing sequence may need a few runs). A failure panics with the
//! sequence number and the last actions. Replay one sequence with `NEKOTERM_LEASE_MODEL_SEED=<n>`;
//! raise the number of sequences with `NEKOTERM_LEASE_MODEL_CASES=<n>` (default 40).
//!
//! Checked (names as in the spec):
//! * `WithNeverStale`: `Leased::with` on a lease whose token was already behind the generation when
//!   the call began answers `None`; the same for a lease born from such a token.
//! * `UnlockNeverRevives`: a lease that answered `None` never answers with a value later.
//! * `GenerationOnlyGrows`, `ChangedAtNeverAhead`: the generation never goes down and
//!   `lost_to_another_handle` is never true of a current token.
//! * `NoObserverWhileConnHeld`: a watch callback never runs on a thread that holds the store's
//!   connection mutex (and so can use the store); a watch fires at most once.
//! * `NoLostDelivery` (the quiet state): when no thread is running, no lease still holds a value
//!   of an old generation and every watch whose token is behind the generation has fired once.

use super::*;
use crate::secrets::{store_lock_held, SecretKey, SecretStore, SecretString};
use std::sync::atomic::AtomicUsize;
use std::time::{Duration, Instant};

const THREADS: usize = 3;
const ROUNDS: usize = 6;
const OPS_PER_ROUND: usize = 14;
/// A sequence that takes longer than this has deadlocked (a callback waiting on the connection, say):
/// the watchdog in the test fails it with the sequence number instead of hanging.
const SEQUENCE_LIMIT: Duration = Duration::from_secs(300);

/// xorshift64*: small, deterministic, no dependency.
struct Rng(u64);

impl Rng {
    fn new(seq: u64, thread: usize) -> Self {
        let mix = seq
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            .wrapping_add((thread as u64 + 1).wrapping_mul(0xD1B5_4A32_D192_ED03));
        let mut r = Rng(mix | 1);
        for _ in 0..4 {
            r.next();
        }
        r
    }

    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        ((self.next() >> 11) % n as u64) as usize
    }
}

fn weak() -> crate::crypto::KdfParams {
    crate::crypto::KdfParams::weak_for_tests()
}

fn guard<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

struct LeaseRec {
    lease: Arc<Leased<SecretString>>,
    /// Set once a call answered `None`: the lease must never answer with a value again.
    answered_none: AtomicBool,
    /// Set before `release` is called.
    released: AtomicBool,
}

struct WatchRec {
    /// Keeps the watch armed; dropping it cancels the callback.
    guard: Mutex<Option<Arc<LockWatch>>>,
    token_gen: u64,
    hits: Arc<AtomicU64>,
    dropped: AtomicBool,
}

struct World {
    seq: u64,
    /// The store under test, and a second handle on the same database file that re-keys the vault.
    a: Store,
    b: Store,
    /// How many times the master password was changed (the password is `pw<n>`).
    password: Mutex<u32>,
    leases: Mutex<Vec<Arc<LeaseRec>>>,
    watches: Mutex<Vec<Arc<WatchRec>>>,
    /// Problems found inside watch callbacks, which cannot panic usefully.
    violations: Arc<Mutex<Vec<String>>>,
    trace: Mutex<Vec<String>>,
    gen_reads: AtomicUsize,
}

impl World {
    fn fail(&self, what: &str) -> ! {
        let trace = guard(&self.trace);
        let tail = trace.len().saturating_sub(60);
        panic!(
            "lease model: {what}\nsequence (NEKOTERM_LEASE_MODEL_SEED) = {}\nlast actions:\n  {}",
            self.seq,
            trace[tail..].join("\n  ")
        );
    }

    fn log(&self, thread: usize, what: String) {
        guard(&self.trace).push(format!("t{thread}: {what}"));
    }

    fn generation(&self) -> u64 {
        self.gen_reads.fetch_add(1, Ordering::Relaxed);
        self.a.inner.lock_state.generation.load(Ordering::SeqCst)
    }

    fn password(&self) -> String {
        format!("pw{}", *guard(&self.password))
    }

    fn check_violations(&self) {
        let v = guard(&self.violations);
        if let Some(first) = v.first() {
            let first = first.clone();
            drop(v);
            self.fail(&first);
        }
    }

    /// The invariants about the generation that hold at every instant.
    fn check_generation(&self, last_seen: &mut u64) {
        // Unlike the spec (where `ChangedAtNeverAhead` holds by the definition of the actions), this
        // reads the real atomics, so it can fail if `bump_changed` is reordered: it stays.
        // `changed_at` is stored after the fetch_add, so read it first.
        let changed_at = self.a.inner.lock_state.changed_at.load(Ordering::SeqCst);
        let g = self.generation();
        if g < *last_seen {
            self.fail(&format!(
                "GenerationOnlyGrows: generation went from {last_seen} to {g}"
            ));
        }
        *last_seen = g;
        if changed_at > g {
            self.fail(&format!(
                "ChangedAtNeverAhead: changed_at {changed_at} > generation {g}"
            ));
        }
        let t = self.a.lock_token();
        if t.lost_to_another_handle() && t.is_current() {
            self.fail("ChangedAtNeverAhead: lost_to_another_handle is true of a current token");
        }
    }

    fn pick_lease(&self, rng: &mut Rng) -> Option<Arc<LeaseRec>> {
        let g = guard(&self.leases);
        if g.is_empty() {
            None
        } else {
            Some(g[rng.below(g.len())].clone())
        }
    }

    // ---- actions (names follow the spec) -------------------------------------------------

    fn op_lease(&self, id: usize, rng: &mut Rng) {
        let token = self.a.lock_token();
        self.log(id, format!("take token gen {}", token.generation));
        if rng.below(2) == 0 {
            std::thread::yield_now(); // a lock can land between the token and the decryption
        }
        // The real decryption (`Vault::get`, in a read transaction). Without a usable key the
        // call gives up, as the spec's `Decrypt` does.
        let value = match self
            .a
            .vault()
            .with_params(weak())
            .get(&SecretKey::new("o", "s"))
        {
            Ok(Some(v)) => v,
            _ => {
                self.log(id, "decrypt failed: no lease".into());
                return;
            }
        };
        if rng.below(2) == 0 {
            std::thread::yield_now(); // and between the decryption and the lease
        }
        let g0 = self.generation();
        let lease = self.a.lease(token, value);
        let tok = lease.token.generation;
        // Born from a token that was already behind: wiped at birth (the check in `Store::lease`).
        if tok < g0 && matches!(*lease.guard(), Slot::Held(_)) {
            self.fail(&format!(
                "WithNeverStale: a lease with token {tok} was born holding its value at generation {g0}"
            ));
        }
        self.log(id, format!("lease token {tok} (generation was {g0})"));
        guard(&self.leases).push(Arc::new(LeaseRec {
            lease,
            answered_none: AtomicBool::new(tok < g0),
            released: AtomicBool::new(false),
        }));
    }

    fn op_with(&self, id: usize, rng: &mut Rng) {
        let Some(rec) = self.pick_lease(rng) else {
            return;
        };
        let tok = rec.lease.token.generation;
        let was_none = rec.answered_none.load(Ordering::SeqCst);
        let g0 = self.generation();
        let got = match rng.below(3) {
            0 => rec.lease.is_live().then_some(()),
            _ => rec.lease.with(|_| ()),
        };
        self.log(
            id,
            format!(
                "use lease(token {tok}) at generation >= {g0}: {}",
                if got.is_some() { "value" } else { "none" }
            ),
        );
        if got.is_some() {
            if tok < g0 {
                self.fail(&format!(
                    "WithNeverStale: a lease with token {tok} gave its value although the generation was already {g0}"
                ));
            }
            if was_none {
                self.fail("UnlockNeverRevives: a lease that answered none answered with a value");
            }
        } else {
            rec.answered_none.store(true, Ordering::SeqCst);
            if tok < g0 && !rec.released.load(Ordering::SeqCst) && !rec.lease.was_wiped_by_lock() {
                self.fail("a stale, never released lease did not report being wiped by the lock");
            }
        }
    }

    fn op_release(&self, rng: &mut Rng) {
        if let Some(rec) = self.pick_lease(rng) {
            rec.released.store(true, Ordering::SeqCst);
            rec.lease.release();
        }
    }

    fn op_watch(&self, id: usize, rng: &mut Rng) {
        let token = self.a.lock_token();
        let token_gen = token.generation;
        if rng.below(2) == 0 {
            std::thread::yield_now();
        }
        let hits = Arc::new(AtomicU64::new(0));
        let (h, s, v) = (hits.clone(), self.a.clone(), self.violations.clone());
        let touch_store = rng.below(2) == 0;
        let w = self.a.watch_lock(&token, move || {
            if h.fetch_add(1, Ordering::SeqCst) != 0 {
                guard(&v).push("WatchFiresAtMostOnce: a watch callback ran twice".into());
            }
            if store_lock_held() {
                // Calling the store from here would deadlock; report instead.
                guard(&v).push(
                    "NoObserverWhileConnHeld: a watch ran while its thread held the connection"
                        .into(),
                );
            } else if touch_store {
                let _ = s.schema_version();
            }
        });
        self.log(id, format!("watch token {token_gen}"));
        guard(&self.watches).push(Arc::new(WatchRec {
            guard: Mutex::new(Some(w)),
            token_gen,
            hits,
            dropped: AtomicBool::new(false),
        }));
    }

    fn op_drop_watch(&self, id: usize, rng: &mut Rng) {
        let rec = {
            let g = guard(&self.watches);
            if g.is_empty() {
                return;
            }
            g[rng.below(g.len())].clone()
        };
        rec.dropped.store(true, Ordering::SeqCst);
        let taken = guard(&rec.guard).take();
        drop(taken);
        self.log(id, format!("drop watch (token {})", rec.token_gen));
    }

    /// Store calls that take the connection mutex and, when another handle re-keyed the vault,
    /// notice the lock inside their transaction (`key_on`, `state`).
    fn op_store_call(&self, id: usize, rng: &mut Rng) {
        let v = self.a.vault().with_params(weak());
        let key = SecretKey::new("o", "s");
        let what = match rng.below(6) {
            0 => {
                let _ = v.state();
                "state"
            }
            1 => {
                let _ = v.get(&key);
                "get"
            }
            2 => {
                let _ = v.set(&key, &SecretString::new("x"));
                "set"
            }
            3 => {
                let _ = self.a.list_bookmarks();
                "list_bookmarks"
            }
            4 => {
                let _ = self.a.with_conn(|_| {
                    std::thread::yield_now();
                    Ok(())
                });
                "with_conn"
            }
            _ => {
                let _ = self.a.with_tx(|_| {
                    std::thread::yield_now();
                    Ok(())
                });
                "with_tx"
            }
        };
        self.log(id, format!("store call {what}"));
    }

    fn op_lock(&self, id: usize) {
        self.a.vault().lock();
        self.log(id, "Vault::lock".into());
    }

    fn op_unlock(&self, id: usize) {
        let pw = self.password();
        let r = self.a.vault().with_params(weak()).unlock(&pw);
        self.log(
            id,
            format!("unlock: {}", if r.is_ok() { "ok" } else { "err" }),
        );
    }

    /// Another handle re-keys the vault; this store's key is stale from now on.
    fn op_rekey(&self, id: usize) {
        let mut n = guard(&self.password);
        let (old, new) = (format!("pw{}", *n), format!("pw{}", *n + 1));
        let vb = self.b.vault().with_params(weak());
        if vb.unlock(&old).is_ok() && vb.change_master_password(&old, &new).is_ok() {
            *n += 1;
        }
        drop(n);
        self.log(id, "re-key from the other handle".into());
    }

    // ---- the quiet state -----------------------------------------------------------------

    fn check_quiet(&self, round: usize) {
        self.check_violations();
        let g = self.generation();
        for (i, rec) in guard(&self.leases).iter().enumerate() {
            let tok = rec.lease.token.generation;
            if tok < g && matches!(*rec.lease.guard(), Slot::Held(_)) {
                self.fail(&format!(
                    "NoLostDelivery: after round {round}, lease #{i} (token {tok}) still holds its value at generation {g}"
                ));
            }
        }
        for (i, rec) in guard(&self.watches).iter().enumerate() {
            let hits = rec.hits.load(Ordering::SeqCst);
            if hits > 1 {
                self.fail(&format!(
                    "WatchFiresAtMostOnce: watch #{i} ran {hits} times"
                ));
            }
            if !rec.dropped.load(Ordering::SeqCst) && rec.token_gen < g && hits != 1 {
                self.fail(&format!(
                    "NoLostDelivery: after round {round}, watch #{i} (token {}) did not fire at generation {g} ({hits} runs)",
                    rec.token_gen
                ));
            }
        }
    }
}

fn run_sequence(seq: u64) -> [u64; 10] {
    let dir = tempfile::tempdir().expect("tempdir");
    let a = Store::open_in_dir(dir.path()).expect("store a");
    let b = Store::open_in_dir(dir.path()).expect("store b");
    a.vault().with_params(weak()).init("pw0").expect("init");
    // The value every lease decrypts (the real `Vault::get`).
    a.vault()
        .with_params(weak())
        .set(&SecretKey::new("o", "s"), &SecretString::new("x"))
        .expect("set");
    let world = World {
        seq,
        a,
        b,
        password: Mutex::new(0),
        leases: Mutex::new(Vec::new()),
        watches: Mutex::new(Vec::new()),
        violations: Arc::new(Mutex::new(Vec::new())),
        trace: Mutex::new(Vec::new()),
        gen_reads: AtomicUsize::new(0),
    };
    let tallies: Mutex<[u64; 10]> = Mutex::new([0; 10]);
    for round in 0..ROUNDS {
        std::thread::scope(|s| {
            for id in 0..THREADS {
                let (world, tallies) = (&world, &tallies);
                s.spawn(move || {
                    let mut rng = Rng::new(seq * 1000 + round as u64, id);
                    let mut last_seen = 0u64;
                    let mut local = [0u64; 10];
                    for _ in 0..OPS_PER_ROUND {
                        let kind = rng.below(100);
                        let slot = match kind {
                            0..=17 => {
                                world.op_lease(id, &mut rng);
                                0
                            }
                            18..=37 => {
                                world.op_with(id, &mut rng);
                                1
                            }
                            38..=41 => {
                                world.op_release(&mut rng);
                                2
                            }
                            42..=53 => {
                                world.op_watch(id, &mut rng);
                                3
                            }
                            54..=57 => {
                                world.op_drop_watch(id, &mut rng);
                                4
                            }
                            58..=72 => {
                                world.op_store_call(id, &mut rng);
                                5
                            }
                            73..=80 => {
                                world.op_lock(id);
                                6
                            }
                            81..=90 => {
                                world.op_unlock(id);
                                7
                            }
                            _ => {
                                world.op_rekey(id);
                                8
                            }
                        };
                        local[slot] += 1;
                        world.check_generation(&mut last_seen);
                        world.check_violations();
                    }
                    let mut t = guard(tallies);
                    for (i, n) in local.iter().enumerate() {
                        t[i] += n;
                    }
                });
            }
        });
        world.check_quiet(round);
    }
    let counts = *guard(&tallies);
    counts
}

#[test]
fn leases_match_the_spec_model_on_random_sequences() {
    let cases: u64 = std::env::var("NEKOTERM_LEASE_MODEL_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(40);
    let only: Option<u64> = std::env::var("NEKOTERM_LEASE_MODEL_SEED")
        .ok()
        .and_then(|v| v.parse().ok());
    let range = match only {
        Some(s) => s..s + 1,
        None => 0..cases,
    };
    let started = Instant::now();
    let mut counts = [0u64; 10];
    let n = range.end - range.start;
    for seq in range {
        // Watchdog: the sequence runs on its own thread; if it does not report within the limit
        // it has deadlocked, and the test fails with the seed instead of hanging. (The stuck
        // threads are left behind; the test process ends right after.)
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let r = std::panic::catch_unwind(|| run_sequence(seq));
            let _ = tx.send(r);
        });
        match rx.recv_timeout(SEQUENCE_LIMIT) {
            Ok(Ok(c)) => {
                for (i, v) in c.iter().enumerate() {
                    counts[i] += v;
                }
            }
            Ok(Err(panic)) => std::panic::resume_unwind(panic),
            Err(_) => panic!(
                "lease model: sequence {seq} did not finish in {SEQUENCE_LIMIT:?}: deadlock \
                 (replay with NEKOTERM_LEASE_MODEL_SEED={seq})"
            ),
        }
    }
    eprintln!(
        "lease model: {n} sequences x {ROUNDS} rounds x {THREADS} threads x {OPS_PER_ROUND} ops in {:?}",
        started.elapsed()
    );
    eprintln!(
        "lease model: operation counts lease/with/release/watch/drop_watch/store_call/lock/unlock/rekey = {:?}",
        &counts[..9]
    );
}

/// A `Vault::lock` that lands while `unlock` derives its key finds no key to drop. It used to do
/// nothing, and then `unlock` cached the key: the lock was lost. Now the lock is counted and the
/// unlock fails with `VaultLocked`, leaving the vault locked. The test-only hook in `unlock`
/// (after the derivation, before the key is stored) lands the lock exactly in that window.
#[test]
fn a_lock_during_unlock_is_not_lost() {
    let dir = tempfile::tempdir().expect("tempdir");
    let a = Store::open_in_dir(dir.path()).expect("store");
    a.vault().with_params(weak()).init("pw").expect("init");
    a.vault().lock();
    let (derived_tx, derived_rx) = std::sync::mpsc::channel::<()>();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let a2 = a.clone();
    let unlocker = std::thread::spawn(move || {
        crate::vault::test_hook::set_after_derive(move || {
            let _ = derived_tx.send(());
            let _ = go_rx.recv();
        });
        a2.vault().unlock("pw")
    });
    derived_rx
        .recv()
        .expect("unlock reached the end of its derivation");
    a.vault().lock(); // the user's lock: no key held yet
    go_tx.send(()).expect("let unlock go on");
    let r = unlocker.join().expect("unlock thread");
    assert!(
        matches!(r, Err(crate::Error::VaultLocked)),
        "unlock must report that it was locked meanwhile, got {r:?}"
    );
    assert!(
        !a.vault().is_unlocked(),
        "the vault is unlocked although lock() was called while unlock was running"
    );
    // The refusal is only for that unlock: the next one succeeds.
    a.vault().unlock("pw").expect("unlock again");
    assert!(a.vault().is_unlocked());
}

/// Runs `f` on a thread whose key derivation pauses (test hook) until `go` is sent; returns the
/// receiver that says the derivation is done, the sender to continue, and the join handle.
fn paused_derivation<R: Send + 'static>(
    f: impl FnOnce() -> R + Send + 'static,
) -> (
    std::sync::mpsc::Receiver<()>,
    std::sync::mpsc::Sender<()>,
    std::thread::JoinHandle<R>,
) {
    let (derived_tx, derived_rx) = std::sync::mpsc::channel::<()>();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let h = std::thread::spawn(move || {
        crate::vault::test_hook::set_after_derive(move || {
            let _ = derived_tx.send(());
            let _ = go_rx.recv();
        });
        f()
    });
    (derived_rx, go_tx, h)
}

/// The snapshot of the lock requests is taken first thing in `unlock`: a lock that lands while
/// `unlock` still waits for the connection (a long write, another handle) is not lost either.
#[test]
fn a_lock_while_unlock_waits_for_the_connection_is_not_lost() {
    let dir = tempfile::tempdir().expect("tempdir");
    let a = Store::open_in_dir(dir.path()).expect("store");
    a.vault().with_params(weak()).init("pw").expect("init");
    a.vault().lock();
    let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let holder = {
        let a = a.clone();
        std::thread::spawn(move || {
            let _ = a.with_conn(|_| {
                let _ = held_tx.send(());
                let _ = release_rx.recv();
                Ok(())
            });
        })
    };
    held_rx.recv().expect("connection held");
    let a2 = a.clone();
    let unlocker = std::thread::spawn(move || a2.vault().unlock("pw"));
    while !a.vault().key_operation_running() {
        std::thread::yield_now();
    }
    a.vault().lock(); // unlock is queued behind the connection and has not read anything yet
    release_tx.send(()).expect("release");
    holder.join().expect("holder");
    let r = unlocker.join().expect("unlock thread");
    assert!(matches!(r, Err(crate::Error::VaultLocked)), "got {r:?}");
    assert!(!a.vault().is_unlocked());
}

#[test]
fn a_running_key_operation_is_visible_and_ends() {
    let dir = tempfile::tempdir().expect("tempdir");
    let a = Store::open_in_dir(dir.path()).expect("store");
    a.vault().with_params(weak()).init("pw").expect("init");
    a.vault().lock();
    assert!(!a.vault().key_operation_running());
    let a2 = a.clone();
    let (derived, go, h) = paused_derivation(move || a2.vault().unlock("pw"));
    derived.recv().expect("derived");
    assert!(a.vault().key_operation_running());
    go.send(()).expect("go");
    h.join().expect("join").expect("unlock");
    assert!(!a.vault().key_operation_running());
}

/// A password change on a vault that is locked when it starts re-keys the data and leaves the
/// vault locked, and says so.
#[test]
fn a_password_change_on_a_locked_vault_leaves_it_locked() {
    let dir = tempfile::tempdir().expect("tempdir");
    let a = Store::open_in_dir(dir.path()).expect("store");
    let v = a.vault().with_params(weak());
    v.init("old").expect("init");
    v.lock();
    let unlocked = v
        .change_master_password_unlocked("old", "new")
        .expect("change");
    assert!(!unlocked && !v.is_unlocked());
    assert!(matches!(v.unlock("old"), Err(crate::Error::WrongPassword)));
    v.unlock("new").expect("unlock with the new password");
}

/// A lock requested while the new key is derived stands: the data is re-keyed, the vault stays locked.
#[test]
fn a_lock_during_a_password_change_stands() {
    let dir = tempfile::tempdir().expect("tempdir");
    let a = Store::open_in_dir(dir.path()).expect("store");
    let v = a.vault().with_params(weak());
    v.init("old").expect("init");
    let v2 = v.clone();
    let (derived, go, h) =
        paused_derivation(move || v2.change_master_password_unlocked("old", "new"));
    derived.recv().expect("derived");
    v.lock();
    go.send(()).expect("go");
    assert!(matches!(h.join().expect("join"), Ok(false)));
    assert!(!v.is_unlocked());
    v.unlock("new").expect("unlock with the new password");
}

/// A vault locked when the change starts and unlocked with the old password while it re-keys ends
/// locked: the old key is dropped (an ordinary lock, not "changed elsewhere").
#[test]
fn an_unlock_with_the_old_password_during_a_password_change_ends_locked() {
    let dir = tempfile::tempdir().expect("tempdir");
    let a = Store::open_in_dir(dir.path()).expect("store");
    let v = a.vault().with_params(weak());
    v.init("old").expect("init");
    v.lock();
    let v2 = v.clone();
    let (derived, go, h) =
        paused_derivation(move || v2.change_master_password_unlocked("old", "new"));
    derived.recv().expect("derived");
    v.unlock("old")
        .expect("unlock with the old password lands first");
    let token = a.lock_token();
    go.send(()).expect("go");
    assert!(matches!(h.join().expect("join"), Ok(false)));
    assert!(!v.is_unlocked());
    assert!(!token.is_current() && !token.lost_to_another_handle());
    v.unlock("new").expect("unlock with the new password");
}

/// A password change that is not interrupted leaves the vault unlocked under the new key.
#[test]
fn an_uninterrupted_password_change_leaves_the_vault_unlocked() {
    let dir = tempfile::tempdir().expect("tempdir");
    let a = Store::open_in_dir(dir.path()).expect("store");
    let v = a.vault().with_params(weak());
    v.init("old").expect("init");
    assert!(matches!(
        v.change_master_password_unlocked("old", "new"),
        Ok(true)
    ));
    assert!(v.is_unlocked());
}

/// `init` that is locked while it derives creates the vault and leaves it locked.
#[test]
fn a_lock_during_init_leaves_the_new_vault_locked() {
    let dir = tempfile::tempdir().expect("tempdir");
    let a = Store::open_in_dir(dir.path()).expect("store");
    let v = a.vault().with_params(weak());
    let v2 = v.clone();
    let (derived, go, h) = paused_derivation(move || v2.init("pw"));
    derived.recv().expect("derived");
    v.lock();
    go.send(()).expect("go");
    let r = h.join().expect("join");
    assert!(matches!(r, Err(crate::Error::VaultLocked)), "got {r:?}");
    assert!(v.is_initialised().expect("initialised") && !v.is_unlocked());
    v.unlock("pw").expect("unlock");
}
