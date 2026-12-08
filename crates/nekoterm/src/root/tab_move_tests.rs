//! Wiring tests of the tab move policy (`tab_move`): two real windows and the hub's
//! `transfer_tab_to_window`, so each test fails if the window side stops calling the policy (the
//! refusal, the Files state that travels, the move that never asks).

use super::*;
use crate::files::FilesView;
use crate::files::board::{Direction, Row, RowState};
use crate::session::{EventSource, Session, SessionEvent};
use crate::tmux_ui::TmuxAdapterMsg;
use crate::transfer_strip::StripRoute;
use crate::window_hub::{
    init_for_test, open_new_window, tear_off_tab_to_new_window, transfer_tab_to_window,
};
use gpui::{TestAppContext, WindowHandle};
use nekoterm_core::ssh::sftp::{RemotePath, TransferId, TransferQueue};
use std::sync::mpsc::{Receiver, Sender, channel};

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

/// Two windows over one in-memory store; the senders keep the mock sessions open.
struct Rig {
    w1: WindowHandle<Root>,
    w2: WindowHandle<Root>,
    _store: Store,
    senders: Vec<Sender<SessionEvent>>,
}

fn rig(cx: &mut TestAppContext) -> Rig {
    let store = Store::open_in_memory().expect("in-memory store");
    cx.update(|app| init_for_test(store.clone(), app));
    let w1 = cx
        .update(|app| open_new_window(Vec::new(), app))
        .expect("window 1");
    cx.run_until_parked();
    let w2 = cx
        .update(|app| open_new_window(Vec::new(), app))
        .expect("window 2");
    cx.run_until_parked();
    Rig {
        w1,
        w2,
        _store: store,
        senders: Vec::new(),
    }
}

/// An SSH terminal tab (tester@127.0.0.1) in window 1 or 2: its tab id, pane id and host.
fn ssh_tab(
    rig: &mut Rig,
    which: u8,
    cx: &mut TestAppContext,
) -> (u64, PaneId, files_toggle::HostKey) {
    let w = if which == 1 { rig.w1 } else { rig.w2 };
    let (tx, rx) = channel();
    rig.senders.push(tx);
    let connected = crate::session::Connected {
        session: Arc::new(MockSession),
        events: Box::new(MockEvents(rx)),
    };
    let out = w
        .update(cx, |r, window, cx| {
            let (tab, view) = r.add_ssh_tab_for_test(connected, "ssh".into(), window, cx);
            let pane = r.tab_pane_ids_for_test(tab)[0];
            (tab, pane, view.read(cx).host_key())
        })
        .expect("ssh tab");
    cx.run_until_parked();
    out
}

fn dock_state(view: Pane, sub: Subscription) -> PaneState {
    PaneState {
        view,
        title: "dock".into(),
        osc: String::new(),
        bookmark_id: None,
        fingerprint: None,
        layers: Layers::default(),
        log: LogMeta::default(),
        private: false,
        quick_text: None,
        open_label: "dock".into(),
        activity: Default::default(),
        history_target: None,
        broadcast_opt_out: false,
        _sub: Some(sub),
    }
}

/// A docked Server view of `host` in `w` showing `cwd`, the place of `owner` when given.
fn push_dock(
    w: WindowHandle<Root>,
    host: &files_toggle::HostKey,
    cwd: &str,
    owner: Option<PaneId>,
    cx: &mut TestAppContext,
) -> Entity<FilesView> {
    let host = host.clone();
    let cwd = cwd.to_string();
    let files = w
        .update(cx, move |r, window, cx| {
            let queue = TransferQueue::new(Default::default()).expect("queue");
            let files = cx.new(|cx| FilesView::new("127.0.0.1".into(), queue, false, None, cx));
            files.update(cx, |f, _| f.set_cwd_for_test(&cwd));
            let mut opts = nekoterm_core::ssh::ConnectOptions::new("127.0.0.1", 22, "tester");
            opts.target.host = "127.0.0.1".into();
            let start = SshStart {
                opts,
                label: "dock".into(),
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
                degraded_secrets: false,
                force_new_connection: false,
                reuse_lease: None,
            };
            let ssh = cx.new(|cx| SshView::new_files_for_test(start, files.clone(), cx));
            let id = PaneId::alloc();
            let pane = Pane::Ssh(ssh);
            let sub = r.subscribe_pane(id, &pane, None, window, cx);
            r.docks.push(left::Dock {
                id,
                owner: owner.map(|p| (p, files.entity_id())),
                host,
                state: dock_state(pane, sub),
            });
            files
        })
        .expect("dock");
    cx.run_until_parked();
    files
}

