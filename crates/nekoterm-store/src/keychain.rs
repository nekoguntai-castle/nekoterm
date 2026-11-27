//! OS keychain backend (macOS Keychain, Windows Credential Manager, Linux
//! Secret Service via D-Bus) through the `keyring` crate.
//!
//! Entries are stored under service `nekoterm`, user `<owner>/<slot>`.
//! Keychains cannot be enumerated here, so cleanup iterates the known slots.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::time::{Duration, Instant};

use keyring::Entry;

use crate::error::{Error, Result};
use crate::secrets::{BackendKind, BackendState, SecretKey, SecretStore, SecretString};
use crate::util::new_id;

const SERVICE: &str = "nekoterm";

/// How long the non-prompting liveness check (and, where there is none, the whole probe) may take
/// before the keychain is declared not answering. Short: it runs when a connection or the settings
/// first need a backend.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// How long a real keychain operation (get, set, delete, and the probe's write) may take once the
/// service has proved it is alive. Long, because a locked keyring shows its own unlock dialog and
/// the call blocks until the user is done with it. Expiry does **not** trip the breaker.
pub const UNLOCK_TIMEOUT: Duration = Duration::from_secs(120);

/// A wait for the keychain shows up in [`waiting_for`] once it has lasted this long.
pub const WAIT_NOTICE_AFTER: Duration = Duration::from_secs(1);

/// How long a successful liveness answer is trusted before the next operation asks again.
const ALIVE_FOR: Duration = Duration::from_secs(5);

/// How often a waiting caller looks at the cancel counter.
const POLL: Duration = Duration::from_millis(50);

// ---- what the user can see and cancel ---------------------------------------------------------

static WAITS: Mutex<Vec<(u64, Instant)>> = Mutex::new(Vec::new());
static WAIT_ID: AtomicU64 = AtomicU64::new(1);
static CANCEL_GEN: AtomicU64 = AtomicU64::new(0);

struct WaitReg(u64);

impl WaitReg {
    fn new() -> WaitReg {
        let id = WAIT_ID.fetch_add(1, Ordering::SeqCst);
        WAITS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((id, Instant::now()));
        WaitReg(id)
    }
}

impl Drop for WaitReg {
    fn drop(&mut self) {
        WAITS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(i, _)| *i != self.0);
    }
}

/// How long the longest keychain wait in progress has lasted, once it is long enough to tell the
/// user about it (the service is alive and is probably showing an unlock dialog). `None` when
/// nothing is waiting or the wait is still short.
pub fn waiting_for() -> Option<Duration> {
    let w = WAITS.lock().unwrap_or_else(|e| e.into_inner());
    w.iter()
        .map(|(_, t)| t.elapsed())
        .filter(|d| *d >= WAIT_NOTICE_AFTER)
        .max()
}

/// The "Cancel" of the waiting notice: every keychain wait that has started stops waiting and
/// reports [`Error::KeychainCancelled`]. Nothing is marked broken; the abandoned call finishes on
/// its helper thread by itself.
pub fn cancel_waiting() {
    CANCEL_GEN.fetch_add(1, Ordering::SeqCst);
}

/// A write that landed after its caller had been told it failed was taken back; see
/// [`take_late_notices`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LateNotice {
    pub key: SecretKey,
    /// `true`: the late value could not be removed again, so what the keychain holds for this key
    /// is not known (a binding digest would refuse it anyway).
    pub unverified: bool,
}

static LATE: Mutex<Vec<LateNotice>> = Mutex::new(Vec::new());

/// Notices about writes that completed after their deadline (or after the user cancelled the
/// wait), for the application to show. Drains the list.
pub fn take_late_notices() -> Vec<LateNotice> {
    std::mem::take(&mut *LATE.lock().unwrap_or_else(|e| e.into_inner()))
}

type SetSeq = Vec<((String, SecretKey), u64)>;
static SET_SEQ: Mutex<SetSeq> = Mutex::new(Vec::new());

