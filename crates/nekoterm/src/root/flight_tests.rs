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
    ConnectionStamp, FileOp, FileRecord, FlightHandle, FlightMark, ItemStamp, UndoHook, UndoRecord,
    UndoStatus,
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
            (r.bottom_drawer, r.flight_panel.read(cx).pane())
        })
        .expect("window")
    };
    use BottomDrawer::{FleetDiff, Flight};
    assert_eq!(
        step(Action::ToggleFlightRecorder, cx),
        (Some(Flight), Some(pane))
    );
    assert_eq!(step(Action::ToggleFleetDiff, cx).0, Some(FleetDiff));
    assert_eq!(step(Action::ToggleFlightRecorder, cx).0, Some(Flight));
    assert_eq!(step(Action::ToggleFlightRecorder, cx).0, None);

    // The other ways a Fleet Diff is opened, from a flight recorder that holds the keyboard.
    for round in 0..2 {
        step(Action::ToggleFlightRecorder, cx);
        w.update(cx, |r, window, cx| {
            if round == 0 {
                r.open_fleet_diff_for_pane(pane, window, cx);
            } else {
                let round = crate::ui::fleet_diff::FleetRound::finished(
                    "uptime",
                    vec![crate::ui::fleet_diff::FinishedPane {
                        label: "h".into(),
                        host_token: None,
                        env_badge: None,
                        outcome: crate::ui::fleet_diff::PaneOutcome::Pending,
                    }],
                );
                r.show_fleet_round(round, window, cx);
            }
        })
        .expect("open");
        cx.run_until_parked();
        w.update(cx, |r, window, cx| {
            assert_eq!(r.bottom_drawer, Some(FleetDiff), "round {round}");
            assert!(r.any_fleet_diff_has_focus(window, cx), "round {round}");
        })
        .expect("window");
    }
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
            item: stamped(&to),
        },
    });
    (log.borrow_mut().record_file(r, 1), from, to)
}

/// What a rename notes about the item that arrived under its new name.
fn stamped(path: &std::path::Path) -> Arc<std::sync::OnceLock<ItemStamp>> {
    let meta = std::fs::symlink_metadata(path).expect("stat");
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as u32);
    Arc::new(std::sync::OnceLock::from(ItemStamp {
        kind: nekoterm_core::ssh::sftp::FileType::File,
        size: Some(meta.len()),
        mtime,
    }))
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
                external: Default::default(),
                ext_unattended: false,
                force_new_connection: false,
                reuse_lease: None,
                retargets: Default::default(),
                resilient: None,
                plain: false,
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
    let stamp = log.borrow().undo_record(id).expect("record").stamp.clone();
    let asked = w
        .update(cx, |r, _, cx| r.flight_locks(pane, &stamp, cx))
        .expect("locks");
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

    let now = w
        .update(cx, |r, _, cx| r.flight_locks(pane, &stamp, cx))
        .expect("locks");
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
fn an_empty_list_says_why_it_is_empty(cx: &mut TestAppContext) {
    use crate::flight_recorder::KindFilter;
    use crate::flight_recorder_panel::{HIDDEN, NO_MARKS, NOTHING};
    let (w, _store) = open(cx);
    let (_, pane, _view, _tx) = ssh_tab(w, cx);
    let log = log_of(w, pane, cx);
    log.borrow_mut().clear();
    let panel = w
        .update(cx, |r, window, cx| {
            r.run_action_for_test(Action::ToggleFlightRecorder, window, cx);
            r.flight_panel.clone()
        })
        .expect("open");
    cx.run_until_parked();
    let text = |cx: &mut TestAppContext| panel.read_with(cx, |p, _| p.empty_text());
    // No entries and no marks: the shell integration is what is missing.
    assert_eq!(text(cx), NO_MARKS);
    // Entries, none of them shown.
    log.borrow_mut().record_note("a note", 1);
    panel.update(cx, |p, _| p.filter.failed_only = true);
    assert_eq!(text(cx), HIDDEN);
    // Commands can never show without the marks.
    panel.update(cx, |p, _| {
        p.filter.failed_only = false;
        p.filter.kind = KindFilter::Commands;
    });
    assert_eq!(text(cx), NO_MARKS);
    // With marks and nothing recorded there is nothing more to say.
    log.borrow_mut().apply_mark(
        1,
        FlightMark::Started {
            seq: 1,
            command: None,
            hidden: true,
        },
        2,
    );
    log.borrow_mut().clear();
    panel.update(cx, |p, _| p.filter.kind = KindFilter::All);
    assert_eq!(text(cx), NOTHING);
}