fn path(p: &str) -> RemotePath {
    RemotePath::new(p.as_bytes().to_vec())
}

fn place_in(
    w: WindowHandle<Root>,
    pane: PaneId,
    host: &files_toggle::HostKey,
    cx: &mut TestAppContext,
) -> Option<RemotePath> {
    cx.read(|app| {
        w.entity(app)
            .expect("root")
            .read(app)
            .places
            .get(pane, host)
            .map(|p| p.path.clone())
    })
}

fn toasts(w: WindowHandle<Root>, cx: &mut TestAppContext) -> Vec<String> {
    cx.read(|app| {
        w.entity(app)
            .expect("root")
            .read(app)
            .toast_texts_for_test(app)
    })
}

fn clear_toasts(w: WindowHandle<Root>, cx: &mut TestAppContext) {
    w.update(cx, |r, _, cx| {
        let host = r.toasts.clone();
        host.update(cx, |t, cx| {
            let ids: Vec<u64> = t.items().iter().map(|t| t.id).collect();
            for id in ids {
                t.dismiss(id, cx);
            }
        });
    })
    .expect("clear toasts");
}

fn move_tab(rig: &Rig, tab: u64, cx: &mut TestAppContext) -> bool {
    let (from, to) = (rig.w1.window_id(), rig.w2.window_id());
    let ok = cx.update(|app| transfer_tab_to_window(from, tab, to, None, None, app));
    cx.run_until_parked();
    ok
}

/// Attach tmux on `gateway` (one tmux window, so one tmux tab).
fn attach_tmux(w: WindowHandle<Root>, gateway: PaneId, cx: &mut TestAppContext) {
    let wire = "\x1bP1000p%layout-change @1 b25d,80x24,0,0,0 b25d,80x24,0,0,0 *\n";
    w.update(cx, |r, window, cx| {
        r.on_tmux_adapter_msg(
            gateway,
            TmuxAdapterMsg::WireBytes(bytes::Bytes::from_static(wire.as_bytes())),
            window,
            cx,
        );
    })
    .expect("attach");
    cx.run_until_parked();
}

// ---------------------------------------------------------------- Files state (H3)

/// Stay: the browser stays with another pane of the host; the moved owner's folder (only in the
/// browser, never in `places`) goes with it.
#[gpui::test]
fn stay_the_moved_owner_keeps_its_server_folder(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    let (t1, p1, host) = ssh_tab(&mut rig, 1, cx);
    let (_t2, _p2, host2) = ssh_tab(&mut rig, 1, cx);
    assert_eq!(host, host2);
    push_dock(rig.w1, &host, "/var/log", Some(p1), cx);

    assert!(move_tab(&rig, t1, cx));

    assert_eq!(place_in(rig.w2, p1, &host, cx), Some(path("/var/log")));
    cx.read(|app| {
        let r1 = rig.w1.entity(app).expect("r1").read(app);
        assert_eq!(
            r1.docks.len(),
            1,
            "the browser stays with the host's other pane"
        );
        assert_eq!(r1.docks[0].owner, None, "its owner left the window");
    });
}

/// Retire: the receiving window keeps its own browser of the host; the moved owner's folder of the
/// browser that came along is kept for it there.
#[gpui::test]
fn retire_the_moved_owner_keeps_its_server_folder(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    let (t1, p1, host) = ssh_tab(&mut rig, 1, cx);
    push_dock(rig.w1, &host, "/var/log", Some(p1), cx);
    let (_t3, _p3, _) = ssh_tab(&mut rig, 2, cx);
    let theirs = push_dock(rig.w2, &host, "/home", None, cx);

    assert!(move_tab(&rig, t1, cx));

    assert_eq!(place_in(rig.w2, p1, &host, cx), Some(path("/var/log")));
    cx.read(|app| {
        let r2 = rig.w2.entity(app).expect("r2").read(app);
        assert_eq!(r2.docks.len(), 1, "the arriving browser gave way");
        assert_eq!(
            r2.files_of_id(r2.docks[0].id, app).map(|f| f.entity_id()),
            Some(theirs.entity_id())
        );
        assert!(rig.w1.entity(app).expect("r1").read(app).docks.is_empty());
    });
}

