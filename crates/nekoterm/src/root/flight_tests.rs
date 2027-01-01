//! The flight recorder in real windows: the drawer, what a pane's log follows, and what stops
//! an undo.

use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};

use gpui::{TestAppContext, WindowHandle};
use nekoterm_core::ssh::sftp::{RemotePath, SftpClient, TransferQueue};
use nekoterm_store::Store;

use super::super::*;
use crate::files::{FilesView, ProdLockInfo, ProdLockReason};
use crate::flight_recorder::{
    ConnectionStamp, FileOp, FileRecord, FlightHandle, FlightMark, UndoHook, UndoRecord, UndoStatus,
};
use crate::route_identity::RouteIdentity;
use crate::session::{EventSource, Session, SessionEvent};
use crate::window_hub::{init_for_test, open_new_window, transfer_tab_to_window};

struct MockSession;
impl Session for MockSession {
    fn write(&self, _data: &[u8]) {}
    fn resize(&self, _cols: u16, _rows: u16) {}
    fn close(&self) {}
}
struct MockEvents(Receiver<SessionEvent>);
impl EventSource for MockEvents {
    fn recv(&mut self) -> Option<SessionEvent> {
        self.0.recv().ok()
    }
}

fn open(cx: &mut TestAppContext) -> (WindowHandle<Root>, Store) {
    let store = Store::open_in_memory().expect("in-memory store");
    cx.update(|app| init_for_test(store.clone(), app));
    let w = cx
        .update(|app| open_new_window(Vec::new(), app))
        .expect("window");
    cx.run_until_parked();
    (w, store)
}

/// An SSH tab with its real event subscription.
fn ssh_tab(
    w: WindowHandle<Root>,
    cx: &mut TestAppContext,
) -> (u64, PaneId, Entity<SshView>, Sender<SessionEvent>) {
    let (tx, rx) = channel();
    let connected = crate::session::Connected {
        session: Arc::new(MockSession),
        events: Box::new(MockEvents(rx)),
    };
    let (tab, pane, view) = w
        .update(cx, |r, window, cx| {
            let (tab, view) =
                r.add_ssh_tab_for_test(connected, "db.example.org".into(), window, cx);
            let pane = r.tab_pane_ids_for_test(tab)[0];
            (tab, pane, view)
        })
        .expect("ssh tab");
    cx.run_until_parked();
    (tab, pane, view, tx)
}

fn log_of(w: WindowHandle<Root>, pane: PaneId, cx: &mut TestAppContext) -> FlightHandle {
    w.update(cx, |r, _, _| r.flight_log(pane).expect("log"))
        .expect("window")
}

fn summaries(log: &FlightHandle) -> Vec<String> {
    log.borrow().events().map(|e| e.summary()).collect()
}

#[gpui::test]
fn only_one_of_the_two_bottom_drawers_is_open(cx: &mut TestAppContext) {
    let (w, _store) = open(cx);
    let (_, pane, ..) = ssh_tab(w, cx);
    let step = |a: Action, cx: &mut TestAppContext| {
        w.update(cx, |r, window, cx| r.run_action_for_test(a, window, cx))
            .expect("action");
        cx.run_until_parked();
        w.update(cx, |r, _, cx| {
            (
                r.fleet_diff_visible,
                r.flight_visible,
                r.flight_panel.read(cx).pane(),
            )
        })
        .expect("window")
    };
    assert_eq!(
        step(Action::ToggleFlightRecorder, cx),
        (false, true, Some(pane))
    );
    let fleet = step(Action::ToggleFleetDiff, cx);
    assert_eq!((fleet.0, fleet.1), (true, false));
    let flight = step(Action::ToggleFlightRecorder, cx);
    assert_eq!((flight.0, flight.1), (false, true));
    let closed = step(Action::ToggleFlightRecorder, cx);
    assert_eq!((closed.0, closed.1), (false, false));
}

#[gpui::test]
fn the_pane_log_follows_its_session_events(cx: &mut TestAppContext) {
    let (w, _store) = open(cx);
    let (_, pane, view, _tx) = ssh_tab(w, cx);
    let log = log_of(w, pane, cx);
    log.borrow_mut().clear();
    view.update(cx, |_, cx| {
        cx.emit(SshEvent::Established);
        cx.emit(SshEvent::FlightFile(Box::new(FileRecord::new(
            FileOp::Upload,
            "/srv/a",
        ))));
        cx.emit(SshEvent::Disconnected);
        cx.emit(SshEvent::Established);
    });
    cx.run_until_parked();
    assert_eq!(
        summaries(&log),
        ["Connected", "Upload /srv/a", "Disconnected", "Reconnected"]
    );
}

