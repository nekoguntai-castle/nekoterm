//! What the flight recorder says about transfers: one entry per batch (one user action), brought
//! up to date as its transfers end. Both ways of learning that a transfer ended (its event, or a
//! resync after events were lost) come through `FilesView::record_transfer_flight`.

use std::collections::BTreeMap;

use gpui::Context;

use super::*;
use crate::flight_recorder::{FileOp, FileRecord};

/// Batches whose items are still remembered (a retry can change a finished one).
const MAX_BATCHES: usize = 32;

#[derive(Clone, PartialEq, Eq)]
struct Item {
    upload: bool,
    name: String,
    /// Where it went (upload) or was saved (download), under the name actually written.
    place: Option<String>,
    bytes: u64,
    /// Files in it: more than one only for a folder.
    files: u64,
    failed: u64,
    why: Option<String>,
    skipped: u64,
    skip_why: Option<&'static str>,
}

/// One direction of a batch: uploads and downloads of one two-way sync are told apart. The
/// totals are kept as items come in, so a large batch is not added up again for each of them.
#[derive(Default)]
struct Totals {
    items: usize,
    files: u64,
    failed: u64,
    skipped: u64,
    bytes: u64,
    first_name: String,
    first_place: Option<String>,
    first_skip_why: Option<&'static str>,
    why: Option<String>,
}

#[derive(Default)]
pub(super) struct Batch {
    /// The terminal the browser showed when the batch was started.
    pub(super) owner: Option<PaneId>,
    items: BTreeMap<u64, Item>,
    /// Downloads, uploads.
    totals: [Totals; 2],
}

impl Batch {
    /// Take in transfer `id` as it ended; false when nothing about it is new.
    fn put(&mut self, id: u64, item: Item) -> bool {
        let old = self.items.get(&id);
        if old == Some(&item) {
            return false;
        }
        let upload = item.upload;
        let t = &mut self.totals[usize::from(upload)];
        // The reason shown may be the one this transfer gave the last time it ended.
        let stale = old.is_some_and(|o| o.why.is_some() && o.why == t.why);
        if let Some(old) = old {
            t.items -= 1;
            t.files -= old.files;
            t.failed -= old.failed;
            t.skipped -= old.skipped;
            t.bytes -= old.bytes;
        }
        if t.items == 0 {
            t.first_name = item.name.clone();
            t.first_place = item.place.clone();
            t.first_skip_why = item.skip_why;
        }
        t.items += 1;
        t.files += item.files;
        t.failed += item.failed;
        t.skipped += item.skipped;
        t.bytes += item.bytes;
        let why = item.why.clone();
        self.items.insert(id, item);
        if t.failed == 0 {
            t.why = None;
        } else if stale {
            let mut mine = self.items.values().filter(|i| i.upload == upload);
            t.why = mine.find_map(|i| i.why.clone());
        } else if t.why.is_none() {
            t.why = why;
        }
        true
    }

    fn record(&self, upload: bool, key: (u64, u64)) -> Option<FileRecord> {
        let t = &self.totals[usize::from(upload)];
        if t.items == 0 {
            return None;
        }
        let (files, failed, skipped) = (t.files, t.failed, t.skipped);
        let op = if upload {
            FileOp::Upload
        } else {
            FileOp::Download
        };
        let place = t.first_place.clone();
        let mut r = if t.items == 1 && upload {
            FileRecord::new(op, place.unwrap_or_else(|| t.first_name.clone()))
        } else if t.items == 1 {
            let mut r = FileRecord::new(op, t.first_name.clone());
            r.target = place;
            r
        } else {
            let mut r = FileRecord::new(op, format!("{files} files, first {}", t.first_name));
            r.target = place.and_then(|p| p.rsplit_once(['/', '\\']).map(|(d, _)| d.to_string()));
            r
        };
        r.error = (failed > 0).then(|| {
            let why = t.why.clone().unwrap_or_else(|| "Failed".into());
            if files > 1 {
                format!("{failed} of {files} failed: {why}")
            } else {
                why
            }
        });
        r.skipped = (skipped > 0).then(|| match t.first_skip_why {
            Some(why) if files <= 1 => why.to_string(),
            _ => format!("{skipped} of {files} skipped"),
        });
        r.skipped_some = if skipped < files { skipped } else { 0 };
        r.bytes = Some(t.bytes);
        r.batch = Some(key);
        r.owner = self.owner;
        Some(r)
    }
}

