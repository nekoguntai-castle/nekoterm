//! Loom model check of the lock generation and the lease machinery.
//!
//! Run with `RUSTFLAGS="--cfg nekoterm_loom" cargo test -p nekoterm-store --lib --release lease_loom`.
//! Loom replaces the atomics and mutexes of `lease.rs` (see the shim at its top) and runs each
//! test body under every thread interleaving, up to a preemption bound (6 unless
//! `LOOM_MAX_PREEMPTIONS` is set). It checks the code-level counterparts of the safety
//! properties of `specs/SecretsLease.tla`. No `Store` is involved (SQLite cannot run under
//! loom): the tests drive `LockState`, `Leased` and `LockWatch` directly, and `lease` / `watch`
//! below repeat the bodies of `Store::lease` / `Store::watch_lock`, which only add the store's
//! `Arc<LockState>`.

use super::*;
use loom::model::Builder;
use loom::sync::atomic::AtomicUsize;
use loom::thread;
use std::sync::atomic::{AtomicUsize as StdCount, Ordering as StdOrdering};

/// How many interleavings the last `model` call ran (printed with `--nocapture`).
static RUNS: StdCount = StdCount::new(0);

fn model(name: &str, f: impl Fn() + Sync + Send + 'static) {
    RUNS.store(0, StdOrdering::SeqCst);
    let mut b = Builder::new();
    if b.preemption_bound.is_none() {
        b.preemption_bound = Some(6);
    }
    b.check(move || {
        RUNS.fetch_add(1, StdOrdering::SeqCst);
        f();
    });
    println!(
        "loom {name}: {} interleavings (preemption bound {:?})",
        RUNS.load(StdOrdering::SeqCst),
        b.preemption_bound
    );
}

fn token(st: &Arc<LockState>) -> LockToken {
    LockToken {
        generation: st.generation.load(Ordering::SeqCst),
        state: st.clone(),
    }
}

/// `Store::lease` without the store.
fn lease<T: Send + 'static>(st: &Arc<LockState>, token: LockToken, value: T) -> Arc<Leased<T>> {
    let l = Arc::new(Leased {
        token,
        slot: Mutex::new(Slot::Held(value)),
    });
    let weak: Weak<dyn LockObserver> = Arc::downgrade(&l) as Weak<dyn LockObserver>;
    st.register(weak);
    l.with(|_| ());
    l
}

/// `Store::watch_lock` without the store; `hits` counts the callback runs.
fn watch(st: &Arc<LockState>, token: &LockToken, hits: &Arc<AtomicUsize>) -> Arc<LockWatch> {
    let h = hits.clone();
    let w = Arc::new(LockWatch {
        token: token.clone(),
        f: Mutex::new(Some(Box::new(move || {
            h.fetch_add(1, Ordering::SeqCst);
        }))),
    });
    let weak: Weak<dyn LockObserver> = Arc::downgrade(&w) as Weak<dyn LockObserver>;
    st.register(weak);
    if !token.is_current() {
        w.locked();
    }
    w
}

/// `Vault::lock` after it dropped the key.
fn lock(st: &LockState) {
    st.bump();
    st.deliver_all();
}

/// `WithNeverStale`: a `with` that begins after a lock completed answers `None`, a value it
/// handed out was handed out under a current generation, and once everything has stopped the
/// lease is wiped (`was_wiped_by_lock`), not merely unreadable.
#[test]
fn lease_loom_with_never_returns_a_value_after_the_lock() {
    model("with_never_stale", || {
        let st = Arc::new(LockState::default());
        let l = lease(&st, token(&st), 7u32);
        let locked = Arc::new(loom::sync::atomic::AtomicBool::new(false));

        let (st2, locked2) = (st.clone(), locked.clone());
        let locker = thread::spawn(move || {
            lock(&st2);
            locked2.store(true, Ordering::SeqCst);
        });
        let (l2, locked3) = (l.clone(), locked.clone());
        let user = thread::spawn(move || {
            let was_locked = locked3.load(Ordering::SeqCst);
            let r = l2.with(|v| *v);
            if was_locked {
                assert_eq!(r, None, "a value came out after the lock had returned");
            }
            if let Some(v) = r {
                assert_eq!(v, 7);
            }
            // Once it answered None it never answers with a value again.
            if r.is_none() {
                assert_eq!(l2.with(|v| *v), None, "an unlock-less revival");
            }
        });
        locker.join().unwrap();
        user.join().unwrap();
        assert_eq!(l.with(|v| *v), None);
        assert!(l.was_wiped_by_lock());
    });
}

