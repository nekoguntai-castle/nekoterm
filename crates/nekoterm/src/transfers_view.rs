//! Unified Transfers view (`DialogKind::Transfers`, `Action::ToggleTransfers`).
//!
//! Combines live SFTP transfers (across all open panes and docked Files views), live in-band
//! transfers (ZMODEM, XMODEM, YMODEM, trzsz across all open terminals), and persisted
//! `transfer_ledger` rows from SQLite into one filterable, deduplicated modal dialog.

use std::collections::HashSet;
use std::time::Duration;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, AppContext, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement, IntoElement, KeyDownEvent, ParentElement, Render,
    StatefulInteractiveElement, Styled, Subscription, UniformListScrollHandle, WeakEntity, Window,
    div, px,
};
use nekoterm_core::ssh::sftp::TransferId as SftpTransferId;
use nekoterm_store::{TransferDirection, TransferLedgerEntry, TransferProtocol, TransferStatus};

use crate::app::AppRequest;
use crate::files::board::RowState;
use crate::files::board::SkipKind;
use crate::files::model::{format_eta, format_rate, format_size};
use crate::files::{FilesView, LiveSftpSnapshot};
use crate::inband_ui::LiveInbandSnapshot;
use crate::root::Root;
use crate::transfers_data::TransfersData;
use crate::ui::display::display_text;
use crate::ui::list::virtual_list;
use crate::ui::modal::{ModalKey, dialog_key, modal_frame};
use crate::ui::palette::{self, Palette, hsla, text_on};
use crate::ui::tooltip::chrome_tooltip;
use crate::ui::widgets::{ButtonKind, button};
use crate::view::TerminalView;

/// What a ledger row says about a file that was kept because nobody could be asked.
pub const NO_ANSWER_TEXT: &str = "Nobody answered; the file that was there was kept";
const REMOVE_LABEL: &str = "\u{00d7}";
const DIALOG_W: f32 = 600.0;
const ROW_H: f32 = 58.0;
const LIST_MIN_H: f32 = 160.0;
const LIST_MAX_ROWS: usize = 5;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TransferFilter {
    #[default]
    All,
    Active,
    Interrupted,
    Completed,
    Failed,
}

impl TransferFilter {
    pub const ALL: &[TransferFilter] = &[
        TransferFilter::All,
        TransferFilter::Active,
        TransferFilter::Interrupted,
        TransferFilter::Completed,
        TransferFilter::Failed,
    ];

