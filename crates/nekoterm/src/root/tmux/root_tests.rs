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
    let tab_id = r.ws.tab_index_of(id).map(|i| r.ws.tabs[i].id).expect("tab");
    (id, tab_id)
}

/// A tab whose pane records what is written to it (the gateway of a tmux session).
pub(super) fn add_gateway_tab(
    r: &mut Root,
    title: &str,
    window: &mut Window,
    cx: &mut Context<Root>,
) -> Gateway {
    add_gateway_at(r, title, Placement::NewTab, window, cx)
}

/// A gateway pane placed as `at` (a split of another gateway's tab, for instance).
pub(super) fn add_gateway_at(
    r: &mut Root,
    title: &str,
    at: Placement,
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
        at,
        window,
        cx,
    ));
    let tab_id = r.ws.tab_index_of(id).map(|i| r.ws.tabs[i].id).expect("tab");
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
    attach_named(r, gw, "work", window, cx);
}

pub(super) fn attach_named(
    r: &mut Root,
    gw: &Gateway,
    session: &str,
    window: &mut Window,
    cx: &mut Context<Root>,
) {
    feed(r, gw, "\x1bP1000p", window, cx);
    let lay = layout("80x24,0,0,1");
    feed(
        r,
        gw,
        &format!(
            "%begin 1 1 0\n%end 1 1 0\n%session-changed $0 {session}\n%begin 2 2 1\n%end 2 2 1\n%begin 3 3 1\n@1 1 0 {lay} one\n%end 3 3 1\n"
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
        // Tearing it off says so, not that tmux must be detached first.
        r.tear_off_tab_by_id(g.tab_id, window, cx);
        assert!(
            r.toasts
                .read(cx)
                .items()
                .iter()
                .any(|t| t.text.contains("only tab")),
            "the session counts once"
        );
        let (_, p) = add_plain_tab(r, "p", window, cx);
        assert!(r.can_tear_off_tab(p), "two main-row entries");
        // The session's own tab stays until tmux is detached (`tab_move_refusal`).
        assert!(!r.can_tear_off_tab(g.tab_id));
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
        let virtual_pane =
            r.ws.tabs
                .iter()
                .flat_map(|t| t.all_panes())
                .find(|&p| r.is_tmux_pane(p))
                .expect("a virtual pane");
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
        r.detach_tmux_gateway(g.id, TmuxEnd::Detached, window, cx);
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
fn a_name_the_person_gave_a_session_entry_shows_in_the_row_and_the_picker(cx: &mut TestAppContext) {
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
            let (specs, _, _) = r.picker_list(cx);
            specs
                .iter()
                .find(|s| s.id == g.tab_id)
                .map(|s| s.title.clone())
                .expect("gateway in the picker")
        };
        let automatic = main_title(r, cx);
        assert_eq!(automatic, "tmux@g");
        assert_eq!(picker_title(r, cx), automatic);
        assert!(r.ws.set_tab_name(g.tab_id, Some("deploys".into())));
        assert_eq!(main_title(r, cx), "deploys (tmux@g)");
        assert_eq!(picker_title(r, cx), "deploys (tmux@g)");
        // Back to the automatic name: the session's title again.
        assert!(r.ws.set_tab_name(g.tab_id, None));
        assert_eq!(main_title(r, cx), automatic);
    });
}

/// Audit 3 item 8: every list that numbers or counts tabs is the main row's.
#[gpui::test]
fn the_picker_the_palette_numbers_and_the_widgets_count_use_the_main_row(cx: &mut TestAppContext) {
    let (root, cx) = test_root(cx);
    root.update_in(cx, |r, window, cx| {
        // Workspace [a, G, w1, w2, b]: the row is [a, G, b].
        let (_, a) = add_plain_tab(r, "a", window, cx);
        let g = add_gateway_tab(r, "g", window, cx);
        attach(r, &g, window, cx);
        add_tmux_window(r, &g, 2, window, cx);
        let (_, b) = add_plain_tab(r, "b", window, cx);
        let main = r.main_row_tab_ids();
        assert_eq!(main, vec![a, g.tab_id, b]);
        // The picker: the same entries as the strip, numbered by place.
        let (specs, _, numbers) = r.picker_list(cx);
        assert_eq!(
            specs.iter().map(|s| s.id).collect::<Vec<_>>(),
            main,
            "no window in the picker"
        );
        assert_eq!(numbers, vec![Some(1), Some(2), Some(3)]);
        // The palette: b is number 3 (its main-row place), not 5 (its workspace place); a window
        // has none.
        let (all, nums) = r.picker_specs(cx);
        let num_of = |id: u64| {
            let i = all.iter().position(|s| s.id == id).expect("listed");
            nums[i]
        };
        assert_eq!(num_of(b), Some(3));
        for w in r.tmux_window_tabs() {
            assert_eq!(num_of(w.0), None);
        }
        // The widgets panel counts the row, and a window added to the session changes neither
        // the tab count nor the pane counts (its mirrored panes are not local shells).
        let before = r.fleet_summary_for_test(cx);
        assert_eq!(before.tabs, 3);
        assert!(mirrored_panes(r) > 0);
        add_tmux_window(r, &g, 3, window, cx);
        let after = r.fleet_summary_for_test(cx);
        assert_eq!(after.tabs, 3);
        assert_eq!(
            (after.local_panes, after.ssh_panes),
            (before.local_panes, before.ssh_panes)
        );
    });
}

fn mirrored_panes(r: &Root) -> usize {
    r.ws.panes().filter(|(id, _)| r.is_tmux_pane(*id)).count()
}

/// Audit 3 item 8 (U9): the window's name in the Move-to-window menu is the tab bar's name of the
/// active entry, a session's title, not the name of its active tmux window.
#[gpui::test]
fn the_window_is_named_after_the_main_row_entry_not_the_tmux_window(cx: &mut TestAppContext) {
    let (root, cx) = test_root(cx);
    root.update_in(cx, |r, window, cx| {
        let g = add_gateway_tab(r, "g", window, cx);
        attach(r, &g, window, cx);
        add_tmux_window(r, &g, 2, window, cx);
        let idx = r.ws.tab_index_by_id(tab_of(r, 2)).expect("window tab");
        r.select(idx, window, cx);
        let (specs, active, _) = r.picker_list(cx);
        assert_eq!(specs[active].id, g.tab_id);
        assert_eq!(specs[active].title, "tmux@g");
        let titles: Vec<String> = specs.iter().map(|s| s.title.clone()).collect();
        assert_eq!(
            crate::root::tab_menu::window_meta_title(&titles, active),
            "tmux@g"
        );
    });
}

fn tab_of(r: &Root, window_n: u64) -> u64 {
    // The tab of the virtual window `@window_n` of the only attached gateway.
    r.tmux_window_tabs()
        .into_iter()
        .find(|&(_, _, w)| w == TmuxWindowId(window_n))
        .map(|(t, _, _)| t)
        .expect("window tab")
}

