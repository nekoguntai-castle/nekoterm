//! The transfer queue: ordering, concurrency limits per endpoint and overall, retry with
//! backoff, and one state machine per transfer.
//!
//! ```text
//!            enqueue
//!               v
//!   +------> Queued --(slot free)--> Running --> Completed          (terminal)
//!   |          |  ^                    |  | \--> Failed { error }    (terminal)
//!   |  pause   |  | resume             |  \----> Cancelled          (terminal)
//!   |          v  |       pause        |
//!   +-------- Paused <-----------------+      Running --(transient error, retries left)--> Queued
//! ```
//!
//! * Exactly one terminal state (`Completed`, `Failed`, `Cancelled`) is ever reached, and
//!   exactly one terminal [`QueueEvent::State`] is emitted for it. A `Failed` or `Cancelled`
//!   transfer is final; [`TransferQueue::requeue`] makes a new transfer that *continues* it
//!   (partial files are found again, files already finished are not copied again) and
//!   [`TransferQueue::transfer_again`] makes one that starts from nothing. `requeue` of a
//!   `Completed` transfer is "transfer again": there is nothing to continue.
//! * [`TransferQueue::cancel`] is prompt: a queued or paused transfer is `Cancelled` before the
//!   call returns; a running one is told to stop, gets [`CANCEL_GRACE`](super::CANCEL_GRACE) to
//!   wind down and is then dropped wherever it waits (a server that does not answer cannot hold
//!   the slot), ending `Cancelled`. **The terminal event does not mean the clean-up is done:**
//!   removing the partial files is a bounded background task that never reconnects. It is
//!   announced by [`QueueEvent::CleanedUp`] and awaited with [`TransferQueue::wait_cleaned`];
//!   until it ends the destination stays reserved, so a transfer enqueued (or requeued) for the
//!   same place is held back in `Queued` and cannot meet the files being removed.
//! * Pause stops the running job (the partial file is kept), frees its slot, and moves it to
//!   `Paused`; resume puts it back in line and it continues from the partial file. Pauses are
//!   not failures: only transient *errors* use up [`RetryPolicy::max_attempts`].
//! * A transient error (connection lost, timeout) re-queues the transfer after a growing
//!   delay; every retry first asks the endpoint's [`ClientProvider`] for a client, so a
//!   provider that reconnects gets a fresh session.
//! * Every transfer owns a [`TempFiles`] ledger that lives across its attempts: what it
//!   created (removed on cancel, exactly), what it finished (not copied again after a restart
//!   of a tree) and what it may continue.
//! * A panic in user code (a [`ClientProvider`], a [`ConflictResolver`]) or in the engine ends
//!   that transfer with [`SftpError::Internal`] and releases its slots; a task that is dropped
//!   without finishing is closed out by a guard.

use super::client::SftpClient;
use super::engine::{TransferHooks, TransferResult, run_transfer_with};
use super::error::SftpError;
use super::partial::{ResumeCheckpoint, TempFiles};
use super::path::RemotePath;
use super::progress::ProgressSnapshot;
use super::transfer::{
    Conflict, ConflictAction, ConflictDecision, ConflictPolicy, ConflictResolver, ControlToken,
    FileControl, FileEvent, FileOutcome, Place, Signal, TransferOptions, or_stop,
};
use crate::ssh::Untrusted;
use futures_util::future::{BoxFuture, FutureExt};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, oneshot, watch};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TransferId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EndpointId(pub u64);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Location {
    Local(PathBuf),
    Remote(EndpointId, RemotePath),
}

/// Supplies the SFTP session for an endpoint, every time a transfer (re)starts. Return the same
/// client while it lives and a new one (reconnecting) after it died.
pub trait ClientProvider: Send + Sync {
    fn client(&self) -> BoxFuture<'_, Result<SftpClient, SftpError>>;
}

/// A provider that always hands out one session and fails once it is closed.
pub struct FixedClient(pub SftpClient);

impl ClientProvider for FixedClient {
    fn client(&self) -> BoxFuture<'_, Result<SftpClient, SftpError>> {
        Box::pin(async move {
            match self.0.error() {
                Some(e) => Err(if e.is_transient() {
                    e
                } else {
                    SftpError::ConnectionLost(e.to_string())
                }),
                None => Ok(self.0.clone()),
            }
        })
    }
}

/// An attempt that got at least this many bytes further than any attempt before it gets the retry budget back
/// (1 MiB: more than a stall's worth of window, small enough that a slow link earns it quickly).
pub const PROGRESS_RESETS_RETRIES: u64 = 1024 * 1024;

#[derive(Debug, Clone)]
pub struct RetryPolicy {
    /// Attempts including the first (1 = never retry). Counts failures in a row without progress
    /// (see [`PROGRESS_RESETS_RETRIES`]), not pauses; a resume also starts the count again.
    pub max_attempts: u32,
    pub base_delay: Duration,
    pub max_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        RetryPolicy {
            max_attempts: 4,
            base_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(30),
        }
    }
}

/// Delay before attempt `attempt + 1` (`attempt` counts from 1): exponential, capped, with up to
/// +-10 % deterministic jitter derived from `salt` so a burst of failures does not retry in step.
pub fn backoff_delay(policy: &RetryPolicy, attempt: u32, salt: u64) -> Duration {
    let exp = attempt.saturating_sub(1).min(20);
    let raw = policy
        .base_delay
        .saturating_mul(1u32 << exp)
        .min(policy.max_delay);
    let j = (salt
        .wrapping_mul(2_654_435_761)
        .wrapping_add(u64::from(attempt) * 40_503)
        % 21) as i64
        - 10; // -10..=10
    let adj = raw.as_secs_f64() * (1.0 + j as f64 / 100.0);
    Duration::from_secs_f64(adj.max(0.0))
        .min(policy.max_delay.saturating_add(policy.max_delay / 10))
}

#[derive(Debug, Clone)]
pub struct QueueConfig {
    /// Transfers running at once, over all endpoints.
    pub max_total: usize,
    pub retry: RetryPolicy,
    /// How long a conflict question may stay open (see [`QueueEvent::Conflict`]) before the
    /// transfer stops and waits for an answer ([`TransferState::WaitingForAnswer`]; it is never
    /// skipped), so a consumer that never answers cannot hold a slot for ever. Time spent paused does not count. Default 5 minutes.
    pub conflict_timeout: Duration,
}

impl Default for QueueConfig {
    fn default() -> Self {
        QueueConfig {
            max_total: 4,
            retry: RetryPolicy::default(),
            conflict_timeout: Duration::from_secs(300),
        }
    }
}

#[derive(Clone)]
pub struct TransferSpec {
    pub source: Location,
    /// The full destination path of the item itself (for a directory: the directory that receives the contents).
    pub destination: Location,
    pub options: TransferOptions,
    /// Higher runs first; equal priorities run in the order enqueued.
    pub priority: i32,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TransferState {
    Queued,
    Running,
    Paused,
    /// Stopped (partial files kept) because a file already exists at the destination, the policy
    /// is "ask" and nobody could be asked. `name` is the destination the question is about.
    /// It starts again (and asks again) when a consumer attaches ([`TransferQueue::events`]) or
    /// when it is resumed. Never a skip, never a success.
    WaitingForAnswer {
        name: Untrusted,
    },
    Completed,
    Failed {
        error: SftpError,
    },
    Cancelled,
}

impl TransferState {
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            TransferState::Completed | TransferState::Failed { .. } | TransferState::Cancelled
        )
    }
}

/// The legal moves of the state machine. Terminal states have none.
pub fn transition_allowed(from: &TransferState, to: &TransferState) -> bool {
    use TransferState as S;
    matches!(
        (from, to),
        (
            S::Queued,
            S::Running | S::Paused | S::Cancelled | S::Failed { .. }
        ) | (
            S::Running,
            S::Paused
                | S::WaitingForAnswer { .. }
                | S::Completed
                | S::Failed { .. }
                | S::Cancelled
                | S::Queued
        ) | (S::Paused, S::Queued | S::Cancelled)
            | (
                S::WaitingForAnswer { .. },
                S::Queued | S::Paused | S::Cancelled
            )
    )
}

/// A question the queue asks its consumers when a destination exists and the transfer's policy
/// is [`ConflictPolicy::Ask`] without a [`ConflictResolver`] in its options. Answer it with
/// [`ConflictAnswer::answer`]; unanswered (every handle dropped) means "skip this file". The
/// transfer waits for the answer, and pause and cancel still work meanwhile.
#[derive(Clone)]
pub struct ConflictRequest {
    pub conflict: Conflict,
    /// Identifies this question in the [`QueueEvent::ConflictClosed`] that ends it.
    pub request_id: u64,
    answer: ConflictAnswer,
}

impl ConflictRequest {
    pub fn answer(&self, decision: ConflictDecision) {
        self.answer.answer(decision);
    }

    /// True while no consumer has answered this question yet.
    pub fn is_open(&self) -> bool {
        self.answer
            .tx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }
}

/// How a question ended (see [`QueueEvent::ConflictClosed`]): every consumer that showed a
/// dialog closes it on this event.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ConflictClosed {
    /// Somebody answered.
    Answered(ConflictDecision),
    /// The transfer was paused or cancelled (or every answer handle was dropped) with the
    /// question open. A resumed transfer asks again if it still needs to.
    Withdrawn,
    /// Nobody answered within [`QueueConfig::conflict_timeout`]: the transfer waits for an answer.
    TimedOut,
}

impl std::fmt::Debug for ConflictRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConflictRequest")
            .field("conflict", &self.conflict)
            .finish_non_exhaustive()
    }
}

impl PartialEq for ConflictRequest {
    fn eq(&self, o: &ConflictRequest) -> bool {
        Arc::ptr_eq(&self.answer.tx, &o.answer.tx)
    }
}

/// The handle that answers one [`ConflictRequest`] (first answer wins).
#[derive(Clone)]
pub struct ConflictAnswer {
    tx: Arc<Mutex<Option<oneshot::Sender<ConflictDecision>>>>,
}

impl ConflictAnswer {
    pub fn answer(&self, decision: ConflictDecision) {
        if let Some(tx) = self
            .tx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = tx.send(decision);
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum QueueEvent {
    /// A state change. Terminal states appear exactly once per transfer.
    State {
        id: TransferId,
        state: TransferState,
        attempt: u32,
    },
    /// Throttled progress; only the latest per transfer is kept if the consumer is slow. Never
    /// from an attempt older than the one that is running.
    Progress {
        id: TransferId,
        attempt: u32,
        progress: ProgressSnapshot,
    },
    /// A transient failure; the transfer is queued again after `delay`.
    Retrying {
        id: TransferId,
        attempt: u32,
        error: SftpError,
        delay: Duration,
    },
    /// A file of a transfer started, finished, was skipped or failed.
    File {
        id: TransferId,
        attempt: u32,
        event: FileEvent,
    },
    /// A question to answer (see [`ConflictRequest`]). Always followed by a
    /// [`QueueEvent::ConflictClosed`] with the same `request_id`.
    Conflict {
        id: TransferId,
        attempt: u32,
        request: ConflictRequest,
    },
    /// The question `request_id` is closed: close its dialog.
    ConflictClosed {
        id: TransferId,
        attempt: u32,
        request_id: u64,
        reason: ConflictClosed,
    },
    /// The clean-up that followed a cancel has ended (see [`TransferQueue::wait_cleaned`]).
    CleanedUp { id: TransferId },
    /// This consumer was too slow and `missed` file events were dropped (state changes never are).
    Lagged { missed: u64 },
}

/// File events kept per consumer before the oldest are dropped.
const MAX_FILE_EVENTS: usize = 10_000;

#[derive(Default)]
struct ConsumerState {
    events: VecDeque<QueueEvent>,
    files_queued: usize,
    missed: u64,
    progress: HashMap<TransferId, (u32, ProgressSnapshot)>,
}

#[derive(Default)]
struct Consumer {
    st: Mutex<ConsumerState>,
    notify: Notify,
}

impl Consumer {
    fn lock(&self) -> std::sync::MutexGuard<'_, ConsumerState> {
        self.st
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    fn push(&self, ev: &QueueEvent) {
        let mut st = self.lock();
        match ev {
            // A state change makes every snapshot buffered so far older than it: drop them, so a
            // Progress is never delivered after a State that came later than it.
            QueueEvent::State { id, .. } => {
                st.progress.remove(id);
            }
            QueueEvent::File { .. } => {
                if st.files_queued >= MAX_FILE_EVENTS
                    && let Some(i) = st
                        .events
                        .iter()
                        .position(|e| matches!(e, QueueEvent::File { .. }))
                {
                    st.events.remove(i);
                    st.files_queued -= 1;
                    st.missed += 1;
                }
                st.files_queued += 1;
            }
            _ => {}
        }
        st.events.push_back(ev.clone());
        drop(st);
        self.notify.notify_one();
    }
    fn progress(&self, id: TransferId, attempt: u32, p: &ProgressSnapshot) {
        let mut st = self.lock();
        let newer = st.progress.get(&id).is_none_or(|(a, _)| *a <= attempt);
        if newer {
            st.progress.insert(id, (attempt, p.clone()));
        }
        drop(st);
        self.notify.notify_one();
    }
    fn take(&self) -> Option<QueueEvent> {
        let mut st = self.lock();
        if st.missed > 0 {
            let missed = std::mem::take(&mut st.missed);
            return Some(QueueEvent::Lagged { missed });
        }
        if let Some(e) = st.events.pop_front() {
            if matches!(e, QueueEvent::File { .. }) {
                st.files_queued = st.files_queued.saturating_sub(1);
            }
            return Some(e);
        }
        let id = st.progress.keys().next().copied()?;
        st.progress
            .remove(&id)
            .map(|(attempt, progress)| QueueEvent::Progress {
                id,
                attempt,
                progress,
            })
    }
}

/// Fan-out to every live consumer.
#[derive(Default)]
struct Bus {
    consumers: Mutex<Vec<Weak<Consumer>>>,
    /// Counts subscriptions, bumped after the consumer is visible.
    epoch: AtomicU64,
}

impl Bus {
    fn subscribe(&self) -> Arc<Consumer> {
        let c = Arc::new(Consumer::default());
        let mut g = self
            .consumers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        g.retain(|w| w.strong_count() > 0);
        g.push(Arc::downgrade(&c));
        drop(g);
        self.epoch.fetch_add(1, Ordering::SeqCst);
        c
    }
    /// How many consumers have ever attached (read before looking for live ones).
    fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::SeqCst)
    }
    fn live(&self) -> Vec<Arc<Consumer>> {
        self.consumers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter_map(Weak::upgrade)
            .collect()
    }
    fn push(&self, ev: QueueEvent) {
        for c in self.live() {
            c.push(&ev);
        }
    }
    fn progress(&self, id: TransferId, attempt: u32, p: &ProgressSnapshot) {
        for c in self.live() {
            c.progress(id, attempt, p);
        }
    }
}

/// The receiving end of the queue's events. Every call of [`TransferQueue::events`] makes an
/// independent consumer that sees every event from then on. State changes are never dropped;
/// progress snapshots are coalesced per transfer and file events are bounded, so a slow
/// consumer cannot make this grow without limit.
pub struct QueueEvents {
    c: Arc<Consumer>,
}