/// Number a write of `key`; a late completion is taken back only while no newer write of the
/// same key has begun.
fn next_set_seq(service: &str, key: &SecretKey) -> u64 {
    let mut g = SET_SEQ.lock().unwrap_or_else(|e| e.into_inner());
    let id = (service.to_string(), key.clone());
    let n = WAIT_ID.fetch_add(1, Ordering::SeqCst);
    match g.iter_mut().find(|(k, _)| *k == id) {
        Some((_, v)) => *v = n,
        None => g.push((id, n)),
    }
    n
}

fn is_latest_set(service: &str, key: &SecretKey, n: u64) -> bool {
    let g = SET_SEQ.lock().unwrap_or_else(|e| e.into_inner());
    g.iter()
        .find(|((s, k), _)| s == service && k == key)
        .is_some_and(|(_, v)| *v == n)
}

// ---- the guard --------------------------------------------------------------------------------

enum St<T> {
    Waiting,
    Done(Result<T>),
    Abandoned,
    Taken,
}

struct Slot<T> {
    st: Mutex<St<T>>,
    cv: Condvar,
}

enum Waited<T> {
    Done(Result<T>),
    TimedOut,
    Cancelled,
}

type Late<T> = Box<dyn FnOnce(Result<T>) + Send>;

/// Runs blocking OS keychain calls on a helper thread and stops waiting at a deadline, because
/// the underlying call (a D-Bus round trip to the secret service on Linux) cannot be cancelled.
///
/// Two kinds of deadline, because two different things can take long:
///
/// * [`Guard::run`]: a short deadline for a call that **never waits for the user** (the
///   non-prompting liveness check). Expiry means the service is wedged and *trips* the guard (a
///   circuit breaker): every later call fails at once with [`Error::KeychainNotAnswering`]
///   instead of spawning another stuck thread. The ways back are [`Guard::reset`] (the "try
///   again" button) and a timed-out helper that finally returns successfully, which closes the
///   breaker itself.
/// * [`Guard::run_op`]: the real operation, which may need the user to unlock the keyring and so
///   runs under a long deadline that the user can also cancel. Expiry or cancel gives
///   [`Error::KeychainCancelled`] and does **not** trip the breaker: a slow human is not a broken
///   service. While it waits it is listed in [`waiting_for`].
#[derive(Debug)]
pub struct Guard {
    tripped: Arc<AtomicBool>,
    /// Helper threads whose caller gave up and which have not returned yet.
    stuck: Arc<AtomicUsize>,
    alive_at: Mutex<Option<Instant>>,
}

impl Default for Guard {
    fn default() -> Guard {
        Guard::new()
    }
}

impl Guard {
    pub fn new() -> Guard {
        Guard {
            tripped: Arc::new(AtomicBool::new(false)),
            stuck: Arc::new(AtomicUsize::new(0)),
            alive_at: Mutex::new(None),
        }
    }

    pub fn is_tripped(&self) -> bool {
        self.tripped.load(Ordering::SeqCst)
    }

    pub(crate) fn trip(&self) {
        self.tripped.store(true, Ordering::SeqCst);
        self.forget_alive();
    }

    pub fn reset(&self) {
        self.tripped.store(false, Ordering::SeqCst);
        self.forget_alive();
    }

    /// Calls that were given up on and have not returned (they hold the keyring crate's process
    /// wide lock, so a new real operation would queue behind them).
    pub fn stuck(&self) -> usize {
        self.stuck.load(Ordering::SeqCst)
    }