#[gpui::test]
fn close_others_from_a_plain_tab_detaches_the_session_and_kills_nothing(cx: &mut TestAppContext) {
    let (root, cx) = test_root(cx);
    root.update_in(cx, |r, window, cx| {
        Arc::make_mut(&mut r.settings).confirm_on_close = false;
        let (_, p) = add_plain_tab(r, "p", window, cx);
        let g = add_gateway_tab(r, "g", window, cx);
        attach(r, &g, window, cx);
        add_tmux_window(r, &g, 2, window, cx);
        assert_eq!(r.ws.tabs.len(), 4);
        r.select(r.ws.tab_index_by_id(p).expect("p"), window, cx);
        let targets = r
            .main_row_tab_ids()
            .into_iter()
            .filter(|&t| t != p)
            .collect();
        r.request_close_tabs(p, targets, "Close other tabs", window, cx);
        // The session's entry is one tab: it closes as a whole. The gateway is detached (the tmux
        // session lives on) and its windows are dropped locally; no window or pane is killed.
        assert_eq!(r.ws.tabs.len(), 1);
        assert_eq!(active_id(r), p);
        assert!(r.tmux_gateways.is_empty());
        assert!(r.tmux_window_tabs().is_empty());
        let wire = g.text();
        assert_eq!(g.count("detach-client"), 1, "{wire}");
        assert_eq!(g.count("kill-pane") + g.count("kill-window"), 0, "{wire}");
    });
}

#[gpui::test]
fn the_keyboard_move_takes_a_session_entry_past_its_neighbour(cx: &mut TestAppContext) {
    use crate::actions::{Action, TabMove};
    let (root, cx) = test_root(cx);
    root.update_in(cx, |r, window, cx| {
        let (_, a) = add_plain_tab(r, "a", window, cx);
        let g = add_gateway_tab(r, "g", window, cx);
        attach(r, &g, window, cx);
        add_tmux_window(r, &g, 2, window, cx);
        let (_, b) = add_plain_tab(r, "b", window, cx);
        let w2 = tab_of(r, 2);
        r.select_tmux_tab(w2, window, cx);
        assert_eq!(r.main_row_tab_ids(), vec![a, g.tab_id, b]);
        r.run_action(
            Action::MoveTab {
                direction: TabMove::Right,
            },
            window,
            cx,
        );
        assert_eq!(r.main_row_tab_ids(), vec![a, b, g.tab_id]);
        assert_eq!(active_id(r), w2, "the window stays shown");
        // At the end: nowhere to go.
        r.run_action(
            Action::MoveTab {
                direction: TabMove::Right,
            },
            window,
            cx,
        );
        assert_eq!(r.main_row_tab_ids(), vec![a, b, g.tab_id]);
        r.run_action(
            Action::MoveTab {
                direction: TabMove::Left,
            },
            window,
            cx,
        );
        assert_eq!(r.main_row_tab_ids(), vec![a, g.tab_id, b]);
        r.run_action(
            Action::MoveTab {
                direction: TabMove::Left,
            },
            window,
            cx,
        );
        assert_eq!(r.main_row_tab_ids(), vec![g.tab_id, a, b]);
        assert_eq!(active_id(r), w2);
        // The windows stayed together with their gateway's entry wherever it went.
        assert_eq!(r.tmux_sessions(&[])[0].windows.len(), 2);
    });
}

#[gpui::test]
fn number_keys_and_cycling_count_main_row_entries_and_land_on_the_session_window(
    cx: &mut TestAppContext,
) {
    use crate::actions::{Action, TabDirection};
    let (root, cx) = test_root(cx);
    root.update_in(cx, |r, window, cx| {
        let (_, a) = add_plain_tab(r, "a", window, cx);
        let g = add_gateway_tab(r, "g", window, cx);
        attach(r, &g, window, cx);
        add_tmux_window(r, &g, 2, window, cx);
        let (_, b) = add_plain_tab(r, "b", window, cx);
        let (w1, w2) = (tab_of(r, 1), tab_of(r, 2));
        // Main row: a, session, b. Attaching showed window @1, so Ctrl+2 is that window.
        r.run_action(Action::SwitchToTab { index: 2 }, window, cx);
        assert_eq!(active_id(r), w1);
        // The Overview is where a session goes before any window of it was shown.
        r.tmux_last_window.remove(&g.tab_id);
        r.run_action(Action::SwitchToTab { index: 1 }, window, cx);
        r.tmux_last_window.remove(&g.tab_id);
        r.run_action(Action::SwitchToTab { index: 2 }, window, cx);
        assert_eq!(active_id(r), g.tab_id);
        r.select_tmux_tab(w2, window, cx);
        r.run_action(Action::SwitchToTab { index: 1 }, window, cx);
        assert_eq!(active_id(r), a);
        r.run_action(Action::SwitchToTab { index: 2 }, window, cx);
        assert_eq!(active_id(r), w2, "the window last shown");
        // Ctrl+3 is `b` (the windows hold no number); Ctrl+4 does not exist.
        r.run_action(Action::SwitchToTab { index: 3 }, window, cx);
        assert_eq!(active_id(r), b);
        r.run_action(Action::SwitchToTab { index: 4 }, window, cx);
        assert_eq!(active_id(r), b);
        // Next and previous step over the whole session.
        r.run_action(
            Action::CycleTab {
                direction: TabDirection::Prev,
            },
            window,
            cx,
        );
        assert_eq!(active_id(r), w2);
        r.run_action(
            Action::CycleTab {
                direction: TabDirection::Prev,
            },
            window,
            cx,
        );
        assert_eq!(active_id(r), a);
        r.run_action(
            Action::CycleTab {
                direction: TabDirection::Prev,
            },
            window,
            cx,
        );
        assert_eq!(active_id(r), b, "wraps");
        r.run_action(
            Action::CycleTab {
                direction: TabDirection::Next,
            },
            window,
            cx,
        );
        assert_eq!(active_id(r), a);
        r.run_action(
            Action::CycleTab {
                direction: TabDirection::Next,
            },
            window,
            cx,
        );
        assert_eq!(active_id(r), w2);
        r.run_action(
            Action::CycleTab {
                direction: TabDirection::Next,
            },
            window,
            cx,
        );
        assert_eq!(active_id(r), b);
    });
}

#[gpui::test]
fn selecting_a_window_asks_tmux_for_it_once_and_only_when_needed(cx: &mut TestAppContext) {
    let (root, cx) = test_root(cx);
    root.update_in(cx, |r, window, cx| {
        let g = add_gateway_tab(r, "g", window, cx);
        attach(r, &g, window, cx);
        add_tmux_window(r, &g, 2, window, cx);
        let (w1, w2) = (tab_of(r, 1), tab_of(r, 2));
        // tmux's current window is @1 (the list said so).
        let none = g.count("select-window");
        r.select_tmux_tab(w2, window, cx);
        assert_eq!(g.count("select-window") - none, 1, "{}", g.text());
        assert!(g.text().contains("select-window -t @2"));
        // Already the current one: nothing is sent.
        let before = g.count("select-window");
        r.select_tmux_tab(w1, window, cx);
        assert_eq!(
            g.count("select-window"),
            before,
            "@1 is tmux's current window"
        );
        // The Overview is not a window: nothing is sent.
        r.select_tmux_tab(g.tab_id, window, cx);
        assert_eq!(g.count("select-window"), before);
        // A window closing while shown: the neighbour is shown and tmux is told nothing.
        r.select_tmux_tab(w2, window, cx);
        let before = g.count("select-window");
        feed(r, &g, "%window-close @2\n", window, cx);
        assert_eq!(active_id(r), w1);
        assert_eq!(g.count("select-window"), before, "teardown sends nothing");
    });
}