impl QueueEvents {
    pub async fn recv(&self) -> QueueEvent {
        loop {
            let notified = self.c.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(e) = self.c.take() {
                return e;
            }
            notified.await;
        }
    }

    /// Non-blocking variant.
    pub fn try_recv(&self) -> Option<QueueEvent> {
        self.c.take()
    }
}

/// How the running attempt came to stop for want of an answer, in the order it happens: the
/// resolver notes that the question could not be answered (`Seen`, with the consumer epoch it
/// found nobody at, or `None` when it was asked and went unanswered), then the engine names the
/// file (`Named`). A user resume in between withdraws it (`Withdrawn`), which the engine's naming
/// respects, so the attempt ends queued, not waiting.
#[derive(Debug, Clone, PartialEq)]
enum WaitNote {
    None,
    Seen { epoch: Option<u64> },
    Named { name: Untrusted, epoch: Option<u64> },
    Withdrawn,
}

/// Did a consumer attach after a question found nobody to ask (`wait_epoch`, `now` from [`Bus::epoch`])?
fn consumer_attached_since(wait_epoch: Option<u64>, now: u64) -> bool {
    wait_epoch.is_some_and(|e| e != now)
}

/// What the user wants done with a transfer. One value per entry, so "paused and cancelled"
/// cannot be represented: `Cancel` is final and wins over `Pause`; nothing leaves it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Intent {
    Run,
    Pause,
    Cancel,
}

impl Intent {
    /// The signal the running attempt's control token must carry for this intent.
    fn signal(self) -> Signal {
        match self {
            Intent::Run => Signal::Run,
            Intent::Pause => Signal::Pause,
            Intent::Cancel => Signal::Cancel,
        }
    }
}

struct Entry {
    spec: Arc<TransferSpec>,
    state: TransferState,
    /// Times this transfer was started (shown in events).
    attempt: u32,
    /// Failures that were retried since the last sign of life: the only thing that uses up the
    /// retry budget. Reset to 0 when an attempt got at least [`PROGRESS_RESETS_RETRIES`] bytes
    /// further than any attempt before it (a link that keeps dropping but keeps moving data is
    /// not a lost cause; one that starts again from nothing and drops at the same places is) and
    /// when the user resumes a paused transfer.
    retries: u32,
    /// The largest `bytes_done` any attempt has reported.
    high_water: u64,
    /// `high_water` when the budget was last handed back, raised to the first report of every
    /// attempt (what a resumed attempt found already there is not progress it made).
    credited: u64,
    /// The running attempt has reported at least once.
    attempt_reported: bool,
    seq: u64,
    priority: i32,
    /// Control token of the running attempt. Driven from `intent` (see [`Entry::set_intent`]),
    /// never read back as a second source of truth.
    ctl: Option<ControlToken>,
    /// What the user asked for: the one copy of the pause/cancel request.
    intent: Intent,
    /// The running attempt's stop to wait for an answer, one value so its parts cannot disagree
    /// (see [`WaitNote`]); `finish` turns it into [`TransferState::WaitingForAnswer`].
    wait: WaitNote,
    not_before: Option<Instant>,
    result: Option<TransferResult>,
    last_progress: Option<ProgressSnapshot>,
    temps: TempFiles,
    /// Files of a tree the user skipped.
    files: FileControl,
    /// The destination, normalised once (see `norm_location`).
    norm_dst: Norm,
    /// A clean-up after a cancel is running: the destination is still reserved.
    cleaning: bool,
    /// `true` when no clean-up is running (the initial value).
    clean: watch::Sender<bool>,
    done: watch::Sender<Option<TransferState>>,
}

struct EndpointInfo {
    provider: Arc<dyn ClientProvider>,
    limit: usize,
    running: usize,
}

/// Weakly tracked open conflict in `Inner::active_conflicts` so holding the snapshot index never
/// keeps `ConflictAnswer::tx` alive after all consumers drop their handles.
struct ActiveConflict {
    id: TransferId,
    attempt: u32,
    request_id: u64,
    conflict: Conflict,
    tx: std::sync::Weak<Mutex<Option<oneshot::Sender<ConflictDecision>>>>,
}

#[derive(Default)]
struct Inner {
    entries: HashMap<TransferId, Entry>,
    endpoints: HashMap<EndpointId, EndpointInfo>,
    /// Open conflict questions keyed by `request_id` (ordered oldest-first) so a lagging consumer
    /// can resynchronise from authoritative queue state after `QueueEvent::Lagged`.
    active_conflicts: std::collections::BTreeMap<u64, ActiveConflict>,
    next_id: u64,
    next_endpoint: u64,
    running_total: usize,
    closed: bool,
}

struct Shared {
    next_request: AtomicU64,
    inner: Mutex<Inner>,
    bus: Bus,
    config: QueueConfig,
    rt: tokio::runtime::Handle,
}

/// Row of [`TransferQueue::transfers`].
#[derive(Debug, Clone)]
pub struct TransferInfo {
    pub id: TransferId,
    pub state: TransferState,
    pub attempt: u32,
    pub priority: i32,
    pub source: Untrusted,
    pub destination: Untrusted,
    pub progress: Option<ProgressSnapshot>,
}

/// The queue. Cheap to clone; clones share everything.
#[derive(Clone)]
pub struct TransferQueue {
    sh: Arc<Shared>,
}

fn lock(m: &Mutex<Inner>) -> std::sync::MutexGuard<'_, Inner> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn endpoints_of(spec: &TransferSpec) -> Vec<EndpointId> {
    let mut v = Vec::new();
    for l in [&spec.source, &spec.destination] {
        if let Location::Remote(e, _) = l
            && !v.contains(e)
        {
            v.push(*e);
        }
    }
    v
}

// ---- locations: do two of them name the same thing? --------------------------------------------

/// A location reduced to comparable components: lexically normalised (`//`, `.`, `..`), the
/// existing part of a local path resolved through links and identified by device and inode (a
/// bind mount or a second mount of one volume is the same directory under another path), case
/// folded where the file system is (asked of the file system, not assumed from the OS).
#[derive(Debug, PartialEq, Eq)]
enum Norm {
    Local(Vec<Comp>),
    Remote(EndpointId, Vec<Vec<u8>>),
}

/// One component of a local path: its name (folded where the file system folds) and, when it
/// exists, which directory entry it is.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Comp {
    id: Option<(u64, u64)>,
    name: String,
}

fn norm_location(l: &Location) -> Norm {
    match l {
        Location::Local(p) => Norm::Local(norm_local(p)),
        Location::Remote(ep, p) => {
            let mut out: Vec<Vec<u8>> = Vec::new();
            for c in p.as_bytes().split(|b| *b == b'/') {
                match c {
                    b"" | b"." => {}
                    b".." => {
                        out.pop();
                    }
                    c => out.push(c.to_vec()),
                }
            }
            Norm::Remote(*ep, out)
        }
    }
}

fn norm_local(p: &std::path::Path) -> Vec<Comp> {
    let base = super::localfs::resolve_existing(p);
    // The file system answers whether it folds case: the same entry is found under the name with
    // its case swapped (looked up at the deepest existing component with letters in it).
    let folds = cfg!(any(windows, target_os = "macos")) || fs_folds_case(&base);
    let mut so_far = std::path::PathBuf::new();
    let mut out = Vec::new();
    for c in base.components() {
        so_far.push(c.as_os_str());
        let id = std::fs::symlink_metadata(&so_far)
            .ok()
            .and_then(|m| super::localfs::id_of(&m));
        let raw = c.as_os_str().to_string_lossy().into_owned();
        out.push(Comp {
            id,
            name: if folds {
                raw.to_uppercase().to_lowercase()
            } else {
                raw
            },
        });
    }
    out
}

/// Does the file system under the deepest existing component of `base` treat a name and the same
/// name in the other case as one file?
fn fs_folds_case(base: &std::path::Path) -> bool {
    let mut cur = base.to_path_buf();
    loop {
        if let Some(name) = cur.file_name().map(|n| n.to_string_lossy().into_owned())
            && let Ok(m1) = std::fs::symlink_metadata(&cur)
        {
            let swapped: String = name
                .chars()
                .map(|c| {
                    if c.is_lowercase() {
                        c.to_uppercase().next().unwrap_or(c)
                    } else {
                        c.to_lowercase().next().unwrap_or(c)
                    }
                })
                .collect();
            if swapped != name {
                let other = cur.with_file_name(&swapped);
                return match std::fs::symlink_metadata(&other) {
                    Ok(m2) => {
                        matches!((super::localfs::id_of(&m1), super::localfs::id_of(&m2)), (Some(a), Some(b)) if a == b)
                    }
                    Err(_) => false,
                };
            }
        }
        if !cur.pop() {
            return false;
        }
    }
}

/// Is `outer` a prefix of `inner` (the same place, or `inner` is inside it)? By name, or by what
/// the components *are*: `outer`'s deepest existing directory is found among `inner`'s
/// components (another path to the same directory) and what is left of `outer` follows it.
fn comp_prefix(outer: &[Comp], inner: &[Comp]) -> bool {
    if outer.len() <= inner.len() && outer.iter().zip(inner).all(|(x, y)| x.name == y.name) {
        return true;
    }
    let Some(m) = outer.iter().rposition(|c| c.id.is_some()) else {
        return false;
    };
    let rest = &outer[m + 1..];
    inner.iter().enumerate().any(|(k, c)| {
        c.id == outer[m].id
            && inner[k + 1..].len() >= rest.len()
            && inner[k + 1..]
                .iter()
                .zip(rest)
                .all(|(x, y)| x.name == y.name)
    })
}

fn is_prefix<T: PartialEq>(a: &[T], b: &[T]) -> bool {
    a.len() <= b.len() && a.iter().zip(b).all(|(x, y)| x == y)
}

/// Two destinations clash when they are the same or one is inside the other.
fn overlaps(a: &Norm, b: &Norm) -> bool {
    match (a, b) {
        (Norm::Local(x), Norm::Local(y)) => comp_prefix(x, y) || comp_prefix(y, x),
        (Norm::Remote(e1, x), Norm::Remote(e2, y)) => {
            e1 == e2 && (is_prefix(x, y) || is_prefix(y, x))
        }
        _ => false,
    }
}

/// Source and destination of one transfer are the same place, or the destination is below the
/// source (a copy into itself).
fn copies_onto_itself(src: &Norm, dst: &Norm) -> bool {
    match (src, dst) {
        (Norm::Local(x), Norm::Local(y)) => comp_prefix(x, y),
        (Norm::Remote(e1, x), Norm::Remote(e2, y)) => e1 == e2 && is_prefix(x, y),
        _ => false,
    }
}

impl Inner {
    /// Move `id` to `to` if the state machine allows it; emit the event. Returns whether it moved.
    fn set_state(&mut self, bus: &Bus, id: TransferId, to: TransferState) -> bool {
        let Some(e) = self.entries.get_mut(&id) else {
            return false;
        };
        if !transition_allowed(&e.state, &to) {
            return false;
        }
        e.state = to.clone();
        let attempt = e.attempt;
        // The event first, then the waiters: whoever `wait` wakes may read their event stream at
        // once and must find the terminal event there.
        let done = to.is_terminal().then(|| (e.done.clone(), to.clone()));
        bus.push(QueueEvent::State {
            id,
            state: to,
            attempt,
        });
        if let Some((tx, st)) = done {
            tx.send_replace(Some(st));
        }
        true
    }
}

/// Answers conflicts by asking the queue's consumers.
struct EventResolver {
    q: TransferQueue,
    id: TransferId,
    attempt: u32,
}

/// Ends a question: whatever way the future that asked it ends (an answer, a time-out, or being
/// dropped because the transfer paused or was cancelled), consumers hear of it.
struct QuestionGuard<'a> {
    r: &'a EventResolver,
    request_id: u64,
    reason: ConflictClosed,
}

impl Drop for QuestionGuard<'_> {
    fn drop(&mut self) {
        lock(&self.r.q.sh.inner)
            .active_conflicts
            .remove(&self.request_id);
        self.r.q.sh.bus.push(QueueEvent::ConflictClosed {
            id: self.r.id,
            attempt: self.r.attempt,
            request_id: self.request_id,
            reason: self.reason,
        });
    }
}

impl ConflictResolver for EventResolver {
    fn resolve<'a>(&'a self, conflict: &'a Conflict) -> BoxFuture<'a, ConflictDecision> {
        Box::pin(async move {
            let wait = ConflictDecision {
                action: ConflictAction::Wait,
                apply_to_all: false,
            };
            let epoch = self.q.sh.bus.epoch();
            if self.q.sh.bus.live().is_empty() {
                self.q.note_unanswered(self.id, self.attempt, Some(epoch));
                // Nobody to ask: the transfer waits until somebody can answer; it is not skipped.
                return wait;
            }
            let (tx, rx) = oneshot::channel();
            let request_id = self.q.sh.next_request.fetch_add(1, Ordering::Relaxed);
            let tx_arc = Arc::new(Mutex::new(Some(tx)));
            let weak_tx = Arc::downgrade(&tx_arc);
            let request = ConflictRequest {
                conflict: conflict.clone(),
                request_id,
                answer: ConflictAnswer { tx: tx_arc },
            };
            lock(&self.q.sh.inner).active_conflicts.insert(
                request_id,
                ActiveConflict {
                    id: self.id,
                    attempt: self.attempt,
                    request_id,
                    conflict: conflict.clone(),
                    tx: weak_tx,
                },
            );
            let mut guard = QuestionGuard {
                r: self,
                request_id,
                reason: ConflictClosed::Withdrawn,
            };
            self.q.sh.bus.push(QueueEvent::Conflict {
                id: self.id,
                attempt: self.attempt,
                request,
            });
            match tokio::time::timeout(self.q.sh.config.conflict_timeout, rx).await {
                Ok(Ok(d)) => {
                    guard.reason = ConflictClosed::Answered(d);
                    d
                }
                // Every handle was dropped without an answer: nobody answered.
                Ok(Err(_)) => {
                    // (The pane may be closed and opened again before the attempt ends: the epoch
                    // tells `finish` somebody is there now.)
                    self.q.note_unanswered(self.id, self.attempt, Some(epoch));
                    wait
                }
                Err(_) => {
                    guard.reason = ConflictClosed::TimedOut;
                    self.q.note_unanswered(self.id, self.attempt, None);
                    wait
                }
            }
        })
    }
}

/// Closes out a transfer whose task ended without reaching `finish` (aborted at shutdown, or a
/// panic the catch missed): the entry must never stay `Running` with its slots held.
struct FinishGuard {
    q: TransferQueue,
    id: TransferId,
    attempt: u32,
    ctl: ControlToken,
    armed: bool,
}

impl Drop for FinishGuard {
    fn drop(&mut self) {
        if self.armed {
            self.q.finish(
                self.id,
                self.attempt,
                Err(SftpError::Internal(
                    "the transfer task ended unexpectedly".into(),
                )),
            );
        }
    }
}