    pub fn label(self) -> &'static str {
        match self {
            TransferFilter::All => "All",
            TransferFilter::Active => "Active",
            TransferFilter::Interrupted => "Interrupted",
            TransferFilter::Completed => "Completed",
            TransferFilter::Failed => "Failed",
        }
    }

    pub fn matches(self, status: TransferStatus) -> bool {
        match self {
            TransferFilter::All => true,
            TransferFilter::Active => {
                matches!(status, TransferStatus::Active | TransferStatus::Paused)
            }
            TransferFilter::Interrupted => status == TransferStatus::Interrupted,
            TransferFilter::Completed => {
                matches!(status, TransferStatus::Completed | TransferStatus::Skipped)
            }
            TransferFilter::Failed => {
                matches!(status, TransferStatus::Failed | TransferStatus::Cancelled)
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

/// One row displayed in the unified Transfers view (either live or persisted from SQLite).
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

/// Whether a non-live persisted row may be removed with `×`. Rows still marked `Active` or
/// `Paused` without a local live handle may belong to another open window or process and must
/// not be deleted from the ledger out from under it.
pub fn can_remove_persisted_row(status: TransferStatus) -> bool {
    !matches!(status, TransferStatus::Active | TransferStatus::Paused)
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
    /// The short line of the panel view: what runs and what waits to be resumed.
    pub fn panel_text(self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if self.running > 0 {
            parts.push(format!("{} running", self.running));
        }
        if self.interrupted > 0 {
            parts.push(format!("{} interrupted", self.interrupted));
        }
        if parts.is_empty() {
            return if self.history > 0 {
                "Nothing running".to_string()
            } else {
                "No transfers yet".to_string()
            };
        }
        parts.join(" \u{00b7} ")
    }

    pub fn format_summary(self) -> String {
        format!(
            "{} active \u{00b7} {} interrupted \u{00b7} {} history",
            self.active, self.interrupted, self.history
        )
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
        is_dir: false,
        rate_bps: snap.rate,
        eta: snap.eta,
        status,
        error_text: match (&snap.error, snap.skipped) {
            (Some(e), _) => display_text(e, 160),
            (None, Some(SkipKind::NoAnswer)) => NO_ANSWER_TEXT.to_string(),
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

fn status_sort_rank(status: TransferStatus) -> u8 {
    match status {
        TransferStatus::Active | TransferStatus::Paused => 0,
        TransferStatus::Interrupted => 1,
        TransferStatus::Completed
        | TransferStatus::Skipped
        | TransferStatus::Failed
        | TransferStatus::Cancelled => 2,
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
        status_sort_rank(a.status)
            .cmp(&status_sort_rank(b.status))
            .then_with(|| b.updated_at.cmp(&a.updated_at))
            .then_with(|| b.created_at.cmp(&a.created_at))
            .then_with(|| b.id.cmp(&a.id))
    });
    out
}

pub fn filter_unified_rows(
    rows: &[UnifiedTransferRow],
    filter: TransferFilter,
) -> Vec<UnifiedTransferRow> {
    rows.iter()
        .filter(|r| filter.matches(r.status))
        .cloned()
        .collect()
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

/// What a button on a transfer row does. The dialog and the panel view offer the same ones.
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
            if can_remove_persisted_row(status) {
                out.push(RowAction::Remove);
            }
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

/// Most live rows and most recent rows the panel view draws (the window lists them all).
pub const PANEL_LIVE_MAX: usize = 50;
pub const PANEL_RECENT_MAX: usize = 15;

/// One line of the panel view's list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanelItem {
    /// A section title with the size of the whole section.
    Header { title: &'static str, count: usize },
    /// The row at this index of the merged list.
    Row(usize),
    /// This many rows of the section above are not drawn.
    More(usize),
}

/// The panel view's lines for the merged `rows`: what runs or is paused first, then the rest
/// (interrupted ones, then the finished), each section capped and an empty one left out.
pub fn panel_items(rows: &[UnifiedTransferRow]) -> Vec<PanelItem> {
    let (running, recent): (Vec<usize>, Vec<usize>) = (0..rows.len()).partition(|&i| {
        matches!(
            rows[i].status,
            TransferStatus::Active | TransferStatus::Paused
        )
    });
    let mut out = Vec::new();
    for (title, idxs, max) in [
        ("Running", running, PANEL_LIVE_MAX),
        ("Recent", recent, PANEL_RECENT_MAX),
    ] {
        if idxs.is_empty() {
            continue;
        }
        out.push(PanelItem::Header {
            title,
            count: idxs.len(),
        });
        out.extend(idxs.iter().take(max).map(|&i| PanelItem::Row(i)));
        if idxs.len() > max {
            out.push(PanelItem::More(idxs.len() - max));
        }
    }
    out
}

pub fn more_text(n: usize) -> String {
    format!("{n} more in the History window")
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
pub fn badge_tip(running: usize) -> Option<String> {
    match running {
        0 => None,
        1 => Some("1 transfer running".to_string()),
        n => Some(format!("{n} transfers running")),
    }
}

/// The short second line of a row in the panel view: state (when it is not simply running),
/// progress, rate, the error if any, and the host last (it is the part that can be cut off).
pub fn panel_detail_line(row: &UnifiedTransferRow) -> String {
    let mut parts: Vec<String> = Vec::new();
    match (&row.live, row.status) {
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

fn list_height(n: usize) -> f32 {
    let rows = n.clamp(1, LIST_MAX_ROWS) as f32;
    (rows * ROW_H + 4.0).max(LIST_MIN_H)
}

pub struct TransfersDialog {
    filter: TransferFilter,
    data: Entity<TransfersData>,
    filtered: Vec<UnifiedTransferRow>,
    list: UniformListScrollHandle,
    focus: FocusHandle,
    _data_sub: Subscription,
}

impl EventEmitter<AppRequest> for TransfersDialog {}

impl Focusable for TransfersDialog {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl TransfersDialog {
    pub fn new(
        root: WeakEntity<Root>,
        initial_live: Vec<UnifiedTransferRow>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus);
        let data = cx.new(|cx| TransfersData::new(root, initial_live, cx));
        let sub = cx.observe(&data, |this, _data, cx| {
            this.recompute(cx);
            cx.notify();
        });
        let mut dialog = Self {
            filter: TransferFilter::All,
            data,
            filtered: Vec::new(),
            list: UniformListScrollHandle::new(),
            focus,
            _data_sub: sub,
        };
        dialog.recompute(cx);
        dialog
    }

    pub fn refresh_live(&mut self, cx: &mut Context<Self>) {
        self.data.update(cx, |d, cx| d.refresh_live(cx));
    }

    fn set_filter(&mut self, filter: TransferFilter, cx: &mut Context<Self>) {
        if self.filter != filter {
            self.filter = filter;
            self.recompute(cx);
            cx.notify();
        }
    }

    fn recompute(&mut self, cx: &Context<Self>) {
        self.filtered = filter_unified_rows(&self.data.read(cx).merged, self.filter);
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(ModalKey::Cancel) = dialog_key(ev, window, cx) {
            cx.stop_propagation();
            cx.emit(AppRequest::CloseDialog);
        }
    }

    fn render_row(
        &self,
        _idx: usize,
        row: &UnifiedTransferRow,
        p: &Palette,
        cx: &Context<Self>,
    ) -> AnyElement {
        let proto_bg = match row.protocol {
            TransferProtocol::Sftp => p.accent,
            _ => p.hover,
        };
        let proto_fg = match row.protocol {
            TransferProtocol::Sftp => text_on(p.accent),
            _ => p.text,
        };
        let status_color = status_color(row.status, p);

        let mut actions = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .flex_none();
        let offered = self.data.read(cx).actions_of(row);
        for action in offered {
            let row = row.clone();
            actions = actions.child(small_btn(
                ("tr-action", action_key(&row.id, action)),
                action.label(),
                action.is_primary(),
                p,
                cx.listener(move |this, _e, window, cx| {
                    this.data
                        .update(cx, |d, cx| d.perform(action, &row, window, cx));
                }),
            ));
        }

        let mut top = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .w_full();

        let mut left = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .flex_1()
            .min_w_0();

        left = left
            .child(
                div()
                    .flex_none()
                    .px(px(5.0))
                    .py(px(1.0))
                    .rounded(px(3.0))
                    .bg(hsla(proto_bg))
                    .text_color(hsla(proto_fg))
                    .text_size(px(10.0))
                    .child(row.protocol.badge()),
            )
            .child(
                div()
                    .flex_none()
                    .text_color(hsla(status_color))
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
                    .text_color(hsla(p.text))
                    .text_size(px(12.0))
                    .child(row.name.clone()),
            );

        if !row.host_label.is_empty() {
            left = left.child(
                div()
                    .flex_none()
                    .max_w(px(140.0))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_color(hsla(p.text_dim))
                    .text_size(px(11.0))
                    .child(row.host_label.clone()),
            );
        }

        top = top.child(left).child(actions);

        let mut bottom = div().flex().flex_col().gap(px(3.0)).w_full();

        if matches!(
            row.status,
            TransferStatus::Active | TransferStatus::Paused | TransferStatus::Interrupted
        ) && let Some(frac) = progress_fraction(row)
        {
            bottom = bottom.child(
                div()
                    .w_full()
                    .h(px(4.0))
                    .rounded(px(2.0))
                    .bg(hsla(p.border))
                    .overflow_hidden()
                    .child(
                        div()
                            .h_full()
                            .w(gpui::relative(frac))
                            .bg(hsla(status_color)),
                    ),
            );
        }

        bottom = bottom.child(
            div()
                .w_full()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(11.0))
                .text_color(if row.status == TransferStatus::Failed {
                    hsla(p.danger)
                } else {
                    hsla(p.text_dim)
                })
                .child(detail_line(row)),
        );

        div()
            .w_full()
            .h(px(ROW_H))
            .px(px(10.0))
            .py(px(6.0))
            .border_b_1()
            .border_color(hsla(p.border))
            .flex()
            .flex_col()
            .justify_between()
            .child(top)
            .child(bottom)
            .into_any_element()
    }
}

pub(crate) fn small_btn(
    id: (&'static str, u64),
    label: &'static str,
    primary: bool,
    p: &Palette,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> AnyElement {
    let (bg, fg) = if primary {
        (p.accent, text_on(p.accent))
    } else {
        (p.hover, p.text)
    };
    let hover_bg = if primary { p.accent } else { p.border };
    // The cross says nothing by itself.
    let tip = (label == REMOVE_LABEL).then_some("Remove from the list");
    div()
        .id(id)
        .when_some(tip, |d, t| d.tooltip(chrome_tooltip(t, *p)))
        .px(px(7.0))
        .py(px(2.0))
        .rounded(px(4.0))
        .bg(hsla(bg))
        .hover(move |s| s.bg(hsla(hover_bg)))
        .text_color(hsla(fg))
        .text_size(px(11.0))
        .cursor_pointer()
        .on_click(on_click)
        .child(label)
        .into_any_element()
}

impl Render for TransfersDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        let (summary, loading) = {
            let d = self.data.read(cx);
            (d.summary, d.loading)
        };

        let mut tabs = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(4.0))
            .flex_none();
        for &f in TransferFilter::ALL {
            let selected = self.filter == f;
            let (bg, fg) = if selected {
                (p.accent, text_on(p.accent))
            } else {
                (p.panel, p.text_dim)
            };
            let label = match f {
                TransferFilter::Active if summary.active > 0 => {
                    format!("Active ({})", summary.active)
                }
                TransferFilter::Interrupted if summary.interrupted > 0 => {
                    format!("Interrupted ({})", summary.interrupted)
                }
                _ => f.label().to_string(),
            };
            let hover_bg = p.hover;
            tabs = tabs.child(
                div()
                    .id(("transfers-filter", f as usize))
                    .px(px(9.0))
                    .py(px(3.0))
                    .rounded(px(4.0))
                    .bg(hsla(bg))
                    .hover(move |s| if selected { s } else { s.bg(hsla(hover_bg)) })
                    .text_color(hsla(fg))
                    .text_size(px(12.0))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _e, _w, cx| {
                        this.set_filter(f, cx);
                    }))
                    .child(label),
            );
        }

        let list_area: AnyElement = if loading && self.filtered.is_empty() {
            div()
                .h(px(LIST_MIN_H))
                .flex()
                .items_center()
                .justify_center()
                .text_color(hsla(p.text_dim))
                .text_size(px(12.0))
                .child("Loading transfers...")
                .into_any_element()
        } else if self.filtered.is_empty() {
            let empty_msg = match self.filter {
                TransferFilter::All => "No file transfers yet.",
                TransferFilter::Active => "No active transfers.",
                TransferFilter::Interrupted => "No interrupted transfers to resume.",
                TransferFilter::Completed => "No completed transfers.",
                TransferFilter::Failed => "No failed or cancelled transfers.",
            };
            div()
                .h(px(LIST_MIN_H))
                .flex()
                .items_center()
                .justify_center()
                .text_color(hsla(p.text_dim))
                .text_size(px(12.0))
                .child(empty_msg)
                .into_any_element()
        } else {
            let count = self.filtered.len();
            let h = list_height(count);
            let list = virtual_list(
                "transfers-list",
                count,
                &self.list,
                &p,
                cx.processor(move |this, range: std::ops::Range<usize>, _w, cx| {
                    let p = palette::current(cx);
                    range
                        .filter_map(|i| {
                            this.filtered
                                .get(i)
                                .map(|row| this.render_row(i, row, &p, cx))
                        })
                        .collect()
                }),
            );
            div()
                .h(px(h))
                .min_h(px(LIST_MIN_H))
                .w_full()
                .border_1()
                .border_color(hsla(p.border))
                .rounded(px(6.0))
                .bg(hsla(p.panel))
                .overflow_hidden()
                .child(list)
                .into_any_element()
        };

        let body = div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .w_full()
            .min_h_0()
            .child(tabs)
            .child(list_area)
            .into_any_element();

        let has_finished = self.data.read(cx).has_clearable();
        let footer = div()
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(
                div()
                    .debug_selector(|| "transfers-summary".to_string())
                    .text_size(px(11.0))
                    .text_color(hsla(p.text_dim))
                    .child(summary.format_summary()),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(button(
                        "transfers-clear-finished",
                        "Clear finished",
                        ButtonKind::Secondary,
                        has_finished,
                        &p,
                        cx.listener(|this, _e, _w, cx| {
                            this.data.update(cx, |d, cx| d.clear_finished(cx))
                        }),
                    ))
                    .child(button(
                        "transfers-close",
                        "Close",
                        ButtonKind::Primary,
                        true,
                        &p,
                        cx.listener(|_this, _e, _w, cx| cx.emit(AppRequest::CloseDialog)),
                    )),
            )
            .into_any_element();

        div()
            .id("transfers-dialog")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            .child(modal_frame(
                &p,
                window,
                "History",
                DIALOG_W,
                body,
                Some(footer),
            ))
    }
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
        assert_eq!(
            summary.format_summary(),
            "2 active \u{00b7} 1 interrupted \u{00b7} 2 history"
        );
    }

    #[test]
    fn filter_tabs_select_expected_subsets_across_protocols() {
        let rows = merge_unified_rows(
            &[
                live_row(
                    "sftp:run",
                    TransferProtocol::Sftp,
                    TransferStatus::Active,
                    100,
                    10,
                ),
                live_row(
                    "sftp:pause",
                    TransferProtocol::Sftp,
                    TransferStatus::Paused,
                    200,
                    20,
                ),
                live_row(
                    "inband:trz",
                    TransferProtocol::Trzsz,
                    TransferStatus::Active,
                    300,
                    30,
                ),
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

        assert_eq!(filter_unified_rows(&rows, TransferFilter::All).len(), 7);
        assert_eq!(filter_unified_rows(&rows, TransferFilter::Active).len(), 3);
        assert_eq!(
            filter_unified_rows(&rows, TransferFilter::Interrupted).len(),
            1
        );
        assert_eq!(
            filter_unified_rows(&rows, TransferFilter::Completed).len(),
            1
        );
        assert_eq!(filter_unified_rows(&rows, TransferFilter::Failed).len(), 2);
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
    fn detail_line_and_modal_dimensions_fit_640x480() {
        const { assert!(DIALOG_W <= 640.0) };
        assert!(list_height(100) <= 320.0);
        let mut r = live_row("a", TransferProtocol::Sftp, TransferStatus::Active, 500, 1);
        let line = detail_line(&r);
        assert!(line.contains("Active"));
        assert!(line.contains("50%"));
        r.status = TransferStatus::Failed;
        r.error_text = "permission denied".into();
        let failed = detail_line(&r);
        assert!(failed.contains("Failed"));
        assert!(failed.contains("permission denied"));
    }

    #[test]
    fn persisted_row_removal_guard_and_checkpoint_roundtrip() {
        assert!(!can_remove_persisted_row(TransferStatus::Active));
        assert!(!can_remove_persisted_row(TransferStatus::Paused));
        assert!(can_remove_persisted_row(TransferStatus::Interrupted));
        assert!(can_remove_persisted_row(TransferStatus::Completed));
        assert!(can_remove_persisted_row(TransferStatus::Failed));
        assert!(can_remove_persisted_row(TransferStatus::Cancelled));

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

    fn header(title: &'static str, count: usize) -> PanelItem {
        PanelItem::Header { title, count }
    }

    #[test]
    fn panel_lists_running_first_then_recent_with_counts() {
        let rows = vec![
            row_of("done1", TransferStatus::Completed, 5),
            row_of("run1", TransferStatus::Active, 9),
            row_of("int1", TransferStatus::Interrupted, 4),
            row_of("pause1", TransferStatus::Paused, 8),
            row_of("fail1", TransferStatus::Failed, 3),
        ];
        assert_eq!(
            panel_items(&rows),
            vec![
                header("Running", 2),
                PanelItem::Row(1),
                PanelItem::Row(3),
                header("Recent", 3),
                PanelItem::Row(0),
                PanelItem::Row(2),
                PanelItem::Row(4),
            ]
        );
    }

    #[test]
    fn panel_has_no_header_for_an_empty_group_and_nothing_when_empty() {
        assert!(panel_items(&[]).is_empty());
        let only_done = vec![row_of("d", TransferStatus::Completed, 1)];
        assert_eq!(
            panel_items(&only_done),
            vec![header("Recent", 1), PanelItem::Row(0)]
        );
        let only_run = vec![row_of("r", TransferStatus::Active, 1)];
        assert_eq!(
            panel_items(&only_run),
            vec![header("Running", 1), PanelItem::Row(0)]
        );
    }

    #[test]
    fn panel_caps_each_group_and_says_how_many_are_left() {
        let mut rows: Vec<UnifiedTransferRow> = (0..PANEL_RECENT_MAX + 4)
            .map(|i| row_of(&format!("d{i}"), TransferStatus::Completed, i as i64))
            .collect();
        rows.extend(
            (0..PANEL_LIVE_MAX + 2).map(|i| row_of(&format!("r{i}"), TransferStatus::Active, 1)),
        );
        let items = panel_items(&rows);
        let shown = items
            .iter()
            .filter(|i| matches!(i, PanelItem::Row(_)))
            .count();
        assert_eq!(shown, PANEL_LIVE_MAX + PANEL_RECENT_MAX);
        assert!(items.contains(&PanelItem::More(2)));
        assert!(items.contains(&PanelItem::More(4)));
        // The header counts are of the whole group, not of what is drawn.
        assert!(items.contains(&header("Running", PANEL_LIVE_MAX + 2)));
        assert_eq!(more_text(4), "4 more in the History window");
        assert_eq!(more_text(1), "1 more in the History window");
    }

    #[test]
    fn badge_is_a_number_only_while_something_runs() {
        assert_eq!(badge_text(0), None);
        assert_eq!(badge_text(1).as_deref(), Some("1"));
        assert_eq!(badge_text(9).as_deref(), Some("9"));
        assert_eq!(badge_text(10).as_deref(), Some("9+"));
        assert_eq!(badge_text(400).as_deref(), Some("9+"));
        assert_eq!(badge_tip(0), None);
        assert_eq!(badge_tip(1).as_deref(), Some("1 transfer running"));
        assert_eq!(badge_tip(3).as_deref(), Some("3 transfers running"));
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
        // A row another window may still own is not removed from here.
        assert!(saved(sftp, TransferStatus::Active, true).is_empty());
        assert!(saved(sftp, TransferStatus::Paused, true).is_empty());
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
    fn panel_detail_is_short_and_ends_with_the_host() {
        let mut r = live_row("a", TransferProtocol::Sftp, TransferStatus::Active, 500, 1);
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
        assert_eq!(s(0, 0, 0).panel_text(), "No transfers yet");
        assert_eq!(s(0, 0, 4).panel_text(), "Nothing running");
        assert_eq!(s(2, 0, 4).panel_text(), "2 running");
        assert_eq!(s(1, 3, 0).panel_text(), "1 running \u{00b7} 3 interrupted");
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
    /// cleared, the Completed filter finds it, and its row says "Skipped", not a success.
    #[test]
    fn a_skipped_transfer_is_finished_history_that_says_skipped() {
        let rows = vec![row_of("s", TransferStatus::Skipped, 1)];
        let s = summarize_rows(&rows);
        assert_eq!((s.active, s.history), (0, 1));
        assert!(has_clearable(&rows));
        assert!(TransferFilter::Completed.matches(TransferStatus::Skipped));
        assert!(!TransferFilter::Active.matches(TransferStatus::Skipped));
        assert!(can_remove_persisted_row(TransferStatus::Skipped));
        assert_eq!(TransferStatus::Skipped.label(), "Skipped");
        assert!(TransferStatus::Skipped.is_terminal());
        assert!(detail_line(&rows[0]).starts_with("Skipped"));
        // What was kept because nobody answered says so in the ledger.
        let mut r = row_of("n", TransferStatus::Skipped, 1);
        r.error_text = NO_ANSWER_TEXT.into();
        assert!(detail_line(&r).contains("Nobody answered"));
    }
}
