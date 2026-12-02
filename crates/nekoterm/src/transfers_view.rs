//! Unified Transfers view (`DialogKind::Transfers`, `Action::ToggleTransfers`).
//!
//! Combines live SFTP transfers (across all open panes and docked Files views), live in-band
//! transfers (ZMODEM, XMODEM, YMODEM, trzsz across all open terminals), and persisted
//! `transfer_ledger` rows from SQLite into one filterable, deduplicated modal dialog.

use std::collections::HashSet;
use std::time::Duration;

use futures::StreamExt;
use futures::channel::mpsc;
use gpui::{
    AnyElement, Context, EventEmitter, FocusHandle, Focusable, InteractiveElement, IntoElement,
    KeyDownEvent, ParentElement, Render, StatefulInteractiveElement, Styled, Task,
    UniformListScrollHandle, WeakEntity, Window, div, px,
};
use nekoterm_core::ssh::sftp::TransferId as SftpTransferId;
use nekoterm_store::transfer_ledger::MAX_LEDGER_ENTRIES;
use nekoterm_store::{
    Store, StoreEvent, TransferDirection, TransferLedgerEntry, TransferProtocol, TransferStatus,
};

use crate::app::{AppRequest, with_store};
use crate::files::board::RowState;
use crate::files::model::{format_eta, format_rate, format_size};
use crate::files::{FilesView, LiveSftpSnapshot};
use crate::inband_ui::LiveInbandSnapshot;
use crate::root::Root;
use crate::ui::display::display_text;
use crate::ui::list::virtual_list;
use crate::ui::modal::{ModalKey, dialog_key, modal_frame};
use crate::ui::palette::{self, Palette, hsla, text_on};
use crate::ui::widgets::{ButtonKind, button};
use crate::view::TerminalView;

const DIALOG_W: f32 = 600.0;
const ROW_H: f32 = 58.0;
const LIST_MIN_H: f32 = 160.0;
const LIST_MAX_ROWS: usize = 5;
const LIVE_TICK: Duration = Duration::from_millis(250);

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
            TransferFilter::Completed => status == TransferStatus::Completed,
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
    pub interrupted: usize,
    pub history: usize,
}