    fn forget_alive(&self) {
        *self.alive_at.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    fn start<T: Send + 'static>(
        &self,
        f: impl FnOnce() -> Result<T> + Send + 'static,
        late: Option<Late<T>>,
    ) -> Result<Arc<Slot<T>>> {
        let slot = Arc::new(Slot {
            st: Mutex::new(St::Waiting),
            cv: Condvar::new(),
        });
        let (s, tripped, stuck) = (slot.clone(), self.tripped.clone(), self.stuck.clone());
        let spawned = std::thread::Builder::new()
            .name("nekoterm-keychain".into())
            .spawn(move || {
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
                    .unwrap_or_else(|_| Err(Error::Keychain("keychain call failed".into())));
                let mut g = s.st.lock().unwrap_or_else(|e| e.into_inner());
                if matches!(*g, St::Abandoned) {
                    drop(g);
                    stuck.fetch_sub(1, Ordering::SeqCst);
                    // It answered after all: the service is alive.
                    if r.is_ok() {
                        tripped.store(false, Ordering::SeqCst);
                    }
                    if let Some(l) = late {
                        l(r);
                    }
                } else {
                    *g = St::Done(r);
                    s.cv.notify_all();
                }
            });
        if spawned.is_err() {
            return Err(Error::Keychain("could not start a keychain thread".into()));
        }
        Ok(slot)
    }

    fn wait<T>(&self, slot: &Slot<T>, timeout: Duration, cancellable: bool) -> Waited<T> {
        let gen = CANCEL_GEN.load(Ordering::SeqCst);
        let deadline = Instant::now() + timeout;
        let mut g = slot.st.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if matches!(*g, St::Done(_)) {
                if let St::Done(r) = std::mem::replace(&mut *g, St::Taken) {
                    return Waited::Done(r);
                }
            }
            let cancelled = cancellable && CANCEL_GEN.load(Ordering::SeqCst) != gen;
            let now = Instant::now();
            if cancelled || now >= deadline {
                *g = St::Abandoned;
                self.stuck.fetch_add(1, Ordering::SeqCst);
                return if cancelled {
                    Waited::Cancelled
                } else {
                    Waited::TimedOut
                };
            }
            let slice = (deadline - now).min(POLL);
            g = slot
                .cv
                .wait_timeout(g, slice)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    /// Run `f` (which must never wait for the user) on a helper thread and wait at most
    /// `timeout`; expiry trips the guard. The helper thread is left behind if it never returns
    /// (it holds no lock of this crate: `f` must not take any).
    pub fn run<T: Send + 'static>(
        &self,
        timeout: Duration,
        f: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> Result<T> {
        if self.is_tripped() {
            return Err(Error::KeychainNotAnswering);
        }
        let slot = self.start(f, None)?;
        match self.wait(&slot, timeout, false) {
            Waited::Done(r) => r,
            Waited::TimedOut | Waited::Cancelled => {
                self.trip();
                Err(Error::KeychainNotAnswering)
            }
        }
    }

    /// A real operation that may wait for the user: `live` (a non-prompting check, where the
    /// platform has one) must answer within `PROBE_TIMEOUT` or the guard trips; then `f` runs under
    /// [`UNLOCK_TIMEOUT`], cancellable, without ever tripping. `late` runs on the helper thread
    /// with the result when `f` returns after its caller stopped waiting.
    pub fn run_op<T: Send + 'static>(
        &self,
        live: Option<fn() -> Result<()>>,
        f: impl FnOnce() -> Result<T> + Send + 'static,
        late: Option<Late<T>>,
    ) -> Result<T> {
        self.run_op_with(live, PROBE_TIMEOUT, UNLOCK_TIMEOUT, f, late)
    }

