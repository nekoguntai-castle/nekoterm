//! The transfer list as plain data: one row per transfer, driven by the queue's events. No UI
//! types and no I/O, so the rules (a finished row never changes back, a late progress is ignored,
//! what closing a pane means) are tested directly.

use super::model::{format_size, safe_text};
use crate::transfer_strip::StripRoute;
use nekoterm_core::ssh::sftp::{
    ConflictDecision, FileEvent, FileOutcome, NoSpace, QueueEvent, SftpError, SkipReason,
    StatusCode, TransferId, TransferInfo, TransferResult, TransferState,
};
use std::collections::{HashMap, VecDeque};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Download,
    Upload,
}

impl Direction {
    pub fn arrow(self) -> &'static str {
        match self {
            Direction::Download => "\u{2193}",
            Direction::Upload => "\u{2191}",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowState {
    Queued,
    Running,
    Paused,
    /// Stopped because a file is already there and nobody could be asked (no window to ask in, or
    /// the question went unanswered). Nothing was skipped; resuming asks again.
    WaitingForAnswer,
    /// A transient failure; the queue will try again.
    Retrying,
    Completed,
    Failed,
    Cancelled,
}

impl RowState {
    pub fn is_finished(&self) -> bool {
        matches!(
            self,
            RowState::Completed | RowState::Failed | RowState::Cancelled
        )
    }
    pub fn can_pause(&self) -> bool {
        matches!(
            self,
            RowState::Queued | RowState::Running | RowState::Retrying
        )
    }
    pub fn can_resume(&self) -> bool {
        matches!(self, RowState::Paused | RowState::WaitingForAnswer)
    }
    pub fn can_cancel(&self) -> bool {
        !self.is_finished()
    }
    /// Failed and cancelled transfers continue from their partial files.
    pub fn can_retry(&self) -> bool {
        matches!(self, RowState::Failed | RowState::Cancelled)
    }
    pub fn word(&self) -> &'static str {
        match self {
            RowState::Queued => "Queued",
            RowState::Running => "Running",
            RowState::Paused => "Paused",
            RowState::WaitingForAnswer => "Waiting for your answer",
            RowState::Retrying => "Retrying",
            RowState::Completed => "Done",
            RowState::Failed => "Failed",
            RowState::Cancelled => "Cancelled",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Row {
    pub id: TransferId,
    /// The batch (one user action) this transfer belongs to.
    pub batch: u64,
    /// What is transferred, already safe to draw.
    pub name: String,
    pub direction: Direction,
    pub state: RowState,
    pub attempt: u32,
    pub bytes_done: u64,
    pub bytes_total: Option<u64>,
    pub rate: f64,
    pub eta: Option<Duration>,
    /// Running time of the attempt, as the engine reported it last.
    pub elapsed: Duration,
    pub files_done: u64,
    pub files_total: Option<u64>,
    pub current: Option<String>,
    /// Why it failed or is retrying, in plain words.
    pub error: Option<String>,
    /// The failure was a full disk (set with `error`): the half-written file is what keeps it full,
    /// so the row offers to remove it ([`Row::remove_label`]).
    pub no_space: Option<NoSpace>,
    /// Things the user should know even when it finished: failures of single files, skipped links,
    /// names that were changed.
    pub notes: Vec<String>,
    /// Partial files are being removed, and who says when that ends (see [`CleanUp`]).
    pub clean_up: Option<CleanUp>,
    /// The folder the transfer writes into, drawn safely: where its partial files would be.
    pub dest_dir: String,
    /// The name the finished item is meant to have (the real bytes), to say when it got another.
    pub dest_name: Vec<u8>,
    /// Clearing the row could not remove all partial files: what is left and where.
    pub leftover: Option<String>,
    /// A single file that was not copied because the answer was to leave what was there.
    pub skipped: Option<SkipKind>,
    /// Files of this transfer that continued a partial file, and how many bytes were already there
    /// (not sent again). A resume is never invisible.
    pub resumed: std::collections::BTreeMap<String, u64>,
    /// The file list the transfer shows under (its strip), recorded when it started
    /// (`transfer_strip`). A retry keeps it.
    pub route: StripRoute,
}

/// Why a finished row says "Skipped".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkipKind {
    /// The user (or the policy) said to keep what was there.
    Kept,
    /// The policy was "ask" and nobody could be asked.
    NoAnswer,
    /// A sync copy found its destination changed since the scan and left it alone.
    ChangedSinceScan,
}

impl SkipKind {
    pub fn word(self) -> &'static str {
        match self {
            SkipKind::Kept => "Skipped",
            SkipKind::NoAnswer => "Skipped (no answer)",
            SkipKind::ChangedSinceScan => "Skipped (changed since the scan)",
        }
    }
}

const MAX_NOTES: usize = 12;

impl Row {
    pub fn new(id: TransferId, batch: u64, name: String, direction: Direction) -> Row {
        Row {
            id,
            batch,
            name,
            direction,
            state: RowState::Queued,
            attempt: 0,
            bytes_done: 0,
            bytes_total: None,
            rate: 0.0,
            eta: None,
            elapsed: Duration::ZERO,
            files_done: 0,
            files_total: None,
            current: None,
            error: None,
            no_space: None,
            notes: Vec::new(),
            clean_up: None,
            dest_dir: String::new(),
            dest_name: Vec::new(),
            leftover: None,
            skipped: None,
            resumed: std::collections::BTreeMap::new(),
            route: StripRoute::FilesPane,
        }
    }

    /// The list the transfer shows under (see `route`).
    pub fn with_route(mut self, route: StripRoute) -> Row {
        self.route = route;
        self
    }

    /// The row of a retry of this one: a new transfer `new` in batch `batch`, to the same place
    /// and under the same list (the route recorded when it first started).
    pub fn retried(&self, new: TransferId, batch: u64) -> Row {
        Row::new(new, batch, self.name.clone(), self.direction)
            .with_dest(self.dest_dir.clone(), self.dest_name.clone())
            .with_route(self.route)
    }

    /// Where the item goes (for the notes about partial files and renamed copies).
    pub fn with_dest(mut self, dir: String, name: Vec<u8>) -> Row {
        self.dest_dir = dir;
        self.dest_name = name;
        self
    }

    /// The state as the row says it. A transfer that waits for a connection says so (its
    /// retries are not used up meanwhile, see `SlotProvider`).
    pub fn state_text(&self, online: bool) -> String {
        let mut s = match self.state {
            RowState::Completed if self.skipped.is_some() => {
                self.skipped.map_or("Skipped", SkipKind::word).to_string()
            }
            RowState::Running | RowState::Queued | RowState::Retrying if !online => {
                "Waiting for the connection".to_string()
            }
            _ => self.state.word().to_string(),
        };
        if self.cleaning() {
            s.push_str(" (removing partial files)");
        }
        s
    }

    /// Partial files are being removed (either kind of clean-up).
    pub fn cleaning(&self) -> bool {
        self.clean_up.is_some()
    }

    /// A retry can start now: the state allows one and no partial files are being removed.
    pub fn can_retry(&self) -> bool {
        self.state.can_retry() && !self.cleaning()
    }

    /// A failed transfer keeps its partial files for a retry: clearing the row removes them first.
    pub fn has_partial_files(&self) -> bool {
        self.state == RowState::Failed && self.leftover.is_none()
    }

    /// What the failed row says: [`plain_error`], and for a full disk the file, whose disk, and how much
    /// room it needs when that is known.
    pub fn failure_text(&self, e: &SftpError) -> String {
        match e.no_space() {
            Some(which) => no_space_text(which, &self.name, self.bytes_done, self.bytes_total),
            None => plain_error(e),
        }
    }

    /// The button that clears a finished row. After a full disk it says what it does: the partly
    /// copied file is what keeps the disk full, and clearing the row removes it.
    pub fn remove_label(&self) -> &'static str {
        if self.no_space.is_some() && self.has_partial_files() {
            REMOVE_PARTIAL_LABEL
        } else {
            super::REMOVE_ROW_LABEL
        }
    }

    pub fn fraction(&self) -> Option<f64> {
        let t = self.bytes_total?;
        if t == 0 {
            return Some(if self.state == RowState::Completed {
                1.0
            } else {
                0.0
            });
        }
        Some((self.bytes_done as f64 / t as f64).clamp(0.0, 1.0))
    }

    /// Says that (and from where) the transfer continued a partial file, or nothing if it started
    /// from the beginning.
    pub fn resume_text(&self) -> Option<String> {
        let bytes: u64 = self.resumed.values().fold(0, |a, b| a.saturating_add(*b));
        match self.resumed.len() {
            0 => None,
            1 => Some(format!("Resumed from {}", format_size(bytes))),
            n => Some(format!(
                "{n} files resumed ({} already there)",
                format_size(bytes)
            )),
        }
    }

    /// A paused row is not about to retry: the plain cause stays, the "Trying again in N s" does not.
    fn drop_retry_note(&mut self) {
        if let Some(e) = self.error.as_mut()
            && let Some(i) = e.find(nekoterm_store::RETRY_NOTE_MARK)
        {
            e.truncate(i);
        }
    }

    /// The waiting reason belongs to the waiting state only: it goes when the row leaves it.
    fn leaving(&mut self, next_is_waiting: bool) {
        if self.state == RowState::WaitingForAnswer && !next_is_waiting {
            self.clear_error();
        }
    }

    /// The row has no failure to show: the text and what it was about go together.
    fn clear_error(&mut self) {
        self.error = None;
        self.no_space = None;
    }

    fn note(&mut self, text: String) {
        if self.notes.len() < MAX_NOTES && !self.notes.contains(&text) {
            self.notes.push(text);
        }
    }
}

/// The reason a transfer waits: its question is about the file at `destination` (a path as the
/// queue shows it, untrusted).
pub fn waiting_reason(destination: &nekoterm_core::ssh::Untrusted) -> String {
    let full = destination.as_str();
    let name = full.rsplit(['/', '\\']).next().unwrap_or(full);
    format!(
        "{} about \"{}\" already existing",
        nekoterm_store::WAITING_NOTE_PREFIX,
        safe_text(name.as_bytes())
    )
}

/// Which clean-up of partial files a row is in. The two end on different words, so they are two
/// values and not one flag: the queue's `CleanedUp` ends the first and is only a step of the second.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CleanUp {
    /// After a cancel. Ends when the queue says so: its `CleanedUp` event, or its answer that no
    /// clean-up was started ([`Board::cleaned`]).
    AfterCancel,
    /// A failed row is being cleared: the queue removes the partial files, then the pane looks at
    /// the destination for anything left. Ends only when the pane reports that ([`Board::swept`]).
    Sweep,
}

/// Most finished rows retained in the board before oldest clean terminal rows are evicted.
pub const MAX_FINISHED_ROWS: usize = 500;

fn is_evictable_finished(r: &Row) -> bool {
    r.state.is_finished() && !r.cleaning() && !r.has_partial_files()
}

fn is_auto_evictable_finished(r: &Row) -> bool {
    is_evictable_finished(r) && r.leftover.is_none()
}

/// What applying an event changed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Applied {
    pub changed: bool,
    /// A transfer just failed: a hidden pane should ask for attention.
    pub failed_now: bool,
}

