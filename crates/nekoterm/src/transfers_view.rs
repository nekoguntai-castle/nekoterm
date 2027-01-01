//! The transfer rows every transfer surface shares: History (the Files place's tab,
//! `transfers_panel.rs`) and the strips under the docked lists (`transfer_strip_view.rs`).
//!
//! Combines live SFTP transfers (across all open panes and docked Files views), live in-band
//! transfers (ZMODEM, XMODEM, YMODEM, trzsz across all open terminals), and persisted
//! `transfer_ledger` rows from SQLite into one deduplicated list, and says which buttons a row
//! offers. History lists only what does not run any more; what runs is in the strips.

use crate::ui::flex::LayoutExt;
use crate::ui::scale::{R_CONTROL, T_CAPTION, T_SMALL};
use std::collections::HashSet;
use std::rc::Rc;
use std::time::Duration;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, InteractiveElement, IntoElement, ParentElement, StatefulInteractiveElement, Styled,
    WeakEntity, Window, div, px,
};
use nekoterm_core::ssh::sftp::TransferId as SftpTransferId;
use nekoterm_store::{TransferDirection, TransferLedgerEntry, TransferProtocol, TransferStatus};

use crate::files::board::RowState;
use crate::files::board::SkipKind;
use crate::files::model::{format_eta, format_rate, format_size};
use crate::files::{FilesView, LiveSftpSnapshot};
use crate::inband_ui::LiveInbandSnapshot;
use crate::ui::display::display_text;
use crate::ui::palette::{Palette, hsla, text_on};
use crate::ui::tooltip::chrome_tooltip;
use crate::view::TerminalView;

/// What a ledger row says about a file that was kept because nobody could be asked.
pub const NO_ANSWER_TEXT: &str = "Nobody answered; the file that was there was kept";
/// What a ledger row says about a sync copy left alone because its destination changed after the scan.
pub const CHANGED_SINCE_SCAN_TEXT: &str =
    "Changed since the scan; left as it was. Compare again to review it.";

/// The one text a finished row that was skipped carries (the strip and the ledger both use it).
pub fn skip_error_text(kind: SkipKind) -> Option<&'static str> {
    match kind {
        SkipKind::Kept => None,
        SkipKind::NoAnswer => Some(NO_ANSWER_TEXT),
        SkipKind::ChangedSinceScan => Some(CHANGED_SINCE_SCAN_TEXT),
    }
}

const REMOVE_LABEL: &str = "\u{00d7}";

/// Does a row belong in History: everything that is not running in this process (any window):
/// finished, skipped, failed, cancelled, interrupted, and an orphan (a ledger row still marked
/// active or paused with no live handle here: another process's transfer, or one whose last
/// state never reached the ledger), which History shows as "Not running in this window".
/// What runs here is in the strips.
pub fn in_history(live: bool, status: TransferStatus) -> bool {
    !is_running(live, status)
}

/// A ledger row marked active or paused that nothing in this process runs ([`in_history`]).
pub fn is_orphan(live: bool, status: TransferStatus) -> bool {
    !live && matches!(status, TransferStatus::Active | TransferStatus::Paused)
}

/// What History says about an orphan row ([`is_orphan`]).
pub const ORPHAN_TEXT: &str = "Not running in this window";

/// The chips at the top of History.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TransferFilter {
    #[default]
    All,
    /// Completed and skipped.
    Done,
    /// Failed and cancelled.
    Failed,
    Interrupted,
}

impl TransferFilter {
    pub const ALL: &[TransferFilter] = &[
        TransferFilter::All,
        TransferFilter::Done,
        TransferFilter::Failed,
        TransferFilter::Interrupted,
    ];

    pub fn label(self) -> &'static str {
        match self {
            TransferFilter::All => "All",
            TransferFilter::Done => "Done",
            TransferFilter::Failed => "Failed",
            TransferFilter::Interrupted => "Interrupted",
        }
    }

    /// What History says when this chip finds nothing.
    pub fn empty_text(self) -> &'static str {
        match self {
            TransferFilter::All => "No finished transfers yet.",
            TransferFilter::Done => "No completed transfers.",
            TransferFilter::Failed => "No failed or cancelled transfers.",
            TransferFilter::Interrupted => "No interrupted transfers to resume.",
        }
    }

    /// Only History's rows match (never one that runs here). `live`: the row has a live handle
    /// in this process. An orphan counts as interrupted (it was cut off as far as this window
    /// can tell).
    pub fn matches(self, live: bool, status: TransferStatus) -> bool {
        in_history(live, status)
            && match self {
                TransferFilter::All => true,
                TransferFilter::Done => {
                    matches!(status, TransferStatus::Completed | TransferStatus::Skipped)
                }
                TransferFilter::Failed => {
                    matches!(status, TransferStatus::Failed | TransferStatus::Cancelled)
                }
                TransferFilter::Interrupted => {
                    status == TransferStatus::Interrupted || is_orphan(live, status)
                }
            }
    }
}

/// Live control handle attached to rows backed by an active in-process view.
#[derive(Clone)]
pub enum LiveSource {
    Sftp {
        files: WeakEntity<FilesView>,
        id: SftpTransferId,
        row_state: RowState,
        online: bool,
        /// A single file that finished without being copied.
        skipped: Option<SkipKind>,
        /// "Resumed from ..." when it continued a partial file.
        resume_text: Option<String>,
    },
    Inband {
        term: WeakEntity<TerminalView>,
        cancelling: bool,
    },
}

/// One row displayed in History or a strip (either live or persisted from SQLite).
#[derive(Clone)]
pub struct UnifiedTransferRow {
    pub id: String,
    pub protocol: TransferProtocol,
    pub direction: TransferDirection,
    pub host_key: String,
    pub host_label: String,
    pub name: String,
    pub local_path: String,
    pub remote_path: String,
    pub total_bytes: Option<u64>,
    pub done_bytes: u64,
    pub checkpoint_acked: u64,
    pub is_dir: bool,
    pub rate_bps: f64,
    pub eta: Option<Duration>,
    pub status: TransferStatus,
    pub error_text: String,
    pub partial_name: String,
    pub local_dev: Option<u64>,
    pub local_ino: Option<u64>,
    pub write_seq: u64,
    pub created_at: i64,
    pub updated_at: i64,
    pub live: Option<LiveSource>,
}

