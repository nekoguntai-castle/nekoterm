//! What a connected browser tells the flight recorder, against `sftp-server` on this machine.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use gpui::{Entity, TestAppContext, VisualTestContext};

use super::server_tests::server;
use super::*;
use crate::flight_recorder::{FileOp, FileRecord, UndoHook, UndoRecord};

type Records = Rc<RefCell<Vec<FileRecord>>>;

struct Fixture {
    view: Entity<FilesView>,
    records: Records,
    dir: tempfile::TempDir,
    /// The server process lives as long as this.
    _child: tokio::process::Child,
}

fn fixture(cx: &mut TestAppContext) -> Option<(Fixture, &mut VisualTestContext)> {
    cx.executor().allow_parking();
    let rt = nekoterm_core::ssh::runtime::handle().expect("runtime");
    let (client, _child) = rt.block_on(server())?;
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
        view.update(cx, |v, cx| {
            v.attach(client, cx);
            v.set_origin_connection("a@h:22".into());
            v.set_flight_route(crate::route_identity::RouteIdentity::for_test(Some("key")));
            v.set_flight_owner(Some(PaneId::alloc()));
        });
    });
    let dir = tempfile::tempdir().expect("dir");
    Some((
        Fixture {
            view,
            records,
            dir,
            _child,
        },
        vcx,
    ))
}

fn until(cx: &mut VisualTestContext, mut done: impl FnMut(&mut VisualTestContext) -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        cx.run_until_parked();
        if done(cx) {
            return;
        }
        assert!(std::time::Instant::now() < deadline, "timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn rp(p: &std::path::Path) -> RemotePath {
    RemotePath::from(p.to_str().unwrap_or_default())
}

/// Open the built-in editor on `path` and return it.
fn edit(
    f: &Fixture,
    path: &std::path::Path,
    cx: &mut VisualTestContext,
) -> Entity<inline_edit::InlineEditDialog> {
    let remote = rp(path);
    f.view
        .update(cx, |v, cx| v.open_inline_edit_path(remote, None, cx));
    let view = f.view.clone();
    until(cx, |cx| {
        view.read_with(cx, |v, _| v.inline_edit_dialog.is_some())
    });
    f.view.read_with(cx, |v, _| {
        v.inline_edit_dialog
            .as_ref()
            .map(|(d, _)| d.clone())
            .expect("dialog")
    })
}

#[gpui::test]
fn an_editor_save_is_recorded_with_an_undo_that_restores_the_file(cx: &mut TestAppContext) {
    let Some((f, cx)) = fixture(cx) else {
        return;
    };
    let file = f.dir.path().join("app.conf");
    std::fs::write(&file, "before").expect("write");
    let dialog = edit(&f, &file, cx);
    dialog.update(cx, |d, cx| d.type_and_save_for_test("after", cx));
    let records = f.records.clone();
    until(cx, |_| !records.borrow().is_empty());
    let record = f.records.borrow()[0].clone();
    assert_eq!(record.op, FileOp::InlineEdit);
    assert!(record.owner.is_some());
    let undo: UndoRecord = record.undo.expect("undo");
    assert!(matches!(undo.hook, UndoHook::Edit { .. }));
    // The open editor holds the file; close it, as the user does before an undo.
    drop(dialog);
    f.view.update(cx, |v, cx| v.close_inline_edit_dialog(cx));
    cx.run_until_parked();
    let job = f
        .view
        .update(cx, |v, cx| {
            v.flight_undo(undo.hook, None, (PaneId::alloc(), false), cx)
        })
        .expect("started");
    // Registered, so that Watch only and a lock turning on can reach it.
    assert_eq!(
        cx.update(|_, app| flight_undo::RunningUndos::started_for_test("a@h:22", app)),
        1
    );
    let done = Rc::new(RefCell::new(None));
    let sink = done.clone();
    cx.update(|_, app| {
        app.spawn(async move |_| {
            *sink.borrow_mut() = Some(job.await);
        })
        .detach();
    });
    until(cx, |_| done.borrow().is_some());
    assert_eq!(*done.borrow(), Some(Ok(())));
    assert_eq!(std::fs::read_to_string(&file).expect("read"), "before");
}

#[gpui::test]
fn a_save_that_landed_is_kept_when_the_lock_turns_on_before_the_answer(cx: &mut TestAppContext) {
    let Some((f, cx)) = fixture(cx) else {
        return;
    };
    let file = f.dir.path().join("app.conf");
    std::fs::write(&file, "before").expect("write");
    let dialog = edit(&f, &file, cx);
    dialog.update(cx, |d, cx| d.type_and_save_for_test("after", cx));
    // The save runs by itself; the answer waits until the executor is run.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while std::fs::read_to_string(&file).unwrap_or_default() != "after" {
        assert!(std::time::Instant::now() < deadline, "not saved");
        std::thread::sleep(Duration::from_millis(5));
    }
    std::thread::sleep(Duration::from_millis(100));
    dialog.update(cx, |d, cx| d.set_prod_lock(true, cx));
    let records = f.records.clone();
    until(cx, |_| !records.borrow().is_empty());
    assert!(f.records.borrow()[0].undo.is_some());
    assert_eq!(
        dialog.read_with(cx, |d, _| d.status_for_test()).as_deref(),
        Some("Saved. Production lock turned on while saving.")
    );
}

