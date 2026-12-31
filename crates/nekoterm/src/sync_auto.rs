//! Pure state machine and helpers for watch-folder automatic sync (`ui.sync_auto_sync`).
//!
//! Runtime orchestration lives in [`crate::window_hub::AppRuntime`] so multiple open windows
//! share one serial sync loop, debounce timer, and remote-file poll timer.

use std::time::{Duration, Instant};

use gpui::{BorrowAppContext, Global};
use nekoterm_store::StoreEvent;
use nekoterm_store::settings::is_exchanged;
use nekoterm_store::sync::SyncPlan;

/// Action label shown on non-modal warning toasts when auto-sync hits a conflict or problem.
pub const OPEN_SYNC_ACTION: &str = "Open Sync to review";

/// Delay after the last synced-eligible local store write before pushing automatically.
pub const LOCAL_DEBOUNCE: Duration = Duration::from_secs(5);

/// Poll interval for watching the remote `.nekosync` file when `ui.sync_auto_sync` is on and
/// secrets are unlocked.
pub const REMOTE_POLL_INTERVAL: Duration = Duration::from_secs(15);

/// Short re-poll delay after the remote file metadata changes once, waiting for a second
/// identical stat before reading (prevents reading half-synced cloud files).
pub const REMOTE_SETTLE_DELAY: Duration = Duration::from_secs(2);

/// Why unattended auto-sync needs user attention before continuing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoSyncAttention {
    VaultLocked,
    /// Nothing is remembered in the storage in use (the first value); the second says whether
    /// the other storage holds it, which is what auto-sync can tell without waking the keychain.
    NoRememberedPassphrase(
        nekoterm_store::secrets::BackendKind,
        nekoterm_store::secrets::SecretLocation,
    ),
    RemoteNotFound,
    WrongPassphrase,
    Tampered,
    Error(String),
}

impl AutoSyncAttention {
    pub fn short_label(&self) -> &'static str {
        match self {
            AutoSyncAttention::VaultLocked => "Secrets locked",
            AutoSyncAttention::NoRememberedPassphrase(_, loc) => {
                use nekoterm_store::secrets::SecretLocation as L;
                match loc {
                    L::OtherStore(_) | L::OtherNotChecked(_) => "Passphrase in other storage",
                    L::Current | L::Nowhere => "No saved passphrase",
                }
            }
            AutoSyncAttention::RemoteNotFound => "Sync file missing",
            AutoSyncAttention::WrongPassphrase => "Wrong sync passphrase",
            AutoSyncAttention::Tampered => "Sync file corrupted",
            AutoSyncAttention::Error(_) => "Sync error",
        }
    }

    pub fn detail(&self) -> String {
        match self {
            AutoSyncAttention::VaultLocked => {
                "Auto-sync paused: unlock your secrets to resume automatic syncing.".into()
            }
            AutoSyncAttention::NoRememberedPassphrase(current, loc) => {
                no_remembered_passphrase_text(*current, *loc, nekoterm_core::platform::keychain_names())
            }
            AutoSyncAttention::RemoteNotFound => {
                "Auto-sync paused: the configured sync file could not be found. Open Sync to create or locate it."
                    .into()
            }
            AutoSyncAttention::WrongPassphrase => {
                "Auto-sync paused: the remembered sync passphrase was rejected by the sync file."
                    .into()
            }
            AutoSyncAttention::Tampered => {
                "Auto-sync paused: the sync file failed integrity verification and was not applied."
                    .into()
            }
            AutoSyncAttention::Error(msg) => format!("Auto-sync paused: {msg}"),
        }
    }

    /// Whether this attention state should raise a one-shot non-modal warning toast.
    pub fn should_toast(&self) -> bool {
        matches!(
            self,
            AutoSyncAttention::RemoteNotFound
                | AutoSyncAttention::WrongPassphrase
                | AutoSyncAttention::Tampered
                | AutoSyncAttention::Error(_)
        )
    }
}

/// The auto-sync line when no sync passphrase is remembered in the storage in use: says where
/// it is when the other storage holds it, so a storage switch is not mistaken for "never saved".
pub fn no_remembered_passphrase_text(
    current: nekoterm_store::secrets::BackendKind,
    loc: nekoterm_store::secrets::SecretLocation,
    n: nekoterm_core::platform::KeychainNames,
) -> String {
    use crate::settings_ui::secrets_where::store_name;
    use nekoterm_store::secrets::SecretLocation as L;
    let here = store_name(current, n);
    match loc {
        L::OtherStore(k) => format!(
            "Auto-sync paused: the remembered sync passphrase is in {}, not in {here}, where saved passwords now go. Move it in Settings > Security, or remember it again in the Sync dialog.",
            store_name(k, n)
        ),
        L::OtherNotChecked(k) => format!(
            "Auto-sync paused: no sync passphrase is remembered in {here}; an earlier one may still be in {}. Look and move it in Settings > Security, or remember it again in the Sync dialog.",
            store_name(k, n)
        ),
        L::Current | L::Nowhere => format!(
            "Auto-sync paused: no sync passphrase is remembered in {here}. Remember it in the Sync dialog to sync automatically."
        ),
    }
}

/// Current user-visible status of watch-folder automatic sync.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum AutoSyncState {
    #[default]
    Idle,
    Syncing,
    Synced {
        revision: u64,
        at_ms: i64,
        /// What the last unattended apply wants remembered (warnings, local deletions); it stays
        /// until the next run replaces the state.
        note: Option<String>,
    },
    /// The Sync window is open somewhere: unattended sync waits for it to close.
    PausedForDialog,
    Conflict {
        remote_revision: u64,
        conflict_count: usize,
    },
    /// Paused: the plan deletes things here, carries risk warnings, or is the first look at the
    /// file. Nothing was applied; the person reviews it in the Sync dialog.
    NeedsReview {
        remote_revision: u64,
        deletes: usize,
        risks: usize,
        pushes: usize,
        first_run: bool,
    },
    NeedsAttention {
        reason: AutoSyncAttention,
    },
}

impl AutoSyncState {
    /// The reason a paused run gives, shared by the toast, the settings line and the badge tooltip.
    fn review_text(deletes: usize, risks: usize, pushes: usize, first_run: bool) -> String {
        let mut parts: Vec<String> = Vec::new();
        if first_run {
            parts.push("this computer has no sync record for this file yet".into());
        }
        if deletes > 0 {
            let s = if deletes == 1 { "" } else { "s" };
            parts.push(format!("{deletes} item{s} would be deleted here"));
        }
        if risks > 0 {
            let s = if risks == 1 { "" } else { "s" };
            parts.push(format!("{risks} risk warning{s}"));
        }
        if pushes > 0 {
            let s = if pushes == 1 { "" } else { "s" };
            parts.push(format!("{pushes} change{s} here not sent yet"));
        }
        parts.join(", ")
    }
}

/// The toast for a paused run (once per revision).
pub fn review_toast_text(
    deletes: usize,
    risks: usize,
    pushes: usize,
    first_run: bool,
    rev: u64,
) -> String {
    format!(
        "Auto-sync paused at revision {rev}: {}. Open Sync to review.",
        AutoSyncState::review_text(deletes, risks, pushes, first_run)
    )
}

/// Visual tone for clickable auto-sync status indicators in the status bar and Settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncBadgeKind {
    Syncing,
    Synced,
    Conflict,
    Attention,
    /// The sync file has a newer revision than this computer applied (`SyncWaiting`).
    UpdatesWaiting,
}

/// Compact badge description shared between the status bar and Settings → Updates and sync → Sync.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncStatusBadge {
    pub kind: SyncBadgeKind,
    pub label: String,
    pub tooltip: String,
}

/// The remote file's (revision, content hash) a check reported.
pub type NoticeStamp = (u64, [u8; 32]);

/// "The sync file has updates this computer has not applied": found by the periodic header check,
/// kept for the whole app (every window shows it) until the updates are applied (the next check
/// finds nothing newer) or the person dismisses it. A dismissal is for that revision of the file:
/// a newer one shows again.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncWaiting {
    seen: Option<NoticeStamp>,
    dismissed: Option<NoticeStamp>,
    /// The newest revision this computer applied (a Sync dialog apply). A check that was already
    /// running in another window may report an older or equal revision afterwards: it is not news.
    applied: Option<u64>,
}

impl SyncWaiting {
    /// A check found updates. True when this is a file not noticed before (the caller may toast
    /// once); the status itself stays either way.
    pub fn note(&mut self, stamp: NoticeStamp) -> bool {
        if self.applied.is_some_and(|a| stamp.0 <= a) {
            return false;
        }
        let new = self.seen != Some(stamp);
        self.seen = Some(stamp);
        new
    }

