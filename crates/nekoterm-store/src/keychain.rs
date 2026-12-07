//! OS keychain backend (macOS Keychain, Windows Credential Manager, Linux
//! Secret Service via D-Bus) through the `keyring` crate.
//!
//! Entries are stored under service `nekoterm`, user `<owner>/<slot>`.
//! Keychains cannot be enumerated here, so cleanup iterates the known slots.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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

/// How long the probe gives a keyring that the bus can start on demand (D-Bus activation) to
/// start and answer. Not a breaker deadline: running out of it trips nothing.
pub const ACTIVATION_TIMEOUT: Duration = Duration::from_secs(10);

static ACTIVATION_MS: AtomicU64 = AtomicU64::new(10_000);
/// The last probe found the keyring activatable but it did not start in time.
static ACTIVATION_PENDING: AtomicBool = AtomicBool::new(false);
/// The last probe found no keyring running on the bus.
static NOT_RUNNING: AtomicBool = AtomicBool::new(false);

/// Change the activation deadline (tests only).
#[doc(hidden)]
pub fn set_activation_timeout_for_tests(d: Duration) {
    ACTIVATION_MS.store(d.as_millis() as u64, Ordering::SeqCst);
}

/// The last probe found a keyring the bus can start on demand, and it did not start within the
/// activation deadline: "no keychain for now". `Auto` then uses the vault for this run without
/// fixing the choice (the next start asks again).
pub fn activation_pending() -> bool {
    ACTIVATION_PENDING.load(Ordering::SeqCst)
}

/// The last probe found no keyring running on the bus. `Auto` then uses the vault for this run
/// without fixing the choice until a keyring starts or the vault is initialised.
pub fn not_running() -> bool {
    NOT_RUNNING.load(Ordering::SeqCst)
}

pub(crate) fn set_not_running(v: bool) {
    NOT_RUNNING.store(v, Ordering::SeqCst);
}

/// How long the explicit "Try again" gives a keyring that is installed but not running to be
/// started by the bus and to answer.
pub const START_TIMEOUT: Duration = Duration::from_secs(10);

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

type ActivityHook = Arc<dyn Fn() + Send + Sync>;
static ACTIVITY_HOOKS: Mutex<Vec<(u64, ActivityHook)>> = Mutex::new(Vec::new());
static HOOK_ID: AtomicU64 = AtomicU64::new(1);

/// Keeps an activity hook registered until dropped.
pub struct ActivityHookGuard(u64);

impl Drop for ActivityHookGuard {
    fn drop(&mut self) {
        ACTIVITY_HOOKS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(id, _)| *id != self.0);
    }
}

/// Register a callback invoked whenever keychain wait state changes (a wait starts or finishes,
/// waits are cancelled, or a late write notice arrives). Unregistered when the guard is dropped.
pub fn add_activity_hook(hook: Arc<dyn Fn() + Send + Sync>) -> ActivityHookGuard {
    let id = HOOK_ID.fetch_add(1, Ordering::SeqCst);
    ACTIVITY_HOOKS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((id, hook));
    ActivityHookGuard(id)
}

fn notify_activity() {
    let hooks: Vec<ActivityHook> = ACTIVITY_HOOKS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .map(|(_, h)| h.clone())
        .collect();
    for h in hooks {
        h();
    }
}

/// True while at least one keychain operation is actively waiting.
pub fn has_active_waits() -> bool {
    !WAITS.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
}

struct WaitReg(u64);

impl WaitReg {
    fn new() -> WaitReg {
        let id = WAIT_ID.fetch_add(1, Ordering::SeqCst);
        WAITS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((id, Instant::now()));
        notify_activity();
        WaitReg(id)
    }
}

impl Drop for WaitReg {
    fn drop(&mut self) {
        WAITS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(i, _)| *i != self.0);
        notify_activity();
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
    notify_activity();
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

fn push_late_notice(notice: LateNotice) {
    LATE.lock().unwrap_or_else(|e| e.into_inner()).push(notice);
    notify_activity();
}

/// Notices about writes that completed after their deadline (or after the user cancelled the
/// wait), for the application to show. Drains the list.
pub fn take_late_notices() -> Vec<LateNotice> {
    std::mem::take(&mut *LATE.lock().unwrap_or_else(|e| e.into_inner()))
}

// ---- the order of writes and deletes of one key ------------------------------------------------

/// Every write and every delete of a key gets a number, taken here under one lock. A call that
/// was given up on keeps running on its helper thread and can land long after newer calls: it may
/// act only while its number is still the latest of the key, and the check and the act are one
/// step under the key's own lock, so a newer call can never be undone by an older one.
#[derive(Default)]
struct KeySeq {
    next: u64,
    latest: u64,
}

struct KeySlot {
    /// Monotonic sequence state for this key; assigned and updated under one lock so `latest`
    /// can never move backwards when two threads call `KeyOp::begin` concurrently.
    seq: Mutex<KeySeq>,
    /// Held while a helper thread checks the number and acts.
    act: Mutex<()>,
}

type KeyMap = HashMap<(String, SecretKey), Arc<KeySlot>>;
static KEYS: LazyLock<Mutex<KeyMap>> = LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Clone)]
struct KeyOp {
    slot: Arc<KeySlot>,
    n: u64,
    prev: u64,
}

