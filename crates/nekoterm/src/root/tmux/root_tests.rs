//! Root-level tests of the tmux tab rows: a real `Root` in a test window, a gateway pane whose
//! session records what is written to it, and tmux's wire protocol fed through the adapter message
//! the stream adapter would send.

use super::*;
use crate::session::{Connected, EventSource, Session, SessionEvent};
use gpui::{Entity, TestAppContext, VisualTestContext, px, size};
use nekoterm_core::tmux_cc::tmux_layout_checksum;
use std::sync::Mutex;

/// A gateway session that keeps what is written to it.
struct RecordingSession(Arc<Mutex<Vec<u8>>>);

impl Session for RecordingSession {
    fn write(&self, data: &[u8]) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend_from_slice(data);
    }
    fn resize(&self, _cols: u16, _rows: u16) {}
    fn close(&self) {}
}

struct NoEvents(std::sync::mpsc::Receiver<SessionEvent>);

impl EventSource for NoEvents {
    fn recv(&mut self) -> Option<SessionEvent> {
        self.0.recv().ok()
    }
}

/// A gateway tab and what was written to it.
pub(super) struct Gateway {
    pub id: PaneId,
    pub tab_id: u64,
    pub written: Arc<Mutex<Vec<u8>>>,
    _events: std::sync::mpsc::Sender<SessionEvent>,
}