#[gpui::test]
fn an_mcp_action_goes_to_the_pane_it_ran_on(cx: &mut TestAppContext) {
    let (w, _store) = open(cx);
    let (_, first, ..) = ssh_tab(w, cx);
    let (_, second, ..) = ssh_tab(w, cx);
    let (a, b) = (log_of(w, first, cx), log_of(w, second, cx));
    let done =
        cx.update(|app| super::track_mcp_action(Some(first.raw()), "ssh_exec: uptime".into(), app));
    cx.run_until_parked();
    assert!(
        !summaries(&a).iter().any(|s| s.contains("MCP action")),
        "recorded before it ended"
    );
    done.send(Ok(())).expect("send");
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
    // An error, and an action dropped before it ended, are failures.
    let failed =
        cx.update(|app| super::track_mcp_action(Some(first.raw()), "sftp_delete: /a".into(), app));
    failed.send(Err("Refused.".into())).expect("send");
    drop(cx.update(|app| super::track_mcp_action(Some(first.raw()), "ssh_exec: x".into(), app)));
    cx.run_until_parked();
    let log = a.borrow();
    let last: Vec<(String, bool)> = log
        .events()
        .rev()
        .take(2)
        .map(|e| (e.summary(), e.failed()))
        .collect();
    assert!(
        last.iter()
            .all(|(s, failed)| *failed && s.starts_with("MCP action failed")),
        "{last:?}"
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

/// Two browsers on one connection: a lock on either asks, whichever would run the undo.
#[cfg(unix)]
#[gpui::test]
fn a_lock_on_any_browser_of_the_connection_asks(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let Some(server) = sftp() else {
        return;
    };
    let (w, _store) = open(cx);
    let (pane, _files) = files_tab(w, &server, "a@h:22", cx);
    let (_, other) = files_tab(w, &server, "a@h:22", cx);
    let log = log_of(w, pane, cx);
    let dir = tempfile::tempdir().expect("dir");
    let (id, from, to) = record_rename(&log, dir.path(), "a@h:22");
    other.update(cx, |f, cx| {
        f.set_prod_lock(
            Some(ProdLockInfo {
                reason: ProdLockReason::OwnTab {
                    label: "PROD".into(),
                },
            }),
            cx,
        )
    });
    undo(w, pane, id, cx);
    assert!(
        w.update(cx, |r, _, _| !r.modals.is_empty())
            .expect("window"),
        "no question"
    );
    assert_eq!(settle(&log, id, cx), UndoStatus::Ready);
    assert!(to.exists() && !from.exists());
}

#[gpui::test]
fn a_running_undo_is_stopped_by_watch_only_a_lock_and_a_closed_browser(cx: &mut TestAppContext) {
    use crate::files::flight_undo::RunningUndos;
    use std::sync::atomic::{AtomicBool, Ordering};
    let (w, _store) = open(cx);
    let (_, pane, ..) = ssh_tab(w, cx);
    let running = |connection: &str, cx: &mut TestAppContext| {
        let stop = Arc::new(AtomicBool::new(false));
        cx.update(|app| RunningUndos::add(connection.into(), pane, false, &stop, app));
        stop
    };
    let stopped = |s: &Arc<AtomicBool>| s.load(Ordering::Acquire);

    // Watch only, turned on anywhere.
    let stop = running("a@h:22", cx);
    w.update(cx, |r, window, cx| r.toggle_observe_pane(pane, window, cx))
        .expect("watch only");
    cx.run_until_parked();
    assert!(stopped(&stop));

    // A Prod-Lock turning on in a browser of the same connection, and no other.
    let (same, elsewhere) = (running("a@h:22", cx), running("b@h:22", cx));
    let queue = TransferQueue::new(Default::default()).expect("queue");
    let files = cx.new(|cx| FilesView::new("h".into(), queue, false, None, cx));
    files.update(cx, |f, cx| {
        f.set_origin_connection("a@h:22".into());
        f.set_prod_lock(
            Some(ProdLockInfo {
                reason: ProdLockReason::OwnTab {
                    label: "PROD".into(),
                },
            }),
            cx,
        );
    });
    assert!(stopped(&same) && !stopped(&elsewhere));

    // The pane of the log becoming Production.
    let stop = running("c@h:22", cx);
    cx.update(|app| RunningUndos::stop_pane_turned_prod(pane, app));
    assert!(stopped(&stop));
}

#[cfg(unix)]
#[gpui::test]
fn an_undo_follows_its_tab_and_outlives_a_cleared_log(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let Some(server) = sftp() else {
        return;
    };
    let (w1, _store) = open(cx);
    let w2 = cx
        .update(|app| open_new_window(Vec::new(), app))
        .expect("window 2");
    cx.run_until_parked();
    let (pane, _files) = files_tab(w1, &server, "a@h:22", cx);
    let log = log_of(w1, pane, cx);
    let dir = tempfile::tempdir().expect("dir");
    let (id, from, _to) = record_rename(&log, dir.path(), "a@h:22");
    let tab = w1
        .update(cx, |r, _, _| r.ws.tabs[r.ws.tabs.len() - 1].id)
        .expect("tab");
    w1.update(cx, |r, window, cx| r.flight_undo(pane, id, window, cx))
        .expect("undo");
    // Both before the answer is looked at.
    log.borrow_mut().clear();
    assert!(cx.update(|app| transfer_tab_to_window(
        w1.window_id(),
        tab,
        w2.window_id(),
        None,
        None,
        app,
    )));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while summaries(&log).is_empty() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(5));
        cx.run_until_parked();
    }
    assert!(from.exists());
    assert_eq!(summaries(&log), ["Undo Rename old"]);
    let toasts = w2
        .update(cx, |r, _, _| r.toast_texts_for_test())
        .expect("window 2");
    assert!(toasts.iter().any(|t| t == "Undone."), "{toasts:?}");
}

