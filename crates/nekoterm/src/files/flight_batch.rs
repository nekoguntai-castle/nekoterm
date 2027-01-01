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

#[derive(Default)]
pub(super) struct Batch {
    /// The terminal the browser showed when the batch was started.
    owner: Option<PaneId>,
    items: BTreeMap<u64, Item>,
}

impl Batch {
    /// A transfer started again under a new number.
    pub(super) fn forget(&mut self, id: TransferId) {
        self.items.remove(&id.0);
    }

    fn record(&self, key: (u64, u64)) -> Option<FileRecord> {
        let first = self.items.values().next()?;
        let sum = |f: fn(&Item) -> u64| self.items.values().map(f).sum::<u64>();
        let (files, failed, skipped) = (sum(|i| i.files), sum(|i| i.failed), sum(|i| i.skipped));
        let single = self.items.len() == 1;
        let op = if first.upload {
            FileOp::Upload
        } else {
            FileOp::Download
        };
        let place = first.place.clone();
        let mut r = if single && first.upload {
            FileRecord::new(op, place.unwrap_or_else(|| first.name.clone()))
        } else if single {
            let mut r = FileRecord::new(op, first.name.clone());
            r.target = place;
            r
        } else {
            let mut r = FileRecord::new(op, format!("{files} files, first {}", first.name));
            r.target = place.and_then(|p| p.rsplit_once(['/', '\\']).map(|(d, _)| d.to_string()));
            r
        };
        let why = self.items.values().find_map(|i| i.why.clone());
        r.error = (failed > 0).then(|| {
            let why = why.unwrap_or_else(|| "Failed".into());
            if files > 1 {
                format!("{failed} of {files} failed: {why}")
            } else {
                why
            }
        });
        r.skipped = (skipped > 0).then(|| match first.skip_why {
            Some(why) if files <= 1 => why.to_string(),
            _ => format!("{skipped} of {files} skipped"),
        });
        r.bytes = Some(sum(|i| i.bytes));
        r.batch = Some(key);
        r.owner = self.owner;
        Some(r)
    }
}

impl FilesView {
    /// A transfer of `batch` was queued: the batch belongs to the terminal shown now.
    pub(super) fn flight_batch_started(&mut self, batch: u64) {
        let owner = self.flight_owner;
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
        let number = row.batch;
        let key = (self.owner_id(), number);
        let batch = self.flight_batches.entry(number).or_insert_with(|| Batch {
            owner: self.flight_owner,
            ..Default::default()
        });
        if batch.items.get(&id.0) == Some(&item) {
            return;
        }
        batch.items.insert(id.0, item);
        if let Some(r) = batch.record(key) {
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
}
