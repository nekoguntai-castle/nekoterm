//! GPUI integration tests for Mosh and Eternal Terminal tabs inside `Root`:
//! MCP bridge remote commands, moving tabs between windows, session restore and private tabs,
//! and dropping files on a live resilient terminal.

use super::super::*;
use crate::resilient::{Kind, Opened, Plan};
use crate::session_restore::{RestoredNode, RestoredPaneKind};
use crate::ssh_view::{SshStart, SshView};
use crate::streams::adapter::{self, Flavour};
use crate::tmux_ui::TmuxCcMode;
use crate::window_hub::{init_for_test, open_new_window, transfer_tab_to_window};
use bytes::Bytes;
use gpui::{TestAppContext, WindowHandle};
use nekoterm_core::resilient::LinkPhase;
use nekoterm_core::stream::{
    BoxFuture, ByteSession, SessionEnd as CoreEnd, SessionEvent as CoreEvent, SessionKind,
    SessionState, StateChange,
};
use nekoterm_ipc::mcp_bridge::BridgeErrorCode;
use nekoterm_store::Store;
use nekoterm_store::model::{Bookmark, Session as StoredSession, SshTransport};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Default)]
struct FakeSeen {
    typed: Mutex<Vec<u8>>,
    closed: AtomicBool,
    up: AtomicBool,
}

struct FakeByteSession(Arc<FakeSeen>, SessionKind);