/// Travel: the host's last pane moved, so its browser goes along, showing the owner's folder.
#[gpui::test]
fn travel_the_browser_arrives_with_the_owners_folder(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    let (t1, p1, host) = ssh_tab(&mut rig, 1, cx);
    let files = push_dock(rig.w1, &host, "/var/log", Some(p1), cx);

    assert!(move_tab(&rig, t1, cx));

    cx.read(|app| {
        let r1 = rig.w1.entity(app).expect("r1").read(app);
        assert!(r1.docks.is_empty());
        let r2 = rig.w2.entity(app).expect("r2").read(app);
        assert_eq!(r2.docks.len(), 1);
        assert_eq!(r2.docks[0].owner, Some((p1, files.entity_id())));
        assert_eq!(files.read(app).cwd_str(), Some("/var/log"));
        assert!(
            r2.docks[0].state._sub.is_some(),
            "subscribed in its new window"
        );
    });
}

/// A move never asks: an unrelated browser with transfers running (no pane of its host left, the
/// user answered Cancel earlier) is not asked about again because some other tab moved.
#[gpui::test]
fn a_move_never_asks_about_an_unrelated_busy_browser(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    let (t1, _p1, _host) = ssh_tab(&mut rig, 1, cx);
    let other = files_toggle::HostKey::Target {
        user: "other".into(),
        host: "unrelated.example".into(),
        port: 22,
        private: false,
    };
    let files = push_dock(rig.w1, &other, "/srv", None, cx);
    files.update(cx, |f, _| {
        let mut row = Row::new(TransferId(1), 1, "big.iso".into(), Direction::Upload);
        row.state = RowState::Running;
        f.add_row_for_test(row);
    });

    assert!(move_tab(&rig, t1, cx));

    cx.read(|app| {
        let r1 = rig.w1.entity(app).expect("r1").read(app);
        assert!(
            r1.modals.is_empty(),
            "no \"Close these files?\" during a move"
        );
        assert_eq!(r1.docks.len(), 1, "the unrelated browser is left alone");
    });
}

/// A host's queued drop upload, waiting for its browser to open, cannot follow its terminal: it is
/// dropped with a message that says why (not "the SSH pane closed").
#[gpui::test]
fn a_queued_upload_of_a_moved_terminal_says_it_moved(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    let (t1, p1, host) = ssh_tab(&mut rig, 1, cx);
    let h = host.clone();
    rig.w1
        .update(cx, move |r, _, _| {
            r.dock_opening.insert(h.clone(), Instant::now());
            r.pending_drop_uploads.insert(
                h,
                vec![left::PendingDropUpload {
                    expected_dest: nekoterm_store::Destination::new("127.0.0.1", 22, "tester"),
                    target_dir: None,
                    paths: vec!["/tmp/a.txt".into()],
                    route: StripRoute::Server(Some(p1)),
                }],
            );
        })
        .expect("queue");

    assert!(move_tab(&rig, t1, cx));

    let said = toasts(rig.w1, cx);
    assert!(
        said.iter().any(|t| t.contains("moved to another window")),
        "{said:?}"
    );
    assert!(
        !said.iter().any(|t| t.contains("SSH pane closed")),
        "{said:?}"
    );
    cx.read(|app| {
        let r1 = rig.w1.entity(app).expect("r1").read(app);
        assert!(!r1.pending_drop_uploads.contains_key(&host));
        assert!(!r1.dock_opening.contains_key(&host));
    });
}