#[gpui::test]
fn no_select_window_while_tmuxs_current_window_is_unknown(cx: &mut TestAppContext) {
    let (root, cx) = test_root(cx);
    root.update_in(cx, |r, window, cx| {
        let g = add_gateway_tab(r, "g", window, cx);
        feed(r, &g, "\x1bP1000p", window, cx);
        // Windows come by layout alone, none marked current, and the list is not answered yet.
        let (l1, l2) = (layout("80x24,0,0,1"), layout("80x24,0,0,2"));
        feed(
            r,
            &g,
            &format!(
                "%begin 1 1 0\n%end 1 1 0\n%session-changed $0 work\n%window-add @1\n%layout-change @1 {l1} {l1} -\n%window-add @2\n%layout-change @2 {l2} {l2} -\n"
            ),
            window,
            cx,
        );
        let w2 = tab_of(r, 2);
        r.select_tmux_tab(w2, window, cx);
        assert_eq!(active_id(r), w2);
        assert_eq!(g.count("select-window"), 0, "{}", g.text());
    });
}

#[gpui::test]
fn the_first_attached_gateway_of_a_tab_owns_its_entry(cx: &mut TestAppContext) {
    for first_is_upper in [true, false] {
        let (root, cx) = test_root(cx);
        root.update_in(cx, |r, window, cx| {
            let upper = add_gateway_tab(r, "upper", window, cx);
            let lower = add_gateway_at(
                r,
                "lower",
                Placement::Split {
                    target: upper.id,
                    axis: Axis::Vertical,
                },
                window,
                cx,
            );
            assert_eq!(upper.tab_id, lower.tab_id, "two gateways in one tab");
            let (first, second) = if first_is_upper {
                (&upper, &lower)
            } else {
                (&lower, &upper)
            };
            attach_named(r, first, "first", window, cx);
            attach_named(r, second, "second", window, cx);
            let sessions = r.tmux_sessions(&[]);
            assert_eq!(sessions.len(), 1);
            assert_eq!(sessions[0].gateway_pane, first.id);
            let first_host = if first_is_upper { "upper" } else { "lower" };
            assert_eq!(sessions[0].title, format!("tmux@{first_host}"));
            // The later gateway's window stays an ordinary tab of the main row.
            let main = r.main_row_tab_ids();
            let second_window = r
                .tmux_window_tabs()
                .into_iter()
                .find(|&(_, gw, _)| gw == second.id)
                .map(|(t, _, _)| t)
                .expect("second window");
            assert!(main.contains(&second_window), "{main:?}");
            let first_window = r
                .tmux_window_tabs()
                .into_iter()
                .find(|&(_, gw, _)| gw == first.id)
                .map(|(t, _, _)| t)
                .expect("first window");
            assert!(!main.contains(&first_window), "{main:?}");
        });
    }
}

#[gpui::test]
fn next_and_previous_tmux_window_step_through_the_second_row(cx: &mut TestAppContext) {
    use crate::actions::Action;
    let (root, cx) = test_root(cx);
    root.update_in(cx, |r, window, cx| {
        let (_, a) = add_plain_tab(r, "a", window, cx);
        let g = add_gateway_tab(r, "g", window, cx);
        attach(r, &g, window, cx);
        add_tmux_window(r, &g, 2, window, cx);
        let (w1, w2) = (tab_of(r, 1), tab_of(r, 2));
        // Outside a session nothing happens.
        r.select(r.ws.tab_index_by_id(a).expect("a"), window, cx);
        r.run_action(Action::NextTmuxWindow, window, cx);
        r.run_action(Action::PreviousTmuxWindow, window, cx);
        assert_eq!(active_id(r), a);
        // Overview, window 1, window 2, and around.
        r.select_tmux_tab(g.tab_id, window, cx);
        let mut seen = Vec::new();
        for _ in 0..4 {
            r.run_action(Action::NextTmuxWindow, window, cx);
            seen.push(active_id(r));
        }
        assert_eq!(seen, vec![w1, w2, g.tab_id, w1]);
        let mut seen = Vec::new();
        for _ in 0..3 {
            r.run_action(Action::PreviousTmuxWindow, window, cx);
            seen.push(active_id(r));
        }
        assert_eq!(seen, vec![g.tab_id, w2, w1]);
    });
}

/// The tab of the first listed window of the session whose gateway tab is `gateway_tab`.
fn first_window_of(r: &Root, gateway_tab: u64) -> u64 {
    r.tmux_sessions(&[])
        .iter()
        .find(|s| s.gateway_tab == gateway_tab)
        .and_then(|s| s.windows.first())
        .map(|w| w.tab_id)
        .expect("a window")
}

/// Workspace [G1, G2, w1, w2]: two attached sessions, a window of the first one shown.
fn two_sessions_first_window_shown(
    r: &mut Root,
    window: &mut Window,
    cx: &mut Context<Root>,
) -> (Gateway, Gateway, u64) {
    let g1 = add_gateway_tab(r, "g1", window, cx);
    attach(r, &g1, window, cx);
    let g2 = add_gateway_tab(r, "g2", window, cx);
    attach_named(r, &g2, "build", window, cx);
    let w1 = first_window_of(r, g1.tab_id);
    r.select_tmux_tab(w1, window, cx);
    assert_eq!(active_id(r), w1);
    (g1, g2, w1)
}

#[gpui::test]
fn tmux_exiting_in_a_session_lands_on_its_gateway_tab_not_another_session(cx: &mut TestAppContext) {
    let (root, cx) = test_root(cx);
    root.update_in(cx, |r, window, cx| {
        let (g1, _g2, _w1) = two_sessions_first_window_shown(r, window, cx);
        feed(r, &g1, "%exit\n", window, cx);
        assert_eq!(
            active_id(r),
            g1.tab_id,
            "the gateway whose tmux ended shows its status line"
        );
    });
}

#[gpui::test]
fn a_lost_gateway_connection_lands_on_its_gateway_tab_not_another_session(cx: &mut TestAppContext) {
    let (root, cx) = test_root(cx);
    root.update_in(cx, |r, window, cx| {
        let (g1, _g2, _w1) = two_sessions_first_window_shown(r, window, cx);
        r.on_tmux_gateway_disconnected(
            g1.id,
            &SessionEnd::Failed("connection lost".into()),
            window,
            cx,
        );
        assert_eq!(active_id(r), g1.tab_id);
    });
}

#[gpui::test]
fn control_ending_and_detaching_land_on_the_gateway_tab(cx: &mut TestAppContext) {
    let (root, cx) = test_root(cx);
    root.update_in(cx, |r, window, cx| {
        let (g1, _g2, _w1) = two_sessions_first_window_shown(r, window, cx);
        r.on_tmux_adapter_msg(g1.id, TmuxAdapterMsg::ControlEnded, window, cx);
        assert_eq!(active_id(r), g1.tab_id);
    });
    root.update_in(cx, |r, window, cx| {
        let g3 = add_gateway_tab(r, "g3", window, cx);
        attach_named(r, &g3, "third", window, cx);
        let w = first_window_of(r, g3.tab_id);
        r.select_tmux_tab(w, window, cx);
        r.detach_tmux_gateway(g3.id, TmuxEnd::Detached, window, cx);
        assert_eq!(active_id(r), g3.tab_id);
    });
}

fn color_of(r: &Root, gateway_tab: u64) -> usize {
    r.tmux_sessions(&[])
        .iter()
        .find(|s| s.gateway_tab == gateway_tab)
        .map(|s| s.color_index)
        .expect("session")
}