    pub fn run_op_with<T: Send + 'static>(
        &self,
        live: Option<fn() -> Result<()>>,
        live_timeout: Duration,
        long: Duration,
        f: impl FnOnce() -> Result<T> + Send + 'static,
        late: Option<Late<T>>,
    ) -> Result<T> {
        if self.is_tripped() {
            return Err(Error::KeychainNotAnswering);
        }
        if let Some(l) = live {
            self.ensure_alive(l, live_timeout)?;
        }
        self.run_long(long, f, late)
    }

    fn ensure_alive(&self, live: fn() -> Result<()>, timeout: Duration) -> Result<()> {
        let fresh = self
            .alive_at
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some_and(|t| t.elapsed() < ALIVE_FOR);
        if fresh {
            return Ok(());
        }
        self.run(timeout, live)?;
        *self.alive_at.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
        Ok(())
    }

    /// `f` under `long`, cancellable, registered as a visible wait; never trips.
    pub fn run_long<T: Send + 'static>(
        &self,
        long: Duration,
        f: impl FnOnce() -> Result<T> + Send + 'static,
        late: Option<Late<T>>,
    ) -> Result<T> {
        let slot = self.start(f, late)?;
        let _reg = WaitReg::new();
        match self.wait(&slot, long, true) {
            Waited::Done(r) => r,
            Waited::TimedOut | Waited::Cancelled => Err(Error::KeychainCancelled),
        }
    }
}

/// Tests that talk to the real OS keychain (which can prompt, unlock or write to a developer's
/// keyring) run only when this environment variable is set to `1`. Every other test uses the
/// vault or an in-memory external store.
pub const REAL_KEYCHAIN_TESTS_ENV: &str = "NEKOTERM_REAL_KEYCHAIN_TESTS";

pub fn real_keychain_tests_enabled() -> bool {
    std::env::var(REAL_KEYCHAIN_TESTS_ENV).is_ok_and(|v| v == "1")
}

/// The process-wide breaker for the real OS keychain.
static BREAKER: LazyLock<Guard> = LazyLock::new(Guard::new);

/// Has the OS keychain stopped answering in this process (until [`Keychain::reset_breaker`])?
pub fn not_answering() -> bool {
    BREAKER.is_tripped()
}

#[derive(Debug, Default, Clone)]
pub struct Keychain {
    service: String,
}

/// Map keyring errors without ever formatting variants that carry secret bytes
/// (`BadEncoding`, `BadDataFormat`).
fn map_err(e: keyring::Error) -> Error {
    use keyring::Error as K;
    match e {
        K::NoDefaultStore => {
            Error::KeychainUnavailable("no credential store on this platform".into())
        }
        K::NoStorageAccess(p) => Error::KeychainUnavailable(format!("storage not accessible: {p}")),
        K::PlatformFailure(p) => Error::Keychain(format!("platform failure: {p}")),
        K::NoEntry => Error::Keychain("no such entry".into()),
        K::BadEncoding(_) | K::BadDataFormat(..) => {
            Error::Keychain("stored value is not valid text".into())
        }
        K::TooLong(what, n) => Error::Keychain(format!("{what} longer than {n}")),
        K::Ambiguous(_) => Error::Keychain("ambiguous entry".into()),
        _ => Error::Keychain("keychain operation failed".into()),
    }
}

impl Keychain {
    pub fn new() -> Keychain {
        Keychain {
            service: SERVICE.into(),
        }
    }

    /// Use another service name (so tests never touch real entries).
    pub fn with_service(service: impl Into<String>) -> Keychain {
        Keychain {
            service: service.into(),
        }
    }

    /// Check that the keychain really works here by writing, reading back and deleting a
    /// throw-away entry. Where the platform has a non-prompting liveness call (Linux), that call
    /// comes first under [`PROBE_TIMEOUT`] and is the only thing that can make the keychain "not
    /// answering"; the write that follows may wait for the user to unlock the keyring (up to
    /// [`UNLOCK_TIMEOUT`], cancellable) and then fails with [`Error::KeychainCancelled`], which is
    /// neither "unavailable" nor "silent". Elsewhere the whole probe runs under the short deadline.
    /// Errors mean "use the vault instead" except those two.
    pub fn probe() -> Result<()> {
        Self::probe_with(
            &BREAKER,
            crate::keychain_live::liveness(),
            PROBE_TIMEOUT,
            UNLOCK_TIMEOUT,
        )
    }