impl UnifiedTransferRow {
    pub fn to_ledger_entry(&self) -> TransferLedgerEntry {
        TransferLedgerEntry {
            id: self.id.clone(),
            protocol: self.protocol,
            direction: self.direction,
            host_key: self.host_key.clone(),
            host_label: self.host_label.clone(),
            name: self.name.clone(),
            local_path: self.local_path.clone(),
            remote_path: self.remote_path.clone(),
            total_bytes: self.total_bytes,
            done_bytes: self.done_bytes,
            checkpoint_acked: self.checkpoint_acked,
            is_dir: self.is_dir,
            status: self.status,
            error_text: self.error_text.clone(),
            partial_name: self.partial_name.clone(),
            local_dev: self.local_dev,
            local_ino: self.local_ino,
            write_seq: self.write_seq,
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TransferSummary {
    pub active: usize,
    /// Transfers running through a live handle (this process, any window): the count the rail's
    /// badge shows too (`unified_active_transfers`). `active` also counts ledger rows that say
    /// Active or Paused with no live handle here.
    pub running: usize,
    pub interrupted: usize,
    pub history: usize,
}

impl TransferSummary {
    /// The short line under History's title: what runs (it is not listed here: it is in the
    /// strips under the file lists) and what waits to be resumed.
    pub fn panel_text(self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if self.running > 0 {
            parts.push(format!("{} running, under the file lists", self.running));
        }
        if self.interrupted > 0 {
            parts.push(format!("{} interrupted", self.interrupted));
        }
        if parts.is_empty() {
            return if self.history > 0 {
                "Nothing running".to_string()
            } else {
                String::new()
            };
        }
        parts.join(" \u{00b7} ")
    }
}

pub fn row_from_ledger(entry: &TransferLedgerEntry) -> UnifiedTransferRow {
    UnifiedTransferRow {
        id: entry.id.clone(),
        protocol: entry.protocol,
        direction: entry.direction,
        host_key: entry.host_key.clone(),
        host_label: display_text(&entry.host_label, 80),
        name: display_text(&entry.name, 120),
        local_path: entry.local_path.clone(),
        remote_path: entry.remote_path.clone(),
        total_bytes: entry.total_bytes,
        done_bytes: entry.done_bytes,
        checkpoint_acked: entry.checkpoint_acked,
        is_dir: entry.is_dir,
        rate_bps: 0.0,
        eta: None,
        status: entry.status,
        error_text: display_text(&entry.error_text, 160),
        partial_name: entry.partial_name.clone(),
        local_dev: entry.local_dev,
        local_ino: entry.local_ino,
        write_seq: entry.write_seq,
        created_at: entry.created_at,
        updated_at: entry.updated_at,
        live: None,
    }
}

pub fn row_from_sftp(
    snap: &LiveSftpSnapshot,
    files: WeakEntity<FilesView>,
    now_ms: i64,
) -> UnifiedTransferRow {
    let status = match snap.state {
        RowState::Queued | RowState::Running | RowState::Retrying => TransferStatus::Active,
        RowState::Paused | RowState::WaitingForAnswer => TransferStatus::Paused,
        RowState::Completed if snap.skipped.is_some() => TransferStatus::Skipped,
        RowState::Completed => TransferStatus::Completed,
        RowState::Failed => TransferStatus::Failed,
        RowState::Cancelled => TransferStatus::Cancelled,
    };
    UnifiedTransferRow {
        id: snap.ledger_id.clone(),
        protocol: TransferProtocol::Sftp,
        direction: snap.direction,
        host_key: snap.host_key.clone(),
        host_label: display_text(&snap.host_label, 80),
        name: display_text(&snap.name, 120),
        local_path: snap.local_path.clone(),
        remote_path: snap.remote_path.clone(),
        total_bytes: snap.bytes_total,
        done_bytes: snap.bytes_done,
        checkpoint_acked: 0,
        is_dir: snap.is_dir,
        rate_bps: snap.rate,
        eta: snap.eta,
        status,
        error_text: match (&snap.error, snap.skipped) {
            (Some(e), _) => display_text(e, 160),
            (None, Some(kind)) => skip_error_text(kind).unwrap_or_default().to_string(),
            _ => String::new(),
        },
        partial_name: String::new(),
        local_dev: None,
        local_ino: None,
        write_seq: 0,
        created_at: snap.created_at,
        updated_at: now_ms,
        live: Some(LiveSource::Sftp {
            files,
            id: snap.transfer_id,
            row_state: snap.state.clone(),
            online: snap.online,
            skipped: snap.skipped,
            resume_text: snap.resume_text.clone(),
        }),
    }
}

pub fn row_from_inband(
    snap: &LiveInbandSnapshot,
    term: WeakEntity<TerminalView>,
    now_ms: i64,
) -> UnifiedTransferRow {
    UnifiedTransferRow {
        id: snap.ledger_id.clone(),
        protocol: snap.protocol,
        direction: snap.direction,
        host_key: snap.host_key.clone(),
        host_label: display_text(&snap.host_label, 80),
        name: display_text(&snap.name, 120),
        local_path: snap.local_path.clone(),
        remote_path: String::new(),
        total_bytes: snap.bytes_total,
        done_bytes: snap.bytes_done,
        checkpoint_acked: 0,
        is_dir: false,
        rate_bps: snap.rate_bps,
        eta: None,
        status: TransferStatus::Active,
        error_text: String::new(),
        partial_name: String::new(),
        local_dev: None,
        local_ino: None,
        write_seq: 0,
        created_at: snap.created_at,
        updated_at: now_ms,
        live: Some(LiveSource::Inband {
            term,
            cancelling: snap.cancelling,
        }),
    }
}

/// The order of the merged list: what runs here first (the strips draw it), then what waits to
/// be resumed (interrupted rows and orphans), then the rest; newest first within each.
fn sort_rank(row: &UnifiedTransferRow) -> u8 {
    let live = row.live.is_some();
    if is_running(live, row.status) {
        0
    } else if row.status == TransferStatus::Interrupted || is_orphan(live, row.status) {
        1
    } else {
        2
    }
}

/// Merge live in-memory rows with persisted SQLite ledger entries, deduplicating persisted rows
/// whose `id` is already represented in `live`.
pub fn merge_unified_rows(
    live: &[UnifiedTransferRow],
    persisted: &[TransferLedgerEntry],
) -> Vec<UnifiedTransferRow> {
    let mut live_ids: HashSet<&str> = HashSet::with_capacity(live.len());
    let mut out: Vec<UnifiedTransferRow> = Vec::with_capacity(live.len() + persisted.len());
    for row in live {
        if !row.id.is_empty() {
            live_ids.insert(row.id.as_str());
        }
        out.push(row.clone());
    }
    for entry in persisted {
        if !entry.id.is_empty() && live_ids.contains(entry.id.as_str()) {
            continue;
        }
        out.push(row_from_ledger(entry));
    }
    out.sort_by(|a, b| {
        sort_rank(a)
            .cmp(&sort_rank(b))
            .then_with(|| b.updated_at.cmp(&a.updated_at))
            .then_with(|| b.created_at.cmp(&a.created_at))
            .then_with(|| b.id.cmp(&a.id))
    });
    out
}

/// Does a row count as running? It has a live handle in this process (any window) and is active
/// or paused. The rail's badge counts the same thing.
pub fn is_running(live: bool, status: TransferStatus) -> bool {
    live && matches!(status, TransferStatus::Active | TransferStatus::Paused)
}

pub fn summarize_rows(rows: &[UnifiedTransferRow]) -> TransferSummary {
    let mut out = TransferSummary::default();
    for r in rows {
        if is_running(r.live.is_some(), r.status) {
            out.running += 1;
        }
        match r.status {
            TransferStatus::Active | TransferStatus::Paused => out.active += 1,
            TransferStatus::Interrupted => out.interrupted += 1,
            TransferStatus::Completed
            | TransferStatus::Skipped
            | TransferStatus::Failed
            | TransferStatus::Cancelled => {
                out.history += 1;
            }
        }
    }
    out
}

pub fn progress_fraction(row: &UnifiedTransferRow) -> Option<f32> {
    let total = row.total_bytes?;
    if total == 0 {
        return Some(if row.status == TransferStatus::Completed {
            1.0
        } else {
            0.0
        });
    }
    Some((row.done_bytes as f64 / total as f64).clamp(0.0, 1.0) as f32)
}

pub fn detail_line(row: &UnifiedTransferRow) -> String {
    let mut parts: Vec<String> = Vec::new();
    match &row.live {
        Some(LiveSource::Sftp {
            row_state,
            online,
            skipped,
            resume_text,
            ..
        }) => {
            let st = match row_state {
                RowState::Queued | RowState::Running | RowState::Retrying if !*online => {
                    "Waiting for connection"
                }
                RowState::Completed if skipped.is_some() => {
                    skipped.map_or("Skipped", SkipKind::word)
                }
                _ => row_state.word(),
            };
            parts.push(st.to_string());
            if let Some(t) = resume_text {
                parts.push(t.clone());
            }
        }
        Some(LiveSource::Inband { cancelling, .. }) => {
            parts.push(if *cancelling {
                "Cancelling...".to_string()
            } else {
                "Running".to_string()
            });
        }
        None if is_orphan(false, row.status) => parts.push(ORPHAN_TEXT.to_string()),
        None => parts.push(row.status.label().to_string()),
    }
    match row.total_bytes {
        Some(total) if total > 0 => {
            let pct =
                ((row.done_bytes as f64 / total as f64).clamp(0.0, 1.0) * 100.0).round() as u32;
            parts.push(format!(
                "{} / {} ({pct}%)",
                format_size(row.done_bytes),
                format_size(total)
            ));
        }
        _ if row.done_bytes > 0 => {
            parts.push(format_size(row.done_bytes));
        }
        _ => {}
    }
    if row.rate_bps > 0.0 && row.status == TransferStatus::Active {
        parts.push(format_rate(row.rate_bps));
    }
    if let Some(eta) = row.eta
        && row.status == TransferStatus::Active
    {
        parts.push(format!("ETA {}", format_eta(Some(eta))));
    }
    if !row.error_text.is_empty() && row.status != TransferStatus::Completed {
        parts.push(row.error_text.clone());
    }
    parts.join(" \u{00b7} ")
}

/// Whether "Clear finished" has something to clear.
pub fn has_clearable(rows: &[UnifiedTransferRow]) -> bool {
    rows.iter().any(|r| {
        matches!(
            r.status,
            TransferStatus::Completed | TransferStatus::Skipped | TransferStatus::Cancelled
        )
    })
}

/// What a button on a transfer row does. History and the strips offer the same ones.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowAction {
    Pause,
    Resume,
    Cancel,
    /// A live SFTP transfer that failed: start it again.
    Retry,
    /// An interrupted transfer from the ledger: continue it.
    ResumeSaved,
    /// A failed transfer from the ledger: start it again.
    RetrySaved,
    /// Take a finished row out of the ledger.
    Remove,
    /// A finished transfer whose local path is known: open its folder in the system file
    /// manager ([`folder_to_show`]).
    ShowInFolder,
}

impl RowAction {
    pub fn label(self) -> &'static str {
        match self {
            RowAction::Pause => "Pause",
            RowAction::Resume | RowAction::ResumeSaved => "Resume",
            RowAction::Cancel => "Cancel",
            RowAction::Retry | RowAction::RetrySaved => "Retry",
            RowAction::Remove => REMOVE_LABEL,
            RowAction::ShowInFolder => "Show in folder",
        }
    }

    /// Drawn as the accent button (the ones that continue a transfer).
    pub fn is_primary(self) -> bool {
        matches!(
            self,
            RowAction::Resume | RowAction::Retry | RowAction::ResumeSaved | RowAction::RetrySaved
        )
    }
}

/// Where a row's controls come from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActionSource {
    /// A ledger row without a live handle in this process.
    Saved,
    Sftp(RowState),
    Inband {
        cancelling: bool,
    },
}

impl ActionSource {
    pub fn of(row: &UnifiedTransferRow) -> ActionSource {
        match &row.live {
            Some(LiveSource::Sftp { row_state, .. }) => ActionSource::Sftp(row_state.clone()),
            Some(LiveSource::Inband { cancelling, .. }) => ActionSource::Inband {
                cancelling: *cancelling,
            },
            None => ActionSource::Saved,
        }
    }
}