/// A docked browser's operation goes to the terminal it was started in, not the one the dock
/// shows when it ends; with that one closed, never to a Private one.
#[gpui::test]
fn a_docked_operation_is_recorded_where_it_started(cx: &mut TestAppContext) {
    let (w, _store) = open(cx);
    let (_, first, view, _a) = ssh_tab(w, cx);
    let (_, second, ..) = ssh_tab(w, cx);
    let (private_tab, private, ..) = ssh_tab(w, cx);
    let (a, b, p) = (
        log_of(w, first, cx),
        log_of(w, second, cx),
        log_of(w, private, cx),
    );
    let host = view.read_with(cx, |v, _| v.host_key());
    let (dock, files) = w
        .update(cx, |r, window, cx| {
            let queue = TransferQueue::new(Default::default()).expect("queue");
            let files = cx.new(|cx| FilesView::new("h".into(), queue, false, None, cx));
            let id = PaneId::alloc();
            let pane = Pane::Notice(cx.new(|cx| {
                crate::notice_view::NoticeView::new(crate::notice_view::NoticeKind::Welcome, cx)
            }));
            let sub = r.subscribe_pane(id, &pane, None, window, cx);
            r.docks.push(left::Dock {
                id,
                owner: None,
                host,
                state: super::super::tab_move_tests::dock_state(pane, sub),
            });
            // The view learns which terminal its dock shows.
            r.set_dock_owner(r.docks.len() - 1, Some((first, files.entity_id())), cx);
            (id, files)
        })
        .expect("dock");
    let _ = files;
    let record = |owner| {
        let mut r = FileRecord::new(FileOp::Delete, "/x");
        r.owner = Some(owner);
        r
    };
    for log in [&a, &b, &p] {
        log.borrow_mut().clear();
    }
    w.update(cx, |r, _, cx| r.on_flight_file(dock, record(second), cx))
        .expect("record");
    assert_eq!(summaries(&b), ["Delete /x"]);
    assert!(summaries(&a).is_empty());

    // The starting terminal is gone, and the only other one of the host is Private.
    let gone = PaneId::alloc();
    w.update(cx, |r, window, cx| {
        for pane in [first, second] {
            let tab =
                r.ws.tabs
                    .iter()
                    .find(|t| r.tab_pane_ids_for_test(t.id).contains(&pane));
            let idx = tab.and_then(|t| r.ws.tab_index_by_id(t.id)).expect("tab");
            r.close_tab(idx, window, cx);
        }
        if let Some(ps) = r.ws.pane_mut(private) {
            ps.private = true;
        }
        assert!(r.ws.tab_index_by_id(private_tab).is_some());
        r.on_flight_file(dock, record(gone), cx);
    })
    .expect("record");
    assert!(summaries(&p).is_empty(), "{:?}", summaries(&p));
}