#[gpui::test]
fn the_log_moves_with_its_tab_to_another_window(cx: &mut TestAppContext) {
    let (w1, _store) = open(cx);
    let w2 = cx
        .update(|app| open_new_window(Vec::new(), app))
        .expect("window 2");
    cx.run_until_parked();
    let (tab, pane, view, _tx) = ssh_tab(w1, cx);
    let log = log_of(w1, pane, cx);
    log.borrow_mut().record_note("before the move", 1);
    assert!(cx.update(|app| transfer_tab_to_window(
        w1.window_id(),
        tab,
        w2.window_id(),
        None,
        None,
        app
    )));
    cx.run_until_parked();
    assert!(Rc::ptr_eq(&log, &log_of(w2, pane, cx)));
    view.update(cx, |_, cx| cx.emit(SshEvent::Disconnected));
    cx.run_until_parked();
    assert_eq!(
        summaries(&log).last().map(String::as_str),
        Some("Disconnected")
    );
}

#[gpui::test]
fn closing_a_private_tab_clears_its_log_and_closing_any_pane_drops_it(cx: &mut TestAppContext) {
    let (w, _store) = open(cx);
    ssh_tab(w, cx);
    let (_, private, ..) = ssh_tab(w, cx);
    let (_, plain, ..) = ssh_tab(w, cx);
    let kept = log_of(w, private, cx);
    kept.borrow_mut().record_note("secret plan", 1);
    let weak = Rc::downgrade(&log_of(w, plain, cx));
    w.update(cx, |r, window, cx| {
        if let Some(ps) = r.ws.pane_mut(private) {
            ps.private = true;
        }
        r.close_pane(private, window, cx);
        r.close_pane(plain, window, cx);
    })
    .expect("close");
    cx.run_until_parked();
    assert!(kept.borrow().is_empty());
    assert!(weak.upgrade().is_none());
}

#[gpui::test]
fn a_private_pane_export_leaves_out_the_host(cx: &mut TestAppContext) {
    let (w, _store) = open(cx);
    let (_, pane, ..) = ssh_tab(w, cx);
    let log = log_of(w, pane, cx);
    log.borrow_mut()
        .record_note("on 127.0.0.1 as tester@127.0.0.1, db.example.org", 1);
    let text = w
        .update(cx, |r, _, cx| {
            if let Some(ps) = r.ws.pane_mut(pane) {
                ps.private = true;
            }
            let e = r.flight_export(pane, cx).expect("export");
            // Back before the window draws: only the export is under test here.
            if let Some(ps) = r.ws.pane_mut(pane) {
                ps.private = false;
            }
            e.log.borrow().markdown(&e.ctx, 2)
        })
        .expect("window");
    assert!(!text.contains("127.0.0.1"), "{text}");
    assert!(!text.contains("db.example.org"), "{text}");
}

// ---------------------------------------------------------------- undo

/// A rename on disk, recorded in `pane`'s log with an undo made on `connection`.
fn record_rename(
    log: &FlightHandle,
    dir: &std::path::Path,
    connection: &str,
) -> (u64, std::path::PathBuf, std::path::PathBuf) {
    let (from, to) = (dir.join("old"), dir.join("new"));
    std::fs::write(&to, "renamed").expect("write");
    let rp = |p: &std::path::Path| RemotePath::from(p.to_str().unwrap_or_default());
    let mut r = FileRecord::new(FileOp::Rename, "old");
    r.undo = Some(UndoRecord {
        stamp: ConnectionStamp {
            route: RouteIdentity::for_test(Some("key")),
            connection: connection.into(),
        },
        hook: UndoHook::Rename {
            from: rp(&from),
            to: rp(&to),
        },
    });
    (log.borrow_mut().record_file(r, 1), from, to)
}

#[cfg(unix)]
struct Server {
    client: SftpClient,
    _child: tokio::process::Child,
}

#[cfg(unix)]
fn sftp() -> Option<Server> {
    let rt = nekoterm_core::ssh::runtime::handle().expect("runtime");
    let (client, _child) = rt.block_on(crate::files::server_tests::server())?;
    Some(Server { client, _child })
}