impl TransferSummary {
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
        RowState::Paused => TransferStatus::Paused,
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
        error_text: snap
            .error
            .as_deref()
            .map(|e| display_text(e, 160))
            .unwrap_or_default(),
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
        TransferStatus::Completed | TransferStatus::Failed | TransferStatus::Cancelled => 2,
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

pub fn summarize_rows(rows: &[UnifiedTransferRow]) -> TransferSummary {
    let mut out = TransferSummary::default();
    for r in rows {
        match r.status {
            TransferStatus::Active | TransferStatus::Paused => out.active += 1,
            TransferStatus::Interrupted => out.interrupted += 1,
            TransferStatus::Completed | TransferStatus::Failed | TransferStatus::Cancelled => {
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
            row_state, online, ..
        }) => {
            let st = match row_state {
                RowState::Queued | RowState::Running | RowState::Retrying if !*online => {
                    "Waiting for connection"
                }
                _ => row_state.word(),
            };
            parts.push(st.to_string());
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

fn list_height(n: usize) -> f32 {
    let rows = n.clamp(1, LIST_MAX_ROWS) as f32;
    (rows * ROW_H + 4.0).max(LIST_MIN_H)
}

pub struct TransfersDialog {
    root: WeakEntity<Root>,
    filter: TransferFilter,
    live_rows: Vec<UnifiedTransferRow>,
    persisted_rows: Vec<TransferLedgerEntry>,
    merged: Vec<UnifiedTransferRow>,
    filtered: Vec<UnifiedTransferRow>,
    summary: TransferSummary,
    loading: bool,
    load_gen: u64,
    list: UniformListScrollHandle,
    focus: FocusHandle,
    store_sub: Option<(Store, nekoterm_store::settings::SubscriptionId)>,
    _store_task: Option<Task<()>>,
    _live_tick: Option<Task<()>>,
}

impl EventEmitter<AppRequest> for TransfersDialog {}

impl Focusable for TransfersDialog {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Drop for TransfersDialog {
    fn drop(&mut self) {
        if let Some((store, id)) = self.store_sub.take() {
            store.unsubscribe_events(id);
        }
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
        let mut dialog = Self {
            root,
            filter: TransferFilter::All,
            live_rows: Vec::new(),
            persisted_rows: Vec::new(),
            merged: Vec::new(),
            filtered: Vec::new(),
            summary: TransferSummary::default(),
            loading: false,
            load_gen: 0,
            list: UniformListScrollHandle::new(),
            focus,
            store_sub: None,
            _store_task: None,
            _live_tick: None,
        };
        dialog.subscribe_store(cx);
        dialog.set_live_rows(initial_live, cx);
        dialog.reload_persisted(cx);
        dialog
    }

    pub fn set_live_rows(&mut self, rows: Vec<UnifiedTransferRow>, cx: &mut Context<Self>) {
        self.live_rows = rows;
        self.recompute();
        self.sync_live_ticker(cx);
        cx.notify();
    }

    fn subscribe_store(&mut self, cx: &mut Context<Self>) {
        let Some(svc) = crate::app::services(cx) else {
            return;
        };
        let store = svc.store().clone();
        let (tx, mut rx) = mpsc::unbounded::<()>();
        let sub_id = store.subscribe_events(move |ev| {
            if matches!(ev, StoreEvent::TransferLedgerChanged) {
                let _ = tx.unbounded_send(());
            }
        });
        let task = cx.spawn(async move |this, cx| {
            while rx.next().await.is_some() {
                while rx.try_recv().is_ok() {}
                if this.update(cx, |d, cx| d.reload_persisted(cx)).is_err() {
                    break;
                }
            }
        });
        self.store_sub = Some((store, sub_id));
        self._store_task = Some(task);
    }

    pub fn refresh_live(&mut self, cx: &mut Context<Self>) {
        self.live_rows = crate::window_hub::collect_live_transfers_across_windows(cx);
        if self.live_rows.is_empty()
            && let Some(r) = self.root.upgrade()
        {
            self.live_rows = r.read(cx).collect_live_transfers(cx);
        }
        self.recompute();
        self.sync_live_ticker(cx);
        cx.notify();
    }

    fn sync_live_ticker(&mut self, cx: &mut Context<Self>) {
        let any_active = self
            .live_rows
            .iter()
            .any(|r| matches!(r.status, TransferStatus::Active | TransferStatus::Paused));
        if any_active && self._live_tick.is_none() {
            self._live_tick = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(LIVE_TICK).await;
                    let keep_going = this
                        .update(cx, |d, cx| {
                            d.live_rows =
                                crate::window_hub::collect_live_transfers_across_windows(cx);
                            if d.live_rows.is_empty()
                                && let Some(r) = d.root.upgrade()
                            {
                                d.live_rows = r.read(cx).collect_live_transfers(cx);
                            }
                            d.recompute();
                            cx.notify();
                            d.live_rows.iter().any(|r| {
                                matches!(r.status, TransferStatus::Active | TransferStatus::Paused)
                            })
                        })
                        .unwrap_or(false);
                    if !keep_going {
                        let _ = this.update(cx, |d, _| {
                            d._live_tick = None;
                        });
                        break;
                    }
                }
            }));
        } else if !any_active {
            self._live_tick = None;
        }
    }

    pub fn reload_persisted(&mut self, cx: &mut Context<Self>) {
        if crate::app::services(cx).is_none() || crate::app::is_temporary(cx) {
            self.loading = false;
            self.persisted_rows.clear();
            self.recompute();
            cx.notify();
            return;
        }
        self.load_gen = self.load_gen.wrapping_add(1);
        let generation = self.load_gen;
        self.loading = true;
        with_store(
            cx,
            |svc| svc.store().list_transfers(MAX_LEDGER_ENTRIES),
            move |this, res, cx| {
                if this.load_gen != generation {
                    return;
                }
                this.loading = false;
                if let Some(Ok(rows)) = res {
                    this.persisted_rows = rows;
                    this.recompute();
                    cx.notify();
                }
            },
        );
    }

    fn set_filter(&mut self, filter: TransferFilter, cx: &mut Context<Self>) {
        if self.filter != filter {
            self.filter = filter;
            self.filtered = filter_unified_rows(&self.merged, self.filter);
            cx.notify();
        }
    }

    fn recompute(&mut self) {
        self.merged = merge_unified_rows(&self.live_rows, &self.persisted_rows);
        self.summary = summarize_rows(&self.merged);
        self.filtered = filter_unified_rows(&self.merged, self.filter);
    }

    fn clear_finished(&mut self, cx: &mut Context<Self>) {
        if let Some(root) = self.root.upgrade() {
            root.update(cx, |r, cx| r.clear_clean_finished_live_transfers(cx));
        }
        if crate::app::services(cx).is_some() && !crate::app::is_temporary(cx) {
            with_store(
                cx,
                |svc| svc.store().clear_finished_transfers(),
                |this, _, cx| {
                    this.refresh_live(cx);
                    this.reload_persisted(cx);
                },
            );
        } else {
            self.refresh_live(cx);
        }
    }

    fn remove_persisted(&mut self, id: String, cx: &mut Context<Self>) {
        with_store(
            cx,
            move |svc| svc.store().remove_transfer(&id),
            |this, _, cx| {
                this.reload_persisted(cx);
            },
        );
    }

    fn resume_persisted(
        &mut self,
        entry: TransferLedgerEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(root) = self.root.upgrade() {
            root.update(cx, |r, cx| {
                r.resume_ledger_sftp(entry, window, cx);
            });
            self.refresh_live(cx);
        }
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(ModalKey::Cancel) = dialog_key(ev, window, cx) {
            cx.stop_propagation();
            cx.emit(AppRequest::CloseDialog);
        }
    }

    fn render_row(
        &self,
        idx: usize,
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
        let status_color = match row.status {
            TransferStatus::Active => p.accent,
            TransferStatus::Paused | TransferStatus::Interrupted => p.warn,
            TransferStatus::Completed => p.ok,
            TransferStatus::Failed => p.danger,
            TransferStatus::Cancelled => p.text_dim,
        };

        let mut actions = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .flex_none();

        match &row.live {
            Some(LiveSource::Sftp {
                files,
                id,
                row_state,
                ..
            }) => {
                if row_state.can_pause() {
                    let files = files.clone();
                    let tid = *id;
                    actions = actions.child(small_btn(
                        ("tr-pause", idx),
                        "Pause",
                        false,
                        p,
                        cx.listener(move |this, _e, _w, cx| {
                            if let Some(f) = files.upgrade() {
                                f.update(cx, |f, cx| f.pause_transfer(tid, cx));
                            }
                            this.refresh_live(cx);
                        }),
                    ));
                }
                if row_state.can_resume() {
                    let files = files.clone();
                    let tid = *id;
                    actions = actions.child(small_btn(
                        ("tr-resume", idx),
                        "Resume",
                        true,
                        p,
                        cx.listener(move |this, _e, _w, cx| {
                            if let Some(f) = files.upgrade() {
                                f.update(cx, |f, cx| f.resume_transfer(tid, cx));
                            }
                            this.refresh_live(cx);
                        }),
                    ));
                }
                if row_state.can_cancel() {
                    let files = files.clone();
                    let tid = *id;
                    actions = actions.child(small_btn(
                        ("tr-cancel", idx),
                        "Cancel",
                        false,
                        p,
                        cx.listener(move |this, _e, _w, cx| {
                            if let Some(f) = files.upgrade() {
                                f.update(cx, |f, cx| f.cancel_transfer(tid, cx));
                            }
                            this.refresh_live(cx);
                        }),
                    ));
                }
                if row_state.can_retry() {
                    let files = files.clone();
                    let tid = *id;
                    actions = actions.child(small_btn(
                        ("tr-retry", idx),
                        "Retry",
                        true,
                        p,
                        cx.listener(move |this, _e, _w, cx| {
                            if let Some(f) = files.upgrade() {
                                f.update(cx, |f, cx| f.retry_transfer(tid, cx));
                            }
                            this.refresh_live(cx);
                        }),
                    ));
                }
            }
            Some(LiveSource::Inband { term, cancelling }) => {
                if !*cancelling {
                    let term = term.clone();
                    actions = actions.child(small_btn(
                        ("tr-inband-cancel", idx),
                        "Cancel",
                        false,
                        p,
                        cx.listener(move |this, _e, _w, cx| {
                            if let Some(t) = term.upgrade() {
                                t.update(cx, |t, cx| t.cancel_inband(cx));
                            }
                            this.refresh_live(cx);
                        }),
                    ));
                }
            }
            None => {
                if row.protocol == TransferProtocol::Sftp
                    && matches!(
                        row.status,
                        TransferStatus::Interrupted | TransferStatus::Failed
                    )
                    && !row.local_path.is_empty()
                    && !row.remote_path.is_empty()
                {
                    let label = if row.status == TransferStatus::Interrupted {
                        "Resume"
                    } else {
                        "Retry"
                    };
                    let entry = row.to_ledger_entry();
                    actions = actions.child(small_btn(
                        ("tr-resume-ledger", idx),
                        label,
                        true,
                        p,
                        cx.listener(move |this, _e, window, cx| {
                            this.resume_persisted(entry.clone(), window, cx);
                        }),
                    ));
                }
                if can_remove_persisted_row(row.status) {
                    let id = row.id.clone();
                    actions = actions.child(small_btn(
                        ("tr-remove", idx),
                        "\u{00d7}",
                        false,
                        p,
                        cx.listener(move |this, _e, _w, cx| {
                            this.remove_persisted(id.clone(), cx);
                        }),
                    ));
                }
            }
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

fn small_btn(
    id: (&'static str, usize),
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
    div()
        .id(id)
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
                TransferFilter::Active if self.summary.active > 0 => {
                    format!("Active ({})", self.summary.active)
                }
                TransferFilter::Interrupted if self.summary.interrupted > 0 => {
                    format!("Interrupted ({})", self.summary.interrupted)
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

        let list_area: AnyElement = if self.loading && self.filtered.is_empty() {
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

        let has_finished = self.merged.iter().any(|r| {
            matches!(
                r.status,
                TransferStatus::Completed | TransferStatus::Cancelled
            )
        });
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
                    .child(self.summary.format_summary()),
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
                        cx.listener(|this, _e, _w, cx| this.clear_finished(cx)),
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
                "Transfers",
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
}