/// An arriving browser with a question open (a password or host-key prompt) is not closed in
/// favour of the receiving window's own: the move is refused, saying why.
#[gpui::test]
fn an_arriving_browser_with_a_prompt_refuses_the_move(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    let (t1, p1, host) = ssh_tab(&mut rig, 1, cx);
    let h = host.clone();
    rig.w1
        .update(cx, move |r, window, cx| {
            let ssh = cx.new(|cx| SshView::new_with_prompt_for_test("127.0.0.1", window, cx));
            let id = PaneId::alloc();
            let pane = Pane::Ssh(ssh);
            assert!(pane.has_prompt(cx));
            let sub = r.subscribe_pane(id, &pane, None, window, cx);
            r.docks.push(left::Dock {
                id,
                owner: None,
                host: h,
                state: dock_state(pane, sub),
            });
        })
        .expect("prompting dock");
    let (_t3, _p3, _) = ssh_tab(&mut rig, 2, cx);
    push_dock(rig.w2, &host, "/home", None, cx);

    assert!(!move_tab(&rig, t1, cx), "refused");

    cx.read(|app| {
        let r1 = rig.w1.entity(app).expect("r1").read(app);
        assert!(r1.tab_ids_for_test().contains(&t1));
        assert_eq!(r1.docks.len(), 1, "its browser and prompt stay");
        assert!(r1.ws.pane(p1).is_some());
    });
    let said = toasts(rig.w1, cx);
    assert_eq!(said.len(), 1, "{said:?}");
}

/// A failed row dismissed from the strip stays dismissed when its browser goes along to another
/// window (each window has its own strip state).
#[gpui::test]
fn a_dismissed_strip_row_stays_dismissed_after_its_browser_moves(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    let (t1, p1, host) = ssh_tab(&mut rig, 1, cx);
    let files = push_dock(rig.w1, &host, "/var/log", Some(p1), cx);
    files.update(cx, |f, _| {
        let mut row = Row::new(TransferId(7), 1, "bad.txt".into(), Direction::Upload)
            .with_route(StripRoute::Server(Some(p1)));
        row.state = RowState::Failed;
        f.add_row_for_test(row);
    });
    // The strip data reads its root when it looks: updated outside the root.
    let data_of = |w: WindowHandle<Root>,
                   cx: &mut TestAppContext|
     -> Entity<crate::transfer_strip_view::StripData> {
        cx.read(|app| w.entity(app).expect("root").read(app).strips.data.clone())
    };
    let d1 = data_of(rig.w1, cx);
    let key = d1.update(cx, |d, cx| {
        d.refresh(cx);
        let key = d.state().tracked()[0].id.clone();
        d.dismiss(&key, cx);
        assert!(d.state().has_left(&key));
        key
    });
    cx.run_until_parked();

    assert!(move_tab(&rig, t1, cx));

    let d2 = data_of(rig.w2, cx);
    d2.update(cx, |d, cx| {
        d.refresh(cx);
        assert!(
            !d.state().tracked().iter().any(|t| t.id == key),
            "the dismissed row came back in the new window"
        );
    });
}

// ---------------------------------------------------------------- tmux (K6)

/// A tab hosting an attached tmux gateway does not move: refused with one toast, the tab and its
/// tmux tab stay in the source window (drag to a window and tear-off alike).
#[gpui::test]
fn a_tmux_gateway_tab_move_is_refused_with_one_toast(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    let (t1, p1, _) = ssh_tab(&mut rig, 1, cx);
    attach_tmux(rig.w1, p1, cx);
    let before = cx.read(|app| {
        let r1 = rig.w1.entity(app).expect("r1").read(app);
        assert_eq!(r1.tmux_virtual_tabs.len(), 1, "one tmux tab");
        r1.tab_ids_for_test()
    });
    let toasts_before = toasts(rig.w1, cx).len();

    assert!(!move_tab(&rig, t1, cx), "drag to another window refused");
    let said = toasts(rig.w1, cx);
    assert_eq!(said.len(), toasts_before + 1, "{said:?}");
    assert_eq!(said.last().map(String::as_str), Some("Detach tmux first"));

    // Same text again is merged by the toast queue: clear it to count the tear-off's own.
    clear_toasts(rig.w1, cx);
    let w1 = rig.w1.window_id();
    assert!(!cx.update(|app| tear_off_tab_to_new_window(w1, t1, app)));
    cx.run_until_parked();
    assert_eq!(toasts(rig.w1, cx), vec!["Detach tmux first".to_string()]);

    cx.read(|app| {
        let r1 = rig.w1.entity(app).expect("r1").read(app);
        assert_eq!(r1.tab_ids_for_test(), before, "nothing left the window");
        assert_eq!(r1.tmux_virtual_tabs.len(), 1, "its tmux tab is still there");
        assert!(r1.tmux_gateways.contains_key(&p1));
        let r2 = rig.w2.entity(app).expect("r2").read(app);
        assert!(!r2.tab_ids_for_test().contains(&t1));
    });
}

