//! The data behind every Transfers surface: the Transfers dialog and the Transfers view of the
//! left panel each hold one `TransfersData`. It merges the live transfers (SFTP rows of every
//! open Files view, in-band transfers of every terminal) with the persisted ledger, keeps itself
//! fresh (a store subscription and a 250 ms tick while something runs), and carries out the
//! actions a row offers (`transfers_view::row_actions`).

use std::time::Duration;

use std::collections::HashSet;

use futures::StreamExt;
use futures::channel::mpsc;
use gpui::{Context, Task, WeakEntity, Window};
use nekoterm_store::transfer_ledger::MAX_LEDGER_ENTRIES;
use nekoterm_store::{Store, StoreEvent, TransferLedgerEntry, TransferStatus};

use crate::app::with_store;
use crate::root::Root;
use crate::transfers_view::{
    LiveSource, RowAction, TransferSummary, UnifiedTransferRow, has_clearable, merge_unified_rows,
    row_actions, summarize_rows, without_resume_when_pending,
};

const LIVE_TICK: Duration = Duration::from_millis(250);

pub struct TransfersData {
    root: WeakEntity<Root>,
    live_rows: Vec<UnifiedTransferRow>,
    persisted_rows: Vec<TransferLedgerEntry>,
    /// Ledger ids being resumed in any window (queued for a connection): their Resume button is
    /// off so one transfer is not started twice.
    pending_resumes: HashSet<String>,
    /// Live and persisted rows, deduplicated and in display order.
    pub merged: Vec<UnifiedTransferRow>,
    pub summary: TransferSummary,
    pub loading: bool,
    load_gen: u64,
    store_sub: Option<(Store, nekoterm_store::settings::SubscriptionId)>,
    _store_task: Option<Task<()>>,
    _live_tick: Option<Task<()>>,
}

impl Drop for TransfersData {
    fn drop(&mut self) {
        if let Some((store, id)) = self.store_sub.take() {
            store.unsubscribe_events(id);
        }
    }
}

impl TransfersData {
    pub fn new(
        root: WeakEntity<Root>,
        initial_live: Vec<UnifiedTransferRow>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut data = Self {
            root,
            live_rows: Vec::new(),
            persisted_rows: Vec::new(),
            pending_resumes: HashSet::new(),
            merged: Vec::new(),
            summary: TransferSummary::default(),
            loading: false,
            load_gen: 0,
            store_sub: None,
            _store_task: None,
            _live_tick: None,
        };
        data.subscribe_store(cx);
        data.set_live_rows(initial_live, cx);
        data.reload_persisted(cx);
        data
    }

    /// The buttons of `row` now.
    pub fn actions_of(&self, row: &UnifiedTransferRow) -> Vec<RowAction> {
        without_resume_when_pending(row_actions(row), self.pending_resumes.contains(&row.id))
    }

    pub fn has_clearable(&self) -> bool {
        has_clearable(&self.merged)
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

    /// The live rows of every window (this window's when none is found).
    fn collect_live(&self, cx: &gpui::App) -> Vec<UnifiedTransferRow> {
        let mut rows = crate::window_hub::collect_live_transfers_across_windows(cx);
        if rows.is_empty()
            && let Some(r) = self.root.upgrade()
        {
            rows = r.read(cx).collect_live_transfers(cx);
        }
        rows
    }

    pub fn refresh_live(&mut self, cx: &mut Context<Self>) {
        self.live_rows = self.collect_live(cx);
        self.pending_resumes = crate::window_hub::pending_resume_ids_across_windows(cx);
        self.recompute();
        self.sync_live_ticker(cx);
        cx.notify();
    }

    fn any_running(&self) -> bool {
        self.live_rows
            .iter()
            .any(|r| matches!(r.status, TransferStatus::Active | TransferStatus::Paused))
    }

    fn sync_live_ticker(&mut self, cx: &mut Context<Self>) {
        let any_active = self.any_running();
        if any_active && self._live_tick.is_none() {
            self._live_tick = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(LIVE_TICK).await;
                    let keep_going = this
                        .update(cx, |d, cx| {
                            d.live_rows = d.collect_live(cx);
                            d.pending_resumes =
                                crate::window_hub::pending_resume_ids_across_windows(cx);
                            d.recompute();
                            cx.notify();
                            d.any_running()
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
                }
                cx.notify();
            },
        );
    }

    fn recompute(&mut self) {
        self.merged = merge_unified_rows(&self.live_rows, &self.persisted_rows);
        self.summary = summarize_rows(&self.merged);
    }

    pub fn clear_finished(&mut self, cx: &mut Context<Self>) {
        if let Some(root) = self.root.upgrade() {
            root.update(cx, |r, cx| r.clear_clean_finished_live_transfers(cx));
            // (that clears the other windows' browsers too)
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

    /// Carry out `action` on `row` (an action the row does not offer does nothing).
    pub fn perform(
        &mut self,
        action: RowAction,
        row: &UnifiedTransferRow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match (action, &row.live) {
            (RowAction::ResumeSaved | RowAction::RetrySaved, None) => {
                self.resume_persisted(row.to_ledger_entry(), window, cx);
                return;
            }
            (RowAction::Remove, None) => {
                self.remove_persisted(row.id.clone(), cx);
                return;
            }
            (RowAction::ShowInFolder, _) => {
                if let (Some(dir), Some(root)) = (
                    crate::transfers_view::folder_to_show(row),
                    self.root.upgrade(),
                ) {
                    root.update(cx, |r, cx| r.show_in_folder(dir, cx));
                }
                return;
            }
            (_, None) => return,
            (_, Some(_)) => {
                perform_live(action, row, cx);
            }
        }
        self.refresh_live(cx);
    }
}

/// Carry out `action` on the live transfer of `row` (Pause, Resume, Retry, Cancel), wherever the
/// row is drawn (a Transfers view, a list's strip). False when the row offers no such live action
/// or its browser or terminal is gone.
pub fn perform_live(action: RowAction, row: &UnifiedTransferRow, cx: &mut gpui::App) -> bool {
    match (action, &row.live) {
        (RowAction::Pause, Some(LiveSource::Sftp { files, id, .. })) => {
            let Some(f) = files.upgrade() else {
                return false;
            };
            let tid = *id;
            f.update(cx, |f, cx| f.pause_transfer(tid, cx));
        }
        (RowAction::Resume, Some(LiveSource::Sftp { files, id, .. })) => {
            let Some(f) = files.upgrade() else {
                return false;
            };
            let tid = *id;
            f.update(cx, |f, cx| f.resume_transfer(tid, cx));
        }
        (RowAction::Retry, Some(LiveSource::Sftp { files, id, .. })) => {
            let Some(f) = files.upgrade() else {
                return false;
            };
            let tid = *id;
            f.update(cx, |f, cx| f.retry_transfer(tid, cx));
        }
        (RowAction::Cancel, Some(LiveSource::Sftp { files, id, .. })) => {
            let Some(f) = files.upgrade() else {
                return false;
            };
            let tid = *id;
            f.update(cx, |f, cx| f.cancel_transfer(tid, cx));
        }
        (RowAction::Cancel, Some(LiveSource::Inband { term, .. })) => {
            let Some(t) = term.upgrade() else {
                return false;
            };
            t.update(cx, |t, cx| t.cancel_inband(cx));
        }
        _ => return false,
    }
    true
}