/// The log's own pane is Production, the browser that would run the undo is not.
#[cfg(unix)]
#[gpui::test]
fn a_production_pane_asks_even_when_its_browser_is_not_locked(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let Some(server) = sftp() else {
        return;
    };
    let (w, _store) = open(cx);
    let (_, pane, ..) = ssh_tab(w, cx);
    let (_, files) = files_tab(w, &server, "a@h:22", cx);
    let log = log_of(w, pane, cx);
    let dir = tempfile::tempdir().expect("dir");
    let (id, from, to) = record_rename(&log, dir.path(), "a@h:22");
    w.update(cx, |r, _, _| {
        if let Some(ps) = r.ws.pane_mut(pane) {
            ps.layers.env_label = Some(nekoterm_store::env_label::PRODUCTION.into());
        }
    })
    .expect("prod");
    assert!(files.read_with(cx, |f, _| f.flight_lock_period()).is_none());
    undo(w, pane, id, cx);
    assert!(
        w.update(cx, |r, _, _| !r.modals.is_empty())
            .expect("window"),
        "no question"
    );
    assert_eq!(settle(&log, id, cx), UndoStatus::Ready);
    assert!(to.exists() && !from.exists());
}

#[gpui::test]
fn the_export_of_a_private_tab_leaves_out_the_address_it_connected_to(cx: &mut TestAppContext) {
    let (w, _store) = open(cx);
    let (_, pane, ..) = ssh_tab(w, cx);
    let log = log_of(w, pane, cx);
    log.borrow_mut().note_peer("10.9.8.7".into());
    log.borrow_mut().record_note("ping 10.9.8.7", 1);
    let text = w
        .update(cx, |r, _, cx| {
            if let Some(ps) = r.ws.pane_mut(pane) {
                ps.private = true;
            }
            let export = r.flight_export(pane, cx).expect("export");
            export.ctx.redact("ping 10.9.8.7")
        })
        .expect("window");
    assert_eq!(text, "ping [host]");
}

#[gpui::test]
fn saving_a_quick_command_shows_the_exact_text_to_check(cx: &mut TestAppContext) {
    let (w, _store) = open(cx);
    let (_, pane, ..) = ssh_tab(w, cx);
    let log = log_of(w, pane, cx);
    log.borrow_mut().clear();
    for (seq, command) in [(1, "make"), (2, "ls -l /srv")] {
        for mark in [
            FlightMark::Started {
                seq,
                command: Some(command.into()),
                hidden: false,
            },
            FlightMark::Finished {
                seq,
                exit: Some(0),
                duration_ms: Some(1),
                output: None,
                truncated: false,
                hidden: false,
            },
        ] {
            log.borrow_mut().apply_mark(1, mark, 1);
        }
    }
    let ids: Vec<u64> = log.borrow().events().map(|e| e.id).collect();
    let want = log.borrow().runbook(&ids, false).expect("runbook");
    let shown = w
        .update(cx, |r, window, cx| {
            r.ask_flight_quick_command(pane, ids, window, cx);
            let top = r.modals.last().expect("dialog");
            let dialog = top
                .view
                .clone()
                .downcast::<crate::confirm::PromptDialog>()
                .expect("prompt");
            dialog.read(cx).shown_for_test()
        })
        .expect("window");
    assert_eq!(shown, Some((super::QUICK_COMMAND_CHECK, want.clone())));
    assert!(
        want.contains("make") && want.contains("ls -l /srv"),
        "{want}"
    );
}