#[cfg(unix)]
/// A tab whose Files view is connected (to `sftp-server`) as `connection`.
fn files_tab(
    w: WindowHandle<Root>,
    server: &Server,
    connection: &str,
    cx: &mut TestAppContext,
) -> (PaneId, Entity<FilesView>) {
    let client = server.client.clone();
    let connection = connection.to_string();
    let out = w
        .update(cx, move |r, window, cx| {
            let queue = TransferQueue::new(Default::default()).expect("queue");
            let files = cx.new(|cx| FilesView::new("127.0.0.1".into(), queue, false, None, cx));
            files.update(cx, |f, cx| {
                f.attach(client, cx);
                f.set_origin_connection(connection);
                f.set_flight_route(RouteIdentity::for_test(Some("key")));
            });
            let start = crate::ssh_view::SshStart {
                opts: nekoterm_core::ssh::ConnectOptions::new("127.0.0.1", 22, "tester"),
                label: "files".into(),
                post_login: None,
                bookmark_id: None,
                destination: None,
                notices: Vec::new(),
                x11: crate::x11::Plan::QUICK,
                agent_forwarding: crate::agent_fwd::Plan::QUICK,
                files: true,
                private: false,
                pending_history: None,
                typed_user: false,
                keyed_address: None,
                degraded_secrets: false,
                force_new_connection: false,
                reuse_lease: None,
                retargets: Default::default(),
            };
            let view = cx.new(|cx| SshView::new_files_for_test(start, files.clone(), cx));
            let id = PaneId::alloc();
            let sub = cx.subscribe(&view, |_, _, _, _| {});
            r.push_tab(
                id,
                Pane::Ssh(view),
                "files".into(),
                None,
                Layers::default(),
                LogMeta::default(),
                None,
                sub,
                Placement::NewTab,
                window,
                cx,
            );
            (id, files)
        })
        .expect("files tab");
    cx.run_until_parked();
    out
}

fn undo(w: WindowHandle<Root>, pane: PaneId, id: u64, cx: &mut TestAppContext) -> Vec<String> {
    let toasts = w
        .update(cx, |r, window, cx| {
            r.flight_undo(pane, id, window, cx);
            r.toast_texts_for_test()
        })
        .expect("undo");
    cx.run_until_parked();
    toasts
}

