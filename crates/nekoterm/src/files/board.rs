//! The transfer list as plain data: one row per transfer, driven by the queue's events. No UI
//! types and no I/O, so the rules (a finished row never changes back, a late progress is ignored,
//! what closing a pane means) are tested directly.

use super::model::{format_size, safe_text};
use nekoterm_core::ssh::sftp::{
    FileEvent, QueueEvent, SftpError, SkipReason, StatusCode, TransferId, TransferResult,
    TransferState,
};
use std::collections::VecDeque;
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
        matches!(self, RowState::Paused)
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
    /// Things the user should know even when it finished: failures of single files, skipped links,
    /// names that were changed.
    pub notes: Vec<String>,
    /// The clean-up of partial files after a cancel is still running.
    pub cleaning: bool,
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
            notes: Vec::new(),
            cleaning: false,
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

    fn note(&mut self, text: String) {
        if self.notes.len() < MAX_NOTES && !self.notes.contains(&text) {
            self.notes.push(text);
        }
    }
}

/// What applying an event changed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Applied {
    pub changed: bool,
    /// A transfer just failed: a hidden pane should ask for attention.
    pub failed_now: bool,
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

    /// Remove finished rows (their clean-up must have ended).
    pub fn clear_finished(&mut self) -> Vec<TransferId> {
        let mut gone = Vec::new();
        self.rows.retain(|r| {
            let keep = !r.state.is_finished() || r.cleaning;
            if !keep {
                gone.push(r.id);
            }
            keep
        });
        gone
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
                match state {
                    TransferState::Queued => {
                        // A retry waits in the queue; keep saying why until it runs.
                        if r.state != RowState::Retrying {
                            r.state = RowState::Queued;
                        }
                    }
                    TransferState::Running => {
                        r.state = RowState::Running;
                        r.error = None;
                    }
                    TransferState::Paused => r.state = RowState::Paused,
                    TransferState::Completed => {
                        r.state = RowState::Completed;
                        r.error = None;
                        r.rate = 0.0;
                        r.eta = None;
                        if let Some(t) = r.bytes_total {
                            r.bytes_done = t;
                        }
                    }
                    TransferState::Failed { error } => {
                        r.state = RowState::Failed;
                        r.error = Some(plain_error(error));
                        r.rate = 0.0;
                        r.eta = None;
                        out.failed_now = true;
                    }
                    TransferState::Cancelled => {
                        r.state = RowState::Cancelled;
                        r.rate = 0.0;
                        r.eta = None;
                        r.cleaning = true;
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
                r.error = Some(format!(
                    "{} Trying again in {} s.",
                    plain_error(error),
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
                            SkipReason::Symlink => "a link, not copied",
                            SkipReason::LinkNameTaken => "a link whose name is taken, not copied",
                            SkipReason::FinishedEarlier => return out,
                        };
                        r.note(format!("{}: {why}", safe_text(path.as_str().as_bytes())));
                        out.changed = true;
                    }
                    FileEvent::Started { .. } | FileEvent::Completed { .. } => {}
                }
            }
            QueueEvent::CleanedUp { id } => {
                if let Some(r) = self.row_mut(*id)
                    && r.cleaning
                {
                    r.cleaning = false;
                    out.changed = true;
                }
            }
            QueueEvent::Conflict { .. }
            | QueueEvent::ConflictClosed { .. }
            | QueueEvent::Lagged { .. } => {}
        }
        out
    }

    /// Add what the finished transfer's report says: failed files, warnings, renamed files.
    pub fn add_report(&mut self, id: TransferId, result: &TransferResult) {
        let Some(r) = self.row_mut(id) else { return };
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

/// What went wrong, in words a person can act on. Text the server wrote is already display-safe
/// (the engine keeps it as untrusted text) and is shown as what the server said.
pub fn plain_error(e: &SftpError) -> String {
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
    /// Nothing is unfinished: close at once.
    Close,
    /// Ask first: these transfers are not finished.
    Ask {
        running: usize,
        queued: usize,
        paused: usize,
    },
}

pub fn close_decision(rows: &[Row]) -> CloseDecision {
    let (mut running, mut queued, mut paused) = (0, 0, 0);
    for r in rows {
        match r.state {
            RowState::Running => running += 1,
            RowState::Queued | RowState::Retrying => queued += 1,
            RowState::Paused => paused += 1,
            RowState::Completed | RowState::Failed | RowState::Cancelled => {}
        }
    }
    if running + queued + paused == 0 {
        CloseDecision::Close
    } else {
        CloseDecision::Ask {
            running,
            queued,
            paused,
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
            } => running + queued + paused,
        }
    }

    /// The sentence of the confirmation.
    pub fn describe(&self) -> String {
        match self {
            CloseDecision::Close => String::new(),
            CloseDecision::Ask {
                running,
                queued,
                paused,
            } => {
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
                let n = self.unfinished();
                format!(
                    "{n} transfer{} not finished ({}). Closing cancels {} and removes the partly copied files.",
                    if n == 1 { " is" } else { "s are" },
                    parts.join(", "),
                    if n == 1 { "it" } else { "them" }
                )
            }
        }
    }
}

// ------------------------------------------------------------------ conflicts

/// A conflict question waiting for the user, kept until it is answered or the engine closes it.
#[derive(Clone, Debug)]
pub struct Pending<R> {
    pub transfer: TransferId,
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

    pub fn len(&self) -> usize {
        self.waiting.len()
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
    use nekoterm_core::ssh::sftp::ProgressSnapshot;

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
        assert!(b.row(TransferId(1)).unwrap().cleaning);
        assert!(
            b.clear_finished().is_empty(),
            "a row whose partial files are still being removed stays"
        );
        b.apply(&QueueEvent::CleanedUp { id: TransferId(1) });
        assert_eq!(b.clear_finished(), vec![TransferId(1)]);
        assert!(b.rows.is_empty());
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
        rows[3].state = RowState::Failed;
        let d = close_decision(&rows);
        assert_eq!(
            d,
            CloseDecision::Ask {
                running: 1,
                queued: 0,
                paused: 1
            }
        );
        assert!(
            d.describe()
                .starts_with("2 transfers are not finished (1 running, 1 paused)")
        );
        rows[0].state = RowState::Cancelled;
        rows[1].state = RowState::Completed;
        assert_eq!(close_decision(&rows), CloseDecision::Close);
        assert_eq!(close_decision(&[]), CloseDecision::Close);
    }

    #[test]
    fn conflict_questions_open_one_at_a_time_in_order() {
        let mut q: ConflictQueue<()> = ConflictQueue::default();
        let p = |t, r| Pending {
            transfer: TransferId(t),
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
}