impl FilesView {
    /// `batch` was started, or a transfer of it queued: it belongs to the terminal its route
    /// names, else to the one shown now. The first answer stays.
    pub(super) fn flight_batch_started(&mut self, batch: u64) {
        let owner = match self.route_of_batch(batch) {
            StripRoute::Server(Some(pane)) => Some(pane),
            _ => self.flight_owner,
        };
        self.flight_batches.entry(batch).or_insert_with(|| Batch {
            owner,
            ..Default::default()
        });
        while self.flight_batches.len() > MAX_BATCHES {
            let Some(old) = self
                .flight_batches
                .keys()
                .copied()
                .find(|b| *b != batch && !self.board.batch_live(*b))
            else {
                break;
            };
            self.flight_batches.remove(&old);
        }
    }

    /// Transfer `id` is in an end state; `result` is the queue's, if it still has it.
    pub(super) fn record_transfer_flight(
        &mut self,
        id: TransferId,
        result: Option<&TransferResult>,
        cx: &mut Context<Self>,
    ) {
        let Some(row) = self.board.row(id) else {
            return;
        };
        let mut place = self.dests.get(&id).map(|d| match &d.at {
            ops::Where::Local(p) => p.display().to_string(),
            ops::Where::Remote(p) => safe_text(p.as_bytes()),
        });
        let mut item = Item {
            upload: row.direction == Direction::Upload,
            name: row.name.clone(),
            place: None,
            bytes: row.bytes_done,
            files: 1,
            failed: 0,
            why: None,
            skipped: 0,
            skip_why: None,
        };
        match result {
            Some(TransferResult::File(FileOutcome::Completed { destination, .. })) => {
                let got = destination
                    .as_str()
                    .rsplit(['/', '\\'])
                    .next()
                    .unwrap_or("");
                if !got.is_empty()
                    && let Some(p) = &mut place
                    && let Some(cut) = p.rfind(['/', '\\'])
                {
                    p.truncate(cut + 1);
                    p.push_str(&safe_text(got.as_bytes()));
                }
            }
            Some(TransferResult::File(FileOutcome::Skipped(reason)))
                if *reason != SkipReason::FinishedEarlier =>
            {
                item.skipped = 1;
                item.skip_why = Some(match reason {
                    SkipReason::ChangedSinceScan => "The destination changed since the scan",
                    SkipReason::NoAnswer => "No answer to the question about the existing file",
                    _ => "The existing item was kept",
                });
            }
            Some(TransferResult::Tree { report, .. }) => {
                item.files =
                    (report.files_completed + report.files_skipped + report.failures_total).max(1);
                item.failed = report.failures_total;
                item.skipped = report.files_skipped;
                item.why = report.failures.first().map(|(_, e)| plain_error(e));
            }
            _ => {}
        }
        item.place = place;
        match row.state {
            RowState::Failed => {
                item.failed = item.failed.max(1);
                item.why = Some(row.error.clone().unwrap_or_else(|| "Failed".into()));
            }
            RowState::Cancelled => {
                item.failed = item.failed.max(1);
                item.why = Some("Cancelled".into());
            }
            _ => {}
        }
        let (number, upload) = (row.batch, item.upload);
        let key = (self.owner_id(), number);
        self.flight_batch_started(number);
        let Some(batch) = self.flight_batches.get_mut(&number) else {
            return;
        };
        if batch.put(id.0, item)
            && let Some(r) = batch.record(upload, key)
        {
            cx.emit(FilesEvent::Flight(Box::new(r)));
        }
    }
}