/// The buttons a row offers, in order. `has_paths`: both the local and the remote path are known
/// (what resuming from the ledger needs).
pub fn actions_for(
    src: ActionSource,
    protocol: TransferProtocol,
    status: TransferStatus,
    has_paths: bool,
) -> Vec<RowAction> {
    let mut out = Vec::new();
    match src {
        ActionSource::Sftp(st) => {
            if st.can_pause() {
                out.push(RowAction::Pause);
            }
            if st.can_resume() {
                out.push(RowAction::Resume);
            }
            if st.can_cancel() {
                out.push(RowAction::Cancel);
            }
            if st.can_retry() {
                out.push(RowAction::Retry);
            }
        }
        ActionSource::Inband { cancelling } => {
            if !cancelling {
                out.push(RowAction::Cancel);
            }
        }
        ActionSource::Saved => {
            if protocol == TransferProtocol::Sftp && has_paths {
                match status {
                    TransferStatus::Interrupted => out.push(RowAction::ResumeSaved),
                    TransferStatus::Failed => out.push(RowAction::RetrySaved),
                    _ => {}
                }
            }
            // Any row nothing here runs can be taken out, an orphan (`is_orphan`) included: no
            // window of this process owns it.
            out.push(RowAction::Remove);
        }
    }
    out
}

/// The buttons of `row`: those of [`actions_for`], with Show in folder first on a finished
/// transfer whose local path is known ([`folder_to_show`]).
pub fn row_actions(row: &UnifiedTransferRow) -> Vec<RowAction> {
    let mut out = actions_for(
        ActionSource::of(row),
        row.protocol,
        row.status,
        !row.local_path.is_empty() && !row.remote_path.is_empty(),
    );
    if folder_to_show(row).is_some() {
        out.insert(0, RowAction::ShowInFolder);
    }
    out
}

/// The local folder Show in folder opens for `row`: for a finished download or upload with a
/// local path, the folder that holds the file (a folder transfer: that folder itself). None for
/// a transfer that did not finish or has no usable local path. Whether it is still there is
/// checked when it is opened, off the UI thread.
pub fn folder_to_show(row: &UnifiedTransferRow) -> Option<std::path::PathBuf> {
    if row.status != TransferStatus::Completed || row.local_path.trim().is_empty() {
        return None;
    }
    let p = std::path::Path::new(&row.local_path);
    // A relative path names a folder of whatever the working directory is: not offered.
    if !p.is_absolute() {
        return None;
    }
    if row.is_dir {
        return Some(p.to_path_buf());
    }
    p.parent()
        .filter(|d| !d.as_os_str().is_empty())
        .map(std::path::Path::to_path_buf)
}

/// A key for the button of `action` on the row `row_id`, for the element id: the row's own identity,
/// not its place in the list, so a re-sort between press and release cannot hand a click to
/// another row's button.
pub fn action_key(row_id: &str, action: RowAction) -> u64 {
    // FNV-1a: the same on every run and platform.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in row_id
        .bytes()
        .chain(std::iter::once(0xff))
        .chain(std::iter::once(action as u8))
    {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Take the buttons that start a saved transfer again off a row that is already being resumed
/// (in any window), so it cannot be started twice.
pub fn without_resume_when_pending(actions: Vec<RowAction>, pending: bool) -> Vec<RowAction> {
    if !pending {
        return actions;
    }
    actions
        .into_iter()
        .filter(|a| !matches!(a, RowAction::ResumeSaved | RowAction::RetrySaved))
        .collect()
}

/// How many History rows are drawn at first, and how many more each "Show more" adds. The
/// ledger keeps up to `MAX_LEDGER_ENTRIES`; all of them can be reached this way.
pub const HISTORY_PAGE: usize = 50;

/// How many of History's rows each chip finds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HistoryCounts {
    pub all: usize,
    pub done: usize,
    pub failed: usize,
    pub interrupted: usize,
}

impl HistoryCounts {
    pub fn of(self, f: TransferFilter) -> usize {
        match f {
            TransferFilter::All => self.all,
            TransferFilter::Done => self.done,
            TransferFilter::Failed => self.failed,
            TransferFilter::Interrupted => self.interrupted,
        }
    }

    /// The chips worth drawing: none when the rows are all of one kind (the chips would only
    /// repeat the list), else All, the kinds that have rows, and the selected one.
    pub fn chips(self, selected: TransferFilter) -> Vec<TransferFilter> {
        let kinds = [
            TransferFilter::Done,
            TransferFilter::Failed,
            TransferFilter::Interrupted,
        ];
        let non_empty = kinds.iter().filter(|f| self.of(**f) > 0).count();
        if non_empty < 2 && selected == TransferFilter::All {
            return Vec::new();
        }
        TransferFilter::ALL
            .iter()
            .copied()
            .filter(|f| *f == TransferFilter::All || *f == selected || self.of(*f) > 0)
            .collect()
    }
}

pub fn history_counts(rows: &[UnifiedTransferRow]) -> HistoryCounts {
    let mut c = HistoryCounts::default();
    for r in rows {
        for f in TransferFilter::ALL {
            if f.matches(r.live.is_some(), r.status) {
                match f {
                    TransferFilter::All => c.all += 1,
                    TransferFilter::Done => c.done += 1,
                    TransferFilter::Failed => c.failed += 1,
                    TransferFilter::Interrupted => c.interrupted += 1,
                }
            }
        }
    }
    c
}

/// History's list for the merged `rows`: the indexes of the rows `filter` finds (never one
/// that runs), at most `limit` of them, and how many more there are.
pub fn history_list(
    rows: &[UnifiedTransferRow],
    filter: TransferFilter,
    limit: usize,
) -> (Vec<usize>, usize) {
    let all: Vec<usize> = (0..rows.len())
        .filter(|&i| filter.matches(rows[i].live.is_some(), rows[i].status))
        .collect();
    let more = all.len().saturating_sub(limit);
    (all.into_iter().take(limit).collect(), more)
}

/// What the reader chose in History: the chip and how many rows are drawn. The window's root
/// keeps it, so it survives History being rebuilt (a tab switch drops the panel while it is not
/// drawn) for the rest of the session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HistoryView {
    pub filter: TransferFilter,
    /// Rows drawn: a multiple of `HISTORY_PAGE`, at least one page.
    pub limit: usize,
}

impl Default for HistoryView {
    fn default() -> Self {
        HistoryView {
            filter: TransferFilter::All,
            limit: HISTORY_PAGE,
        }
    }
}

impl HistoryView {
    /// Another chip: back to one page.
    pub fn with_filter(self, filter: TransferFilter) -> Self {
        if filter == self.filter {
            return self;
        }
        HistoryView {
            filter,
            limit: HISTORY_PAGE,
        }
    }

    pub fn more(self) -> Self {
        HistoryView {
            limit: self.limit.saturating_add(HISTORY_PAGE),
            ..self
        }
    }

    /// The list now has `n` rows for the chip: a limit past them shrinks to the pages they need
    /// (at least one), so rows that come later are not all drawn at once without "Show more".
    pub fn clamped(self, n: usize) -> Self {
        let pages = n.div_ceil(HISTORY_PAGE).max(1);
        HistoryView {
            limit: self.limit.min(pages * HISTORY_PAGE).max(HISTORY_PAGE),
            ..self
        }
    }
}

pub fn more_text(n: usize) -> String {
    format!("Show {} more", n.min(HISTORY_PAGE))
}

/// The count on the rail's Files icon (History is its tab): a number while something runs,
/// "9+" past nine.
pub fn badge_text(running: usize) -> Option<String> {
    match running {
        0 => None,
        1..=9 => Some(running.to_string()),
        _ => Some("9+".to_string()),
    }
}

/// The sentence for the tooltip of that badge.
pub fn badge_tip(counts: TransferCounts) -> Option<String> {
    counts.sentence()
}

/// Unfinished transfers in every window (the one number the status bar, the Files icon and the
/// widgets panel show), and how many of them are paused or waiting for an answer: those are
/// counted, but nothing is moving on them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TransferCounts {
    pub unfinished: usize,
    pub paused: usize,
}

impl TransferCounts {
    pub fn plus(self, other: Self) -> Self {
        Self {
            unfinished: self.unfinished + other.unfinished,
            paused: self.paused + other.paused,
        }
    }

    /// "3 in all windows" or "3 in all windows (1 paused)"; `None` when there is nothing.
    pub fn in_all_windows(self) -> Option<String> {
        if self.unfinished == 0 {
            return None;
        }
        let paused = if self.paused > 0 {
            format!(" ({} paused)", self.paused)
        } else {
            String::new()
        };
        Some(format!("{} in all windows{paused}", self.unfinished))
    }

    /// The same with its noun: "1 transfer in all windows", "3 transfers in all windows (1 paused)".
    pub fn sentence(self) -> Option<String> {
        let n = self.in_all_windows()?;
        let (num, rest) = n.split_once(' ')?;
        let noun = if self.unfinished == 1 {
            "transfer"
        } else {
            "transfers"
        };
        Some(format!("{num} {noun} {rest}"))
    }
}

/// The short second line of a row in the panel view: state (when it is not simply running),
/// progress, rate, the error if any, and the host last (it is the part that can be cut off).
pub fn panel_detail_line(row: &UnifiedTransferRow) -> String {
    let mut parts: Vec<String> = Vec::new();
    match (&row.live, row.status) {
        (None, st) if is_orphan(false, st) => parts.push(ORPHAN_TEXT.to_string()),
        (
            Some(LiveSource::Sftp {
                row_state, online, ..
            }),
            TransferStatus::Active,
        ) if !*online && !matches!(row_state, RowState::Completed) => {
            parts.push("Waiting for connection".to_string());
        }
        (Some(LiveSource::Inband { cancelling, .. }), TransferStatus::Active) if *cancelling => {
            parts.push("Cancelling...".to_string());
        }
        (_, TransferStatus::Active) => {}
        (
            Some(LiveSource::Sftp {
                row_state, skipped, ..
            }),
            _,
        ) if *row_state == RowState::WaitingForAnswer || skipped.is_some() => {
            parts.push(match skipped {
                Some(k) => k.word().to_string(),
                None => row_state.word().to_string(),
            });
        }
        (_, other) => parts.push(other.label().to_string()),
    }
    match row.total_bytes {
        Some(total) if total > 0 && row.status == TransferStatus::Completed => {
            parts.push(format_size(total));
        }
        Some(total) if total > 0 => {
            let pct =
                ((row.done_bytes as f64 / total as f64).clamp(0.0, 1.0) * 100.0).round() as u32;
            parts.push(format!("{pct}%"));
        }
        _ if row.done_bytes > 0 => parts.push(format_size(row.done_bytes)),
        _ => {}
    }
    if row.rate_bps > 0.0 && row.status == TransferStatus::Active {
        parts.push(format_rate(row.rate_bps));
    }
    if !row.error_text.is_empty() && row.status != TransferStatus::Completed {
        parts.push(row.error_text.clone());
    }
    if !row.host_label.is_empty() {
        parts.push(row.host_label.clone());
    }
    parts.join(" \u{00b7} ")
}