/// A shell that ends, is started again and ends again: both ends are recorded.
#[cfg(unix)]
#[gpui::test]
fn the_second_end_of_a_restarted_local_shell_is_recorded(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (w, _store) = open(cx);
    let launch = crate::view::LocalLaunch {
        spec: Arc::new(|cols, rows| nekoterm_core::SpawnSpec {
            exec: "/bin/sh".into(),
            args: vec!["-c".into(), "exit 1".into()],
            cwd: None,
            env: Vec::new(),
            cols,
            rows,
        }),
        post_input: None,
        shell_kind: None,
    };
    let pane = w
        .update(cx, |r, window, cx| {
            r.open_local_launch_at(
                "sh".into(),
                "Shell",
                None,
                Layers::default(),
                None,
                None,
                launch,
                LocalOrigin::DefaultShell,
                Placement::NewTab,
                window,
                cx,
            )
        })
        .expect("window")
        .expect("pane");
    let log = log_of(w, pane, cx);
    let ends = |log: &FlightHandle| {
        summaries(log)
            .iter()
            .filter(|s| s.starts_with("Disconnected"))
            .count()
    };
    let wait = |n: usize, cx: &mut TestAppContext| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while ends(&log) < n && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
            cx.run_until_parked();
        }
        assert_eq!(ends(&log), n, "{:?}", summaries(&log));
    };
    wait(1, cx);
    w.update(cx, |r, _, cx| {
        if let Some(Pane::Local(v)) = r.ws.pane(pane).map(|p| p.view.clone()) {
            v.update(cx, |v, cx| v.restart(cx));
        }
    })
    .expect("restart");
    wait(2, cx);
    assert!(summaries(&log).iter().any(|s| s == "Reconnected"));
}

/// A closed terminal is forgotten by the browser too, not only by its dock.
#[cfg(unix)]
#[gpui::test]
fn a_dock_that_moves_on_keeps_its_owner_view_up_to_date(cx: &mut TestAppContext) {
    let (w, _store) = open(cx);
    let (_, pane, view, _tx) = ssh_tab(w, cx);
    let host = view.read_with(cx, |v, _| v.host_key());
    let files = w
        .update(cx, |r, window, cx| {
            let queue = TransferQueue::new(Default::default()).expect("queue");
            let files = cx.new(|cx| FilesView::new("h".into(), queue, false, None, cx));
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
                external: Default::default(),
                ext_unattended: false,
                force_new_connection: false,
                reuse_lease: None,
                retargets: Default::default(),
                resilient: None,
                plain: false,
            };
            let ssh = cx.new(|cx| SshView::new_files_for_test(start, files.clone(), cx));
            let id = PaneId::alloc();
            let dock_pane = Pane::Ssh(ssh);
            let sub = r.subscribe_pane(id, &dock_pane, None, window, cx);
            r.docks.push(left::Dock {
                id,
                owner: None,
                host,
                state: super::super::tab_move_tests::dock_state(dock_pane, sub),
            });
            r.set_dock_owner(r.docks.len() - 1, Some((pane, files.entity_id())), cx);
            files
        })
        .expect("dock");
    assert_eq!(
        files.read_with(cx, |f, _| f.flight_owner_for_test()),
        Some(pane)
    );
    w.update(cx, |r, window, cx| {
        let tab = r.ws.tabs[r.ws.tabs.len() - 1].id;
        let idx = r.ws.tab_index_by_id(tab).expect("tab");
        r.close_tab(idx, window, cx);
    })
    .expect("close");
    cx.run_until_parked();
    assert_eq!(files.read_with(cx, |f, _| f.flight_owner_for_test()), None);
}