#[cfg(all(test, not(windows)))]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use gpui::{Entity, TestAppContext, VisualTestContext};
    use nekoterm_core::ssh::Untrusted;

    use super::*;
    use crate::flight_recorder::SessionFlightLog;

    type Records = Rc<RefCell<Vec<FileRecord>>>;

    fn view(cx: &mut TestAppContext) -> (Entity<FilesView>, Records, &mut VisualTestContext) {
        let queue = TransferQueue::new(Default::default()).expect("queue");
        let (view, vcx) =
            cx.add_window_view(|_, cx| FilesView::new("host".into(), queue, false, None, cx));
        let records: Records = Default::default();
        let sink = records.clone();
        vcx.update(|_, cx| {
            cx.subscribe(&view, move |_, ev, _| {
                if let FilesEvent::Flight(r) = ev {
                    sink.borrow_mut().push((**r).clone());
                }
            })
            .detach();
        });
        (view, records, vcx)
    }

    fn add(v: &mut FilesView, id: u64, batch: u64, state: RowState, dir: Direction) {
        let mut row = Row::new(TransferId(id), batch, format!("f{id}"), dir);
        row.state = state;
        row.bytes_done = 10;
        v.board.add(row);
        v.batch_of.insert(TransferId(id), batch);
        v.flight_batch_started(batch);
    }

    fn done(name: &str) -> TransferResult {
        TransferResult::File(FileOutcome::Completed {
            bytes: 10,
            resumed_from: 0,
            destination: Untrusted::line(name, 200),
        })
    }

    #[gpui::test]
    fn a_finished_transfer_is_recorded_under_the_name_it_was_written_as(cx: &mut TestAppContext) {
        let (view, records, vcx) = view(cx);
        vcx.update(|_, cx| {
            view.update(cx, |v, cx| {
                add(v, 1, 1, RowState::Completed, Direction::Upload);
                v.dests.insert(
                    TransferId(1),
                    ops::DestInfo {
                        at: ops::Where::Remote(RemotePath::from("/srv/f1")),
                        is_dir: false,
                    },
                );
                v.record_transfer_flight(TransferId(1), Some(&done("/srv/f1 (1)")), cx);
            });
        });
        let r = records.borrow();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].path, "/srv/f1 (1)");
        assert_eq!((r[0].error.as_ref(), r[0].skipped.as_ref()), (None, None));
        assert_eq!(r[0].bytes, Some(10));
    }

    #[gpui::test]
    fn skipped_and_failed_transfers_are_not_successes(cx: &mut TestAppContext) {
        let (view, records, vcx) = view(cx);
        vcx.update(|_, cx| {
            view.update(cx, |v, cx| {
                add(v, 1, 1, RowState::Completed, Direction::Upload);
                let skip = TransferResult::File(FileOutcome::Skipped(SkipReason::UserSkipped));
                v.record_transfer_flight(TransferId(1), Some(&skip), cx);
                add(v, 2, 2, RowState::Failed, Direction::Download);
                v.record_transfer_flight(TransferId(2), None, cx);
            });
        });
        let r = records.borrow();
        assert_eq!(r[0].skipped.as_deref(), Some("The existing item was kept"));
        assert_eq!(r[0].error, None);
        assert_eq!(r[1].error.as_deref(), Some("Failed"));
        assert_eq!(r[1].op, FileOp::Download);
    }

    #[gpui::test]
    fn an_end_learned_by_resync_is_recorded_once(cx: &mut TestAppContext) {
        let (view, records, vcx) = view(cx);
        vcx.update(|_, cx| {
            view.update(cx, |v, cx| {
                add(v, 1, 1, RowState::Completed, Direction::Upload);
                v.reconcile_resync_terminal(&[], &[(TransferId(1), Some(done("f1")))], cx);
            });
        });
        assert_eq!(records.borrow().len(), 1, "the resync alone records it");
        // The delayed event for the same end adds nothing.
        vcx.update(|_, cx| {
            view.update(cx, |v, cx| {
                v.record_transfer_flight(TransferId(1), Some(&done("f1")), cx);
            });
        });
        assert_eq!(records.borrow().len(), 1);
    }

    #[gpui::test]
    fn a_large_batch_is_one_entry_and_keeps_the_rest_of_the_timeline(cx: &mut TestAppContext) {
        let (view, records, vcx) = view(cx);
        vcx.update(|_, cx| {
            view.update(cx, |v, cx| {
                for id in 1..=600 {
                    let state = if id == 7 {
                        RowState::Failed
                    } else {
                        RowState::Completed
                    };
                    add(v, id, 1, state, Direction::Upload);
                    v.record_transfer_flight(TransferId(id), None, cx);
                }
            });
        });
        let mut log = SessionFlightLog::default();
        log.record_note("before", 1);
        for r in records.borrow().iter() {
            log.record_file(r.clone(), 2);
        }
        let all: Vec<String> = log.events().map(|e| e.summary()).collect();
        assert_eq!(all, ["before", "Upload 600 files, first f1"]);
        let detail = log.events().next_back().map(|e| e.detail());
        assert!(detail.is_some_and(|d| d.contains("1 of 600 failed") && d.contains("6000")),);
    }

    #[gpui::test]
    fn a_batch_belongs_to_the_terminal_shown_or_dropped_on_when_it_started(
        cx: &mut TestAppContext,
    ) {
        let (view, records, vcx) = view(cx);
        let (first, dropped, later) = (PaneId::alloc(), PaneId::alloc(), PaneId::alloc());
        let (own, from_drop) = vcx.update(|_, cx| {
            view.update(cx, |v, _| {
                v.set_flight_owner(Some(first));
                let own = v.new_batch(StripRoute::FilesPane);
                // The upload was dropped on a terminal before the dock showed one.
                let from_drop = v.new_batch(StripRoute::Server(Some(dropped)));
                // The dock moves on while both are still being planned.
                v.set_flight_owner(Some(later));
                add(v, 1, own, RowState::Completed, Direction::Upload);
                add(v, 2, from_drop, RowState::Completed, Direction::Upload);
                (own, from_drop)
            })
        });
        assert_ne!(own, from_drop);
        vcx.update(|_, cx| {
            view.update(cx, |v, cx| {
                v.record_transfer_flight(TransferId(1), Some(&done("f1")), cx);
                v.record_transfer_flight(TransferId(2), Some(&done("f2")), cx);
            });
        });
        let owners: Vec<_> = records.borrow().iter().map(|r| r.owner).collect();
        assert_eq!(owners, [Some(first), Some(dropped)]);
    }

    /// A two-way sync puts both directions in one batch: each is counted for itself.
    #[gpui::test]
    fn uploads_and_downloads_of_one_batch_are_counted_apart(cx: &mut TestAppContext) {
        let (view, records, vcx) = view(cx);
        vcx.update(|_, cx| {
            view.update(cx, |v, cx| {
                for (id, dir) in [
                    (1, Direction::Upload),
                    (2, Direction::Download),
                    (3, Direction::Upload),
                ] {
                    add(v, id, 1, RowState::Completed, dir);
                    v.record_transfer_flight(TransferId(id), None, cx);
                }
            });
        });
        let mut log = SessionFlightLog::default();
        for r in records.borrow().iter() {
            log.record_file(r.clone(), 1);
        }
        let all: Vec<String> = log.events().map(|e| e.summary()).collect();
        assert_eq!(all, ["Download f2", "Upload 2 files, first f1"]);
    }

    /// An entry shows when its batch last changed, how many were skipped, and totals that
    /// follow a transfer which ends a second time in another way.
    #[gpui::test]
    fn a_batch_entry_is_brought_up_to_date(cx: &mut TestAppContext) {
        let (view, records, vcx) = view(cx);
        let skip = TransferResult::File(FileOutcome::Skipped(SkipReason::UserSkipped));
        vcx.update(|_, cx| {
            view.update(cx, |v, cx| {
                add(v, 1, 1, RowState::Completed, Direction::Upload);
                v.record_transfer_flight(TransferId(1), None, cx);
                add(v, 2, 1, RowState::Failed, Direction::Upload);
                v.record_transfer_flight(TransferId(2), None, cx);
            });
        });
        let mut log = SessionFlightLog::default();
        log.record_file(records.borrow()[0].clone(), 100);
        log.record_file(records.borrow()[1].clone(), 200);
        log.record_note("between", 300);
        assert!(log.events().next().is_some_and(|e| e.failed()));
        vcx.update(|_, cx| {
            view.update(cx, |v, cx| {
                if let Some(row) = v.board.rows.iter_mut().find(|r| r.id == TransferId(2)) {
                    row.state = RowState::Completed;
                }
                v.record_transfer_flight(TransferId(2), Some(&skip), cx);
            });
        });
        log.record_file(records.borrow()[2].clone(), 400);
        let last = log.events().next_back().expect("entry");
        assert_eq!(last.at_ms, 400);
        assert_eq!(last.summary(), "Upload 2 files, first f1 (1 skipped)");
        assert!(!last.failed(), "{}", last.detail());
        assert_eq!(log.len(), 2);
    }

    #[gpui::test]
    fn the_reason_shown_is_one_a_transfer_still_has(cx: &mut TestAppContext) {
        let (view, records, vcx) = view(cx);
        vcx.update(|_, cx| {
            view.update(cx, |v, cx| {
                for (id, why) in [(1, "Disk full"), (2, "Permission denied")] {
                    add(v, id, 1, RowState::Failed, Direction::Upload);
                    if let Some(row) = v.board.rows.iter_mut().find(|r| r.id == TransferId(id)) {
                        row.error = Some(why.into());
                    }
                    v.record_transfer_flight(TransferId(id), None, cx);
                }
                // The one that gave the reason ends well after all.
                if let Some(row) = v.board.rows.iter_mut().find(|r| r.id == TransferId(1)) {
                    row.state = RowState::Completed;
                }
                v.record_transfer_flight(TransferId(1), None, cx);
            });
        });
        let last = records.borrow().last().and_then(|r| r.error.clone());
        assert_eq!(last.as_deref(), Some("1 of 2 failed: Permission denied"));
    }
}