/// What [`Board::resync`] observed after a [`QueueEvent::Lagged`].
#[derive(Clone, Debug, Default)]
pub struct ResyncOutcome {
    pub changed: bool,
    pub failed_now: bool,
    /// Transfers that transitioned into `Completed`, `Failed`, or `Cancelled` during this resync.
    pub newly_terminal: Vec<TransferId>,
    /// Uploads that transitioned into `Completed` during this resync.
    pub completed_uploads: bool,
    /// Cancelled transfers that still have partial-file clean-up running (caller should `ask_cleaned`).
    pub still_cleaning: Vec<TransferId>,
    /// Attempts that were interrupted (paused, failed, cancelled, or superseded by a retry) so
    /// batch answers can be pruned.
    pub ended_attempts: Vec<(TransferId, u32)>,
}

#[derive(Default, Debug)]
pub struct Board {
    pub rows: Vec<Row>,
}

impl Board {
    pub fn add(&mut self, row: Row) {
        self.rows.push(row);
    }

    /// Put `row` in the place of the row of `old` (a retry keeps its position).
    pub fn replace(&mut self, old: TransferId, row: Row) {
        match self.rows.iter().position(|r| r.id == old) {
            Some(i) => self.rows[i] = row,
            None => self.rows.push(row),
        }
    }

    pub fn row(&self, id: TransferId) -> Option<&Row> {
        self.rows.iter().find(|r| r.id == id)
    }

    fn row_mut(&mut self, id: TransferId) -> Option<&mut Row> {
        self.rows.iter_mut().find(|r| r.id == id)
    }

    /// Remove finished rows that have nothing left to clean: a clean-up that is running, or a
    /// failed transfer whose partial files were not removed yet, keeps its row.
    pub fn clear_finished(&mut self) -> Vec<TransferId> {
        let mut gone = Vec::new();
        self.rows.retain(|r| {
            let evict = is_evictable_finished(r);
            if evict {
                gone.push(r.id);
            }
            !evict
        });
        gone
    }

    /// Keep at most [`MAX_FINISHED_ROWS`] clean terminal rows, dropping the oldest ones first
    /// while leaving all active, queued, paused, cleaning, unswept failed, and leftover-failed
    /// rows untouched until explicitly cleared.
    pub fn trim_finished(&mut self) -> Vec<TransferId> {
        self.trim_finished_to(MAX_FINISHED_ROWS)
    }

    pub fn trim_finished_to(&mut self, cap: usize) -> Vec<TransferId> {
        let finished = self
            .rows
            .iter()
            .filter(|r| is_auto_evictable_finished(r))
            .count();
        if finished <= cap {
            return Vec::new();
        }
        let mut to_evict = finished - cap;
        let mut gone = Vec::with_capacity(to_evict);
        self.rows.retain(|r| {
            if to_evict > 0 && is_auto_evictable_finished(r) {
                to_evict -= 1;
                gone.push(r.id);
                false
            } else {
                true
            }
        });
        gone
    }

    /// Failed rows whose partial files are still to be removed.
    pub fn to_sweep(&self) -> Vec<TransferId> {
        self.rows
            .iter()
            .filter(|r| r.has_partial_files() && !r.cleaning())
            .map(|r| r.id)
            .collect()
    }

    /// The clean-up of `id` is over: the queue has nothing more to remove for it. Whether a
    /// cancelled row is cleaning comes from the queue and from nothing else: the cancel marks it
    /// until the queue is asked (`TransferQueue::wait_cleaned` answers at once when no clean-up
    /// was started) or says `CleanedUp`. The queue's word does not end the sweep of a failed row:
    /// the queue also says `CleanedUp` when that sweep's first step ends, and the destination has
    /// not been looked at yet; only [`Board::swept`] ends a sweep.
    pub fn cleaned(&mut self, id: TransferId) -> bool {
        match self.row_mut(id) {
            Some(r) if r.clean_up == Some(CleanUp::AfterCancel) => {
                r.clean_up = None;
                true
            }
            _ => false,
        }
    }

    /// A failed row's partial files are being removed.
    pub fn sweeping(&mut self, id: TransferId) {
        if let Some(r) = self.row_mut(id) {
            r.clean_up = Some(CleanUp::Sweep);
        }
    }

    /// The sweep of a failed row ended. `leftover`: what is still there and where (the row stays
    /// and says so); `None`: nothing is left and the row is removed. Returns whether it was removed.
    pub fn swept(&mut self, id: TransferId, leftover: Option<String>) -> bool {
        let Some(r) = self.row_mut(id) else {
            return false;
        };
        r.clean_up = None;
        match leftover {
            Some(text) => {
                r.leftover = Some(text);
                false
            }
            None => {
                self.rows.retain(|r| r.id != id);
                true
            }
        }
    }

    /// Unfinished rows that are counted but not moving: paused, or stopped on a question nobody
    /// answered.
    pub fn paused(&self) -> usize {
        self.rows
            .iter()
            .filter(|r| matches!(r.state, RowState::Paused | RowState::WaitingForAnswer))
            .count()
    }

    pub fn unfinished(&self) -> usize {
        self.rows.iter().filter(|r| !r.state.is_finished()).count()
    }

    pub fn failed(&self) -> usize {
        self.rows
            .iter()
            .filter(|r| r.state == RowState::Failed)
            .count()
    }

    /// Apply one event of the queue.
    pub fn apply(&mut self, ev: &QueueEvent) -> Applied {
        let mut out = Applied::default();
        match ev {
            QueueEvent::State { id, state, attempt } => {
                let Some(r) = self.row_mut(*id) else {
                    return out;
                };
                // One terminal state per transfer, and nothing moves a row out of it.
                if r.state.is_finished() {
                    return out;
                }
                r.attempt = r.attempt.max(*attempt);
                r.leaving(matches!(state, TransferState::WaitingForAnswer { .. }));
                match state {
                    TransferState::Queued => {
                        // A retry waits in the queue; keep saying why until it runs.
                        if r.state == RowState::WaitingForAnswer {
                            r.clear_error();
                        }
                        if r.state != RowState::Retrying {
                            r.state = RowState::Queued;
                        }
                    }
                    TransferState::Running => {
                        r.state = RowState::Running;
                        r.clear_error();
                    }
                    TransferState::Paused => {
                        r.state = RowState::Paused;
                        r.drop_retry_note();
                    }
                    TransferState::WaitingForAnswer { name } => {
                        r.state = RowState::WaitingForAnswer;
                        r.error = Some(waiting_reason(name));
                        r.rate = 0.0;
                        r.eta = None;
                    }
                    TransferState::Completed => {
                        r.state = RowState::Completed;
                        r.clear_error();
                        r.rate = 0.0;
                        r.eta = None;
                        if let Some(t) = r.bytes_total {
                            r.bytes_done = t;
                        }
                    }
                    TransferState::Failed { error } => {
                        r.state = RowState::Failed;
                        r.error = Some(r.failure_text(error));
                        r.no_space = error.no_space();
                        r.rate = 0.0;
                        r.eta = None;
                        out.failed_now = true;
                    }
                    TransferState::Cancelled => {
                        r.state = RowState::Cancelled;
                        r.rate = 0.0;
                        r.eta = None;
                        r.clean_up = Some(CleanUp::AfterCancel);
                    }
                }
                out.changed = true;
            }
            QueueEvent::Progress {
                id,
                attempt,
                progress,
            } => {
                let Some(r) = self.row_mut(*id) else {
                    return out;
                };
                if r.state.is_finished() || *attempt < r.attempt {
                    return out;
                }
                r.bytes_done = progress.bytes_done;
                r.bytes_total = progress.bytes_total;
                r.files_done = progress.files_done;
                r.files_total = progress.files_total;
                r.rate = progress.rate;
                r.eta = progress.eta;
                r.elapsed = progress.elapsed;
                r.current = progress
                    .current
                    .as_ref()
                    .map(|c| safe_text(c.as_str().as_bytes()));
                out.changed = true;
            }
            QueueEvent::Retrying {
                id, error, delay, ..
            } => {
                let Some(r) = self.row_mut(*id) else {
                    return out;
                };
                if r.state.is_finished() {
                    return out;
                }
                r.state = RowState::Retrying;
                r.rate = 0.0;
                r.eta = None;
                r.no_space = None;
                r.error = Some(format!(
                    "{}{}{} s.",
                    plain_error(error),
                    nekoterm_store::RETRY_NOTE_MARK,
                    delay.as_secs().max(1)
                ));
                out.changed = true;
            }
            QueueEvent::File { id, event, .. } => {
                let Some(r) = self.row_mut(*id) else {
                    return out;
                };
                match event {
                    FileEvent::Failed { path, error } => {
                        r.note(format!(
                            "{}: {}",
                            safe_text(path.as_str().as_bytes()),
                            plain_error(error)
                        ));
                        out.changed = true;
                    }
                    FileEvent::Skipped { path, reason } => {
                        let why = match reason {
                            SkipReason::Existing | SkipReason::UserSkipped => {
                                "left as it was (skipped)"
                            }
                            SkipReason::NoAnswer => "left as it was (nobody answered)",
                            SkipReason::ChangedSinceScan => {
                                "changed since the scan, left as it was"
                            }
                            SkipReason::Symlink => "a link, not copied",
                            SkipReason::LinkNameTaken => "a link whose name is taken, not copied",
                            SkipReason::FinishedEarlier => return out,
                        };
                        r.note(format!("{}: {why}", safe_text(path.as_str().as_bytes())));
                        out.changed = true;
                    }
                    FileEvent::Resumed { path, from } => {
                        // One entry per file: a file resumed again (paused twice) keeps its latest offset.
                        let shown = safe_text(path.as_str().as_bytes());
                        r.resumed.insert(shown.clone(), *from);
                        let prefix = format!("{shown}: continued from ");
                        r.notes.retain(|n| !n.starts_with(&prefix));
                        r.note(format!("{prefix}{}", format_size(*from)));
                        out.changed = true;
                    }
                    FileEvent::Started { path } => {
                        // A file that starts again from 0 is not a resume: only a `Resumed` that follows
                        // in this attempt says it continued.
                        let shown = safe_text(path.as_str().as_bytes());
                        if r.resumed.remove(&shown).is_some() {
                            let prefix = format!("{shown}: continued from ");
                            r.notes.retain(|n| !n.starts_with(&prefix));
                            out.changed = true;
                        }
                    }
                    FileEvent::Completed { .. } => {}
                }
            }
            QueueEvent::CleanedUp { id } => {
                out.changed = self.cleaned(*id);
            }
            QueueEvent::Conflict { .. }
            | QueueEvent::ConflictClosed { .. }
            | QueueEvent::Lagged { .. } => {}
        }
        out
    }