/// The cross-window drop overlay asks the same refusal as the drop: a gateway tab is not offered.
#[gpui::test]
fn the_drop_overlay_does_not_offer_a_gateway_tab(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    let (t1, p1, _) = ssh_tab(&mut rig, 1, cx);
    attach_tmux(rig.w1, p1, cx);
    cx.read(|app| {
        let r1 = rig.w1.entity(app).expect("r1").read(app);
        assert!(r1.tab_move_refusal(t1).is_some());
        assert!(r1.tab_layout_and_headers_if_movable(t1, app).is_none());
    });
}

/// An unanswered tmux offer (Asking) is refused with words that match its banner.
#[gpui::test]
fn an_unanswered_tmux_offer_names_the_question(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    let (t1, p1, _) = ssh_tab(&mut rig, 1, cx);
    rig.w1
        .update(cx, |r, window, cx| {
            r.on_tmux_adapter_msg(p1, TmuxAdapterMsg::Offer, window, cx)
        })
        .expect("offer");
    cx.run_until_parked();

    assert!(!move_tab(&rig, t1, cx));
    let said = toasts(rig.w1, cx);
    assert!(
        said.last()
            .is_some_and(|t| t.contains("tmux question") && t.contains("Keep raw")),
        "{said:?}"
    );
}

/// The Detach button ends an attached session with one toast that says so.
#[gpui::test]
fn detach_says_so_once(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    let (_t1, p1, _) = ssh_tab(&mut rig, 1, cx);
    attach_tmux(rig.w1, p1, cx);
    let n = toasts(rig.w1, cx).len();
    rig.w1
        .update(cx, |r, window, cx| {
            r.detach_tmux_gateway(p1, tmux::TmuxEnd::Detached, window, cx)
        })
        .expect("detach");
    cx.run_until_parked();
    let said = toasts(rig.w1, cx);
    assert_eq!(said.len(), n + 1, "{said:?}");
    assert!(
        said.last().is_some_and(|t| t.starts_with("tmux detached")),
        "{said:?}"
    );
    cx.read(|app| {
        assert!(
            rig.w1
                .entity(app)
                .expect("r1")
                .read(app)
                .tmux_virtual_tabs
                .is_empty()
        );
    });
}

/// Closing the gateway's tab ends the session with one toast that says why.
#[gpui::test]
fn closing_the_gateway_tab_says_so_once(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    let (t1, p1, _) = ssh_tab(&mut rig, 1, cx);
    attach_tmux(rig.w1, p1, cx);
    let n = toasts(rig.w1, cx).len();
    rig.w1
        .update(cx, |r, window, cx| {
            let idx = r.ws.tab_index_by_id(t1).expect("tab");
            r.close_tab(idx, window, cx);
        })
        .expect("close");
    cx.run_until_parked();
    let said = toasts(rig.w1, cx);
    let tmux: Vec<&String> = said[n..].iter().filter(|t| t.contains("tmux")).collect();
    assert_eq!(tmux.len(), 1, "{said:?}");
    assert!(tmux[0].contains("closed"), "{said:?}");
}

/// A gateway whose connection drops while it is still attaching (no tmux tab shown yet) says that
/// tmux did not attach, not that a session ended.
#[gpui::test]
fn a_connection_lost_while_attaching_says_tmux_did_not_attach(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    let (_t1, p1, _) = ssh_tab(&mut rig, 1, cx);
    rig.w1
        .update(cx, |r, window, cx| {
            r.on_tmux_adapter_msg(p1, TmuxAdapterMsg::Offer, window, cx);
            r.attach_tmux_gateway(p1, window, cx);
        })
        .expect("attaching");
    let n = toasts(rig.w1, cx).len();
    rig.w1
        .update(cx, |r, window, cx| {
            r.on_tmux_gateway_disconnected(
                p1,
                &crate::session::SessionEnd::Lost("gone".into()),
                window,
                cx,
            )
        })
        .expect("lost");
    let said = toasts(rig.w1, cx);
    assert_eq!(said.len(), n + 1, "{said:?}");
    assert!(
        said.last().is_some_and(|t| t.contains("did not attach")),
        "{said:?}"
    );
}