#[gpui::test]
fn the_colour_follows_the_session_when_the_gateway_switches_session(cx: &mut TestAppContext) {
    let (root, cx) = test_root(cx);
    root.update_in(cx, |r, window, cx| {
        let g = add_gateway_tab(r, "g", window, cx);
        attach(r, &g, window, cx);
        let host = r.tmux_gateways[&g.id].host_label.clone();
        let connection = r.tmux_gateways[&g.id].connection.clone();
        let own =
            |name: &str| tmux_rows::settle_color(&host, &connection, Some(name), g.tab_id, None).0;
        assert_eq!(color_of(r, g.tab_id), own("work"));
        // A second name that hashes to another colour (some pairs collide in a small palette).
        let build = ["build", "ops", "dev", "logs", "db", "web", "ci", "mail"]
            .into_iter()
            .find(|n| own(n) != own("work"))
            .expect("a differing name");
        feed(r, &g, &format!("%session-changed $1 {build}\n"), window, cx);
        assert_eq!(
            color_of(r, g.tab_id),
            own(build),
            "the colour is the new session's"
        );
        // A rename of the same session keeps it.
        feed(r, &g, "%session-renamed $1 other\n", window, cx);
        assert_eq!(color_of(r, g.tab_id), own(build));
    });
}

#[gpui::test]
fn renaming_the_attached_session_repaints_and_keeps_the_tmux_at_host_title(
    cx: &mut TestAppContext,
) {
    let (root, cx) = test_root(cx);
    let g = root.update_in(cx, |r, window, cx| {
        let g = add_gateway_tab(r, "g", window, cx);
        attach(r, &g, window, cx);
        g
    });
    cx.run_until_parked();
    let repaints = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = repaints.clone();
    cx.update(|_, app| {
        app.observe(&root, move |_, _| {
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        })
        .detach();
    });
    let title = |r: &Root, cx: &gpui::App| {
        let specs = r.tab_specs(cx);
        let rows = r.tmux_rows_for(&specs);
        let sessions = r.tmux_sessions(&specs);
        r.main_row_specs(&specs, &rows, &sessions).0[0]
            .title
            .clone()
    };
    root.update_in(cx, |r, window, cx| {
        feed(r, &g, "%session-renamed $5 elsewhere\n", window, cx);
    });
    assert_eq!(
        repaints.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "another session's rename changes nothing here"
    );
    root.update_in(cx, |r, window, cx| {
        feed(r, &g, "%session-renamed $0 deploys\n", window, cx);
        assert_eq!(title(r, cx), "tmux@g", "one session on its host: no name");
        assert_eq!(
            r.tmux_gateways[&g.id].controller.session_name().as_deref(),
            Some("deploys")
        );
    });
    assert!(
        repaints.load(std::sync::atomic::Ordering::SeqCst) > 0,
        "the rename asked for a repaint"
    );
}

/// What tmux 3.5a sends for `new-window` from another client: `%window-add @n` alone, no
/// `%layout-change`. The window gets its tab from the reply to the `list-windows` the gateway
/// writes then; `active` is whether tmux lists it as the current window. The replies of the
/// commands queued before that list (if any) are answered first, empty, as tmux does in order.
pub(super) fn add_tmux_window_listed(
    r: &mut Root,
    gw: &Gateway,
    n: u64,
    active: bool,
    window: &mut Window,
    cx: &mut Context<Root>,
) {
    let before = gw.count("list-windows");
    feed(r, gw, &format!("%window-add @{n}\n"), window, cx);
    assert_eq!(
        gw.count("list-windows"),
        before + 1,
        "the gateway asked for the window list"
    );
    let pending = r.tmux_gateways[&gw.id]
        .controller
        .pending_commands_for_test();
    assert!(pending >= 1);
    let mut reply = String::new();
    for k in 0..pending - 1 {
        reply.push_str(&format!("%begin 9 {k} 1\n%end 9 {k} 1\n"));
    }
    let lay = layout(&format!("80x24,0,0,{n}"));
    let first_lay = layout("80x24,0,0,1");
    // A good listing names every window the session has (a window it leaves out is closed), so
    // the windows this helper added before are listed again.
    let mut others: Vec<u64> = r
        .tmux_window_tabs()
        .into_iter()
        .filter(|(_, g, w)| *g == gw.id && w.0 != 1 && w.0 != n)
        .map(|(_, _, w)| w.0)
        .collect();
    others.sort_unstable();
    let mut earlier = String::new();
    for k in others {
        let l = layout(&format!("80x24,0,0,{k}"));
        earlier.push_str(&format!("@{k} 0 {} {l} new\n", k - 1));
    }
    reply.push_str(&format!(
        "%begin 9 99 1\n@1 {} 0 {first_lay} one\n{earlier}@{n} {} {} {lay} new\n%end 9 99 1\n",
        u8::from(!active),
        u8::from(active),
        n - 1
    ));
    feed(r, gw, &reply, window, cx);
}

#[gpui::test]
fn a_window_made_by_another_client_gets_its_tab_from_the_refresh_reply(cx: &mut TestAppContext) {
    let (root, cx) = test_root(cx);
    root.update_in(cx, |r, window, cx| {
        let g = add_gateway_tab(r, "g", window, cx);
        attach(r, &g, window, cx);
        add_tmux_window_listed(r, &g, 2, true, window, cx);
        let s = &r.tmux_sessions(&[])[0];
        assert_eq!(s.windows.len(), 2, "the new window is in the session");
        let rows = r.tmux_rows();
        assert_eq!(rows.main[0].session.as_ref().map(|b| b.windows), Some(2));
        let tab = s.windows[1].tab_id;
        let idx = r.ws.tab_index_by_id(tab).expect("tab");
        let grid_of = |r: &Root, tab_idx: usize, cx: &gpui::App| {
            let pane = r.ws.tabs[tab_idx].active;
            r.ws.pane(pane)
                .and_then(|p| p.view.terminal(cx))
                .and_then(|t| t.read(cx).grid_size())
                .expect("grid")
        };
        // Sized for the area under the second row, like the first window's pane.
        let first = r.ws.tab_index_by_id(s.windows[0].tab_id).expect("first");
        assert_eq!(grid_of(r, idx, cx), grid_of(r, first, cx));
    });
}

#[gpui::test]
fn a_window_made_by_another_client_does_not_take_the_view_from_a_plain_tab(
    cx: &mut TestAppContext,
) {
    let (root, cx) = test_root(cx);
    root.update_in(cx, |r, window, cx| {
        let g = add_gateway_tab(r, "g", window, cx);
        attach(r, &g, window, cx);
        let (_, p) = add_plain_tab(r, "p", window, cx);
        assert_eq!(active_id(r), p);
        add_tmux_window_listed(r, &g, 2, true, window, cx);
        assert_eq!(active_id(r), p, "the person's tab stays shown");
        let rows = r.tmux_rows();
        let badge = rows.main.iter().find_map(|e| e.session.as_ref());
        assert_eq!(badge.map(|b| b.windows), Some(2), "the window has its tab");
    });
}

#[gpui::test]
fn a_window_made_by_another_client_takes_the_view_only_inside_its_own_session(
    cx: &mut TestAppContext,
) {
    let (root, cx) = test_root(cx);
    root.update_in(cx, |r, window, cx| {
        let g1 = add_gateway_tab(r, "g1", window, cx);
        attach(r, &g1, window, cx);
        let g2 = add_gateway_tab(r, "g2", window, cx);
        attach_named(r, &g2, "build", window, cx);
        // Another session's window shown: no switch.
        let w_other = first_window_of(r, g2.tab_id);
        r.select_tmux_tab(w_other, window, cx);
        add_tmux_window_listed(r, &g1, 2, true, window, cx);
        assert_eq!(active_id(r), w_other);
        // The session's Overview shown: the new window is shown.
        r.select(r.ws.tab_index_by_id(g1.tab_id).expect("g1"), window, cx);
        add_tmux_window_listed(r, &g1, 3, true, window, cx);
        let s = r.tmux_sessions(&[]);
        let s1 = s.iter().find(|s| s.gateway_tab == g1.tab_id).expect("s1");
        assert_eq!(s1.windows.len(), 3);
        assert_eq!(active_id(r), s1.windows[2].tab_id);
        // One of the session's windows shown: the next new window is shown too.
        r.select_tmux_tab(s1.windows[0].tab_id, window, cx);
        add_tmux_window_listed(r, &g1, 4, true, window, cx);
        let s = r.tmux_sessions(&[]);
        let s1 = s.iter().find(|s| s.gateway_tab == g1.tab_id).expect("s1");
        assert_eq!(active_id(r), s1.windows[3].tab_id);
    });
}

