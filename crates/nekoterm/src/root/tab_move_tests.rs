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

pub(super) fn dock_state(view: Pane, sub: Subscription) -> PaneState {
    PaneState {
        view,
        title: "dock".into(),
        osc: String::new(),
        opened_from: OpenedFrom::new(None),
        origin: Default::default(),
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
        flight: Default::default(),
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

/// Every toast pushed in `w` so far (pushes, not the merged queue).
fn toasts(w: WindowHandle<Root>, cx: &mut TestAppContext) -> Vec<String> {
    cx.read(|app| {
        w.entity(app)
            .expect("root")
            .read(app)
            .toast_texts_for_test()
    })
}

fn move_tab(rig: &Rig, tab: u64, cx: &mut TestAppContext) -> bool {
    let (from, to) = (rig.w1.window_id(), rig.w2.window_id());
    let ok = cx.update(|app| transfer_tab_to_window(from, tab, to, None, None, app));
    cx.run_until_parked();
    ok
}

/// Attach tmux on `gateway` (one tmux window, so one tmux tab).
fn attach_tmux(w: WindowHandle<Root>, gateway: PaneId, cx: &mut TestAppContext) {
    feed_tmux(
        w,
        gateway,
        "\x1bP1000p%layout-change @1 b25d,80x24,0,0,0 b25d,80x24,0,0,0 *\n",
        cx,
    );
}

/// Control-mode bytes from `gateway`'s adapter.
fn feed_tmux(w: WindowHandle<Root>, gateway: PaneId, wire: &'static str, cx: &mut TestAppContext) {
    w.update(cx, |r, window, cx| {
        r.on_tmux_adapter_msg(
            gateway,
            TmuxAdapterMsg::WireBytes(bytes::Bytes::from_static(wire.as_bytes())),
            window,
            cx,
        );
    })
    .expect("wire bytes");
    cx.run_until_parked();
}

fn other_host() -> files_toggle::HostKey {
    files_toggle::HostKey::Target {
        user: "other".into(),
        host: "unrelated.example".into(),
        port: 22,
        private: false,
    }
}

fn running_row(files: &Entity<FilesView>, cx: &mut TestAppContext) {
    files.update(cx, |f, _| {
        let mut row = Row::new(TransferId(1), 1, "big.iso".into(), Direction::Upload);
        row.state = RowState::Running;
        f.add_row_for_test(row);
    });
}

/// The window's first pane (the tab it opened with).
fn first_pane(w: WindowHandle<Root>, cx: &mut TestAppContext) -> PaneId {
    cx.read(|app| {
        let r = w.entity(app).expect("root").read(app);
        r.tab_pane_ids_for_test(r.tab_ids_for_test()[0])[0]
    })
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

/// A browser travels with its host's last pane, but its owner is a pane that stays (its host was
/// changed since it became owner): the owner is dropped, not carried into a window it is not in.
#[gpui::test]
fn a_travelling_browser_whose_owner_stays_arrives_without_owner(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    let stays = first_pane(rig.w1, cx);
    let (t1, _p1, host) = ssh_tab(&mut rig, 1, cx);
    let files = push_dock(rig.w1, &host, "/var/log", Some(stays), cx);

    assert!(move_tab(&rig, t1, cx));

    cx.read(|app| {
        let r2 = rig.w2.entity(app).expect("r2").read(app);
        assert_eq!(r2.docks.len(), 1);
        assert_eq!(r2.docks[0].owner, None, "its owner is not in this window");
        assert_eq!(r2.places.get(stays, &host).map(|p| p.path.clone()), None);
        assert_eq!(files.read(app).cwd_str(), Some("/var/log"));
    });
}

/// The same, retired on arrival: no place is written under a pane of another window.
#[gpui::test]
fn a_retired_browser_whose_owner_stays_writes_no_place(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    let stays = first_pane(rig.w1, cx);
    let (t1, _p1, host) = ssh_tab(&mut rig, 1, cx);
    push_dock(rig.w1, &host, "/var/log", Some(stays), cx);
    let (_t3, _p3, _) = ssh_tab(&mut rig, 2, cx);
    push_dock(rig.w2, &host, "/home", None, cx);

    assert!(move_tab(&rig, t1, cx));

    assert_eq!(place_in(rig.w2, stays, &host, cx), None);
    assert_eq!(place_in(rig.w1, stays, &host, cx), None);
}

/// A move never asks: an unrelated browser with transfers running (no pane of its host left, the
/// user answered Cancel earlier) is not asked about again because some other tab moved.
#[gpui::test]
fn a_move_never_asks_about_an_unrelated_busy_browser(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    let (t1, _p1, _host) = ssh_tab(&mut rig, 1, cx);
    let files = push_dock(rig.w1, &other_host(), "/srv", None, cx);
    running_row(&files, cx);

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

fn queue_upload(rig: &Rig, host: &files_toggle::HostKey, pane: PaneId, cx: &mut TestAppContext) {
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
                    route: StripRoute::Server(Some(pane)),
                }],
            );
        })
        .expect("queue");
}