#[gpui::test]
fn a_delete_is_recorded_for_the_terminal_it_was_started_in(cx: &mut TestAppContext) {
    let Some((f, cx)) = fixture(cx) else {
        return;
    };
    let file = f.dir.path().join("old.log");
    std::fs::write(&file, "x").expect("write");
    let owner = f.view.read_with(cx, |v, _| v.flight_owner_for_test());
    let folder = rp(f.dir.path());
    f.view.update(cx, |v, cx| {
        let here = OpFolder {
            dir: folder,
            epoch: v.attach_epoch,
        };
        v.start_delete(here, vec![(b"old.log".to_vec(), FileType::File)], false, cx);
        // The dock moves on to another terminal while it runs.
        v.set_flight_owner(Some(PaneId::alloc()));
    });
    let records = f.records.clone();
    until(cx, |_| !records.borrow().is_empty());
    let r = f.records.borrow()[0].clone();
    assert_eq!(r.op, FileOp::Delete);
    assert!(r.path.contains("old.log"), "{}", r.path);
    assert_eq!((r.error, r.owner), (None, owner));
    assert!(!file.exists());
}

#[gpui::test]
fn an_external_edit_upload_is_recorded_with_its_result(cx: &mut TestAppContext) {
    let Some((f, cx)) = fixture(cx) else {
        return;
    };
    let data = f.dir.path().to_path_buf();
    f.view.update(cx, |v, cx| {
        v.edits = edit::EditManager::new(&data);
        let remote = RemotePath::from("/srv/notes.txt");
        let (id, epoch, lp, _cancel) = v
            .edits
            .begin_download(&remote, b"notes.txt")
            .expect("begin");
        edit::write_owner_only_atomic(&lp, b"hello").expect("write");
        assert!(v.edits.activate(
            id,
            epoch,
            remote,
            "notes.txt".into(),
            lp.clone(),
            edit::RemoteBaseline {
                size: Some(5),
                mtime: Some(100),
                mode: Some(0o644),
                remote_hash: edit::sha256_bytes(b"hello"),
                observed_at: std::time::SystemTime::now(),
            },
            edit::stamp_of(&lp),
            edit::sha256_bytes(b"hello"),
        ));
        let snapshot_path = v.edits.next_snapshot_path(id);
        v.on_msg(
            Msg::EditUploaded {
                id,
                epoch,
                stamp: edit::stamp_of(&lp).expect("stamp"),
                hash: edit::sha256_bytes(b"v2"),
                snapshot_path,
                result: Err(SftpError::SessionClosed),
            },
            cx,
        );
    });
    cx.run_until_parked();
    let records = f.records.borrow();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].op, FileOp::ExternalEdit);
    assert_eq!(records[0].path, "/srv/notes.txt");
    assert!(records[0].error.is_some());
}

#[gpui::test]
fn a_rename_that_could_not_be_looked_at_offers_no_undo(cx: &mut TestAppContext) {
    let Some((f, cx)) = fixture(cx) else {
        return;
    };
    f.view.update(cx, |v, cx| {
        let mut record = FileRecord::new(FileOp::Rename, "/a");
        record.undo = v.flight_identity().map(|stamp| UndoRecord {
            stamp,
            hook: UndoHook::Rename {
                from: RemotePath::from("/a"),
                to: RemotePath::from("/b"),
                item: Default::default(),
            },
        });
        assert!(record.undo.is_some());
        let folder = v.here();
        v.on_msg(
            Msg::OpDone {
                folder,
                what: "Rename",
                result: Ok(()),
                select: None,
                affected_path: None,
                record: Some(Box::new(record)),
            },
            cx,
        );
    });
    cx.run_until_parked();
    let records = f.records.borrow();
    assert_eq!(records.len(), 1);
    assert!(records[0].undo.is_none());
}