#[gpui::test]
fn moving_a_plain_tab_to_another_window_shows_its_main_row_neighbour(cx: &mut TestAppContext) {
    let (root, cx) = test_root(cx);
    root.update_in(cx, |r, window, cx| {
        // Workspace [G, w1, A, w2, B], A shown.
        let g = add_gateway_tab(r, "g", window, cx);
        attach(r, &g, window, cx);
        let (_, a) = add_plain_tab(r, "a", window, cx);
        add_tmux_window(r, &g, 2, window, cx);
        let (_, b) = add_plain_tab(r, "b", window, cx);
        let a_idx = r.ws.tab_index_by_id(a).expect("a");
        r.select(a_idx, window, cx);
        let moved = r.detach_tab_for_transfer(a, window, cx);
        assert!(moved.is_some(), "the tab was taken out of this window");
        assert_eq!(
            active_id(r),
            b,
            "the main-row neighbour, not a hidden window"
        );
    });
}

#[gpui::test]
fn a_tab_that_hosts_a_gateway_never_offers_to_open_another_session(cx: &mut TestAppContext) {
    let (root, cx) = test_root(cx);
    root.update_in(cx, |r, window, cx| {
        let (plain, _) = add_plain_tab(r, "plain", window, cx);
        assert_ne!(
            r.tmux_entry_plan(plain, cx),
            OpenTmuxPlan::AlreadyTmux,
            "a tab without tmux is not refused for that"
        );
        let g = add_gateway_tab(r, "g", window, cx);
        // A plain shell split next to the gateway pane, shown (the tab's active pane).
        let shell = add_gateway_at(
            r,
            "shell",
            Placement::Split {
                target: g.id,
                axis: Axis::Vertical,
            },
            window,
            cx,
        );
        assert_eq!(shell.tab_id, g.tab_id);
        assert_ne!(r.tmux_entry_plan(shell.id, cx), OpenTmuxPlan::AlreadyTmux);
        // The offer to attach is on the gateway pane: any phase of the gateway counts.
        r.on_tmux_adapter_msg(g.id, TmuxAdapterMsg::Offer, window, cx);
        assert_eq!(r.tmux_entry_plan(shell.id, cx), OpenTmuxPlan::AlreadyTmux);
        attach(r, &g, window, cx);
        assert_eq!(r.tmux_entry_plan(shell.id, cx), OpenTmuxPlan::AlreadyTmux);
        let idx = r.ws.tab_index_by_id(g.tab_id).expect("tab");
        assert!(!r.tab_offers_tmux_entry(idx, cx));
        assert!(!r.pane_offers_tmux_entry(shell.id, cx));
    });
}

#[gpui::test]
fn one_session_entry_is_the_last_tab_for_docked_transfers_and_the_close_question(
    cx: &mut TestAppContext,
) {
    let (root, cx) = test_root(cx);
    root.update_in(cx, |r, window, cx| {
        let g = add_gateway_tab(r, "g", window, cx);
        attach(r, &g, window, cx);
        assert_eq!(
            r.ws.tabs.len(),
            2,
            "gateway and one window, one main-row entry"
        );
        let w1 = first_window_of(r, g.tab_id);
        // The entry is the last tab: closing it closes the window and its docked panes.
        assert!(r.is_last_main_row_tab(g.tab_id));
        assert!(
            !r.is_last_main_row_tab(w1),
            "closing a window is not closing the tab"
        );
        r.pending_drop_uploads
            .entry(crate::root::files_toggle::HostKey::Target {
                user: "ops".into(),
                host: "web.example".into(),
                port: 22,
                private: false,
            })
            .or_default()
            .push(crate::root::left::PendingDropUpload {
                expected_dest: nekoterm_store::Destination::new("web.example", 22, "ops"),
                target_dir: Some("/tmp".into()),
                paths: vec![std::path::PathBuf::from("/local/file.txt")],
                route: crate::transfer_strip::StripRoute::Server(None),
            });
        assert!(r.has_active_docked_transfers_on_last_tab(cx));
        // With another main-row tab the window stays open.
        add_plain_tab(r, "p", window, cx);
        assert!(!r.is_last_main_row_tab(g.tab_id));
        assert!(!r.has_active_docked_transfers_on_last_tab(cx));
    });
}

#[gpui::test]
fn no_resize_for_the_uncorrected_height_is_written_when_the_second_row_appears(
    cx: &mut TestAppContext,
) {
    let (root, cx) = test_root(cx);
    root.update_in(cx, |r, window, cx| {
        add_plain_tab(r, "plain", window, cx);
    });
    cx.run_until_parked();
    // The row appears in the same frame as the window sync; what the debounce would write at the
    // end of that frame (before any paint measured the area again) is what is looked at.
    let (g, due_now) = root.update_in(cx, |r, window, cx| {
        let g = add_gateway_tab(r, "g", window, cx);
        attach(r, &g, window, cx);
        r.apply_sizes_public(window, cx);
        // The debounce reads the real clock.
        std::thread::sleep(crate::tmux_ui::RESIZE_DEBOUNCE * 2);
        let out = r
            .tmux_gateways
            .get_mut(&g.id)
            .map(|gw| gw.controller.flush_due_resizes(std::time::Instant::now()))
            .unwrap_or_default();
        (g, String::from_utf8_lossy(&out).into_owned())
    });
    cx.run_until_parked();
    let final_grid = root.read_with(cx, |r, cx| {
        let tab = first_window_of(r, g.tab_id);
        let idx = r.ws.tab_index_by_id(tab).expect("tab");
        r.ws.pane(r.ws.tabs[idx].active)
            .and_then(|p| p.view.terminal(cx))
            .and_then(|t| t.read(cx).grid_size())
            .expect("grid")
    });
    let line = due_now
        .lines()
        .find_map(|l| l.strip_prefix("refresh-client -C @1:"))
        .expect("a resize was due for the shown window");
    assert_eq!(
        line,
        format!("{}x{}", final_grid.0, final_grid.1),
        "the size written is the one for the area under the second row"
    );
}

#[gpui::test]
fn toggling_the_second_row_away_and_back_before_a_paint_keeps_the_measured_height(
    cx: &mut TestAppContext,
) {
    let (root, cx) = test_root(cx);
    let (plain_idx, session_idx) = root.update_in(cx, |r, window, cx| {
        let (_, plain) = add_plain_tab(r, "plain", window, cx);
        let g = add_gateway_tab(r, "g", window, cx);
        attach(r, &g, window, cx);
        (
            r.ws.tab_index_by_id(plain).expect("plain"),
            r.ws.tab_index_by_id(g.tab_id).expect("gateway"),
        )
    });
    cx.run_until_parked();
    let start = root
        .read_with(cx, |r, _| r.measured_for_test())
        .expect("measured");
    root.update_in(cx, |r, window, cx| {
        r.select(plain_idx, window, cx);
        assert_eq!(r.tmux_row_height(), 0.0);
        r.apply_sizes_public(window, cx);
        let mid = r.measured_for_test().expect("kept, corrected");
        assert!(
            (mid.h - start.h - crate::ui::tabs::TMUX_ROW_HEIGHT).abs() < 0.5,
            "the area took the row's height back: {} then {}",
            start.h,
            mid.h
        );
        r.select(session_idx, window, cx);
        r.apply_sizes_public(window, cx);
        let back = r.measured_for_test().expect("kept, corrected");
        assert!(
            (back.h - start.h).abs() < 0.5,
            "back where it started: {} then {}",
            start.h,
            back.h
        );
    });
}