impl KeyOp {
    fn begin(service: &str, key: &SecretKey) -> KeyOp {
        let slot = {
            let mut g = KEYS.lock().unwrap_or_else(|e| e.into_inner());
            g.entry((service.to_string(), key.clone()))
                .or_insert_with(|| {
                    Arc::new(KeySlot {
                        seq: Mutex::new(KeySeq::default()),
                        act: Mutex::new(()),
                    })
                })
                .clone()
        };
        let mut s = slot.seq.lock().unwrap_or_else(|e| e.into_inner());
        s.next += 1;
        let n = s.next;
        let prev = s.latest;
        s.latest = n;
        drop(s);
        KeyOp { slot, n, prev }
    }

    /// The call never reached the keychain (it was refused at once): give the number back, unless
    /// a newer call has taken one meanwhile.
    fn release(&self) {
        let mut s = self.slot.seq.lock().unwrap_or_else(|e| e.into_inner());
        if s.latest == self.n {
            s.latest = self.prev;
        }
    }

    /// Run `act` only if no newer call has begun for the key; `None` when one has.
    fn act_if_latest<T>(&self, act: impl FnOnce() -> T) -> Option<T> {
        let _g = self.slot.act.lock().unwrap_or_else(|e| e.into_inner());
        let latest = self
            .slot
            .seq
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .latest;
        if latest != self.n {
            return None;
        }
        Some(act())
    }
}

// ---- the guard --------------------------------------------------------------------------------

enum St<T> {
    Waiting,
    Done(Result<T>),
    Abandoned,
    Taken,
}

struct Slot<T> {
    /// Which operation this is (see [`LongState::abandoned`]).
    id: u64,
    st: Mutex<St<T>>,
    cv: Condvar,
}

enum Waited<T> {
    Done(Result<T>),
    TimedOut,
    Cancelled,
}

type Late<T> = Box<dyn FnOnce(Result<T>) + Send>;

/// Which real operation is in progress, and whether one was given up on and is still running.
#[derive(Debug, Default)]
struct LongState {
    /// A real operation is waiting on its helper thread (one at a time).
    busy: bool,
    /// The last real operation was cancelled or ran out of time and its helper thread has not
    /// returned yet: the keychain is waiting for the user's unlock dialog. At most one exists:
    /// while it does, every new real operation is refused at once.
    ///
    /// Holds the id of the given-up operation and when it was given up. The flag is cleared when
    /// the helper thread returns (only if the id still matches), or by [`Guard::is_abandoned`]
    /// once [`ABANDON_CEILING`] has passed: a keyring that died with its dialog open never lets
    /// the thread return, and without a ceiling every call would be refused until restart.
    abandoned: Option<(u64, Instant)>,
}

/// The longest a given-up operation counts as still waiting for the desktop's dialog. After it,
/// calls are attempted again even if the helper thread never returned. Safe because every write
/// carries a per-key sequence number (`KEYS`): a stale write that lands late is dropped when a
/// newer write to the same key exists, so it cannot undo what the newer calls did.
pub const ABANDON_CEILING: Duration = Duration::from_secs(600);

static OP_ID: AtomicU64 = AtomicU64::new(1);

struct BusyGuard(Arc<Mutex<LongState>>);

impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).busy = false;
    }
}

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
///   service. While it waits it is listed in [`waiting_for`]. Real operations run one at a time,
///   and **at most one given-up operation exists**: while it is still running (the unlock dialog
///   is open) every new real operation returns [`Error::KeychainStillWaiting`] at once, without a
///   thread and without showing a wait; when it ends, either way, operations work again. The
///   `keyring` crate serialises its D-Bus calls behind one process-wide lock (taken per call, not
///   per operation), and a call blocked on an unlock dialog holds it, so anything started meanwhile
///   would only queue behind the dialog and need a Cancel of its own.
#[derive(Debug)]
pub struct Guard {
    tripped: Arc<AtomicBool>,
    /// Goes up whenever the breaker closes (by a reset or by itself), so a cached handle that was
    /// refused while it was open can be thrown away.
    epoch: Arc<AtomicU64>,
    long: Arc<Mutex<LongState>>,
    alive_at: Mutex<Option<Instant>>,
    /// See [`ABANDON_CEILING`]; shorter in tests.
    ceiling: Duration,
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
            epoch: Arc::new(AtomicU64::new(0)),
            long: Arc::new(Mutex::new(LongState::default())),
            alive_at: Mutex::new(None),
            ceiling: ABANDON_CEILING,
        }
    }

    /// A guard whose given-up operations stop counting after `ceiling` (tests).
    pub fn with_abandon_ceiling(ceiling: Duration) -> Guard {
        Guard {
            ceiling,
            ..Guard::new()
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
        self.epoch.fetch_add(1, Ordering::SeqCst);
        self.forget_alive();
    }

    /// Changes whenever the breaker closes (see the field).
    pub fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::SeqCst)
    }

    /// Is a real operation that was given up on still running (1) or not (0)? It holds the
    /// keyring crate's process-wide call lock while it waits for the unlock dialog.
    pub fn stuck(&self) -> usize {
        usize::from(self.is_abandoned())
    }

    /// Is a given-up operation still (believed to be) waiting for the user? False again after the
    /// ceiling, whether or not its helper thread ever returned.
    pub fn is_abandoned(&self) -> bool {
        let mut st = self.long.lock().unwrap_or_else(|e| e.into_inner());
        match st.abandoned {
            Some((_, since)) if since.elapsed() >= self.ceiling => {
                st.abandoned = None;
                false
            }
            Some(_) => true,
            None => false,
        }
    }

    fn forget_alive(&self) {
        *self.alive_at.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    fn start<T: Send + 'static>(
        &self,
        f: impl FnOnce() -> Result<T> + Send + 'static,
        late: Option<Late<T>>,
        is_long: bool,
    ) -> Result<Arc<Slot<T>>> {
        let slot = Arc::new(Slot {
            id: OP_ID.fetch_add(1, Ordering::SeqCst),
            st: Mutex::new(St::Waiting),
            cv: Condvar::new(),
        });
        let s = slot.clone();
        let id = slot.id;
        let (tripped, epoch, long) = (self.tripped.clone(), self.epoch.clone(), self.long.clone());
        let spawned = std::thread::Builder::new()
            .name("nekoterm-keychain".into())
            .spawn(move || {
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
                    .unwrap_or_else(|_| Err(Error::Keychain("keychain call failed".into())));
                let mut g = s.st.lock().unwrap_or_else(|e| e.into_inner());
                if matches!(*g, St::Abandoned) {
                    drop(g);
                    // It answered after all: the service is alive.
                    if r.is_ok() && tripped.swap(false, Ordering::SeqCst) {
                        epoch.fetch_add(1, Ordering::SeqCst);
                    }
                    if let Some(l) = late {
                        // A panic in the late handler must not keep the flag set.
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| l(r)));
                    }
                    // Only now may a new real operation start: the take-back above (if any) is
                    // done, so it cannot meet a half-finished one.
                    if is_long {
                        let mut st = long.lock().unwrap_or_else(|e| e.into_inner());
                        // Not a newer given-up operation's flag, if the ceiling cleared ours.
                        if st.abandoned.is_some_and(|(i, _)| i == id) {
                            st.abandoned = None;
                        }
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

    fn wait<T>(
        &self,
        slot: &Slot<T>,
        timeout: Duration,
        cancel_gen: Option<u64>,
        is_long: bool,
    ) -> Waited<T> {
        let deadline = Instant::now() + timeout;
        let mut g = slot.st.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if matches!(*g, St::Done(_)) {
                if let St::Done(r) = std::mem::replace(&mut *g, St::Taken) {
                    return Waited::Done(r);
                }
            }
            let cancelled = cancel_gen.is_some_and(|c| CANCEL_GEN.load(Ordering::SeqCst) != c);
            let now = Instant::now();
            if cancelled || now >= deadline {
                *g = St::Abandoned;
                if is_long {
                    // Under the slot lock, so the helper thread cannot finish between the two.
                    self.long
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .abandoned = Some((slot.id, Instant::now()));
                }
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
        let slot = self.start(f, None, false)?;
        match self.wait(&slot, timeout, None, false) {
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
        // An earlier operation is still waiting for the unlock dialog: nothing new is started.
        if self.is_abandoned() {
            return Err(Error::KeychainStillWaiting);
        }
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

    /// `f` under `long`, cancellable, registered as a visible wait; never trips. One real
    /// operation runs at a time (a second caller waits its turn, visibly, and a Cancel ends it
    /// too); while a given-up one is still running this returns [`Error::KeychainStillWaiting`] at
    /// once, with no thread and no wait shown.
    pub fn run_long<T: Send + 'static>(
        &self,
        long: Duration,
        f: impl FnOnce() -> Result<T> + Send + 'static,
        late: Option<Late<T>>,
    ) -> Result<T> {
        if self.is_abandoned() {
            return Err(Error::KeychainStillWaiting);
        }
        let cancel_gen = CANCEL_GEN.load(Ordering::SeqCst);
        let _reg = WaitReg::new();
        let gate_deadline = Instant::now() + long;
        loop {
            {
                let mut st = self.long.lock().unwrap_or_else(|e| e.into_inner());
                if st
                    .abandoned
                    .is_some_and(|(_, t)| t.elapsed() < self.ceiling)
                {
                    // Queued behind the call that was just cancelled: this one was cancelled with
                    // it. Otherwise an earlier call is still waiting on the desktop's dialog.
                    return Err(if CANCEL_GEN.load(Ordering::SeqCst) != cancel_gen {
                        Error::KeychainCancelled
                    } else {
                        Error::KeychainStillWaiting
                    });
                }
                if !st.busy {
                    st.busy = true;
                    break;
                }
            }
            if CANCEL_GEN.load(Ordering::SeqCst) != cancel_gen || Instant::now() >= gate_deadline {
                return Err(Error::KeychainCancelled);
            }
            std::thread::sleep(POLL);
        }
        let _busy = BusyGuard(self.long.clone());
        let slot = self.start(f, late, true)?;
        match self.wait(&slot, long, Some(cancel_gen), true) {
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

/// Goes up whenever the breaker closes, by an explicit retry or by itself (a call that had been
/// given up on answered after all). A handle that was cached while it was open should be dropped.
pub fn breaker_epoch() -> u64 {
    BREAKER.epoch()
}

/// Is a given-up keychain operation still running, so that the keychain is waiting for its unlock
/// dialog and every new call is refused at once?
pub fn still_waiting_for_dialog() -> bool {
    BREAKER.is_abandoned()
}

#[derive(Debug, Default, Clone)]
pub struct Keychain {
    service: String,
}

/// What `map_err` says for "storage not accessible": the keyring crate's `NoStorageAccess`, which
/// is also what a dismissed unlock prompt becomes.
const NO_ACCESS: &str = "storage not accessible";

/// Map keyring errors without ever formatting variants that carry secret bytes
/// (`BadEncoding`, `BadDataFormat`).
fn map_err(e: keyring::Error) -> Error {
    use keyring::Error as K;
    match e {
        K::NoDefaultStore => {
            Error::KeychainUnavailable("no credential store on this platform".into())
        }
        K::NoStorageAccess(p) => Error::KeychainUnavailable(format!("{NO_ACCESS}: {p}")),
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

/// After the liveness call has shown the service is alive, "no storage access" is not "there is no
/// keychain": it is what the desktop's own unlock dialog being dismissed (or refused) looks like.
/// That is a cancelled wait, which decides nothing and persists nothing, not an unavailable
/// keychain (which `Auto` would answer by fixing the choice on the vault for good).
fn after_liveness<T>(alive_was_checked: bool, r: Result<T>) -> Result<T> {
    match r {
        Err(Error::KeychainUnavailable(m)) if alive_was_checked && m.starts_with(NO_ACCESS) => {
            Err(Error::KeychainCancelled)
        }
        r => r,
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
    /// [`UNLOCK_TIMEOUT`], cancellable) and then fails with [`Error::KeychainCancelled`] (also
    /// when the user dismisses the keyring's own dialog), which is neither "unavailable" nor
    /// "silent". Elsewhere the whole probe runs under the short deadline. Errors mean "use the
    /// vault instead" except those two and [`Error::KeychainNotRunning`].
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
        if guard.is_abandoned() {
            return Err(Error::KeychainStillWaiting);
        }
        ACTIVATION_PENDING.store(false, Ordering::SeqCst);
        NOT_RUNNING.store(false, Ordering::SeqCst);
        let has_live = live.is_some();
        let exercise = move || {
            struct Cleanup<'a> {
                service: &'a str,
                key: &'a SecretKey,
            }
            impl Drop for Cleanup<'_> {
                fn drop(&mut self) {
                    let _ = raw_delete(self.service, self.key);
                }
            }
            let service = "nekoterm-probe";
            // Deterministic key on macOS so an interrupted interactive prompt never orphans
            // unbounded random UUID entries in the user's Keychain.
            let key = if cfg!(target_os = "macos") {
                SecretKey::new("nekoterm-probe", "probe")
            } else {
                SecretKey::new(format!("probe-{}", new_id()), "probe")
            };
            let _cleanup = Cleanup { service, key: &key };
            let value = SecretString::new("probe-value");
            after_liveness(has_live, raw_set(service, &key, &value))?;
            let back = after_liveness(has_live, raw_get(service, &key));
            match back? {
                Some(v) if v == value => Ok(()),
                _ => Err(Error::KeychainUnavailable(
                    "probe entry did not read back".into(),
                )),
            }
        };
        let r = match live {
            Some(l) => {
                let alive = match guard.run(short, l) {
                    Err(Error::KeychainNotRunning) => Self::start_if_activatable(guard, short),
                    r => r,
                };
                match alive {
                    Ok(()) => guard.run_long(long, exercise, None),
                    Err(e) => Err(e),
                }
            }
            // On macOS, Keychain access can show an interactive OS authorization modal that a
            // human cannot answer within `PROBE_TIMEOUT` (3 s); use the cancellable long budget
            // without tripping the circuit breaker.
            None if cfg!(target_os = "macos") => guard.run_long(long, exercise, None),
            None => guard.run(short, exercise),
        };
        if matches!(r, Err(Error::KeychainNotRunning)) {
            NOT_RUNNING.store(true, Ordering::SeqCst);
        }
        r
    }

    /// Nobody owns the keyring's name. If the bus can start it on demand (a lazily started
    /// keyring), ask again allowing that, for at most the activation deadline: a reply means it
    /// is alive. No reply in time is [`Error::KeychainNotRunning`] with [`activation_pending`]
    /// set, and trips nothing (a slow start is not a wedged service). Not activatable is
    /// [`Error::KeychainNotRunning`] at once.
    fn start_if_activatable(guard: &Guard, short: Duration) -> Result<()> {
        if !guard.run(short, || Ok(crate::keychain_live::name_activatable()))? {
            return Err(Error::KeychainNotRunning);
        }
        let Some(starting) = crate::keychain_live::liveness_starting() else {
            return Err(Error::KeychainNotRunning);
        };
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(starting());
        });
        match rx.recv_timeout(Duration::from_millis(ACTIVATION_MS.load(Ordering::SeqCst))) {
            Ok(r) => r,
            Err(_) => {
                ACTIVATION_PENDING.store(true, Ordering::SeqCst);
                Err(Error::KeychainNotRunning)
            }
        }
    }

    /// The explicit "try again": close the circuit breaker and ask the service whether it is
    /// alive. On Linux that is the non-prompting liveness call on a **fresh** bus connection; if
    /// no keyring is running it is asked once more in the way that lets the bus start one (the
    /// user asked for this, so starting it is fine; it gets [`START_TIMEOUT`]).
    ///
    /// While a call that was given up on is still running (the keychain's unlock dialog is open)
    /// nothing is asked and nothing is tripped: the answer is [`Error::KeychainStillWaiting`]. The
    /// keychain is waiting for the user, which is not the same as being broken; the dialog
    /// finishing clears it by itself.
    pub fn retry_probe() -> Result<()> {
        if BREAKER.is_abandoned() {
            return Err(Error::KeychainStillWaiting);
        }
        BREAKER.reset();
        match crate::keychain_live::liveness() {
            Some(l) => match BREAKER.run(PROBE_TIMEOUT, l) {
                Err(Error::KeychainNotRunning) => match crate::keychain_live::liveness_starting() {
                    Some(s) => BREAKER.run(START_TIMEOUT, s),
                    None => Err(Error::KeychainNotRunning),
                },
                r => r,
            }
            .inspect(|_| {
                ACTIVATION_PENDING.store(false, Ordering::SeqCst);
                NOT_RUNNING.store(false, Ordering::SeqCst);
            })
            .inspect_err(|e| {
                if matches!(e, Error::KeychainNotRunning) {
                    NOT_RUNNING.store(true, Ordering::SeqCst);
                }
            }),
            None => Self::probe(),
        }
    }

    /// Given-up calls that have not returned yet: 0 or 1 (see [`Guard::stuck`]).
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
        let live = crate::keychain_live::liveness();
        let has_live = live.is_some();
        let op = KeyOp::begin(&service, &key);
        let started = Arc::new(AtomicBool::new(false));
        let run = {
            let (op, started, service, key) =
                (op.clone(), started.clone(), service.clone(), key.clone());
            move || {
                started.store(true, Ordering::SeqCst);
                op.act_if_latest(|| after_liveness(has_live, raw_set(&service, &key, &value)))
                    .unwrap_or_else(|| {
                        Err(Error::Keychain(
                            "a newer change of this entry took over".into(),
                        ))
                    })
            }
        };
        // A write that lands after its caller was told it failed would replace the previous good
        // value while no binding digest was written for it, and so make the old password
        // unusable without a word. Take it back (unless a newer call for the key has begun) and
        // say so.
        let late: Late<()> = {
            let (op, service, key) = (op.clone(), service.clone(), key.clone());
            Box::new(move |r| {
                if r.is_ok() {
                    if let Some(deleted) = op.act_if_latest(|| raw_delete(&service, &key)) {
                        push_late_notice(LateNotice {
                            key,
                            unverified: deleted.is_err(),
                        });
                    }
                }
            })
        };
        let r = BREAKER.run_op(live, run, Some(late));
        if !started.load(Ordering::SeqCst) {
            op.release();
        }
        r
    }

    fn get(&self, key: &SecretKey) -> Result<Option<SecretString>> {
        let (service, key) = (self.service_name(), key.clone());
        let live = crate::keychain_live::liveness();
        let has_live = live.is_some();
        BREAKER.run_op(
            live,
            move || after_liveness(has_live, raw_get(&service, &key)),
            None,
        )
    }

    fn delete(&self, key: &SecretKey) -> Result<bool> {
        let (service, key) = (self.service_name(), key.clone());
        let live = crate::keychain_live::liveness();
        let has_live = live.is_some();
        let op = KeyOp::begin(&service, &key);
        let started = Arc::new(AtomicBool::new(false));
        let run = {
            let (op, started) = (op.clone(), started.clone());
            move || {
                started.store(true, Ordering::SeqCst);
                // A delete that was given up on and lands after a newer write of the key does
                // nothing.
                op.act_if_latest(|| after_liveness(has_live, raw_delete(&service, &key)))
                    .unwrap_or(Ok(false))
            }
        };
        let r = BREAKER.run_op(live, run, None);
        if !started.load(Ordering::SeqCst) {
            op.release();
        }
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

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

    fn wait_until(f: impl Fn() -> bool) {
        let t = Instant::now();
        while !f() && t.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn while_a_given_up_call_is_running_new_calls_are_refused_at_once_without_a_thread() {
        let _l = WAIT_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let g = Guard::new();
        let r: Result<()> = g.run_long(
            Duration::from_millis(100),
            || {
                std::thread::sleep(Duration::from_millis(600));
                Ok(())
            },
            None,
        );
        assert!(matches!(r, Err(Error::KeychainCancelled)), "{r:?}");
        assert!(g.is_abandoned());
        let ran = Arc::new(AtomicBool::new(false));
        for _ in 0..3 {
            let r2 = ran.clone();
            let t = Instant::now();
            let live: fn() -> Result<()> = || Ok(());
            let r: Result<()> = g.run_op_with(
                Some(live),
                Duration::from_secs(1),
                Duration::from_secs(60),
                move || {
                    r2.store(true, Ordering::SeqCst);
                    Ok(())
                },
                None,
            );
            assert!(matches!(r, Err(Error::KeychainStillWaiting)), "{r:?}");
            assert!(t.elapsed() < Duration::from_millis(80), "{:?}", t.elapsed());
            assert!(waiting_for().is_none(), "no wait is shown");
        }
        assert!(!ran.load(Ordering::SeqCst), "no call was started");
        assert!(
            !g.is_tripped(),
            "a user's unlock dialog is not a broken keychain"
        );
        // When the given-up call ends, calls work again.
        wait_until(|| !g.is_abandoned());
        assert!(!g.is_abandoned());
        let r = g.run_long(Duration::from_secs(5), || Ok(4), None);
        assert_eq!(r.unwrap(), 4);
    }

    #[test]
    fn a_given_up_call_that_never_returns_stops_blocking_after_the_ceiling() {
        let _l = WAIT_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let g = Guard::with_abandon_ceiling(Duration::from_millis(300));
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let r: Result<()> = g.run_long(
            Duration::from_millis(50),
            move || {
                // The keyring died with its dialog open: this only ends at the very end.
                let _ = release_rx.recv_timeout(Duration::from_secs(30));
                Ok(())
            },
            None,
        );
        assert!(matches!(r, Err(Error::KeychainCancelled)), "{r:?}");
        assert!(g.is_abandoned());
        let r = g.run_long(Duration::from_secs(5), || Ok(1), None);
        assert!(matches!(r, Err(Error::KeychainStillWaiting)), "{r:?}");
        std::thread::sleep(Duration::from_millis(350));
        assert!(!g.is_abandoned(), "cleared by the ceiling");
        let r = g.run_long(Duration::from_secs(5), || Ok(2), None);
        assert_eq!(r.unwrap(), 2, "calls are attempted again");
        // The old helper finally returning must not clear a newer given-up call's flag.
        let r: Result<()> = g.run_long(
            Duration::from_millis(50),
            || {
                std::thread::sleep(Duration::from_millis(250));
                Ok(())
            },
            None,
        );
        assert!(matches!(r, Err(Error::KeychainCancelled)), "{r:?}");
        assert!(g.is_abandoned());
        let _ = release_tx.send(());
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            g.is_abandoned(),
            "the newer flag is not the old one's to clear"
        );
        wait_until(|| !g.is_abandoned());
    }

    #[test]
    fn a_panic_in_the_late_handler_still_clears_the_flag() {
        let _l = WAIT_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let g = Guard::new();
        let r: Result<()> = g.run_long(
            Duration::from_millis(50),
            || {
                std::thread::sleep(Duration::from_millis(200));
                Ok(())
            },
            Some(Box::new(|_| panic!("late handler failed"))),
        );
        assert!(matches!(r, Err(Error::KeychainCancelled)), "{r:?}");
        assert!(g.is_abandoned());
        wait_until(|| !g.is_abandoned());
        assert!(!g.is_abandoned());
    }

    #[test]
    fn real_operations_run_one_at_a_time() {
        let _l = WAIT_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let g = Arc::new(Guard::new());
        let running = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let (g, running, peak) = (g.clone(), running.clone(), peak.clone());
                std::thread::spawn(move || {
                    g.run_long(
                        Duration::from_secs(20),
                        move || {
                            let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                            peak.fetch_max(now, Ordering::SeqCst);
                            std::thread::sleep(Duration::from_millis(60));
                            running.fetch_sub(1, Ordering::SeqCst);
                            Ok(())
                        },
                        None,
                    )
                })
            })
            .collect();
        for t in threads {
            assert!(t.join().unwrap().is_ok());
        }
        assert_eq!(peak.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn one_cancel_ends_every_queued_call_with_one_given_up_call() {
        let _l = WAIT_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let g = Arc::new(Guard::new());
        let started = Arc::new(AtomicUsize::new(0));
        let threads: Vec<_> = (0..3)
            .map(|_| {
                let (g, started) = (g.clone(), started.clone());
                std::thread::spawn(move || {
                    g.run_long(
                        Duration::from_secs(30),
                        move || {
                            started.fetch_add(1, Ordering::SeqCst);
                            std::thread::sleep(Duration::from_millis(800));
                            Ok(())
                        },
                        None,
                    )
                })
            })
            .collect();
        wait_until(|| started.load(Ordering::SeqCst) == 1);
        std::thread::sleep(Duration::from_millis(100));
        cancel_waiting();
        for t in threads {
            assert!(matches!(t.join().unwrap(), Err(Error::KeychainCancelled)));
        }
        assert_eq!(started.load(Ordering::SeqCst), 1, "only one call ever ran");
        assert_eq!(g.stuck(), 1);
        wait_until(|| g.stuck() == 0);
        assert_eq!(g.stuck(), 0);
    }

    #[test]
    fn the_breaker_closing_by_itself_changes_the_epoch() {
        let g = Guard::new();
        let e0 = g.epoch();
        let _: Result<()> = g.run(Duration::from_millis(50), || {
            std::thread::sleep(Duration::from_millis(300));
            Ok(())
        });
        assert!(g.is_tripped());
        wait_until(|| !g.is_tripped());
        assert!(g.epoch() > e0, "a handle cached while it was open is stale");
        let e1 = g.epoch();
        g.trip();
        g.reset();
        assert!(g.epoch() > e1);
        // Resetting an untripped guard (such as `retry_probe` after `KeychainNotRunning`)
        // also bumps the epoch so cached fallback handles are invalidated.
        let e2 = g.epoch();
        assert!(!g.is_tripped());
        g.reset();
        assert!(g.epoch() > e2);
    }

    #[test]
    fn a_late_call_that_is_not_the_latest_of_its_key_does_nothing() {
        let key = SecretKey::new("seq-owner", "password");
        let a = KeyOp::begin("seq-test", &key);
        let b = KeyOp::begin("seq-test", &key);
        assert!(
            a.act_if_latest(|| ()).is_none(),
            "an older call does nothing"
        );
        assert!(b.act_if_latest(|| ()).is_some());
        // A call that never started gives its number back; a newer one is not disturbed.
        let c = KeyOp::begin("seq-test", &key);
        c.release();
        assert!(b.act_if_latest(|| ()).is_some(), "b is the latest again");
        let d = KeyOp::begin("seq-test", &key);
        b.release();
        assert!(
            d.act_if_latest(|| ()).is_some(),
            "a newer call is untouched"
        );
        // Check and act are one step: no newer call can begin and be undone in between.
        let slot = d.slot.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let d2 = d.clone();
        let t = std::thread::spawn(move || {
            d2.act_if_latest(|| {
                let _ = tx.send(());
                std::thread::sleep(Duration::from_millis(150));
                slot.seq.lock().unwrap().latest == d2.n
            })
        });
        rx.recv().unwrap();
        let e = KeyOp::begin("seq-test", &key); // taking a number never waits
        let t0 = Instant::now();
        assert!(e.act_if_latest(|| ()).is_some());
        assert!(
            t0.elapsed() >= Duration::from_millis(80),
            "the newer call's act waited for the older one's act to finish"
        );
        assert_eq!(t.join().unwrap(), Some(false));
    }

    #[test]
    fn a_dismissed_unlock_dialog_is_not_an_unavailable_keychain_once_the_service_is_alive() {
        let denied = Err::<(), _>(Error::KeychainUnavailable(format!(
            "{NO_ACCESS}: prompt dismissed"
        )));
        assert!(matches!(
            after_liveness(true, denied),
            Err(Error::KeychainCancelled)
        ));
        let denied = Err::<(), _>(Error::KeychainUnavailable(format!("{NO_ACCESS}: x")));
        assert!(matches!(
            after_liveness(false, denied),
            Err(Error::KeychainUnavailable(_))
        ));
        let other = Err::<(), _>(Error::KeychainUnavailable("no credential store".into()));
        assert!(matches!(
            after_liveness(true, other),
            Err(Error::KeychainUnavailable(_))
        ));
    }

    #[test]
    fn error_mapping_hides_secret_bytes() {
        let e = map_err(keyring::Error::BadEncoding(b"leaky-secret".to_vec()));
        assert!(!format!("{e} {e:?}").contains("leaky"));
    }

    #[test]
    fn key_op_begin_is_strictly_monotonic_under_concurrency() {
        let key = SecretKey::password("mono-test");
        let ops: Vec<KeyOp> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    let k = key.clone();
                    s.spawn(move || {
                        (0..100)
                            .map(|_| KeyOp::begin("mono-svc", &k))
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            handles
                .into_iter()
                .flat_map(|h| h.join().unwrap())
                .collect()
        });
        let max_n = ops.iter().map(|o| o.n).max().unwrap();
        let winners: Vec<u64> = ops.iter().filter_map(|o| o.act_if_latest(|| o.n)).collect();
        assert_eq!(
            winners,
            vec![max_n],
            "only the highest-numbered KeyOp must remain latest"
        );
    }

    #[test]
    fn activity_hook_fires_on_wait_lifecycle_cancel_and_late_notice() {
        let _l = WAIT_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let _ = take_late_notices();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits2 = hits.clone();
        let guard = add_activity_hook(Arc::new(move || {
            hits2.fetch_add(1, Ordering::SeqCst);
        }));

        assert!(!has_active_waits());
        let reg = WaitReg::new();
        assert!(has_active_waits());
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        drop(reg);
        assert!(!has_active_waits());
        assert_eq!(hits.load(Ordering::SeqCst), 2);

        cancel_waiting();
        assert_eq!(hits.load(Ordering::SeqCst), 3);

        push_late_notice(LateNotice {
            key: SecretKey::new("owner", "slot"),
            unverified: false,
        });
        assert_eq!(hits.load(Ordering::SeqCst), 4);
        assert_eq!(take_late_notices().len(), 1);

        drop(guard);
        let reg2 = WaitReg::new();
        drop(reg2);
        cancel_waiting();
        assert_eq!(
            hits.load(Ordering::SeqCst),
            4,
            "dropping hook guard unregisters the hook"
        );
    }
}