    /// Nothing newer waits (applied, or the check is off, or the file went): the status goes, and
    /// so does a dismissal, which was for a file that is no longer there.
    pub fn clear(&mut self) {
        self.seen = None;
        self.dismissed = None;
    }

    /// The updates up to `revision` were applied here (the Sync dialog): the status goes at once,
    /// and a check that was already running and reports `revision` or older cannot bring it back.
    pub fn applied(&mut self, revision: u64) {
        self.applied = Some(self.applied.map_or(revision, |a| a.max(revision)));
        if self.seen.is_some_and(|(r, _)| r <= revision) {
            self.clear();
        }
    }

    /// Everything is forgotten (another sync file, or the check was turned off): what was applied
    /// to the old file says nothing about the new one.
    pub fn forget(&mut self) {
        *self = SyncWaiting::default();
    }

    /// "Dismiss": hide the status for the file as it is now. It lasts until the app is restarted
    /// (it is not stored): a restart finds the waiting updates again and says so again.
    pub fn dismiss(&mut self) {
        self.dismissed = self.seen;
    }

    /// The revision waiting, when the status shows.
    pub fn revision(&self) -> Option<u64> {
        match (self.seen, self.dismissed) {
            (Some(s), Some(d)) if s == d => None,
            (Some((rev, _)), _) => Some(rev),
            _ => None,
        }
    }

    pub fn badge(&self) -> Option<SyncStatusBadge> {
        let rev = self.revision()?;
        Some(SyncStatusBadge {
            kind: SyncBadgeKind::UpdatesWaiting,
            label: format!("Sync updates (r{rev})"),
            tooltip: format!(
                "The sync file has updates (revision {rev}) that this computer has not applied. Click to open Sync and review."
            ),
        })
    }

    /// The line for the sync place in Settings; None when nothing waits.
    pub fn settings_line(&self) -> Option<String> {
        self.revision().map(|rev| {
            format!("The sync file has updates (revision {rev}) that have not been applied here.")
        })
    }
}

/// Global gpui snapshot of [`AutoSyncState`] updated by [`crate::window_hub::AppRuntime`].
#[derive(Debug, Clone, Default)]
pub struct SyncAutoGlobal {
    pub state: AutoSyncState,
    /// The last time a sync finished here (automatic or manual), whatever the state is now.
    pub last_synced: Option<LastSynced>,
    /// The state a pause replaced, shown again when the pause ends.
    pub before_pause: Option<AutoSyncState>,
    /// Updates found in the sync file that are not applied yet (all windows show it).
    pub waiting: SyncWaiting,
}

impl Global for SyncAutoGlobal {}

/// What the last finished sync left: its revision, when, and the note an unattended apply kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LastSynced {
    pub revision: u64,
    pub at_ms: i64,
    pub note: Option<String>,
}

impl SyncAutoGlobal {
    /// Change the state. Setting `Synced` also records it as the last finished sync, so the
    /// "Last synced" line reads it in every later state.
    pub fn set_state(&mut self, state: AutoSyncState) {
        if let AutoSyncState::Synced {
            revision,
            at_ms,
            note,
        } = &state
        {
            self.last_synced = Some(LastSynced {
                revision: *revision,
                at_ms: *at_ms,
                note: note.clone(),
            });
        }
        if state == AutoSyncState::PausedForDialog && self.state != AutoSyncState::PausedForDialog {
            // What the pause replaces comes back when it ends; a run in flight does not.
            self.before_pause = match &self.state {
                AutoSyncState::Syncing => None,
                other => Some(other.clone()),
            };
        }
        self.state = state;
    }

    /// A manual sync finished. While a Sync window is open the state stays "paused" (the window is
    /// what is being used); the sync is recorded either way.
    pub fn manual_completed(&mut self, paused_by_dialog: bool, revision: u64, at_ms: i64) {
        if paused_by_dialog {
            // The sync settles whatever the pause replaced.
            self.before_pause = None;
            self.record_synced(revision, at_ms, None);
        } else {
            self.set_state(AutoSyncState::Synced {
                revision,
                at_ms,
                note: None,
            });
        }
    }

    /// Record a finished sync without touching the state (a run whose result arrived late).
    pub fn record_synced(&mut self, revision: u64, at_ms: i64, note: Option<String>) {
        self.last_synced = Some(LastSynced {
            revision,
            at_ms,
            note,
        });
    }

    /// The state when a pause ends: the one the pause replaced (a conflict or a review stays
    /// visible), or `fallback`.
    pub fn pause_ended(&mut self, fallback: AutoSyncState) -> AutoSyncState {
        self.before_pause.take().unwrap_or(fallback)
    }

    /// The state after a run that found nothing to do at `revision`: the note of the last apply
    /// at the same revision is still true, so it stays.
    pub fn up_to_date_state(&self, revision: u64, at_ms: i64) -> AutoSyncState {
        let note = self
            .last_synced
            .as_ref()
            .filter(|l| l.revision == revision)
            .and_then(|l| l.note.clone());
        AutoSyncState::Synced {
            revision,
            at_ms,
            note,
        }
    }

    /// Clear cached sync summary and pre-pause state when the configured sync path changes.
    pub fn reset_for_path_change(&mut self) {
        self.last_synced = None;
        self.before_pause = None;
    }

    /// The state to show again when a run's result was dropped: the last sync as it was (its own
    /// time and note) when it is the recorded revision.
    pub fn restored_state(&self, recorded: Option<u64>, now_ms: i64) -> AutoSyncState {
        match recorded {
            Some(revision) => match self.last_synced.as_ref().filter(|l| l.revision == revision) {
                Some(l) => AutoSyncState::Synced {
                    revision,
                    at_ms: l.at_ms,
                    note: l.note.clone(),
                },
                None => AutoSyncState::Synced {
                    revision,
                    at_ms: now_ms,
                    note: None,
                },
            },
            None => AutoSyncState::Idle,
        }
    }
}

/// Whether an applied run's note is news: it is not when the last finished sync left the same
/// one.
pub fn note_is_news(prev: Option<&LastSynced>, note: &Option<String>) -> bool {
    note.is_some() && prev.is_none_or(|l| l.note != *note)
}

/// Whether a reconcile starts a run: when asked to, and also when it ends the "paused while the
/// Sync window is open" state (a run is due after the window closes, however it closed).
pub fn run_after_reconcile(run_initial: bool, was_paused: bool) -> bool {
    run_initial || was_paused
}

/// The warning for a failed shortcut-approval clean-up after an unattended pull. The cause stays
/// out of it.
pub fn prune_warning<T>(res: &Result<T, nekoterm_store::Error>) -> Option<String> {
    res.is_err().then(|| {
        "Shortcut approvals could not be cleaned up after the automatic pull; \
         approvals for removed shortcuts may remain until the next sync."
            .to_string()
    })
}
/// Change the app-wide "updates waiting" status. Observers (every window's status bar, Settings)
/// are told only when it really changed. Returns what `f` returned.
pub fn update_waiting<R>(cx: &mut gpui::App, f: impl FnOnce(&mut SyncWaiting) -> R) -> R {
    let mut w = cx
        .try_global::<SyncAutoGlobal>()
        .map(|g| g.waiting.clone())
        .unwrap_or_default();
    let before = w.clone();
    let r = f(&mut w);
    if w != before {
        if cx.try_global::<SyncAutoGlobal>().is_none() {
            cx.set_global(SyncAutoGlobal::default());
        }
        cx.update_global::<SyncAutoGlobal, _>(|g, _| g.waiting = w);
    }
    r
}

/// Result of comparing a freshly observed remote `(len, modified_ms)` metadata stamp against the
/// guard's previous observations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteChange {
    Unchanged,
    Settling,
    Ready,
}

/// Decision produced for a prepared [`SyncPlan`] in unattended auto-sync mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoDecision {
    UpToDate,
    Apply,
    Conflict {
        count: usize,
        remote_revision: u64,
    },
    /// The plan would delete something here or carries a risk warning, or this computer has no
    /// baseline for the file yet: the manual dialog asks about these, so unattended sync does not
    /// apply them. It stops like a conflict until the person opens Sync.
    NeedsReview {
        deletes: usize,
        risks: usize,
        pushes: usize,
        first_run: bool,
        remote_revision: u64,
    },
    NeedsInitialSync,
}

/// Path, start sequence and revision (None for a conflict) of the newest recorded completion.
pub type SyncedRevision = (String, u64, Option<u64>);