fn panic_text(p: &(dyn std::any::Any + Send)) -> String {
    let t = p
        .downcast_ref::<&str>()
        .map(|s| (*s).to_string())
        .or_else(|| p.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".to_string());
    Untrusted::line(&t, 200).to_string()
}

fn stop_result(s: Signal) -> TransferResult {
    TransferResult::File(if s == Signal::Cancel {
        FileOutcome::Cancelled
    } else {
        FileOutcome::Paused
    })
}

impl TransferQueue {
    /// Create a queue. Jobs run on the current tokio runtime if there is one, else on the
    /// shared SSH runtime ([`crate::ssh::runtime`]).
    pub fn new(config: QueueConfig) -> Result<TransferQueue, SftpError> {
        let rt = match tokio::runtime::Handle::try_current() {
            Ok(h) => h,
            Err(_) => crate::ssh::runtime::handle().map_err(SftpError::Ssh)?,
        };
        Ok(TransferQueue {
            sh: Arc::new(Shared {
                next_request: AtomicU64::new(1),
                inner: Mutex::new(Inner::default()),
                bus: Bus::default(),
                config,
                rt,
            }),
        })
    }

    /// Register an SFTP endpoint with its own concurrency limit (default advice: 2).
    pub fn add_endpoint(
        &self,
        provider: Arc<dyn ClientProvider>,
        max_concurrent: usize,
    ) -> EndpointId {
        let mut g = lock(&self.sh.inner);
        g.next_endpoint += 1;
        let id = EndpointId(g.next_endpoint);
        g.endpoints.insert(
            id,
            EndpointInfo {
                provider,
                limit: max_concurrent.max(1),
                running: 0,
            },
        );
        id
    }

    /// Forget an endpoint. Refused while an unfinished transfer uses it.
    pub fn remove_endpoint(&self, ep: EndpointId) -> Result<(), SftpError> {
        let mut g = lock(&self.sh.inner);
        if g.entries
            .values()
            .any(|e| !e.state.is_terminal() && endpoints_of(&e.spec).contains(&ep))
        {
            return Err(SftpError::Limit(
                "endpoint is in use by an unfinished transfer",
            ));
        }
        g.endpoints
            .remove(&ep)
            .map(|_| ())
            .ok_or(SftpError::Limit("unknown endpoint"))
    }

    /// Change an endpoint's limit; takes effect for transfers that start from now on.
    pub fn set_endpoint_limit(&self, ep: EndpointId, max_concurrent: usize) {
        if let Some(e) = lock(&self.sh.inner).endpoints.get_mut(&ep) {
            e.limit = max_concurrent.max(1);
        }
        self.schedule();
    }

    /// A new, independent event stream (it sees events from now on). Any number may exist.
    pub fn events(&self) -> QueueEvents {
        let events = QueueEvents {
            c: self.sh.bus.subscribe(),
        };
        // Somebody can be asked now: what waited for an answer asks again.
        self.offer_waiting_questions();
        events
    }

    /// Start again every transfer that waits for an answer, so its question reaches the consumers
    /// that exist now. Called when a consumer attaches; a transfer with nobody to ask stops again.
    pub fn offer_waiting_questions(&self) {
        let mut any = false;
        {
            let mut g = lock(&self.sh.inner);
            let waiting: Vec<TransferId> = g
                .entries
                .iter()
                .filter(|(_, e)| {
                    matches!(e.state, TransferState::WaitingForAnswer { .. })
                        && e.intent != Intent::Cancel
                })
                .map(|(id, _)| *id)
                .collect();
            for id in waiting {
                if let Some(e) = g.entries.get_mut(&id) {
                    e.not_before = None;
                }
                any |= g.set_state(&self.sh.bus, id, TransferState::Queued);
            }
        }
        if any {
            self.schedule();
        }
    }

    /// Add a transfer. Fails when an endpoint is unknown, the queue was shut down, the
    /// destination is the source (or inside it), or another unfinished transfer writes to the
    /// same destination or one inside it (or contains it). Paths are compared after
    /// normalisation, not as strings.
    pub fn enqueue(&self, spec: TransferSpec) -> Result<TransferId, SftpError> {
        self.enqueue_with(spec, TempFiles::new(), FileControl::new())
    }

    fn enqueue_with(
        &self,
        spec: TransferSpec,
        temps: TempFiles,
        files: FileControl,
    ) -> Result<TransferId, SftpError> {
        let show = |l: &Location| match l {
            Location::Local(p) => Untrusted::line(&p.display().to_string(), 200),
            Location::Remote(_, p) => p.display(),
        };
        // Normalising touches the file system: do it before taking the lock.
        let (nsrc, ndst) = (
            norm_location(&spec.source),
            norm_location(&spec.destination),
        );
        if copies_onto_itself(&nsrc, &ndst) {
            return Err(SftpError::Conflict {
                path: show(&spec.destination),
            });
        }
        let mut g = lock(&self.sh.inner);
        if g.closed {
            return Err(SftpError::Limit("the queue was shut down"));
        }
        for e in endpoints_of(&spec) {
            if !g.endpoints.contains_key(&e) {
                return Err(SftpError::Limit("unknown endpoint"));
            }
        }
        // Destinations are compared in their normalised form, cached per entry (no file system
        // access under the lock, and none per existing entry).
        if g.entries
            .values()
            .any(|e| !e.state.is_terminal() && overlaps(&e.norm_dst, &ndst))
        {
            return Err(SftpError::Conflict {
                path: show(&spec.destination),
            });
        }
        g.next_id += 1;
        let id = TransferId(g.next_id);
        let (done, _) = watch::channel(None);
        g.entries.insert(
            id,
            Entry {
                priority: spec.priority,
                spec: Arc::new(spec),
                state: TransferState::Queued,
                attempt: 0,
                retries: 0,
                high_water: 0,
                credited: 0,
                attempt_reported: false,
                seq: id.0,
                ctl: None,
                intent: Intent::Run,
                wait: WaitNote::None,
                not_before: None,
                result: None,
                last_progress: None,
                temps,
                files,
                norm_dst: ndst,
                cleaning: false,
                clean: watch::channel(true).0,
                done,
            },
        );
        self.sh.bus.push(QueueEvent::State {
            id,
            state: TransferState::Queued,
            attempt: 0,
        });
        drop(g);
        self.schedule();
        Ok(id)
    }

    /// Pause. A running transfer stops (keeping its partial file) and frees its slot. Returns
    /// whether the request was accepted (it is not for finished transfers).
    pub fn pause(&self, id: TransferId) -> bool {
        let mut g = lock(&self.sh.inner);
        let Some(e) = g.entries.get_mut(&id) else {
            return false;
        };
        if e.intent == Intent::Cancel {
            return false;
        }
        match e.state {
            TransferState::Queued => {
                e.set_intent(Intent::Pause);
                g.set_state(&self.sh.bus, id, TransferState::Paused)
            }
            TransferState::Running => {
                e.set_intent(Intent::Pause);
                true
            }
            TransferState::WaitingForAnswer { .. } => {
                // The user parks it: it stays put (attaching a consumer does not ask again) until
                // they resume it.
                e.set_intent(Intent::Pause);
                g.set_state(&self.sh.bus, id, TransferState::Paused)
            }
            TransferState::Paused => true,
            _ => false,
        }
    }

    /// Pause everything that is not finished.
    pub fn pause_all(&self) {
        for id in self.unfinished() {
            self.pause(id);
        }
    }

    /// Resume everything that is paused.
    pub fn resume_all(&self) {
        for id in self.unfinished() {
            self.resume(id);
        }
    }

    /// Cancel everything that is not finished.
    pub fn cancel_all(&self) {
        for id in self.unfinished() {
            self.cancel(id);
        }
    }

    fn unfinished(&self) -> Vec<TransferId> {
        lock(&self.sh.inner)
            .entries
            .iter()
            .filter(|(_, e)| !e.state.is_terminal())
            .map(|(id, _)| *id)
            .collect()
    }

    /// Resume a paused transfer (or withdraw a pause that has not taken effect yet).
    pub fn resume(&self, id: TransferId) -> bool {
        let mut g = lock(&self.sh.inner);
        let Some(e) = g.entries.get_mut(&id) else {
            return false;
        };
        if e.intent == Intent::Cancel {
            return false;
        }
        // A user who resumes starts over with the whole budget and no waiting: the back-off was
        // for the link as it was, not for what the user decides now. (Finished transfers are not
        // touched.)
        match e.state {
            TransferState::Paused | TransferState::WaitingForAnswer { .. } => {
                e.set_intent(Intent::Run);
                e.retries = 0;
                e.not_before = None;
                let ok = g.set_state(&self.sh.bus, id, TransferState::Queued);
                drop(g);
                self.schedule();
                ok
            }
            TransferState::Running => {
                if e.intent == Intent::Pause {
                    e.retries = 0;
                }
                // Resumed while the attempt is stopping to wait for an answer: carry on and ask
                // again (finish queues it) instead of parking it.
                if matches!(e.wait, WaitNote::Seen { .. } | WaitNote::Named { .. }) {
                    e.wait = WaitNote::Withdrawn;
                }
                e.set_intent(Intent::Run);
                true
            }
            TransferState::Queued => {
                e.set_intent(Intent::Run);
                true
            }
            _ => false,
        }
    }

    /// The running `attempt` of `id` cancelled its own transfer (the user answered a conflict with
    /// "cancel"): that is a cancel request like any other, so the entry ends `Cancelled` even if
    /// the attempt then fails with a transient error.
    fn attempt_cancelled(&self, id: TransferId, attempt: u32) {
        let mut g = lock(&self.sh.inner);
        if let Some(e) = g.entries.get_mut(&id)
            && e.attempt == attempt
            && e.state == TransferState::Running
        {
            e.set_intent(Intent::Cancel);
        }
    }

    /// The question of the running `attempt` cannot be answered now: it found no consumer at
    /// `epoch`, or every answer handle was dropped (`Some`), or it timed out (`None`).
    fn note_unanswered(&self, id: TransferId, attempt: u32, epoch: Option<u64>) {
        let mut g = lock(&self.sh.inner);
        if let Some(e) = g.entries.get_mut(&id)
            && e.attempt == attempt
            && e.state == TransferState::Running
            && e.wait != WaitNote::Withdrawn
        {
            e.wait = WaitNote::Seen { epoch };
        }
    }

    /// The running `attempt` of `id` stopped itself: a file exists, the policy is "ask" and nobody
    /// could answer. `finish` records it as [`TransferState::WaitingForAnswer`].
    fn attempt_waiting(&self, id: TransferId, attempt: u32, name: Untrusted) {
        let mut g = lock(&self.sh.inner);
        if let Some(e) = g.entries.get_mut(&id)
            && e.attempt == attempt
            && e.state == TransferState::Running
        {
            e.wait = match std::mem::replace(&mut e.wait, WaitNote::None) {
                WaitNote::Withdrawn => WaitNote::Withdrawn,
                WaitNote::Seen { epoch } | WaitNote::Named { epoch, .. } => {
                    WaitNote::Named { name, epoch }
                }
                WaitNote::None => WaitNote::Named { name, epoch: None },
            };
        }
    }

    /// Cancel. Takes effect at once: a queued or paused transfer is `Cancelled` when this
    /// returns (its partial files are removed by a bounded background task that never
    /// reconnects); a running one is told to stop and ends `Cancelled` as soon as it has.
    /// Returns whether the request was accepted. Nothing here waits, so dropping the caller
    /// cannot strand the transfer.
    pub fn cancel(&self, id: TransferId) -> bool {
        let cleanup;
        {
            let mut g = lock(&self.sh.inner);
            let Some(e) = g.entries.get_mut(&id) else {
                return false;
            };
            if e.state.is_terminal() {
                return false;
            }
            e.set_intent(Intent::Cancel);
            if e.state == TransferState::Running {
                return true;
            }
            // Reserve the destination *before* the state turns terminal, so no enqueue can
            // slip in between.
            cleanup = begin_cleanup(&mut g, id);
            g.set_state(&self.sh.bus, id, TransferState::Cancelled);
        }
        if let Some(t) = cleanup {
            self.spawn_cleanup(id, t);
        }
        self.schedule();
        true
    }

    /// Remove partial files left by a `Failed` transfer directly from its `TempFiles` ledger,
    /// without requeuing or running the transfer again. Refuses with [`SftpError::Conflict`] if
    /// another active or cleaning transfer overlaps its destination.
    pub fn clean_failed(&self, id: TransferId) -> Result<(), SftpError> {
        let show = |l: &Location| match l {
            Location::Local(p) => Untrusted::line(&p.display().to_string(), 200),
            Location::Remote(_, p) => p.display(),
        };
        let cleanup = {
            let mut g = lock(&self.sh.inner);
            let e = g
                .entries
                .get(&id)
                .ok_or(SftpError::Limit("unknown transfer"))?;
            if !matches!(e.state, TransferState::Failed { .. }) {
                return Err(SftpError::Limit("transfer is not failed"));
            }
            if e.cleaning {
                return Ok(());
            }
            let ndst = norm_dst_of(e);
            let dst_display = show(&e.spec.destination);
            if g.entries.iter().any(|(other_id, other)| {
                *other_id != id
                    && (!other.state.is_terminal() || other.cleaning)
                    && overlaps(&other.norm_dst, &ndst)
            }) {
                return Err(SftpError::Conflict { path: dst_display });
            }
            begin_cleanup(&mut g, id)
        };
        if let Some(t) = cleanup {
            self.spawn_cleanup(id, t);
        }
        Ok(())
    }

    /// The clean-up task of a cancelled transfer: removes its partial files (bounded, never
    /// reconnecting), then releases the destination and says so.
    fn spawn_cleanup(&self, id: TransferId, temps: TempFiles) {
        let q = self.clone();
        let providers: Vec<Arc<dyn ClientProvider>> = {
            let g = lock(&self.sh.inner);
            match g.entries.get(&id) {
                Some(e) => endpoints_of(&e.spec)
                    .iter()
                    .filter_map(|ep| g.endpoints.get(ep).map(|i| i.provider.clone()))
                    .collect(),
                None => Vec::new(),
            }
        };
        self.sh.rt.spawn(async move {
            // Partial files on a server whose session died with the transfer are removed through a
            // fresh one when the provider can make one in a moment (this runs detached: nothing
            // waits for it, and the whole clean-up is bounded). A pass that could not reach a file
            // (the new session died too) is tried again with another, a few times.
            let deadline = Instant::now() + Duration::from_secs(10);
            for round in 0..4 {
                let last = round == 3 || Instant::now() + Duration::from_millis(500) >= deadline;
                let mut live = Vec::new();
                if temps.needs_session() {
                    for p in &providers {
                        if let Ok(Ok(c)) =
                            tokio::time::timeout(Duration::from_secs(4), p.client()).await
                        {
                            live.push(c);
                        }
                    }
                }
                let left = deadline
                    .saturating_duration_since(Instant::now())
                    .max(Duration::from_millis(200));
                let r = temps.clean_pass(left, &live, last).await;
                if last || (r.unreachable == 0 && r.failed == 0 && !r.timed_out) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            q.end_cleanup(id);
        });
    }

    fn end_cleanup(&self, id: TransferId) {
        {
            let mut g = lock(&self.sh.inner);
            if let Some(e) = g.entries.get_mut(&id) {
                e.cleaning = false;
                e.clean.send_replace(true);
            }
        }
        self.sh.bus.push(QueueEvent::CleanedUp { id });
        self.schedule();
    }

    /// Wait until the clean-up that follows a cancel has ended (at once when there is none, or
    /// for an unknown id). The terminal state of a cancelled transfer comes *before* this.
    pub async fn wait_cleaned(&self, id: TransferId) {
        let rx = lock(&self.sh.inner)
            .entries
            .get(&id)
            .map(|e| e.clean.subscribe());
        if let Some(mut rx) = rx {
            let _ = rx.wait_for(|c| *c).await;
        }
    }

    /// Stop accepting transfers, cancel everything and wait (up to `timeout`) until every
    /// transfer is finished. Returns whether all of them are.
    pub async fn shutdown(&self, timeout: Duration) -> bool {
        lock(&self.sh.inner).closed = true;
        self.cancel_all();
        let ids: Vec<TransferId> = lock(&self.sh.inner).entries.keys().copied().collect();
        let all = async {
            for id in ids {
                let _ = self.wait(id).await;
                self.wait_cleaned(id).await;
            }
        };
        tokio::time::timeout(timeout, all).await.is_ok()
    }

    pub fn set_priority(&self, id: TransferId, priority: i32) {
        if let Some(e) = lock(&self.sh.inner).entries.get_mut(&id) {
            e.priority = priority;
        }
        self.schedule();
    }

    pub fn state(&self, id: TransferId) -> Option<TransferState> {
        lock(&self.sh.inner)
            .entries
            .get(&id)
            .map(|e| e.state.clone())
    }

    /// What a finished transfer did (also set for a `Failed` tree, with its report).
    pub fn result(&self, id: TransferId) -> Option<TransferResult> {
        lock(&self.sh.inner)
            .entries
            .get(&id)
            .and_then(|e| e.result.clone())
    }

    /// Active partial-file checkpoint for `id` (partial filename, contiguous acknowledged bytes,
    /// and optional local file identity), for persisting cross-restart resume state. Returns `None`
    /// once the transfer has published or cleaned up its partial file.
    pub fn checkpoint(&self, id: TransferId) -> Option<ResumeCheckpoint> {
        let temps = lock(&self.sh.inner).entries.get(&id)?.temps.clone();
        temps.checkpoint()
    }

    /// Wait for the terminal state. `None` for an unknown id.
    pub async fn wait(&self, id: TransferId) -> Option<TransferState> {
        let mut rx = {
            let g = lock(&self.sh.inner);
            g.entries.get(&id)?.done.subscribe()
        };
        loop {
            if let Some(s) = rx.borrow_and_update().clone() {
                return Some(s);
            }
            if rx.changed().await.is_err() {
                return rx.borrow().clone();
            }
        }
    }

    /// Whether a cancelled transfer still has partial-file clean-up running.
    pub fn is_cleaning(&self, id: TransferId) -> bool {
        lock(&self.sh.inner)
            .entries
            .get(&id)
            .is_some_and(|e| e.cleaning)
    }

    /// Whether a conflict question with `request_id` is still open and unanswered.
    pub fn is_conflict_open(&self, request_id: u64) -> bool {
        lock(&self.sh.inner)
            .active_conflicts
            .get(&request_id)
            .and_then(|c| c.tx.upgrade())
            .is_some_and(|tx| {
                tx.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .is_some()
            })
    }

    /// Snapshot of all currently open conflict questions, ordered by request id (oldest first).
    /// Used to resynchronise consumers after [`QueueEvent::Lagged`].
    pub fn pending_conflicts(&self) -> Vec<(TransferId, u32, ConflictRequest)> {
        lock(&self.sh.inner)
            .active_conflicts
            .values()
            .filter_map(|c| {
                let tx = c.tx.upgrade()?;
                let req = ConflictRequest {
                    conflict: c.conflict.clone(),
                    request_id: c.request_id,
                    answer: ConflictAnswer { tx },
                };
                req.is_open().then_some((c.id, c.attempt, req))
            })
            .collect()
    }

    /// All transfers, in the order they were enqueued.
    pub fn transfers(&self) -> Vec<TransferInfo> {
        let g = lock(&self.sh.inner);
        let show = |l: &Location| match l {
            Location::Local(p) => Untrusted::line(&p.display().to_string(), 200),
            Location::Remote(_, p) => p.display(),
        };
        let mut v: Vec<(u64, TransferInfo)> = g
            .entries
            .iter()
            .map(|(id, e)| {
                (
                    e.seq,
                    TransferInfo {
                        id: *id,
                        state: e.state.clone(),
                        attempt: e.attempt,
                        priority: e.priority,
                        source: show(&e.spec.source),
                        destination: show(&e.spec.destination),
                        progress: e.last_progress.clone(),
                    },
                )
            })
            .collect();
        v.sort_by_key(|(s, _)| *s);
        v.into_iter().map(|(_, i)| i).collect()
    }

    /// Enqueue a new transfer that **continues** a finished one: it inherits the old one's
    /// ledger, so partial files are continued (they are found again by name), files already
    /// finished are not copied again (as long as they are still in place as they were left),
    /// and the files the user skipped stay skipped. Meant for `Failed` and `Cancelled`
    /// transfers; a `Completed` one has nothing to continue, so this is then
    /// [`transfer_again`](TransferQueue::transfer_again). The old entry stays as it was. If the
    /// old one was cancelled and its clean-up is still running, the new one waits for it.
    pub fn requeue(&self, id: TransferId) -> Result<TransferId, SftpError> {
        let (spec, temps, files, completed) = self.finished_parts(id)?;
        if completed {
            self.enqueue_with(spec, TempFiles::new(), FileControl::new())
        } else {
            self.enqueue_with(spec, temps, files)
        }
    }

    /// Enqueue a new transfer of the same thing from nothing: a fresh ledger, so every file goes
    /// through the conflict policy again. Any finished transfer qualifies.
    pub fn transfer_again(&self, id: TransferId) -> Result<TransferId, SftpError> {
        let (spec, ..) = self.finished_parts(id)?;
        self.enqueue_with(spec, TempFiles::new(), FileControl::new())
    }

    fn finished_parts(
        &self,
        id: TransferId,
    ) -> Result<(TransferSpec, TempFiles, FileControl, bool), SftpError> {
        let g = lock(&self.sh.inner);
        let e = g
            .entries
            .get(&id)
            .ok_or(SftpError::Limit("unknown transfer"))?;
        if !e.state.is_terminal() {
            return Err(SftpError::Limit("transfer is not finished"));
        }
        Ok((
            (*e.spec).clone(),
            e.temps.fork_ledger(!e.cleaning),
            e.files.fork_skipped(),
            e.state == TransferState::Completed,
        ))
    }

    /// Skip one file of a tree transfer: now if it is running (its partial file is removed), or
    /// when its turn comes, in this and in every later attempt. `path` is the path relative to
    /// the transfer root exactly as [`FileEvent`] shows it. Returns whether the transfer is
    /// still unfinished (so the request can matter).
    pub fn skip_file(&self, id: TransferId, path: &str) -> bool {
        let g = lock(&self.sh.inner);
        match g.entries.get(&id) {
            Some(e) if !e.state.is_terminal() => {
                e.files.skip(path);
                true
            }
            _ => false,
        }
    }

    /// Forget a finished transfer (not while its clean-up still runs).
    pub fn forget(&self, id: TransferId) -> bool {
        let mut g = lock(&self.sh.inner);
        if g.entries
            .get(&id)
            .is_some_and(|e| e.state.is_terminal() && !e.cleaning)
        {
            g.entries.remove(&id);
            true
        } else {
            false
        }
    }

    // ---- scheduling ----------------------------------------------------------------------

    fn schedule(&self) {
        let mut start: Vec<FinishGuard> = Vec::new();
        let mut wake_in: Option<Duration> = None;
        {
            let mut g = lock(&self.sh.inner);
            let now = Instant::now();
            // Destinations whose clean-up (after a cancel) has not ended: nothing may start on them.
            let held: Vec<Norm> = g
                .entries
                .values()
                .filter(|e| e.cleaning)
                .map(norm_dst_of)
                .collect();
            let mut cands: Vec<(i32, u64, TransferId)> = g
                .entries
                .iter()
                .filter(|(_, e)| e.state == TransferState::Queued && e.intent != Intent::Cancel)
                .map(|(id, e)| (e.priority, e.seq, *id))
                .collect();
            cands.sort_by_key(|(p, s, _)| (std::cmp::Reverse(*p), *s));
            for (_, _, id) in cands {
                if g.running_total >= self.sh.config.max_total.max(1) {
                    break;
                }
                let Some(e) = g.entries.get(&id) else {
                    continue;
                };
                if let Some(t) = e.not_before
                    && t > now
                {
                    let d = t - now;
                    wake_in = Some(wake_in.map_or(d, |w| w.min(d)));
                    continue;
                }
                if held.iter().any(|h| overlaps(h, &e.norm_dst)) {
                    continue;
                }
                let eps = endpoints_of(&e.spec);
                if eps
                    .iter()
                    .any(|ep| g.endpoints.get(ep).is_none_or(|i| i.running >= i.limit))
                {
                    continue;
                }
                for ep in &eps {
                    if let Some(i) = g.endpoints.get_mut(ep) {
                        i.running += 1;
                    }
                }
                g.running_total += 1;
                let hook_q = self.clone();
                let attempt_no = g.entries.get(&id).map_or(0, |e| e.attempt + 1);
                let wait_q = self.clone();
                let ctl = ControlToken::new()
                    .on_self_cancel(Arc::new(move || {
                        hook_q.attempt_cancelled(id, attempt_no);
                    }))
                    .on_self_wait(Arc::new(move |name| {
                        wait_q.attempt_waiting(id, attempt_no, name);
                    }));
                let mut attempt = 0;
                if let Some(e) = g.entries.get_mut(&id) {
                    e.attempt += 1;
                    attempt = e.attempt;
                    e.ctl = Some(ctl.clone());
                    e.set_intent(e.intent);
                    e.not_before = None;
                    e.attempt_reported = false;
                }
                g.set_state(&self.sh.bus, id, TransferState::Running);
                // The guard exists before the task does: if the runtime has shut down and the
                // task is dropped unrun, the guard closes the entry out (it must not stay
                // `Running` with its slots held).
                start.push(FinishGuard {
                    q: self.clone(),
                    id,
                    attempt,
                    ctl,
                    armed: true,
                });
            }
        }
        for guard in start {
            let q = self.clone();
            let id = guard.id;
            self.sh
                .rt
                .spawn(async move { q.run_entry(id, guard).await });
        }
        if let Some(d) = wake_in {
            let q = self.clone();
            self.sh.rt.spawn(async move {
                tokio::time::sleep(d + Duration::from_millis(5)).await;
                q.schedule();
            });
        }
    }

    async fn resolve(&self, l: &Location) -> Result<Place, SftpError> {
        match l {
            Location::Local(p) => Ok(Place::Local(p.clone())),
            Location::Remote(ep, p) => {
                let provider = lock(&self.sh.inner)
                    .endpoints
                    .get(ep)
                    .map(|e| e.provider.clone());
                let provider = provider.ok_or(SftpError::Limit("unknown endpoint"))?;
                Ok(Place::Remote(provider.client().await?, p.clone()))
            }
        }
    }

    async fn run_entry(self, id: TransferId, mut guard: FinishGuard) {
        let (spec, ctl, attempt, temps, files) = {
            let g = lock(&self.sh.inner);
            let Some(e) = g.entries.get(&id) else { return };
            (
                e.spec.clone(),
                guard.ctl.clone(),
                guard.attempt,
                e.temps.clone(),
                e.files.clone(),
            )
        };
        let ctl = ctl.clone();
        let work = async {
            // Getting a client may take a reconnect: pause and cancel must still work then.
            let src = match or_stop(&ctl, self.resolve(&spec.source)).await {
                Ok(r) => r?,
                Err(s) => return Ok(stop_result(s)),
            };
            let dst = match or_stop(&ctl, self.resolve(&spec.destination)).await {
                Ok(r) => r?,
                Err(s) => return Ok(stop_result(s)),
            };
            let mut opts = spec.options.clone();
            if opts.conflict == ConflictPolicy::Ask && opts.resolver.is_none() {
                opts.resolver = Some(Arc::new(EventResolver {
                    q: self.clone(),
                    id,
                    attempt,
                }));
            }
            let me = self.clone();
            let me2 = self.clone();
            let hooks = TransferHooks {
                on_progress: Box::new(move |p| {
                    // Only the running attempt may report: a late snapshot of an older one is dropped.
                    let mut g = lock(&me.sh.inner);
                    if let Some(e) = g.entries.get_mut(&id)
                        && e.attempt == attempt
                        && e.state == TransferState::Running
                    {
                        e.note_progress(&p);
                        me.sh.bus.progress(id, attempt, &p);
                    }
                }),
                on_file: Some(Arc::new(move |event| {
                    let g = lock(&me2.sh.inner);
                    if g.entries
                        .get(&id)
                        .is_some_and(|e| e.attempt == attempt && e.state == TransferState::Running)
                    {
                        me2.sh.bus.push(QueueEvent::File { id, attempt, event });
                    }
                })),
                temps,
                files,
            };
            run_transfer_with(&src, &dst, opts, ctl.clone(), hooks).await
        };
        // Only works where panics unwind (the test profiles). The release build is `panic = "abort"`:
        // a panic there ends the process, and the crash-report hook in the app (`crash_report`)
        // is what records it. Kept so the tests can check the cleanup after a failed transfer.
        let outcome: Result<TransferResult, SftpError> =
            match std::panic::AssertUnwindSafe(work).catch_unwind().await {
                Ok(r) => r,
                Err(p) => Err(SftpError::Internal(format!("panic: {}", panic_text(&*p)))),
            };
        guard.armed = false;
        self.finish(id, attempt, outcome);
    }

    fn finish(&self, id: TransferId, attempt: u32, outcome: Result<TransferResult, SftpError>) {
        let mut cleanup: Option<TempFiles> = None;
        {
            let mut g = lock(&self.sh.inner);
            let spec = match g.entries.get(&id) {
                Some(e) if e.attempt == attempt && e.state == TransferState::Running => {
                    e.spec.clone()
                }
                // Already closed out (or never ours): nothing to release twice.
                _ => return,
            };
            // Free the slots first so the state and the counters never disagree.
            for ep in endpoints_of(&spec) {
                if let Some(i) = g.endpoints.get_mut(&ep) {
                    i.running = i.running.saturating_sub(1);
                }
            }
            g.running_total = g.running_total.saturating_sub(1);
            let (want_paused, cancel_requested, retries) = match g.entries.get(&id) {
                Some(e) => (
                    e.intent == Intent::Pause,
                    e.intent == Intent::Cancel,
                    e.retries,
                ),
                None => return,
            };
            let (awaiting, wait_epoch) = match g
                .entries
                .get_mut(&id)
                .map(|e| std::mem::replace(&mut e.wait, WaitNote::None))
            {
                Some(WaitNote::Named { name, epoch }) => (Some(name), epoch),
                _ => (None, None),
            };
            let mut retries = retries;
            if let Some(e) = g.entries.get_mut(&id) {
                e.ctl = None;
                if e.earned_budget() {
                    retries = 0;
                }
            }
            let bus = &self.sh.bus;
            let to = match outcome {
                Ok(r) if r.is_cancelled() => {
                    store(&mut g, id, r);
                    TransferState::Cancelled
                }
                Ok(r) if r.is_paused() => {
                    store(&mut g, id, r);
                    if cancel_requested {
                        TransferState::Cancelled
                    } else if want_paused {
                        TransferState::Paused
                    } else if let Some(name) = awaiting {
                        TransferState::WaitingForAnswer { name }
                    } else {
                        // Resumed while the stop was in flight: carry on from the partial files.
                        TransferState::Queued
                    }
                }
                Ok(TransferResult::Tree {
                    report,
                    stopped: None,
                }) if report.failures_total > 0 => {
                    let first = report
                        .failures
                        .first()
                        .map(|(_, e)| e.clone())
                        .unwrap_or(SftpError::Cancelled);
                    let failed = usize::try_from(report.failures_total).unwrap_or(usize::MAX);
                    store(
                        &mut g,
                        id,
                        TransferResult::Tree {
                            report,
                            stopped: None,
                        },
                    );
                    TransferState::Failed {
                        error: SftpError::Partial {
                            failed,
                            first: Box::new(first),
                        },
                    }
                }
                Ok(r) => {
                    store(&mut g, id, r);
                    TransferState::Completed
                }
                Err(e) => {
                    if cancel_requested {
                        TransferState::Cancelled
                    } else if e.is_transient()
                        && retries + 1 < self.sh.config.retry.max_attempts
                        && !want_paused
                    {
                        let d = backoff_delay(&self.sh.config.retry, retries + 1, id.0);
                        bus.push(QueueEvent::Retrying {
                            id,
                            attempt,
                            error: e,
                            delay: d,
                        });
                        if let Some(en) = g.entries.get_mut(&id) {
                            en.not_before = Some(Instant::now() + d);
                            en.retries = retries + 1;
                        }
                        TransferState::Queued
                    } else if want_paused && e.is_transient() {
                        TransferState::Paused
                    } else {
                        TransferState::Failed { error: e }
                    }
                }
            };
            if to == TransferState::Cancelled {
                // Reserve the destination before the terminal event can be seen.
                cleanup = begin_cleanup(&mut g, id);
            }
            let waits = matches!(to, TransferState::WaitingForAnswer { .. });
            if !g.set_state(bus, id, to) {
                // The machine refused (cannot happen from Running); never leave it Running.
                g.set_state(
                    bus,
                    id,
                    TransferState::Failed {
                        error: SftpError::Protocol("internal: illegal state change".into()),
                    },
                );
            }
            // Somebody attached between the check that found nobody and now: ask again at once
            // (`events` could not do it, the entry was still running).
            if waits && consumer_attached_since(wait_epoch, bus.epoch()) {
                g.set_state(bus, id, TransferState::Queued);
            }
        }
        if let Some(t) = cleanup {
            self.spawn_cleanup(id, t);
        }
        self.schedule();
    }
}

impl Entry {
    /// Record what the user wants and drive the running attempt's token from it. `Cancel` is
    /// final: a later `Pause` or `Run` is ignored (callers refuse those requests first).
    fn set_intent(&mut self, want: Intent) {
        if self.intent == Intent::Cancel {
            return;
        }
        self.intent = want;
        if let Some(c) = &self.ctl {
            match want.signal() {
                Signal::Run => c.resume(),
                Signal::Pause => c.pause(),
                Signal::Cancel => c.cancel(),
            }
        }
    }

    /// File a report of the running attempt.
    fn note_progress(&mut self, p: &ProgressSnapshot) {
        if !self.attempt_reported {
            // What a resumed attempt found already there is not progress it made.
            self.attempt_reported = true;
            self.credited = self.credited.max(p.bytes_done);
        }
        self.high_water = self.high_water.max(p.bytes_done);
        self.last_progress = Some(p.clone());
    }

    /// Did the attempt that just ended get [`PROGRESS_RESETS_RETRIES`] bytes further than any
    /// attempt before it? Counts once per such stretch.
    fn earned_budget(&mut self) -> bool {
        if self.high_water >= self.credited.saturating_add(PROGRESS_RESETS_RETRIES) {
            self.credited = self.high_water;
            true
        } else {
            false
        }
    }
}

fn norm_dst_of(e: &Entry) -> Norm {
    match &e.norm_dst {
        Norm::Local(v) => Norm::Local(v.clone()),
        Norm::Remote(ep, v) => Norm::Remote(*ep, v.clone()),
    }
}

/// Mark `id` as being cleaned up and hand back the ledger to clean, if there is anything in it.
/// Called under the lock, before the entry's terminal state is set.
fn begin_cleanup(g: &mut Inner, id: TransferId) -> Option<TempFiles> {
    let e = g.entries.get_mut(&id)?;
    // Nothing in the ledger, but local file work of the dropped run still going: it may create a file
    // the ledger knows (it is registered before it exists), so the clean-up still has to wait for it.
    if e.temps.live_count() == 0 && e.temps.inflight().count() == 0 {
        return None;
    }
    e.cleaning = true;
    e.clean.send_replace(false);
    Some(e.temps.clone())
}

fn store(g: &mut Inner, id: TransferId, r: TransferResult) {
    if let Some(e) = g.entries.get_mut(&id) {
        e.result = Some(r);
    }
}

#[cfg(test)]
mod tests {
    /// The overlap check compares what the components *are*: the deepest existing directory of one
    /// path found among the components of the other, whatever the names say (a bind mount, a second
    /// path to one volume); and names fold case only where the file system does.
    #[test]
    fn overlap_follows_identity_before_names() {
        use super::{Comp, comp_prefix};
        let c = |id: Option<(u64, u64)>, n: &str| Comp {
            id,
            name: n.to_string(),
        };
        // /srv/x (inode 7) and /mnt/x/sub: the same directory under two names.
        let srv_x = vec![
            c(Some((1, 1)), "/"),
            c(Some((1, 2)), "srv"),
            c(Some((1, 7)), "x"),
        ];
        let mnt_x_sub = vec![
            c(Some((1, 1)), "/"),
            c(Some((1, 3)), "mnt"),
            c(Some((1, 7)), "x"),
            c(None, "sub"),
        ];
        assert!(
            comp_prefix(&srv_x, &mnt_x_sub),
            "the directory is the same, so the path inside it is inside"
        );
        assert!(!comp_prefix(&mnt_x_sub, &srv_x));
        // Two directories that differ only in case, on a file system that tells them apart.
        let a = vec![c(Some((1, 1)), "/"), c(Some((1, 8)), "Out")];
        let b = vec![c(Some((1, 1)), "/"), c(Some((1, 9)), "out"), c(None, "f")];
        assert!(!comp_prefix(&a, &b) && !comp_prefix(&b, &a));
        // Plain names still work when nothing exists.
        let n1 = vec![c(None, "/"), c(None, "a")];
        let n2 = vec![c(None, "/"), c(None, "a"), c(None, "b")];
        assert!(comp_prefix(&n1, &n2) && !comp_prefix(&n2, &n1));
    }

    use super::*;
    use crate::ssh::sftp::partial::is_partial_name;

    /// Temporary files our transfers leave in `dir`.
    fn partials(dir: &std::path::Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| is_partial_name(e.file_name().to_string_lossy().as_bytes()))
            .map(|e| e.path())
            .collect()
    }

    fn all_states() -> Vec<TransferState> {
        vec![
            TransferState::Queued,
            TransferState::Running,
            TransferState::Paused,
            TransferState::WaitingForAnswer {
                name: Untrusted::line("x", 10),
            },
            TransferState::Completed,
            TransferState::Failed {
                error: SftpError::Cancelled,
            },
            TransferState::Cancelled,
        ]
    }

    #[test]
    fn terminal_states_have_no_exit() {
        for from in all_states().iter().filter(|s| s.is_terminal()) {
            for to in all_states() {
                assert!(!transition_allowed(from, &to), "{from:?} -> {to:?}");
            }
        }
    }

    #[test]
    fn legal_moves() {
        use TransferState as S;
        assert!(transition_allowed(&S::Queued, &S::Running));
        assert!(transition_allowed(&S::Running, &S::Completed));
        assert!(transition_allowed(&S::Running, &S::Queued)); // retry / resume
        assert!(transition_allowed(&S::Running, &S::Paused));
        assert!(transition_allowed(&S::Paused, &S::Queued));
        assert!(transition_allowed(&S::Paused, &S::Cancelled));
        let waiting = S::WaitingForAnswer {
            name: Untrusted::line("x", 10),
        };
        assert!(transition_allowed(&S::Running, &waiting));
        assert!(transition_allowed(&waiting, &S::Queued));
        assert!(transition_allowed(&waiting, &S::Cancelled));
        assert!(transition_allowed(&waiting, &S::Paused));
        assert!(!transition_allowed(&waiting, &S::Completed));
        assert!(!transition_allowed(&waiting, &S::Running));
        assert!(!transition_allowed(&S::Queued, &waiting));
        assert!(!transition_allowed(&S::Paused, &S::Running));
        assert!(!transition_allowed(&S::Paused, &S::Completed));
        assert!(!transition_allowed(&S::Queued, &S::Completed));
        assert!(!transition_allowed(&S::Running, &S::Running));
    }

    #[test]
    fn backoff_grows_and_is_capped() {
        let p = RetryPolicy {
            max_attempts: 10,
            base_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(30),
        };
        let d: Vec<f64> = (1..=8)
            .map(|a| backoff_delay(&p, a, 7).as_secs_f64())
            .collect();
        for w in d.windows(2).take(4) {
            assert!(w[1] > w[0] * 1.5, "{d:?}");
        }
        assert!(d[7] <= 33.0, "{d:?}");
        assert!(d[0] >= 0.9 && d[0] <= 1.1);
        // Huge attempt numbers do not overflow.
        assert!(backoff_delay(&p, u32::MAX, 1) <= Duration::from_secs(33));
        // Different transfers do not retry in lockstep.
        let a = backoff_delay(&p, 3, 1);
        let b = backoff_delay(&p, 3, 2);
        assert_ne!(a, b);
    }

    fn spec(src: &std::path::Path, dst: &std::path::Path) -> TransferSpec {
        TransferSpec {
            source: Location::Local(src.into()),
            destination: Location::Local(dst.into()),
            options: TransferOptions::default(),
            priority: 0,
        }
    }

    async fn drain_until_terminal(ev: &QueueEvents, id: TransferId) -> Vec<TransferState> {
        let mut seen = Vec::new();
        loop {
            let e = tokio::time::timeout(Duration::from_secs(20), ev.recv())
                .await
                .expect("event");
            if let QueueEvent::State { id: i, state, .. } = e
                && i == id
            {
                let t = state.is_terminal();
                seen.push(state);
                if t {
                    return seen;
                }
            }
        }
    }

    #[tokio::test]
    async fn local_copy_runs_and_emits_one_terminal_event() {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (d.path().join("a.bin"), d.path().join("b.bin"));
        std::fs::write(&a, vec![7u8; 3_000_000]).unwrap();
        let q = TransferQueue::new(QueueConfig::default()).unwrap();
        let ev = q.events();
        let id = q.enqueue(spec(&a, &b)).unwrap();
        let seen = drain_until_terminal(&ev, id).await;
        assert_eq!(
            seen,
            vec![
                TransferState::Queued,
                TransferState::Running,
                TransferState::Completed
            ]
        );
        assert_eq!(std::fs::read(&b).unwrap().len(), 3_000_000);
        assert!(partials(d.path()).is_empty());
        // No second terminal event, ever.
        tokio::time::sleep(Duration::from_millis(100)).await;
        while let Some(e) = ev.try_recv() {
            assert!(
                !matches!(e, QueueEvent::State { id: i, .. } if i == id),
                "{e:?}"
            );
        }
        assert_eq!(q.wait(id).await, Some(TransferState::Completed));
    }

    #[tokio::test]
    async fn missing_source_fails_once() {
        let d = tempfile::tempdir().unwrap();
        let q = TransferQueue::new(QueueConfig::default()).unwrap();
        let ev = q.events();
        let id = q
            .enqueue(spec(&d.path().join("nope"), &d.path().join("x")))
            .unwrap();
        let seen = drain_until_terminal(&ev, id).await;
        assert!(
            matches!(seen.last(), Some(TransferState::Failed { .. })),
            "{seen:?}"
        );
        assert_eq!(seen.iter().filter(|s| s.is_terminal()).count(), 1);
    }

    #[tokio::test]
    async fn cancel_running_removes_the_temp_file() {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (d.path().join("a.bin"), d.path().join("b.bin"));
        std::fs::write(&a, vec![1u8; 4_000_000]).unwrap();
        let q = TransferQueue::new(QueueConfig::default()).unwrap();
        let ev = q.events();
        let mut s = spec(&a, &b);
        s.options.rate_limit = Some(1_000_000); // about four seconds
        let id = q.enqueue(s).unwrap();
        // Wait until bytes are flowing.
        loop {
            if let QueueEvent::Progress { progress, .. } = ev.recv().await
                && progress.bytes_done > 0
            {
                break;
            }
        }
        assert!(!partials(d.path()).is_empty());
        assert!(q.cancel(id));
        let seen = drain_until_terminal(&ev, id).await;
        assert_eq!(seen.last(), Some(&TransferState::Cancelled));
        // The terminal event does not mean the clean-up is done: that is `CleanedUp`.
        q.wait_cleaned(id).await;
        assert!(partials(d.path()).is_empty());
        assert!(!b.exists());
    }

    #[tokio::test]
    async fn pause_keeps_partial_and_resume_finishes() {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (d.path().join("a.bin"), d.path().join("b.bin"));
        let data: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&a, &data).unwrap();
        let q = TransferQueue::new(QueueConfig::default()).unwrap();
        let ev = q.events();
        let mut s = spec(&a, &b);
        s.options.rate_limit = Some(1_500_000);
        let id = q.enqueue(s).unwrap();
        loop {
            if let QueueEvent::Progress { progress, .. } = ev.recv().await
                && progress.bytes_done > 0
            {
                break;
            }
        }
        assert!(q.pause(id));
        loop {
            if let QueueEvent::State {
                state: TransferState::Paused,
                ..
            } = ev.recv().await
            {
                break;
            }
        }
        let part = partials(d.path()).pop().expect("a partial file");
        assert!(part.exists());
        let size = std::fs::metadata(&part).unwrap().len();
        assert!(size > 0 && size < 3_000_000, "{size}");
        assert!(q.resume(id));
        // Speed up: nothing to change on a running spec; the rest takes a second or two.
        let seen = drain_until_terminal(&ev, id).await;
        assert_eq!(seen.last(), Some(&TransferState::Completed));
        assert_eq!(std::fs::read(&b).unwrap(), data);
        match q.result(id) {
            Some(TransferResult::File(super::super::transfer::FileOutcome::Completed {
                resumed_from,
                ..
            })) => {
                assert!(
                    resumed_from > 0,
                    "the second run must continue, not restart"
                );
            }
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn concurrency_limit_and_priority() {
        let d = tempfile::tempdir().unwrap();
        let q = TransferQueue::new(QueueConfig {
            max_total: 1,
            retry: RetryPolicy::default(),
            ..QueueConfig::default()
        })
        .unwrap();
        let ev = q.events();
        let mut ids = Vec::new();
        for (i, prio) in [0, 0, 5].into_iter().enumerate() {
            let a = d.path().join(format!("s{i}"));
            std::fs::write(&a, vec![0u8; 200_000]).unwrap();
            let mut s = spec(&a, &d.path().join(format!("d{i}")));
            s.options.rate_limit = Some(400_000); // half a second each
            s.priority = prio;
            ids.push(q.enqueue(s).unwrap());
        }
        // With one slot, the order they start in: the first (already running), then the
        // high priority one, then the second.
        let mut started = Vec::new();
        let mut running_now = 0;
        let mut terminal = 0;
        while terminal < 3 {
            if let QueueEvent::State { id, state, .. } =
                tokio::time::timeout(Duration::from_secs(30), ev.recv())
                    .await
                    .unwrap()
            {
                match state {
                    TransferState::Running => {
                        running_now += 1;
                        assert!(running_now <= 1, "more than one running");
                        started.push(id);
                    }
                    s if s.is_terminal() => {
                        running_now -= 1;
                        terminal += 1;
                    }
                    _ => {}
                }
            }
        }
        assert_eq!(started, vec![ids[0], ids[2], ids[1]]);
    }

    /// Random pause / resume / cancel from several tasks while transfers run: every transfer ends
    /// in exactly one terminal state with exactly one terminal event, slots are all released, and
    /// no temporary file survives a finished transfer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn random_control_storm_keeps_the_state_machine_honest() {
        let d = tempfile::tempdir().unwrap();
        let q = TransferQueue::new(QueueConfig {
            max_total: 3,
            retry: RetryPolicy::default(),
            ..QueueConfig::default()
        })
        .unwrap();
        let ev = q.events();
        let mut ids = Vec::new();
        for i in 0..9 {
            let a = d.path().join(format!("s{i}"));
            std::fs::write(&a, vec![i as u8; 400_000]).unwrap();
            let mut s = spec(&a, &d.path().join(format!("d{i}")));
            s.options.rate_limit = Some(600_000);
            ids.push(q.enqueue(s).unwrap());
        }
        let collector = tokio::spawn(async move {
            let mut terminals: HashMap<TransferId, Vec<TransferState>> = HashMap::new();
            let mut last: HashMap<TransferId, TransferState> = HashMap::new();
            loop {
                let Ok(e) = tokio::time::timeout(Duration::from_secs(3), ev.recv()).await else {
                    break;
                };
                if let QueueEvent::State { id, state, .. } = e {
                    // Every reported move must be legal.
                    if let Some(prev) = last.get(&id) {
                        assert!(transition_allowed(prev, &state), "{prev:?} -> {state:?}");
                    }
                    last.insert(id, state.clone());
                    if state.is_terminal() {
                        terminals.entry(id).or_default().push(state);
                    }
                }
            }
            terminals
        });
        let mut workers = Vec::new();
        for w in 0..3u64 {
            let (q, ids) = (q.clone(), ids.clone());
            workers.push(tokio::spawn(async move {
                let mut x = 0x9E37_79B9u64 ^ (w << 20);
                for _ in 0..150 {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    let id = ids[(x % ids.len() as u64) as usize];
                    match (x >> 8) % 7 {
                        0..=2 => {
                            q.pause(id);
                        }
                        3..=5 => {
                            q.resume(id);
                        }
                        _ => {
                            if (x >> 20).is_multiple_of(5) {
                                q.cancel(id);
                            }
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(7)).await;
                }
            }));
        }
        for w in workers {
            w.await.unwrap();
        }
        // Let whatever is left finish: resume everything, wait.
        for id in &ids {
            q.resume(*id);
        }
        for id in &ids {
            tokio::time::timeout(Duration::from_secs(60), q.wait(*id))
                .await
                .expect("transfer never finished");
            tokio::time::timeout(Duration::from_secs(60), q.wait_cleaned(*id))
                .await
                .expect("clean-up never finished");
        }
        let terminals = collector.await.unwrap();
        for id in &ids {
            let t = terminals
                .get(id)
                .unwrap_or_else(|| panic!("{id:?} has no terminal event"));
            assert_eq!(t.len(), 1, "{id:?}: {t:?}");
            assert_eq!(Some(&t[0]), q.state(*id).as_ref());
        }
        for (i, id) in ids.iter().enumerate() {
            let done = q.state(*id) == Some(TransferState::Completed);
            assert_eq!(
                d.path().join(format!("d{i}")).exists(),
                done,
                "transfer {i}"
            );
            if done {
                assert_eq!(
                    std::fs::read(d.path().join(format!("d{i}"))).unwrap(),
                    vec![i as u8; 400_000]
                );
            }
        }
        assert!(
            partials(d.path()).is_empty(),
            "a temp file survived: {:?}",
            partials(d.path())
        );
        // Everything released: a fresh transfer starts at once.
        let a = d.path().join("late");
        std::fs::write(&a, b"x").unwrap();
        let late = q.enqueue(spec(&a, &d.path().join("late.out"))).unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(10), q.wait(late))
                .await
                .unwrap(),
            Some(TransferState::Completed)
        );
    }

    #[tokio::test]
    async fn same_destination_is_refused_and_unknown_endpoint_too() {
        let d = tempfile::tempdir().unwrap();
        let a = d.path().join("a");
        std::fs::write(&a, b"x").unwrap();
        let q = TransferQueue::new(QueueConfig {
            max_total: 1,
            ..QueueConfig::default()
        })
        .unwrap();
        let mut s = spec(&a, &d.path().join("out"));
        s.options.rate_limit = Some(1);
        let id = q.enqueue(s).unwrap();
        assert!(matches!(
            q.enqueue(spec(&a, &d.path().join("out"))),
            Err(SftpError::Conflict { .. })
        ));
        let bad = TransferSpec {
            source: Location::Remote(EndpointId(99), RemotePath::from("/x")),
            destination: Location::Local(d.path().join("y")),
            options: TransferOptions::default(),
            priority: 0,
        };
        assert!(q.enqueue(bad).is_err());
        assert!(q.cancel(id));
        assert_eq!(q.wait(id).await, Some(TransferState::Cancelled));
        // Cancelling again, pausing, resuming a finished transfer: refused, no new events.
        assert!(!q.cancel(id));
        assert!(!q.pause(id));
        assert!(!q.resume(id));
    }

    struct Flaky(std::sync::atomic::AtomicU32);
    impl ClientProvider for Flaky {
        fn client(&self) -> BoxFuture<'_, Result<SftpClient, SftpError>> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { Err(SftpError::ConnectionLost("test".into())) })
        }
    }

    #[tokio::test]
    async fn transient_errors_retry_with_backoff_then_fail_once() {
        let d = tempfile::tempdir().unwrap();
        let cfg = QueueConfig {
            max_total: 2,
            retry: RetryPolicy {
                max_attempts: 3,
                base_delay: Duration::from_millis(50),
                max_delay: Duration::from_millis(200),
            },
            ..QueueConfig::default()
        };
        let q = TransferQueue::new(cfg).unwrap();
        let flaky = Arc::new(Flaky(std::sync::atomic::AtomicU32::new(0)));
        let ep = q.add_endpoint(flaky.clone(), 2);
        let ev = q.events();
        q.enqueue(TransferSpec {
            source: Location::Remote(ep, RemotePath::from("/x")),
            destination: Location::Local(d.path().join("y")),
            options: TransferOptions::default(),
            priority: 0,
        })
        .unwrap();
        let mut retries = 0;
        let mut states = Vec::new();
        loop {
            match tokio::time::timeout(Duration::from_secs(20), ev.recv())
                .await
                .unwrap()
            {
                QueueEvent::Retrying { delay, .. } => {
                    retries += 1;
                    assert!(delay >= Duration::from_millis(40));
                }
                QueueEvent::State { state, .. } => {
                    let t = state.is_terminal();
                    states.push(state);
                    if t {
                        break;
                    }
                }
                _ => {}
            }
        }
        assert_eq!(retries, 2);
        assert_eq!(flaky.0.load(std::sync::atomic::Ordering::SeqCst), 3);
        assert!(matches!(
            states.last(),
            Some(TransferState::Failed {
                error: SftpError::ConnectionLost(_)
            })
        ));
        assert_eq!(states.iter().filter(|s| s.is_terminal()).count(), 1);
        // Slots were released: another transfer can run.
        let a = d.path().join("a");
        std::fs::write(&a, b"hi").unwrap();
        let id2 = q.enqueue(spec(&a, &d.path().join("b"))).unwrap();
        assert_eq!(q.wait(id2).await, Some(TransferState::Completed));
    }

    /// A provider whose client never arrives: the transfer stays `Running` until the test ends it.
    struct Hang;
    impl ClientProvider for Hang {
        fn client(&self) -> BoxFuture<'_, Result<SftpClient, SftpError>> {
            Box::pin(std::future::pending())
        }
    }

    fn snap(bytes_done: u64) -> ProgressSnapshot {
        ProgressSnapshot {
            bytes_done,
            bytes_total: None,
            files_done: 0,
            files_total: None,
            rate: 0.0,
            eta: None,
            elapsed: Duration::ZERO,
            current: None,
        }
    }

    fn only_state(q: &TransferQueue) -> (TransferState, u32) {
        let t = q.transfers();
        (t[0].state.clone(), t[0].attempt)
    }

    async fn wait_attempt_running(q: &TransferQueue, attempt: u32) {
        let t0 = Instant::now();
        while only_state(q) != (TransferState::Running, attempt) {
            assert!(
                t0.elapsed() < Duration::from_secs(5),
                "attempt {attempt} never started: {:?}",
                only_state(q)
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// A progress report of the running attempt, as `on_progress` files it.
    fn report(q: &TransferQueue, id: TransferId, bytes_done: u64) {
        let mut g = lock(&q.sh.inner);
        g.entries
            .get_mut(&id)
            .expect("entry")
            .note_progress(&snap(bytes_done));
    }

    /// Ends the running `attempt` with a dropped connection. It started at `start` (what was
    /// already there when it resumed, or 0 when it began again) and got as far as `end`.
    fn drop_link(q: &TransferQueue, id: TransferId, attempt: u32, start: u64, end: u64) {
        report(q, id, start);
        report(q, id, end);
        q.finish(id, attempt, Err(SftpError::ConnectionLost("test".into())));
    }

    fn hanging_queue(base: Duration) -> (TransferQueue, TransferId) {
        let d = std::env::temp_dir();
        let q = TransferQueue::new(QueueConfig {
            retry: RetryPolicy {
                max_attempts: 3,
                base_delay: base,
                max_delay: base,
            },
            ..QueueConfig::default()
        })
        .unwrap();
        let ep = q.add_endpoint(Arc::new(Hang), 2);
        let id = q
            .enqueue(TransferSpec {
                source: Location::Remote(ep, RemotePath::from("/x")),
                destination: Location::Local(d.join("nekoterm-retry-budget-test")),
                options: TransferOptions::default(),
                priority: 0,
            })
            .unwrap();
        (q, id)
    }

    /// The retry budget counts failures in a row without progress: a transfer that moves data
    /// before every drop is never given up on, one that moves nothing still is.
    #[tokio::test]
    async fn an_attempt_that_made_progress_gets_the_retry_budget_back() {
        let (q, id) = hanging_queue(Duration::from_millis(5));
        const MIB: u64 = 1024 * 1024;
        for attempt in 1..=6u32 {
            wait_attempt_running(&q, attempt).await;
            drop_link(
                &q,
                id,
                attempt,
                u64::from(attempt - 1) * 2 * MIB,
                u64::from(attempt) * 2 * MIB,
            );
            let (state, _) = only_state(&q);
            assert!(
                !matches!(state, TransferState::Failed { .. }),
                "failed after {attempt} drops although every attempt moved 2 MiB: {state:?}"
            );
        }
        // Drops without progress still use the budget up: two retries, then the failure.
        wait_attempt_running(&q, 7).await;
        drop_link(&q, id, 7, 12 * MIB, 12 * MIB);
        wait_attempt_running(&q, 8).await;
        drop_link(&q, id, 8, 12 * MIB, 12 * MIB);
        assert!(matches!(only_state(&q).0, TransferState::Failed { .. }));
        // A trickle below the threshold does not count as progress.
        let (q, id) = hanging_queue(Duration::from_millis(5));
        for attempt in 1..=2u32 {
            wait_attempt_running(&q, attempt).await;
            drop_link(
                &q,
                id,
                attempt,
                u64::from(attempt - 1) * 1000,
                u64::from(attempt) * 1000,
            );
        }
        wait_attempt_running(&q, 3).await;
        drop_link(&q, id, 3, 2000, 3000);
        assert!(matches!(only_state(&q).0, TransferState::Failed { .. }));
    }

    /// Attempts that start again from nothing (no partial file to continue) and drop at varying
    /// points: only getting further than ever before counts as progress, so the budget is not
    /// handed back again and again for the same first 50 MiB.
    #[tokio::test]
    async fn restarts_from_zero_do_not_earn_the_budget_back_twice() {
        let (q, id) = hanging_queue(Duration::from_millis(5));
        const MIB: u64 = 1024 * 1024;
        for (attempt, end) in [
            (1u32, 50 * MIB),
            (2, 10 * MIB),
            (3, 50 * MIB),
            (4, 10 * MIB),
        ] {
            if matches!(only_state(&q).0, TransferState::Failed { .. }) {
                break;
            }
            wait_attempt_running(&q, attempt).await;
            drop_link(&q, id, attempt, 0, end);
        }
        let (state, attempts) = only_state(&q);
        assert!(
            matches!(state, TransferState::Failed { .. }) && attempts <= 3,
            "{state:?} after {attempts} attempts without any net progress"
        );
    }

    /// A user who resumes starts again with the whole budget and without the back-off wait.
    #[tokio::test]
    async fn resume_clears_the_retry_count_and_the_backoff() {
        let (q, id) = hanging_queue(Duration::from_secs(3600));
        wait_attempt_running(&q, 1).await;
        drop_link(&q, id, 1, 0, 0);
        assert_eq!(only_state(&q).0, TransferState::Queued);
        assert!(lock(&q.sh.inner).entries[&id].not_before.is_some());
        assert!(q.pause(id));
        assert!(q.resume(id));
        assert_eq!(lock(&q.sh.inner).entries[&id].retries, 0, "retries kept");
        wait_attempt_running(&q, 2).await;
    }

    /// Ends the running `attempt` with `outcome`, as the transfer task would.
    fn end_attempt(
        q: &TransferQueue,
        id: TransferId,
        attempt: u32,
        outcome: Result<TransferResult, SftpError>,
    ) {
        q.finish(id, attempt, outcome);
    }

    fn lost() -> Result<TransferResult, SftpError> {
        Err(SftpError::ConnectionLost("test".into()))
    }

    fn stopped() -> Result<TransferResult, SftpError> {
        Ok(TransferResult::File(
            super::super::transfer::FileOutcome::Paused,
        ))
    }

    /// What the running attempt's control token says (`None` when no attempt is running).
    fn token_signal(q: &TransferQueue, id: TransferId) -> Option<Signal> {
        lock(&q.sh.inner).entries[&id]
            .ctl
            .as_ref()
            .map(|c| c.signal())
    }

    // The three tests below run on the current-thread runtime and make their calls without
    // awaiting in between, so the attempt's own task never gets to react before `end_attempt`.

    /// Pause and resume drive the token of the running attempt; a pause that is still in force
    /// when a transient error ends the attempt parks it instead of retrying, a resume lets the
    /// retry go ahead.
    #[tokio::test]
    async fn intent_pause_and_resume_drive_the_token_and_the_ending_attempt() {
        let (q, id) = hanging_queue(Duration::from_millis(5));
        wait_attempt_running(&q, 1).await;
        assert_eq!(token_signal(&q, id), Some(Signal::Run));
        assert!(q.pause(id));
        assert_eq!(token_signal(&q, id), Some(Signal::Pause));
        assert!(q.pause(id), "a second pause is accepted");
        assert!(q.resume(id));
        assert_eq!(token_signal(&q, id), Some(Signal::Run));
        // Resumed before the stop landed: the attempt that was told to stop carries on.
        end_attempt(&q, id, 1, stopped());
        assert_eq!(
            only_state(&q),
            (TransferState::Running, 2),
            "requeued and started again"
        );
        wait_attempt_running(&q, 2).await;
        assert_eq!(token_signal(&q, id), Some(Signal::Run), "a fresh token");
        // Still paused when the attempt ends with a transient error: parked, not retried.
        assert!(q.pause(id));
        end_attempt(&q, id, 2, lost());
        assert_eq!(only_state(&q).0, TransferState::Paused);
        assert!(q.pause(id), "pausing a paused transfer is accepted");
        assert!(q.resume(id));
        wait_attempt_running(&q, 3).await;
        // A pause that stopped the attempt cleanly parks it too.
        assert!(q.pause(id));
        end_attempt(&q, id, 3, stopped());
        assert_eq!(only_state(&q).0, TransferState::Paused);
        // A non-transient error is a failure whatever the pause says.
        assert!(q.resume(id));
        wait_attempt_running(&q, 4).await;
        assert!(q.pause(id));
        end_attempt(&q, id, 4, Err(SftpError::Protocol("x".into())));
        assert!(matches!(only_state(&q).0, TransferState::Failed { .. }));
    }

    /// Cancel wins over pause, whichever came first: the token says cancel, pause and resume are
    /// refused afterwards, and the attempt ends `Cancelled` however it ended.
    #[tokio::test]
    async fn intent_cancel_wins_over_pause() {
        // Pause, then cancel.
        let (q, id) = hanging_queue(Duration::from_millis(5));
        wait_attempt_running(&q, 1).await;
        assert!(q.pause(id));
        assert!(q.cancel(id));
        assert_eq!(token_signal(&q, id), Some(Signal::Cancel));
        assert!(!q.pause(id));
        assert!(!q.resume(id));
        assert_eq!(token_signal(&q, id), Some(Signal::Cancel));
        end_attempt(&q, id, 1, stopped());
        assert_eq!(only_state(&q).0, TransferState::Cancelled);

        // Cancel, then pause and resume.
        let (q, id) = hanging_queue(Duration::from_millis(5));
        wait_attempt_running(&q, 1).await;
        assert!(q.cancel(id));
        assert!(!q.pause(id));
        assert!(!q.resume(id));
        assert_eq!(token_signal(&q, id), Some(Signal::Cancel));
        end_attempt(&q, id, 1, lost());
        assert_eq!(
            only_state(&q).0,
            TransferState::Cancelled,
            "a transient error after a cancel is not retried"
        );
        assert!(!q.cancel(id), "a finished transfer cannot be cancelled");
        assert!(!q.pause(id));
        assert!(!q.resume(id));

        // Paused (not running), then cancelled at once.
        let (q, id) = hanging_queue(Duration::from_millis(5));
        wait_attempt_running(&q, 1).await;
        assert!(q.pause(id));
        end_attempt(&q, id, 1, stopped());
        assert_eq!(only_state(&q).0, TransferState::Paused);
        assert!(q.cancel(id));
        assert_eq!(only_state(&q).0, TransferState::Cancelled);
        assert!(!q.resume(id));
    }

    /// The intent is one value: cancel is final, and the token always follows it.
    #[tokio::test]
    async fn intent_is_one_value_and_cancel_is_final() {
        let (q, id) = hanging_queue(Duration::from_millis(5));
        wait_attempt_running(&q, 1).await;
        let intent = |q: &TransferQueue| lock(&q.sh.inner).entries[&id].intent;
        assert_eq!(intent(&q), Intent::Run);
        assert!(q.pause(id));
        assert_eq!(intent(&q), Intent::Pause);
        assert!(q.cancel(id));
        assert_eq!(intent(&q), Intent::Cancel);
        // Whatever is asked afterwards, directly or through the entry, cancel stays.
        let mut g = lock(&q.sh.inner);
        let e = g.entries.get_mut(&id).unwrap();
        e.set_intent(Intent::Pause);
        e.set_intent(Intent::Run);
        assert_eq!(e.intent, Intent::Cancel);
        assert_eq!(e.ctl.as_ref().map(|c| c.signal()), Some(Signal::Cancel));
    }

    /// An attempt that cancels its own transfer (a conflict answered "cancel") and then ends with
    /// a transient error is cancelled, not retried.
    #[tokio::test]
    async fn a_self_cancelled_attempt_ending_in_a_transient_error_is_cancelled() {
        let (q, id) = hanging_queue(Duration::from_millis(5));
        wait_attempt_running(&q, 1).await;
        let ctl = lock(&q.sh.inner).entries[&id].ctl.clone().expect("token");
        ctl.cancel_by_attempt();
        assert_eq!(lock(&q.sh.inner).entries[&id].intent, Intent::Cancel);
        assert!(!q.resume(id) && !q.pause(id));
        end_attempt(&q, id, 1, lost());
        assert_eq!(only_state(&q).0, TransferState::Cancelled);
    }

    /// A waiting (queued) transfer that is paused is parked at once and does not start; resume
    /// lets it start; a cancelled one never starts.
    #[tokio::test]
    async fn intent_pause_parks_a_queued_transfer() {
        let q = TransferQueue::new(QueueConfig {
            max_total: 1,
            ..QueueConfig::default()
        })
        .unwrap();
        let ep = q.add_endpoint(Arc::new(Hang), 2);
        let mk = |n: &str| TransferSpec {
            source: Location::Remote(ep, RemotePath::from("/x")),
            destination: Location::Local(std::env::temp_dir().join(n)),
            options: TransferOptions::default(),
            priority: 0,
        };
        let first = q.enqueue(mk("nekoterm-intent-a")).unwrap();
        let second = q.enqueue(mk("nekoterm-intent-b")).unwrap();
        let state_of = |id| {
            q.transfers()
                .into_iter()
                .find(|t| t.id == id)
                .map(|t| (t.state, t.attempt))
                .unwrap()
        };
        assert_eq!(state_of(first), (TransferState::Running, 1));
        assert_eq!(state_of(second), (TransferState::Queued, 0));
        assert!(q.pause(second));
        assert_eq!(state_of(second), (TransferState::Paused, 0));
        // Free the slot: the paused one must not take it.
        assert!(q.cancel(first));
        end_attempt(&q, first, 1, stopped());
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(state_of(second), (TransferState::Paused, 0));
        assert!(q.resume(second));
        assert_eq!(state_of(second).0, TransferState::Running);
        let third = q.enqueue(mk("nekoterm-intent-c")).unwrap();
        assert!(q.cancel(third));
        assert_eq!(state_of(third), (TransferState::Cancelled, 0));
    }

    #[tokio::test]
    async fn pending_conflicts_snapshot_tracks_open_questions_and_clears_on_answer() {
        let d = tempfile::tempdir().unwrap();
        let src = d.path().join("src.txt");
        let dst = d.path().join("dst.txt");
        std::fs::write(&src, b"new").unwrap();
        std::fs::write(&dst, b"old").unwrap();

        let q = TransferQueue::new(QueueConfig::default()).unwrap();
        let ev = q.events();
        let mut sp = spec(&src, &dst);
        sp.options.conflict = ConflictPolicy::Ask;
        let id = q.enqueue(sp).unwrap();

        // Wait until the conflict question arrives, then verify `pending_conflicts()` exposes it.
        let req = loop {
            if let QueueEvent::Conflict { request, .. } =
                tokio::time::timeout(Duration::from_secs(5), ev.recv())
                    .await
                    .unwrap()
            {
                break request;
            }
        };
        let snap = q.pending_conflicts();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].0, id);
        assert_eq!(snap[0].2.request_id, req.request_id);

        // Answer through the snapshot handle; once the transfer finishes the snapshot is empty.
        snap[0].2.answer(ConflictDecision {
            action: ConflictAction::Overwrite,
            apply_to_all: false,
        });
        assert_eq!(q.wait(id).await, Some(TransferState::Completed));
        assert!(q.pending_conflicts().is_empty());
        assert!(!q.is_cleaning(id));
    }

    #[tokio::test]
    async fn dropping_conflict_request_withdraws_immediately_despite_active_conflicts_index() {
        let d = tempfile::tempdir().unwrap();
        let src = d.path().join("src.txt");
        let dst = d.path().join("dst.txt");
        std::fs::write(&src, b"new").unwrap();
        std::fs::write(&dst, b"old").unwrap();

        let cfg = QueueConfig {
            conflict_timeout: Duration::from_secs(60),
            ..QueueConfig::default()
        };
        let q = TransferQueue::new(cfg).unwrap();
        let ev = q.events();
        let mut sp = spec(&src, &dst);
        sp.options.conflict = ConflictPolicy::Ask;
        let id = q.enqueue(sp).unwrap();

        // Receive the conflict and drop the handle without answering: the transfer must stop and wait
        // for an answer promptly (not skip, not wait for the 60 s timeout).
        let req_id = loop {
            if let QueueEvent::Conflict { request, .. } =
                tokio::time::timeout(Duration::from_secs(5), ev.recv())
                    .await
                    .unwrap()
            {
                let rid = request.request_id;
                drop(request);
                break rid;
            }
        };
        let closed_reason = loop {
            if let QueueEvent::ConflictClosed {
                request_id, reason, ..
            } = tokio::time::timeout(Duration::from_secs(5), ev.recv())
                .await
                .unwrap()
                && request_id == req_id
            {
                break reason;
            }
        };
        assert_eq!(closed_reason, ConflictClosed::Withdrawn);
        wait_for_waiting(&q, id).await;
        assert_eq!(
            std::fs::read(&dst).unwrap(),
            b"old",
            "the file was not touched"
        );
        assert!(q.pending_conflicts().is_empty());
    }

    /// Polls until `id` waits for an answer; returns the name the question is about.
    async fn wait_for_waiting(q: &TransferQueue, id: TransferId) -> Untrusted {
        for _ in 0..500 {
            match q.state(id) {
                Some(TransferState::WaitingForAnswer { name }) => return name,
                Some(s) if s.is_terminal() => panic!("ended instead of waiting: {s:?}"),
                _ => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
        panic!("never waited for an answer: {:?}", q.state(id));
    }

    async fn next_conflict(ev: &QueueEvents) -> ConflictRequest {
        loop {
            if let QueueEvent::Conflict { request, .. } =
                tokio::time::timeout(Duration::from_secs(10), ev.recv())
                    .await
                    .expect("the question is offered")
            {
                return request;
            }
        }
    }

    /// An "ask" conflict with nobody attached stops the transfer in a visible state. It is not
    /// skipped, not a success, and the file that was there is untouched.
    #[tokio::test]
    async fn ask_with_no_answerer_waits_instead_of_skipping() {
        let d = tempfile::tempdir().unwrap();
        let (src, dst) = (d.path().join("src.txt"), d.path().join("dst.txt"));
        std::fs::write(&src, b"new").unwrap();
        std::fs::write(&dst, b"old").unwrap();
        let q = TransferQueue::new(QueueConfig::default()).unwrap();
        let mut sp = spec(&src, &dst);
        sp.options.conflict = ConflictPolicy::Ask;
        let id = q.enqueue(sp).unwrap();
        let name = wait_for_waiting(&q, id).await;
        assert!(name.as_str().ends_with("dst.txt"), "{name:?}");
        assert!(!q.state(id).unwrap().is_terminal());
        assert!(
            matches!(
                q.result(id),
                None | Some(TransferResult::File(
                    super::super::transfer::FileOutcome::Paused
                ))
            ),
            "no success or skip was recorded: {:?}",
            q.result(id)
        );
        assert_eq!(std::fs::read(&dst).unwrap(), b"old");
        // The slot is free again: a transfer that waits holds nothing.
        assert_eq!(lock(&q.sh.inner).running_total, 0);
    }

    /// When somebody attaches the question is offered; answering it lets the transfer finish.
    #[tokio::test]
    async fn attaching_offers_the_question_and_answering_resumes() {
        let d = tempfile::tempdir().unwrap();
        let (src, dst) = (d.path().join("src.txt"), d.path().join("dst.txt"));
        std::fs::write(&src, b"new").unwrap();
        std::fs::write(&dst, b"old").unwrap();
        let q = TransferQueue::new(QueueConfig::default()).unwrap();
        let mut sp = spec(&src, &dst);
        sp.options.conflict = ConflictPolicy::Ask;
        let id = q.enqueue(sp).unwrap();
        wait_for_waiting(&q, id).await;
        let ev = q.events();
        let req = next_conflict(&ev).await;
        assert!(req.conflict.destination.as_str().ends_with("dst.txt"));
        req.answer(ConflictDecision {
            action: ConflictAction::Overwrite,
            apply_to_all: false,
        });
        assert_eq!(q.wait(id).await, Some(TransferState::Completed));
        assert_eq!(std::fs::read(&dst).unwrap(), b"new");
    }

    /// A question nobody answers in time (the dialog sits there) also ends as waiting, and
    /// resuming it asks again.
    #[tokio::test]
    async fn an_unanswered_question_times_out_into_waiting_and_resume_asks_again() {
        let d = tempfile::tempdir().unwrap();
        let (src, dst) = (d.path().join("src.txt"), d.path().join("dst.txt"));
        std::fs::write(&src, b"new").unwrap();
        std::fs::write(&dst, b"old").unwrap();
        let q = TransferQueue::new(QueueConfig {
            conflict_timeout: Duration::from_millis(100),
            ..QueueConfig::default()
        })
        .unwrap();
        let ev = q.events();
        let mut sp = spec(&src, &dst);
        sp.options.conflict = ConflictPolicy::Ask;
        let id = q.enqueue(sp).unwrap();
        let first = next_conflict(&ev).await;
        wait_for_waiting(&q, id).await;
        assert_eq!(std::fs::read(&dst).unwrap(), b"old");
        assert!(q.resume(id), "a waiting transfer can be resumed");
        let second = next_conflict(&ev).await;
        assert_ne!(first.request_id, second.request_id);
        second.answer(ConflictDecision {
            action: ConflictAction::Overwrite,
            apply_to_all: false,
        });
        assert_eq!(q.wait(id).await, Some(TransferState::Completed));
        assert_eq!(std::fs::read(&dst).unwrap(), b"new");
    }

    /// Cancelling a transfer that waits for an answer ends it as cancelled, not skipped.
    #[tokio::test]
    async fn cancelling_a_waiting_transfer_is_cancelled() {
        let d = tempfile::tempdir().unwrap();
        let (src, dst) = (d.path().join("src.txt"), d.path().join("dst.txt"));
        std::fs::write(&src, b"new").unwrap();
        std::fs::write(&dst, b"old").unwrap();
        let q = TransferQueue::new(QueueConfig::default()).unwrap();
        let mut sp = spec(&src, &dst);
        sp.options.conflict = ConflictPolicy::Ask;
        let id = q.enqueue(sp).unwrap();
        wait_for_waiting(&q, id).await;
        assert!(q.cancel(id));
        assert_eq!(q.wait(id).await, Some(TransferState::Cancelled));
        assert_eq!(std::fs::read(&dst).unwrap(), b"old");
    }

    /// Answering "skip" is a skip, and the outcome says so (it is not a plain success).
    #[tokio::test]
    async fn answering_skip_is_recorded_as_skipped() {
        use super::super::transfer::{FileOutcome, SkipReason};
        let d = tempfile::tempdir().unwrap();
        let (src, dst) = (d.path().join("src.txt"), d.path().join("dst.txt"));
        std::fs::write(&src, b"new").unwrap();
        std::fs::write(&dst, b"old").unwrap();
        let q = TransferQueue::new(QueueConfig::default()).unwrap();
        let ev = q.events();
        let mut sp = spec(&src, &dst);
        sp.options.conflict = ConflictPolicy::Ask;
        let id = q.enqueue(sp).unwrap();
        next_conflict(&ev).await.answer(ConflictDecision {
            action: ConflictAction::Skip,
            apply_to_all: false,
        });
        assert_eq!(q.wait(id).await, Some(TransferState::Completed));
        assert!(matches!(
            q.result(id),
            Some(TransferResult::File(FileOutcome::Skipped(
                SkipReason::Existing
            )))
        ));
        assert_eq!(std::fs::read(&dst).unwrap(), b"old");
    }

    /// Run without a queue and without a resolver, "ask" has nobody to ask: the file is kept and
    /// the outcome says nobody answered.
    #[tokio::test]
    async fn ask_without_any_resolver_is_skipped_with_no_answer() {
        use super::super::engine::run_transfer;
        use super::super::transfer::{FileOutcome, Place, SkipReason};
        let d = tempfile::tempdir().unwrap();
        let (src, dst) = (d.path().join("src.txt"), d.path().join("dst.txt"));
        std::fs::write(&src, b"new").unwrap();
        std::fs::write(&dst, b"old").unwrap();
        let opts = TransferOptions {
            conflict: ConflictPolicy::Ask,
            ..TransferOptions::default()
        };
        let r = run_transfer(
            &Place::Local(src),
            &Place::Local(dst.clone()),
            opts,
            ControlToken::new(),
            |_| {},
        )
        .await
        .unwrap();
        assert!(matches!(
            r,
            TransferResult::File(FileOutcome::Skipped(SkipReason::NoAnswer))
        ));
        assert_eq!(std::fs::read(&dst).unwrap(), b"old");
    }

    /// A resume says where it continued from: in the file event, and in the outcome.
    #[tokio::test]
    async fn a_resume_records_its_offset() {
        use super::super::transfer::{FileEvent, FileOutcome};
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (d.path().join("a.bin"), d.path().join("b.bin"));
        let data: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&a, &data).unwrap();
        let q = TransferQueue::new(QueueConfig::default()).unwrap();
        let ev = q.events();
        let mut s = spec(&a, &b);
        s.options.rate_limit = Some(1_500_000);
        let id = q.enqueue(s).unwrap();
        loop {
            if let QueueEvent::Progress { progress, .. } = ev.recv().await
                && progress.bytes_done > 0
            {
                break;
            }
        }
        assert!(q.pause(id));
        loop {
            if let QueueEvent::State {
                state: TransferState::Paused,
                ..
            } = ev.recv().await
            {
                break;
            }
        }
        assert!(q.resume(id));
        let mut resumed = Vec::new();
        loop {
            match tokio::time::timeout(Duration::from_secs(30), ev.recv())
                .await
                .expect("event")
            {
                QueueEvent::File {
                    event: FileEvent::Resumed { from, .. },
                    ..
                } => resumed.push(from),
                QueueEvent::State { state, .. } if state.is_terminal() => break,
                _ => {}
            }
        }
        assert_eq!(resumed.len(), 1, "said once: {resumed:?}");
        assert!(resumed[0] > 0 && resumed[0] < 3_000_000);
        match q.result(id) {
            Some(TransferResult::File(FileOutcome::Completed { resumed_from, .. })) => {
                assert_eq!(resumed_from, resumed[0]);
            }
            other => panic!("{other:?}"),
        }
    }

    /// Puts the running attempt of the only transfer in the state a wait leaves it in, as the
    /// attempt itself does before it ends.
    fn mark_waiting(q: &TransferQueue, id: TransferId, no_consumer_at: Option<u64>) {
        let mut g = lock(&q.sh.inner);
        let e = g.entries.get_mut(&id).unwrap();
        e.wait = WaitNote::Named {
            name: Untrusted::line("/d/a.txt", 50),
            epoch: no_consumer_at,
        };
    }

    #[test]
    fn a_consumer_that_attached_after_the_check_is_noticed() {
        assert!(
            !consumer_attached_since(None, 5),
            "it was asked, not skipped"
        );
        assert!(!consumer_attached_since(Some(5), 5));
        assert!(consumer_attached_since(Some(5), 6));
    }

    /// A consumer that attaches after the question found nobody, but before the attempt has
    /// ended, is not left out: the transfer is asked again instead of waiting for ever.
    #[tokio::test]
    async fn attaching_while_the_attempt_stops_asks_again() {
        let (q, id) = hanging_queue(Duration::from_secs(3600));
        wait_attempt_running(&q, 1).await;
        let at = q.sh.bus.epoch();
        mark_waiting(&q, id, Some(at));
        let _ev = q.events(); // nobody was there at `at`; somebody is now
        end_attempt(&q, id, 1, stopped());
        assert_ne!(
            only_state(&q).0,
            TransferState::WaitingForAnswer {
                name: Untrusted::line("/d/a.txt", 50)
            },
            "somebody is attached: it must ask, not wait"
        );
        wait_attempt_running(&q, 2).await;
    }

    #[tokio::test]
    async fn without_a_new_consumer_the_attempt_ends_waiting() {
        let (q, id) = hanging_queue(Duration::from_secs(3600));
        wait_attempt_running(&q, 1).await;
        let at = q.sh.bus.epoch();
        mark_waiting(&q, id, Some(at));
        end_attempt(&q, id, 1, stopped());
        assert!(matches!(
            only_state(&q).0,
            TransferState::WaitingForAnswer { .. }
        ));
    }

    /// The user's pause is a real move out of the wait: attaching a consumer does not ask again,
    /// and a resume does.
    #[tokio::test]
    async fn pausing_a_waiting_transfer_parks_it_until_resumed() {
        let (q, id) = hanging_queue(Duration::from_secs(3600));
        wait_attempt_running(&q, 1).await;
        mark_waiting(&q, id, None);
        end_attempt(&q, id, 1, stopped());
        assert!(matches!(
            only_state(&q).0,
            TransferState::WaitingForAnswer { .. }
        ));
        assert!(q.pause(id));
        assert_eq!(only_state(&q).0, TransferState::Paused);
        let _ev = q.events();
        assert_eq!(only_state(&q).0, TransferState::Paused, "left alone");
        assert!(q.resume(id));
        wait_attempt_running(&q, 2).await;
    }

    /// A resume that arrives while the attempt is stopping to wait carries on and asks again.
    #[tokio::test]
    async fn resuming_while_the_attempt_stops_to_wait_asks_again() {
        let (q, id) = hanging_queue(Duration::from_secs(3600));
        wait_attempt_running(&q, 1).await;
        mark_waiting(&q, id, None);
        assert!(q.resume(id));
        end_attempt(&q, id, 1, stopped());
        wait_attempt_running(&q, 2).await;
    }

    /// A wait inside a tree stops the whole transfer (every file of it), keeps what is there, and
    /// the questions come back, one file at a time, when somebody attaches.
    #[tokio::test]
    async fn a_wait_inside_a_tree_stops_the_transfer_and_asks_again_on_attach() {
        let d = tempfile::tempdir().unwrap();
        let (src, dst) = (d.path().join("src"), d.path().join("dst"));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        for n in ["a", "b", "c"] {
            std::fs::write(src.join(n), format!("new-{n}")).unwrap();
            std::fs::write(dst.join(n), format!("old-{n}")).unwrap();
        }
        let q = TransferQueue::new(QueueConfig::default()).unwrap();
        let mut sp = spec(&src, &dst);
        sp.options.conflict = ConflictPolicy::Ask;
        let id = q.enqueue(sp).unwrap();
        wait_for_waiting(&q, id).await;
        assert_eq!(lock(&q.sh.inner).running_total, 0);
        for n in ["a", "b", "c"] {
            assert_eq!(
                std::fs::read_to_string(dst.join(n)).unwrap(),
                format!("old-{n}"),
                "nothing was replaced or skipped"
            );
        }
        let ev = q.events();
        let mut answered = 0;
        let end = loop {
            match tokio::time::timeout(Duration::from_secs(10), ev.recv())
                .await
                .expect("event")
            {
                QueueEvent::Conflict { request, .. } => {
                    answered += 1;
                    request.answer(ConflictDecision {
                        action: ConflictAction::Overwrite,
                        apply_to_all: false,
                    });
                }
                QueueEvent::State { state, .. } if state.is_terminal() => break state,
                _ => {}
            }
        };
        assert_eq!(end, TransferState::Completed);
        assert!(answered >= 1);
        for n in ["a", "b", "c"] {
            assert_eq!(
                std::fs::read_to_string(dst.join(n)).unwrap(),
                format!("new-{n}")
            );
        }
    }

    /// The pane that showed the question is closed (the answer handle dropped) and opened again
    /// before the attempt has ended: the transfer asks again, it does not wait with somebody there.
    #[tokio::test]
    async fn a_pane_reopened_after_the_question_was_dropped_is_asked_again() {
        let d = tempfile::tempdir().unwrap();
        let (src, dst) = (d.path().join("src.txt"), d.path().join("dst.txt"));
        std::fs::write(&src, b"new").unwrap();
        std::fs::write(&dst, b"old").unwrap();
        let q = TransferQueue::new(QueueConfig::default()).unwrap();
        let first = q.events();
        let mut sp = spec(&src, &dst);
        sp.options.conflict = ConflictPolicy::Ask;
        let id = q.enqueue(sp).unwrap();
        let request = next_conflict(&first).await;
        // No await between the two: the attempt cannot end in between (current-thread runtime).
        drop(request);
        let second = q.events();
        let again = next_conflict(&second).await;
        again.answer(ConflictDecision {
            action: ConflictAction::Overwrite,
            apply_to_all: false,
        });
        assert_eq!(q.wait(id).await, Some(TransferState::Completed));
        assert_eq!(std::fs::read(&dst).unwrap(), b"new");
    }

    /// A resume that lands between "the question could not be answered" and the engine naming the
    /// file withdraws the wait as a whole: the pieces cannot disagree.
    #[tokio::test]
    async fn a_resume_between_the_two_halves_of_a_wait_withdraws_all_of_it() {
        let (q, id) = hanging_queue(Duration::from_secs(3600));
        wait_attempt_running(&q, 1).await;
        q.note_unanswered(id, 1, Some(q.sh.bus.epoch()));
        assert!(q.resume(id));
        q.attempt_waiting(id, 1, Untrusted::line("/d/a.txt", 50));
        assert_eq!(lock(&q.sh.inner).entries[&id].wait, WaitNote::Withdrawn);
        end_attempt(&q, id, 1, stopped());
        wait_attempt_running(&q, 2).await;
    }

    #[tokio::test]
    async fn clean_failed_removes_partials_without_running_transfer_or_stealing_reserved_dst() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let d = tempfile::tempdir().unwrap();
            let src_dir = d.path().join("src");
            let dst_dir = d.path().join("dst");
            std::fs::create_dir_all(&src_dir).unwrap();
            std::fs::create_dir_all(&dst_dir).unwrap();
            std::fs::write(src_dir.join("1.bin"), vec![1u8; 5_000]).unwrap();
            std::fs::write(src_dir.join("2.bin"), vec![2u8; 5_000]).unwrap();

            let q = TransferQueue::new(QueueConfig::default()).unwrap();
            let ev = q.events();
            let mut sp = spec(&src_dir, &dst_dir);
            sp.options.max_total_bytes = Some(7_000);
            sp.options.keep_partial_on_failure = true;
            sp.options.tree_concurrency = 1;
            let id = q.enqueue(sp).unwrap();

            let seen = tokio::time::timeout(Duration::from_secs(3), drain_until_terminal(&ev, id))
                .await
                .expect("timed out waiting for failed transfer");
            assert!(
                matches!(seen.last(), Some(TransferState::Failed { .. })),
                "{seen:?}"
            );
            assert!(
                !partials(&dst_dir).is_empty(),
                "failed transfer with keep_partial_on_failure should leave .nekopart"
            );

            // Drain any trailing events before calling clean_failed.
            while ev.try_recv().is_some() {}

            // Reserve destination with a separate paused transfer: clean_failed must refuse.
            let other_src = d.path().join("other.bin");
            let other_dst = dst_dir.join("other.bin");
            std::fs::write(&other_src, vec![3u8; 2_000_000]).unwrap();
            let mut other_sp = spec(&other_src, &other_dst);
            other_sp.options.rate_limit = Some(500_000);
            let other_id = q.enqueue(other_sp).unwrap();
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    if let QueueEvent::Progress {
                        id: pid, progress, ..
                    } = ev.recv().await
                        && pid == other_id
                        && progress.bytes_done > 0
                    {
                        break;
                    }
                }
            })
            .await
            .expect("timed out waiting for other_id progress");
            assert!(q.pause(other_id));
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    if let QueueEvent::State {
                        id: sid,
                        state: TransferState::Paused,
                        ..
                    } = ev.recv().await
                        && sid == other_id
                    {
                        break;
                    }
                }
            })
            .await
            .expect("timed out waiting for other_id pause");
            let err = q.clean_failed(id).unwrap_err();
            assert!(matches!(err, SftpError::Conflict { .. }), "{err:?}");
            assert!(
                !partials(&dst_dir).is_empty(),
                "clean_failed must not delete partials while destination is reserved"
            );

            // Cancel and finish the unrelated transfer, then clean_failed succeeds without running `id`.
            assert!(q.cancel(other_id));
            tokio::time::timeout(Duration::from_secs(3), q.wait_cleaned(other_id))
                .await
                .expect("timed out waiting for other_id cleanup");
            let count_before = q.transfers().len();
            while ev.try_recv().is_some() {}

            q.clean_failed(id).unwrap();
            tokio::time::timeout(Duration::from_secs(3), q.wait_cleaned(id))
                .await
                .expect("timed out waiting for clean_failed");
            assert!(
                partials(&dst_dir).is_empty(),
                "clean_failed must remove the failed transfer's .nekopart"
            );
            assert_eq!(q.transfers().len(), count_before, "must not requeue");
            assert_eq!(
                q.transfers()
                    .into_iter()
                    .find(|t| t.id == id)
                    .unwrap()
                    .attempt,
                1,
                "failed transfer must not re-run"
            );
            let mut saw_cleaned = false;
            while let Some(e) = ev.try_recv() {
                assert!(
                    !matches!(
                        e,
                        QueueEvent::State {
                            state: TransferState::Running,
                            ..
                        }
                    ),
                    "clean_failed must never start a transfer: {e:?}"
                );
                if matches!(e, QueueEvent::CleanedUp { id: cid } if cid == id) {
                    saw_cleaned = true;
                }
            }
            assert!(saw_cleaned, "expected CleanedUp event for failed transfer");
        })
        .await
        .expect("clean_failed test timed out");
    }
}