#[gpui::test]
fn closing_the_shown_window_here_shows_its_neighbour_in_the_second_row(cx: &mut TestAppContext) {
    let (root, cx) = test_root(cx);
    root.update_in(cx, |r, window, cx| {
        Arc::make_mut(&mut r.settings).confirm_on_close = false;
        let g = add_gateway_tab(r, "g", window, cx);
        attach(r, &g, window, cx);
        add_tmux_window(r, &g, 2, window, cx);
        add_tmux_window(r, &g, 3, window, cx);
        let (w2, w3) = (tab_of(r, 2), tab_of(r, 3));
        r.select_tmux_tab(w2, window, cx);
        assert_eq!(active_id(r), w2);
        // The tab goes at once (the controller forgets the window the user closed, and tmux is
        // asked to kill it); what shows next is still picked from the session's second row.
        let idx = r.ws.tab_index_by_id(w2).expect("w2");
        r.close_tab(idx, window, cx);
        assert!(r.ws.tab_index_by_id(w2).is_none());
        assert_eq!(
            active_id(r),
            w3,
            "the next window of the row, not the Overview"
        );
        assert_eq!(g.count("kill-pane"), 1, "{}", g.text());
    });
}

#[gpui::test]
fn tmux_closing_the_shown_window_shows_its_neighbour_in_the_second_row(cx: &mut TestAppContext) {
    let (root, cx) = test_root(cx);
    root.update_in(cx, |r, window, cx| {
        let g = add_gateway_tab(r, "g", window, cx);
        attach(r, &g, window, cx);
        add_tmux_window(r, &g, 2, window, cx);
        add_tmux_window(r, &g, 3, window, cx);
        let (w2, w3) = (tab_of(r, 2), tab_of(r, 3));
        r.select_tmux_tab(w2, window, cx);
        // tmux closes the window (another client): the controller forgets it before `Root` tears
        // its tab down, and the tab to show is still its neighbour in the row.
        feed(r, &g, "%window-close @2\n", window, cx);
        assert!(r.ws.tab_index_by_id(w2).is_none());
        assert_eq!(active_id(r), w3);
    });
}

/// Renaming a tmux window's tab or a session's entry renames it in tmux (what the second row's
/// double click, its right-click menu and the "Rename tab" action open); a plain tab keeps its
/// own name. The new names show when tmux reports them.
#[gpui::test]
fn renaming_a_tmux_window_or_session_entry_renames_it_in_tmux(cx: &mut TestAppContext) {
    let (root, cx) = test_root(cx);
    root.update_in(cx, |r, window, cx| {
        let (_, plain) = add_plain_tab(r, "p", window, cx);
        let g = add_gateway_tab(r, "g", window, cx);
        attach(r, &g, window, cx);
        let win = tab_of(r, 1);
        assert_eq!(r.tmux_rename_target(plain), None);
        assert_eq!(
            r.tmux_rename_target(win),
            Some(TmuxRename::Window {
                gateway: g.id,
                tab_id: win,
                window: TmuxWindowId(1),
                current: "one".into(),
            })
        );
        assert_eq!(
            r.tmux_rename_target(g.tab_id),
            Some(TmuxRename::Session {
                gateway: g.id,
                session: TmuxSessionId(0),
                entry_tab: None,
                current: "work".into(),
            })
        );
        // A tab the person named before (or since) shows the name and where the session runs;
        // Rename starts with that name, and the tmux report of a new session name keeps it.
        assert!(r.ws.set_tab_name(g.tab_id, Some("deploys".into())));
        assert_eq!(
            r.tmux_rename_target(g.tab_id),
            Some(TmuxRename::Session {
                gateway: g.id,
                session: TmuxSessionId(0),
                entry_tab: Some(g.tab_id),
                current: "deploys".into(),
            })
        );
        feed(r, &g, "%session-renamed $0 other\n", window, cx);
        let i = r.ws.tab_index_of(g.id).expect("gateway tab");
        assert_eq!(r.ws.tabs[i].name.as_deref(), Some("deploys"));
        assert!(r.ws.set_tab_name(g.tab_id, None));
        let out = r
            .tmux_gateways
            .get_mut(&g.id)
            .and_then(|s| s.controller.rename_window(win, TmuxWindowId(1), "logs"))
            .unwrap_or_default();
        r.write_tmux_gateway(g.id, &out, cx);
        assert_eq!(g.count("rename-window -t @1 -- 'logs'\n"), 1);
        // A tab name given before would hide the tmux name: the report clears it.
        assert!(r.ws.set_tab_name(win, Some("old".into())));
        // tmux's report (the same for a rename typed on the tmux command line) renames the tab.
        feed(r, &g, "%window-renamed @1 logs\n", window, cx);
        let i = r.ws.tab_index_by_id(win).expect("window tab");
        assert_eq!(r.ws.tabs[i].title, "logs");
        assert_eq!(r.ws.tabs[i].name, None);
        let sessions = r.tmux_sessions(&[]);
        assert!(
            sessions[0]
                .windows
                .iter()
                .any(|w| w.label.ends_with("logs"))
        );
    });
}

/// Two attached sessions of one host would both read `tmux@<host>`: then each names its session.
#[gpui::test]
fn two_sessions_of_one_host_show_their_session_names(cx: &mut TestAppContext) {
    let (root, cx) = test_root(cx);
    root.update_in(cx, |r, window, cx| {
        let a = add_gateway_tab(r, "ops@web", window, cx);
        attach_named(r, &a, "work", window, cx);
        let titles = |r: &Root| {
            let mut t: Vec<String> = r.tmux_sessions(&[]).into_iter().map(|s| s.title).collect();
            t.sort();
            t
        };
        assert_eq!(titles(r), vec!["tmux@web".to_string()]);
        let b = add_gateway_tab(r, "web", window, cx);
        attach_named(r, &b, "build", window, cx);
        assert_eq!(
            titles(r),
            vec![
                "tmux@web \u{b7} build".to_string(),
                "tmux@web \u{b7} work".to_string()
            ]
        );
    });
}