/// The colour of a status (the progress bar, the arrow). The words say it too.
pub fn status_color(status: TransferStatus, p: &Palette) -> nekoterm_store::Color {
    match status {
        TransferStatus::Active => p.accent,
        TransferStatus::Paused | TransferStatus::Interrupted => p.warn,
        TransferStatus::Completed => p.ok,
        TransferStatus::Skipped => p.warn,
        TransferStatus::Failed => p.danger,
        TransferStatus::Cancelled => p.text_dim,
    }
}

/// Clamp a transfer progress fraction into `[0.0, 1.0]`, mapping `NaN` to `0.0`.
pub(crate) fn clamp_progress(frac: f32) -> f32 {
    if frac.is_nan() {
        0.0
    } else {
        frac.clamp(0.0, 1.0)
    }
}

/// Shared progress bar for transfer rows across `TransferStrip`, `TransfersPanel`, and `FilesView`.
pub(crate) fn transfer_progress_bar(
    frac: f32,
    fill: nekoterm_store::Color,
    p: &Palette,
) -> impl IntoElement {
    let clamped = clamp_progress(frac);
    div()
        .w_full()
        .h(px(3.0))
        .rounded(px(2.0))
        .bg(hsla(p.border))
        .overflow_hidden()
        .child(div().h_full().w(gpui::relative(clamped)).bg(hsla(fill)))
}