    fn probe_with(
        guard: &Guard,
        live: Option<fn() -> Result<()>>,
        short: Duration,
        long: Duration,
    ) -> Result<()> {
        let exercise = || {
            let service = "nekoterm-probe";
            let key = SecretKey::new(format!("probe-{}", new_id()), "probe");
            let value = SecretString::new("probe-value");
            raw_set(service, &key, &value)?;
            let back = raw_get(service, &key);
            let _ = raw_delete(service, &key);
            match back? {
                Some(v) if v == value => Ok(()),
                _ => Err(Error::KeychainUnavailable(
                    "probe entry did not read back".into(),
                )),
            }
        };
        match live {
            Some(l) => {
                guard.run(short, l)?;
                guard.run_long(long, exercise, None)
            }
            None => guard.run(short, exercise),
        }
    }

    /// The explicit "try again": close the circuit breaker and ask the service whether it is
    /// alive. On Linux that is the non-prompting liveness call on a **fresh** bus connection. It
    /// cannot rescue a call that is still stuck: the `keyring` crate serialises every operation
    /// behind one process-wide lock and a stuck call holds it, so while one is outstanding this
    /// stays "not answering" (it clears by itself when that call returns, and the message tells
    /// the user to restart NekoTerm if the keychain was restarted).
    pub fn retry_probe() -> Result<()> {
        BREAKER.reset();
        match crate::keychain_live::liveness() {
            Some(l) => {
                BREAKER.run(PROBE_TIMEOUT, l)?;
                if BREAKER.stuck() > 0 {
                    BREAKER.trip();
                    return Err(Error::KeychainNotAnswering);
                }
                Ok(())
            }
            None => Self::probe(),
        }
    }

    /// Calls given up on that have not returned yet (see [`Guard::stuck`]).
    pub fn stuck_calls() -> usize {
        BREAKER.stuck()
    }

    /// Close the breaker without probing (tests).
    pub fn reset_breaker() {
        BREAKER.reset();
    }

    fn service_name(&self) -> String {
        if self.service.is_empty() {
            SERVICE.to_string()
        } else {
            self.service.clone()
        }
    }
}

fn entry(service: &str, key: &SecretKey) -> Result<Entry> {
    Entry::new(service, &format!("{}/{}", key.owner, key.slot)).map_err(map_err)
}

fn raw_set(service: &str, key: &SecretKey, value: &SecretString) -> Result<()> {
    entry(service, key)?
        .set_password(value.expose())
        .map_err(map_err)
}

fn raw_get(service: &str, key: &SecretKey) -> Result<Option<SecretString>> {
    match entry(service, key)?.get_password() {
        Ok(p) => Ok(Some(SecretString::new(p))),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(map_err(e)),
    }
}

fn raw_delete(service: &str, key: &SecretKey) -> Result<bool> {
    match entry(service, key)?.delete_credential() {
        Ok(()) => Ok(true),
        Err(keyring::Error::NoEntry) => Ok(false),
        Err(e) => Err(map_err(e)),
    }
}

impl SecretStore for Keychain {
    fn kind(&self) -> BackendKind {
        BackendKind::Keychain
    }

    fn state(&self) -> Result<BackendState> {
        Ok(BackendState::Ready)
    }

    fn set(&self, key: &SecretKey, value: &SecretString) -> Result<()> {
        let (service, key, value) = (self.service_name(), key.clone(), value.clone());
        let seq = next_set_seq(&service, &key);
        // A write that lands after its caller was told it failed would replace the previous good
        // value while no binding digest was written for it, and so make the old password
        // unusable without a word. Take it back (unless a newer write of the key has begun) and
        // say so.
        let (s2, k2) = (service.clone(), key.clone());
        let late: Late<()> = Box::new(move |r| {
            if r.is_ok() && is_latest_set(&s2, &k2, seq) {
                let unverified = raw_delete(&s2, &k2).is_err();
                LATE.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(LateNotice {
                        key: k2,
                        unverified,
                    });
            }
        });
        BREAKER.run_op(
            crate::keychain_live::liveness(),
            move || raw_set(&service, &key, &value),
            Some(late),
        )
    }