#[gpui::test]
fn a_new_window_shown_now_is_sized_for_the_view_without_switching_to_it(cx: &mut TestAppContext) {
    // On-screen run: a window made with "+" stayed 80x24 on the host while the view was wider,
    // until the view was switched away and back. The resize asked for while its sync applied was
    // held back (inbound layout), and nothing asked again.
    let (root, cx) = test_root(cx);
    let (g, grid) = root.update_in(cx, |r, window, cx| {
        let g = add_gateway_tab(r, "g", window, cx);
        attach(r, &g, window, cx);
        r.apply_sizes_public(window, cx);
        // Let the attach-time resize go out, so only the new window's is left to look at.
        std::thread::sleep(crate::tmux_ui::RESIZE_DEBOUNCE * 2);
        let _ = r
            .tmux_gateways
            .get_mut(&g.id)
            .map(|gw| gw.controller.flush_due_resizes(std::time::Instant::now()));
        add_tmux_window_listed(r, &g, 2, true, window, cx);
        let shown = active_id(r);
        assert_eq!(shown, tab_of(r, 2), "the new window is shown");
        let idx = r.ws.tab_index_by_id(shown).expect("tab");
        let grid =
            r.ws.pane(r.ws.tabs[idx].active)
                .and_then(|p| p.view.terminal(cx))
                .and_then(|t| t.read(cx).grid_size())
                .expect("grid");
        assert_ne!(grid, (80, 24), "the test window is not tmux's default size");
        (g, grid)
    });
    std::thread::sleep(crate::tmux_ui::RESIZE_DEBOUNCE * 2);
    let out = root.update_in(cx, |r, _, _| {
        r.tmux_gateways
            .get_mut(&g.id)
            .map(|gw| gw.controller.flush_due_resizes(std::time::Instant::now()))
            .unwrap_or_default()
    });
    let out = String::from_utf8_lossy(&out).into_owned();
    let line = out
        .lines()
        .find_map(|l| l.strip_prefix("refresh-client -C @2:"))
        .unwrap_or_else(|| panic!("a resize for the new window is due: {out:?}"));
    assert_eq!(line, format!("{}x{}", grid.0, grid.1));
}

#[gpui::test]
fn the_session_card_stays_inside_a_short_gateway_pane(cx: &mut TestAppContext) {
    // On-screen run: the session tab dropped on another tab's terminal made a split whose
    // gateway pane was shorter than the card; the card, centred, drew over the pane header and
    // the pane above it.
    let (root, cx) = test_root(cx);
    root.update_in(cx, |r, window, cx| {
        let g = add_gateway_tab(r, "g", window, cx);
        attach(r, &g, window, cx);
        add_tmux_window(r, &g, 2, window, cx);
        add_tmux_window(r, &g, 3, window, cx);
        let (plain, _) = add_plain_tab(r, "plain", window, cx);
        assert!(r.dock_tab_onto(g.tab_id, plain, crate::ui::tiles::Dir::Down, window, cx));
    });
    cx.simulate_resize(size(px(1200.0), px(420.0)));
    cx.run_until_parked();
    cx.update(|w, _| w.refresh());
    cx.run_until_parked();
    let view = cx
        .debug_bounds("tmux-gateway-view")
        .expect("the session card's view is drawn");
    let card = cx
        .debug_bounds("tmux-gateway-card")
        .expect("the session card is drawn");
    assert!(
        card.origin.y >= view.origin.y,
        "the card starts inside its pane: card {card:?}, pane view {view:?}"
    );
}

#[gpui::test]
fn an_attached_gateway_is_counted_as_detached_by_a_close(cx: &mut TestAppContext) {
    // On-screen run: the close question counted the gateway among the sessions closing ends;
    // the wording itself is tested in `tab_menu::tests`.
    let (root, cx) = test_root(cx);
    root.update_in(cx, |r, window, cx| {
        let (plain, _) = add_plain_tab(r, "p", window, cx);
        let g = add_gateway_tab(r, "g", window, cx);
        assert!(
            !r.tmux_detaches_on_close(g.id),
            "a gateway not attached yet"
        );
        attach(r, &g, window, cx);
        assert!(r.tmux_detaches_on_close(g.id));
        assert!(!r.tmux_detaches_on_close(plain));
    });
}

#[gpui::test]
fn closing_the_window_counts_an_attached_gateway_as_detached(cx: &mut TestAppContext) {
    // After PR 297 the window-close and quit questions counted an attached gateway among the
    // sessions they end; the wording is tested in `tab_menu::tests`.
    let (root, cx) = test_root(cx);
    root.update_in(cx, |r, window, cx| {
        let g = add_gateway_tab(r, "g", window, cx);
        let before = r.live_session_titles(None, cx).len();
        attach(r, &g, window, cx);
        assert_eq!(r.tmux_detached_count(), 1);
        let mirrored = r.ws.panes().filter(|(id, _)| r.is_tmux_pane(*id)).count();
        assert!(mirrored >= 1, "the attach shows tmux window @1 as a tab");
        assert_eq!(
            r.live_session_titles(None, cx).len(),
            before.saturating_sub(1),
            "the gateway is no longer a session the close ends"
        );
    });
}

#[gpui::test]
fn a_tmux_window_tab_is_never_duplicated_or_saved_as_a_layout(cx: &mut TestAppContext) {
    let (root, cx) = test_root(cx);
    root.update_in(cx, |r, window, cx| {
        let g = add_gateway_tab(r, "g", window, cx);
        attach(r, &g, window, cx);
        let w =
            r.ws.tabs
                .iter()
                .map(|t| t.id)
                .find(|&t| r.is_tmux_tab(t))
                .expect("a tmux window tab");
        let idx = r.ws.tab_index_by_id(w).expect("tab index");
        let tabs = r.ws.tabs.len();
        // The menu says no, and the actions refuse with a toast when reached another way.
        assert!(!r.tab_menu_caps(idx, cx).1, "not duplicable");
        r.duplicate_tab(idx, window, cx);
        assert_eq!(r.ws.tabs.len(), tabs, "nothing was opened");
        r.save_tab_as_layout(Some(idx), window, cx);
        let texts: Vec<String> = r
            .toasts
            .read(cx)
            .items()
            .iter()
            .map(|t| t.text.to_string())
            .collect();
        assert!(texts.iter().any(|t| t.contains("duplicated")), "{texts:?}");
        assert!(texts.iter().any(|t| t.contains("layout")), "{texts:?}");
        // The capture of a tmux pane is named as one, never the gateway's bookmark or a shell.
        let pane = r.ws.tabs[idx].active;
        let ps = r.ws.pane(pane).expect("pane");
        assert!(matches!(
            r.pane_capture_source(pane, ps, cx),
            crate::layouts_ui::CaptureSource::Tmux
        ));
    });
}

#[gpui::test]
fn split_of_a_container_origin_pane_is_not_a_silent_local_shell(cx: &mut TestAppContext) {
    use crate::pane_origin::{LocalOrigin, RestoreTarget};
    let (root, cx) = test_root(cx);
    root.update_in(cx, |r, window, cx| {
        let (pane, _) = add_plain_tab(r, "c", window, cx);
        // A container target whose name is an option: it fails the attach validators, so the
        // split must open nothing and say why (not a default shell on this machine).
        r.ws.pane_mut(pane).expect("pane").origin = LocalOrigin::Container {
            target: RestoreTarget::Docker {
                context: None,
                name: "--privileged".into(),
                shell: "/bin/sh".into(),
            },
            title: "docker: x".into(),
        };
        let idx = r.ws.tab_index_of(pane).expect("tab");
        r.select(idx, window, cx);
        let panes = |r: &Root| r.ws.tabs.iter().map(|t| t.pane_count()).sum::<usize>();
        let before = panes(r);
        let toasts_before = r.toasts.read(cx).items().len();
        r.split_active(
            crate::ui::tiles::SplitDirection::Auto,
            SplitMode::Plain,
            window,
            cx,
        );
        assert_eq!(panes(r), before, "nothing opened");
        assert!(
            r.toasts.read(cx).items().len() > toasts_before,
            "the reason is shown"
        );
    });
}