    /// Reconcile every tracked row against an authoritative snapshot from `TransferQueue` (called
    /// on `QueueEvent::Lagged` so dropped broadcast events never permanently desync the board).
    pub fn resync(
        &mut self,
        infos: &[TransferInfo],
        is_cleaning: impl Fn(TransferId) -> bool,
    ) -> ResyncOutcome {
        let mut out = ResyncOutcome::default();
        let by_id: HashMap<TransferId, &TransferInfo> = infos.iter().map(|i| (i.id, i)).collect();
        for r in &mut self.rows {
            let Some(info) = by_id.get(&r.id) else {
                continue;
            };
            let was_finished = r.state.is_finished();
            let was_cleaning = r.clean_up == Some(CleanUp::AfterCancel);
            let prev_attempt = r.attempt;
            r.attempt = r.attempt.max(info.attempt);
            if r.attempt != prev_attempt {
                if prev_attempt > 0 {
                    out.ended_attempts.push((r.id, prev_attempt));
                }
                out.changed = true;
            }
            if !was_finished {
                r.leaving(matches!(info.state, TransferState::WaitingForAnswer { .. }));
                match &info.state {
                    TransferState::Queued => {
                        if !matches!(r.state, RowState::Queued | RowState::Retrying) {
                            if r.state == RowState::WaitingForAnswer {
                                r.clear_error();
                            }
                            r.state = RowState::Queued;
                            out.changed = true;
                        }
                    }
                    TransferState::Running => {
                        if r.state != RowState::Running {
                            r.state = RowState::Running;
                            r.clear_error();
                            out.changed = true;
                        }
                    }
                    TransferState::WaitingForAnswer { name } => {
                        if r.state != RowState::WaitingForAnswer {
                            r.state = RowState::WaitingForAnswer;
                            r.error = Some(waiting_reason(name));
                            out.ended_attempts.push((r.id, r.attempt));
                            out.changed = true;
                        }
                    }
                    TransferState::Paused => {
                        if r.state != RowState::Paused {
                            r.state = RowState::Paused;
                            r.drop_retry_note();
                            out.ended_attempts.push((r.id, r.attempt));
                            out.changed = true;
                        }
                    }
                    TransferState::Completed => {
                        r.state = RowState::Completed;
                        r.clear_error();
                        r.rate = 0.0;
                        r.eta = None;
                        if let Some(t) = r.bytes_total {
                            r.bytes_done = t;
                        }
                        out.newly_terminal.push(r.id);
                        if r.direction == Direction::Upload {
                            out.completed_uploads = true;
                        }
                        out.changed = true;
                    }
                    TransferState::Failed { error } => {
                        r.state = RowState::Failed;
                        r.error = Some(r.failure_text(error));
                        r.no_space = error.no_space();
                        r.rate = 0.0;
                        r.eta = None;
                        out.failed_now = true;
                        out.newly_terminal.push(r.id);
                        out.ended_attempts.push((r.id, r.attempt));
                        out.changed = true;
                    }
                    TransferState::Cancelled => {
                        r.state = RowState::Cancelled;
                        r.rate = 0.0;
                        r.eta = None;
                        let cleaning = is_cleaning(r.id);
                        r.clean_up = cleaning.then_some(CleanUp::AfterCancel);
                        if cleaning {
                            out.still_cleaning.push(r.id);
                        }
                        out.newly_terminal.push(r.id);
                        out.ended_attempts.push((r.id, r.attempt));
                        out.changed = true;
                    }
                }
                if !r.state.is_finished()
                    && let Some(p) = &info.progress
                {
                    r.bytes_done = p.bytes_done;
                    r.bytes_total = p.bytes_total;
                    r.files_done = p.files_done;
                    r.files_total = p.files_total;
                    r.rate = p.rate;
                    r.eta = p.eta;
                    r.elapsed = p.elapsed;
                    r.current = p.current.as_ref().map(|c| safe_text(c.as_str().as_bytes()));
                    out.changed = true;
                }
            } else if r.state == RowState::Cancelled && was_cleaning && !is_cleaning(r.id) {
                r.clean_up = None;
                out.changed = true;
            }
        }
        out
    }

    /// Add what the finished transfer's report says: failed files, warnings, renamed files.
    pub fn add_report(&mut self, id: TransferId, result: &TransferResult) {
        let Some(r) = self.row_mut(id) else { return };
        // The outcome knows where a single file continued from, even if its event was dropped.
        if let TransferResult::File(FileOutcome::Completed { resumed_from, .. }) = result
            && *resumed_from > 0
            && r.resumed.is_empty()
        {
            r.resumed.insert(r.name.clone(), *resumed_from);
        }
        if let TransferResult::File(out) = result {
            match out {
                // The one file was left as it was: the row says "Skipped", not "Done".
                FileOutcome::Skipped(reason) if *reason != SkipReason::FinishedEarlier => {
                    r.skipped = Some(match reason {
                        SkipReason::NoAnswer => SkipKind::NoAnswer,
                        SkipReason::ChangedSinceScan => SkipKind::ChangedSinceScan,
                        _ => SkipKind::Kept,
                    });
                }
                FileOutcome::Completed { destination, .. } if !r.dest_name.is_empty() => {
                    let wanted = nekoterm_core::ssh::Untrusted::line(
                        &String::from_utf8_lossy(&r.dest_name),
                        300,
                    );
                    let last = |t: &str| t.rsplit(['/', '\\']).next().unwrap_or("").to_string();
                    let got = last(destination.as_str());
                    if !got.is_empty() && got != last(wanted.as_str()) {
                        let note = format!(
                            "A file with the same name was there, so this one was saved as \"{}\" (the old one is untouched).",
                            safe_text(got.as_bytes())
                        );
                        r.note(note);
                    }
                }
                _ => {}
            }
        }
        if let TransferResult::Tree { report, .. } = result {
            for (what, e) in &report.failures {
                r.note(format!(
                    "{}: {}",
                    safe_text(what.as_str().as_bytes()),
                    plain_error(e)
                ));
            }
            if report.failures_total as usize > report.failures.len() {
                r.note(format!(
                    "{} more items failed.",
                    report.failures_total as usize - report.failures.len()
                ));
            }
            for w in &report.warnings {
                r.note(safe_text(w.as_str().as_bytes()));
            }
            for (from, to) in &report.renamed {
                r.note(format!(
                    "\"{}\" was saved as \"{}\".",
                    safe_text(from.as_str().as_bytes()),
                    safe_text(to.as_bytes())
                ));
            }
            if report.files_skipped > 0 {
                r.note(format!("{} files were skipped.", report.files_skipped));
            }
        }
    }
}

/// One line for the Files pane while it is offline, so a transfer that is waiting for the connection
/// is not out of sight (the pane's own transfer list sits under the disconnect banner then).
/// `None` when nothing is waiting.
///
/// Only what the connection holds back counts: running, queued and retrying rows. A paused row waits
/// for the user and one waiting for an answer waits for the user too.
pub fn offline_transfers_line(rows: &[Row]) -> Option<String> {
    let waiting = |r: &&Row| {
        matches!(
            r.state,
            RowState::Running | RowState::Queued | RowState::Retrying
        )
    };
    let n = rows.iter().filter(waiting).count();
    if n == 0 {
        return None;
    }
    let ups = rows
        .iter()
        .filter(waiting)
        .filter(|r| r.direction == Direction::Upload)
        .count();
    let what = if ups == n {
        if n == 1 { "upload" } else { "uploads" }
    } else if ups == 0 {
        if n == 1 { "download" } else { "downloads" }
    } else {
        "transfers"
    };
    Some(format!(
        "{n} {what} waiting for the connection. {} when it is back.",
        if n == 1 {
            "It continues"
        } else {
            "They continue"
        }
    ))
}

/// The button on a failed row after a full disk (see [`Row::remove_label`]).
pub const REMOVE_PARTIAL_LABEL: &str = "Remove partial file";

/// A full disk, in plain words: whose disk, which file, how much more room it needs (when the size
/// is known), what to do, and that the half-written file can be removed. `done` of `total` bytes
/// had been written when it failed; those bytes are already on the disk, so only the rest is asked for.
pub fn no_space_text(which: NoSpace, name: &str, done: u64, total: Option<u64>) -> String {
    let more = total
        .filter(|t| *t > done)
        .map(|t| format!(" About {} more is needed.", format_size(t - done)))
        .unwrap_or_default();
    match which {
        NoSpace::ThisComputer => format!(
            "This computer's disk is full: \"{name}\" was not saved.{more} Free some space, then Retry, or \"{REMOVE_PARTIAL_LABEL}\"."
        ),
        NoSpace::ServerFull => format!(
            "The server is out of room: \"{name}\" was not uploaded.{more} Free some space there, then Retry, or \"{REMOVE_PARTIAL_LABEL}\"."
        ),
        NoSpace::ServerMaybe => format!(
            "The server refused the write. It may be out of room (disk full or over quota): \"{name}\" was not uploaded.{more} Free some space there, then Retry, or \"{REMOVE_PARTIAL_LABEL}\"."
        ),
    }
}

/// A full disk without a file name, for the places that already say which file.
pub fn no_space_short(which: NoSpace) -> &'static str {
    match which {
        NoSpace::ThisComputer => "This computer's disk is full. Free some space and try again.",
        NoSpace::ServerFull => "The server is out of room. Free some space there and try again.",
        NoSpace::ServerMaybe => {
            "The server refused the write. It may be out of room (disk full or over quota)."
        }
    }
}

/// What went wrong, in words a person can act on. Text the server wrote is already display-safe
/// (the engine keeps it as untrusted text) and is shown as what the server said.
pub fn plain_error(e: &SftpError) -> String {
    // A full disk reads the same wherever it shows: a folder's file, a retry, the tree report, a
    // remote edit. (The row's own text, with the file name, is [`Row::failure_text`].)
    if let Some(which) = e.no_space() {
        return no_space_short(which).into();
    }
    let server = |m: &nekoterm_core::ssh::Untrusted| {
        let t = m.as_str();
        if t.is_empty() {
            String::new()
        } else {
            format!(" The server said: {t}")
        }
    };
    match e {
        SftpError::ConnectionLost(_) | SftpError::Timeout { .. } => {
            "The connection to the server was lost.".into()
        }
        SftpError::Ssh(_) => "The connection to the server failed.".into(),
        SftpError::SessionClosed => "The connection was closed.".into(),
        SftpError::Cancelled => "Cancelled.".into(),
        SftpError::LocalDiskFull { .. } | SftpError::ServerFull { .. } => {
            no_space_short(e.no_space().unwrap_or(NoSpace::ThisComputer)).into()
        }
        SftpError::Status { code, message, .. } => match *code {
            StatusCode::NO_SUCH_FILE => "The file or folder is not there (any more).".into(),
            StatusCode::PERMISSION_DENIED => "The server did not allow that (permission denied).".into(),
            StatusCode::OP_UNSUPPORTED => "The server does not support that.".into(),
            _ => format!("The server refused: {}.{}", code.name(), server(message)),
        },
        SftpError::Local { op, message, transient, .. } => {
            if *transient {
                format!("A local file operation was interrupted ({op}): {message}")
            } else {
                format!("A local file operation failed ({op}): {message}")
            }
        }
        SftpError::Exists { .. } | SftpError::Conflict { .. } => {
            "A file with that name is already there and was not replaced.".into()
        }
        SftpError::AtomicUnavailable { .. } => {
            "The folder does not let a temporary file be made, so nothing was written. Check the permissions of the folder.".into()
        }
        SftpError::ReplaceUnavailable { .. } => {
            "This server cannot replace a file safely. Choose Skip or Keep both.".into()
        }
        SftpError::NoReplaceUnavailable { .. } => {
            "This server's rename replaces files without asking, so the copy was not published. Nothing was overwritten.".into()
        }
        SftpError::SourceChanged { .. } => {
            "The file kept changing while it was copied, so no copy was kept.".into()
        }
        SftpError::SizeMismatch { .. } => "The file was shorter or longer than the server said.".into(),
        SftpError::InvalidName { .. } => "A name was refused as unsafe.".into(),
        SftpError::Limit(what) => format!("A limit was reached: {what}."),
        SftpError::Unsupported { what } => format!("The server does not support {what}."),
        SftpError::Protocol(_) => "The server broke the SFTP protocol.".into(),
        SftpError::Internal(_) => "An internal error stopped the transfer.".into(),
        SftpError::Partial { failed, first } => format!(
            "{failed} item{} could not be copied. First problem: {}",
            if *failed == 1 { "" } else { "s" },
            plain_error(first)
        ),
    }
}

