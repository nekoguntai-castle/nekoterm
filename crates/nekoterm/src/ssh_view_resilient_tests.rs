//! A Mosh or Eternal Terminal tab, driven by a stand-in session: the view has no SSH connection behind it.

use super::*;
use crate::resilient::{Kind, Opened, Plan};
use crate::streams::adapter::{self, Flavour};
use crate::tmux_ui::TmuxCcMode;
use bytes::Bytes;
use gpui::{TestAppContext, VisualTestContext};
use nekoterm_core::stream::{
    BoxFuture, ByteSession, Fault, SessionEnd as CoreEnd, SessionEvent, SessionKind, SessionState,
    StateChange,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[derive(Default)]
struct Seen {
    typed: Mutex<Vec<u8>>,
    closed: AtomicBool,
    up: AtomicBool,
}

struct Fake(Arc<Seen>, SessionKind);

impl ByteSession for Fake {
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

/// The far side of one stand-in session.
struct Server {
    seen: Arc<Seen>,
    events: tokio::sync::mpsc::Sender<SessionEvent>,
}

impl Server {
    fn send(&self, e: SessionEvent) {
        // A view that let the session go no longer listens.
        let _ = self.events.try_send(e);
    }
    fn link(&self, p: LinkPhase) {
        if p == LinkPhase::Connected {
            self.seen.up.store(true, Ordering::SeqCst);
            self.send(SessionEvent::StateChanged(StateChange::Connected));
        }
        self.send(SessionEvent::StateChanged(StateChange::Link(p)));
    }
    fn end(&self, e: CoreEnd) {
        self.send(SessionEvent::End(e));
    }
    fn typed(&self) -> String {
        String::from_utf8_lossy(&self.seen.typed.lock().unwrap()).into_owned()
    }
}

fn session(kind: Kind, typed: Option<&str>) -> (Server, Opened) {
    let (sk, flavour) = match kind {
        Kind::Mosh => (SessionKind::Mosh, Flavour::Mosh),
        Kind::Et => (SessionKind::Et, Flavour::Et),
    };
    let seen = Arc::new(Seen::default());
    let (events, rx) = tokio::sync::mpsc::channel(16);
    let connected = adapter::connected_with_options(
        Box::new(Fake(seen.clone(), sk)),
        rx,
        flavour,
        false,
        TmuxCcMode::Off,
    )
    .expect("adapter");
    let opened = Opened {
        connected,
        addr: "192.0.2.7:60001".parse().unwrap(),
        typed: typed.map(str::to_string),
    };
    (Server { seen, events }, opened)
}

fn start(kind: Kind) -> SshStart {
    let args = SshArgs {
        target: "alice@example.com".into(),
        ..Default::default()
    };
    let mut s =
        SshStart::from_args_in(&args, || Ok(Arc::new(SshConfig::default()))).expect("start");
    s.opts.target.host.clear();
    s.resilient = Some(Plan {
        kind,
        options: Default::default(),
    });
    s
}

struct Host(Entity<SshView>);

impl Render for Host {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        self.0.clone()
    }
}

/// A tab whose own login is cancelled, so that only the stand-in session speaks.
fn open(cx: &mut TestAppContext, start: SshStart) -> (Entity<SshView>, &mut VisualTestContext) {
    cx.executor().allow_parking();
    let theme = Arc::new(Theme::from_store(
        &nekoterm_store::theme::builtin_themes()[0],
    ));
    let (host, cx) = cx.add_window_view(|window, cx| {
        Host(cx.new(|cx| {
            let mut v = SshView::new(
                start,
                SavedSecrets::default(),
                TermSettings::default(),
                theme,
                None,
                window,
                cx,
            );
            v.cancel_connect_for_test();
            v
        }))
    });
    cx.run_until_parked();
    let view = host.read_with(cx, |h, _| h.0.clone());
    (view, cx)
}

fn attach(
    view: &Entity<SshView>,
    cx: &mut VisualTestContext,
    kind: Kind,
    typed: Option<&str>,
) -> Server {
    let (server, opened) = session(kind, typed);
    view.update(cx, |v, cx| v.on_started(opened, 80, 24, cx));
    cx.run_until_parked();
    server
}

fn until(
    view: &Entity<SshView>,
    cx: &mut VisualTestContext,
    what: &str,
    f: impl Fn(&SshView) -> bool,
) {
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        // `TerminalView`'s wake task paces repaints on `background_executor().timer(FRAME_INTERVAL)`.
        // Under `TestAppContext` that timer only fires when the test clock advances.
        cx.background_executor
            .advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
        if view.read_with(cx, |v, _| f(v)) {
            return;
        }
        assert!(Instant::now() < end, "never: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn running(v: &SshView) -> bool {
    matches!(v.state, State::Running)
}

#[gpui::test]
fn the_tab_waits_for_the_server_and_types_only_then(cx: &mut TestAppContext) {
    let (view, cx) = open(cx, start(Kind::Mosh));
    let server = attach(&view, cx, Kind::Mosh, Some("cd /x\r"));
    view.read_with(cx, |v, _| {
        assert!(matches!(v.state, State::Connecting));
        assert!(v.shown_term().is_none(), "the login log stays on screen");
        assert!(!v.files_available());
    });
    assert_eq!(server.typed(), "");
    server.link(LinkPhase::Connected);
    until(&view, cx, "running", running);
    assert_eq!(server.typed(), "cd /x\r");
    view.read_with(cx, |v, cx| {
        assert!(v.shown_term().is_some());
        // No SSH connection: nothing to lend, forward over, or watch.
        assert!(v.conn.is_none() && v.ssh_conn.is_none());
        assert!(v.live_ssh_connection().is_none());
        assert!(v.forwards_backend().is_none());
        assert!(v.share_conn_id().is_none());
        assert!(v._metrics.is_none());
        let mat = AuthMaterial::default();
        assert!(
            v.active_lease_for_split(&v.start.opts, &mat, true)
                .is_none()
        );
        assert!(
            v.active_lease_for_files(&v.start.opts, &mat, true)
                .is_none()
        );
        assert!(v.files_available(), "Files go over SSH of their own");
        assert_eq!(v.resilient_kind(), Some(Kind::Mosh));
        assert_eq!(v.no_forwards_reason(), Some("not in a Mosh session"));
        assert_eq!(v.flight_peer_ip().as_deref(), Some("192.0.2.7"));
        let term = v.term.as_ref().unwrap().read(cx);
        assert!(term.screen_only_for_test());
        assert!(term.inband_control().is_none(), "no file protocol in Mosh");
    });
}

#[gpui::test]
fn an_end_before_any_answer_is_a_failed_start_with_two_ways_on(cx: &mut TestAppContext) {
    let (view, cx) = open(cx, start(Kind::Mosh));
    let server = attach(&view, cx, Kind::Mosh, Some("x\r"));
    server.end(CoreEnd::Faulted {
        fault: Fault::TimedOut,
        why: "nothing came".into(),
    });
    until(&view, cx, "failed", |v| matches!(v.state, State::Failed(_)));
    view.read_with(cx, |v, _| {
        let State::Failed(reason) = &v.state else {
            unreachable!()
        };
        assert!(reason.headline().contains("no answer on UDP"), "{reason:?}");
        assert!(v.term.is_none());
        assert!(v.link.is_none(), "fail_start must clear stale Link");
        assert!(v.resilient_kind().is_none());
        assert!(v.flight_peer_ip().is_none());
        assert_eq!(
            v.with_banner(|m| (m.try_again, m.plain_ssh)),
            Some((true, true))
        );
        assert!(!v.auto_reconnect.is_counting_down());
    });
    assert_eq!(server.typed(), "");
}

#[gpui::test]
fn a_long_wait_for_the_first_answer_is_said_and_can_be_left(cx: &mut TestAppContext) {
    let (view, cx) = open(cx, start(Kind::Mosh));
    let server = attach(&view, cx, Kind::Mosh, Some("x\r"));
    assert!(view.read_with(cx, |v, _| v._link_tick.is_some()));
    assert!(view.read_with(cx, |v, _| v.unanswered_so_far(Instant::now()).is_none()));
    let late = Instant::now() + Duration::from_secs(11);
    view.read_with(cx, |v, _| {
        let why = v.unanswered_so_far(late).expect("said after ten seconds");
        assert!(why.headline().contains("no answer on UDP"));
    });
    view.update_in(cx, |v, window, cx| {
        v.retry_unanswered(true, window, cx);
        v.cancel_connect_for_test();
    });
    cx.run_until_parked();
    assert!(server.seen.closed.load(Ordering::SeqCst));
    assert!(view.read_with(cx, |v, _| v.wants_plain_reconnect()));
    // The client giving up afterwards changes nothing.
    server.end(CoreEnd::Failed("the server never answered".into()));
    cx.run_until_parked();
    view.read_with(cx, |v, _| {
        assert!(v.link.is_none() && v.unanswered_so_far(late).is_none());
    });
    assert_eq!(server.typed(), "");
}

#[gpui::test]
fn a_late_answer_still_starts_the_session(cx: &mut TestAppContext) {
    let (view, cx) = open(cx, start(Kind::Mosh));
    let server = attach(&view, cx, Kind::Mosh, None);
    let late = Instant::now() + Duration::from_secs(11);
    server.link(LinkPhase::Connected);
    until(&view, cx, "running", running);
    assert!(view.read_with(cx, |v, _| v.unanswered_so_far(late).is_none()));
}

#[gpui::test]
fn a_lost_link_is_said_and_the_session_stays(cx: &mut TestAppContext) {
    let (view, cx) = open(cx, start(Kind::Mosh));
    let server = attach(&view, cx, Kind::Mosh, None);
    server.link(LinkPhase::Connected);
    until(&view, cx, "running", running);
    server.link(LinkPhase::NoContact {
        since: Instant::now(),
    });
    until(&view, cx, "no contact", |v| v._link_tick.is_some());
    assert!(view.read_with(cx, |v, _| running(v)));
    server.link(LinkPhase::Connected);
    until(&view, cx, "back", |v| v._link_tick.is_none());
    // The server says the session is over: a clean end for Mosh, which has no exit status.
    server.end(CoreEnd::ClosedByRemote);
    until(&view, cx, "closed", |v| matches!(v.state, State::Closed));
}

#[gpui::test]
fn an_ended_eternal_terminal_session_stays_and_is_not_retried(cx: &mut TestAppContext) {
    let (view, cx) = open(cx, start(Kind::Et));
    let server = attach(&view, cx, Kind::Et, None);
    server.link(LinkPhase::Connected);
    until(&view, cx, "running", running);
    server.end(CoreEnd::Failed("the key was refused".into()));
    until(&view, cx, "ended", |v| matches!(v.state, State::Ended(_)));
    view.read_with(cx, |v, _| {
        let r = v.reason().unwrap();
        assert_eq!(r.headline(), "The Eternal Terminal session ended.");
        assert!(!v.auto_reconnect.is_counting_down());
        assert!(v.term.is_some(), "its text stays");
    });
}

#[gpui::test]
fn forwards_are_offered_in_a_plain_ssh_tab(cx: &mut TestAppContext) {
    let mut s = start(Kind::Mosh);
    s.opts.forwards = vec![nekoterm_core::ssh::ForwardSpec::Local {
        bind_host: None,
        bind_port: 0,
        dest_host: "db".into(),
        dest_port: 5432,
    }];
    let (view, cx) = open(cx, s);
    let server = attach(&view, cx, Kind::Mosh, None);
    assert!(view.read_with(cx, |v, _| !v.forwards_offer));
    server.link(LinkPhase::Connected);
    until(&view, cx, "offer", |v| v.forwards_offer);
    view.read_with(cx, |v, _| {
        let plain = v.plain_start();
        assert!(plain.resilient.is_none() && plain.plain);
        assert_eq!(plain.opts.forwards.len(), 1);
    });
}

#[gpui::test]
fn plain_ssh_chosen_once_holds_for_later_attempts(cx: &mut TestAppContext) {
    let (view, cx) = open(cx, start(Kind::Mosh));
    view.update_in(cx, |v, window, cx| {
        v.set_state(State::Failed(Reason::Session {
            headline: "x".into(),
            explain: Vec::new(),
            server: None,
        }));
        v.connect_plain(window, cx);
    });
    // Before restart commits (e.g. while unlock is pending or if cancelled), the banner and transport
    // stay intact and a normal manual reconnect clears the pending plain request.
    view.read_with(cx, |v, _| {
        assert!(v.wants_plain_reconnect());
        assert!(!v.is_plain_override());
        assert!(v.start.resilient.is_some());
        assert_eq!(
            v.with_banner(|m| (m.try_again, m.plain_ssh)),
            Some((true, true))
        );
    });
    view.update(cx, |v, cx| v.on_manual_reconnect(cx));
    view.read_with(cx, |v, _| {
        assert!(!v.wants_plain_reconnect());
        assert!(v.start.resilient.is_some());
    });
    // Once chosen and committed via restart, plain SSH holds across later bookmark restarts.
    view.update_in(cx, |v, window, cx| {
        v.connect_plain(window, cx);
        let mut s = start(Kind::Mosh);
        s.plain = true;
        s.resilient = None;
        v.restart(s, SavedSecrets::default(), window, cx);
        v.cancel_connect_for_test();
    });
    // The root plans the bookmark again, which still names Mosh.
    view.update_in(cx, |v, window, cx| {
        v.restart(start(Kind::Mosh), SavedSecrets::default(), window, cx);
        v.cancel_connect_for_test();
    });
    view.read_with(cx, |v, _| {
        assert!(v.start.resilient.is_none());
        assert!(v.is_plain_override());
        assert_eq!(v.wanted_kind(), None);
    });
}

#[gpui::test]
fn an_earlier_session_cannot_touch_the_next_attempt(cx: &mut TestAppContext) {
    let (view, cx) = open(cx, start(Kind::Mosh));
    let old = attach(&view, cx, Kind::Mosh, Some("old\r"));
    old.link(LinkPhase::Connected);
    until(&view, cx, "running", running);
    view.update_in(cx, |v, window, cx| {
        v.mark_reconnect();
        v.restart_same(SavedSecrets::default(), window, cx);
        v.cancel_connect_for_test();
    });
    assert!(
        old.seen.closed.load(Ordering::SeqCst),
        "the old one is closed"
    );
    let new = attach(&view, cx, Kind::Mosh, None);
    old.end(CoreEnd::ClosedByRemote);
    old.link(LinkPhase::Connected);
    std::thread::sleep(Duration::from_millis(100));
    cx.run_until_parked();
    view.read_with(cx, |v, _| {
        assert!(matches!(v.state, State::Connecting), "{:?}", v.state);
    });
    new.link(LinkPhase::Connected);
    until(&view, cx, "running", running);
}

#[gpui::test]
fn cancelling_the_wait_closes_the_session(cx: &mut TestAppContext) {
    let (view, cx) = open(cx, start(Kind::Et));
    let server = attach(&view, cx, Kind::Et, None);
    view.update(cx, |v, cx| v.cancel_connect(cx));
    cx.run_until_parked();
    assert!(server.seen.closed.load(Ordering::SeqCst));
    view.read_with(cx, |v, _| {
        assert!(v.term.is_none() && v.link.is_none());
        assert!(v._link_tick.is_none());
        assert!(matches!(v.state, State::Failed(Reason::Cancelled)));
    });
}

#[gpui::test]
fn a_waiting_resilient_tab_hides_its_terminal_from_callers(cx: &mut TestAppContext) {
    let (view, cx) = open(cx, start(Kind::Mosh));
    let server = attach(&view, cx, Kind::Mosh, None);
    view.read_with(cx, |v, _| {
        assert!(
            v.term.is_some(),
            "internal terminal exists to receive link events"
        );
        assert!(v.shown_term().is_none());
        assert!(
            v.terminal_view().is_none(),
            "callers must not reach the unshown terminal before first contact"
        );
    });
    server.link(LinkPhase::Connected);
    until(&view, cx, "running", running);
    view.read_with(cx, |v, _| {
        assert!(v.terminal_view().is_some());
    });
}

#[gpui::test]
fn cancelling_a_waiting_mosh_tab_stops_the_link_tick(cx: &mut TestAppContext) {
    let (view, cx) = open(cx, start(Kind::Mosh));
    let _server = attach(&view, cx, Kind::Mosh, None);
    assert!(view.read_with(cx, |v, _| v._link_tick.is_some()));
    view.update(cx, |v, cx| v.cancel_connect(cx));
    cx.run_until_parked();
    view.read_with(cx, |v, _| {
        assert!(v._link_tick.is_none());
        assert!(v.link.is_none());
    });
}

#[gpui::test]
fn the_no_answer_and_no_contact_strips_render_visibly_and_do_not_overlap_the_terminal(
    cx: &mut TestAppContext,
) {
    let (view, cx) = open(cx, start(Kind::Mosh));
    let server = attach(&view, cx, Kind::Mosh, None);
    let draw = |cx: &mut VisualTestContext| {
        cx.update(|w, _| w.refresh());
        cx.run_until_parked();
    };
    cx.simulate_resize(gpui::size(px(800.0), px(400.0)));
    draw(cx);
    assert!(
        cx.debug_bounds("link-unanswered").is_none(),
        "no-answer strip must stay hidden before ten seconds"
    );

    // Backdate the start of the wait past NO_ANSWER_AFTER and re-render.
    view.update(cx, |v, cx| {
        if let Some(l) = v.link.as_mut() {
            l.phase = LinkPhase::AwaitingFirstContact {
                since: Instant::now() - Duration::from_secs(11),
            };
        }
        cx.notify();
    });
    draw(cx);
    let win = cx.debug_bounds("ssh-view").expect("ssh-view laid out");
    let unanswered = cx
        .debug_bounds("link-unanswered")
        .expect("no-answer strip rendered");
    let try_again = cx
        .debug_bounds("link-try-again")
        .expect("Try again button rendered");
    let plain = cx
        .debug_bounds("link-plain-ssh")
        .expect("Connect with plain SSH button rendered");
    assert!(
        unanswered.origin.y >= win.origin.y
            && unanswered.bottom() <= win.bottom()
            && unanswered.size.height > px(0.0),
        "no-answer strip must lie inside the window: strip={unanswered:?}, win={win:?}"
    );
    assert!(
        try_again.size.width > px(0.0) && plain.size.width > px(0.0),
        "both recovery buttons must have positive size"
    );

    // Connect, then enter NoContact: the status strip must sit above the terminal without covering row 1.
    server.link(LinkPhase::Connected);
    until(&view, cx, "running", running);
    server.link(LinkPhase::NoContact {
        since: Instant::now() - Duration::from_secs(12),
    });
    until(&view, cx, "no contact", |v| v._link_tick.is_some());
    draw(cx);
    let status = cx
        .debug_bounds("link-status")
        .expect("no-contact status strip rendered");
    let term = cx
        .debug_bounds("ssh-term-body")
        .expect("terminal rendered below strip");
    assert!(
        status.size.height > px(0.0) && status.origin.y >= win.origin.y,
        "status strip must be visible at top: status={status:?}, win={win:?}"
    );
    assert!(
        term.origin.y >= status.bottom(),
        "status strip must not overlap the terminal's first row: status={status:?}, term={term:?}"
    );
}