/// The undo runs on the SSH runtime: wait for it.
#[cfg(unix)]
fn settle(log: &FlightHandle, id: u64, cx: &mut TestAppContext) -> UndoStatus {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        cx.run_until_parked();
        let now = log.borrow().event(id).expect("event").undo_status();
        if now != UndoStatus::Running || std::time::Instant::now() > deadline {
            return now;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

#[gpui::test]
fn watch_only_blocks_undo_and_keeps_the_snapshot(cx: &mut TestAppContext) {
    let (w, _store) = open(cx);
    let (_, pane, ..) = ssh_tab(w, cx);
    let log = log_of(w, pane, cx);
    let dir = tempfile::tempdir().expect("dir");
    let (id, from, to) = record_rename(&log, dir.path(), "a@h:22");
    w.update(cx, |r, window, cx| r.toggle_observe_pane(pane, window, cx))
        .expect("watch only");
    cx.run_until_parked();
    let toasts = undo(w, pane, id, cx);
    assert!(
        toasts
            .iter()
            .any(|t| t == crate::watch_only::TRANSFER_BLOCKED),
        "{toasts:?}"
    );
    assert_eq!(
        log.borrow().event(id).map(|e| e.undo_status()),
        Some(UndoStatus::Ready)
    );
    assert!(to.exists() && !from.exists());
}

#[cfg(unix)]
#[gpui::test]
fn undo_goes_only_to_the_connection_the_change_was_made_on(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let Some(server) = sftp() else {
        return;
    };
    let (w, _store) = open(cx);
    let (pane, _files) = files_tab(w, &server, "a@h:22", cx);
    let log = log_of(w, pane, cx);
    let dir = tempfile::tempdir().expect("dir");
    let (id, from, to) = record_rename(&log, dir.path(), "other@h:22");
    let toasts = undo(w, pane, id, cx);
    assert!(
        toasts
            .iter()
            .any(|t| t.contains("same server and connection")),
        "{toasts:?}"
    );
    assert!(to.exists() && !from.exists());

    let (id, ..) = record_rename(&log, dir.path(), "a@h:22");
    undo(w, pane, id, cx);
    assert_eq!(settle(&log, id, cx), UndoStatus::Done);
    assert!(from.exists() && !to.exists());
}

#[cfg(unix)]
#[gpui::test]
fn a_locked_production_host_asks_first_and_checks_the_lock_again(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let Some(server) = sftp() else {
        return;
    };
    let (w, _store) = open(cx);
    let (pane, files) = files_tab(w, &server, "a@h:22", cx);
    let log = log_of(w, pane, cx);
    let dir = tempfile::tempdir().expect("dir");
    let (id, from, to) = record_rename(&log, dir.path(), "a@h:22");
    let lock = || {
        Some(ProdLockInfo {
            reason: ProdLockReason::OwnTab {
                label: "PROD".into(),
            },
        })
    };
    files.update(cx, |f, cx| f.set_prod_lock(lock(), cx));
    let asked = files
        .read_with(cx, |f, _| f.flight_lock_period())
        .expect("locked");
    undo(w, pane, id, cx);
    // The question is open and nothing has run.
    assert!(
        w.update(cx, |r, _, _| !r.modals.is_empty())
            .expect("window"),
        "no question"
    );
    assert_eq!(settle(&log, id, cx), UndoStatus::Ready);
    assert!(to.exists() && !from.exists());

    // The lock went off and on while the question was open: that answer no longer counts.
    files.update(cx, |f, cx| {
        f.set_prod_lock(None, cx);
        f.set_prod_lock(lock(), cx);
    });
    w.update(cx, |r, _, cx| r.run_flight_undo(pane, id, Some(asked), cx))
        .expect("confirm");
    assert_eq!(settle(&log, id, cx), UndoStatus::Ready);
    assert!(to.exists() && !from.exists());

    let now = files
        .read_with(cx, |f, _| f.flight_lock_period())
        .expect("locked");
    w.update(cx, |r, _, cx| r.run_flight_undo(pane, id, Some(now), cx))
        .expect("confirm");
    assert_eq!(settle(&log, id, cx), UndoStatus::Done);
    assert!(from.exists() && !to.exists());
}

#[gpui::test]
fn the_panel_draws_filters_ticks_and_clears_the_active_panes_log(cx: &mut TestAppContext) {
    let (w, _store) = open(cx);
    let (_, pane, _view, _tx) = ssh_tab(w, cx);
    let log = log_of(w, pane, cx);
    log.borrow_mut().clear();
    for mark in [
        FlightMark::Started {
            seq: 1,
            command: Some("make".into()),
            hidden: false,
        },
        FlightMark::Finished {
            seq: 1,
            exit: Some(0),
            duration_ms: Some(3),
            output: Some("done".into()),
            truncated: false,
            hidden: false,
        },
    ] {
        log.borrow_mut().apply_mark(1, mark, 1);
    }
    let command = log.borrow().events().next_back().map_or(0, |e| e.id);
    let dir = tempfile::tempdir().expect("dir");
    let (rename, ..) = record_rename(&log, dir.path(), "a@h:22");
    let panel = w
        .update(cx, |r, window, cx| {
            r.run_action_for_test(Action::ToggleFlightRecorder, window, cx);
            r.flight_panel.clone()
        })
        .expect("open");
    cx.run_until_parked();
    panel.update(cx, |p, cx| {
        p.selected = Some(rename);
        p.checked.extend([command, rename]);
        p.add_note("checked", cx);
    });
    cx.run_until_parked();
    panel.read_with(cx, |p, _| {
        // Only the command can be saved, ticked or not.
        assert_eq!(p.ticked(), vec![command]);
        assert_eq!(p.shown_ids().len(), 3);
    });
    panel.update(cx, |p, cx| {
        p.filter.failed_only = true;
        assert!(p.shown_ids().is_empty());
        p.filter.failed_only = false;
        p.clear_timeline(cx);
    });
    cx.run_until_parked();
    assert!(log.borrow().is_empty());
    assert_eq!(log.borrow().undo_bytes(), 0);
}

#[gpui::test]
fn an_mcp_action_goes_to_the_pane_it_ran_on(cx: &mut TestAppContext) {
    let (w, _store) = open(cx);
    let (_, first, ..) = ssh_tab(w, cx);
    let (_, second, ..) = ssh_tab(w, cx);
    let (a, b) = (log_of(w, first, cx), log_of(w, second, cx));
    cx.update(|app| super::record_mcp_action(Some(first.raw()), "ssh_exec: uptime".into(), app));
    cx.run_until_parked();
    assert_eq!(
        summaries(&a).last().map(String::as_str),
        Some("MCP action: ssh_exec: uptime")
    );
    assert!(
        !summaries(&b).iter().any(|s| s.contains("MCP action")),
        "{:?}",
        summaries(&b)
    );
}

#[gpui::test]
fn added_and_removed_port_forwards_are_recorded(cx: &mut TestAppContext) {
    use crate::forwards_ui::ForwardBackend;
    use futures::future::BoxFuture;
    use nekoterm_core::ssh::{ForwardId, ForwardInfo, ForwardSpec, ForwardState};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Forwards {
        list: Mutex<Vec<ForwardInfo>>,
        up: AtomicBool,
    }
    impl ForwardBackend for Forwards {
        fn label(&self) -> String {
            "h".into()
        }
        fn forwards(&self) -> Vec<ForwardInfo> {
            self.list.lock().expect("list").clone()
        }
        fn is_connected(&self) -> bool {
            self.up.load(Ordering::SeqCst)
        }
        fn add_forward(&self, _spec: ForwardSpec) -> BoxFuture<'static, Result<ForwardId, String>> {
            Box::pin(async { Err("no".into()) })
        }
        fn remove_forward(&self, _id: ForwardId) -> BoxFuture<'static, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
    }

    let (w, _store) = open(cx);
    let (_, pane, view, _tx) = ssh_tab(w, cx);
    let log = log_of(w, pane, cx);
    log.borrow_mut().clear();
    let backend = Arc::new(Forwards {
        list: Mutex::new(Vec::new()),
        up: AtomicBool::new(true),
    });
    let record = w
        .update(cx, |r, _, cx| {
            r.flight_forward_recorder(&view, backend.clone(), cx)
        })
        .expect("recorder");
    backend.list.lock().expect("list").push(ForwardInfo {
        id: 1,
        spec: ForwardSpec::Dynamic {
            bind_host: None,
            bind_port: 1080,
        },
        bound_port: 1080,
        state: ForwardState::Active,
        active_connections: 0,
        total_connections: 0,
        bytes_up: 0,
        bytes_down: 0,
        last_error: None,
    });
    cx.update(|app| record(app));
    cx.update(|app| record(app));
    cx.run_until_parked();
    assert_eq!(log.borrow().len(), 1);
    assert!(summaries(&log)[0].starts_with("Port forward added"));
    // The connection dropping is not the user removing it.
    backend.up.store(false, Ordering::SeqCst);
    backend.list.lock().expect("list").clear();
    cx.update(|app| record(app));
    cx.run_until_parked();
    assert_eq!(log.borrow().len(), 1);
    backend.up.store(true, Ordering::SeqCst);
    cx.update(|app| record(app));
    cx.run_until_parked();
    assert!(summaries(&log)[1].starts_with("Port forward removed"));
}

#[gpui::test]
fn text_an_mcp_client_types_at_a_password_prompt_is_not_kept(cx: &mut TestAppContext) {
    struct Hidden;
    impl Session for Hidden {
        fn write(&self, _data: &[u8]) {}
        fn resize(&self, _cols: u16, _rows: u16) {}
        fn close(&self) {}
        fn kind(&self) -> Option<nekoterm_core::stream::SessionKind> {
            Some(nekoterm_core::stream::SessionKind::Pty)
        }
        fn input_hidden(&self) -> Option<bool> {
            Some(true)
        }
    }
    let (w, _store) = open(cx);
    let (_tx, rx) = channel();
    let connected = crate::session::Connected {
        session: Arc::new(Hidden),
        events: Box::new(MockEvents(rx)),
    };
    let pane = w
        .update(cx, |r, window, cx| {
            let (tab, _) = r.add_ssh_tab_for_test(connected, "h".into(), window, cx);
            r.tab_pane_ids_for_test(tab)[0]
        })
        .expect("tab");
    cx.run_until_parked();
    let log = log_of(w, pane, cx);
    let sent = w
        .update(cx, |r, _, cx| {
            r.mcp_send_to_pane(pane.raw(), "opensesame", true, None, cx)
        })
        .expect("window");
    // Refused outright, and nothing about it is kept.
    assert!(matches!(sent, Some(Err(_))), "{sent:?}");
    let all = summaries(&log).join("\n");
    assert!(!all.contains("opensesame"), "{all}");
}

#[gpui::test]
fn closing_a_whole_private_tab_frees_its_log(cx: &mut TestAppContext) {
    let (w, _store) = open(cx);
    ssh_tab(w, cx);
    let (tab, pane, view, _tx) = ssh_tab(w, cx);
    drop(view);
    let weak = Rc::downgrade(&log_of(w, pane, cx));
    w.update(cx, |r, window, cx| {
        if let Some(ps) = r.ws.pane_mut(pane) {
            ps.private = true;
        }
        let idx = r.ws.tab_index_by_id(tab).expect("tab");
        r.close_tab(idx, window, cx);
    })
    .expect("close");
    cx.run_until_parked();
    assert!(weak.upgrade().is_none());
}