/// A lease whose token was taken before a concurrent lock is born wiped or wiped at the lock;
/// it never answers afterwards (`lease` racing `bump` + `deliver`).
#[test]
fn lease_loom_a_lease_taken_during_a_lock_is_never_readable_after_it() {
    model("lease_during_lock", || {
        let st = Arc::new(LockState::default());
        let t = token(&st);
        let st2 = st.clone();
        let locker = thread::spawn(move || lock(&st2));
        let l = lease(&st, t, String::from("secret"));
        locker.join().unwrap();
        assert_eq!(l.with(|v| v.clone()), None);
        assert!(l.was_wiped_by_lock());
    });
}

/// A stale lease is wiped and a stale watch fires exactly once after `bump` + `deliver`, while
/// another thread reads the lease and registers a second watch on the stale token.
#[test]
fn lease_loom_stale_lease_wiped_and_stale_watch_fires_exactly_once() {
    model("stale_lease_and_watch", || {
        let st = Arc::new(LockState::default());
        let t = token(&st);
        let hits = Arc::new(AtomicUsize::new(0));
        let l = lease(&st, t.clone(), 1u8);
        let w = watch(&st, &t, &hits);

        let st2 = st.clone();
        let locker = thread::spawn(move || lock(&st2));
        let (l2, st3, t3) = (l.clone(), st.clone(), t.clone());
        let late_hits = Arc::new(AtomicUsize::new(0));
        let late_hits2 = late_hits.clone();
        let other = thread::spawn(move || {
            let _ = l2.with(|v| *v);
            // Registered while the lock may be landing: fires exactly once as well.
            let late = watch(&st3, &t3, &late_hits2);
            (late,)
        });
        locker.join().unwrap();
        let (late,) = other.join().unwrap();
        // Wiped by the observer call itself (the Debug view reads the slot without the generation check).
        assert_eq!(format!("{l:?}"), "Leased([wiped by lock])");
        assert_eq!(l.with(|v| *v), None);
        assert!(l.was_wiped_by_lock());
        assert_eq!(hits.load(Ordering::SeqCst), 1, "armed watch");
        assert_eq!(late_hits.load(Ordering::SeqCst), 1, "late watch");
        // Nothing left to deliver: more delivery calls do not fire again.
        st.deliver();
        st.deliver();
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(late_hits.load(Ordering::SeqCst), 1);
        drop((w, late));
    });
}

/// `NoLostDelivery`, the guaranteed part: two threads each lock (`bump` + `deliver`); once both
/// have returned, every observer registered earlier has run exactly once.
#[test]
fn lease_loom_two_concurrent_locks_deliver_to_every_observer() {
    model("two_concurrent_locks", || {
        let st = Arc::new(LockState::default());
        let t = token(&st);
        let hits = Arc::new(AtomicUsize::new(0));
        let l = lease(&st, t.clone(), 1u8);
        let w = watch(&st, &t, &hits);

        let st1 = st.clone();
        let a = thread::spawn(move || lock(&st1));
        let st2 = st.clone();
        let b = thread::spawn(move || {
            st2.bump_changed();
            st2.deliver();
        });
        a.join().unwrap();
        b.join().unwrap();
        // No `with` ran: only the observer call can have wiped it (the Debug view reads the slot as is).
        assert_eq!(format!("{l:?}"), "Leased([wiped by lock])");
        assert!(l.was_wiped_by_lock());
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        drop(w);
    });
}