/// Shared ledger write-failure banner for `TransfersPanel` and `FilesView`.
pub(crate) fn ledger_error_banner(id: &'static str, err: &str, p: &Palette) -> impl IntoElement {
    div()
        .id(id)
        .px(px(8.0))
        .py(px(4.0))
        .text_size(px(T_CAPTION))
        .text_color(hsla(p.danger))
        .child(err.to_string())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SmallBtnStyle {
    /// Accent-filled primary transfer action (e.g. Resume / Retry).
    Primary,
    /// Subtle hover-filled secondary transfer action (e.g. Pause / Cancel / Remove).
    Secondary,
    /// Bordered toolbar / panel button (`FilesView`) with enabled/disabled state.
    Toolbar(bool),
}

pub(crate) fn small_btn(
    id: impl Into<gpui::ElementId>,
    label: impl Into<gpui::SharedString>,
    style: SmallBtnStyle,
    p: &Palette,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> gpui::Stateful<gpui::Div> {
    let label: gpui::SharedString = label.into();
    let base = div().id(id).px(px(7.0)).rounded(px(R_CONTROL));
    match style {
        SmallBtnStyle::Primary | SmallBtnStyle::Secondary => {
            let primary = style == SmallBtnStyle::Primary;
            let (bg, fg) = if primary {
                (p.accent, text_on(p.accent))
            } else {
                (p.hover, p.text)
            };
            let hover_bg = if primary { p.accent } else { p.border };
            // The cross says nothing by itself.
            let tip = (label.as_ref() == REMOVE_LABEL).then_some("Remove from the list");
            base.when_some(tip, |d, t| d.tooltip(chrome_tooltip(t, *p)))
                .py(px(2.0))
                .bg(hsla(bg))
                .hover(move |s| s.bg(hsla(hover_bg)))
                .text_color(hsla(fg))
                .text_size(px(T_CAPTION))
                .cursor_pointer()
                .on_click(on_click)
                .child(label)
        }
        SmallBtnStyle::Toolbar(enabled) => {
            let mut b = base
                .h(px(22.0))
                .flex_none()
                .whitespace_nowrap()
                .flex_items_center()
                .border_1()
                .border_color(hsla(p.border))
                .bg(hsla(p.raised))
                .text_size(px(T_SMALL))
                .text_color(hsla(if enabled { p.text } else { p.text_dim }))
                .child(label);
            if enabled {
                let hover = p.hover;
                b = b
                    .cursor_pointer()
                    .hover(move |s| s.bg(hsla(hover)))
                    .on_click(on_click);
            } else {
                b = b.opacity(0.55);
            }
            b
        }
    }
}

/// Build the hover tooltip for a unified transfer row.
pub(crate) fn unified_row_tooltip(row: &UnifiedTransferRow, include_direction: bool) -> String {
    let mut tip = if include_direction {
        format!("{} ({})", row.name, row.direction.as_str())
    } else {
        row.name.clone()
    };
    if !row.host_label.is_empty() {
        tip.push('\n');
        tip.push_str(&row.host_label);
    }
    tip.push('\n');
    tip.push_str(&detail_line(row));
    tip
}

/// Surface-specific configuration for [`render_unified_transfer_row`].
pub(crate) struct UnifiedRowView {
    pub row_id: gpui::ElementId,
    pub debug_selector: Option<String>,
    pub action_prefix: &'static str,
    pub color: nekoterm_store::Color,
    pub show_progress: bool,
    pub tooltip: String,
    pub selected: bool,
    pub border_top: bool,
    pub py: f32,
    pub right_pad: f32,
}

type RowClickFn = Box<dyn Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App)>;

/// Shared row layout for `TransferStrip` and `TransfersPanel`.
pub(crate) fn render_unified_transfer_row(
    row: &UnifiedTransferRow,
    view: UnifiedRowView,
    offered: Vec<RowAction>,
    on_action: impl Fn(RowAction, &mut Window, &mut gpui::App) + 'static,
    extra_action: Option<AnyElement>,
    on_click: Option<RowClickFn>,
    p: &Palette,
) -> AnyElement {
    let on_action = Rc::new(on_action);
    let mut actions = div().hbox_center().gap(px(3.0)).flex_none();
    for action in offered {
        let cb = on_action.clone();
        let style = if action.is_primary() {
            SmallBtnStyle::Primary
        } else {
            SmallBtnStyle::Secondary
        };
        let sel = format!("{}-{}-{}", view.action_prefix, row.id, action.label());
        actions = actions.child(
            small_btn(
                (view.action_prefix, action_key(&row.id, action)),
                action.label(),
                style,
                p,
                move |_e, window, cx| {
                    cx.stop_propagation();
                    cb(action, window, cx);
                },
            )
            .debug_selector(move || sel.clone()),
        );
    }
    if let Some(extra) = extra_action {
        actions = actions.child(extra);
    }
    let first = div()
        .hbox_center()
        .gap(px(4.0))
        .w_full()
        .child(
            div()
                .flex_none()
                .text_color(hsla(view.color))
                .text_size(px(12.0))
                .child(row.direction.arrow()),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(T_SMALL))
                .text_color(hsla(p.text))
                .child(row.name.clone()),
        )
        .child(actions);
    let mut col = div().vbox().gap(px(2.0)).w_full().child(first);
    if view.show_progress
        && let Some(frac) = progress_fraction(row)
    {
        col = col.child(transfer_progress_bar(frac, view.color, p));
    }
    col = col.child(
        div()
            .w_full()
            .overflow_hidden()
            .whitespace_nowrap()
            .text_ellipsis()
            .text_size(px(T_CAPTION))
            .text_color(if row.status == TransferStatus::Failed {
                hsla(p.danger)
            } else {
                hsla(p.text_dim)
            })
            .child(panel_detail_line(row)),
    );
    let mut el = div()
        .id(view.row_id)
        .w_full()
        .pl(px(8.0))
        .pr(px(view.right_pad))
        .py(px(view.py))
        .border_color(hsla(p.border))
        .tooltip(chrome_tooltip(view.tooltip, *p))
        .child(col);
    el = if view.border_top {
        el.border_t_1()
    } else {
        el.border_b_1()
    };
    if let Some(sel) = view.debug_selector {
        el = el.debug_selector(move || sel.clone());
    }
    if let Some(on_click) = on_click {
        el = el.on_click(move |ev, window, cx| on_click(ev, window, cx));
    }
    if view.selected {
        el = el.bg(hsla(p.selected));
    }
    el.into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ledger_entry(
        id: &str,
        protocol: TransferProtocol,
        direction: TransferDirection,
        status: TransferStatus,
        updated_at: i64,
    ) -> TransferLedgerEntry {
        TransferLedgerEntry {
            id: id.into(),
            protocol,
            direction,
            host_key: "host:alice@srv.example:22".into(),
            host_label: "srv.example".into(),
            name: format!("{id}.bin"),
            local_path: format!("/tmp/{id}.bin"),
            remote_path: format!("/srv/{id}.bin"),
            total_bytes: Some(1000),
            done_bytes: 500,
            checkpoint_acked: 256,
            is_dir: false,
            status,
            error_text: String::new(),
            partial_name: ".part.0123456789abcdef.nekopart".into(),
            local_dev: Some(1),
            local_ino: Some(2),
            write_seq: 4,
            created_at: updated_at,
            updated_at,
        }
    }

    /// `r` with a live handle in this process (an in-band one: no app needed to make it).
    fn here(mut r: UnifiedTransferRow) -> UnifiedTransferRow {
        r.live = Some(LiveSource::Inband {
            term: WeakEntity::new_invalid(),
            cancelling: false,
        });
        r
    }

    fn live_row(
        id: &str,
        protocol: TransferProtocol,
        status: TransferStatus,
        done_bytes: u64,
        updated_at: i64,
    ) -> UnifiedTransferRow {
        UnifiedTransferRow {
            id: id.into(),
            protocol,
            direction: TransferDirection::Download,
            host_key: "host:alice@srv.example:22".into(),
            host_label: "srv.example".into(),
            name: format!("{id}.bin"),
            local_path: format!("/tmp/{id}.bin"),
            remote_path: format!("/srv/{id}.bin"),
            total_bytes: Some(1000),
            done_bytes,
            checkpoint_acked: 0,
            is_dir: false,
            rate_bps: 4096.0,
            eta: Some(Duration::from_secs(5)),
            status,
            error_text: String::new(),
            partial_name: String::new(),
            local_dev: None,
            local_ino: None,
            write_seq: 0,
            created_at: updated_at,
            updated_at,
            live: None,
        }
    }

    #[test]
    fn merge_deduplicates_live_over_persisted_and_orders_by_priority() {
        let live = vec![
            live_row(
                "sftp:active",
                TransferProtocol::Sftp,
                TransferStatus::Active,
                750,
                900,
            ),
            live_row(
                "inband:zm",
                TransferProtocol::Zmodem,
                TransferStatus::Active,
                250,
                950,
            ),
        ];
        let persisted = vec![
            // Duplicate of live SFTP row with stale done_bytes=500 -> must be suppressed!
            ledger_entry(
                "sftp:active",
                TransferProtocol::Sftp,
                TransferDirection::Download,
                TransferStatus::Active,
                800,
            ),
            ledger_entry(
                "sftp:inter",
                TransferProtocol::Sftp,
                TransferDirection::Download,
                TransferStatus::Interrupted,
                700,
            ),
            ledger_entry(
                "trzsz:done",
                TransferProtocol::Trzsz,
                TransferDirection::Upload,
                TransferStatus::Completed,
                1000,
            ),
            ledger_entry(
                "sftp:fail",
                TransferProtocol::Sftp,
                TransferDirection::Upload,
                TransferStatus::Failed,
                600,
            ),
        ];

        let merged = merge_unified_rows(&live, &persisted);
        assert_eq!(merged.len(), 5);
        // Active first (newest first): inband:zm, sftp:active
        assert_eq!(merged[0].id, "inband:zm");
        assert_eq!(merged[1].id, "sftp:active");
        assert_eq!(
            merged[1].done_bytes, 750,
            "live row wins over stale persisted row"
        );
        // Interrupted next
        assert_eq!(merged[2].id, "sftp:inter");
        // History next (newest first): trzsz:done, sftp:fail
        assert_eq!(merged[3].id, "trzsz:done");
        assert_eq!(merged[4].id, "sftp:fail");

        let summary = summarize_rows(&merged);
        assert_eq!(
            summary,
            TransferSummary {
                active: 2,
                running: 0,
                interrupted: 1,
                history: 2,
            }
        );
    }

    #[test]
    fn filter_tabs_select_expected_subsets_across_protocols() {
        let rows = merge_unified_rows(
            &[
                here(live_row(
                    "sftp:run",
                    TransferProtocol::Sftp,
                    TransferStatus::Active,
                    100,
                    10,
                )),
                here(live_row(
                    "sftp:pause",
                    TransferProtocol::Sftp,
                    TransferStatus::Paused,
                    200,
                    20,
                )),
                here(live_row(
                    "inband:trz",
                    TransferProtocol::Trzsz,
                    TransferStatus::Active,
                    300,
                    30,
                )),
            ],
            &[
                ledger_entry(
                    "sftp:int",
                    TransferProtocol::Sftp,
                    TransferDirection::Download,
                    TransferStatus::Interrupted,
                    40,
                ),
                ledger_entry(
                    "zm:ok",
                    TransferProtocol::Zmodem,
                    TransferDirection::Download,
                    TransferStatus::Completed,
                    50,
                ),
                ledger_entry(
                    "xm:err",
                    TransferProtocol::Xmodem,
                    TransferDirection::Upload,
                    TransferStatus::Failed,
                    60,
                ),
                ledger_entry(
                    "ym:can",
                    TransferProtocol::Ymodem,
                    TransferDirection::Upload,
                    TransferStatus::Cancelled,
                    70,
                ),
            ],
        );

        let ids = |f| {
            history_list(&rows, f, usize::MAX)
                .0
                .into_iter()
                .map(|i| rows[i].id.as_str())
                .collect::<Vec<_>>()
        };
        // History never lists what runs or is paused: those are in the strips.
        assert_eq!(
            ids(TransferFilter::All),
            ["sftp:int", "ym:can", "xm:err", "zm:ok"]
        );
        assert_eq!(ids(TransferFilter::Interrupted), ["sftp:int"]);
        assert_eq!(ids(TransferFilter::Done), ["zm:ok"]);
        assert_eq!(ids(TransferFilter::Failed), ["ym:can", "xm:err"]);
        assert_eq!(
            history_counts(&rows),
            HistoryCounts {
                all: 4,
                done: 1,
                failed: 2,
                interrupted: 1,
            }
        );
    }

    /// A row running here is not in History; the same row is, once it has finished (or failed,
    /// or was cut off).
    #[test]
    fn a_running_row_appears_in_history_once_it_finishes() {
        let mut r = here(row_of("x", TransferStatus::Active, 1));
        let listed = |r: &UnifiedTransferRow| {
            !history_list(std::slice::from_ref(r), TransferFilter::All, 10)
                .0
                .is_empty()
        };
        assert!(!listed(&r));
        r.status = TransferStatus::Paused;
        assert!(!listed(&r));
        for st in [
            TransferStatus::Completed,
            TransferStatus::Skipped,
            TransferStatus::Failed,
            TransferStatus::Cancelled,
            TransferStatus::Interrupted,
        ] {
            r.status = st;
            assert!(listed(&r), "{st:?}");
        }
        // No chip finds a row running here either.
        for f in TransferFilter::ALL {
            assert!(!f.matches(true, TransferStatus::Active), "{f:?}");
            assert!(!f.matches(true, TransferStatus::Paused), "{f:?}");
        }
    }

    /// Review finding: a ledger row marked active or paused that nothing in this process runs
    /// (another process's, or one whose last state never reached the ledger) was shown nowhere.
    /// It is in History under Interrupted, says so, and offers Remove only.
    #[test]
    fn an_orphan_active_row_is_in_history_as_not_running_here() {
        for st in [TransferStatus::Active, TransferStatus::Paused] {
            let orphan = row_from_ledger(&ledger_entry(
                "sftp:o",
                TransferProtocol::Sftp,
                TransferDirection::Download,
                st,
                5,
            ));
            assert!(is_orphan(false, st));
            assert!(in_history(false, st));
            assert!(!in_history(true, st), "running here: the strips show it");
            let rows = std::slice::from_ref(&orphan);
            assert_eq!(history_list(rows, TransferFilter::All, 10).0, [0]);
            assert_eq!(history_list(rows, TransferFilter::Interrupted, 10).0, [0]);
            assert!(history_list(rows, TransferFilter::Done, 10).0.is_empty());
            assert!(history_list(rows, TransferFilter::Failed, 10).0.is_empty());
            assert_eq!(history_counts(rows).interrupted, 1);
            assert_eq!(row_actions(&orphan), vec![RowAction::Remove]);
            assert!(panel_detail_line(&orphan).starts_with(ORPHAN_TEXT));
            assert!(detail_line(&orphan).starts_with(ORPHAN_TEXT));
            // The same row with a live handle here is not in History at all.
            assert!(
                history_list(&[here(orphan.clone())], TransferFilter::All, 10)
                    .0
                    .is_empty()
            );
        }
    }

    /// History's order: what waits to be resumed (interrupted rows, orphans) first, then the
    /// rest; newest first within each.
    #[test]
    fn history_lists_what_waits_first_then_newest_first() {
        let rows = merge_unified_rows(
            &[here(row_of("live-done", TransferStatus::Completed, 9))],
            &[
                ledger_entry(
                    "old-int",
                    TransferProtocol::Sftp,
                    TransferDirection::Upload,
                    TransferStatus::Interrupted,
                    1,
                ),
                ledger_entry(
                    "orphan",
                    TransferProtocol::Sftp,
                    TransferDirection::Upload,
                    TransferStatus::Active,
                    2,
                ),
                ledger_entry(
                    "new-fail",
                    TransferProtocol::Sftp,
                    TransferDirection::Upload,
                    TransferStatus::Failed,
                    8,
                ),
                ledger_entry(
                    "mid-done",
                    TransferProtocol::Sftp,
                    TransferDirection::Upload,
                    TransferStatus::Completed,
                    5,
                ),
            ],
        );
        let ids: Vec<&str> = history_list(&rows, TransferFilter::All, 10)
            .0
            .into_iter()
            .map(|i| rows[i].id.as_str())
            .collect();
        assert_eq!(
            ids,
            ["orphan", "old-int", "live-done", "new-fail", "mid-done"]
        );
    }

    #[test]
    fn history_draws_a_page_and_says_how_many_more() {
        let rows: Vec<UnifiedTransferRow> = (0..HISTORY_PAGE * 2 + 7)
            .map(|i| row_of(&format!("d{i}"), TransferStatus::Completed, i as i64))
            .collect();
        let (shown, more) = history_list(&rows, TransferFilter::All, HISTORY_PAGE);
        assert_eq!((shown.len(), more), (HISTORY_PAGE, HISTORY_PAGE + 7));
        assert_eq!(more_text(more), format!("Show {HISTORY_PAGE} more"));
        let (shown, more) = history_list(&rows, TransferFilter::All, HISTORY_PAGE * 2);
        assert_eq!((shown.len(), more), (HISTORY_PAGE * 2, 7));
        assert_eq!(more_text(more), "Show 7 more");
        let (shown, more) = history_list(&rows, TransferFilter::All, HISTORY_PAGE * 3);
        assert_eq!((shown.len(), more), (rows.len(), 0));
        // A chip that finds nothing.
        assert_eq!(
            history_list(&rows, TransferFilter::Failed, HISTORY_PAGE),
            (vec![], 0)
        );
    }

    #[test]
    fn the_history_view_pages_resets_on_a_chip_and_shrinks_with_the_list() {
        let v = HistoryView::default();
        assert_eq!((v.filter, v.limit), (TransferFilter::All, HISTORY_PAGE));
        let v = v.more().more();
        assert_eq!(v.limit, HISTORY_PAGE * 3);
        // Enough rows for all three pages: kept.
        assert_eq!(v.clamped(HISTORY_PAGE * 2 + 1), v);
        // Fewer: the pages they need, at least one.
        assert_eq!(v.clamped(HISTORY_PAGE + 1).limit, HISTORY_PAGE * 2);
        assert_eq!(v.clamped(3).limit, HISTORY_PAGE);
        assert_eq!(v.clamped(0).limit, HISTORY_PAGE);
        // Another chip: one page; the same chip: nothing changes.
        assert_eq!(v.with_filter(TransferFilter::All), v);
        let f = v.with_filter(TransferFilter::Failed);
        assert_eq!((f.filter, f.limit), (TransferFilter::Failed, HISTORY_PAGE));
    }

    #[test]
    fn chips_show_only_when_history_holds_more_than_one_kind() {
        let one_kind = HistoryCounts {
            all: 3,
            done: 3,
            failed: 0,
            interrupted: 0,
        };
        assert!(one_kind.chips(TransferFilter::All).is_empty());
        // A chip that is selected stays (its rows were cleared under it).
        assert_eq!(
            one_kind.chips(TransferFilter::Failed),
            [
                TransferFilter::All,
                TransferFilter::Done,
                TransferFilter::Failed
            ]
        );
        let mixed = HistoryCounts {
            all: 4,
            done: 3,
            failed: 0,
            interrupted: 1,
        };
        assert_eq!(
            mixed.chips(TransferFilter::All),
            [
                TransferFilter::All,
                TransferFilter::Done,
                TransferFilter::Interrupted
            ]
        );
        assert!(
            HistoryCounts::default()
                .chips(TransferFilter::All)
                .is_empty()
        );
    }

    #[test]
    fn row_from_ledger_sanitizes_untrusted_host_name_and_error() {
        let mut e = ledger_entry(
            "sftp:dirty",
            TransferProtocol::Sftp,
            TransferDirection::Download,
            TransferStatus::Failed,
            100,
        );
        e.host_label = "bad\u{202e}\x1b[31mhost".into();
        e.name = "evil\u{202e}\nfile.txt".into();
        e.error_text = "perm\x1b[0mdenied".into();
        let row = row_from_ledger(&e);
        assert!(!row.host_label.contains('\u{202e}'));
        assert!(!row.host_label.contains('\x1b'));
        assert!(!row.name.contains('\n'));
        assert!(!row.name.contains('\u{202e}'));
        assert!(!row.error_text.contains('\x1b'));
    }

    #[test]
    fn progress_fraction_clamps_and_handles_zero_byte_files() {
        let mut r = live_row("a", TransferProtocol::Sftp, TransferStatus::Active, 0, 1);
        r.total_bytes = Some(0);
        assert_eq!(progress_fraction(&r), Some(0.0));
        r.status = TransferStatus::Completed;
        assert_eq!(progress_fraction(&r), Some(1.0));
        r.total_bytes = Some(100);
        r.done_bytes = 250;
        assert_eq!(progress_fraction(&r), Some(1.0));
        r.total_bytes = None;
        assert_eq!(progress_fraction(&r), None);
    }

    #[test]
    fn detail_line_names_the_state_progress_and_error() {
        let mut r = live_row("a", TransferProtocol::Sftp, TransferStatus::Active, 500, 1);
        let line = detail_line(&r);
        // No live handle here: an orphan, said so.
        assert!(line.starts_with(ORPHAN_TEXT), "{line}");
        assert!(line.contains("50%"));
        r.status = TransferStatus::Failed;
        r.error_text = "permission denied".into();
        let failed = detail_line(&r);
        assert!(failed.contains("Failed"));
        assert!(failed.contains("permission denied"));
    }

    #[test]
    fn a_saved_row_survives_a_checkpoint_roundtrip() {
        let mut e = ledger_entry(
            "sftp:dir",
            TransferProtocol::Sftp,
            TransferDirection::Download,
            TransferStatus::Interrupted,
            50,
        );
        e.is_dir = true;
        e.checkpoint_acked = 123;
        e.write_seq = 9;
        let round = row_from_ledger(&e).to_ledger_entry();
        assert!(round.is_dir);
        assert_eq!(round.checkpoint_acked, 123);
        assert_eq!(round.write_seq, 9);
    }

    fn row_of(id: &str, status: TransferStatus, updated_at: i64) -> UnifiedTransferRow {
        live_row(id, TransferProtocol::Sftp, status, 100, updated_at)
    }

    #[test]
    fn badge_is_a_number_only_while_something_runs() {
        assert_eq!(badge_text(0), None);
        assert_eq!(badge_text(1).as_deref(), Some("1"));
        assert_eq!(badge_text(9).as_deref(), Some("9"));
        assert_eq!(badge_text(10).as_deref(), Some("9+"));
        assert_eq!(badge_text(400).as_deref(), Some("9+"));
        let c = |unfinished, paused| TransferCounts { unfinished, paused };
        assert_eq!(badge_tip(c(0, 0)), None);
        assert_eq!(
            badge_tip(c(1, 0)).as_deref(),
            Some("1 transfer in all windows")
        );
        assert_eq!(
            badge_tip(c(3, 1)).as_deref(),
            Some("3 transfers in all windows (1 paused)")
        );
        assert_eq!(
            c(3, 1).in_all_windows().as_deref(),
            Some("3 in all windows (1 paused)")
        );
        assert_eq!(c(2, 0).plus(c(1, 1)), c(3, 1));
    }

    #[test]
    fn actions_of_a_live_sftp_row_follow_its_state() {
        use RowAction::*;
        let acts = |st: RowState| {
            actions_for(
                ActionSource::Sftp(st),
                TransferProtocol::Sftp,
                TransferStatus::Active,
                true,
            )
        };
        assert_eq!(acts(RowState::Running), vec![Pause, Cancel]);
        assert_eq!(acts(RowState::Paused), vec![Resume, Cancel]);
        assert_eq!(acts(RowState::Failed), vec![Retry]);
        assert!(acts(RowState::Completed).is_empty());
    }

    #[test]
    fn actions_of_an_inband_row_are_cancel_until_it_is_cancelling() {
        let acts = |cancelling| {
            actions_for(
                ActionSource::Inband { cancelling },
                TransferProtocol::Zmodem,
                TransferStatus::Active,
                false,
            )
        };
        assert_eq!(acts(false), vec![RowAction::Cancel]);
        assert!(acts(true).is_empty());
    }

    #[test]
    fn actions_of_a_saved_row_resume_or_retry_and_removal_is_guarded() {
        use RowAction::*;
        let saved = |proto, st, paths| actions_for(ActionSource::Saved, proto, st, paths);
        let sftp = TransferProtocol::Sftp;
        assert_eq!(
            saved(sftp, TransferStatus::Interrupted, true),
            vec![ResumeSaved, Remove]
        );
        assert_eq!(
            saved(sftp, TransferStatus::Failed, true),
            vec![RetrySaved, Remove]
        );
        // No paths to resume from: only the removal.
        assert_eq!(saved(sftp, TransferStatus::Failed, false), vec![Remove]);
        // Not SFTP: never resumed.
        assert_eq!(
            saved(TransferProtocol::Zmodem, TransferStatus::Failed, true),
            vec![Remove]
        );
        assert_eq!(saved(sftp, TransferStatus::Completed, true), vec![Remove]);
        // An orphan (marked active or paused, nothing here runs it): Remove, never Resume or
        // Retry (another process may still be writing its partial file).
        assert_eq!(saved(sftp, TransferStatus::Active, true), vec![Remove]);
        assert_eq!(saved(sftp, TransferStatus::Paused, true), vec![Remove]);
    }

    #[test]
    fn row_actions_of_a_plain_saved_row_match_the_pure_rule() {
        let mut e = ledger_entry(
            "sftp:x",
            TransferProtocol::Sftp,
            TransferDirection::Upload,
            TransferStatus::Interrupted,
            1,
        );
        let row = row_from_ledger(&e);
        assert_eq!(
            row_actions(&row),
            vec![RowAction::ResumeSaved, RowAction::Remove]
        );
        e.local_path.clear();
        assert_eq!(row_actions(&row_from_ledger(&e)), vec![RowAction::Remove]);
    }

    #[test]
    fn a_finished_transfer_with_a_local_path_offers_show_in_folder() {
        // An absolute path on this system (a drive on Windows).
        let abs = |p: &str| {
            if cfg!(windows) {
                format!("C:{p}")
            } else {
                p.to_string()
            }
        };
        let mut r = live_row(
            "a",
            TransferProtocol::Sftp,
            TransferStatus::Completed,
            1000,
            1,
        );
        r.local_path = abs("/tmp/a.bin");
        assert_eq!(
            folder_to_show(&r),
            Some(std::path::PathBuf::from(abs("/tmp"))),
            "the folder that holds the file"
        );
        assert_eq!(row_actions(&r).first(), Some(&RowAction::ShowInFolder));
        assert_eq!(RowAction::ShowInFolder.label(), "Show in folder");
        assert!(!RowAction::ShowInFolder.is_primary());
        // A folder transfer: the folder itself.
        r.is_dir = true;
        r.local_path = abs("/tmp/photos");
        assert_eq!(
            folder_to_show(&r),
            Some(std::path::PathBuf::from(abs("/tmp/photos")))
        );
        // Not finished, or no local path (or only a bare name): not offered.
        for st in [
            TransferStatus::Active,
            TransferStatus::Failed,
            TransferStatus::Interrupted,
            TransferStatus::Cancelled,
        ] {
            let mut x = r.clone();
            x.status = st;
            assert_eq!(folder_to_show(&x), None, "{st:?}");
            assert!(!row_actions(&x).contains(&RowAction::ShowInFolder));
        }
        let mut x = r.clone();
        x.local_path = "  ".into();
        assert_eq!(folder_to_show(&x), None);
        x.is_dir = false;
        x.local_path = "a.bin".into();
        assert_eq!(folder_to_show(&x), None);
        // A relative path (a folder of whatever the working directory is): not offered.
        for (p, dir) in [("dl/a.bin", false), ("dl", true), ("./a.bin", false)] {
            x.local_path = p.into();
            x.is_dir = dir;
            assert_eq!(folder_to_show(&x), None, "{p}");
        }
        if cfg!(windows) {
            // Rooted but without a drive: relative to the current drive.
            x.local_path = "/tmp/a.bin".into();
            x.is_dir = false;
            assert_eq!(folder_to_show(&x), None);
        }
        // A finished saved row: Show in folder, then Remove.
        let mut e = ledger_entry(
            "sftp:y",
            TransferProtocol::Sftp,
            TransferDirection::Download,
            TransferStatus::Completed,
            1,
        );
        e.local_path = abs("/home/u/Downloads/y.bin");
        assert_eq!(
            row_actions(&row_from_ledger(&e)),
            vec![RowAction::ShowInFolder, RowAction::Remove]
        );
    }

    #[test]
    fn live_sftp_folder_snapshot_opens_folder_itself_in_show_in_folder() {
        let abs = |p: &str| {
            if cfg!(windows) {
                format!("C:{p}")
            } else {
                p.to_string()
            }
        };
        let make_snap = |is_dir: bool, local_path: String| LiveSftpSnapshot {
            transfer_id: SftpTransferId(1),
            ledger_id: "sftp:dir1".into(),
            host_key: "host:u@srv.example:22".into(),
            host_label: "srv.example".into(),
            name: "photos".into(),
            direction: TransferDirection::Download,
            state: RowState::Completed,
            online: true,
            bytes_done: 100,
            bytes_total: Some(100),
            rate: 0.0,
            eta: None,
            error: None,
            skipped: None,
            resume_text: None,
            route: crate::transfer_strip::StripRoute::Local,
            local_path,
            remote_path: "/srv/photos".into(),
            is_dir,
            created_at: 1,
        };

        let dir_row = row_from_sftp(
            &make_snap(true, abs("/tmp/photos")),
            WeakEntity::new_invalid(),
            2,
        );
        assert!(dir_row.is_dir);
        assert_eq!(
            folder_to_show(&dir_row),
            Some(std::path::PathBuf::from(abs("/tmp/photos"))),
            "a live folder transfer must open the folder itself"
        );

        let file_row = row_from_sftp(
            &make_snap(false, abs("/tmp/photos/a.jpg")),
            WeakEntity::new_invalid(),
            2,
        );
        assert!(!file_row.is_dir);
        assert_eq!(
            folder_to_show(&file_row),
            Some(std::path::PathBuf::from(abs("/tmp/photos"))),
            "a live file transfer opens its parent folder"
        );
    }

    #[test]
    fn panel_detail_is_short_and_ends_with_the_host() {
        let mut r = here(live_row(
            "a",
            TransferProtocol::Sftp,
            TransferStatus::Active,
            500,
            1,
        ));
        let d = panel_detail_line(&r);
        assert!(d.starts_with("50%"), "{d}");
        assert!(d.ends_with("srv.example"), "{d}");
        r.status = TransferStatus::Failed;
        r.error_text = "permission denied".into();
        let d = panel_detail_line(&r);
        assert!(d.starts_with("Failed"), "{d}");
        assert!(d.contains("permission denied"));
        // A finished row shows no rate.
        r.status = TransferStatus::Completed;
        r.error_text.clear();
        assert!(!panel_detail_line(&r).contains("/s"));
    }

    #[test]
    fn panel_summary_names_what_runs_and_what_waits() {
        let s = |running, interrupted, history| TransferSummary {
            active: running,
            running,
            interrupted,
            history,
        };
        assert_eq!(
            s(0, 0, 0).panel_text(),
            "",
            "the body already says there is nothing"
        );
        assert_eq!(s(0, 0, 4).panel_text(), "Nothing running");
        assert_eq!(s(2, 0, 4).panel_text(), "2 running, under the file lists");
        assert_eq!(
            s(1, 3, 0).panel_text(),
            "1 running, under the file lists \u{00b7} 3 interrupted"
        );
    }

    #[test]
    fn only_completed_and_cancelled_rows_can_be_cleared() {
        let rows = vec![
            row_of("a", TransferStatus::Failed, 1),
            row_of("b", TransferStatus::Active, 1),
        ];
        assert!(!has_clearable(&rows));
        assert!(has_clearable(&[row_of("c", TransferStatus::Completed, 1)]));
        assert!(has_clearable(&[row_of("c", TransferStatus::Cancelled, 1)]));
    }

    #[test]
    fn button_keys_follow_the_row_and_the_action_not_the_place() {
        use RowAction::*;
        let all = [
            Pause,
            Resume,
            Cancel,
            Retry,
            ResumeSaved,
            RetrySaved,
            Remove,
        ];
        // Same row, same action: the same key, however the list is ordered.
        assert_eq!(action_key("sftp:a", Remove), action_key("sftp:a", Remove));
        // Different actions of one row, and one action of different rows, differ.
        let mut keys: Vec<u64> = all.iter().map(|a| action_key("sftp:a", *a)).collect();
        keys.extend(all.iter().map(|a| action_key("sftp:b", *a)));
        let n = keys.len();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), n);
        // A row id that ends like another one starts does not run into it.
        assert_ne!(action_key("ab", Pause), action_key("a", Resume));
    }

    #[test]
    fn a_row_being_resumed_elsewhere_offers_no_second_resume() {
        use RowAction::*;
        let acts = vec![ResumeSaved, Remove];
        assert_eq!(without_resume_when_pending(acts.clone(), false), acts);
        assert_eq!(without_resume_when_pending(acts, true), vec![Remove]);
        assert_eq!(
            without_resume_when_pending(vec![RetrySaved, Remove], true),
            vec![Remove]
        );
        assert_eq!(without_resume_when_pending(vec![Pause], true), vec![Pause]);
    }

    #[test]
    fn running_needs_a_live_handle_and_an_active_or_paused_state() {
        assert!(is_running(true, TransferStatus::Active));
        assert!(is_running(true, TransferStatus::Paused));
        assert!(!is_running(true, TransferStatus::Failed));
        assert!(!is_running(true, TransferStatus::Completed));
        // A ledger row that says Active with no live handle is another process's: not counted.
        assert!(!is_running(false, TransferStatus::Active));
        let rows = vec![row_of("x", TransferStatus::Active, 1)];
        let s = summarize_rows(&rows);
        assert_eq!((s.active, s.running), (1, 0));
    }

    /// A skipped transfer is its own finished outcome: it is history (not active), it can be
    /// cleared, the Done chip finds it, and its row says "Skipped", not a success.
    #[test]
    fn a_skipped_transfer_is_finished_history_that_says_skipped() {
        let rows = vec![row_of("s", TransferStatus::Skipped, 1)];
        let s = summarize_rows(&rows);
        assert_eq!((s.active, s.history), (0, 1));
        assert!(has_clearable(&rows));
        assert!(TransferFilter::Done.matches(false, TransferStatus::Skipped));
        assert!(!TransferFilter::Failed.matches(false, TransferStatus::Skipped));
        assert_eq!(
            actions_for(
                ActionSource::Saved,
                TransferProtocol::Sftp,
                TransferStatus::Skipped,
                true
            ),
            vec![RowAction::Remove]
        );
        assert_eq!(TransferStatus::Skipped.label(), "Skipped");
        assert!(TransferStatus::Skipped.is_terminal());
        assert!(detail_line(&rows[0]).starts_with("Skipped"));
        // What was kept because nobody answered says so in the ledger.
        let mut r = row_of("n", TransferStatus::Skipped, 1);
        r.error_text = NO_ANSWER_TEXT.into();
        assert!(detail_line(&r).contains("Nobody answered"));
    }

    #[test]
    fn skipped_rows_carry_one_text_per_kind() {
        assert_eq!(skip_error_text(SkipKind::Kept), None);
        assert_eq!(skip_error_text(SkipKind::NoAnswer), Some(NO_ANSWER_TEXT));
        assert_eq!(
            skip_error_text(SkipKind::ChangedSinceScan),
            Some(CHANGED_SINCE_SCAN_TEXT)
        );
    }

    #[test]
    fn progress_bar_clamping_bounds_out_of_range_and_non_finite_values() {
        assert_eq!(clamp_progress(0.0), 0.0);
        assert_eq!(clamp_progress(0.42), 0.42);
        assert_eq!(clamp_progress(1.0), 1.0);
        assert_eq!(clamp_progress(-0.5), 0.0);
        assert_eq!(clamp_progress(2.5), 1.0);
        assert_eq!(clamp_progress(f32::NAN), 0.0);
        assert_eq!(clamp_progress(f32::NEG_INFINITY), 0.0);
        assert_eq!(clamp_progress(f32::INFINITY), 1.0);
    }

    #[test]
    fn unified_row_tooltip_formats_strip_and_history_headers() {
        let mut r = live_row(
            "sftp:tip",
            TransferProtocol::Sftp,
            TransferStatus::Active,
            500,
            100,
        );
        let strip_tip = unified_row_tooltip(&r, true);
        assert!(strip_tip.starts_with("sftp:tip.bin (download)\nsrv.example\n"));
        let panel_tip = unified_row_tooltip(&r, false);
        assert!(panel_tip.starts_with("sftp:tip.bin\nsrv.example\n"));

        r.host_label.clear();
        let no_host = unified_row_tooltip(&r, false);
        assert!(!no_host.contains("srv.example"));
        assert!(no_host.starts_with("sftp:tip.bin\n"));
    }
}