    fn get(&self, key: &SecretKey) -> Result<Option<SecretString>> {
        let (service, key) = (self.service_name(), key.clone());
        BREAKER.run_op(
            crate::keychain_live::liveness(),
            move || raw_get(&service, &key),
            None,
        )
    }

    fn delete(&self, key: &SecretKey) -> Result<bool> {
        let (service, key) = (self.service_name(), key.clone());
        BREAKER.run_op(
            crate::keychain_live::liveness(),
            move || raw_delete(&service, &key),
            None,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs the real keychain round trip only if a working keychain exists on
    /// this machine; otherwise it reports that it skipped.
    #[test]
    fn real_keychain_round_trip_if_available() {
        if !real_keychain_tests_enabled() {
            eprintln!("SKIPPED real keychain test: set {REAL_KEYCHAIN_TESTS_ENV}=1 to run it");
            return;
        }
        if let Err(e) = Keychain::probe() {
            eprintln!("SKIPPED keychain test: not available here ({e})");
            return;
        }
        eprintln!("RAN keychain test against the real OS keychain");
        let kc = Keychain::with_service("nekoterm-test");
        let key = SecretKey::new(format!("test-{}", new_id()), "password");
        assert!(kc.get(&key).unwrap().is_none());
        kc.set(&key, &"s3cret \u{1F511}".into()).unwrap();
        assert_eq!(kc.get(&key).unwrap().unwrap().expose(), "s3cret \u{1F511}");
        kc.set(&key, &"changed".into()).unwrap();
        assert_eq!(kc.get(&key).unwrap().unwrap().expose(), "changed");
        assert!(kc.delete(&key).unwrap());
        assert!(!kc.delete(&key).unwrap());
        assert!(kc.get(&key).unwrap().is_none());
        kc.delete_keys(std::slice::from_ref(&key)).unwrap();
    }

    #[test]
    fn a_call_that_never_returns_ends_at_the_deadline_and_trips_the_breaker() {
        let g = Guard::new();
        let t = std::time::Instant::now();
        let r: Result<()> = g.run(Duration::from_millis(150), || {
            std::thread::sleep(Duration::from_secs(30));
            Ok(())
        });
        assert!(matches!(r, Err(Error::KeychainNotAnswering)), "{r:?}");
        assert!(t.elapsed() < Duration::from_secs(5));
        assert!(g.is_tripped());
        // Open breaker: fails at once and never runs the closure.
        let t = std::time::Instant::now();
        let ran = std::sync::Arc::new(AtomicBool::new(false));
        let ran2 = ran.clone();
        let r: Result<()> = g.run(Duration::from_secs(5), move || {
            ran2.store(true, Ordering::SeqCst);
            Ok(())
        });
        assert!(matches!(r, Err(Error::KeychainNotAnswering)));
        assert!(t.elapsed() < Duration::from_millis(100));
        assert!(!ran.load(Ordering::SeqCst));
        // The explicit retry path closes it again.
        g.reset();
        assert_eq!(g.run(Duration::from_secs(5), || Ok(7)).unwrap(), 7);
        assert!(!g.is_tripped());
    }

    #[test]
    fn a_slow_but_answering_call_does_not_trip_and_errors_pass_through() {
        let g = Guard::new();
        let r = g.run(Duration::from_secs(5), || {
            std::thread::sleep(Duration::from_millis(50));
            Ok(1)
        });
        assert_eq!(r.unwrap(), 1);
        let r: Result<()> = g.run(Duration::from_secs(5), || {
            Err(Error::Keychain("denied".into()))
        });
        assert!(matches!(r, Err(Error::Keychain(_))));
        assert!(!g.is_tripped());
        let r: Result<()> = g.run(Duration::from_secs(5), || panic!("boom"));
        assert!(matches!(r, Err(Error::Keychain(_))));
        assert!(!g.is_tripped());
    }

    /// Tests that start or cancel waits share one process-wide cancel counter.
    static WAIT_TESTS: Mutex<()> = Mutex::new(());

    #[test]
    fn a_real_operation_may_take_longer_than_the_probe_without_tripping() {
        let _l = WAIT_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let g = Guard::new();
        let live: fn() -> Result<()> = || Ok(());
        let r = g.run_op_with(
            Some(live),
            Duration::from_millis(100),
            Duration::from_secs(5),
            || {
                std::thread::sleep(Duration::from_millis(500));
                Ok(5)
            },
            None,
        );
        assert_eq!(r.unwrap(), 5);
        assert!(!g.is_tripped());
    }

    #[test]
    fn a_service_that_fails_the_liveness_call_trips_before_any_operation_runs() {
        let _l = WAIT_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let g = Guard::new();
        let live: fn() -> Result<()> = || {
            std::thread::sleep(Duration::from_secs(30));
            Ok(())
        };
        let ran = Arc::new(AtomicBool::new(false));
        let r2 = ran.clone();
        let t = Instant::now();
        let r: Result<()> = g.run_op_with(
            Some(live),
            Duration::from_millis(150),
            Duration::from_secs(5),
            move || {
                r2.store(true, Ordering::SeqCst);
                Ok(())
            },
            None,
        );
        assert!(matches!(r, Err(Error::KeychainNotAnswering)), "{r:?}");
        assert!(t.elapsed() < Duration::from_secs(3));
        assert!(g.is_tripped());
        assert!(!ran.load(Ordering::SeqCst));
    }

    #[test]
    fn running_out_of_unlock_time_does_not_trip_and_a_late_result_is_handed_over() {
        let _l = WAIT_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let g = Guard::new();
        let (tx, rx) = std::sync::mpsc::channel();
        let late: Late<i32> = Box::new(move |r| {
            let _ = tx.send(r.is_ok());
        });
        let r = g.run_long(
            Duration::from_millis(100),
            || {
                std::thread::sleep(Duration::from_millis(400));
                Ok(1)
            },
            Some(late),
        );
        assert!(matches!(r, Err(Error::KeychainCancelled)), "{r:?}");
        assert!(!g.is_tripped());
        assert_eq!(g.stuck(), 1);
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(true));
        let t = Instant::now();
        while g.stuck() != 0 && t.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(g.stuck(), 0);
    }

    #[test]
    fn cancelling_the_wait_ends_it_at_once_and_shows_while_it_lasts() {
        let _l = WAIT_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let g = Guard::new();
        let canceller = std::thread::spawn(|| {
            let t = Instant::now();
            while waiting_for().is_none() && t.elapsed() < Duration::from_secs(10) {
                std::thread::sleep(Duration::from_millis(20));
            }
            let shown = waiting_for().is_some();
            cancel_waiting();
            shown
        });
        let t = Instant::now();
        let r: Result<()> = g.run_long(
            Duration::from_secs(60),
            || {
                std::thread::sleep(Duration::from_secs(3));
                Ok(())
            },
            None,
        );
        assert!(matches!(r, Err(Error::KeychainCancelled)), "{r:?}");
        assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
        assert!(
            canceller.join().unwrap(),
            "the wait was listed after a second"
        );
        assert!(!g.is_tripped());
        assert!(waiting_for().is_none());
    }

    #[test]
    fn a_timed_out_helper_that_finally_succeeds_closes_the_breaker() {
        let g = Guard::new();
        let r: Result<()> = g.run(Duration::from_millis(100), || {
            std::thread::sleep(Duration::from_millis(400));
            Ok(())
        });
        assert!(matches!(r, Err(Error::KeychainNotAnswering)));
        assert!(g.is_tripped());
        let t = Instant::now();
        while g.is_tripped() && t.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!g.is_tripped(), "the late success closed it");
    }

    #[test]
    fn error_mapping_hides_secret_bytes() {
        let e = map_err(keyring::Error::BadEncoding(b"leaky-secret".to_vec()));
        assert!(!format!("{e} {e:?}").contains("leaky"));
    }
}