impl ByteSession for FakeByteSession {
    fn kind(&self) -> SessionKind {
        self.1
    }
    fn state(&self) -> SessionState {
        if self.0.up.load(Ordering::SeqCst) {
            SessionState::Running
        } else {
            SessionState::Connecting
        }
    }
    fn try_write(&self, data: Bytes) -> bool {
        self.0.typed.lock().unwrap().extend_from_slice(&data);
        true
    }
    fn write<'a>(&'a self, data: Bytes) -> BoxFuture<'a, bool> {
        let ok = self.try_write(data);
        Box::pin(async move { ok })
    }
    fn write_blocking(&self, data: Bytes) -> bool {
        self.try_write(data)
    }
    fn resize(&self, _: u16, _: u16) -> std::io::Result<()> {
        Ok(())
    }
    fn close(&self) {
        self.0.closed.store(true, Ordering::SeqCst);
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

struct FakeServer {
    seen: Arc<FakeSeen>,
    events: tokio::sync::mpsc::Sender<CoreEvent>,
}

impl FakeServer {
    fn link(&self, phase: LinkPhase) {
        if phase == LinkPhase::Connected {
            self.seen.up.store(true, Ordering::SeqCst);
            let _ = self
                .events
                .try_send(CoreEvent::StateChanged(StateChange::Connected));
        }
        let _ = self
            .events
            .try_send(CoreEvent::StateChanged(StateChange::Link(phase)));
    }
    fn end(&self, end: CoreEnd) {
        let _ = self.events.try_send(CoreEvent::End(end));
    }
    fn typed(&self) -> String {
        String::from_utf8_lossy(&self.seen.typed.lock().unwrap()).into_owned()
    }
}

fn make_resilient_tab(
    w: WindowHandle<Root>,
    kind: Kind,
    bookmark_id: Option<String>,
    private: bool,
    cx: &mut TestAppContext,
) -> (u64, PaneId, Entity<SshView>, FakeServer) {
    cx.executor().allow_parking();
    let (sk, flavour) = match kind {
        Kind::Mosh => (SessionKind::Mosh, Flavour::Mosh),
        Kind::Et => (SessionKind::Et, Flavour::Et),
    };
    let seen = Arc::new(FakeSeen::default());
    let (events, rx) = tokio::sync::mpsc::channel(16);
    let connected = adapter::connected_with_options(
        Box::new(FakeByteSession(seen.clone(), sk)),
        rx,
        flavour,
        false,
        TmuxCcMode::Off,
    )
    .expect("adapter");
    let opened = Opened {
        connected,
        addr: "192.0.2.9:60001".parse().unwrap(),
        typed: None,
    };
    let (tab_id, pane_id, view) = w
        .update(cx, |r, window, cx| {
            let ov = Layers::default();
            let settings = r.term_settings(&ov, cx);
            let tid = r.theme_id_of(&ov, None, true).to_string();
            let theme = r.renderer_theme(&tid, &settings);
            let label = match kind {
                Kind::Mosh => "mosh-host".to_string(),
                Kind::Et => "et-host".to_string(),
            };
            let start = SshStart {
                opts: nekoterm_core::ssh::ConnectOptions::new("192.0.2.9", 22, "tester"),
                label: label.clone(),
                post_login: None,
                bookmark_id: bookmark_id.clone(),
                destination: Some(nekoterm_store::Destination::new("192.0.2.9", 22, "tester")),
                notices: Vec::new(),
                x11: crate::x11::Plan::QUICK,
                agent_forwarding: crate::agent_fwd::Plan::QUICK,
                files: false,
                private,
                pending_history: None,
                typed_user: false,
                keyed_address: None,
                degraded_secrets: false,
                external: Default::default(),
                ext_unattended: false,
                force_new_connection: false,
                reuse_lease: None,
                retargets: Default::default(),
                resilient: Some(Plan {
                    kind,
                    options: Default::default(),
                }),
                plain: false,
            };
            let view = cx.new(|cx| {
                let mut v = SshView::new(
                    start,
                    SavedSecrets::default(),
                    settings,
                    theme,
                    None,
                    window,
                    cx,
                );
                v.cancel_connect_for_test();
                v.on_started_for_test(opened, 80, 24, cx);
                v
            });
            let id = PaneId::alloc();
            let pane = Pane::Ssh(view.clone());
            let sub = r.subscribe_pane(id, &pane, None, window, cx);
            let meta = LogMeta {
                overrides: Default::default(),
                host: "192.0.2.9".into(),
                kind: match kind {
                    Kind::Mosh => "mosh",
                    Kind::Et => "et",
                },
                title: label.clone(),
                stopped: private,
            };
            let state = PaneState {
                view: pane,
                title: label.clone(),
                osc: String::new(),
                opened_from: OpenedFrom::new(bookmark_id),
                fingerprint: None,
                layers: ov,
                log: meta,
                private,
                quick_text: None,
                open_label: label,
                activity: Default::default(),
                history_target: None,
                broadcast_opt_out: false,
                origin: LocalOrigin::DefaultShell,
                _sub: Some(sub),
                flight: Default::default(),
            };
            assert!(r.push_state_tab(id, state, Placement::NewTab, window, cx));
            let tab_id = *r.tab_ids_for_test().last().expect("inserted tab");
            (tab_id, id, view)
        })
        .expect("resilient tab");
    let server = FakeServer { seen, events };
    server.link(LinkPhase::Connected);
    wait_for_view(&view, cx, "running", |v| v.is_running_for_test());
    (tab_id, pane_id, view, server)
}

fn wait_for_view(
    view: &Entity<SshView>,
    cx: &mut TestAppContext,
    what: &str,
    f: impl Fn(&SshView) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
        if cx.read(|app| f(view.read(app))) {
            return;
        }
        assert!(Instant::now() < deadline, "never: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[gpui::test]
fn mcp_bridge_treats_a_live_resilient_tab_as_having_no_ssh_connection_but_accepts_pane_input(
    cx: &mut TestAppContext,
) {
    let store = Store::open_in_memory().expect("store");
    cx.update(|app| init_for_test(store.clone(), app));
    let w = cx
        .update(|app| open_new_window(Vec::new(), app))
        .expect("window");
    cx.run_until_parked();

    let bm_id = "bm-mosh-mcp".to_string();
    let (_tab, pane_id, _view, server) =
        make_resilient_tab(w, Kind::Mosh, Some(bm_id.clone()), false, cx);

    cx.read(|app| {
        let root = w.entity(app).expect("root").read(app);
        // The tab is live for session lookup, but has no SSH connection for ssh_exec or SFTP.
        assert_eq!(root.mcp_find_live_bookmark_pane(&bm_id, app), Some(pane_id));
        let ssh_pane = root
            .mcp_inspect_ssh_pane(pane_id.raw(), app)
            .expect("pane exists");
        assert_eq!(
            ssh_pane.err().expect("must fail without ssh conn").code,
            BridgeErrorCode::NotConnected,
            "ssh_exec must report NotConnected for a Mosh tab"
        );
        assert!(root.mcp_inspect_ssh_bookmark(&bm_id, app).is_none());
        let sftp_pane = root
            .mcp_resolve_ssh_connection_by_pane(pane_id.raw(), app)
            .expect("pane exists");
        assert_eq!(
            sftp_pane.err().expect("must fail without ssh conn").code,
            BridgeErrorCode::NotConnected
        );
        assert!(
            root.mcp_resolve_ssh_connection_by_bookmark(&bm_id, app)
                .is_none()
        );
    });

    // Interactive pane input through MCP reaches the Mosh session cleanly.
    let sent = w
        .update(cx, |r, _, cx| {
            r.mcp_send_to_pane(pane_id.raw(), "uname -a", true, None, cx)
        })
        .expect("window")
        .expect("pane exists")
        .expect("send ok");
    assert!(sent > 0);
    assert!(server.typed().contains("uname -a"));
}

#[gpui::test]
fn moving_a_live_resilient_tab_between_windows_keeps_the_session_and_link_state(
    cx: &mut TestAppContext,
) {
    let store = Store::open_in_memory().expect("store");
    cx.update(|app| init_for_test(store.clone(), app));
    let w1 = cx
        .update(|app| open_new_window(Vec::new(), app))
        .expect("w1");
    cx.run_until_parked();
    let w2 = cx
        .update(|app| open_new_window(Vec::new(), app))
        .expect("w2");
    cx.run_until_parked();

    let (tab_id, _pane_id, view, server) = make_resilient_tab(w1, Kind::Mosh, None, false, cx);

    let moved = cx.update(|app| {
        transfer_tab_to_window(w1.window_id(), tab_id, w2.window_id(), None, None, app)
    });
    cx.run_until_parked();
    assert!(moved, "Mosh tab must move between windows");

    cx.read(|app| {
        let r1 = w1.entity(app).expect("r1").read(app);
        let r2 = w2.entity(app).expect("r2").read(app);
        assert!(!r1.tab_ids_for_test().contains(&tab_id));
        assert!(r2.tab_ids_for_test().contains(&tab_id));
        let v = view.read(app);
        assert!(v.is_running_for_test());
        assert_eq!(v.resilient_kind(), Some(Kind::Mosh));
        assert!(v.live_ssh_connection().is_none());
    });

    // Link transitions and remote end still work in the destination window.
    server.link(LinkPhase::NoContact {
        since: Instant::now(),
    });
    wait_for_view(&view, cx, "no contact in w2", |v| {
        matches!(v.link_phase_for_test(), Some(LinkPhase::NoContact { .. }))
    });
    server.link(LinkPhase::Connected);
    wait_for_view(&view, cx, "reconnected in w2", |v| {
        v.link_phase_for_test() == Some(LinkPhase::Connected)
    });
    server.end(CoreEnd::ClosedByRemote);
    wait_for_view(&view, cx, "closed in w2", |v| v.is_closed_for_test());
}

#[gpui::test]
fn restored_and_private_resilient_tabs_keep_their_transport_or_stay_unrecorded(
    cx: &mut TestAppContext,
) {
    let store = Store::open_in_memory().expect("store");
    let mut mosh_bm = Bookmark::ssh("Mosh Box", "192.0.2.9", "tester");
    if let StoredSession::Ssh(s) = &mut mosh_bm.session {
        s.transport = SshTransport::Mosh;
    }
    let mosh_bm = store.create_bookmark(mosh_bm).expect("save bookmark");

    cx.update(|app| init_for_test(store.clone(), app));
    let w = cx
        .update(|app| open_new_window(Vec::new(), app))
        .expect("window");
    cx.run_until_parked();

    let (pub_tab, _pub_pane, _pub_view, _pub_srv) =
        make_resilient_tab(w, Kind::Mosh, Some(mosh_bm.id.clone()), false, cx);
    let (priv_tab, priv_pane, priv_view, _priv_srv) =
        make_resilient_tab(w, Kind::Et, Some(mosh_bm.id.clone()), true, cx);

    cx.read(|app| {
        let r = w.entity(app).expect("root").read(app);
        let pub_idx = r
            .tab_ids_for_test()
            .iter()
            .position(|&id| id == pub_tab)
            .expect("public tab index");
        let priv_idx = r
            .tab_ids_for_test()
            .iter()
            .position(|&id| id == priv_tab)
            .expect("private tab index");

        // Normal bookmark-backed Mosh tab is captured as its bookmark id (preserving transport on restore).
        let captured = r
            .capture_tab_for_undo(pub_idx, app)
            .expect("public Mosh tab captured for restore");
        assert!(
            matches!(
                captured.tree,
                RestoredNode::Leaf(RestoredPaneKind::Bookmark { ref id, .. }) if id == &mosh_bm.id
            ),
            "expected bookmark leaf, got {:?}",
            captured.tree
        );

        // Private resilient tab is omitted from session restore and hidden from MCP.
        assert!(
            r.capture_tab_for_undo(priv_idx, app).is_none(),
            "private resilient tab must never be captured for session restore"
        );
        let mcp_priv = r
            .mcp_inspect_ssh_pane(priv_pane.raw(), app)
            .expect("pane exists");
        assert_eq!(
            mcp_priv.err().expect("private pane hidden").code,
            BridgeErrorCode::PaneNotFound
        );
        assert!(
            priv_view.read(app).start_for_files(true).private,
            "Files dock opened from a private resilient tab must stay private"
        );
    });
}

#[gpui::test]
fn dropping_files_on_a_live_resilient_tab_pastes_or_opens_plain_ssh_files_dock(
    cx: &mut TestAppContext,
) {
    let store = Store::open_in_memory().expect("store");
    cx.update(|app| init_for_test(store.clone(), app));
    let w = cx
        .update(|app| open_new_window(Vec::new(), app))
        .expect("window");
    cx.run_until_parked();

    let (_tab, pane_id, view, server) = make_resilient_tab(w, Kind::Mosh, None, false, cx);

    // Dropping a file opens the confirmation modal, and pasting paths writes into the Mosh session.
    let tmp = tempfile::NamedTempFile::new().expect("temp file");
    let drop_path = tmp.path().to_path_buf();
    let (host, dest) = cx.read(|app| {
        let v = view.read(app);
        (v.host_key(), v.current_destination())
    });
    let _ = w.update(cx, |r, window, cx| {
        r.ssh_external_drop(pane_id, vec![drop_path.clone()], None, window, cx);
    });
    cx.run_until_parked();
    cx.read(|app| {
        let r = w.entity(app).expect("root").read(app);
        assert_eq!(
            r.modals.len(),
            1,
            "DropUpload confirmation modal must open for a live Mosh tab"
        );
    });
    let _ = w.update(cx, |r, _window, cx| {
        r.paste_ssh_drop_paths_for_test(pane_id, host, dest, vec![drop_path.clone()], cx);
    });
    cx.run_until_parked();
    let name = drop_path
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    assert!(
        server.typed().contains(&name),
        "pasted path must reach Mosh session: {:?}",
        server.typed()
    );

    // And the Files start derived for a Mosh tab drops `resilient` so uploads open plain SFTP/SSH.
    cx.read(|app| {
        let files_start = view.read(app).start_for_files(true);
        assert!(files_start.files);
        assert!(files_start.resilient.is_none());
        assert!(files_start.reuse_lease.is_none());
    });
}

#[gpui::test]
fn duplicating_resilient_and_plain_override_tabs_preserves_transport_and_log_kind(
    cx: &mut TestAppContext,
) {
    let store = Store::open_in_memory().expect("store");
    let mut mosh_bm = Bookmark::ssh("Mosh Box", "192.0.2.9", "tester");
    if let StoredSession::Ssh(s) = &mut mosh_bm.session {
        s.transport = SshTransport::Mosh;
    }
    let mosh_bm = store.create_bookmark(mosh_bm).expect("save bookmark");

    cx.update(|app| init_for_test(store.clone(), app));
    let w = cx
        .update(|app| open_new_window(Vec::new(), app))
        .expect("window");
    cx.run_until_parked();

    // Quick-connect Mosh tab: duplicating must open another Mosh tab, not plain SSH.
    let (qt_tab, qt_pane, _qt_view, _qt_srv) = make_resilient_tab(w, Kind::Mosh, None, false, cx);
    let _ = w.update(cx, |r, window, cx| {
        if let Some(ps) = r.ws.pane_mut(qt_pane) {
            ps.quick_text = Some("tester@192.0.2.9".into());
        }
        let idx = r
            .tab_ids_for_test()
            .iter()
            .position(|&id| id == qt_tab)
            .expect("qt tab");
        r.duplicate_tab(idx, window, cx);
        let new_tab = *r.tab_ids_for_test().last().expect("duplicated tab");
        let new_pane = r.tab_pane_ids_for_test(new_tab)[0];
        let ps = r.ws.pane(new_pane).expect("new pane");
        assert_eq!(ps.log.kind, "mosh");
        let Pane::Ssh(v) = &ps.view else {
            panic!("expected ssh pane");
        };
        assert_eq!(v.read(cx).wanted_kind(), Some(Kind::Mosh));
        v.update(cx, |v, _| v.cancel_connect_for_test());
    });

    // Opening a Mosh bookmark as Dest::NewTabPlain ("Open forwards over SSH" / plain duplicate)
    // must record log.kind == "ssh" and clear resilient immediately.
    let _ = w.update(cx, |r, window, cx| {
        r.connect_bookmark(mosh_bm.id.clone(), Dest::NewTabPlain, window, cx);
    });
    cx.run_until_parked();
    let _ = w.update(cx, |r, _window, cx| {
        let plain_tab = *r.tab_ids_for_test().last().expect("plain tab");
        let plain_pane = r.tab_pane_ids_for_test(plain_tab)[0];
        let ps = r.ws.pane(plain_pane).expect("plain pane");
        assert_eq!(ps.log.kind, "ssh", "Dest::NewTabPlain must log as ssh");
        let Pane::Ssh(v) = &ps.view else {
            panic!("expected ssh pane");
        };
        assert!(v.read(cx).is_plain_override());
        assert_eq!(v.read(cx).wanted_kind(), None);
        v.update(cx, |v, _| v.cancel_connect_for_test());
    });

    // Clicking "Connect with plain SSH" on a waiting bookmark-backed Mosh tab (opened normally so
    // its bookmark fingerprint matches) must reconnect that same pane as plain SSH and update log.kind.
    let _ = w.update(cx, |r, window, cx| {
        r.connect_bookmark(mosh_bm.id.clone(), Dest::NewTab, window, cx);
    });
    cx.run_until_parked();
    let (mosh_pane, mosh_view) = cx.read(|app| {
        let r = w.entity(app).expect("root").read(app);
        let tab = *r.tab_ids_for_test().last().expect("mosh tab");
        let pane = r.tab_pane_ids_for_test(tab)[0];
        let ps = r.ws.pane(pane).expect("mosh pane");
        assert_eq!(ps.log.kind, "mosh");
        let Pane::Ssh(v) = &ps.view else {
            panic!("expected ssh pane");
        };
        (pane, v.clone())
    });
    cx.update_window(w.into(), |_, window, cx| {
        mosh_view.update(cx, |v, cx| {
            v.cancel_connect_for_test();
            v.retry_unanswered_for_test(true, window, cx);
        });
    })
    .expect("update window");
    cx.run_until_parked();
    let _ = w.update(cx, |r, _window, cx| {
        let ps = r.ws.pane(mosh_pane).expect("mosh pane");
        assert_eq!(
            ps.log.kind, "ssh",
            "Connect with plain SSH on a bookmark tab must update log.kind to ssh"
        );
        let v = mosh_view.read(cx);
        assert!(v.is_plain_override(), "pane must commit plain_override");
        assert_eq!(v.wanted_kind(), None, "pane must drop Mosh transport");
        mosh_view.update(cx, |v, _| v.cancel_connect_for_test());
    });
}