/// A watch never fires twice: `deliver` from two threads and the immediate fire of `watch_lock`
/// on an already stale token all race for the one callback.
#[test]
fn lease_loom_a_watch_never_fires_twice() {
    model("watch_once", || {
        let st = Arc::new(LockState::default());
        let t = token(&st);
        let hits = Arc::new(AtomicUsize::new(0));
        let w = watch(&st, &t, &hits);
        st.bump();

        let (s1, s2) = (st.clone(), st.clone());
        let a = thread::spawn(move || s1.deliver());
        let b = thread::spawn(move || s2.deliver());
        let hits2 = Arc::new(AtomicUsize::new(0));
        let w2 = watch(&st, &t, &hits2);
        a.join().unwrap();
        b.join().unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(hits2.load(Ordering::SeqCst), 1);
        drop((w, w2));
    });
}

/// `lost_to_another_handle` is never true of a current token (`ChangedAtNeverAhead`).
#[test]
fn lease_loom_changed_at_is_never_ahead_of_the_generation() {
    model("changed_at", || {
        let st = Arc::new(LockState::default());
        let t = token(&st);
        let s2 = st.clone();
        let changer = thread::spawn(move || s2.bump_changed());
        let s3 = st.clone();
        let plain = thread::spawn(move || s3.bump());
        let lost = t.lost_to_another_handle();
        let current = t.is_current();
        assert!(
            !(lost && current),
            "lost to another handle but still current"
        );
        changer.join().unwrap();
        plain.join().unwrap();
        assert!(!t.is_current());
    });
}

/// Formerly known gap (a): with only the single `pending` flag, a thread's `deliver` could swap it to
/// false while another thread's `lock` found it already false and returned before any observer ran.
/// `lock` now calls `deliver_all` (no flag), so when it returns every observer registered before it
/// has been called. Checked on a lease whose value is dropped only by the observer call (the lease
/// is not read, so the lazy wipe in `with` cannot do it); the observer's own mutex makes a second
/// caller wait for a first one that is mid-call.
#[test]
fn lease_loom_lock_returns_only_after_the_observers_ran() {
    struct Probe(Arc<AtomicUsize>);
    impl Drop for Probe {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    model("lock_returns_after_observers", || {
        let st = Arc::new(LockState::default());
        let t = token(&st);
        let dropped = Arc::new(AtomicUsize::new(0));
        let l = lease(&st, t, Probe(dropped.clone()));

        // Thread `a` is another thread that dropped the key (noticed inside a transaction) and
        // delivers through the shared flag; thread `b` is `Vault::lock` that took the key later (an
        // unlock came between), the call the guarantee is about. A second `lock` that finds no key
        // does not bump and is not covered; the real `lock` cannot bump twice for one key.
        let s1 = st.clone();
        let a = thread::spawn(move || {
            s1.bump_changed();
            s1.deliver();
        });
        let s2 = st.clone();
        let d2 = dropped.clone();
        let b = thread::spawn(move || {
            lock(&s2);
            assert_eq!(
                d2.load(Ordering::SeqCst),
                1,
                "lock returned before the observer ran"
            );
        });
        a.join().unwrap();
        b.join().unwrap();
        drop(l);
    });
}

/// A watch registered after a bump but before the delivery snapshot has a current token and is left
/// alone by that bump's delivery (the former "spurious" fire); one with a stale token is told once.
/// Nothing bumps after the registration, so a current token stays current.
#[test]
fn lease_loom_current_token_is_not_told_stale_one_is() {
    model("current_token_not_told", || {
        let st = Arc::new(LockState::default());
        let stale = token(&st);
        st.bump();
        let cur = token(&st);
        let hits_stale = Arc::new(AtomicUsize::new(0));
        let hits_cur = Arc::new(AtomicUsize::new(0));
        let s1 = st.clone();
        let deliverer = thread::spawn(move || s1.deliver_all());
        let w_cur = watch(&st, &cur, &hits_cur);
        let w_stale = watch(&st, &stale, &hits_stale);
        deliverer.join().unwrap();
        assert_eq!(
            hits_cur.load(Ordering::SeqCst),
            0,
            "a current token was told"
        );
        assert!(
            hits_stale.load(Ordering::SeqCst) <= 1,
            "a stale watch fired twice"
        );
        // A stale watch registered after the delivery fired at registration; one registered
        // before is told by the delivery: either way it has fired by now.
        assert_eq!(hits_stale.load(Ordering::SeqCst), 1);
        drop((w_stale, w_cur));
    });
}