#[gpui::test]
fn closing_the_browser_stops_its_running_undo(cx: &mut TestAppContext) {
    let queue = TransferQueue::new(Default::default()).expect("queue");
    let (stop, closed) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let held = (stop.clone(), closed.clone());
    let window = cx.add_window(move |_, cx| {
        let mut v = FilesView::new("host".into(), queue, false, None, cx);
        v.flight_stops.push(held);
        v
    });
    window
        .update(cx, |_, window, _| window.remove_window())
        .expect("close");
    cx.run_until_parked();
    assert!(stop.load(Ordering::Acquire));
    assert!(closed.load(Ordering::Acquire), "it says why");
}

#[gpui::test]
fn a_retried_transfer_belongs_to_the_terminal_of_its_first_run(cx: &mut TestAppContext) {
    let Some((f, cx)) = fixture(cx) else {
        return;
    };
    let first = f.view.read_with(cx, |v, _| v.flight_owner_for_test());
    let missing = f.dir.path().join("missing");
    let target = rp(&f.dir.path().join("target"));
    f.view.update(cx, |v, cx| {
        // A Files pane route names no terminal: only the batch itself remembers.
        let batch = v.new_batch(StripRoute::FilesPane);
        let info = ops::DestInfo {
            at: ops::Where::Remote(target.clone()),
            is_dir: false,
        };
        v.enqueue(
            batch,
            Direction::Upload,
            "missing".into(),
            Location::Local(missing),
            Location::Remote(v.ep, target),
            info,
            cx,
        );
    });
    let records = f.records.clone();
    until(cx, |_| !records.borrow().is_empty());
    let id = f.view.read_with(cx, |v, _| v.board.rows[0].id);
    f.view.update(cx, |v, cx| {
        v.set_flight_owner(Some(PaneId::alloc()));
        v.retry(id, cx);
    });
    let records = f.records.clone();
    until(cx, |_| records.borrow().len() > 1);
    let owners: Vec<_> = f.records.borrow().iter().map(|r| r.owner).collect();
    assert_eq!(owners, [first, first]);
}

#[gpui::test]
fn owners_of_edits_that_are_gone_are_forgotten(cx: &mut TestAppContext) {
    let Some((f, cx)) = fixture(cx) else {
        return;
    };
    let file = f.dir.path().join("notes.txt");
    std::fs::write(&file, "x").expect("write");
    let data = f.dir.path().join("edits");
    f.view.update(cx, |v, cx| {
        v.edits = edit::EditManager::new(&data);
        v.flight_edit_owners.insert(999, None);
        v.begin_edit_download(
            rp(&file),
            b"notes.txt".to_vec(),
            "notes.txt".into(),
            None,
            cx,
        );
        assert_eq!(v.flight_edit_owners.len(), 1);
        assert!(!v.flight_edit_owners.contains_key(&999));
    });
}

/// A first run that belonged to no terminal: the retry does not pick up the one shown now.
#[gpui::test]
fn a_retry_of_a_run_with_no_terminal_gains_none(cx: &mut TestAppContext) {
    let Some((f, cx)) = fixture(cx) else {
        return;
    };
    let missing = f.dir.path().join("missing");
    let target = rp(&f.dir.path().join("target"));
    f.view.update(cx, |v, cx| {
        v.set_flight_owner(None);
        let batch = v.new_batch(StripRoute::FilesPane);
        let info = ops::DestInfo {
            at: ops::Where::Remote(target.clone()),
            is_dir: false,
        };
        v.enqueue(
            batch,
            Direction::Upload,
            "missing".into(),
            Location::Local(missing),
            Location::Remote(v.ep, target),
            info,
            cx,
        );
    });
    let records = f.records.clone();
    until(cx, |_| !records.borrow().is_empty());
    let id = f.view.read_with(cx, |v, _| v.board.rows[0].id);
    f.view.update(cx, |v, cx| {
        v.set_flight_owner(Some(PaneId::alloc()));
        v.retry(id, cx);
    });
    let records = f.records.clone();
    until(cx, |_| records.borrow().len() > 1);
    let owners: Vec<_> = f.records.borrow().iter().map(|r| r.owner).collect();
    assert_eq!(owners, [None, None]);
}