impl Gateway {
    /// Everything written to the gateway so far, as text.
    pub fn text(&self) -> String {
        String::from_utf8_lossy(
            &self
                .written
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
        .into_owned()
    }

    pub fn count(&self, needle: &str) -> usize {
        self.text().matches(needle).count()
    }
}

pub(super) fn layout(body: &str) -> String {
    format!("{:04x},{body}", tmux_layout_checksum(body))
}

/// A tab that is a plain (non-tmux) pane.
pub(super) fn add_plain_tab(
    r: &mut Root,
    title: &str,
    window: &mut Window,
    cx: &mut Context<Root>,
) -> (PaneId, u64) {
    let (tx, rx) = std::sync::mpsc::channel();
    // The sender must outlive the pane or its reader ends at once; leak it for the test's length.
    std::mem::forget(tx);
    let term = cx.new(|cx| {
        TerminalView::from_connected_with(
            Default::default(),
            Arc::new(crate::theme::Theme::default()),
            title.into(),
            Connected {
                session: Arc::new(RecordingSession(Arc::default())),
                events: Box::new(NoEvents(rx)),
            },
            None,
            80,
            24,
            cx,
        )
    });
    let id = PaneId::alloc();
    let sub = cx.subscribe(&term, |_, _, _, _| {});
    assert!(r.push_tab(
        id,
        Pane::Local(term),
        title.into(),
        None,
        Default::default(),
        Default::default(),
        None,
        sub,
        Placement::NewTab,
        window,
        cx,
    ));
    let tab_id = r.ws.tabs[r.ws.active].id;
    (id, tab_id)
}

/// A tab whose pane records what is written to it (the gateway of a tmux session).
pub(super) fn add_gateway_tab(
    r: &mut Root,
    title: &str,
    window: &mut Window,
    cx: &mut Context<Root>,
) -> Gateway {
    let written: Arc<Mutex<Vec<u8>>> = Arc::default();
    let (tx, rx) = std::sync::mpsc::channel();
    let term = cx.new(|cx| {
        TerminalView::from_connected_with(
            Default::default(),
            Arc::new(crate::theme::Theme::default()),
            title.into(),
            Connected {
                session: Arc::new(RecordingSession(written.clone())),
                events: Box::new(NoEvents(rx)),
            },
            None,
            80,
            24,
            cx,
        )
    });
    let id = PaneId::alloc();
    let sub = cx.subscribe(&term, |_, _, _, _| {});
    assert!(r.push_tab(
        id,
        Pane::Local(term),
        title.into(),
        None,
        Default::default(),
        Default::default(),
        None,
        sub,
        Placement::NewTab,
        window,
        cx,
    ));
    let tab_id = r.ws.tabs[r.ws.active].id;
    Gateway {
        id,
        tab_id,
        written,
        _events: tx,
    }
}

pub(super) fn feed(
    r: &mut Root,
    gw: &Gateway,
    wire: &str,
    window: &mut Window,
    cx: &mut Context<Root>,
) {
    r.on_tmux_adapter_msg(
        gw.id,
        TmuxAdapterMsg::WireBytes(bytes::Bytes::from(wire.to_owned())),
        window,
        cx,
    );
}

/// Attach `gw` to session `$0 work`; its first window is `@1` (current), at index 0.
pub(super) fn attach(r: &mut Root, gw: &Gateway, window: &mut Window, cx: &mut Context<Root>) {
    feed(r, gw, "\x1bP1000p", window, cx);
    let lay = layout("80x24,0,0,1");
    feed(
        r,
        gw,
        &format!(
            "%begin 1 1 0\n%end 1 1 0\n%session-changed $0 work\n%begin 2 2 1\n%end 2 2 1\n%begin 3 3 1\n@1 1 0 {lay} one\n%end 3 3 1\n"
        ),
        window,
        cx,
    );
}

/// tmux announces a further window `@n` (index `n - 1`) whose only pane is `%n`.
pub(super) fn add_tmux_window(
    r: &mut Root,
    gw: &Gateway,
    n: u64,
    window: &mut Window,
    cx: &mut Context<Root>,
) {
    let lay = layout(&format!("80x24,0,0,{n}"));
    feed(
        r,
        gw,
        &format!("%window-add @{n}\n%layout-change @{n} {lay} {lay} -\n"),
        window,
        cx,
    );
}

pub(super) fn active_id(r: &Root) -> u64 {
    r.ws.tabs[r.ws.active].id
}

pub(super) fn test_root(cx: &mut TestAppContext) -> (Entity<Root>, &mut VisualTestContext) {
    let (root, cx) = cx.add_window_view(Root::new_ready_for_test);
    cx.simulate_resize(size(px(1200.0), px(700.0)));
    cx.run_until_parked();
    (root, cx)
}

#[gpui::test]
fn closing_a_plain_tab_between_windows_shows_its_main_row_neighbour(cx: &mut TestAppContext) {
    let (root, cx) = test_root(cx);
    root.update_in(cx, |r, window, cx| {
        // Workspace [G, w1, A, w2, B]: G the gateway, w1 and w2 its windows.
        let g = add_gateway_tab(r, "g", window, cx);
        attach(r, &g, window, cx);
        let (_, a) = add_plain_tab(r, "a", window, cx);
        add_tmux_window(r, &g, 2, window, cx);
        let (_, b) = add_plain_tab(r, "b", window, cx);
        let ids: Vec<u64> = r.ws.tabs.iter().map(|t| t.id).collect();
        assert_eq!(ids.len(), 5, "{ids:?}");
        assert_eq!(r.main_row_tab_ids(), vec![g.tab_id, a, b]);
        let a_idx = r.ws.tab_index_by_id(a).expect("a");
        r.select(a_idx, window, cx);
        r.close_tab(a_idx, window, cx);
        assert_eq!(
            active_id(r),
            b,
            "the main-row neighbour, not a hidden window"
        );
    });
}

#[gpui::test]
fn close_others_on_a_session_entry_keeps_the_window_shown(cx: &mut TestAppContext) {
    let (root, cx) = test_root(cx);
    root.update_in(cx, |r, window, cx| {
        Arc::make_mut(&mut r.settings).confirm_on_close = false;
        let (_, a) = add_plain_tab(r, "a", window, cx);
        let g = add_gateway_tab(r, "g", window, cx);
        attach(r, &g, window, cx);
        add_tmux_window(r, &g, 2, window, cx);
        // Window @2's tab is shown (the person picked it).
        let w2 = r.tmux_sessions(&[])[0].windows[1].tab_id;
        r.select_tmux_tab(w2, window, cx);
        assert_eq!(active_id(r), w2);
        r.request_close_tabs(g.tab_id, vec![a], "Close other tabs", window, cx);
        assert!(r.ws.tab_index_by_id(a).is_none(), "the other tab closed");
        assert_eq!(active_id(r), w2, "the session's shown window stays shown");
        assert_eq!(r.tmux_last_window.get(&g.tab_id), Some(&w2));
    });
}

#[gpui::test]
fn a_session_alone_is_the_only_tab_for_tear_off(cx: &mut TestAppContext) {
    let (root, cx) = test_root(cx);
    root.update_in(cx, |r, window, cx| {
        let g = add_gateway_tab(r, "g", window, cx);
        attach(r, &g, window, cx);
        add_tmux_window(r, &g, 2, window, cx);
        assert_eq!(r.ws.tabs.len(), 3, "gateway and two windows");
        assert_eq!(r.main_row_tab_ids(), vec![g.tab_id]);
        assert!(
            !r.can_tear_off_tab(g.tab_id),
            "one main-row entry is the only tab"
        );
        add_plain_tab(r, "p", window, cx);
        assert!(r.can_tear_off_tab(g.tab_id));
    });
}

#[gpui::test]
fn detaching_shows_the_notices_the_gateway_had_not_shown_yet(cx: &mut TestAppContext) {
    let (root, cx) = test_root(cx);
    root.update_in(cx, |r, window, cx| {
        let g = add_gateway_tab(r, "g", window, cx);
        attach(r, &g, window, cx);
        // Input too big for tmux's queue is dropped, and that is a notice the controller keeps
        // until somebody shows it.
        let virtual_pane = *r.tmux_virtual_panes.keys().next().expect("a virtual pane");
        let term =
            r.ws.pane(virtual_pane)
                .and_then(|ps| ps.view.terminal(cx))
                .expect("terminal");
        term.read(cx)
            .send(&vec![b'x'; crate::tmux_ui::MAX_PENDING_INPUT_BYTES + 1]);
        let _ = r
            .tmux_gateways
            .get_mut(&g.id)
            .expect("gateway")
            .controller
            .drain_pane_cmds();
        assert!(r.toasts.read(cx).items().is_empty());
        r.detach_tmux_gateway(g.id, window, cx);
        let shown: Vec<String> = r
            .toasts
            .read(cx)
            .items()
            .iter()
            .map(|t| t.text.clone())
            .collect();
        assert!(
            shown.iter().any(|t| t.contains("dropped")),
            "toasts after detach: {shown:?}"
        );
    });
}

#[gpui::test]
fn panes_of_a_session_are_sized_for_the_second_row_in_the_frame_it_appears(
    cx: &mut TestAppContext,
) {
    let (root, cx) = test_root(cx);
    // A plain tab was shown: the tiled area was measured with no second row.
    root.update_in(cx, |r, window, cx| {
        add_plain_tab(r, "plain", window, cx);
    });
    cx.run_until_parked();
    let before = root
        .read_with(cx, |r, _| r.measured_for_test())
        .expect("measured");
    let used = root.update_in(cx, |r, window, cx| {
        let g = add_gateway_tab(r, "g", window, cx);
        attach(r, &g, window, cx);
        assert!(
            r.tmux_row_height() > 0.0,
            "the session's second row is drawn now"
        );
        r.tile_box(window).h
    });
    cx.run_until_parked();
    let after = root
        .read_with(cx, |r, _| r.measured_for_test())
        .expect("measured");
    assert!(
        before.h - after.h > crate::ui::tabs::TMUX_ROW_HEIGHT - 1.0,
        "the second row took its height from the area ({} then {})",
        before.h,
        after.h
    );
    assert!(
        (used - after.h).abs() < 1.0,
        "sized for {used} in the frame the row appeared, painted at {}",
        after.h
    );
}

#[gpui::test]
fn a_name_the_person_gave_a_session_entry_shows_in_the_row_and_the_picker(
    cx: &mut TestAppContext,
) {
    let (root, cx) = test_root(cx);
    root.update_in(cx, |r, window, cx| {
        let g = add_gateway_tab(r, "g", window, cx);
        attach(r, &g, window, cx);
        let main_title = |r: &Root, cx: &gpui::App| {
            let specs = r.tab_specs(cx);
            let rows = r.tmux_rows_for(&specs);
            let sessions = r.tmux_sessions(&specs);
            let (main, _, _) = r.main_row_specs(&specs, &rows, &sessions);
            main[0].title.clone()
        };
        let picker_title = |r: &Root, cx: &gpui::App| {
            let (specs, _) = r.picker_specs(cx);
            specs
                .iter()
                .find(|s| s.id == g.tab_id)
                .map(|s| s.title.clone())
                .expect("gateway in the picker")
        };
        let automatic = main_title(r, cx);
        assert!(automatic.starts_with("work \u{b7} "), "{automatic}");
        assert_eq!(picker_title(r, cx), automatic);
        assert!(r.ws.set_tab_name(g.tab_id, Some("deploys".into())));
        assert_eq!(main_title(r, cx), "deploys");
        assert_eq!(picker_title(r, cx), "deploys");
        // Back to the automatic name: the session's title again.
        assert!(r.ws.set_tab_name(g.tab_id, None));
        assert_eq!(main_title(r, cx), automatic);
    });
}