// ------------------------------------------------------------------ closing

/// What closing a Files pane (or the window) must do about its transfers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CloseDecision {
    /// Nothing is unfinished and nothing failed that may have left a file: close at once.
    Close,
    /// Ask first: these transfers are not finished, or failed and may have left partly copied
    /// files that closing removes, or local editor sessions are active.
    Ask {
        running: usize,
        queued: usize,
        paused: usize,
        /// Stopped because a file is already there and nobody answered: not paused by the user.
        waiting: usize,
        /// Failed transfers whose partial files are still to be removed.
        failed: usize,
        /// Active or pending remote-edit sessions open in a local editor.
        edits: usize,
        /// Names of edited files whose changes the server does not have (a copy is kept).
        unsent: Vec<String>,
        /// Folders where a hidden partial file may stay if the clean-up does not finish in time.
        places: Vec<String>,
    },
}

pub fn close_decision(rows: &[Row]) -> CloseDecision {
    let (mut running, mut queued, mut paused, mut waiting, mut failed) = (0, 0, 0, 0, 0);
    let mut places: Vec<String> = Vec::new();
    for r in rows {
        match r.state {
            RowState::Running => running += 1,
            RowState::Queued | RowState::Retrying => queued += 1,
            RowState::Paused => paused += 1,
            RowState::WaitingForAnswer => waiting += 1,
            RowState::Failed if r.has_partial_files() => failed += 1,
            RowState::Completed | RowState::Failed | RowState::Cancelled => continue,
        }
        if !r.dest_dir.is_empty() && !places.contains(&r.dest_dir) {
            places.push(r.dest_dir.clone());
        }
    }
    if running + queued + paused + waiting + failed == 0 {
        CloseDecision::Close
    } else {
        CloseDecision::Ask {
            running,
            queued,
            paused,
            waiting,
            failed,
            edits: 0,
            unsent: Vec::new(),
            places,
        }
    }
}

impl CloseDecision {
    pub fn unfinished(&self) -> usize {
        match self {
            CloseDecision::Close => 0,
            CloseDecision::Ask {
                running,
                queued,
                paused,
                waiting,
                ..
            } => running + queued + paused + waiting,
        }
    }

    /// Several panes together (the quit question).
    pub fn merge(all: impl IntoIterator<Item = CloseDecision>) -> CloseDecision {
        let (mut ru, mut qu, mut pa, mut wa, mut fa, mut ed) = (0, 0, 0, 0, 0, 0);
        let mut places: Vec<String> = Vec::new();
        let mut unsent: Vec<String> = Vec::new();
        for d in all {
            if let CloseDecision::Ask {
                running,
                queued,
                paused,
                waiting,
                failed,
                edits,
                unsent: u,
                places: p,
            } = d
            {
                unsent.extend(u);
                ru += running;
                qu += queued;
                pa += paused;
                wa += waiting;
                fa += failed;
                ed += edits;
                for x in p {
                    if !places.contains(&x) {
                        places.push(x);
                    }
                }
            }
        }
        if ru + qu + pa + wa + fa + ed == 0 {
            CloseDecision::Close
        } else {
            CloseDecision::Ask {
                running: ru,
                queued: qu,
                paused: pa,
                waiting: wa,
                failed: fa,
                edits: ed,
                unsent,
                places,
            }
        }
    }

    /// Add queued operations that have not reached the transfer board yet (such as terminal-drop
    /// uploads waiting for SFTP connect or remote home resolution).
    pub fn with_extra_queued(self, extra: usize) -> CloseDecision {
        if extra == 0 {
            return self;
        }
        match self {
            CloseDecision::Close => CloseDecision::Ask {
                running: 0,
                queued: extra,
                paused: 0,
                waiting: 0,
                failed: 0,
                edits: 0,
                unsent: Vec::new(),
                places: Vec::new(),
            },
            CloseDecision::Ask {
                running,
                queued,
                paused,
                waiting,
                failed,
                edits,
                unsent,
                places,
            } => CloseDecision::Ask {
                running,
                queued: queued + extra,
                paused,
                waiting,
                failed,
                edits,
                unsent,
                places,
            },
        }
    }

    /// The sentences of the confirmation. `bound_secs` is how long the app waits for the clean-up.
    pub fn describe(&self, bound_secs: u64) -> String {
        let CloseDecision::Ask {
            running,
            queued,
            paused,
            waiting,
            failed,
            edits,
            unsent,
            places,
        } = self
        else {
            return String::new();
        };
        let mut out = Vec::new();
        if *edits > 0 {
            out.push(format!(
                "{edits} remote file{} open in a local editor. Closing stops editing and removes temporary copies.",
                if *edits == 1 { " is" } else { "s are" }
            ));
        }
        if !unsent.is_empty() {
            let shown: Vec<&str> = unsent.iter().take(3).map(String::as_str).collect();
            out.push(format!(
                "Changes to {}{} are not uploaded yet: a copy is kept in the edit-kept folder{}.",
                shown.join(", "),
                if unsent.len() > 3 {
                    format!(" and {} more", unsent.len() - 3)
                } else {
                    String::new()
                },
                match super::edit::kept_root_hint() {
                    Some(p) => format!(
                        " ({})",
                        crate::ui::display::display_text(&p.display().to_string(), 300)
                    ),
                    None => String::new(),
                }
            ));
        }
        let n = self.unfinished();
        if n > 0 {
            let mut parts = Vec::new();
            if *running > 0 {
                parts.push(format!("{running} running"));
            }
            if *queued > 0 {
                parts.push(format!("{queued} waiting"));
            }
            if *paused > 0 {
                parts.push(format!("{paused} paused"));
            }
            if *waiting > 0 {
                parts.push(format!("{waiting} waiting for your answer"));
            }
            out.push(format!(
                "{n} transfer{} not finished ({}). Closing cancels {} and removes the partly copied files.",
                if n == 1 { " is" } else { "s are" },
                parts.join(", "),
                if n == 1 { "it" } else { "them" }
            ));
        }
        if *failed > 0 {
            out.push(format!(
                "{failed} failed transfer{} may have left partly copied files; closing removes {}.",
                if *failed == 1 { "" } else { "s" },
                "them"
            ));
        }
        if n > 0 || *failed > 0 {
            out.push(format!(
                "The app waits at most {bound_secs} seconds for that. If it takes longer, hidden files named .NAME.(16 letters and digits).nekopart may stay{}.",
                if places.is_empty() {
                    String::new()
                } else {
                    format!(
                        " in: {}{}",
                        places.iter().take(3).cloned().collect::<Vec<_>>().join(", "),
                        if places.len() > 3 {
                            format!(" and {} more folders", places.len() - 3)
                        } else {
                            String::new()
                        }
                    )
                }
            ));
        }
        out.join(" ")
    }
}

// ------------------------------------------------------------------ conflicts

/// A conflict question waiting for the user, kept until it is answered or the engine closes it.
#[derive(Clone, Debug)]
pub struct Pending<R> {
    pub transfer: TransferId,
    /// The attempt of the transfer the question belongs to.
    pub attempt: u32,
    pub request_id: u64,
    pub request: R,
}

/// The conflict questions of a pane: one dialog at a time, the rest wait their turn in order.
/// `R` is the engine's request (a unit in tests).
#[derive(Debug)]
pub struct ConflictQueue<R> {
    waiting: VecDeque<Pending<R>>,
    shown: Option<u64>,
}

impl<R> Default for ConflictQueue<R> {
    fn default() -> Self {
        ConflictQueue {
            waiting: VecDeque::new(),
            shown: None,
        }
    }
}

impl<R: Clone> ConflictQueue<R> {
    pub fn push(&mut self, p: Pending<R>) {
        if !self.waiting.iter().any(|w| w.request_id == p.request_id) {
            self.waiting.push_back(p);
        }
    }

    /// The question to open a dialog for now: the oldest, and only when none is open.
    pub fn next_to_show(&mut self) -> Option<Pending<R>> {
        if self.shown.is_some() {
            return None;
        }
        let p = self.waiting.front()?.clone();
        self.shown = Some(p.request_id);
        Some(p)
    }

    /// The engine closed question `request_id` (answered by anyone, withdrawn, timed out), or the
    /// user answered it. Returns whether its dialog was open (and must be closed).
    pub fn closed(&mut self, request_id: u64) -> bool {
        self.waiting.retain(|w| w.request_id != request_id);
        if self.shown == Some(request_id) {
            self.shown = None;
            true
        } else {
            false
        }
    }

    pub fn shown(&self) -> Option<u64> {
        self.shown
    }

    /// The question whose dialog is open.
    pub fn clone_shown(&self) -> Option<Pending<R>> {
        let id = self.shown?;
        self.waiting.iter().find(|w| w.request_id == id).cloned()
    }

    /// Remove (and return) the waiting questions, other than the one on screen, that `pred` picks.
    pub fn take_matching(&mut self, pred: impl Fn(&Pending<R>) -> bool) -> Vec<Pending<R>> {
        let shown = self.shown;
        let mut taken = Vec::new();
        let mut keep = VecDeque::new();
        for w in self.waiting.drain(..) {
            if Some(w.request_id) != shown && pred(&w) {
                taken.push(w);
            } else {
                keep.push_back(w);
            }
        }
        self.waiting = keep;
        taken
    }

    /// Reconcile against the queue's live open conflicts after `QueueEvent::Lagged`.
    /// Drops any closed questions, appends any missed open ones, and returns `true` when the
    /// currently shown question is no longer open (so its dialog must be closed).
    pub fn resync(&mut self, live: Vec<Pending<R>>) -> bool {
        let live_ids: std::collections::HashSet<u64> = live.iter().map(|p| p.request_id).collect();
        self.waiting.retain(|w| live_ids.contains(&w.request_id));
        for p in live {
            self.push(p);
        }
        if let Some(id) = self.shown
            && !live_ids.contains(&id)
        {
            self.shown = None;
            true
        } else {
            false
        }
    }

    pub fn len(&self) -> usize {
        self.waiting.len()
    }
}

/// "Do the same for this batch" answers. An answer is about the files the user saw in one attempt
/// of the transfers of one batch, so it is kept under (batch, attempt) and dropped when that attempt
/// ends or the transfer is paused, resumed, retried or requeued: the engine asks again about a
/// file in a later attempt (it may have changed) and the old answer must not decide it unasked.
#[derive(Default, Debug)]
pub struct BatchAnswers {
    map: HashMap<(u64, u32), ConflictDecision>,
}

impl BatchAnswers {
    pub fn remember(&mut self, batch: u64, attempt: u32, d: ConflictDecision) {
        self.map.insert((batch, attempt), d);
    }

    pub fn get(&self, batch: u64, attempt: u32) -> Option<ConflictDecision> {
        self.map.get(&(batch, attempt)).copied()
    }

    /// One attempt of a transfer of `batch` ended, or was interrupted.
    pub fn end_attempt(&mut self, batch: u64, attempt: u32) {
        self.map.remove(&(batch, attempt));
    }

    /// Nothing of the batch is running any more, or one of its transfers was paused, resumed,
    /// retried or requeued by the user.
    pub fn end_batch(&mut self, batch: u64) {
        self.map.retain(|(b, _), _| *b != batch);
    }
}

impl Board {
    /// Does any transfer of `batch` still run, wait or pause?
    pub fn batch_live(&self, batch: u64) -> bool {
        self.rows
            .iter()
            .any(|r| r.batch == batch && !r.state.is_finished())
    }
}