#[cfg(all(test, not(windows)))]
mod gpui_tests {
    use super::*;
    use gpui::{Context, Render, TestAppContext};
    use std::cell::{Cell, RefCell};

    struct UnifiedRowHarness {
        strip_row: UnifiedTransferRow,
        panel_row: UnifiedTransferRow,
        clicked_actions: Rc<RefCell<Vec<(&'static str, RowAction)>>>,
        panel_clicked: Rc<Cell<usize>>,
        toolbar_enabled_clicked: Rc<Cell<bool>>,
        toolbar_disabled_clicked: Rc<Cell<bool>>,
    }

    impl Render for UnifiedRowHarness {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let p = crate::ui::palette::current(cx);
            let a1 = self.clicked_actions.clone();
            let a2 = self.clicked_actions.clone();
            let panel_clicked = self.panel_clicked.clone();
            let tb_en = self.toolbar_enabled_clicked.clone();
            let tb_dis = self.toolbar_disabled_clicked.clone();
            div()
                .size_full()
                .vbox()
                .child(render_unified_transfer_row(
                    &self.strip_row,
                    UnifiedRowView {
                        row_id: (
                            "strip-row",
                            action_key(&self.strip_row.id, RowAction::Pause),
                        )
                            .into(),
                        debug_selector: Some(format!("strip-row-{}", self.strip_row.id)),
                        action_prefix: "strip-action",
                        color: status_color(self.strip_row.status, &p),
                        show_progress: true,
                        tooltip: unified_row_tooltip(&self.strip_row, true),
                        selected: false,
                        border_top: true,
                        py: 4.0,
                        right_pad: 8.0,
                    },
                    vec![RowAction::Pause, RowAction::Cancel],
                    move |act, _w, _cx| a1.borrow_mut().push(("strip", act)),
                    None,
                    None,
                    &p,
                ))
                .child(render_unified_transfer_row(
                    &self.panel_row,
                    UnifiedRowView {
                        row_id: ("tp-row", 0usize).into(),
                        debug_selector: Some("tp-row-0".into()),
                        action_prefix: "tp-action",
                        color: status_color(self.panel_row.status, &p),
                        show_progress: false,
                        tooltip: unified_row_tooltip(&self.panel_row, false),
                        selected: true,
                        border_top: false,
                        py: 5.0,
                        right_pad: 8.0,
                    },
                    vec![RowAction::RetrySaved, RowAction::Remove],
                    move |act, _w, _cx| a2.borrow_mut().push(("tp", act)),
                    None,
                    Some(Box::new(move |_e, _w, _cx| {
                        panel_clicked.set(panel_clicked.get() + 1);
                    })),
                    &p,
                ))
                .child(div().debug_selector(|| "test-ledger-banner".into()).child(
                    ledger_error_banner("history-ledger-write-failed", "Disk full", &p),
                ))
                .child(
                    div()
                        .debug_selector(|| "test-progress-clamped".into())
                        .child(transfer_progress_bar(2.5, p.accent, &p)),
                )
                .child(
                    small_btn(
                        "test-tb-enabled",
                        "Upload",
                        SmallBtnStyle::Toolbar(true),
                        &p,
                        move |_e, _w, _cx| tb_en.set(true),
                    )
                    .debug_selector(|| "test-tb-enabled".into()),
                )
                .child(
                    small_btn(
                        "test-tb-disabled",
                        "Delete",
                        SmallBtnStyle::Toolbar(false),
                        &p,
                        move |_e, _w, _cx| tb_dis.set(true),
                    )
                    .debug_selector(|| "test-tb-disabled".into()),
                )
        }
    }