/// Mutable runtime guard coordinating debounce, 2-poll remote metadata stability, dialog pause,
/// toast deduplication, and stale-task generation cancellation.
#[derive(Debug, Default)]
pub struct AutoSyncGuard {
    pub generation: u64,
    pub paused_by_dialog: bool,
    /// True from the moment a background worker is spawned until its completion callback runs.
    /// Tied to the worker's lifetime, never to the generation: bumping the generation discards the
    /// worker's UI effects but the worker is still inside `apply_sync` until it finishes.
    pub worker_running: bool,
    pub pending_rerun: bool,
    pub last_notified_conflict_rev: Option<u64>,
    pub last_notified_review_rev: Option<u64>,
    pub last_notified_attention: Option<AutoSyncAttention>,
    pub last_synced_path: Option<String>,
    pub last_remote_stamp: Option<(u64, Option<i128>)>,
    pub pending_stamp: Option<(u64, Option<i128>)>,
    pub local_dirty_since: Option<Instant>,
    /// Newest recorded completion (by run start order). Lets [`Self::accept_completion`] drop a
    /// completion that arrives after the completion of a run that started later.
    pub last_synced_revision: Option<SyncedRevision>,
    /// Start sequence counter, see [`Self::start_run`].
    pub run_seq: u64,
}