/// A host's queued drop upload, waiting for its browser to open, cannot follow its terminal: once
/// the other window has the tab, it is dropped there with one message that says why.
#[gpui::test]
fn a_queued_upload_of_a_moved_terminal_says_it_moved(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    let (t1, p1, host) = ssh_tab(&mut rig, 1, cx);
    queue_upload(&rig, &host, p1, cx);
    let before1 = toasts(rig.w1, cx).len();

    assert!(move_tab(&rig, t1, cx));

    let said2 = toasts(rig.w2, cx);
    let moved: Vec<&String> = said2
        .iter()
        .filter(|t| t.as_str() == crate::tab_move::QUEUED_UPLOAD_MOVED)
        .collect();
    assert_eq!(moved.len(), 1, "{said2:?}");
    let said1 = toasts(rig.w1, cx);
    assert_eq!(
        said1.len(),
        before1,
        "nothing said in the window it left: {said1:?}"
    );
    cx.read(|app| {
        let r1 = rig.w1.entity(app).expect("r1").read(app);
        assert!(!r1.pending_drop_uploads.contains_key(&host));
        assert!(!r1.dock_opening.contains_key(&host));
        let r2 = rig.w2.entity(app).expect("r2").read(app);
        assert!(!r2.pending_drop_uploads.contains_key(&host));
        assert!(!r2.dock_opening.contains_key(&host));
    });
}