#[gpui::test]
fn closing_a_background_session_entry_keeps_the_tab_that_was_shown(cx: &mut TestAppContext) {
    let (root, cx) = test_root(cx);
    root.update_in(cx, |r, window, cx| {
        let (_, p) = add_plain_tab(r, "p", window, cx);
        let g = add_gateway_tab(r, "g", window, cx);
        attach(r, &g, window, cx);
        let (_, _q) = add_plain_tab(r, "q", window, cx);
        let p_idx = r.ws.tab_index_by_id(p).expect("p");
        r.select(p_idx, window, cx);
        assert_eq!(active_id(r), p);
        let g_idx = r.ws.tab_index_by_id(g.tab_id).expect("g");
        r.close_tab(g_idx, window, cx);
        assert_eq!(
            active_id(r),
            p,
            "closing a session entry in the background does not move the view"
        );
    });
}

#[gpui::test]
fn a_shown_tmux_window_is_saved_as_its_gateway_tab_in_the_session_file(cx: &mut TestAppContext) {
    let (root, cx) = test_root(cx);
    root.update_in(cx, |r, window, cx| {
        let (_, _) = add_plain_tab(r, "p", window, cx);
        let g = add_gateway_tab(r, "g", window, cx);
        attach(r, &g, window, cx);
        add_tmux_window(r, &g, 2, window, cx);
        let gw_idx = r.ws.tab_index_by_id(g.tab_id).expect("gateway tab");
        r.select(gw_idx, window, cx);
        let on_gateway = r.session_window(cx).expect("window").active;
        let (win_tab, _, _) = r
            .tmux_window_tabs()
            .into_iter()
            .find(|(_, gw, _)| *gw == g.id)
            .expect("a tmux window tab");
        let win_idx = r.ws.tab_index_by_id(win_tab).expect("window tab");
        r.select(win_idx, window, cx);
        assert_eq!(
            r.session_window(cx).expect("window").active,
            on_gateway,
            "a shown tmux window is the gateway's entry, not tab 0"
        );
    });
}

#[gpui::test]
fn the_restart_records_hold_a_session_once_whatever_its_tmux_windows(cx: &mut TestAppContext) {
    // The update restart reads these records before any window shuts down (`window_hub`),
    // because shutdown empties the gateway map the records are classified by.
    let (root, cx) = test_root(cx);
    root.update_in(cx, |r, window, cx| {
        let g = add_gateway_tab(r, "g", window, cx);
        let before = r.restore_records_public(cx);
        attach(r, &g, window, cx);
        add_tmux_window(r, &g, 2, window, cx);
        assert!(r.tmux_tab_count() >= 2);
        let attached = r.restore_records_public(cx);
        assert_eq!(
            attached, before,
            "tmux panes add no record and the gateway keeps what it was opened as"
        );
        // Shutdown empties the gateway map, after which the tmux panes read as plain local
        // panes: records taken then would hold them. This is why the restart reads first.
        let _ = r.begin_window_shutdown(cx);
        let after_shutdown = r.restore_records_public(cx);
        assert_ne!(
            after_shutdown, attached,
            "records read after shutdown would include the tmux panes"
        );
    });
}

#[gpui::test]
fn observe_on_the_gateway_reaches_the_mirrored_panes_that_exist_already(cx: &mut TestAppContext) {
    let (root, cx) = test_root(cx);
    root.update_in(cx, |r, window, cx| {
        let g = add_gateway_tab(r, "g", window, cx);
        attach(r, &g, window, cx);
        let w = first_window_of(r, g.tab_id);
        let idx = r.ws.tab_index_by_id(w).expect("window tab");
        let panes = r.ws.tabs[idx].all_panes();
        assert!(!panes.is_empty());
        fn observing(r: &Root, p: PaneId, cx: &gpui::App) -> bool {
            r.ws.pane(p).expect("pane").view.is_observe(cx)
        }
        assert!(panes.iter().all(|&p| !observing(r, p, cx)));
        r.toggle_observe_pane(g.id, window, cx);
        assert!(
            panes.iter().all(|&p| observing(r, p, cx)),
            "panes made before Observe was turned on follow the gateway"
        );
        // A window made while Observe is on gets panes that observe from the start.
        add_tmux_window(r, &g, 7, window, cx);
        let newest = r
            .tmux_sessions(&[])
            .iter()
            .find(|s| s.gateway_tab == g.tab_id)
            .and_then(|s| s.windows.iter().map(|x| x.tab_id).find(|&t| t != w))
            .expect("the new window");
        let nidx = r.ws.tab_index_by_id(newest).expect("new window tab");
        let new_panes = r.ws.tabs[nidx].all_panes();
        assert!(!new_panes.is_empty());
        assert!(new_panes.iter().all(|&p| observing(r, p, cx)));
        r.toggle_observe_pane(g.id, window, cx);
        assert!(panes.iter().all(|&p| !observing(r, p, cx)));
    });
}

#[gpui::test]
fn the_second_row_height_is_noted_by_one_writer(cx: &mut TestAppContext) {
    let (root, cx) = test_root(cx);
    root.update_in(cx, |r, window, cx| {
        let g = add_gateway_tab(r, "g", window, cx);
        attach(r, &g, window, cx);
        let full = crate::ui::tabs::TMUX_ROW_HEIGHT;
        assert_eq!(r.tmux_row_height(), full);
        let _ = r.note_tmux_row_height(0.0);
        assert_eq!(r.note_tmux_row_height(full), Some(0.0), "the row came");
        assert_eq!(r.note_tmux_row_height(full), None, "unchanged");
        r.follow_tmux_row_height();
        assert_eq!(
            r.note_tmux_row_height(full),
            None,
            "follow noted nothing new"
        );
    });
}

#[gpui::test]
fn zoomed_gateway_tab_shows_passive_badge_while_second_row_window_is_active(
    cx: &mut TestAppContext,
) {
    use crate::ui::tabs::ZoomBadge;

    let (root, cx) = test_root(cx);
    root.update_in(cx, |r, window, cx| {
        let g = add_gateway_tab(r, "g", window, cx);
        let _shell = add_gateway_at(
            r,
            "shell",
            Placement::Split {
                target: g.id,
                axis: Axis::Vertical,
            },
            window,
            cx,
        );
        r.toggle_zoom(window, cx);
        let g_idx = r.ws.tab_index_by_id(g.tab_id).expect("gateway tab");
        assert!(r.ws.tabs[g_idx].zoomed.is_some());

        attach(r, &g, window, cx);
        let w1 = first_window_of(r, g.tab_id);
        let w1_idx = r.ws.tab_index_by_id(w1).expect("window tab");
        r.select(w1_idx, window, cx);
        assert_eq!(r.ws.active, w1_idx);

        let all = r.tab_specs(cx);
        let rows = r.tmux_rows_for(&all);
        let sessions = r.tmux_sessions(&all);
        let (main_specs, active_main, _) = r.main_row_specs(&all, &rows, &sessions);
        assert_eq!(main_specs[active_main].id, g.tab_id);
        assert_eq!(
            main_specs[active_main].zoom,
            ZoomBadge::Passive,
            "gateway entry must stay passive while a second-row tmux window is active"
        );

        // Switching back to the gateway tab itself makes its zoom pill interactive.
        r.select(g_idx, window, cx);
        let all = r.tab_specs(cx);
        let rows = r.tmux_rows_for(&all);
        let sessions = r.tmux_sessions(&all);
        let (main_specs, active_main, _) = r.main_row_specs(&all, &rows, &sessions);
        assert_eq!(main_specs[active_main].id, g.tab_id);
        assert_eq!(main_specs[active_main].zoom, ZoomBadge::Interactive);
    });
}