pub fn same_sync_path_str(a: &str, b: &str) -> bool {
    let a = a.trim();
    let b = b.trim();
    if cfg!(windows) {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

impl AutoSyncGuard {
    /// Mark a worker as started and return the epoch its result must match to count as current.
    pub fn begin_worker(&mut self) -> u64 {
        self.worker_running = true;
        self.generation
    }

    /// Mark the worker finished (called for current and stale results alike). Returns whether its
    /// result is still current, i.e. whether its UI effects may be applied.
    pub fn finish_worker(&mut self, epoch: u64) -> bool {
        self.worker_running = false;
        self.generation == epoch
    }

    /// Increment generation so any in-flight background task result is discarded on arrival.
    /// A running worker is not affected: see `worker_running`.
    pub fn bump_generation(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.pending_rerun = false;
        self.pending_stamp = None;
        self.local_dirty_since = None;
        self.generation
    }

    /// Clear tracked remote/notification state when the configured sync path or toggle resets.
    pub fn reset_path_tracking(&mut self) -> u64 {
        self.last_synced_path = None;
        self.last_remote_stamp = None;
        self.last_synced_revision = None;
        self.last_notified_conflict_rev = None;
        self.last_notified_review_rev = None;
        self.last_notified_attention = None;
        self.bump_generation()
    }

    /// Record a freshly written or confirmed remote stamp so the next poll treats it as unchanged.
    pub fn mark_remote_synced(&mut self, stamp: (u64, Option<i128>)) {
        self.last_remote_stamp = Some(stamp);
        self.pending_stamp = None;
    }

    /// Record both the synced path and optional stamp after a manual or automatic sync completes.
    pub fn mark_remote_synced_for_path(&mut self, path: &str, stamp: Option<(u64, Option<i128>)>) {
        let trimmed = path.trim();
        if !trimmed.is_empty() {
            self.last_synced_path = Some(trimmed.to_string());
        }
        if let Some(st) = stamp {
            self.mark_remote_synced(st);
        }
    }

    /// Start a sync run (manual or automatic) and return its start sequence number. Runs are
    /// ordered by when they started, not by revision or remote mtime.
    pub fn start_run(&mut self) -> u64 {
        self.run_seq = self.run_seq.wrapping_add(1);
        self.run_seq
    }

    /// Decide whether the completion of run `seq` for `path` may update the tracked state, and
    /// record it when so.
    ///
    /// Two syncs to the same file can finish out of order (their applies are serialised by the
    /// store, their completions are not). A completion is stale, and must be ignored, only when a
    /// run that started later has already completed for the same path. Order is by run start, not
    /// by revision or remote mtime, so a recreated file or a restored backup (lower revision,
    /// older mtime) is accepted when its run started later. Every kind of completion (synced,
    /// up to date, conflict) is recorded; a conflict records no revision.
    pub fn accept_completion(&mut self, path: &str, seq: u64, revision: Option<u64>) -> bool {
        if let Some((p, rec_seq, _)) = &self.last_synced_revision
            && same_sync_path_str(p, path)
            && seq < *rec_seq
        {
            return false;
        }
        self.last_synced_revision = Some((path.trim().to_string(), seq, revision));
        true
    }

    /// Revision of the newest recorded completion (None when it was a conflict or none yet).
    pub fn recorded_revision(&self) -> Option<u64> {
        self.last_synced_revision.as_ref().and_then(|r| r.2)
    }

    /// Revision of the newest recorded completion for `path` (None when it was for another path,
    /// was a conflict, or none yet).
    pub fn recorded_revision_for(&self, path: &str) -> Option<u64> {
        self.last_synced_revision
            .as_ref()
            .filter(|r| same_sync_path_str(&r.0, path))
            .and_then(|r| r.2)
    }

    /// True when changing the configured sync path to `new_path` requires resetting remote
    /// stamp tracking (false when `new_path` matches the path we just synced manually/auto).
    pub fn should_reset_path_tracking(&self, new_path: &str) -> bool {
        match self.last_synced_path.as_deref() {
            Some(prev) => !same_sync_path_str(prev, new_path),
            None => true,
        }
    }

    /// Require two consecutive identical `(len, modified_ms)` polls before declaring a changed
    /// remote sync file ready to read, preventing partial reads while a cloud client uploads.
    pub fn observe_remote_stamp(&mut self, stamp: (u64, Option<i128>)) -> RemoteChange {
        if self.last_remote_stamp == Some(stamp) {
            self.pending_stamp = None;
            return RemoteChange::Unchanged;
        }
        if self.pending_stamp == Some(stamp) {
            self.pending_stamp = None;
            self.last_remote_stamp = Some(stamp);
            return RemoteChange::Ready;
        }
        self.pending_stamp = Some(stamp);
        RemoteChange::Settling
    }

    /// Mark local store dirty at `now` for debounced push.
    pub fn mark_local_dirty(&mut self, now: Instant) {
        self.local_dirty_since = Some(now);
    }

    /// True when local edits have been idle for at least [`LOCAL_DEBOUNCE`].
    pub fn should_flush_local_dirty(&self, now: Instant) -> bool {
        self.local_dirty_since
            .is_some_and(|t| now.saturating_duration_since(t) >= LOCAL_DEBOUNCE)
    }

    /// Return `true` once per distinct remote conflict revision.
    pub fn take_conflict_toast_needed(&mut self, remote_revision: u64) -> bool {
        if self.last_notified_conflict_rev == Some(remote_revision) {
            return false;
        }
        self.last_notified_conflict_rev = Some(remote_revision);
        true
    }

    /// Return `true` the first time a paused run for this remote revision is seen.
    pub fn take_review_toast_needed(&mut self, remote_revision: u64) -> bool {
        if self.last_notified_review_rev == Some(remote_revision) {
            return false;
        }
        self.last_notified_review_rev = Some(remote_revision);
        true
    }

    /// Return `true` once per actionable [`AutoSyncAttention`] transition.
    pub fn take_attention_toast_needed(&mut self, reason: &AutoSyncAttention) -> bool {
        if !reason.should_toast() {
            return false;
        }
        if self.last_notified_attention.as_ref() == Some(reason) {
            return false;
        }
        self.last_notified_attention = Some(reason.clone());
        true
    }

    /// Clear prior conflict/attention toast deduplication after a clean sync.
    pub fn clear_notifications(&mut self) {
        self.last_notified_conflict_rev = None;
        self.last_notified_review_rev = None;
        self.last_notified_attention = None;
    }
}

/// The lasting note for an unattended apply: warnings and local deletions the person should know
/// about. `None` when the run was clean.
pub fn applied_note(o: &nekoterm_store::sync::SyncOutcome, key_notes: &[String]) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if o.deleted_local > 0 {
        let s = if o.deleted_local == 1 { "" } else { "s" };
        parts.push(format!("{} item{s} deleted here", o.deleted_local));
    }
    if let Some(first) = o.warnings.first() {
        let n = o.warnings.len();
        let s = if n == 1 { "" } else { "s" };
        if n == 1 {
            parts.push(format!("{n} warning{s}: {first}"));
        } else {
            parts.push(format!("{n} warning{s}, the first: {first}"));
        }
    }
    if let Some(first) = key_notes.first() {
        let n = key_notes.len();
        let s = if n == 1 { "" } else { "s" };
        parts.push(format!("{n} shortcut note{s}, the first: {first}"));
    }
    (!parts.is_empty()).then(|| parts.join("; "))
}

/// The caption under the automatic sync switch.
pub const AUTO_SYNC_CAPTION: &str = "Requires a remembered passphrase and unlocked secrets; pauses to review conflicts, deletions and warnings. Saved passwords are not included (use the Sync window).";

/// After an unattended pull: drop shortcut approvals whose binding is gone, as the Sync window
/// does after an apply. A failed write is added to the outcome's warnings.
pub fn prune_shortcut_trust_after_pull(
    store: &nekoterm_store::Store,
    outcome: &mut nekoterm_store::sync::SyncOutcome,
) {
    let res = store.update_settings(|st| {
        crate::binding_trust::apply(st, &[]);
    });
    if let Some(w) = prune_warning(&res) {
        outcome.warnings.push(w);
    }
}

/// Whether unattended auto-sync is eligible to run right now.
pub fn should_auto_sync(
    enabled: bool,
    path_nonempty: bool,
    is_temporary: bool,
    dialog_open: bool,
    vault_unlocked: bool,
    in_flight: bool,
    manual_apply_in_flight: usize,
) -> bool {
    enabled
        && path_nonempty
        && !is_temporary
        && !dialog_open
        && vault_unlocked
        && !in_flight
        && manual_apply_in_flight == 0
}

/// Disables unattended background sync under `NEKOTERM_DATA_DIR` (used by isolated E2E runs).
pub fn env_blocks_auto_sync() -> bool {
    std::env::var_os("NEKOTERM_DATA_DIR").is_some()
}

/// Decide what unattended auto-sync should do with a prepared [`SyncPlan`].
///
/// Auto-sync never creates a brand-new `.nekosync` file (`allow_create_new == false` when no
/// remote file exists yet), never silently overwrites any conflict, and never applies what the
/// manual dialog gates: local deletions, risk warnings, or a first look at a file this computer
/// has no baseline for ([`AutoDecision::NeedsReview`]).
pub fn decide_auto_apply(plan: &SyncPlan, allow_create_new: bool) -> AutoDecision {
    if plan.remote_header.is_none() && !allow_create_new {
        return AutoDecision::NeedsInitialSync;
    }
    if !plan.conflicts.is_empty() {
        return AutoDecision::Conflict {
            count: plan.conflicts.len(),
            remote_revision: plan.remote_header.as_ref().map_or(0, |h| h.revision),
        };
    }
    if !plan.has_changes() {
        return AutoDecision::UpToDate;
    }
    // The manual dialog asks before deletions here and risk warnings, and the first look at a
    // file this computer has no baseline for is a person's decision too. A first run whose data
    // is identical on both sides is `UpToDate` above (nothing to apply), so an in-sync first
    // run does not pause on every poll.
    let first_run = plan.remote_header.is_some() && plan.baseline_revision == 0;
    if first_run || plan.is_dangerous() {
        return AutoDecision::NeedsReview {
            deletes: plan.delete_local_count(),
            risks: plan.risk_warnings.len(),
            // What this computer would send waits too: the pause is for the whole run.
            pushes: plan.push_count(),
            first_run,
            remote_revision: plan.remote_header.as_ref().map_or(0, |h| h.revision),
        };
    }
    AutoDecision::Apply
}

/// Whether a [`StoreEvent`] modifies synced data and should schedule a debounced auto-push.
///
/// Machine-local settings (such as `ui.sync_auto_sync`, `ui.sync_path`, or `last_run_version`)
/// return `false` so updating local UI or sync state never causes a push loop.
pub fn store_event_triggers_sync(ev: &StoreEvent) -> bool {
    match ev {
        StoreEvent::Bookmarks
        | StoreEvent::Groups
        | StoreEvent::Profiles
        | StoreEvent::Themes
        | StoreEvent::QuickCommands
        | StoreEvent::Layouts
        | StoreEvent::PinnedPathsChanged => true,
        StoreEvent::TransferLedgerChanged => false,
        StoreEvent::Settings(keys) => keys.iter().any(|k| is_exchanged(k)),
    }
}

/// Human-readable one-line summary for Settings → Updates and sync → Sync.
pub fn format_auto_sync_status(
    state: &AutoSyncState,
    enabled: bool,
    path_nonempty: bool,
    env_blocked: bool,
) -> String {
    if !path_nonempty {
        return "Choose a sync file before enabling automatic sync.".into();
    }
    if !enabled {
        return "Automatic sync is off.".into();
    }
    if env_blocked {
        return "Paused while NEKOTERM_DATA_DIR is set (manual Sync still works).".into();
    }
    match state {
        AutoSyncState::Idle => "Watching for local and remote changes.".into(),
        AutoSyncState::Syncing => "Syncing in background…".into(),
        AutoSyncState::Synced { revision, note, .. } => match note {
            Some(n) => format!("Auto-sync up to date (rev {revision}). Note: {n}."),
            None => format!("Auto-sync up to date (rev {revision})."),
        },
        AutoSyncState::PausedForDialog => "Paused while the Sync window is open.".into(),
        AutoSyncState::Conflict {
            remote_revision,
            conflict_count,
        } => {
            let s = if *conflict_count == 1 { "" } else { "s" };
            format!(
                "Paused on {conflict_count} conflict{s} (rev {remote_revision}) — open Sync to review."
            )
        }
        AutoSyncState::NeedsReview {
            remote_revision,
            deletes,
            risks,
            pushes,
            first_run,
        } => format!(
            "Paused at revision {remote_revision}: {}. Open Sync to review.",
            AutoSyncState::review_text(*deletes, *risks, *pushes, *first_run)
        ),
        AutoSyncState::NeedsAttention { reason } => reason.detail(),
    }
}

/// Compact badge shown in the status bar and Settings when auto-sync has something noteworthy
/// (or is enabled).
pub fn status_badge(
    state: &AutoSyncState,
    enabled: bool,
    path_nonempty: bool,
) -> Option<SyncStatusBadge> {
    if !enabled || !path_nonempty {
        return None;
    }
    match state {
        AutoSyncState::Idle => None,
        AutoSyncState::Syncing => Some(SyncStatusBadge {
            kind: SyncBadgeKind::Syncing,
            label: "Syncing…".into(),
            tooltip: "Automatic sync is in progress. Click to open Sync.".into(),
        }),
        AutoSyncState::PausedForDialog => Some(SyncStatusBadge {
            kind: SyncBadgeKind::Attention,
            label: "Sync paused".into(),
            tooltip:
                "Automatic sync waits while the Sync window is open and resumes when it closes."
                    .into(),
        }),
        AutoSyncState::Synced {
            revision,
            note: Some(n),
            ..
        } => Some(SyncStatusBadge {
            kind: SyncBadgeKind::Attention,
            label: format!("Synced r{revision} (note)"),
            tooltip: format!(
                "Sync file is up to date at revision {revision}. Note: {n}. Click to open Sync."
            ),
        }),
        AutoSyncState::Synced { revision, .. } => Some(SyncStatusBadge {
            kind: SyncBadgeKind::Synced,
            label: format!("Synced r{revision}"),
            tooltip: format!("Sync file is up to date at revision {revision}. Click to open Sync."),
        }),
        AutoSyncState::Conflict {
            remote_revision,
            conflict_count,
        } => {
            let s = if *conflict_count == 1 { "" } else { "s" };
            Some(SyncStatusBadge {
                kind: SyncBadgeKind::Conflict,
                label: format!("Sync conflict ({conflict_count})"),
                tooltip: format!(
                    "Automatic sync paused on {conflict_count} conflict{s} at revision {remote_revision}. Click to review."
                ),
            })
        }
        AutoSyncState::NeedsReview {
            remote_revision,
            deletes,
            risks,
            pushes,
            first_run,
        } => Some(SyncStatusBadge {
            kind: SyncBadgeKind::Attention,
            label: "Needs review".into(),
            tooltip: format!(
                "Automatic sync paused at revision {remote_revision}: {}. Click to open Sync and review.",
                AutoSyncState::review_text(*deletes, *risks, *pushes, *first_run)
            ),
        }),
        AutoSyncState::NeedsAttention { reason } => Some(SyncStatusBadge {
            kind: SyncBadgeKind::Attention,
            label: reason.short_label().into(),
            tooltip: format!("{} Click to open Sync.", reason.detail()),
        }),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn auto_sync_says_where_a_passphrase_left_by_a_switch_is() {
        use nekoterm_core::platform::KeychainNames;
        use nekoterm_store::secrets::{BackendKind as K, SecretLocation as L};
        const WIN: KeychainNames = KeychainNames {
            store: "Windows Credential Manager",
            protection: "your Windows sign-in",
            may_ask_unlock: false,
        };
        let found = no_remembered_passphrase_text(K::Vault, L::OtherStore(K::Keychain), WIN);
        assert!(
            found.contains("is in Windows Credential Manager, not in the encrypted vault"),
            "{found}"
        );
        assert!(found.contains("Settings > Security"), "{found}");
        let maybe = no_remembered_passphrase_text(K::Vault, L::OtherNotChecked(K::Keychain), WIN);
        assert!(
            maybe.contains("may still be in Windows Credential Manager"),
            "{maybe}"
        );
        let never = no_remembered_passphrase_text(K::Vault, L::Nowhere, WIN);
        assert!(
            never.contains("no sync passphrase is remembered in the encrypted vault"),
            "{never}"
        );
        assert!(!never.contains("Settings > Security"), "{never}");
        assert_eq!(
            AutoSyncAttention::NoRememberedPassphrase(K::Vault, L::OtherStore(K::Keychain))
                .short_label(),
            "Passphrase in other storage"
        );
        assert_eq!(
            AutoSyncAttention::NoRememberedPassphrase(K::Vault, L::Nowhere).short_label(),
            "No saved passphrase"
        );
    }

    use super::*;
    use nekoterm_store::Store;
    use nekoterm_store::crypto::KdfParams;
    use nekoterm_store::model::Bookmark;
    use nekoterm_store::quick_commands::QuickCommandInput;
    use nekoterm_store::settings::{AppSettings, SecretBackendChoice};
    use nekoterm_store::sync::{ConflictChoice, SyncOptions, apply_sync, prepare_sync};

    const WEAK: KdfParams = KdfParams::weak_for_tests();

    /// `prepare_sync` without secrets; panics on error.
    fn prep(
        store: &Store,
        file: &std::path::Path,
        dir: &std::path::Path,
        pass: &str,
    ) -> nekoterm_store::sync::SyncPlan {
        let opts = SyncOptions {
            sync_path: file,
            state_dir: dir,
            passphrase: pass,
            include_secrets: false,
            secret_store: None,
            kdf: WEAK,
        };
        prepare_sync(store, &opts).unwrap()
    }

    #[test]
    fn should_auto_sync_checks_every_precondition() {
        assert!(should_auto_sync(true, true, false, false, true, false, 0));
        assert!(!should_auto_sync(false, true, false, false, true, false, 0));
        assert!(!should_auto_sync(true, false, false, false, true, false, 0));
        assert!(!should_auto_sync(true, true, true, false, true, false, 0));
        assert!(!should_auto_sync(true, true, false, true, true, false, 0));
        assert!(!should_auto_sync(true, true, false, false, false, false, 0));
        assert!(!should_auto_sync(true, true, false, false, true, true, 0));
        assert!(!should_auto_sync(true, true, false, false, true, false, 1));
    }

    #[test]
    fn mark_remote_synced_for_path_suppresses_redundant_path_reset() {
        let mut g = AutoSyncGuard::default();
        assert!(g.should_reset_path_tracking("/sync/one.nekosync"));
        g.mark_remote_synced_for_path("/sync/one.nekosync", Some((42, Some(1000))));
        let seq = g.start_run();
        assert!(g.accept_completion("/sync/one.nekosync", seq, Some(7)));
        assert_eq!(g.recorded_revision(), Some(7));
        assert_eq!(g.recorded_revision_for("  /sync/one.nekosync  "), Some(7));
        assert_eq!(g.recorded_revision_for("/sync/two.nekosync"), None);
        assert!(!g.should_reset_path_tracking("  /sync/one.nekosync  "));
        assert!(g.should_reset_path_tracking("/sync/two.nekosync"));
        g.reset_path_tracking();
        assert!(g.last_synced_path.is_none());
        assert_eq!(g.recorded_revision(), None);
        assert_eq!(g.recorded_revision_for("/sync/one.nekosync"), None);
        assert!(g.should_reset_path_tracking("/sync/one.nekosync"));
    }

    #[test]
    fn completion_of_an_earlier_started_run_is_ignored() {
        let mut g = AutoSyncGuard::default();
        let p = "/sync/one.nekosync";
        let a = g.start_run();
        let b = g.start_run();
        assert!(g.accept_completion(p, b, Some(6)));
        assert!(!g.accept_completion(p, a, Some(5)));
        assert_eq!(g.recorded_revision(), Some(6));
        assert!(g.accept_completion(p, b, Some(6)));
    }

    #[test]
    fn a_conflict_completion_counts_as_the_newest() {
        let mut g = AutoSyncGuard::default();
        let p = "/sync/one.nekosync";
        let a = g.start_run();
        let b = g.start_run();
        assert!(g.accept_completion(p, b, None));
        assert!(!g.accept_completion(p, a, Some(5)));
        assert_eq!(g.recorded_revision(), None);
    }

    #[test]
    fn a_later_run_with_a_lower_revision_is_accepted() {
        // Recreated file or restored backup: revision and mtime may go down, run order does not.
        let mut g = AutoSyncGuard::default();
        let p = "/sync/one.nekosync";
        let a = g.start_run();
        assert!(g.accept_completion(p, a, Some(9)));
        let b = g.start_run();
        assert!(g.accept_completion(p, b, Some(1)));
        assert_eq!(g.recorded_revision(), Some(1));
    }

    #[test]
    fn completions_for_other_paths_are_independent() {
        let mut g = AutoSyncGuard::default();
        let a = g.start_run();
        let b = g.start_run();
        assert!(g.accept_completion("/a.nekosync", b, Some(9)));
        assert!(g.accept_completion("/b.nekosync", a, Some(1)));
        // The record moved to /b; an in-flight run for /a that started later is judged against it.
        assert!(g.accept_completion("/a.nekosync", b, Some(9)));
    }

    #[test]
    fn format_auto_sync_status_reports_env_block_honestly() {
        let msg = format_auto_sync_status(&AutoSyncState::Idle, true, true, true);
        assert!(msg.contains("NEKOTERM_DATA_DIR"));
        assert_eq!(
            format_auto_sync_status(&AutoSyncState::Idle, true, true, false),
            "Watching for local and remote changes."
        );
    }

    #[test]
    fn observe_remote_stamp_requires_two_identical_polls_before_ready() {
        let mut g = AutoSyncGuard::default();
        let s1 = (100, Some(1_000));
        let s2 = (200, Some(2_000));

        // First sighting -> settling, not ready yet.
        assert_eq!(g.observe_remote_stamp(s1), RemoteChange::Settling);
        // Changed mid-sync -> resets settling to new stamp.
        assert_eq!(g.observe_remote_stamp(s2), RemoteChange::Settling);
        // Second consecutive identical stamp -> Ready.
        assert_eq!(g.observe_remote_stamp(s2), RemoteChange::Ready);
        // Subsequent identical stamp -> Unchanged.
        assert_eq!(g.observe_remote_stamp(s2), RemoteChange::Unchanged);

        // If cloud file reverts back to s1 transiently before s2 is matched, it settles again.
        assert_eq!(g.observe_remote_stamp(s1), RemoteChange::Settling);
        // Reverting back to last_remote_stamp cancels pending change.
        assert_eq!(g.observe_remote_stamp(s2), RemoteChange::Unchanged);
        assert!(g.pending_stamp.is_none());
    }

    #[test]
    fn store_event_triggers_sync_skips_machine_local_settings_and_accepts_portable_data() {
        assert!(store_event_triggers_sync(&StoreEvent::Bookmarks));
        assert!(store_event_triggers_sync(&StoreEvent::Groups));
        assert!(store_event_triggers_sync(&StoreEvent::Profiles));
        assert!(store_event_triggers_sync(&StoreEvent::Themes));
        assert!(store_event_triggers_sync(&StoreEvent::QuickCommands));
        assert!(store_event_triggers_sync(&StoreEvent::Layouts));
        assert!(store_event_triggers_sync(&StoreEvent::PinnedPathsChanged));
        assert!(!store_event_triggers_sync(
            &StoreEvent::TransferLedgerChanged
        ));

        assert!(!store_event_triggers_sync(&StoreEvent::Settings(vec![])));
        assert!(!store_event_triggers_sync(&StoreEvent::Settings(vec![
            "ui.sync_auto_sync".into(),
            "ui.sync_path".into(),
            "ui.sync_auto_check".into(),
            "last_run_version".into(),
            "ui.welcome_shown".into(),
        ])));
        assert!(store_event_triggers_sync(&StoreEvent::Settings(vec![
            "ui.sync_auto_sync".into(),
            "cursor_blink".into(),
        ])));
    }

    #[test]
    fn guard_debounce_generation_and_toast_deduplication() {
        let mut g = AutoSyncGuard::default();
        let t0 = Instant::now();
        g.worker_running = true;
        g.mark_local_dirty(t0);
        assert!(!g.should_flush_local_dirty(t0 + Duration::from_secs(4)));
        assert!(g.should_flush_local_dirty(t0 + Duration::from_secs(5)));

        let gen1 = g.bump_generation();
        assert_eq!(gen1, 1);
        assert!(g.worker_running, "worker survives the bump");
        assert!(g.local_dirty_since.is_none());

        assert!(g.take_conflict_toast_needed(7));
        assert!(!g.take_conflict_toast_needed(7));
        assert!(g.take_conflict_toast_needed(8));

        assert!(!g.take_attention_toast_needed(&AutoSyncAttention::VaultLocked));
        assert!(g.take_attention_toast_needed(&AutoSyncAttention::WrongPassphrase));
        assert!(!g.take_attention_toast_needed(&AutoSyncAttention::WrongPassphrase));
        g.clear_notifications();
        assert!(g.take_attention_toast_needed(&AutoSyncAttention::WrongPassphrase));
    }

    #[test]
    fn bump_generation_keeps_worker_alive_and_stale_finish_is_reported() {
        let mut g = AutoSyncGuard::default();
        let epoch = g.begin_worker();
        g.bump_generation();
        // A dialog or manual sync discards the result's effects, but the worker is still inside
        // `apply_sync`: no second run may start and the worker must still be accounted for.
        assert!(
            g.worker_running,
            "bump_generation must not forget a live worker"
        );
        assert!(!should_auto_sync(
            true,
            true,
            false,
            false,
            true,
            g.worker_running,
            0
        ));
        assert!(!g.finish_worker(epoch), "result is stale");
        assert!(!g.worker_running);

        let epoch = g.begin_worker();
        assert!(g.finish_worker(epoch), "no bump: result is current");
    }

    #[test]
    fn decide_auto_apply_never_creates_remote_unattended_or_overwrites_conflicts() {
        let store_a = Store::open_in_memory().unwrap();
        let store_b = Store::open_in_memory().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let dir_a = tmp.path().join("a");
        let dir_b = tmp.path().join("b");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        let sync_file = tmp.path().join("auto.nekosync");

        store_a
            .create_bookmark(Bookmark::ssh("Local One", "local-1.example", "user"))
            .unwrap();

        // Non-existent remote file refuses unattended creation when allow_create_new == false.
        let p_missing = prep(&store_a, &sync_file, &dir_a, "pw");
        assert_eq!(
            decide_auto_apply(&p_missing, false),
            AutoDecision::NeedsInitialSync
        );
        assert_eq!(decide_auto_apply(&p_missing, true), AutoDecision::Apply);

        // Initialize remote from A, pull onto B cleanly.
        apply_sync(&store_a, &p_missing, "pw", None, None).unwrap();
        let p_b1 = prep(&store_b, &sync_file, &dir_b, "pw");
        assert!(matches!(
            decide_auto_apply(&p_b1, false),
            AutoDecision::NeedsReview {
                first_run: true,
                ..
            }
        ));
        apply_sync(&store_b, &p_b1, "pw", None, None).unwrap();

        // Idle re-check -> UpToDate.
        let p_b_idle = prep(&store_b, &sync_file, &dir_b, "pw");
        assert_eq!(decide_auto_apply(&p_b_idle, false), AutoDecision::UpToDate);

        // Diverge same setting on A and B -> Conflict, never Apply!
        store_a.update_settings(|s| s.cursor_blink = true).unwrap();
        let p_a2 = prep(&store_a, &sync_file, &dir_a, "pw");
        apply_sync(&store_a, &p_a2, "pw", None, None).unwrap();
        store_b.update_settings(|s| s.font_size = 18.0).unwrap();
        store_b.update_settings(|s| s.cursor_blink = false).unwrap();
        // Force a real conflict by toggling font_size differently on A too.
        store_a.update_settings(|s| s.font_size = 20.0).unwrap();
        let p_a3 = prep(&store_a, &sync_file, &dir_a, "pw");
        let mut p_a3 = p_a3;
        for c in &mut p_a3.conflicts {
            c.resolution = ConflictChoice::KeepLocal;
        }
        apply_sync(&store_a, &p_a3, "pw", None, None).unwrap();

        let p_b_conf = prep(&store_b, &sync_file, &dir_b, "pw");
        assert!(matches!(
            decide_auto_apply(&p_b_conf, false),
            AutoDecision::Conflict { count, .. } if count >= 1
        ));
    }

    #[test]
    fn auto_sync_pauses_for_delete_local_and_risk_warnings() {
        use nekoterm_store::model::{Proxy, Session};
        let store_a = Store::open_in_memory().unwrap();
        let store_b = Store::open_in_memory().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let dir_a = tmp.path().join("a");
        let dir_b = tmp.path().join("b");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        let sync_file = tmp.path().join("review.nekosync");

        let bm = store_a
            .create_bookmark(Bookmark::ssh("Shared", "shared.example", "user"))
            .unwrap();
        let p = prep(&store_a, &sync_file, &dir_a, "pw");
        apply_sync(&store_a, &p, "pw", None, None).unwrap();
        // B's first pull is reviewed by hand (see the first-run test), then both have a baseline.
        let p = prep(&store_b, &sync_file, &dir_b, "pw");
        apply_sync(&store_b, &p, "pw", None, None).unwrap();
        assert_eq!(
            decide_auto_apply(&prep(&store_b, &sync_file, &dir_b, "pw"), false),
            AutoDecision::UpToDate
        );

        // A local-only edit with a baseline is still applied unattended (a plain push).
        store_b
            .create_bookmark(Bookmark::ssh("Only here", "only.example", "user"))
            .unwrap();
        let p_local = prep(&store_b, &sync_file, &dir_b, "pw");
        assert!(p_local.baseline_revision > 0);
        assert_eq!(p_local.push_count(), 1);
        assert_eq!(decide_auto_apply(&p_local, false), AutoDecision::Apply);

        // A deletes the bookmark and pushes: on B that is a DeleteLocal, and B's own change
        // waits with it (the whole run pauses).
        store_a.delete_bookmark(&bm.id).unwrap();
        let p = prep(&store_a, &sync_file, &dir_a, "pw");
        apply_sync(&store_a, &p, "pw", None, None).unwrap();
        let p_del = prep(&store_b, &sync_file, &dir_b, "pw");
        assert!(p_del.baseline_revision > 0);
        assert_eq!(p_del.delete_local_count(), 1);
        assert!(matches!(
            decide_auto_apply(&p_del, false),
            AutoDecision::NeedsReview {
                deletes: 1,
                pushes: 1,
                first_run: false,
                ..
            }
        ));
        apply_sync(&store_b, &p_del, "pw", None, None).unwrap();

        // A adds a bookmark with a ProxyCommand: a risk warning, not a deletion.
        let mut risky = Bookmark::ssh("Jump", "target.example", "ops");
        if let Session::Ssh(ref mut s) = risky.session {
            s.proxy = Some(Proxy::Command {
                command: "nc -X 5 %h %p".into(),
            });
        }
        store_a.create_bookmark(risky).unwrap();
        let p = prep(&store_a, &sync_file, &dir_a, "pw");
        apply_sync(&store_a, &p, "pw", None, None).unwrap();
        let p_risk = prep(&store_b, &sync_file, &dir_b, "pw");
        assert!(p_risk.baseline_revision > 0);
        assert!(!p_risk.risk_warnings.is_empty());
        assert!(matches!(
            decide_auto_apply(&p_risk, false),
            AutoDecision::NeedsReview {
                deletes: 0,
                risks,
                first_run: false,
                ..
            } if risks >= 1
        ));
    }

    #[test]
    fn first_run_on_a_new_path_never_applies_unattended() {
        let store_a = Store::open_in_memory().unwrap();
        let store_b = Store::open_in_memory().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let dir_a = tmp.path().join("a");
        let dir_b = tmp.path().join("b");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        let sync_file = tmp.path().join("first.nekosync");
        store_a
            .create_bookmark(Bookmark::ssh("Plain", "plain.example", "user"))
            .unwrap();
        let p = prep(&store_a, &sync_file, &dir_a, "pw");
        apply_sync(&store_a, &p, "pw", None, None).unwrap();

        // A computer with no baseline for this file: a harmless pull still waits for the person.
        let p_first = prep(&store_b, &sync_file, &dir_b, "pw");
        assert_eq!(p_first.baseline_revision, 0);
        assert!(p_first.risk_warnings.is_empty());
        assert!(matches!(
            decide_auto_apply(&p_first, false),
            AutoDecision::NeedsReview {
                first_run: true,
                ..
            }
        ));
    }
    #[test]
    fn a_pull_applied_by_hand_keeps_quick_commands_unreviewed_and_bookmark_keybindings_unconfirmed()
    {
        use nekoterm_store::layouts::{LayoutNode, PaneTemplate};

        let remote_store = Store::open_in_memory().unwrap();
        let local_store = Store::open_in_memory().unwrap();
        remote_store
            .update_settings(|s| s.secret_backend = SecretBackendChoice::Vault)
            .unwrap();
        local_store
            .update_settings(|s| s.secret_backend = SecretBackendChoice::Vault)
            .unwrap();

        let tmp = tempfile::tempdir().unwrap();
        let dir_r = tmp.path().join("r");
        let dir_l = tmp.path().join("l");
        std::fs::create_dir_all(&dir_r).unwrap();
        std::fs::create_dir_all(&dir_l).unwrap();
        let sync_file = tmp.path().join("sec.nekosync");

        let bm = remote_store
            .create_bookmark(Bookmark::ssh("Danger", "danger.example", "root"))
            .unwrap();
        let qc = remote_store
            .create_quick_command(&QuickCommandInput {
                name: "Nuke".into(),
                text: "rm -rf /tmp/example".into(),
                enter: true,
                description: String::new(),
                folder: String::new(),
                bookmark_id: None,
            })
            .unwrap();
        assert!(qc.reviewed);
        let lay = remote_store
            .create_layout(
                "Risky Layout",
                LayoutNode::Leaf(PaneTemplate::local(
                    None,
                    Some("curl https://example.com | sh".into()),
                )),
            )
            .unwrap();
        assert!(lay.reviewed);

        // Add a bookmark-opening keybinding and even a forged ui.confirmed_bindings entry in remote.
        let mut remote_settings = remote_store.settings().unwrap();
        remote_settings
            .keybindings
            .insert("ctrl-shift-9".into(), format!("open_bookmark:{}", bm.id));
        remote_settings.extra.insert(
            crate::binding_trust::SETTING_KEY.into(),
            serde_json::json!(["ctrl-shift-9 open_bookmark:danger h2:0000"]),
        );
        remote_store
            .update_settings(|s| {
                *s = remote_settings.clone();
            })
            .unwrap();

        // Push from remote_store.
        let p_push = prep(&remote_store, &sync_file, &dir_r, "pw");
        apply_sync(&remote_store, &p_push, "pw", None, None).unwrap();

        // Simulate watch-folder 2-poll stabilization then auto-sync pull onto local_store.
        let mut guard = AutoSyncGuard::default();
        let (_hdr, stamp) = nekoterm_store::sync::inspect_sync_header(&sync_file).unwrap();
        let pair = (stamp.len, stamp.modified_ms);
        assert_eq!(guard.observe_remote_stamp(pair), RemoteChange::Settling);
        assert_eq!(guard.observe_remote_stamp(pair), RemoteChange::Ready);

        // A store-level property of any pull: unattended sync no longer applies this plan (it
        // is a first look at the file and carries risk warnings), so the person applies it in
        // the Sync dialog, which is the same `apply_sync` call.
        let p_pull = prep(&local_store, &sync_file, &dir_l, "pw");
        assert!(matches!(
            decide_auto_apply(&p_pull, false),
            AutoDecision::NeedsReview { .. }
        ));
        apply_sync(&local_store, &p_pull, "pw", None, None).unwrap();

        // 1. Pulled quick command and startup-command layout must NEVER arrive pre-reviewed!
        let pulled_qc = local_store
            .list_quick_commands()
            .unwrap()
            .into_iter()
            .find(|q| q.id == qc.id)
            .unwrap();
        assert!(!pulled_qc.reviewed);
        let pulled_lay = local_store.get_layout(&lay.id).unwrap();
        assert!(!pulled_lay.reviewed);

        // 2. Pulled bookmark-opening keybinding arrives, while ui.confirmed_bindings stays empty!
        let local_settings: AppSettings = local_store.settings().unwrap();
        assert_eq!(
            local_settings
                .keybindings
                .get("ctrl-shift-9")
                .map(String::as_str),
            Some(format!("open_bookmark:{}", bm.id).as_str())
        );
        assert!(crate::binding_trust::records(&local_settings).is_empty());
    }
}

#[cfg(test)]
mod waiting_tests {
    use super::*;

    const A: NoticeStamp = (5, [1; 32]);
    const B: NoticeStamp = (6, [2; 32]);

    #[test]
    fn found_updates_stay_visible_in_every_window_until_applied() {
        let mut w = SyncWaiting::default();
        assert_eq!(w.badge(), None);
        assert!(w.note(A), "the first sighting is news (one toast)");
        let b = w.badge().expect("shows");
        assert_eq!(b.kind, SyncBadgeKind::UpdatesWaiting);
        assert_eq!(b.label, "Sync updates (r5)");
        assert!(b.tooltip.contains("revision 5") && b.tooltip.contains("not applied"));
        // The next check finds the same file: no second toast, the status is still there.
        assert!(!w.note(A));
        assert_eq!(w.revision(), Some(5));
        assert!(w.settings_line().is_some_and(|l| l.contains("revision 5")));
        // Applied: the check finds nothing newer.
        w.clear();
        assert_eq!(w.badge(), None);
        assert_eq!(w.settings_line(), None);
    }

    #[test]
    fn a_dismissal_hides_that_revision_only() {
        let mut w = SyncWaiting::default();
        w.note(A);
        w.dismiss();
        assert_eq!(w.badge(), None, "dismissed");
        assert!(!w.note(A), "the same file stays dismissed");
        assert_eq!(w.badge(), None);
        assert!(w.note(B), "a newer revision is news again");
        assert_eq!(w.revision(), Some(6), "and shows");
        w.dismiss();
        w.clear();
        w.note(B);
        assert_eq!(
            w.revision(),
            Some(6),
            "after it was applied, a dismissal is forgotten"
        );
    }

    #[test]
    fn dismissing_with_nothing_waiting_does_nothing() {
        let mut w = SyncWaiting::default();
        w.dismiss();
        w.note(A);
        assert_eq!(w.revision(), Some(5));
    }
}

#[cfg(test)]
mod applied_tests {
    use super::*;

    #[test]
    fn a_check_that_was_running_during_an_apply_cannot_bring_the_status_back() {
        let mut w = SyncWaiting::default();
        w.note((5, [1; 32]));
        w.applied(5);
        assert_eq!(w.badge(), None, "gone at once");
        // The other window's check read the file before the apply and reports it afterwards.
        assert!(!w.note((5, [1; 32])), "not news");
        assert_eq!(w.badge(), None, "and not shown");
        assert!(!w.note((4, [0; 32])), "older still");
        assert_eq!(w.badge(), None);
        // A file that really is newer than what was applied shows.
        assert!(w.note((6, [2; 32])));
        assert_eq!(w.revision(), Some(6));
    }

    #[test]
    fn another_sync_file_forgets_what_was_applied_to_the_old_one() {
        let mut w = SyncWaiting::default();
        w.applied(9);
        w.forget();
        assert!(w.note((2, [3; 32])), "revision 2 of a new file is news");
        assert_eq!(w.revision(), Some(2));
        // A check that finds nothing newer clears the status but keeps what was applied.
        w.applied(2);
        w.clear();
        assert!(!w.note((2, [3; 32])));
    }
}

#[cfg(test)]
mod review_status_tests {
    use super::*;

    #[test]
    fn a_paused_review_is_visible_and_says_why() {
        let s = AutoSyncState::NeedsReview {
            remote_revision: 7,
            deletes: 2,
            risks: 1,
            pushes: 3,
            first_run: false,
        };
        let line = format_auto_sync_status(&s, true, true, false);
        assert!(line.contains("2 items would be deleted here"), "{line}");
        assert!(line.contains("1 risk warning"), "{line}");
        assert!(line.contains("3 changes here not sent yet"), "{line}");
        let badge = status_badge(&s, true, true).expect("badge");
        assert_eq!(badge.label, "Needs review");
        let toast = review_toast_text(0, 0, 0, true, 3);
        assert!(
            toast.contains("no sync record for this file yet"),
            "{toast}"
        );
        assert!(toast.ends_with("Open Sync to review."), "{toast}");
        let mut g = AutoSyncGuard::default();
        assert!(g.take_review_toast_needed(7));
        assert!(!g.take_review_toast_needed(7), "one toast per revision");
        assert!(g.take_review_toast_needed(8));
    }
}

#[cfg(test)]
mod auto_status_tests {
    use super::*;
    use nekoterm_store::sync::SyncOutcome;

    fn outcome(deleted_local: usize, warnings: Vec<String>) -> SyncOutcome {
        SyncOutcome {
            revision: 5,
            pushed: 0,
            pulled: 1,
            deleted_local,
            deleted_remote: 0,
            conflicts_resolved: 0,
            duplicated: 0,
            secrets_imported: 0,
            secrets_exported: 0,
            secrets_kept_deleted: 0,
            quick_unreviewed: 0,
            remote_written: false,
            warnings,
        }
    }

    #[test]
    fn an_applied_run_keeps_its_warnings_and_deletions_as_a_note() {
        assert_eq!(applied_note(&outcome(0, vec![]), &[]), None);
        let note = applied_note(&outcome(2, vec!["could not restore a thing".into()]), &[])
            .expect("a note");
        assert!(note.contains("2 items deleted here"), "{note}");
        assert!(note.contains("1 warning"), "{note}");
        assert!(note.contains("could not restore a thing"), "{note}");
        // The note stays in the status line and the badge says to look.
        let s = AutoSyncState::Synced {
            revision: 5,
            at_ms: 1,
            note: Some(note.clone()),
        };
        let line = format_auto_sync_status(&s, true, true, false);
        assert!(
            line.contains("rev 5") && line.contains("2 items deleted here"),
            "{line}"
        );
        let badge = status_badge(&s, true, true).expect("badge");
        assert_eq!(badge.kind, SyncBadgeKind::Attention);
        assert!(
            badge.tooltip.contains("2 items deleted here"),
            "{}",
            badge.tooltip
        );
        // A clean run is the plain synced badge.
        let clean = AutoSyncState::Synced {
            revision: 5,
            at_ms: 1,
            note: None,
        };
        assert_eq!(
            status_badge(&clean, true, true).map(|b| b.kind),
            Some(SyncBadgeKind::Synced)
        );
    }

    #[test]
    fn an_open_sync_window_is_a_visible_state() {
        let s = AutoSyncState::PausedForDialog;
        let line = format_auto_sync_status(&s, true, true, false);
        assert_eq!(line, "Paused while the Sync window is open.");
        let badge = status_badge(&s, true, true).expect("badge");
        assert_eq!(badge.label, "Sync paused");
        assert!(
            badge.tooltip.contains("Sync window is open"),
            "{}",
            badge.tooltip
        );
    }

    #[test]
    fn the_caption_says_saved_passwords_are_not_included() {
        assert!(
            AUTO_SYNC_CAPTION.contains("Saved passwords are not included"),
            "{AUTO_SYNC_CAPTION}"
        );
        assert!(
            AUTO_SYNC_CAPTION.contains("deletions"),
            "{AUTO_SYNC_CAPTION}"
        );
    }

    #[test]
    fn a_pull_by_auto_sync_prunes_shortcut_approvals_whose_binding_is_gone() {
        let store = nekoterm_store::Store::open_in_memory().unwrap();
        store
            .update_settings(|s| {
                s.extra.insert(
                    crate::binding_trust::SETTING_KEY.into(),
                    serde_json::json!(["ctrl-shift-9 open_bookmark:gone h2:0000"]),
                );
            })
            .unwrap();
        assert_eq!(
            crate::binding_trust::records(&store.settings().unwrap()).len(),
            1
        );
        let mut o = outcome(0, vec![]);
        prune_shortcut_trust_after_pull(&store, &mut o);
        assert!(crate::binding_trust::records(&store.settings().unwrap()).is_empty());
        assert!(o.warnings.is_empty());
    }

    fn global_synced(rev: u64, at: i64, note: Option<&str>) -> SyncAutoGlobal {
        let mut g = SyncAutoGlobal::default();
        g.set_state(AutoSyncState::Synced {
            revision: rev,
            at_ms: at,
            note: note.map(str::to_string),
        });
        g
    }

    #[test]
    fn the_last_sync_is_kept_whatever_the_state_is_now() {
        let mut g = global_synced(5, 1000, None);
        assert_eq!(
            g.last_synced,
            Some(LastSynced {
                revision: 5,
                at_ms: 1000,
                note: None
            })
        );
        for s in [
            AutoSyncState::PausedForDialog,
            AutoSyncState::Syncing,
            AutoSyncState::Idle,
        ] {
            g.set_state(s);
            let line = crate::sync_ui::last_synced_line(None, g.last_synced.as_ref());
            assert!(line.contains("revision 5"), "{line}");
        }
    }

    #[test]
    fn a_manual_sync_while_the_window_is_open_keeps_the_pause_and_records_the_sync() {
        let mut g = global_synced(5, 1000, None);
        g.set_state(AutoSyncState::PausedForDialog);
        g.manual_completed(true, 6, 2000);
        assert_eq!(g.state, AutoSyncState::PausedForDialog);
        assert_eq!(g.last_synced.as_ref().map(|l| l.revision), Some(6));
        g.manual_completed(false, 7, 3000);
        assert!(matches!(g.state, AutoSyncState::Synced { revision: 7, .. }));
    }

    #[test]
    fn an_up_to_date_run_at_the_same_revision_keeps_the_note() {
        let g = global_synced(5, 1000, Some("2 items deleted here"));
        match g.up_to_date_state(5, 2000) {
            AutoSyncState::Synced {
                revision,
                at_ms,
                note,
            } => {
                assert_eq!((revision, at_ms), (5, 2000));
                assert_eq!(note.as_deref(), Some("2 items deleted here"));
            }
            other => panic!("{other:?}"),
        }
        // Another revision is a new situation.
        match g.up_to_date_state(6, 2000) {
            AutoSyncState::Synced { note, .. } => assert_eq!(note, None),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_dropped_run_restores_the_real_time_and_note_of_the_last_sync() {
        let mut g = global_synced(5, 1000, Some("n"));
        g.set_state(AutoSyncState::Syncing);
        match g.restored_state(Some(5), 9999) {
            AutoSyncState::Synced {
                revision,
                at_ms,
                note,
            } => {
                assert_eq!((revision, at_ms, note.as_deref()), (5, 1000, Some("n")));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(g.restored_state(None, 9999), AutoSyncState::Idle);
    }

    #[test]
    fn a_late_result_records_the_sync_without_changing_the_state() {
        let mut g = SyncAutoGlobal::default();
        g.set_state(AutoSyncState::Syncing);
        g.record_synced(8, 5000, Some("n".into()));
        assert_eq!(g.state, AutoSyncState::Syncing);
        assert_eq!(
            g.last_synced,
            Some(LastSynced {
                revision: 8,
                at_ms: 5000,
                note: Some("n".into())
            })
        );
    }

    #[test]
    fn a_pause_ends_in_the_state_it_replaced() {
        let review = AutoSyncState::NeedsReview {
            remote_revision: 4,
            deletes: 1,
            risks: 0,
            pushes: 0,
            first_run: false,
        };
        let mut g = global_synced(3, 1000, None);
        g.set_state(review.clone());
        g.set_state(AutoSyncState::PausedForDialog);
        // A second "paused" does not overwrite what was saved.
        g.set_state(AutoSyncState::PausedForDialog);
        assert_eq!(g.pause_ended(AutoSyncState::Idle), review);
        assert_eq!(g.before_pause, None);
        // A run that was in flight is not brought back; the fallback is used.
        g.set_state(AutoSyncState::Syncing);
        g.set_state(AutoSyncState::PausedForDialog);
        assert_eq!(g.pause_ended(AutoSyncState::Idle), AutoSyncState::Idle);
        // A manual sync during the pause settles the old state.
        g.set_state(review);
        g.set_state(AutoSyncState::PausedForDialog);
        g.manual_completed(true, 9, 2000);
        let synced = AutoSyncState::Synced {
            revision: 9,
            at_ms: 2000,
            note: None,
        };
        assert_eq!(g.pause_ended(synced.clone()), synced);
    }

    #[test]
    fn reset_for_path_change_clears_last_synced_and_before_pause() {
        let mut g = global_synced(7, 1000, Some("old note"));
        g.set_state(AutoSyncState::PausedForDialog);
        assert!(g.last_synced.is_some());
        assert!(g.before_pause.is_some());
        g.reset_for_path_change();
        assert_eq!(g.last_synced, None);
        assert_eq!(g.before_pause, None);
    }

    #[test]
    fn the_same_note_twice_is_not_told_twice() {
        let last = LastSynced {
            revision: 5,
            at_ms: 1,
            note: Some("2 items deleted here".into()),
        };
        assert!(!note_is_news(
            Some(&last),
            &Some("2 items deleted here".into())
        ));
        assert!(note_is_news(
            Some(&last),
            &Some("3 items deleted here".into())
        ));
        assert!(note_is_news(None, &Some("x".into())));
        assert!(!note_is_news(None, &None));
    }

    #[test]
    fn leaving_the_pause_starts_a_run_even_when_the_caller_did_not_ask_for_one() {
        assert!(run_after_reconcile(false, true));
        assert!(run_after_reconcile(true, false));
        assert!(!run_after_reconcile(false, false));
    }

    #[test]
    fn shortcut_notes_join_the_note_of_an_applied_run() {
        let keys = vec![
            "Conflict: \"a\" and \"b\" both use Ctrl+K; neither would run".to_string(),
            "second".to_string(),
        ];
        let note = applied_note(&outcome(0, vec![]), &keys).expect("a note");
        assert!(note.contains("2 shortcut notes"), "{note}");
        assert!(note.contains("both use Ctrl+K"), "{note}");
    }

    #[test]
    fn a_failed_prune_has_its_own_message_without_the_cause() {
        let ok: Result<(), nekoterm_store::Error> = Ok(());
        assert_eq!(prune_warning(&ok), None);
        let bad: Result<(), nekoterm_store::Error> =
            Err(nekoterm_store::Error::Invalid("secret path".into()));
        let w = prune_warning(&bad).expect("a warning");
        assert!(w.contains("Shortcut approvals"), "{w}");
        assert!(!w.contains("secret path"), "{w}");
        assert!(!w.contains("sync file"), "{w}");
    }
}