/// A move rolled back (the other window could not take the tab: the bundle comes back to the
/// window it left) restores the queued upload and its opening, and says nothing.
#[gpui::test]
fn a_rolled_back_move_keeps_the_queued_upload(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    let (t1, p1, host) = ssh_tab(&mut rig, 1, cx);
    queue_upload(&rig, &host, p1, cx);
    let before = toasts(rig.w1, cx).len();

    rig.w1
        .update(cx, |r, window, cx| {
            let (bundle, _) = r.detach_tab_for_transfer(t1, window, cx).expect("detached");
            assert!(r.adopt_detached_tab(bundle, None, None, window, cx).is_ok());
        })
        .expect("detach and roll back");
    cx.run_until_parked();

    let said = toasts(rig.w1, cx);
    assert_eq!(said.len(), before, "{said:?}");
    cx.read(|app| {
        let r1 = rig.w1.entity(app).expect("r1").read(app);
        assert_eq!(r1.pending_drop_uploads.get(&host).map(Vec::len), Some(1));
        assert!(r1.dock_opening.contains_key(&host));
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
    assert_eq!(
        toasts(rig.w1, cx),
        [crate::tab_move::Refused::DockAsking.message()]
    );
}

/// The other half of a question: one of the arriving browser's dialogs is open.
#[gpui::test]
fn an_arriving_browser_with_a_dialog_open_refuses_the_move(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    let (t1, _p1, host) = ssh_tab(&mut rig, 1, cx);
    let files = push_dock(rig.w1, &host, "/var/log", None, cx);
    let id = files.entity_id();
    files.update(cx, |f, _| f.set_dialog_open_for_test(id));
    let (_t3, _p3, _) = ssh_tab(&mut rig, 2, cx);
    push_dock(rig.w2, &host, "/home", None, cx);

    assert!(!move_tab(&rig, t1, cx), "refused");

    assert_eq!(
        toasts(rig.w1, cx),
        [crate::tab_move::Refused::DockAsking.message()]
    );
    cx.read(|app| {
        let r1 = rig.w1.entity(app).expect("r1").read(app);
        assert!(r1.tab_ids_for_test().contains(&t1));
        assert_eq!(r1.docks.len(), 1);
    });
}

/// An arriving browser with transfers running is not closed either.
#[gpui::test]
fn an_arriving_browser_with_transfers_refuses_the_move(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    let (t1, _p1, host) = ssh_tab(&mut rig, 1, cx);
    let files = push_dock(rig.w1, &host, "/var/log", None, cx);
    running_row(&files, cx);
    let (_t3, _p3, _) = ssh_tab(&mut rig, 2, cx);
    push_dock(rig.w2, &host, "/home", None, cx);

    assert!(!move_tab(&rig, t1, cx), "refused");

    assert_eq!(
        toasts(rig.w1, cx),
        [crate::tab_move::Refused::DockBusy.message()]
    );
    cx.read(|app| {
        let r1 = rig.w1.entity(app).expect("r1").read(app);
        assert!(r1.tab_ids_for_test().contains(&t1));
        assert_eq!(r1.docks.len(), 1);
    });
}

/// A failed row dismissed from the strip stays dismissed when its browser goes along to another
/// window (each window has its own strip state); a row not dismissed shows there, and the old
/// window holds neither.
#[gpui::test]
fn a_dismissed_strip_row_stays_dismissed_after_its_browser_moves(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    let (t1, p1, host) = ssh_tab(&mut rig, 1, cx);
    let files = push_dock(rig.w1, &host, "/var/log", Some(p1), cx);
    files.update(cx, |f, _| {
        for (n, name) in [(7, "bad.txt"), (8, "kept.txt")] {
            let mut row = Row::new(TransferId(n), 1, name.into(), Direction::Upload)
                .with_route(StripRoute::Server(Some(p1)));
            row.state = RowState::Failed;
            f.add_row_for_test(row);
        }
    });
    // The strip data reads its root when it looks: updated outside the root.
    let data_of = |w: WindowHandle<Root>,
                   cx: &mut TestAppContext|
     -> Entity<crate::transfer_strip_view::StripData> {
        cx.read(|app| w.entity(app).expect("root").read(app).strips.data.clone())
    };
    let d1 = data_of(rig.w1, cx);
    let (bad, kept) = d1.update(cx, |d, cx| {
        d.refresh(cx);
        let id_of = |name: &str| {
            d.state()
                .tracked()
                .iter()
                .find(|t| t.row.name == name)
                .map(|t| t.id.clone())
                .expect("row")
        };
        let (bad, kept) = (id_of("bad.txt"), id_of("kept.txt"));
        d.dismiss(&bad, cx);
        assert!(d.state().has_left(&bad));
        (bad, kept)
    });
    cx.run_until_parked();

    assert!(move_tab(&rig, t1, cx));
    cx.run_until_parked();

    let d2 = data_of(rig.w2, cx);
    d2.update(cx, |d, cx| {
        d.refresh(cx);
        let ids: Vec<&str> = d.state().tracked().iter().map(|t| t.id.as_str()).collect();
        assert_eq!(
            ids,
            [kept.as_str()],
            "only the row not dismissed shows there"
        );
        assert!(d.state().has_left(&bad), "the dismissal came along");
    });
    d1.update(cx, |d, cx| {
        d.refresh(cx);
        assert!(
            d.state().tracked().is_empty(),
            "the old window holds neither row"
        );
        assert!(!d.state().has_left(&bad));
    });
}

// ---------------------------------------------------------------- tmux (K6)

/// A tab hosting an attached tmux gateway does not move: refused with one toast in the owner's
/// approved words, the tab and its tmux tab stay in the source window (drag and tear-off alike).
#[gpui::test]
fn a_tmux_gateway_tab_move_is_refused_with_one_toast(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    let (t1, p1, _) = ssh_tab(&mut rig, 1, cx);
    attach_tmux(rig.w1, p1, cx);
    let before = cx.read(|app| {
        let r1 = rig.w1.entity(app).expect("r1").read(app);
        assert_eq!(r1.tmux_tab_count(), 1, "one tmux tab");
        r1.tab_ids_for_test()
    });
    let n = toasts(rig.w1, cx).len();
    let approved = "Detach tmux first: moving this tab would close its 1 tmux window".to_string();

    assert!(!move_tab(&rig, t1, cx), "drag to another window refused");
    assert_eq!(toasts(rig.w1, cx)[n..].to_vec(), vec![approved.clone()]);

    let w1 = rig.w1.window_id();
    assert!(!cx.update(|app| tear_off_tab_to_new_window(w1, t1, app)));
    cx.run_until_parked();
    assert_eq!(toasts(rig.w1, cx)[n..], [approved.clone(), approved]);

    cx.read(|app| {
        let r1 = rig.w1.entity(app).expect("r1").read(app);
        assert_eq!(r1.tab_ids_for_test(), before, "nothing left the window");
        assert_eq!(r1.tmux_tab_count(), 1, "its tmux tab is still there");
        assert!(r1.tmux_gateways.contains_key(&p1));
        let r2 = rig.w2.entity(app).expect("r2").read(app);
        assert!(!r2.tab_ids_for_test().contains(&t1));
    });
}

/// While tmux is attaching (no tmux window yet) the refusal says that, not a count.
#[gpui::test]
fn an_attaching_gateway_refusal_says_it_is_attaching(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    let (t1, p1, _) = ssh_tab(&mut rig, 1, cx);
    rig.w1
        .update(cx, |r, window, cx| {
            r.on_tmux_adapter_msg(p1, TmuxAdapterMsg::Offer, window, cx);
            r.attach_tmux_gateway(p1, window, cx);
        })
        .expect("attaching");
    assert!(!move_tab(&rig, t1, cx));
    assert_eq!(
        toasts(rig.w1, cx).last().map(String::as_str),
        Some("Detach tmux first: tmux is still attaching in this tab")
    );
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
    assert_eq!(
        toasts(rig.w1, cx).last().map(String::as_str),
        Some(&*crate::tab_move::Refused::TmuxQuestion.message())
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
    assert!(said[n].starts_with("tmux detached"), "{said:?}");
    cx.read(|app| {
        let r1 = rig.w1.entity(app).expect("r1").read(app);
        assert!(r1.tmux_tab_count() == 0);
    });
}

/// Output tmux sent before the adapter saw the Detach does not bring the gateway back: the tab may
/// move again, and a later connection loss says nothing more. A new start of control mode is a
/// new attach.
#[gpui::test]
fn late_tmux_output_after_detach_does_not_bring_the_gateway_back(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    let (t1, p1, _) = ssh_tab(&mut rig, 1, cx);
    attach_tmux(rig.w1, p1, cx);
    rig.w1
        .update(cx, |r, window, cx| {
            r.detach_tmux_gateway(p1, tmux::TmuxEnd::Detached, window, cx)
        })
        .expect("detach");
    let n = toasts(rig.w1, cx).len();
    feed_tmux(rig.w1, p1, "%output %0 late\\015\\012\n", cx);
    cx.read(|app| {
        let r1 = rig.w1.entity(app).expect("r1").read(app);
        assert!(!r1.tmux_gateways.contains_key(&p1), "no gateway came back");
        assert_eq!(r1.tab_move_refusal(t1), None);
    });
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
    assert_eq!(toasts(rig.w1, cx).len(), n, "no second toast");
    attach_tmux(rig.w1, p1, cx);
    cx.read(|app| {
        let r1 = rig.w1.entity(app).expect("r1").read(app);
        assert!(r1.tmux_gateways.contains_key(&p1), "a new attach works");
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
    cx.read(|app| {
        let r1 = rig.w1.entity(app).expect("r1").read(app);
        assert!(r1.tmux_gateways.is_empty() && r1.tmux_tab_count() == 0);
    });
}

/// Closing a gateway's tab while the tmux question is open says nothing about tmux (nothing was
/// attached).
#[gpui::test]
fn closing_a_gateway_tab_with_the_question_open_says_nothing(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    let (t1, p1, _) = ssh_tab(&mut rig, 1, cx);
    rig.w1
        .update(cx, |r, window, cx| {
            r.on_tmux_adapter_msg(p1, TmuxAdapterMsg::Offer, window, cx)
        })
        .expect("offer");
    let n = toasts(rig.w1, cx).len();
    rig.w1
        .update(cx, |r, window, cx| {
            let idx = r.ws.tab_index_by_id(t1).expect("tab");
            r.close_tab(idx, window, cx);
        })
        .expect("close");
    cx.run_until_parked();
    let said = toasts(rig.w1, cx);
    assert!(!said[n..].iter().any(|t| t.contains("tmux")), "{said:?}");
    cx.read(|app| {
        assert!(
            rig.w1
                .entity(app)
                .expect("r1")
                .read(app)
                .tmux_gateways
                .is_empty()
        );
    });
}

/// A window closing detaches its gateways for a reason of its own that says nothing, and a
/// session that ends during the clean-up wait says nothing either.
#[gpui::test]
fn a_closing_window_says_nothing_about_tmux(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    let (_t1, p1, _) = ssh_tab(&mut rig, 1, cx);
    attach_tmux(rig.w1, p1, cx);
    let n = toasts(rig.w1, cx).len();
    rig.w1
        .update(cx, |r, window, cx| {
            let _waits = r.begin_window_shutdown(cx);
            assert!(
                r.tmux_gateways.is_empty(),
                "every gateway ended for the shutdown"
            );
            r.on_tmux_gateway_disconnected(
                p1,
                &crate::session::SessionEnd::Lost("gone".into()),
                window,
                cx,
            );
        })
        .expect("shutdown");
    let said = toasts(rig.w1, cx);
    assert_eq!(said.len(), n, "{said:?}");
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
    assert!(said[n].contains("did not attach"), "{said:?}");
}

/// Close the only tmux tab here while tmux's in-flight queue is full, so its kill is owed.
fn close_tmux_tab_with_kill_owed(w: WindowHandle<Root>, gateway: PaneId, cx: &mut TestAppContext) {
    w.update(cx, |r, window, cx| {
        let gw = r.tmux_gateways.get_mut(&gateway).expect("gateway");
        for _ in 0..nekoterm_core::tmux_cc::MAX_INFLIGHT_COMMANDS {
            let _ = gw.controller.split_window(
                nekoterm_core::tmux_cc::TmuxPaneId(0),
                nekoterm_core::tmux_cc::TmuxSplitAxis::Horizontal,
            );
        }
        let _ = gw.controller.take_notices();
        let tab =
            r.ws.tabs
                .iter()
                .map(|t| t.id)
                .find(|&t| r.is_tmux_tab(t))
                .expect("tmux tab");
        let idx = r.ws.tab_index_by_id(tab).expect("tab index");
        r.close_tab(idx, window, cx);
        assert_eq!(r.tmux_tab_count(), 0);
    })
    .expect("close tmux tab");
    cx.run_until_parked();
}

/// Item 13 with item 12: a Detach after a tmux tab was closed here but its kill never reached
/// tmux says the end once, and separately that the window was not closed on the server.
#[gpui::test]
fn detach_with_an_unsent_close_says_the_end_once_and_the_unsent_close_once(
    cx: &mut TestAppContext,
) {
    let mut rig = rig(cx);
    let (_t1, p1, _) = ssh_tab(&mut rig, 1, cx);
    attach_tmux(rig.w1, p1, cx);
    close_tmux_tab_with_kill_owed(rig.w1, p1, cx);
    let n = toasts(rig.w1, cx).len();
    rig.w1
        .update(cx, |r, window, cx| {
            r.detach_tmux_gateway(p1, tmux::TmuxEnd::Detached, window, cx)
        })
        .expect("detach");
    cx.run_until_parked();
    let said = toasts(rig.w1, cx);
    assert_eq!(said.len(), n + 2, "{said:?}");
    let ends = said[n..]
        .iter()
        .filter(|t| t.starts_with("tmux detached"))
        .count();
    let unsent = said[n..]
        .iter()
        .filter(|t| t.contains("not closed on the server"))
        .count();
    assert_eq!((ends, unsent), (1, 1), "{said:?}");
}

/// With nothing unsent, the same Detach says only the end (the unsent-closes notice is not a
/// second end toast).
#[gpui::test]
fn detach_without_unsent_closes_says_only_the_end(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    let (_t1, p1, _) = ssh_tab(&mut rig, 1, cx);
    attach_tmux(rig.w1, p1, cx);
    rig.w1
        .update(cx, |r, window, cx| {
            let tab =
                r.ws.tabs
                    .iter()
                    .map(|t| t.id)
                    .find(|&t| r.is_tmux_tab(t))
                    .expect("tmux tab");
            let idx = r.ws.tab_index_by_id(tab).expect("tab index");
            r.close_tab(idx, window, cx);
        })
        .expect("close tmux tab");
    let n = toasts(rig.w1, cx).len();
    rig.w1
        .update(cx, |r, window, cx| {
            r.detach_tmux_gateway(p1, tmux::TmuxEnd::Detached, window, cx)
        })
        .expect("detach");
    cx.run_until_parked();
    let said = toasts(rig.w1, cx);
    assert_eq!(said.len(), n + 1, "{said:?}");
    assert!(said[n].starts_with("tmux detached"), "{said:?}");
}

/// A closing window says nothing about tmux, unsent closes included.
#[gpui::test]
fn a_closing_window_says_nothing_about_unsent_closes(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    let (_t1, p1, _) = ssh_tab(&mut rig, 1, cx);
    attach_tmux(rig.w1, p1, cx);
    close_tmux_tab_with_kill_owed(rig.w1, p1, cx);
    let n = toasts(rig.w1, cx).len();
    rig.w1
        .update(cx, |r, _window, cx| {
            let _waits = r.begin_window_shutdown(cx);
        })
        .expect("shutdown");
    cx.run_until_parked();
    let said = toasts(rig.w1, cx);
    assert_eq!(said.len(), n, "{said:?}");
}

/// The two move rules agree where both apply: a tmux tab may neither leave the window
/// (`tab_move_refusal`) nor be docked into another tab (`tmux_refuses_move`); a tab hosting an
/// attached gateway may not leave the window but its pane may move inside it.
#[gpui::test]
fn the_two_move_rules_agree_on_tmux_tabs(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    let (t1, p1, _) = ssh_tab(&mut rig, 1, cx);
    attach_tmux(rig.w1, p1, cx);
    cx.read(|app| {
        let r = rig.w1.entity(app).expect("r1").read(app);
        let tmux_tab =
            r.ws.tabs
                .iter()
                .map(|t| t.id)
                .find(|&t| r.is_tmux_tab(t))
                .expect("tmux tab");
        assert!(r.tab_move_refusal(tmux_tab).is_some());
        assert!(r.tmux_refuses_move(&[], &[tmux_tab]));
        assert!(
            r.tab_move_refusal(t1).is_some(),
            "a gateway tab stays in its window"
        );
        assert!(
            !r.tmux_refuses_move(&[p1], &[t1]),
            "inside the window a gateway pane may move"
        );
    });
}

// ---------------------------------------------------------------- Prod lock (audit 2 K8)

/// Mark `pane` Production (its tab's own label) and name its tab `name`, as the user would.
fn make_prod(w: WindowHandle<Root>, pane: PaneId, tab: u64, name: &str, cx: &mut TestAppContext) {
    let name = name.to_string();
    w.update(cx, move |r, window, cx| {
        if let Some(ps) = r.ws.pane_mut(pane) {
            ps.layers.env_label = Some(nekoterm_store::env_label::PRODUCTION.into());
        }
        r.set_tab_name(tab, &name, window, cx);
        // The label change's own trigger (bookmark and settings changes call this).
        r.sync_files_prod_locks(cx);
    })
    .expect("prod");
    cx.run_until_parked();
}

fn lock_of(files: &Entity<FilesView>, cx: &mut TestAppContext) -> Option<String> {
    cx.read(|app| {
        files
            .read(app)
            .prod_lock_for_test()
            .map(|l| l.reason_text())
    })
}

/// Audit 2 K8 review: the docked browser's lock comes from the window's tabs as they are now.
/// It names the other tab as the tab strip shows it (its name, not the pane's label), it goes
/// when that tab closes, and it follows a Production tab that leaves the window or arrives in it.
#[gpui::test]
fn the_prod_lock_follows_the_tabs_of_the_window(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    let (_t1, _p1, host) = ssh_tab(&mut rig, 1, cx);
    let (t2, p2, _) = ssh_tab(&mut rig, 1, cx);
    let dock = push_dock(rig.w1, &host, "/", None, cx);
    make_prod(rig.w1, p2, t2, "web prod", cx);
    assert_eq!(
        lock_of(&dock, cx).as_deref(),
        Some("Another tab to this host (\"web prod\") is marked Production"),
        "names the tab as the strip shows it"
    );
    // Renamed: the reason follows the strip.
    rig.w1
        .update(cx, |r, window, cx| {
            r.set_tab_name(t2, "db prod", window, cx)
        })
        .expect("rename");
    cx.run_until_parked();
    assert_eq!(
        lock_of(&dock, cx).as_deref(),
        Some("Another tab to this host (\"db prod\") is marked Production")
    );
    // The Production tab closes (the other tab to the host keeps the dock): no lock.
    rig.w1
        .update(cx, |r, window, cx| r.close_pane(p2, window, cx))
        .expect("close");
    cx.run_until_parked();
    assert_eq!(
        lock_of(&dock, cx),
        None,
        "the tab that made it Production is gone"
    );

    // A Production tab arriving from another window locks a same-host dock here at once, and
    // the window it left unlocks.
    let (_t3, _p3, host2) = ssh_tab(&mut rig, 2, cx);
    let dock2 = push_dock(rig.w2, &host2, "/", None, cx);
    let (t4, p4, _) = ssh_tab(&mut rig, 1, cx);
    make_prod(rig.w1, p4, t4, "web prod", cx);
    assert!(lock_of(&dock, cx).is_some());
    assert_eq!(lock_of(&dock2, cx), None);
    assert!(move_tab(&rig, t4, cx), "the tab moved");
    assert_eq!(
        lock_of(&dock, cx),
        None,
        "the Production tab left this window"
    );
    assert_eq!(
        lock_of(&dock2, cx).as_deref(),
        Some("Another tab to this host (\"web prod\") is marked Production"),
        "the Production tab arrived"
    );
}

// ------------------------------------------------ Production by place (scrub 3 B1-1)

/// A tab to the destination of a Production bookmark is Production and marked so, whatever way
/// it was opened (here: with no bookmark at all, as quick connect does); another port, user or
/// host is not; and the label follows the saved places as they change.
#[gpui::test]
fn a_tab_to_a_labelled_place_is_production_without_its_bookmark(cx: &mut TestAppContext) {
    use crate::env_source::{Place, Places};
    use nekoterm_store::Destination;
    use nekoterm_store::env_label::{PRODUCTION, STAGING};
    let mut rig = rig(cx);
    let (_t, pane, _) = ssh_tab(&mut rig, 1, cx);
    let state = |cx: &mut TestAppContext, w: WindowHandle<Root>| {
        cx.read(|app| {
            let r = w.entity(app).expect("root").read(app);
            (
                r.pane_env_label(pane, app).is_production,
                r.pane_marking(pane, app).0.badge,
            )
        })
    };
    let set = |cx: &mut TestAppContext, w: WindowHandle<Root>, places: Places| {
        w.update(cx, |r, _, cx| r.set_places_for_test(places, cx))
            .expect("places");
        cx.run_until_parked();
    };
    let at = |host: &str, port: u16, user: &str, label: &str| Place {
        dest: Destination::new(host, port, user),
        any_user: false,
        own: Some(label.to_string()),
        folders: Vec::new(),
    };
    assert_eq!(state(cx, rig.w1), (false, None), "no labelled place yet");

    set(
        cx,
        rig.w1,
        Places::new([at("127.0.0.1", 2222, "tester", PRODUCTION)]),
    );
    assert_eq!(state(cx, rig.w1), (false, None), "another port");
    set(
        cx,
        rig.w1,
        Places::new([at("127.0.0.1", 22, "someone", PRODUCTION)]),
    );
    assert_eq!(state(cx, rig.w1), (false, None), "another user");

    set(
        cx,
        rig.w1,
        Places::new([
            at("127.0.0.1", 22, "tester", STAGING),
            at("127.0.0.1", 22, "tester", PRODUCTION),
        ]),
    );
    assert_eq!(
        state(cx, rig.w1),
        (true, Some("PROD".to_string())),
        "the strictest of two labelled places wins, and the mark follows"
    );

    set(cx, rig.w1, Places::default());
    assert_eq!(
        state(cx, rig.w1),
        (false, None),
        "the label left with the bookmark"
    );
}

/// A window opened later starts from the places the other windows last read (the shared global),
/// so a tab moved into it is marked at once, without waiting for its own read of the store.
#[gpui::test]
fn a_new_window_starts_from_the_shared_labelled_places(cx: &mut TestAppContext) {
    use crate::env_source::{Place, Places, Shared};
    use nekoterm_store::Destination;
    use nekoterm_store::env_label::PRODUCTION;
    let rig = rig(cx);
    cx.update(|app| {
        app.set_global(Shared(Arc::new(Places::new([Place {
            dest: Destination::new("127.0.0.1", 22, "tester"),
            any_user: false,
            own: Some(PRODUCTION.to_string()),
            folders: Vec::new(),
        }]))))
    });
    let w3 = cx
        .update(|app| open_new_window(Vec::new(), app))
        .expect("window 3");
    let (tx, rx) = channel();
    let connected = crate::session::Connected {
        session: Arc::new(MockSession),
        events: Box::new(MockEvents(rx)),
    };
    // Read straight away: a later read of the store may replace the places, which is not what
    // this test is about.
    let marked = w3
        .update(cx, |r, window, cx| {
            let (tab, _) = r.add_ssh_tab_for_test(connected, "ssh".into(), window, cx);
            let pane = r.tab_pane_ids_for_test(tab)[0];
            (
                r.pane_env_label(pane, cx).is_production,
                r.pane_marking(pane, cx).0.badge,
            )
        })
        .expect("tab");
    assert_eq!(marked, (true, Some("PROD".to_string())));
    drop((tx, rig));
}

// ---------------------------------------------------------------- split rules (audit 4 D1, D5)

/// A tab that hosts an attached tmux gateway may be docked into another tab inside the window
/// (the owner's rule): "Split right with tab...", the drag partner and the drop all agree, and a
/// tmux window stays refused, in the words of a split.
#[gpui::test]
fn a_gateway_tab_split_with_tab_and_the_drag_agree(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    let (t1, p1, _) = ssh_tab(&mut rig, 1, cx);
    let (t2, p2, _) = ssh_tab(&mut rig, 1, cx);
    attach_tmux(rig.w1, p1, cx);
    cx.read(|app| {
        let r = rig.w1.entity(app).expect("r1").read(app);
        let tmux_tab =
            r.ws.tabs
                .iter()
                .map(|t| t.id)
                .find(|&t| r.is_tmux_tab(t))
                .expect("tmux tab");
        assert_eq!(r.split_refusal(t1), None, "a gateway tab may be docked");
        assert_eq!(
            r.split_refusal(tmux_tab),
            Some(crate::tab_move::SplitRefusal::TmuxWindow)
        );
        let (own, cands) = r.split_choices(t1);
        assert_eq!(own, None);
        let usable: Vec<u64> = cands
            .iter()
            .filter(|c| c.refusal.is_none())
            .map(|c| c.id)
            .collect();
        assert!(usable.contains(&t2), "the menu offers the other tab");
        assert_eq!(
            r.drag_partner_tab(t1),
            Some(usable[0]),
            "the drag goes where the list starts"
        );
    });
    // The window shown last for the session is remembered under its gateway tab (R6).
    let window_tab = cx.read(|app| {
        let r = rig.w1.entity(app).expect("r1").read(app);
        r.ws.tabs
            .iter()
            .map(|t| t.id)
            .find(|&t| r.is_tmux_tab(t))
            .expect("tmux tab")
    });
    rig.w1
        .update(cx, |r, _, _| {
            r.tmux_last_window.insert(t1, window_tab);
        })
        .expect("seed");
    // The drop does it.
    let done = rig
        .w1
        .update(cx, |r, window, cx| {
            r.split_tab_beside(t1, t2, window, cx);
            r.tab_ids_for_test()
        })
        .expect("split");
    cx.run_until_parked();
    assert!(!done.contains(&t1), "the gateway tab was docked into t2");
    cx.read(|app| {
        let r = rig.w1.entity(app).expect("r1").read(app);
        assert!(r.tab_pane_ids_for_test(t2).contains(&p1));
        assert!(r.tab_pane_ids_for_test(t2).contains(&p2));
        assert_eq!(r.tmux_tab_count(), 1, "its tmux tab is still there");
        // The gateway tab is t2 now: the session's remembered window is kept under it.
        assert!(
            !r.tmux_last_window.contains_key(&t1),
            "no key of a gone tab"
        );
        assert!(
            r.tmux_last_window.contains_key(&t2),
            "{:?}",
            r.tmux_last_window
        );
    });
}

/// Three tabs, C shown, then A shown: the list for B (not shown) starts with A, the shown tab.
#[gpui::test]
fn a_tab_that_is_not_shown_is_listed_beside_the_shown_tab_first(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    let (a, _, _) = ssh_tab(&mut rig, 1, cx);
    let (b, _, _) = ssh_tab(&mut rig, 1, cx);
    let (c, _, _) = ssh_tab(&mut rig, 1, cx);
    for t in [c, a] {
        rig.w1
            .update(cx, |r, window, cx| {
                if let Some(i) = r.ws.tab_index_by_id(t) {
                    r.select(i, window, cx);
                }
            })
            .expect("select");
    }
    cx.run_until_parked();
    cx.read(|app| {
        let r = rig.w1.entity(app).expect("r1").read(app);
        let (_, cands) = r.split_choices(b);
        assert_eq!(cands.first().map(|c| c.id), Some(a), "{cands:?}");
        assert_eq!(r.drag_partner_tab(b), Some(a));
        // The shown tab itself goes beside the one shown before it.
        assert_eq!(r.drag_partner_tab(a), Some(c));
    });
}

// ---------------------------------------------------------------- one hook, kept names (audit 4 R1, R2, R4)

/// R1: "Detach pane" from the keyboard or the terminal menu does what dragging the pane to the
/// strip does: the tab name the pane had before it was docked comes back, and the tab change goes
/// through the one hook (the shown tab and the one shown before it are recorded).
#[gpui::test]
fn detach_pane_returns_the_name_and_records_the_tab_change(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    let (t1, p1, _) = ssh_tab(&mut rig, 1, cx);
    let (t2, _p2, _) = ssh_tab(&mut rig, 1, cx);
    rig.w1
        .update(cx, |r, window, cx| {
            r.set_tab_name(t1, "Build box", window, cx);
            r.split_tab_beside(t1, t2, window, cx);
        })
        .expect("dock");
    cx.run_until_parked();
    rig.w1
        .update(cx, |r, window, cx| {
            assert!(r.ws.activate_pane(p1).is_some());
            r.run_action_for_test(Action::DetachPane, window, cx);
        })
        .expect("detach");
    cx.run_until_parked();
    cx.read(|app| {
        let r = rig.w1.entity(app).expect("r1").read(app);
        let shown = r.ws.tabs.get(r.ws.active).expect("a shown tab");
        assert_eq!(shown.all_panes(), vec![p1], "the detached pane is shown");
        assert_eq!(shown.name.as_deref(), Some("Build box"));
        assert_eq!(r.shown_tabs_seen, (Some(shown.id), Some(t2)));
    });
}

/// R2: an adopted tab (moved in from another window) is a tab change for the hook: the tab shown
/// before is the one recorded, not the tab that just arrived.
#[gpui::test]
fn an_adopted_tab_records_the_tab_shown_before_it(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    let (moving, pane, _) = ssh_tab(&mut rig, 1, cx);
    let (_other, _, _) = ssh_tab(&mut rig, 1, cx);
    let (a, _, _) = ssh_tab(&mut rig, 2, cx);
    let shown_before = cx.read(|app| {
        let r = rig.w2.entity(app).expect("r2").read(app);
        r.ws.tabs[r.ws.active].id
    });
    assert_eq!(shown_before, a);
    assert!(move_tab(&rig, moving, cx));
    cx.read(|app| {
        let r = rig.w2.entity(app).expect("r2").read(app);
        let now = r.ws.tab_index_of(pane).map(|i| r.ws.tabs[i].id);
        assert_eq!(r.ws.tabs[r.ws.active].id, now.expect("arrived"));
        assert_eq!(r.shown_tabs_seen, (now, Some(a)));
    });
}

/// R4: a tab closed while the choice was open is not "only floating panes".
#[gpui::test]
fn splitting_beside_a_tab_that_closed_does_not_say_only_floating(cx: &mut TestAppContext) {
    let mut rig = rig(cx);
    let (t1, _, _) = ssh_tab(&mut rig, 1, cx);
    let (t2, _, _) = ssh_tab(&mut rig, 1, cx);
    rig.w1
        .update(cx, |r, window, cx| {
            r.split_tab_beside(t1, t2 + 1000, window, cx);
        })
        .expect("split");
    let said = toasts(rig.w1, cx);
    assert!(
        said.iter().all(|m| !m.contains("only floating")),
        "{said:?}"
    );
    assert!(said.iter().any(|m| m.contains("closed")), "{said:?}");
}