/// The text a conflict dialog shows about the two files.
pub fn describe_sizes(source: Option<u64>, dest: Option<u64>) -> String {
    let f = |v: Option<u64>| v.map_or("unknown size".to_string(), format_size);
    format!("New file: {}. Existing file: {}.", f(source), f(dest))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_core::ssh::Untrusted;
    use nekoterm_core::ssh::sftp::{ConflictAction, ProgressSnapshot};

    fn row(id: u64) -> Row {
        Row::new(TransferId(id), 1, format!("file{id}"), Direction::Download)
    }

    fn state(id: u64, s: TransferState, attempt: u32) -> QueueEvent {
        QueueEvent::State {
            id: TransferId(id),
            state: s,
            attempt,
        }
    }

    /// A retry shows under the list the first run was started for (never the one in focus now).
    #[test]
    fn a_retry_keeps_the_route_of_the_first_run() {
        let t = crate::ui::panes::PaneId::alloc();
        for route in [
            StripRoute::Local,
            StripRoute::Server(Some(t)),
            StripRoute::Server(None),
            StripRoute::FilesPane,
        ] {
            let mut old = row(1)
                .with_route(route)
                .with_dest("/srv".into(), b"a".to_vec());
            old.state = RowState::Failed;
            let new = old.retried(TransferId(2), 7);
            assert_eq!(new.route, route);
            assert_eq!((new.id, new.batch), (TransferId(2), 7));
            assert_eq!(new.state, RowState::Queued);
            assert_eq!(new.dest_dir, "/srv");
        }
    }

    #[test]
    fn paused_counts_only_unfinished_rows_that_do_not_move() {
        let mut b = Board::default();
        let states = [
            RowState::Queued,
            RowState::Running,
            RowState::Paused,
            RowState::Completed,
        ];
        for (i, s) in states.into_iter().enumerate() {
            let mut r = row(i as u64 + 1);
            r.state = s;
            b.add(r);
        }
        assert_eq!((b.unfinished(), b.paused()), (3, 1));
    }

    fn status_err(op: &'static str, code: StatusCode) -> SftpError {
        SftpError::Status {
            op,
            code,
            message: Untrusted::line("Failure", 100),
            path: None,
        }
    }

    fn progress(id: u64, attempt: u32, done: u64, total: u64) -> QueueEvent {
        QueueEvent::Progress {
            id: TransferId(id),
            attempt,
            progress: ProgressSnapshot {
                bytes_done: done,
                bytes_total: Some(total),
                files_done: 0,
                files_total: Some(1),
                rate: 1000.0,
                eta: Some(Duration::from_secs(3)),
                elapsed: Duration::from_secs(1),
                current: Some(Untrusted::line("a", 10)),
            },
        }
    }

    #[test]
    fn a_transfer_goes_queued_running_done_and_stays_done() {
        let mut b = Board::default();
        b.add(row(1));
        assert!(b.apply(&state(1, TransferState::Running, 1)).changed);
        assert_eq!(
            b.row(TransferId(1)).map(|r| r.state.clone()),
            Some(RowState::Running)
        );
        b.apply(&progress(1, 1, 50, 100));
        assert_eq!(b.row(TransferId(1)).and_then(Row::fraction), Some(0.5));
        b.apply(&state(1, TransferState::Completed, 1));
        let r = b.row(TransferId(1)).unwrap();
        assert_eq!(r.state, RowState::Completed);
        assert_eq!(r.bytes_done, 100, "a finished row shows everything copied");
        // Nothing moves it out of the terminal state: a late progress, a late run, a late failure.
        b.apply(&progress(1, 1, 10, 100));
        b.apply(&state(1, TransferState::Running, 2));
        let late = b.apply(&state(
            1,
            TransferState::Failed {
                error: SftpError::Cancelled,
            },
            2,
        ));
        assert!(!late.changed && !late.failed_now);
        let r = b.row(TransferId(1)).unwrap();
        assert_eq!((r.state.clone(), r.bytes_done), (RowState::Completed, 100));
    }

    #[test]
    fn progress_of_an_older_attempt_is_ignored() {
        let mut b = Board::default();
        b.add(row(1));
        b.apply(&state(1, TransferState::Running, 2));
        assert!(!b.apply(&progress(1, 1, 99, 100)).changed);
        assert_eq!(b.row(TransferId(1)).unwrap().bytes_done, 0);
        assert!(b.apply(&progress(1, 2, 10, 100)).changed);
    }

    #[test]
    fn a_failure_says_why_in_plain_words_and_asks_for_attention_once() {
        let mut b = Board::default();
        b.add(row(1));
        let a = b.apply(&state(
            1,
            TransferState::Failed {
                error: SftpError::ConnectionLost("eof".into()),
            },
            1,
        ));
        assert!(a.failed_now);
        let r = b.row(TransferId(1)).unwrap();
        assert_eq!(
            r.error.as_deref(),
            Some("The connection to the server was lost.")
        );
        assert!(r.state.can_retry());
        assert_eq!(b.failed(), 1);
        assert!(!b.apply(&state(1, TransferState::Cancelled, 1)).failed_now);
    }

    #[test]
    fn a_retry_waits_visibly_then_runs() {
        let mut b = Board::default();
        b.add(row(1));
        b.apply(&state(1, TransferState::Running, 1));
        b.apply(&QueueEvent::Retrying {
            id: TransferId(1),
            attempt: 1,
            error: SftpError::ConnectionLost("x".into()),
            delay: Duration::from_secs(2),
        });
        assert_eq!(b.row(TransferId(1)).unwrap().state, RowState::Retrying);
        // The queue puts it back in Queued: the row keeps saying it is retrying.
        b.apply(&state(1, TransferState::Queued, 1));
        assert_eq!(b.row(TransferId(1)).unwrap().state, RowState::Retrying);
        assert!(
            b.row(TransferId(1))
                .unwrap()
                .error
                .as_deref()
                .is_some_and(|e| e.contains("Trying again in 2 s"))
        );
        b.apply(&state(1, TransferState::Running, 2));
        let r = b.row(TransferId(1)).unwrap();
        assert_eq!(r.state, RowState::Running);
        assert!(r.error.is_none());
    }

    #[test]
    fn cancel_marks_the_clean_up_until_the_engine_says_it_ended() {
        let mut b = Board::default();
        b.add(row(1));
        b.apply(&state(1, TransferState::Running, 1));
        b.apply(&state(1, TransferState::Cancelled, 1));
        assert!(b.row(TransferId(1)).unwrap().cleaning());
        assert!(
            b.clear_finished().is_empty(),
            "a row whose partial files are still being removed stays"
        );
        b.apply(&QueueEvent::CleanedUp { id: TransferId(1) });
        assert_eq!(b.clear_finished(), vec![TransferId(1)]);
        assert!(b.rows.is_empty());
    }

    /// The clean-up never started because the cancelled run had already removed its own partial
    /// file: no `CleanedUp` ever comes. The pane asks the queue (`wait_cleaned` returns at once
    /// when nothing is being cleaned) and tells the board; the row is then plain "Cancelled" and
    /// Clear works. Before, the row said "removing partial files" for good.
    #[test]
    fn a_cancelled_row_with_no_clean_up_becomes_plain_cancelled_when_the_queue_says_so() {
        let mut b = Board::default();
        b.add(row(1));
        b.apply(&state(1, TransferState::Running, 1));
        b.apply(&state(1, TransferState::Cancelled, 1));
        assert!(
            b.row(TransferId(1)).unwrap().cleaning(),
            "until the queue is asked"
        );
        assert!(
            b.cleaned(TransferId(1)),
            "the answer came without any CleanedUp event"
        );
        let r = b.row(TransferId(1)).unwrap();
        assert!(!r.cleaning());
        assert_eq!(r.state_text(true), "Cancelled");
        assert!(r.state.can_retry());
        assert_eq!(b.clear_finished(), vec![TransferId(1)]);
        // A second answer (the late CleanedUp event) changes nothing.
        assert!(!b.cleaned(TransferId(1)));
    }

    /// Clearing a failed row has two steps: the queue removes the partial files (it says
    /// `CleanedUp` when that ends), then the pane looks at the destination for anything left. The
    /// queue's word ends only the first step. Before, it cleared the row's one "cleaning" flag, so
    /// between the two steps the row read plain "Failed" and could be swept a second time.
    #[test]
    fn the_queues_cleaned_up_does_not_end_the_sweep_of_a_failed_row() {
        let mut b = Board::default();
        b.add(row(1));
        b.apply(&state(
            1,
            TransferState::Failed {
                error: SftpError::ConnectionLost("eof".into()),
            },
            1,
        ));
        b.sweeping(TransferId(1));
        let out = b.apply(&QueueEvent::CleanedUp { id: TransferId(1) });
        assert!(!out.changed, "nothing the user sees changed");
        assert!(!b.cleaned(TransferId(1)), "nor does the asked-for answer");
        assert_eq!(
            b.row(TransferId(1)).unwrap().state_text(true),
            "Failed (removing partial files)",
            "the destination has not been looked at yet"
        );
        assert!(b.to_sweep().is_empty(), "no second sweep of the same row");
        assert!(b.clear_finished().is_empty());
        assert!(
            b.swept(TransferId(1), None),
            "the sweep's own end removes it"
        );
        assert!(b.rows.is_empty());
    }

    #[test]
    fn clearing_a_failed_row_first_removes_its_partial_files() {
        let mut b = Board::default();
        b.add(row(1).with_dest("/home/x/Downloads".into(), b"file1".to_vec()));
        b.add(row(2));
        b.apply(&state(
            1,
            TransferState::Failed {
                error: SftpError::ConnectionLost("eof".into()),
            },
            1,
        ));
        b.apply(&state(2, TransferState::Completed, 1));
        assert_eq!(b.to_sweep(), vec![TransferId(1)]);
        // Clear finished: the completed row goes, the failed one stays until it is swept.
        assert_eq!(b.clear_finished(), vec![TransferId(2)]);
        b.sweeping(TransferId(1));
        assert!(b.to_sweep().is_empty(), "already being swept");
        assert_eq!(
            b.row(TransferId(1)).unwrap().state_text(true),
            "Failed (removing partial files)"
        );
        // Could not remove them (offline): the row stays and says what is left and where.
        let gone = b.swept(
            TransferId(1),
            Some("A partly copied file may be left in /home/x/Downloads.".into()),
        );
        assert!(!gone);
        let r = b.row(TransferId(1)).unwrap();
        assert!(!r.cleaning() && !r.has_partial_files() && r.leftover.is_some());
        assert!(b.to_sweep().is_empty());
        assert_eq!(
            b.clear_finished(),
            vec![TransferId(1)],
            "a second Clear lets it go"
        );
    }

    #[test]
    fn a_swept_row_with_nothing_left_disappears() {
        let mut b = Board::default();
        b.add(row(1));
        b.apply(&state(
            1,
            TransferState::Failed {
                error: SftpError::Cancelled,
            },
            1,
        ));
        b.sweeping(TransferId(1));
        assert!(b.swept(TransferId(1), None));
        assert!(b.rows.is_empty());
    }

    #[test]
    fn a_waiting_transfer_says_it_waits_for_the_connection() {
        let mut r = row(1);
        r.state = RowState::Retrying;
        assert_eq!(r.state_text(true), "Retrying");
        assert_eq!(r.state_text(false), "Waiting for the connection");
        r.state = RowState::Paused;
        assert_eq!(r.state_text(false), "Paused");
        r.state = RowState::Failed;
        assert_eq!(r.state_text(false), "Failed");
    }

    #[test]
    fn a_single_file_that_was_left_as_it_was_says_skipped_and_a_kept_copy_says_its_name() {
        let mut b = Board::default();
        b.add(row(1));
        b.apply(&state(1, TransferState::Completed, 1));
        b.add_report(
            TransferId(1),
            &TransferResult::File(FileOutcome::Skipped(SkipReason::Existing)),
        );
        assert_eq!(b.row(TransferId(1)).unwrap().state_text(true), "Skipped");
        // A file finished in an earlier attempt is simply done.
        let mut b = Board::default();
        b.add(row(2));
        b.apply(&state(2, TransferState::Completed, 1));
        b.add_report(
            TransferId(2),
            &TransferResult::File(FileOutcome::Skipped(SkipReason::FinishedEarlier)),
        );
        assert_eq!(b.row(TransferId(2)).unwrap().state_text(true), "Done");
        // "Keep both": the new copy has another name, and the row says which.
        let mut b = Board::default();
        b.add(row(3).with_dest("/d".into(), b"a.txt".to_vec()));
        b.apply(&state(3, TransferState::Completed, 1));
        b.add_report(
            TransferId(3),
            &TransferResult::File(FileOutcome::Completed {
                bytes: 1,
                resumed_from: 0,
                destination: Untrusted::line("/d/a (1).txt", 100),
            }),
        );
        let n = &b.row(TransferId(3)).unwrap().notes;
        assert!(
            n.iter().any(|t| t.contains("saved as \"a (1).txt\"")),
            "{n:?}"
        );
        // The same name: no note.
        b.add(row(4).with_dest("/d".into(), b"a.txt".to_vec()));
        b.apply(&state(4, TransferState::Completed, 1));
        b.add_report(
            TransferId(4),
            &TransferResult::File(FileOutcome::Completed {
                bytes: 1,
                resumed_from: 0,
                destination: Untrusted::line("/d/a.txt", 100),
            }),
        );
        assert!(b.row(TransferId(4)).unwrap().notes.is_empty());
    }

    #[test]
    fn a_transfer_that_waits_for_an_answer_says_so_and_can_be_resumed() {
        let mut b = Board::default();
        b.add(row(1));
        b.apply(&state(1, TransferState::Running, 1));
        b.apply(&state(
            1,
            TransferState::WaitingForAnswer {
                name: Untrusted::line("/home/me/a.txt", 100),
            },
            1,
        ));
        let r = b.row(TransferId(1)).unwrap();
        assert_eq!(r.state, RowState::WaitingForAnswer);
        assert!(!r.state.is_finished());
        assert!(r.state.can_resume() && r.state.can_cancel() && !r.state.can_pause());
        assert_eq!(r.state_text(true), "Waiting for your answer");
        assert_eq!(
            r.error.as_deref(),
            Some("Waiting for your answer about \"a.txt\" already existing")
        );
        // Asked again: the reason goes away with the wait.
        b.apply(&state(1, TransferState::Queued, 1));
        assert_eq!(b.row(TransferId(1)).unwrap().error, None);
        assert_eq!(b.row(TransferId(1)).unwrap().state, RowState::Queued);
    }

    #[test]
    fn resync_shows_a_waiting_transfer_as_waiting_not_paused() {
        let mut b = Board::default();
        b.add(row(1));
        let info = TransferInfo {
            id: TransferId(1),
            state: TransferState::WaitingForAnswer {
                name: Untrusted::line("/d/b.bin", 100),
            },
            attempt: 1,
            priority: 0,
            source: Untrusted::line("s", 10),
            destination: Untrusted::line("/d/b.bin", 100),
            progress: None,
        };
        b.resync(&[info], |_| false);
        let r = b.row(TransferId(1)).unwrap();
        assert_eq!(r.state, RowState::WaitingForAnswer);
        assert!(r.error.as_deref().unwrap_or("").contains("\"b.bin\""));
    }

    #[test]
    fn a_skip_nobody_answered_says_so_and_is_not_done() {
        let mut b = Board::default();
        b.add(row(1));
        b.apply(&state(1, TransferState::Completed, 1));
        b.add_report(
            TransferId(1),
            &TransferResult::File(FileOutcome::Skipped(SkipReason::NoAnswer)),
        );
        assert_eq!(
            b.row(TransferId(1)).unwrap().state_text(true),
            "Skipped (no answer)"
        );
    }

    fn resumed(id: u64, path: &str, from: u64) -> QueueEvent {
        QueueEvent::File {
            id: TransferId(id),
            attempt: 1,
            event: FileEvent::Resumed {
                path: Untrusted::line(path, 50),
                from,
            },
        }
    }

    /// Pausing and resuming a file twice is still one resumed file, at its latest offset: the
    /// counts do not grow with the attempts.
    #[test]
    fn a_file_resumed_twice_counts_once_at_its_latest_offset() {
        let mut b = Board::default();
        b.add(row(1));
        b.apply(&resumed(1, "big.iso", 1_000_000));
        b.apply(&resumed(1, "big.iso", 3_000_000));
        let r = b.row(TransferId(1)).unwrap();
        assert_eq!(
            r.resume_text(),
            Some(format!("Resumed from {}", format_size(3_000_000)))
        );
        assert_eq!(
            r.notes
                .iter()
                .filter(|n| n.contains("continued from"))
                .count(),
            1,
            "{:?}",
            r.notes
        );
        // A second file is a second file.
        b.apply(&resumed(1, "other.iso", 500_000));
        assert_eq!(
            b.row(TransferId(1)).unwrap().resume_text(),
            Some(format!(
                "2 files resumed ({} already there)",
                format_size(3_500_000)
            ))
        );
    }

    fn waiting_row(b: &mut Board, id: u64) {
        b.add(row(id));
        b.apply(&state(id, TransferState::Running, 1));
        b.apply(&state(
            id,
            TransferState::WaitingForAnswer {
                name: Untrusted::line("/d/a.txt", 50),
            },
            1,
        ));
        assert!(b.row(TransferId(id)).unwrap().error.is_some());
    }

    /// The waiting reason belongs to the waiting state: whichever way the row leaves it (cancel,
    /// pause, a resync), the reason goes and never reaches a Cancelled ledger row.
    #[test]
    fn leaving_the_wait_clears_its_reason() {
        let mut b = Board::default();
        waiting_row(&mut b, 1);
        b.apply(&state(1, TransferState::Cancelled, 1));
        let r = b.row(TransferId(1)).unwrap();
        assert_eq!(r.state, RowState::Cancelled);
        assert_eq!(r.error, None);

        waiting_row(&mut b, 2);
        b.apply(&state(2, TransferState::Paused, 1));
        assert_eq!(b.row(TransferId(2)).unwrap().error, None);

        waiting_row(&mut b, 3);
        let info = |state| TransferInfo {
            id: TransferId(3),
            state,
            attempt: 1,
            priority: 0,
            source: Untrusted::line("s", 10),
            destination: Untrusted::line("/d/a.txt", 50),
            progress: None,
        };
        b.resync(&[info(TransferState::Paused)], |_| false);
        let r = b.row(TransferId(3)).unwrap();
        assert_eq!(r.state, RowState::Paused);
        assert_eq!(r.error, None);

        waiting_row(&mut b, 4);
        let mut cancelled = info(TransferState::Cancelled);
        cancelled.id = TransferId(4);
        b.resync(&[cancelled], |_| false);
        assert_eq!(b.row(TransferId(4)).unwrap().error, None);
    }

    /// Closing the pane says what waits for an answer as that, not as paused.
    #[test]
    fn the_close_question_names_transfers_that_wait_for_an_answer() {
        let mut b = Board::default();
        waiting_row(&mut b, 1);
        let d = close_decision(&b.rows);
        let CloseDecision::Ask {
            paused, waiting, ..
        } = &d
        else {
            panic!("a waiting transfer is unfinished");
        };
        assert_eq!((*paused, *waiting), (0, 1));
        assert_eq!(d.unfinished(), 1);
        let text = d.describe(5);
        assert!(text.contains("1 waiting for your answer"), "{text}");
        assert!(!text.contains("paused"), "{text}");
    }

    fn started(id: u64, path: &str) -> QueueEvent {
        QueueEvent::File {
            id: TransferId(id),
            attempt: 1,
            event: FileEvent::Started {
                path: Untrusted::line(path, 50),
            },
        }
    }

    /// A file that begins again from 0 in a later attempt is not a resume any more.
    #[test]
    fn a_file_that_restarts_from_zero_loses_its_resumed_offset() {
        let mut b = Board::default();
        b.add(row(1));
        b.apply(&started(1, "big.iso"));
        b.apply(&resumed(1, "big.iso", 2_000_000));
        assert!(b.row(TransferId(1)).unwrap().resume_text().is_some());
        // The next attempt starts the file, and nothing says it continued.
        b.apply(&started(1, "big.iso"));
        let r = b.row(TransferId(1)).unwrap();
        assert_eq!(r.resume_text(), None);
        assert!(!r.notes.iter().any(|n| n.contains("continued from")));
        // ... unless it does.
        b.apply(&resumed(1, "big.iso", 1_000_000));
        assert!(b.row(TransferId(1)).unwrap().resume_text().is_some());
    }

    /// Pausing a transfer that was about to retry keeps the cause, not "Trying again in N s".
    #[test]
    fn a_paused_row_does_not_say_it_is_trying_again() {
        let mut b = Board::default();
        b.add(row(1));
        b.apply(&state(1, TransferState::Running, 1));
        b.apply(&QueueEvent::Retrying {
            id: TransferId(1),
            attempt: 1,
            error: SftpError::ConnectionLost("x".into()),
            delay: Duration::from_secs(4),
        });
        let text = b.row(TransferId(1)).unwrap().error.clone().unwrap();
        assert!(text.contains("Trying again in 4 s"), "{text}");
        b.apply(&state(1, TransferState::Queued, 1));
        b.apply(&state(1, TransferState::Paused, 1));
        let r = b.row(TransferId(1)).unwrap();
        let e = r.error.clone().unwrap();
        assert_eq!(r.state, RowState::Paused);
        assert!(!e.contains("Trying again"), "{e}");
        assert!(!e.is_empty(), "the plain cause stays");
        // The same through a resync.
        let mut c = Board::default();
        c.add(row(2));
        c.apply(&QueueEvent::Retrying {
            id: TransferId(2),
            attempt: 1,
            error: SftpError::ConnectionLost("x".into()),
            delay: Duration::from_secs(4),
        });
        let info = TransferInfo {
            id: TransferId(2),
            state: TransferState::Paused,
            attempt: 1,
            priority: 0,
            source: Untrusted::line("s", 10),
            destination: Untrusted::line("d", 10),
            progress: None,
        };
        c.resync(&[info], |_| false);
        assert!(
            !c.row(TransferId(2))
                .unwrap()
                .error
                .clone()
                .unwrap_or_default()
                .contains("Trying again")
        );
    }

    #[test]
    fn a_resume_is_said_in_the_row() {
        let mut b = Board::default();
        b.add(row(1));
        assert_eq!(b.row(TransferId(1)).unwrap().resume_text(), None);
        b.apply(&QueueEvent::File {
            id: TransferId(1),
            attempt: 2,
            event: FileEvent::Resumed {
                path: Untrusted::line("big.iso", 50),
                from: 5 * 1024 * 1024,
            },
        });
        let r = b.row(TransferId(1)).unwrap();
        assert_eq!(
            r.resume_text(),
            Some(format!("Resumed from {}", format_size(5 * 1024 * 1024)))
        );
        assert!(r.notes.iter().any(|n| n.contains("continued from")));
        // Only the outcome is known (the event was dropped): it says it too.
        b.add(row(2));
        b.apply(&state(2, TransferState::Completed, 1));
        b.add_report(
            TransferId(2),
            &TransferResult::File(FileOutcome::Completed {
                bytes: 10,
                resumed_from: 4096,
                destination: Untrusted::line("x", 10),
            }),
        );
        assert!(b.row(TransferId(2)).unwrap().resume_text().is_some());
    }

    fn decision(a: ConflictAction) -> ConflictDecision {
        ConflictDecision {
            action: a,
            apply_to_all: true,
        }
    }

    /// "Do the same for this batch" covers one attempt (the engine's own rule for apply-to-all):
    /// a file asked about again in a later attempt, or in a retry, gets a question.
    #[test]
    fn an_answer_for_attempt_1_is_not_used_for_attempt_2() {
        let mut a = BatchAnswers::default();
        a.remember(7, 1, decision(ConflictAction::Overwrite));
        assert_eq!(
            a.get(7, 1).map(|d| d.action),
            Some(ConflictAction::Overwrite)
        );
        assert!(a.get(7, 2).is_none(), "the next attempt asks again");
        assert!(a.get(8, 1).is_none(), "another batch asks too");
    }

    #[test]
    fn an_answer_is_dropped_when_its_attempt_ends_or_the_user_pauses_resumes_or_retries() {
        let mut a = BatchAnswers::default();
        a.remember(1, 1, decision(ConflictAction::Skip));
        a.remember(1, 2, decision(ConflictAction::Skip));
        a.remember(2, 1, decision(ConflictAction::Skip));
        a.end_attempt(1, 1);
        assert!(a.get(1, 1).is_none() && a.get(1, 2).is_some());
        a.end_batch(1);
        assert!(a.get(1, 2).is_none());
        assert!(a.get(2, 1).is_some(), "other batches keep theirs");
        a.end_batch(2);
        assert!(a.get(2, 1).is_none());
    }

    #[test]
    fn a_batch_is_live_while_any_of_its_transfers_is_unfinished() {
        let mut b = Board::default();
        let mut r1 = row(1);
        r1.batch = 5;
        let mut r2 = row(2);
        r2.batch = 5;
        b.add(r1);
        b.add(r2);
        b.apply(&state(1, TransferState::Completed, 1));
        assert!(b.batch_live(5));
        b.apply(&state(2, TransferState::Completed, 1));
        assert!(!b.batch_live(5));
    }

    #[test]
    fn resync_completed_does_not_end_attempt_while_batch_stays_live() {
        let mut b = Board::default();
        let mut r1 = row(1);
        r1.batch = 5;
        let mut r2 = row(2);
        r2.batch = 5;
        b.add(r1);
        b.add(r2);
        let infos = vec![
            TransferInfo {
                id: TransferId(1),
                state: TransferState::Completed,
                attempt: 1,
                priority: 0,
                source: Untrusted::line("a", 10),
                destination: Untrusted::line("b", 10),
                progress: None,
            },
            TransferInfo {
                id: TransferId(2),
                state: TransferState::Running,
                attempt: 1,
                priority: 0,
                source: Untrusted::line("c", 10),
                destination: Untrusted::line("d", 10),
                progress: None,
            },
        ];
        let out = b.resync(&infos, |_| false);
        assert!(
            out.ended_attempts.is_empty(),
            "Completed must not end batch attempt: {:?}",
            out.ended_attempts
        );
        assert_eq!(out.newly_terminal, vec![TransferId(1)]);
        assert!(b.batch_live(5));
    }

    #[test]
    fn a_file_that_failed_inside_a_transfer_is_kept_as_a_note() {
        let mut b = Board::default();
        b.add(row(1));
        b.apply(&QueueEvent::File {
            id: TransferId(1),
            attempt: 1,
            event: FileEvent::Failed {
                path: Untrusted::line("sub/x.bin", 50),
                error: SftpError::Status {
                    op: "open",
                    code: StatusCode::PERMISSION_DENIED,
                    message: Untrusted::line("", 1),
                    path: None,
                },
            },
        });
        let n = &b.row(TransferId(1)).unwrap().notes;
        assert_eq!(n.len(), 1);
        assert!(n[0].starts_with("sub/x.bin: The server did not allow that"));
    }

    #[test]
    fn closing_asks_only_while_something_is_unfinished() {
        let mut rows = vec![row(1), row(2), row(3), row(4)];
        assert!(matches!(
            close_decision(&rows),
            CloseDecision::Ask { queued: 4, .. }
        ));
        rows[0].state = RowState::Running;
        rows[1].state = RowState::Paused;
        rows[2].state = RowState::Completed;
        rows[3].state = RowState::Cancelled;
        let d = close_decision(&rows);
        assert_eq!(
            d,
            CloseDecision::Ask {
                running: 1,
                queued: 0,
                paused: 1,
                waiting: 0,
                failed: 0,
                edits: 0,
                unsent: Vec::new(),
                places: vec![]
            }
        );
        assert!(
            d.describe(5)
                .starts_with("2 transfers are not finished (1 running, 1 paused)")
        );
        rows[0].state = RowState::Cancelled;
        rows[1].state = RowState::Completed;
        assert_eq!(close_decision(&rows), CloseDecision::Close);
        assert_eq!(close_decision(&[]), CloseDecision::Close);
    }

    /// A failed transfer keeps its partial files: closing the pane or quitting asks about it too,
    /// and says where a file may stay if the clean-up is cut short.
    #[test]
    fn closing_counts_failed_rows_that_still_have_partial_files() {
        let mut failed = row(1).with_dest("/home/x/Downloads".into(), b"a".to_vec());
        failed.state = RowState::Failed;
        let mut done = row(2);
        done.state = RowState::Completed;
        let d = close_decision(&[failed.clone(), done.clone()]);
        assert_eq!(
            d,
            CloseDecision::Ask {
                running: 0,
                queued: 0,
                paused: 0,
                waiting: 0,
                failed: 1,
                edits: 0,
                unsent: Vec::new(),
                places: vec!["/home/x/Downloads".into()]
            }
        );
        let text = d.describe(5);
        assert!(
            text.contains("1 failed transfer may have left partly copied files"),
            "{text}"
        );
        assert!(text.contains("at most 5 seconds"), "{text}");
        assert!(
            text.contains(".nekopart may stay in: /home/x/Downloads"),
            "{text}"
        );
        assert_eq!(d.unfinished(), 0);
        // Once it was cleared and could not be cleaned, it is not asked about again.
        failed.leftover = Some("left".into());
        assert_eq!(close_decision(&[failed, done]), CloseDecision::Close);
    }

    #[test]
    fn the_quit_question_adds_up_all_panes() {
        let a = CloseDecision::Ask {
            running: 1,
            queued: 0,
            paused: 0,
            waiting: 0,
            failed: 1,
            edits: 1,
            unsent: Vec::new(),
            places: vec!["/a".into()],
        };
        let b = CloseDecision::Ask {
            running: 0,
            queued: 2,
            paused: 0,
            waiting: 0,
            failed: 0,
            edits: 2,
            unsent: Vec::new(),
            places: vec!["/a".into(), "/b".into()],
        };
        assert_eq!(
            CloseDecision::merge([a, CloseDecision::Close, b]),
            CloseDecision::Ask {
                running: 1,
                queued: 2,
                paused: 0,
                waiting: 0,
                failed: 1,
                edits: 3,
                unsent: Vec::new(),
                places: vec!["/a".into(), "/b".into()]
            }
        );
        let edits_only = CloseDecision::Ask {
            running: 0,
            queued: 0,
            paused: 0,
            waiting: 0,
            failed: 0,
            edits: 1,
            unsent: Vec::new(),
            places: vec![],
        };
        let with_unsent = CloseDecision::Ask {
            running: 0,
            queued: 0,
            paused: 0,
            waiting: 0,
            failed: 0,
            edits: 1,
            unsent: vec!["notes.txt".into()],
            places: vec![],
        };
        let text = with_unsent.describe(5);
        assert!(
            text.contains("notes.txt") && text.contains("kept"),
            "{text}"
        );
        assert!(
            CloseDecision::merge([with_unsent.clone(), with_unsent])
                .describe(5)
                .contains("notes.txt, notes.txt")
        );
        let desc = edits_only.describe(5);
        assert!(desc.contains("1 remote file is open in a local editor"));
        assert!(!desc.contains(".nekopart"));
        assert_eq!(
            CloseDecision::merge([CloseDecision::Close]),
            CloseDecision::Close
        );
    }

    #[test]
    fn conflict_questions_open_one_at_a_time_in_order() {
        let mut q: ConflictQueue<()> = ConflictQueue::default();
        let p = |t, r| Pending {
            transfer: TransferId(t),
            attempt: 1,
            request_id: r,
            request: (),
        };
        q.push(p(1, 10));
        q.push(p(2, 11));
        q.push(p(2, 11)); // a repeated event is not asked twice
        assert_eq!(q.len(), 2);
        assert_eq!(q.next_to_show().map(|p| p.request_id), Some(10));
        assert!(q.next_to_show().is_none(), "one dialog at a time");
        // The engine withdrew the second one while the first is open: no dialog to close.
        assert!(!q.closed(11));
        assert_eq!(q.len(), 1);
        // The first is answered: its dialog closes, then the queue is empty.
        assert!(q.closed(10));
        assert!(q.next_to_show().is_none());
        assert_eq!(q.len(), 0);
        // A question that arrives after the dialog closed is shown next.
        q.push(p(3, 12));
        assert_eq!(q.next_to_show().map(|p| p.request_id), Some(12));
        assert_eq!(q.shown(), Some(12));
    }

    #[test]
    fn an_answer_for_the_batch_takes_the_waiting_questions_of_that_batch_only() {
        let mut q: ConflictQueue<()> = ConflictQueue::default();
        let p = |t, r| Pending {
            transfer: TransferId(t),
            attempt: 1,
            request_id: r,
            request: (),
        };
        for (t, r) in [(1, 10), (2, 11), (3, 12), (2, 13)] {
            q.push(p(t, r));
        }
        assert_eq!(q.next_to_show().map(|p| p.request_id), Some(10));
        assert_eq!(q.clone_shown().map(|p| p.request_id), Some(10));
        // Transfers 1 and 2 are one batch: the one on screen stays, the other of the batch goes.
        let taken = q.take_matching(|w| w.transfer.0 <= 2);
        assert_eq!(
            taken.iter().map(|w| w.request_id).collect::<Vec<_>>(),
            vec![11, 13]
        );
        assert_eq!(q.len(), 2, "the shown one and the other batch's");
        assert!(q.closed(10));
        assert_eq!(q.next_to_show().map(|p| p.request_id), Some(12));
    }

    #[test]
    fn plain_errors_do_not_leak_protocol_words() {
        let e = SftpError::Partial {
            failed: 2,
            first: Box::new(SftpError::Timeout { op: "read" }),
        };
        assert_eq!(
            plain_error(&e),
            "2 items could not be copied. First problem: The connection to the server was lost."
        );
    }

    #[test]
    fn a_full_disk_names_the_file_the_room_and_offers_to_remove_the_partial_file() {
        // Download: the local disk. 4 MB of 10 MB were written, so 6 MB more are needed.
        let local = SftpError::LocalDiskFull {
            path: "/home/x/big.bin.nekopart".into(),
        };
        let mut b = Board::default();
        b.add(row(1));
        b.apply(&state(1, TransferState::Running, 1));
        b.apply(&progress(1, 1, 4_000_000, 10_000_000));
        b.apply(&state(1, TransferState::Failed { error: local }, 1));
        let r = b.row(TransferId(1)).unwrap();
        let text = r.error.clone().unwrap();
        assert!(text.contains("disk is full"), "{text}");
        assert!(text.contains("file1"), "the file is named: {text}");
        assert!(text.contains("6.0 MB more"), "the room needed: {text}");
        assert!(
            !text.contains(".nekopart") && !text.contains("os error"),
            "{text}"
        );
        assert_eq!(r.no_space, Some(NoSpace::ThisComputer));
        assert_eq!(r.remove_label(), REMOVE_PARTIAL_LABEL);

        // Upload: the server answers the generic failure to a write. Not the old "refused: failure".
        let server = status_err("write", StatusCode::FAILURE);
        let text = no_space_text(NoSpace::ServerMaybe, "a.iso", 0, None);
        assert_eq!(
            Row::new(TransferId(2), 1, "a.iso".into(), Direction::Upload).failure_text(&server),
            text
        );
        assert!(
            text.contains("out of room") && text.contains("a.iso"),
            "{text}"
        );
        assert!(
            !text.contains("more is needed"),
            "no size known, none claimed: {text}"
        );
        assert!(!text.contains("refused: failure"), "{text}");

        // Other failures keep their own words and the plain button.
        let mut other = row(3);
        other.state = RowState::Failed;
        let e = status_err("open", StatusCode::FAILURE);
        assert_eq!(other.failure_text(&e), plain_error(&e));
        assert_eq!(other.remove_label(), super::super::REMOVE_ROW_LABEL);
    }

    #[test]
    fn a_full_disk_reads_the_same_in_every_place_that_shows_an_error() {
        let maybe = status_err("write", StatusCode::FAILURE);
        let want = no_space_short(NoSpace::ServerMaybe);
        assert_eq!(plain_error(&maybe), want);
        assert!(!want.contains("refused: failure"));
        assert_eq!(
            plain_error(&SftpError::LocalDiskFull { path: "x".into() }),
            no_space_short(NoSpace::ThisComputer)
        );
        // A file of a folder transfer, the tree report's first problem, and the retry line.
        let mut b = Board::default();
        b.add(row(1));
        b.apply(&state(1, TransferState::Running, 1));
        b.apply(&QueueEvent::File {
            id: TransferId(1),
            attempt: 1,
            event: FileEvent::Failed {
                path: Untrusted::line("/up/a.bin", 50),
                error: maybe.clone(),
            },
        });
        let note = b.row(TransferId(1)).unwrap().notes.last().cloned().unwrap();
        assert!(note.contains(want), "{note}");
        b.apply(&QueueEvent::Retrying {
            id: TransferId(1),
            attempt: 1,
            error: maybe.clone(),
            delay: Duration::from_secs(2),
        });
        let r = b.row(TransferId(1)).unwrap();
        assert!(r.error.as_deref().unwrap().contains(want), "{:?}", r.error);
        // The failure text goes with its cause: a row that runs again says nothing of a full disk.
        let mut failed = row(2);
        failed.state = RowState::Failed;
        failed.error = Some("x".into());
        failed.no_space = Some(NoSpace::ThisComputer);
        failed.clear_error();
        assert_eq!((failed.error.clone(), failed.no_space), (None, None));
    }

    #[test]
    fn an_offline_pane_says_what_transfer_is_waiting() {
        assert_eq!(offline_transfers_line(&[]), None);
        let mut done = row(1);
        done.state = RowState::Completed;
        assert_eq!(offline_transfers_line(std::slice::from_ref(&done)), None);
        // A paused row, or one that waits for an answer, waits for the user, not the connection.
        let mut paused = row(9);
        paused.state = RowState::Paused;
        let mut asked = row(10);
        asked.state = RowState::WaitingForAnswer;
        assert_eq!(offline_transfers_line(&[paused, asked]), None);
        let mut dl = row(2);
        dl.state = RowState::Retrying;
        let line = offline_transfers_line(&[done.clone(), dl.clone()]).unwrap();
        assert!(
            line.starts_with("1 download waiting for the connection"),
            "{line}"
        );
        let mut up = Row::new(TransferId(3), 1, "u".into(), Direction::Upload);
        up.state = RowState::Queued;
        let line = offline_transfers_line(&[dl, up.clone()]).unwrap();
        assert!(line.starts_with("2 transfers waiting"), "{line}");
        let line = offline_transfers_line(&[up]).unwrap();
        assert!(line.starts_with("1 upload waiting"), "{line}");
        assert!(
            !line.contains('\n') && line.len() < 90,
            "one short line: {line}"
        );
    }

    #[test]
    fn board_resync_reconciles_missed_terminal_and_cleanup_events_after_lag() {
        let mut b = Board::default();
        b.add(row(1));
        b.add(row(2));
        b.add(row(3));
        // Row 3 was already Cancelled and waiting for cleanup; its CleanedUp event was dropped.
        b.apply(&QueueEvent::State {
            id: TransferId(3),
            state: TransferState::Cancelled,
            attempt: 1,
        });
        assert!(b.row(TransferId(3)).unwrap().cleaning());

        let info = |id: u64, state: TransferState| TransferInfo {
            id: TransferId(id),
            state,
            attempt: 1,
            priority: 0,
            source: nekoterm_core::ssh::Untrusted::line("src", 32),
            destination: nekoterm_core::ssh::Untrusted::line("dst", 32),
            progress: None,
        };
        let snap = vec![
            info(1, TransferState::Completed),
            info(
                2,
                TransferState::Failed {
                    error: SftpError::Timeout { op: "write" },
                },
            ),
            info(3, TransferState::Cancelled),
        ];
        let out = b.resync(&snap, |_| false);
        assert!(out.changed);
        assert!(out.failed_now);
        assert_eq!(b.row(TransferId(1)).unwrap().state, RowState::Completed);
        assert_eq!(b.row(TransferId(2)).unwrap().state, RowState::Failed);
        assert!(!b.row(TransferId(3)).unwrap().cleaning());
        assert_eq!(out.newly_terminal, vec![TransferId(1), TransferId(2)]);
    }

    #[test]
    fn conflict_queue_resync_closes_stale_shown_and_adds_missed_questions() {
        let mut q: ConflictQueue<()> = ConflictQueue::default();
        q.push(Pending {
            transfer: TransferId(1),
            attempt: 1,
            request_id: 10,
            request: (),
        });
        assert_eq!(q.next_to_show().map(|p| p.request_id), Some(10));

        // After lag: 10 was already closed/timed out, while 11 was missed.
        let closed_shown = q.resync(vec![Pending {
            transfer: TransferId(2),
            attempt: 1,
            request_id: 11,
            request: (),
        }]);
        assert!(closed_shown, "stale shown dialog must close");
        assert_eq!(q.shown(), None);
        assert_eq!(q.next_to_show().map(|p| p.request_id), Some(11));
    }

    #[test]
    fn trim_finished_evicts_oldest_clean_terminal_rows_and_keeps_active_or_cleaning_rows() {
        let mut b = Board::default();
        // 1: completed (oldest evictable -> evicted)
        b.add(row(1));
        b.apply(&state(1, TransferState::Completed, 1));
        // 2: running (active -> kept)
        b.add(row(2));
        b.apply(&state(2, TransferState::Running, 1));
        // 3: cancelled still cleaning (kept)
        b.add(row(3));
        b.apply(&state(3, TransferState::Cancelled, 1));
        // 4: failed with partial files (kept)
        b.add(row(4));
        b.apply(&state(
            4,
            TransferState::Failed {
                error: SftpError::ConnectionLost("eof".into()),
            },
            1,
        ));
        // 5: cancelled and cleaned (evictable -> evicted)
        b.add(row(5));
        b.apply(&state(5, TransferState::Cancelled, 1));
        b.apply(&QueueEvent::CleanedUp { id: TransferId(5) });
        // 6: paused (active -> kept)
        b.add(row(6));
        b.apply(&state(6, TransferState::Paused, 1));
        // 7, 8: completed (newest 2 evictable -> kept under cap 2)
        b.add(row(7));
        b.apply(&state(7, TransferState::Completed, 1));
        b.add(row(8));
        b.apply(&state(8, TransferState::Completed, 1));

        let evicted = b.trim_finished_to(2);
        assert_eq!(evicted, vec![TransferId(1), TransferId(5)]);
        let remaining: Vec<u64> = b.rows.iter().map(|r| r.id.0).collect();
        assert_eq!(remaining, vec![2, 3, 4, 6, 7, 8]);

        // Default MAX_FINISHED_ROWS cap retains MAX_FINISHED_ROWS completed rows.
        let mut big = Board::default();
        for i in 1..=(MAX_FINISHED_ROWS as u64 + 25) {
            big.add(row(i));
            big.apply(&state(i, TransferState::Completed, 1));
        }
        let evicted = big.trim_finished();
        assert_eq!(evicted.len(), 25);
        assert_eq!(evicted[0], TransferId(1));
        assert_eq!(evicted[24], TransferId(25));
        assert_eq!(big.rows.len(), MAX_FINISHED_ROWS);
        assert_eq!(big.rows[0].id, TransferId(26));
    }

    #[test]
    fn trim_finished_retains_failed_rows_with_leftovers_until_explicitly_cleared() {
        let mut b = Board::default();
        b.add(row(1));
        b.apply(&state(
            1,
            TransferState::Failed {
                error: SftpError::ConnectionLost("eof".into()),
            },
            1,
        ));
        b.sweeping(TransferId(1));
        assert!(!b.swept(TransferId(1), Some("partial file may remain".into())));

        for i in 2..=5 {
            b.add(row(i));
            b.apply(&state(i, TransferState::Completed, 1));
        }

        let evicted = b.trim_finished_to(2);
        assert_eq!(evicted, vec![TransferId(2), TransferId(3)]);
        let remaining: Vec<u64> = b.rows.iter().map(|r| r.id.0).collect();
        assert_eq!(remaining, vec![1, 4, 5]);
        assert_eq!(
            b.clear_finished(),
            vec![TransferId(1), TransferId(4), TransferId(5)]
        );
    }

    #[test]
    fn close_decision_with_extra_queued_asks_when_pending_uploads_exist() {
        assert_eq!(
            CloseDecision::Close.with_extra_queued(0),
            CloseDecision::Close
        );
        let ask = CloseDecision::Close.with_extra_queued(2);
        assert_eq!(
            ask,
            CloseDecision::Ask {
                running: 0,
                queued: 2,
                paused: 0,
                waiting: 0,
                failed: 0,
                edits: 0,
                unsent: Vec::new(),
                places: Vec::new(),
            }
        );
        assert!(ask.describe(5).contains("2 waiting"));

        let combined = CloseDecision::Ask {
            running: 1,
            queued: 1,
            paused: 0,
            waiting: 0,
            failed: 0,
            edits: 0,
            unsent: Vec::new(),
            places: vec!["/srv".into()],
        }
        .with_extra_queued(3);
        assert_eq!(
            combined,
            CloseDecision::Ask {
                running: 1,
                queued: 4,
                paused: 0,
                waiting: 0,
                failed: 0,
                edits: 0,
                unsent: Vec::new(),
                places: vec!["/srv".into()],
            }
        );
    }
}