    #[gpui::test]
    fn unified_transfer_row_renders_actions_and_fires_callbacks(cx: &mut TestAppContext) {
        let clicked_actions = Rc::new(RefCell::new(Vec::new()));
        let panel_clicked = Rc::new(Cell::new(0usize));
        let toolbar_enabled_clicked = Rc::new(Cell::new(false));
        let toolbar_disabled_clicked = Rc::new(Cell::new(false));

        let strip_row = row_from_ledger(&TransferLedgerEntry {
            id: "sftp:active1".into(),
            protocol: TransferProtocol::Sftp,
            direction: TransferDirection::Download,
            host_key: String::new(),
            host_label: "srv.example".into(),
            name: "archive.tar".into(),
            local_path: "/tmp/archive.tar".into(),
            remote_path: "/srv/archive.tar".into(),
            total_bytes: Some(1000),
            done_bytes: 500,
            checkpoint_acked: 0,
            is_dir: false,
            status: TransferStatus::Active,
            error_text: String::new(),
            partial_name: String::new(),
            local_dev: None,
            local_ino: None,
            write_seq: 0,
            created_at: 1,
            updated_at: 1,
        });
        let panel_row = row_from_ledger(&TransferLedgerEntry {
            id: "sftp:failed1".into(),
            protocol: TransferProtocol::Sftp,
            direction: TransferDirection::Upload,
            host_key: String::new(),
            host_label: "srv.example".into(),
            name: "notes.txt".into(),
            local_path: "/tmp/notes.txt".into(),
            remote_path: "/srv/notes.txt".into(),
            total_bytes: Some(200),
            done_bytes: 100,
            checkpoint_acked: 0,
            is_dir: false,
            status: TransferStatus::Failed,
            error_text: "denied".into(),
            partial_name: String::new(),
            local_dev: None,
            local_ino: None,
            write_seq: 0,
            created_at: 2,
            updated_at: 2,
        });

        let a = clicked_actions.clone();
        let pc = panel_clicked.clone();
        let te = toolbar_enabled_clicked.clone();
        let td = toolbar_disabled_clicked.clone();
        let (_view, cx): (_, &mut gpui::VisualTestContext) =
            cx.add_window_view(move |_, _| UnifiedRowHarness {
                strip_row,
                panel_row,
                clicked_actions: a,
                panel_clicked: pc,
                toolbar_enabled_clicked: te,
                toolbar_disabled_clicked: td,
            });
        cx.simulate_resize(gpui::size(px(400.0), px(400.0)));
        cx.run_until_parked();
        cx.update(|w, _| w.refresh());
        cx.run_until_parked();

        assert!(cx.debug_bounds("strip-row-sftp:active1").is_some());
        assert!(cx.debug_bounds("test-ledger-banner").is_some());
        assert!(cx.debug_bounds("test-progress-clamped").is_some());

        let pause_btn = cx
            .debug_bounds("strip-action-sftp:active1-Pause")
            .expect("strip Pause action button laid out");
        cx.simulate_click(pause_btn.center(), gpui::Modifiers::none());
        let retry_btn = cx
            .debug_bounds("tp-action-sftp:failed1-Retry")
            .expect("panel Retry action button laid out");
        cx.simulate_click(retry_btn.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!(
            panel_clicked.get(),
            0,
            "clicking an action button must not bubble to the parent row click handler"
        );
        let panel_box = cx.debug_bounds("tp-row-0").expect("panel row laid out");
        cx.simulate_click(
            gpui::point(panel_box.left() + px(10.0), panel_box.center().y),
            gpui::Modifiers::none(),
        );
        let en_btn = cx
            .debug_bounds("test-tb-enabled")
            .expect("enabled toolbar button laid out");
        cx.simulate_click(en_btn.center(), gpui::Modifiers::none());
        let dis_btn = cx
            .debug_bounds("test-tb-disabled")
            .expect("disabled toolbar button laid out");
        cx.simulate_click(dis_btn.center(), gpui::Modifiers::none());
        cx.run_until_parked();

        assert_eq!(
            *clicked_actions.borrow(),
            vec![("strip", RowAction::Pause), ("tp", RowAction::RetrySaved)]
        );
        assert_eq!(panel_clicked.get(), 1);
        assert!(toolbar_enabled_clicked.get());
        assert!(!toolbar_disabled_clicked.get());
    }
}
