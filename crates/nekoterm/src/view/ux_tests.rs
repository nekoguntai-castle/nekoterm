//! GPUI integration tests for Wave 1 PR 2 (`feat/terminal-ux-basics`):
//! slim overlay scrollbar, ephemeral per-pane font zoom, OSC 8 + wrapped URL
//! hover/Ctrl(Cmd)+Click, and terminal bell handling.

use super::*;
use crate::actions::FontChange;
use crate::session::{EventSource, Session, SessionEvent};
use gpui::{
    AppContext as _, Entity, IntoElement, Modifiers, MouseButton, ParentElement, Render, Styled,
    TestAppContext, VisualTestContext, div, point, px, size,
};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct RecordedSession {
    writes: Mutex<Vec<Vec<u8>>>,
    resizes: Mutex<Vec<(u16, u16)>>,
}

impl Session for RecordedSession {
    fn write(&self, data: &[u8]) {
        self.writes.lock().expect("lock").push(data.to_vec());
    }
    fn resize(&self, cols: u16, rows: u16) {
        self.resizes.lock().expect("lock").push((cols, rows));
    }
    fn close(&self) {}
}

struct Events(Receiver<SessionEvent>);

impl EventSource for Events {
    fn recv(&mut self) -> Option<SessionEvent> {
        self.0.recv().ok()
    }
}

struct TwoPanes {
    a: Entity<TerminalView>,
    b: Entity<TerminalView>,
}

impl Render for TwoPanes {
    fn render(&mut self, _w: &mut gpui::Window, _cx: &mut gpui::Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_row()
            .size_full()
            .child(div().flex_1().h_full().child(self.a.clone()))
            .child(div().flex_1().h_full().child(self.b.clone()))
    }
}

struct SinglePane {
    term: Entity<TerminalView>,
}

impl Render for SinglePane {
    fn render(&mut self, _w: &mut gpui::Window, _cx: &mut gpui::Context<Self>) -> impl IntoElement {
        div().size_full().child(self.term.clone())
    }
}

fn spawn_view_recorded(
    cx: &mut gpui::App,
    settings: TermSettings,
) -> (
    Entity<TerminalView>,
    Sender<SessionEvent>,
    Arc<RecordedSession>,
) {
    let (out, rx) = channel();
    let session = Arc::new(RecordedSession::default());
    let term = cx.new(|cx| {
        TerminalView::from_connected_with(
            settings,
            Arc::new(Theme::default()),
            "ux-test".into(),
            Connected {
                session: session.clone(),
                events: Box::new(Events(rx)),
            },
            None,
            40,
            12,
            cx,
        )
    });
    (term, out, session)
}

fn spawn_view(
    cx: &mut gpui::App,
    settings: TermSettings,
) -> (Entity<TerminalView>, Sender<SessionEvent>) {
    let (term, out, _) = spawn_view_recorded(cx, settings);
    (term, out)
}

fn wait_for_screen_contains(term: &Entity<TerminalView>, needle: &str, cx: &mut VisualTestContext) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let found = cx.update(|_, app| {
            term.read(app).terminal().is_some_and(|t| {
                let g = t.term.lock();
                crate::snapshot::screen_text(&g).contains(needle)
            })
        });
        if found {
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timeout waiting for {needle:?}"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
        cx.run_until_parked();
    }
}

#[gpui::test]
fn ephemeral_font_zoom_updates_active_pane_only_and_resets_cleanly(cx: &mut TestAppContext) {
    let store = nekoterm_store::Store::open_in_memory().expect("in-memory store");
    let persisted_before = store.settings().expect("settings").font_size;

    let (pane_a, _out_a, sess_a, pane_b, _out_b, sess_b) = cx.update(|cx| {
        let (a, oa, sa) = spawn_view_recorded(cx, TermSettings::default());
        let (b, ob, sb) = spawn_view_recorded(cx, TermSettings::default());
        (a, oa, sa, b, ob, sb)
    });
    let (a2, b2) = (pane_a.clone(), pane_b.clone());
    let (_, cx) = cx.add_window_view(move |_, _| TwoPanes { a: a2, b: b2 });
    cx.simulate_resize(size(px(800.0), px(400.0)));
    cx.run_until_parked();

    let initial_size = cx.update(|_, app| pane_a.read(app).terminal().expect("term").size());
    sess_a.resizes.lock().expect("lock").clear();
    sess_b.resizes.lock().expect("lock").clear();

    cx.update(|window, app| {
        pane_a.update(app, |v, cx| {
            v.zoom(FontChange::Increase, window, cx);
            v.zoom(FontChange::Increase, window, cx);
        });
    });
    cx.run_until_parked();

    cx.update(|_, app| {
        let a = pane_a.read(app);
        let b = pane_b.read(app);
        assert_eq!(a.effective_font_size(), 16.0);
        assert_eq!(a.zoom_delta(), 2.0);
        assert_eq!(
            b.effective_font_size(),
            14.0,
            "sibling pane must stay unchanged"
        );
        assert_eq!(b.zoom_delta(), 0.0);
    });
    let resizes_a = sess_a.resizes.lock().expect("lock").clone();
    let resizes_b = sess_b.resizes.lock().expect("lock").clone();
    assert!(
        !resizes_a.is_empty(),
        "zooming pane_a must send Session::resize"
    );
    let zoomed_size = *resizes_a.last().expect("resize");
    assert!(
        zoomed_size.0 < initial_size.0 && zoomed_size.1 < initial_size.1,
        "increasing font size must shrink PTY cols/rows: {initial_size:?} -> {zoomed_size:?}"
    );
    assert!(
        resizes_b.is_empty(),
        "sibling pane_b must not receive Session::resize: {resizes_b:?}"
    );
    assert_eq!(
        store.settings().expect("settings").font_size,
        persisted_before,
        "persisted AppSettings.font_size must not be mutated by pane zoom"
    );

    // Updating the base font size from Settings preserves the active pane's ephemeral delta.
    let updated = TermSettings {
        font_size: 18.0,
        ..TermSettings::default()
    };
    cx.update(|window, app| {
        let theme = Arc::new(Theme::default());
        pane_a.update(app, |v, cx| v.apply(&updated, theme.clone(), window, cx));
        pane_b.update(app, |v, cx| v.apply(&updated, theme, window, cx));
    });
    cx.run_until_parked();
    let base_18_size = cx.update(|_, app| {
        assert_eq!(pane_a.read(app).effective_font_size(), 20.0);
        assert_eq!(pane_b.read(app).effective_font_size(), 18.0);
        pane_b.read(app).terminal().expect("term").size()
    });

    // Resetting returns the active pane to the resolved base size (18.0) and restores cols/rows.
    sess_a.resizes.lock().expect("lock").clear();
    sess_b.resizes.lock().expect("lock").clear();
    cx.update(|window, app| {
        pane_a.update(app, |v, cx| v.zoom(FontChange::Reset, window, cx));
    });
    cx.run_until_parked();
    cx.update(|_, app| {
        assert_eq!(pane_a.read(app).effective_font_size(), 18.0);
        assert_eq!(pane_a.read(app).zoom_delta(), 0.0);
        assert_eq!(
            pane_a.read(app).terminal().expect("term").size(),
            base_18_size
        );
    });
    assert_eq!(
        sess_a.resizes.lock().expect("lock").last().copied(),
        Some(base_18_size),
        "resetting zoom must send restored cols/rows to pane_a session"
    );
    assert!(sess_b.resizes.lock().expect("lock").is_empty());

    // Saturated zoom_delta is reconciled when base font_size changes via apply().
    let max_settings = TermSettings {
        font_size: 72.0,
        ..TermSettings::default()
    };
    cx.update(|window, app| {
        pane_a.update(app, |v, cx| {
            v.zoom(FontChange::Increase, window, cx);
            v.zoom(FontChange::Increase, window, cx);
            assert_eq!(v.zoom_delta(), 2.0);
            v.apply(&max_settings, Arc::new(Theme::default()), window, cx);
            assert_eq!(v.effective_font_size(), 72.0);
            assert_eq!(v.zoom_delta(), 0.0);
        });
    });
}

#[gpui::test]
fn ctrl_click_and_hover_open_osc8_and_reject_unsafe_schemes(cx: &mut TestAppContext) {
    let (term, out) = cx.update(|cx| spawn_view(cx, TermSettings::default()));
    let opened: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let opened_sub = opened.clone();
    cx.update(|cx| {
        cx.subscribe(&term, move |_e, ev: &ViewEvent, _cx| {
            if let ViewEvent::OpenLink(u) = ev {
                opened_sub.lock().expect("lock").push(u.clone());
            }
        })
        .detach();
    });
    let t2 = term.clone();
    let (_, cx) = cx.add_window_view(move |_, _| SinglePane { term: t2 });
    cx.simulate_resize(size(px(800.0), px(300.0)));
    cx.run_until_parked();

    out.send(SessionEvent::Output(bytes::Bytes::from_static(
        b"\x1b]8;;https://example.com/docs\x07click\x1b]8;;\x07 \x1b]8;;file:///etc/passwd\x07bad\x1b]8;;\x07",
    )))
    .expect("parser alive");
    wait_for_screen_contains(&term, "click bad", cx);

    let (click_pt, bad_pt) = cx.update(|_, app| {
        let v = term.read(app);
        let l = v.layout().expect("layout");
        let ok = point(l.origin.x + l.cw * 2.0, l.origin.y + l.lh * 0.5);
        let bad = point(l.origin.x + l.cw * 7.0, l.origin.y + l.lh * 0.5);
        (ok, bad)
    });

    let link_mod = Modifiers {
        control: true,
        ..Modifiers::none()
    };

    // Hovering with Ctrl underlines and captures the resolved link.
    cx.simulate_mouse_move(click_pt, None, link_mod);
    cx.run_until_parked();
    cx.update(|_, app| {
        let h = term.read(app).hovered_link.as_ref().expect("hovered link");
        assert_eq!(h.as_url().expect("url").href, "https://example.com/docs");
        assert_eq!(h.spans, vec![(0, 0..=4)]);
    });

    // Ctrl+Click emits OpenLink (confirmation flow) and clears hovered_link immediately.
    cx.simulate_mouse_down(click_pt, MouseButton::Left, link_mod);
    cx.update(|_, app| {
        assert!(
            term.read(app).hovered_link.is_none(),
            "Ctrl+Click must clear hovered_link immediately"
        );
    });
    cx.simulate_mouse_up(click_pt, MouseButton::Left, link_mod);
    cx.run_until_parked();
    assert_eq!(
        opened.lock().expect("lock").as_slice(),
        ["https://example.com/docs"]
    );
    assert!(cx.update(|_, app| term.read(app).selection_text().is_none()));

    // Unsafe scheme (file://) does not highlight or open.
    cx.simulate_mouse_move(bad_pt, None, link_mod);
    cx.simulate_mouse_down(bad_pt, MouseButton::Left, link_mod);
    cx.simulate_mouse_up(bad_pt, MouseButton::Left, link_mod);
    cx.run_until_parked();
    assert!(cx.update(|_, app| term.read(app).hovered_link.is_none()));
    assert_eq!(opened.lock().expect("lock").len(), 1);
}

#[gpui::test]
fn wrapped_plain_url_crossing_top_and_bottom_viewport_edges_resolves_full_url(
    cx: &mut TestAppContext,
) {
    let (term, out) = cx.update(|cx| spawn_view(cx, TermSettings::default()));
    let opened: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let opened_sub = opened.clone();
    cx.update(|cx| {
        cx.subscribe(&term, move |_e, ev: &ViewEvent, _cx| {
            if let ViewEvent::OpenLink(u) = ev {
                opened_sub.lock().expect("lock").push(u.clone());
            }
        })
        .detach();
    });
    let t2 = term.clone();
    let (_, cx) = cx.add_window_view(move |_, _| SinglePane { term: t2 });
    cx.simulate_resize(size(px(600.0), px(240.0)));
    cx.run_until_parked();

    let (cols, screen_lines) = cx.update(|_, app| {
        let s = term.read(app).terminal().expect("term").size();
        (s.0 as usize, s.1 as usize)
    });
    let first_half = "https://example.co";
    let second_half = "m/path";
    assert!(cols > first_half.len());
    let pad = " ".repeat(cols - first_half.len());

    let mut payload = String::new();
    for i in 0..30 {
        payload.push_str(&format!("before-{i}\r\n"));
    }
    payload.push_str(&pad);
    payload.push_str(first_half);
    payload.push_str(second_half);
    payload.push_str("\r\n");
    for i in 0..30 {
        payload.push_str(&format!("after-{i}\r\n"));
    }
    payload.push_str("end-marker");
    out.send(SessionEvent::Output(bytes::Bytes::from(payload)))
        .expect("parser alive");
    wait_for_screen_contains(&term, "end-marker", cx);

    // Locate the grid line of `https://example.co`.
    let line1_idx = cx.update(|_, app| {
        let t = term.read(app).terminal().expect("term");
        let guard = t.term.lock();
        let grid = guard.grid();
        (grid.topmost_line().0..=grid.bottommost_line().0)
            .find(|&li| {
                let row = &grid[alacritty_terminal::index::Line(li)];
                let s: String = (0..grid.columns())
                    .map(|c| row[alacritty_terminal::index::Column(c)].c)
                    .collect();
                s.ends_with(first_half)
            })
            .expect("find wrapped URL first line")
    });
    let line2_idx = line1_idx + 1;

    let link_mod = Modifiers {
        control: true,
        ..Modifiers::none()
    };

    // Case 1: Only the first half (`https://example.co`) is visible on the bottom row.
    let offset_bottom = (screen_lines as i32 - 1 - line1_idx) as usize;
    cx.update(|_, app| {
        term.update(app, |v, cx| v.scroll_to_offset(offset_bottom, cx));
    });
    cx.run_until_parked();

    let bottom_pt = cx.update(|_, app| {
        let l = term.read(app).layout().expect("layout");
        point(
            l.origin.x + l.cw * (cols - 4) as f32,
            l.origin.y + l.lh * (screen_lines - 1) as f32 + l.lh * 0.5,
        )
    });
    cx.simulate_mouse_move(bottom_pt, None, link_mod);
    cx.run_until_parked();
    cx.update(|_, app| {
        let h = term.read(app).hovered_link.as_ref().expect("hovered link");
        assert_eq!(h.as_url().expect("url").href, "https://example.com/path");
        assert_eq!(
            h.spans,
            vec![(screen_lines - 1, (cols - first_half.len())..=(cols - 1))]
        );
    });
    cx.simulate_mouse_down(bottom_pt, MouseButton::Left, link_mod);
    cx.simulate_mouse_up(bottom_pt, MouseButton::Left, link_mod);
    cx.run_until_parked();

    // Case 2: Only the second half (`m/path`) is visible on row 0.
    let offset_top = (-line2_idx) as usize;
    cx.update(|_, app| {
        term.update(app, |v, cx| v.scroll_to_offset(offset_top, cx));
    });
    cx.run_until_parked();

    let top_pt = cx.update(|_, app| {
        let l = term.read(app).layout().expect("layout");
        point(l.origin.x + l.cw * 2.0, l.origin.y + l.lh * 0.5)
    });
    cx.simulate_mouse_move(top_pt, None, link_mod);
    cx.run_until_parked();
    cx.update(|_, app| {
        let h = term.read(app).hovered_link.as_ref().expect("hovered link");
        assert_eq!(h.as_url().expect("url").href, "https://example.com/path");
        assert_eq!(h.spans, vec![(0, 0..=(second_half.len() - 1))]);
    });
    cx.simulate_mouse_down(top_pt, MouseButton::Left, link_mod);
    cx.simulate_mouse_up(top_pt, MouseButton::Left, link_mod);
    cx.run_until_parked();

    assert_eq!(
        opened.lock().expect("lock").as_slice(),
        ["https://example.com/path", "https://example.com/path"]
    );
}

#[gpui::test]
fn bell_emits_view_event_and_triggers_visual_flash(cx: &mut TestAppContext) {
    let (term, out) = cx.update(|cx| spawn_view(cx, TermSettings::default()));
    let bells = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let bells_sub = bells.clone();
    cx.update(|cx| {
        cx.subscribe(&term, move |_e, ev: &ViewEvent, _cx| {
            if matches!(ev, ViewEvent::Bell) {
                bells_sub.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        })
        .detach();
    });
    let t2 = term.clone();
    let (_, cx) = cx.add_window_view(move |_, _| SinglePane { term: t2 });
    cx.simulate_resize(size(px(600.0), px(300.0)));
    cx.run_until_parked();

    out.send(SessionEvent::Output(bytes::Bytes::from_static(b"\x07")))
        .expect("parser alive");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if bells.load(std::sync::atomic::Ordering::SeqCst) > 0 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "bell event not emitted"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
        cx.run_until_parked();
    }
    cx.update(|_, app| {
        assert!(term.read(app).bell_at.is_some(), "visual bell flash active");
        assert!(term.read(app).bell_task.is_some());
    });

    // Advancing the test executor past BELL_FLASH_DURATION must always clear the flash.
    cx.executor()
        .advance_clock(BELL_FLASH_DURATION + std::time::Duration::from_millis(1));
    cx.run_until_parked();
    cx.update(|_, app| {
        assert!(
            term.read(app).bell_at.is_none(),
            "visual bell flash must clear after duration"
        );
        assert!(term.read(app).bell_task.is_none());
    });
}

#[gpui::test]
fn scrollbar_click_and_drag_updates_scrollback_offset(cx: &mut TestAppContext) {
    let (term, out) = cx.update(|cx| spawn_view(cx, TermSettings::default()));
    let t2 = term.clone();
    let (_, cx) = cx.add_window_view(move |_, _| SinglePane { term: t2 });
    cx.simulate_resize(size(px(600.0), px(240.0)));
    cx.run_until_parked();

    let mut payload = String::new();
    for i in 0..80 {
        payload.push_str(&format!("row-{i}\r\n"));
    }
    payload.push_str("done-marker");
    out.send(SessionEvent::Output(bytes::Bytes::from(payload)))
        .expect("parser alive");
    wait_for_screen_contains(&term, "done-marker", cx);

    let (top_track_pt, bottom_track_pt) = cx.update(|_, app| {
        let v = term.read(app);
        let b = v.bounds.expect("bounds");
        assert!(v.frame.snap.history_size > 0);
        let x = b.right() - px(SCROLLBAR_MARGIN + SCROLLBAR_WIDTH * 0.5);
        (
            point(x, b.top() + px(SCROLLBAR_MARGIN + 4.0)),
            point(x, b.bottom() - px(SCROLLBAR_MARGIN + 4.0)),
        )
    });

    // Hover near right edge, then click near the top of the scrollbar track.
    cx.simulate_mouse_move(top_track_pt, None, Modifiers::none());
    cx.simulate_mouse_down(top_track_pt, MouseButton::Left, Modifiers::none());
    cx.run_until_parked();
    let scrolled_up = cx.update(|_, app| {
        term.read(app)
            .terminal()
            .expect("term")
            .term
            .lock()
            .grid()
            .display_offset()
    });
    assert!(
        scrolled_up > 0,
        "clicking top of track scrolled into history"
    );

    // Drag down to the bottom of the track -> display_offset returns to 0.
    cx.simulate_mouse_move(bottom_track_pt, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_up(bottom_track_pt, MouseButton::Left, Modifiers::none());
    cx.run_until_parked();
    let after_drag = cx.update(|_, app| {
        term.read(app)
            .terminal()
            .expect("term")
            .term
            .lock()
            .grid()
            .display_offset()
    });
    assert_eq!(after_drag, 0, "dragging to bottom returned to live view");
}

#[gpui::test]
fn pointer_leaving_pane_clears_scrollbar_hover_link_and_last_mouse_pos(cx: &mut TestAppContext) {
    let (pane_a, out_a, pane_b, _out_b) = cx.update(|cx| {
        let (a, oa) = spawn_view(cx, TermSettings::default());
        let (b, ob) = spawn_view(cx, TermSettings::default());
        (a, oa, b, ob)
    });
    let (a2, b2) = (pane_a.clone(), pane_b.clone());
    let (_, cx) = cx.add_window_view(move |_, _| TwoPanes { a: a2, b: b2 });
    cx.simulate_resize(size(px(800.0), px(300.0)));
    cx.run_until_parked();

    let cols = cx.update(|_, app| pane_a.read(app).terminal().expect("term").size().0 as usize);
    let url = "https://example.com/edge";
    let pad = " ".repeat(cols.saturating_sub(url.len()));
    let mut payload = String::new();
    for i in 0..40 {
        payload.push_str(&format!("hist-{i}\r\n"));
    }
    payload.push_str(&pad);
    payload.push_str(url);
    out_a
        .send(SessionEvent::Output(bytes::Bytes::from(payload)))
        .expect("parser alive");
    wait_for_screen_contains(&pane_a, url, cx);

    let (strip_and_link_pt, pane_b_pt) = cx.update(|_, app| {
        let va = pane_a.read(app);
        let ba = va.bounds.expect("bounds a");
        let la = va.layout().expect("layout a");
        let bottom_row = va.frame.snap.rows.len().saturating_sub(1);
        let link_y = la.origin.y + la.lh * bottom_row as f32 + la.lh * 0.5;
        let strip_x = ba.right() - px(SCROLLBAR_MARGIN + SCROLLBAR_WIDTH * 0.5);
        let bb = pane_b.read(app).bounds.expect("bounds b");
        (point(strip_x, link_y), bb.center())
    });

    let link_mod = Modifiers {
        control: true,
        ..Modifiers::none()
    };
    cx.simulate_mouse_move(strip_and_link_pt, None, link_mod);
    cx.run_until_parked();
    cx.update(|_, app| {
        let va = pane_a.read(app);
        assert!(va.scrollbar_hover, "pointer in scrollbar strip sets hover");
        assert!(va.hovered_link.is_some(), "Ctrl+hover over URL sets link");
        assert!(va.last_mouse_pos.is_some());
    });

    // Move outside pane_a into pane_b -> on_mouse_leave clears all three.
    cx.simulate_mouse_move(pane_b_pt, None, link_mod);
    cx.run_until_parked();
    cx.update(|_, app| {
        let va = pane_a.read(app);
        assert!(!va.scrollbar_hover, "scrollbar_hover cleared on leave");
        assert!(va.hovered_link.is_none(), "hovered_link cleared on leave");
        assert!(
            va.last_mouse_pos.is_none(),
            "last_mouse_pos cleared on leave"
        );
    });
}

#[gpui::test]
fn scrollbar_drag_continues_across_horizontal_drift_into_sibling_pane(cx: &mut TestAppContext) {
    let (pane_a, out_a, pane_b, _out_b) = cx.update(|cx| {
        let (a, oa) = spawn_view(cx, TermSettings::default());
        let (b, ob) = spawn_view(cx, TermSettings::default());
        (a, oa, b, ob)
    });
    let (a2, b2) = (pane_a.clone(), pane_b.clone());
    let (_, cx) = cx.add_window_view(move |_, _| TwoPanes { a: a2, b: b2 });
    cx.simulate_resize(size(px(800.0), px(240.0)));
    cx.run_until_parked();

    let mut payload = String::new();
    for i in 0..80 {
        payload.push_str(&format!("line-{i}\r\n"));
    }
    payload.push_str("end");
    out_a
        .send(SessionEvent::Output(bytes::Bytes::from(payload)))
        .expect("parser alive");
    wait_for_screen_contains(&pane_a, "end", cx);

    let (top_track_a, bottom_in_b) = cx.update(|_, app| {
        let ba = pane_a.read(app).bounds.expect("bounds a");
        let bb = pane_b.read(app).bounds.expect("bounds b");
        let strip_x = ba.right() - px(SCROLLBAR_MARGIN + SCROLLBAR_WIDTH * 0.5);
        (
            point(strip_x, ba.top() + px(SCROLLBAR_MARGIN + 4.0)),
            point(bb.center().x, ba.bottom() - px(SCROLLBAR_MARGIN + 4.0)),
        )
    });

    cx.simulate_mouse_move(top_track_a, None, Modifiers::none());
    cx.simulate_mouse_down(top_track_a, MouseButton::Left, Modifiers::none());
    cx.run_until_parked();
    cx.update(|_, app| {
        let va = pane_a.read(app);
        assert!(va.scrollbar_drag.is_some());
        assert!(va.frame.snap.display_offset > 0);
    });

    // Drift horizontally into pane_b while moving to the bottom of the track.
    cx.simulate_mouse_move(bottom_in_b, MouseButton::Left, Modifiers::none());
    cx.run_until_parked();
    let offset_after_drift = cx.update(|_, app| {
        pane_a
            .read(app)
            .terminal()
            .expect("term")
            .term
            .lock()
            .grid()
            .display_offset()
    });
    assert_eq!(
        offset_after_drift, 0,
        "dragging outside pane horizontally must keep updating display_offset"
    );

    // Releasing outside pane_a clears scrollbar_drag.
    cx.simulate_mouse_up(bottom_in_b, MouseButton::Left, Modifiers::none());
    cx.run_until_parked();
    cx.update(|_, app| {
        assert!(pane_a.read(app).scrollbar_drag.is_none());
    });
}

#[gpui::test]
fn focus_loss_and_alt_screen_clear_scrollbar_drag_and_hover(cx: &mut TestAppContext) {
    let (pane_a, out_a, pane_b, _out_b) = cx.update(|cx| {
        let (a, oa) = spawn_view(cx, TermSettings::default());
        let (b, ob) = spawn_view(cx, TermSettings::default());
        (a, oa, b, ob)
    });
    let (a2, b2) = (pane_a.clone(), pane_b.clone());
    let (_, cx) = cx.add_window_view(move |_, _| TwoPanes { a: a2, b: b2 });
    cx.simulate_resize(size(px(800.0), px(240.0)));
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();

    let mut payload = String::new();
    for i in 0..80 {
        payload.push_str(&format!("hist-{i}\r\n"));
    }
    payload.push_str("https://example.com/link ready");
    out_a
        .send(SessionEvent::Output(bytes::Bytes::from(payload)))
        .expect("parser alive");
    wait_for_screen_contains(&pane_a, "ready", cx);

    let (top_track_a, link_a_pt) = cx.update(|_, app| {
        let va = pane_a.read(app);
        let ba = va.bounds.expect("bounds a");
        let la = va.layout().expect("layout a");
        let bottom_row = va.frame.snap.rows.len().saturating_sub(1);
        let strip_x = ba.right() - px(SCROLLBAR_MARGIN + SCROLLBAR_WIDTH * 0.5);
        (
            point(strip_x, ba.top() + px(SCROLLBAR_MARGIN + 4.0)),
            point(
                la.origin.x + la.cw * 4.0,
                la.origin.y + la.lh * bottom_row as f32 + la.lh * 0.5,
            ),
        )
    });

    // Focus loss clears scrollbar_drag, scrollbar_hover, hovered_link, and last_mouse_pos.
    cx.simulate_mouse_move(top_track_a, None, Modifiers::none());
    cx.simulate_mouse_down(top_track_a, MouseButton::Left, Modifiers::none());
    cx.run_until_parked();
    cx.update(|_, app| {
        assert!(pane_a.read(app).scrollbar_drag.is_some());
        assert!(pane_a.read(app).scrollbar_hover);
    });
    cx.update(|window, app| {
        let focus_b = pane_b.read(app).focus_handle(app);
        window.focus(&focus_b);
    });
    cx.run_until_parked();
    cx.update(|_, app| {
        let va = pane_a.read(app);
        assert!(va.scrollbar_drag.is_none());
        assert!(!va.scrollbar_hover);
        assert!(va.hovered_link.is_none());
        assert!(va.last_mouse_pos.is_none());
    });
    cx.simulate_mouse_up(top_track_a, MouseButton::Left, Modifiers::none());

    // Hovering unfocused pane_a with Ctrl, then releasing Ctrl while pane_b is focused clears
    // hovered_link on render/paint via window.modifiers().
    cx.update(|_, app| {
        pane_a.update(app, |v, cx| v.scroll_to_offset(0, cx));
    });
    cx.run_until_parked();
    let link_mod = Modifiers {
        control: true,
        ..Modifiers::none()
    };
    cx.simulate_mouse_move(link_a_pt, None, link_mod);
    cx.run_until_parked();
    assert!(cx.update(|_, app| pane_a.read(app).hovered_link.is_some()));
    cx.simulate_event(gpui::ModifiersChangedEvent {
        modifiers: Modifiers::none(),
        capslock: gpui::Capslock::default(),
    });
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    assert!(cx.update(|_, app| pane_a.read(app).hovered_link.is_none()));

    // Window deactivation also clears pointer and scrollbar state.
    cx.simulate_mouse_move(top_track_a, None, Modifiers::none());
    cx.simulate_mouse_down(top_track_a, MouseButton::Left, Modifiers::none());
    cx.run_until_parked();
    assert!(cx.update(|_, app| pane_a.read(app).scrollbar_drag.is_some()));
    cx.deactivate_window();
    cx.update(|_, app| {
        let va = pane_a.read(app);
        assert!(va.scrollbar_drag.is_none());
        assert!(!va.scrollbar_hover);
        assert!(va.hovered_link.is_none());
        assert!(va.last_mouse_pos.is_none());
    });
    cx.simulate_mouse_up(top_track_a, MouseButton::Left, Modifiers::none());
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();

    // Entering alt-screen (\x1b[?1049h) drops history_size to 0 and clears scrollbar_drag/hover.
    cx.simulate_mouse_move(top_track_a, None, Modifiers::none());
    cx.simulate_mouse_down(top_track_a, MouseButton::Left, Modifiers::none());
    cx.run_until_parked();
    out_a
        .send(SessionEvent::Output(bytes::Bytes::from_static(
            b"\x1b[?1049halt-marker",
        )))
        .expect("parser alive");
    wait_for_screen_contains(&pane_a, "alt-marker", cx);
    cx.update(|_, app| {
        let va = pane_a.read(app);
        assert_eq!(va.frame.snap.history_size, 0);
        assert!(va.scrollbar_drag.is_none());
        assert!(!va.scrollbar_hover);
    });
}

/// A wake-up from the parser says "something changed", not "the grid changed after your link was
/// resolved": it can arrive late, for output the link was already resolved against. Such a
/// wake-up leaves the hovered link alone; one for newer output drops it. Before, every wake-up
/// dropped the link, so a late one took the underline away until the pointer moved again (and
/// the hover tests failed now and then, when the wake-up came between their move and their look).
#[gpui::test]
fn a_late_wake_up_leaves_a_link_resolved_after_its_output(cx: &mut TestAppContext) {
    let (term, out) = cx.update(|cx| spawn_view(cx, TermSettings::default()));
    let t2 = term.clone();
    let (_, cx) = cx.add_window_view(move |_, _| SinglePane { term: t2 });
    cx.simulate_resize(size(px(600.0), px(240.0)));
    cx.run_until_parked();
    out.send(SessionEvent::Output(bytes::Bytes::from_static(
        b"https://example.com/a",
    )))
    .expect("parser alive");
    wait_for_screen_contains(&term, "https://example.com/a", cx);
    let link_pt = cx.update(|_, app| {
        let l = term.read(app).layout().expect("layout");
        point(l.origin.x + l.cw * 4.0, l.origin.y + l.lh * 0.5)
    });
    let link_mod = Modifiers {
        control: true,
        ..Modifiers::none()
    };
    cx.simulate_mouse_move(link_pt, None, link_mod);
    cx.run_until_parked();
    assert!(cx.update(|_, app| term.read(app).hovered_link.is_some()));

    // The late wake-up: nothing was parsed since the link was resolved.
    cx.update(|_, app| term.update(app, |v, cx| v.on_wake(cx)));
    cx.run_until_parked();
    assert!(
        cx.update(|_, app| term.read(app).hovered_link.is_some()),
        "a wake-up for output the link already saw must not drop it"
    );

    // A wake-up for newer output drops it, drawn or not.
    out.send(SessionEvent::Output(bytes::Bytes::from_static(b" more")))
        .expect("parser alive");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !cx.update(|_, app| {
        term.read(app)
            .terminal()
            .is_some_and(|t| crate::snapshot::screen_text(&t.term.lock()).contains("more"))
    }) {
        assert!(std::time::Instant::now() < deadline, "timeout");
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    cx.update(|_, app| {
        term.update(app, |v, cx| {
            // The parser's own wake-up may already have run; ours is then the late one.
            v.on_wake(cx);
            assert!(v.hovered_link.is_none());
        })
    });
}

/// The hovered link belongs to what the viewport showed when it was resolved: a move of the
/// viewport that is not a wheel or scrollbar scroll (back to the bottom on typing, a jump to a
/// prompt or a find match) leaves the grid as it is, and the link is stale all the same. Before,
/// only the next wake-up of any kind dropped it; the underline stayed on other text until then.
#[gpui::test]
fn a_viewport_move_makes_the_hovered_link_stale(cx: &mut TestAppContext) {
    let (term, out) = cx.update(|cx| spawn_view(cx, TermSettings::default()));
    let t2 = term.clone();
    let (_, cx) = cx.add_window_view(move |_, _| SinglePane { term: t2 });
    cx.simulate_resize(size(px(600.0), px(240.0)));
    cx.run_until_parked();
    let mut payload = String::from("https://example.com/a\r\n");
    for i in 0..60 {
        payload.push_str(&format!("line-{i}\r\n"));
    }
    payload.push_str("end-marker");
    out.send(SessionEvent::Output(bytes::Bytes::from(payload)))
        .expect("parser alive");
    wait_for_screen_contains(&term, "end-marker", cx);
    // Scroll back until the link's line is the top row, and hover it.
    let link_line = cx.update(|_, app| {
        let t = term.read(app).terminal().expect("term");
        let guard = t.term.lock();
        let grid = guard.grid();
        (grid.topmost_line().0..=grid.bottommost_line().0)
            .find(|&li| {
                let row = &grid[alacritty_terminal::index::Line(li)];
                let s: String = (0..grid.columns())
                    .map(|c| row[alacritty_terminal::index::Column(c)].c)
                    .collect();
                s.starts_with("https://example.com/a")
            })
            .expect("the link's line")
    });
    cx.update(|_, app| {
        term.update(app, |v, cx| v.scroll_to_offset((-link_line) as usize, cx));
    });
    cx.run_until_parked();
    let link_pt = cx.update(|_, app| {
        let l = term.read(app).layout().expect("layout");
        point(l.origin.x + l.cw * 4.0, l.origin.y + l.lh * 0.5)
    });
    let link_mod = Modifiers {
        control: true,
        ..Modifiers::none()
    };
    cx.simulate_mouse_move(link_pt, None, link_mod);
    cx.run_until_parked();
    assert!(cx.update(|_, app| term.read(app).hovered_link.is_some()));

    cx.update(|_, app| {
        term.update(app, |v, cx| {
            v.scroll_to_bottom(cx);
            assert!(
                v.hovered_link_is_stale(),
                "the viewport shows other lines now"
            );
        })
    });
    cx.run_until_parked();
    assert!(
        cx.update(|_, app| term.read(app).hovered_link.is_none()),
        "the next paint drops it"
    );
}

#[gpui::test]
fn output_scroll_zoom_and_restart_clear_stale_hovered_link_and_state(cx: &mut TestAppContext) {
    let (term, out) = cx.update(|cx| spawn_view(cx, TermSettings::default()));
    let t2 = term.clone();
    let (_, cx) = cx.add_window_view(move |_, _| SinglePane { term: t2 });
    cx.simulate_resize(size(px(600.0), px(240.0)));
    cx.run_until_parked();

    let mut payload = String::new();
    for i in 0..40 {
        payload.push_str(&format!("hist-{i}\r\n"));
    }
    payload.push_str("https://example.com/a");
    out.send(SessionEvent::Output(bytes::Bytes::from(payload)))
        .expect("parser alive");
    wait_for_screen_contains(&term, "https://example.com/a", cx);

    let link_pt = cx.update(|_, app| {
        let v = term.read(app);
        let l = v.layout().expect("layout");
        let bottom_row = v.frame.snap.rows.len().saturating_sub(1);
        point(
            l.origin.x + l.cw * 4.0,
            l.origin.y + l.lh * bottom_row as f32 + l.lh * 0.5,
        )
    });
    let link_mod = Modifiers {
        control: true,
        ..Modifiers::none()
    };

    // 1. Output clears hovered_link.
    cx.simulate_mouse_move(link_pt, None, link_mod);
    cx.run_until_parked();
    assert!(cx.update(|_, app| term.read(app).hovered_link.is_some()));
    out.send(SessionEvent::Output(bytes::Bytes::from_static(
        b" next-output",
    )))
    .expect("parser alive");
    wait_for_screen_contains(&term, "next-output", cx);
    assert!(cx.update(|_, app| term.read(app).hovered_link.is_none()));

    // 2. Scroll clears hovered_link.
    cx.simulate_mouse_move(link_pt, None, link_mod);
    cx.run_until_parked();
    assert!(cx.update(|_, app| term.read(app).hovered_link.is_some()));
    cx.update(|_, app| {
        term.update(app, |v, cx| v.scroll_to_offset(5, cx));
    });
    assert!(cx.update(|_, app| term.read(app).hovered_link.is_none()));

    // 3. Zoom clears hovered_link.
    cx.update(|_, app| {
        term.update(app, |v, cx| v.scroll_to_offset(0, cx));
    });
    cx.run_until_parked();
    cx.simulate_mouse_move(link_pt, None, link_mod);
    cx.run_until_parked();
    assert!(cx.update(|_, app| term.read(app).hovered_link.is_some()));
    cx.update(|window, app| {
        term.update(app, |v, cx| v.zoom(FontChange::Increase, window, cx));
    });
    assert!(cx.update(|_, app| term.read(app).hovered_link.is_none()));

    // 4. restart() resets hovered_link, scrollbar state, and bell state.
    cx.update(|window, app| {
        term.update(app, |v, cx| v.zoom(FontChange::Reset, window, cx));
    });
    cx.run_until_parked();
    cx.simulate_mouse_move(link_pt, None, link_mod);
    cx.run_until_parked();
    cx.update(|_, app| {
        term.update(app, |v, cx| {
            assert!(v.hovered_link.is_some());
            v.scrollbar_hover = true;
            v.scrollbar_drag = Some(4.0);
            v.scrollbar_recent = true;
            v.bell_at = Some(std::time::Instant::now());
            v.restartable = true;
            v.local_launch = Some(LocalLaunch {
                spec: Arc::new(|cols, rows| nekoterm_core::SpawnSpec {
                    exec: "/bin/sh".into(),
                    args: vec!["-c".into(), "true".into()],
                    cwd: None,
                    env: Vec::new(),
                    cols,
                    rows,
                }),
                post_input: None,
                shell_kind: None,
            });
            v.restart(cx);
            assert!(v.hovered_link.is_none());
            assert!(v.scrollbar_drag.is_none());
            assert!(!v.scrollbar_hover);
            assert!(!v.scrollbar_recent);
            assert!(v.scrollbar_recent_task.is_none());
            assert!(v.bell_at.is_none());
            assert!(v.bell_task.is_none());
        });
    });
}

#[gpui::test]
fn scrollbar_strip_does_not_hijack_mouse_reporting_or_right_edge_links(cx: &mut TestAppContext) {
    let (term, out, sess) = cx.update(|cx| spawn_view_recorded(cx, TermSettings::default()));
    let opened: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let opened_sub = opened.clone();
    cx.update(|cx| {
        cx.subscribe(&term, move |_e, ev: &ViewEvent, _cx| {
            if let ViewEvent::OpenLink(u) = ev {
                opened_sub.lock().expect("lock").push(u.clone());
            }
        })
        .detach();
    });
    let t2 = term.clone();
    let (_, cx) = cx.add_window_view(move |_, _| SinglePane { term: t2 });
    cx.simulate_resize(size(px(600.0), px(240.0)));
    cx.run_until_parked();

    let cols = cx.update(|_, app| term.read(app).terminal().expect("term").size().0 as usize);
    let url = "https://example.com/edge";
    let pad = " ".repeat(cols.saturating_sub(url.len()));
    let mut payload = String::new();
    for i in 0..80 {
        payload.push_str(&format!("row-{i}\r\n"));
    }
    payload.push_str(&pad);
    payload.push_str(url);
    out.send(SessionEvent::Output(bytes::Bytes::from(payload)))
        .expect("parser alive");
    wait_for_screen_contains(&term, url, cx);

    let right_edge_pt = cx.update(|_, app| {
        let v = term.read(app);
        let b = v.bounds.expect("bounds");
        let l = v.layout().expect("layout");
        let bottom_row = v.frame.snap.rows.len().saturating_sub(1);
        point(
            b.right() - px(SCROLLBAR_MARGIN + SCROLLBAR_WIDTH * 0.5),
            l.origin.y + l.lh * bottom_row as f32 + l.lh * 0.5,
        )
    });

    // Ctrl+Click on a right-edge link with history_size > 0 emits OpenLink (not swallowed by scrollbar).
    let link_mod = Modifiers {
        control: true,
        ..Modifiers::none()
    };
    cx.simulate_mouse_move(right_edge_pt, None, link_mod);
    cx.simulate_mouse_down(right_edge_pt, MouseButton::Left, link_mod);
    cx.simulate_mouse_up(right_edge_pt, MouseButton::Left, link_mod);
    cx.run_until_parked();
    assert_eq!(opened.lock().expect("lock").as_slice(), [url]);
    assert!(cx.update(|_, app| term.read(app).scrollbar_drag.is_none()));

    // Double-click in the scrollbar strip does not start scrollbar_drag.
    cx.simulate_mouse_move(right_edge_pt, None, Modifiers::none());
    cx.simulate_event(gpui::MouseDownEvent {
        position: right_edge_pt,
        modifiers: Modifiers::none(),
        button: MouseButton::Left,
        click_count: 2,
        first_mouse: false,
    });
    cx.simulate_mouse_up(right_edge_pt, MouseButton::Left, Modifiers::none());
    cx.run_until_parked();
    assert!(cx.update(|_, app| term.read(app).scrollbar_drag.is_none()));

    // SGR mouse reporting on primary screen with history_size > 0 sends right-edge click to session.
    out.send(SessionEvent::Output(bytes::Bytes::from_static(
        b"\x1b[?1000h\x1b[?1006h mouse-ready",
    )))
    .expect("parser alive");
    wait_for_screen_contains(&term, "mouse-ready", cx);
    sess.writes.lock().expect("lock").clear();

    cx.simulate_mouse_move(right_edge_pt, None, Modifiers::none());
    cx.run_until_parked();
    cx.update(|_, app| {
        assert!(
            !term.read(app).scrollbar_hover,
            "mouse reporting on live screen must not activate scrollbar_hover"
        );
    });
    cx.simulate_mouse_down(right_edge_pt, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_up(right_edge_pt, MouseButton::Left, Modifiers::none());
    cx.run_until_parked();

    let writes = sess.writes.lock().expect("lock").clone();
    assert!(
        writes
            .iter()
            .any(|w| w.starts_with(b"\x1b[<0;") && w.ends_with(b"M")),
        "expected SGR left-press report sent to session, got {writes:?}"
    );
    assert!(cx.update(|_, app| term.read(app).scrollbar_drag.is_none()));
}

#[gpui::test]
fn wheel_scrolls_history_on_an_ended_pane_left_in_mouse_mode(cx: &mut TestAppContext) {
    let (term, out, sess) = cx.update(|cx| spawn_view_recorded(cx, TermSettings::default()));
    let t2 = term.clone();
    let (_, cx) = cx.add_window_view(move |_, _| SinglePane { term: t2 });
    cx.simulate_resize(size(px(600.0), px(240.0)));
    cx.run_until_parked();

    let mut payload = String::new();
    for i in 0..80 {
        payload.push_str(&format!("row-{i}\r\n"));
    }
    payload.push_str("\x1b[?1000h\x1b[?1006h mouse-ready");
    out.send(SessionEvent::Output(bytes::Bytes::from(payload)))
        .expect("parser alive");
    wait_for_screen_contains(&term, "mouse-ready", cx);
    out.send(SessionEvent::End(SessionEnd::ClosedByRemote))
        .expect("parser alive");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !cx.update(|_, app| term.read(app).lifecycle.is_ended()) {
        assert!(std::time::Instant::now() < deadline, "session did not end");
        std::thread::sleep(std::time::Duration::from_millis(5));
        // The wake task waits out the pacer on a timer; the test clock only moves when told to.
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(250));
        cx.run_until_parked();
    }
    sess.writes.lock().expect("lock").clear();

    let center = cx.update(|_, app| term.read(app).bounds.expect("bounds").center());
    cx.simulate_event(gpui::ScrollWheelEvent {
        position: center,
        delta: gpui::ScrollDelta::Lines(point(0.0, 3.0)),
        modifiers: Modifiers::none(),
        touch_phase: gpui::TouchPhase::Moved,
    });
    cx.run_until_parked();
    let offset = cx.update(|_, app| {
        term.read(app)
            .terminal()
            .expect("term")
            .term
            .lock()
            .grid()
            .display_offset()
    });
    assert!(offset > 0, "the wheel scrolled history on an ended pane");
    assert!(
        sess.writes.lock().expect("lock").is_empty(),
        "nothing is written to a dead session"
    );
}

#[gpui::test]
fn an_ended_pane_that_died_on_the_alternate_screen_is_still_not_read(cx: &mut TestAppContext) {
    let (term, out) = cx.update(|cx| spawn_view(cx, TermSettings::default()));
    let t2 = term.clone();
    let (_, cx) = cx.add_window_view(move |_, _| SinglePane { term: t2 });
    cx.simulate_resize(size(px(600.0), px(240.0)));
    cx.run_until_parked();

    out.send(SessionEvent::Output(bytes::Bytes::from_static(
        b"\x1b[?1049h\x1b[?1000h alt-ready",
    )))
    .expect("parser alive");
    wait_for_screen_contains(&term, "alt-ready", cx);
    out.send(SessionEvent::End(SessionEnd::ClosedByRemote))
        .expect("parser alive");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !cx.update(|_, app| term.read(app).lifecycle.is_ended()) {
        assert!(std::time::Instant::now() < deadline, "session did not end");
        std::thread::sleep(std::time::Duration::from_millis(5));
        // The wake task waits out the pacer on a timer; the test clock only moves when told to.
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(250));
        cx.run_until_parked();
    }
    cx.update(|_, app| {
        assert!(
            term.read(app).current_input().is_none(),
            "the dead program's alternate grid is never read as an input line"
        );
    });
}

#[gpui::test]
fn local_file_link_ctrl_click_emits_open_file_link_only_when_enabled(cx: &mut TestAppContext) {
    let (term, out) = cx.update(|cx| spawn_view(cx, TermSettings::default()));
    let opened_files: Arc<Mutex<Vec<crate::term_menu::FileLink>>> =
        Arc::new(Mutex::new(Vec::new()));
    let opened_files_sub = opened_files.clone();
    cx.update(|cx| {
        cx.subscribe(&term, move |_, ev: &ViewEvent, _| {
            if let ViewEvent::OpenFileLink(f) = ev {
                opened_files_sub.lock().expect("lock").push(f.clone());
            }
        })
        .detach();
    });

    let t2 = term.clone();
    let (_, cx) = cx.add_window_view(move |_, _| SinglePane { term: t2 });
    cx.simulate_resize(size(px(640.0), px(200.0)));
    cx.run_until_parked();

    out.send(SessionEvent::Output(bytes::Bytes::from_static(
        b" --> src/view.rs:42:10\r\n",
    )))
    .expect("parser alive");
    wait_for_screen_contains(&term, "src/view.rs:42:10", cx);

    let click_pt = cx.update(|_, app| {
        let l = term.read(app).layout().expect("layout");
        point(l.origin.x + l.cw * 8.0, l.origin.y + l.lh * 0.5)
    });
    let link_mod = Modifiers {
        control: true,
        ..Modifiers::none()
    };

    // Disabled by default (SSH / containers / etc.): neither hover nor click matches file paths.
    cx.simulate_mouse_move(click_pt, None, link_mod);
    cx.run_until_parked();
    cx.update(|_, app| {
        assert!(term.read(app).hovered_link.is_none());
    });
    cx.simulate_mouse_down(click_pt, MouseButton::Left, link_mod);
    cx.simulate_mouse_up(click_pt, MouseButton::Left, link_mod);
    cx.run_until_parked();
    assert!(opened_files.lock().expect("lock").is_empty());

    // Enabled on plain local shells: Ctrl+hover underlines and Ctrl+click emits OpenFileLink.
    cx.update(|_, app| {
        term.update(app, |v, _| v.set_local_file_links(true));
    });
    cx.simulate_mouse_move(click_pt, None, link_mod);
    cx.run_until_parked();
    cx.update(|_, app| {
        let h = term.read(app).hovered_link.as_ref().expect("file link");
        assert_eq!(
            h.as_file(),
            Some(&crate::term_menu::FileLink {
                path: "src/view.rs".into(),
                line: Some(42),
                col: Some(10),
            })
        );
    });
    cx.simulate_mouse_down(click_pt, MouseButton::Left, link_mod);
    cx.simulate_mouse_up(click_pt, MouseButton::Left, link_mod);
    cx.run_until_parked();
    assert_eq!(
        opened_files.lock().expect("lock").as_slice(),
        [crate::term_menu::FileLink {
            path: "src/view.rs".into(),
            line: Some(42),
            col: Some(10),
        }]
    );
}

#[gpui::test]
fn copy_mode_motions_visual_yank_zero_pty_leak_and_esc_restore(cx: &mut TestAppContext) {
    let (term, out, sess) = cx.update(|cx| spawn_view_recorded(cx, TermSettings::default()));
    let mode_events = Arc::new(Mutex::new(0usize));
    let mode_events_sub = mode_events.clone();
    cx.update(|cx| {
        cx.subscribe(&term, move |_, ev: &ViewEvent, _| {
            if matches!(ev, ViewEvent::ModeChanged) {
                *mode_events_sub.lock().expect("lock") += 1;
            }
        })
        .detach();
    });

    let t2 = term.clone();
    let (_, cx) = cx.add_window_view(move |_, _| SinglePane { term: t2 });
    cx.simulate_resize(size(px(640.0), px(220.0)));
    cx.run_until_parked();

    let mut body = String::new();
    for i in 0..30 {
        body.push_str(&format!("row{i:02} hello world\r\n"));
    }
    out.send(SessionEvent::Output(bytes::Bytes::from(body)))
        .expect("parser alive");
    wait_for_screen_contains(&term, "row29 hello world", cx);

    // Focus terminal and clear any recorded PTY writes before entering Copy Mode.
    cx.update(|window, app| {
        let fh = term.read(app).focus.clone();
        window.focus(&fh);
        term.update(app, |v, cx| v.enter_copy_mode(window, cx));
    });
    cx.run_until_parked();
    sess.writes.lock().expect("lock").clear();

    cx.update(|_, app| {
        let v = term.read(app);
        assert!(v.copy_mode_active_for_test());
        assert_eq!(v.mode_badge(), Some("COPY"));
    });
    assert!(*mode_events.lock().expect("lock") >= 1);

    // `gg` scrolls to top of scrollback.
    cx.simulate_keystrokes("g g");
    cx.run_until_parked();
    let scrolled_top = cx.update(|_, app| term.read(app).scrollback_offset());
    assert!(scrolled_top > 0, "gg must scroll into scrollback");

    // `v` starts visual char mode; first Escape clears visual only; second Escape exits and
    // restores display_offset back to 0.
    cx.simulate_keystrokes("v l l");
    cx.run_until_parked();
    cx.update(|_, app| {
        assert_eq!(term.read(app).mode_badge(), Some("VISUAL"));
    });

    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    cx.update(|_, app| {
        let v = term.read(app);
        assert!(v.copy_mode_active_for_test());
        assert_eq!(v.mode_badge(), Some("COPY"));
        assert!(v.selection_text().is_none());
    });

    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    cx.update(|_, app| {
        let v = term.read(app);
        assert!(!v.copy_mode_active_for_test());
        assert_eq!(v.mode_badge(), None);
        assert_eq!(
            v.scrollback_offset(),
            0,
            "Escape exit must restore saved display_offset"
        );
    });

    // Re-enter Copy Mode, jump to top (`gg`), move to "hello" (`w`), select 5 chars (`v l l l l`),
    // yank (`y`): clipboard receives "hello", Copy Mode exits, display_offset restores to 0.
    cx.update(|window, app| {
        term.update(app, |v, cx| v.enter_copy_mode(window, cx));
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("g g w v l l l l y");
    cx.run_until_parked();

    cx.update(|_, app| {
        let v = term.read(app);
        assert!(!v.copy_mode_active_for_test());
        assert_eq!(v.mode_badge(), None);
        assert_eq!(v.scrollback_offset(), 0);
        let clip = app
            .read_from_clipboard()
            .and_then(|item| item.text())
            .unwrap_or_default();
        assert_eq!(clip, "hello");
    });

    // Works on Observe panes too without leaking any bytes to the PTY.
    cx.update(|window, app| {
        term.update(app, |v, cx| {
            v.set_observe(true, cx);
            v.enter_copy_mode(window, cx);
        });
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("k k q");
    cx.run_until_parked();
    cx.update(|_, app| {
        assert!(!term.read(app).copy_mode_active_for_test());
    });

    assert!(
        sess.writes.lock().expect("lock").is_empty(),
        "Copy Mode must never leak any bytes to the PTY"
    );
}

#[gpui::test]
fn quick_select_copy_paste_observe_block_and_cancel(cx: &mut TestAppContext) {
    let (term, out, sess) = cx.update(|cx| spawn_view_recorded(cx, TermSettings::default()));
    let pasted: Arc<Mutex<Vec<(String, bool)>>> = Arc::new(Mutex::new(Vec::new()));
    let notices: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let pasted_sub = pasted.clone();
    let notices_sub = notices.clone();
    cx.update(|cx| {
        cx.subscribe(&term, move |_, ev: &ViewEvent, _| match ev {
            ViewEvent::PasteRequested {
                text, broadcast, ..
            } => pasted_sub
                .lock()
                .expect("lock")
                .push((text.clone(), *broadcast)),
            ViewEvent::Notice(msg) => notices_sub.lock().expect("lock").push(msg.clone()),
            _ => {}
        })
        .detach();
    });

    let t2 = term.clone();
    let (_, cx) = cx.add_window_view(move |_, _| SinglePane { term: t2 });
    cx.simulate_resize(size(px(640.0), px(200.0)));
    cx.run_until_parked();

    // Empty viewport shows notice instead of opening an empty overlay.
    cx.update(|window, app| {
        let fh = term.read(app).focus.clone();
        window.focus(&fh);
        term.update(app, |v, cx| v.enter_quick_select(window, cx));
    });
    cx.run_until_parked();
    cx.update(|_, app| {
        assert_eq!(term.read(app).mode_badge(), None);
        assert!(term.read(app).quick_select_hints_for_test().is_none());
    });
    assert!(
        notices
            .lock()
            .expect("lock")
            .iter()
            .any(|m| m.contains("No selectable items"))
    );

    // Feed a URL and a git commit hash.
    out.send(SessionEvent::Output(bytes::Bytes::from_static(
        b"Visit https://example.com/release commit 549107e2\r\n",
    )))
    .expect("parser alive");
    wait_for_screen_contains(&term, "549107e2", cx);
    sess.writes.lock().expect("lock").clear();

    // Enter Quick-Select -> 2 hints ("a" for URL, "s" for hash).
    cx.update(|window, app| {
        term.update(app, |v, cx| v.enter_quick_select(window, cx));
    });
    cx.run_until_parked();
    cx.update(|_, app| {
        let v = term.read(app);
        assert_eq!(v.mode_badge(), Some("HINTS"));
        let hints = v.quick_select_hints_for_test().expect("hints");
        assert_eq!(hints.len(), 2);
        assert_eq!(hints[0].label, "a");
        assert_eq!(hints[0].value, "https://example.com/release");
        assert_eq!(hints[1].label, "s");
        assert_eq!(hints[1].value, "549107e2");
    });

    // Lowercase `a` copies URL to clipboard and closes overlay.
    cx.simulate_keystrokes("a");
    cx.run_until_parked();
    cx.update(|_, app| {
        assert_eq!(term.read(app).mode_badge(), None);
        let clip = app
            .read_from_clipboard()
            .and_then(|item| item.text())
            .unwrap_or_default();
        assert_eq!(clip, "https://example.com/release");
    });
    assert!(pasted.lock().expect("lock").is_empty());

    // Uppercase `S` (Shift+s) emits PasteRequested (broadcast: false) for the hash.
    cx.update(|window, app| {
        term.update(app, |v, cx| v.enter_quick_select(window, cx));
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("shift-s");
    cx.run_until_parked();
    cx.update(|_, app| {
        assert_eq!(term.read(app).mode_badge(), None);
    });
    assert_eq!(
        pasted.lock().expect("lock").as_slice(),
        [("549107e2".to_string(), false)]
    );

    // Observe mode blocks Quick-Select paste and emits the observe notice instead.
    pasted.lock().expect("lock").clear();
    notices.lock().expect("lock").clear();
    cx.update(|window, app| {
        term.update(app, |v, cx| {
            v.set_observe(true, cx);
            v.enter_quick_select(window, cx);
        });
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("shift-s");
    cx.run_until_parked();
    assert!(
        pasted.lock().expect("lock").is_empty(),
        "Observe mode must block Quick-Select paste"
    );
    assert!(
        !notices.lock().expect("lock").is_empty(),
        "Observe mode must emit a blocked notice"
    );

    // Escape and mouse click both cancel Quick-Select cleanly.
    cx.update(|window, app| {
        term.update(app, |v, cx| {
            v.set_observe(false, cx);
            v.enter_quick_select(window, cx);
        });
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    cx.update(|_, app| {
        assert_eq!(term.read(app).mode_badge(), None);
    });

    cx.update(|window, app| {
        term.update(app, |v, cx| v.enter_quick_select(window, cx));
    });
    cx.run_until_parked();
    let click_pt = cx.update(|_, app| {
        let l = term.read(app).layout().expect("layout");
        point(l.origin.x + l.cw * 2.0, l.origin.y + l.lh * 0.5)
    });
    cx.simulate_mouse_down(click_pt, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_up(click_pt, MouseButton::Left, Modifiers::none());
    cx.run_until_parked();
    cx.update(|_, app| {
        assert_eq!(term.read(app).mode_badge(), None);
    });
    assert!(
        sess.writes.lock().expect("lock").is_empty(),
        "Quick-Select must never write raw keys directly to PTY"
    );
}

#[gpui::test]
fn quick_select_cancels_on_live_output_and_click_dismiss_does_not_report_to_mouse_app(
    cx: &mut TestAppContext,
) {
    let (term, out, sess) = cx.update(|cx| spawn_view_recorded(cx, TermSettings::default()));
    let pasted: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let pasted_sub = pasted.clone();
    cx.update(|cx| {
        cx.subscribe(&term, move |_, ev: &ViewEvent, _| {
            if let ViewEvent::PasteRequested { text, .. } = ev {
                pasted_sub.lock().expect("lock").push(text.clone());
            }
        })
        .detach();
    });

    let t2 = term.clone();
    let (_, cx) = cx.add_window_view(move |_, _| SinglePane { term: t2 });
    cx.simulate_resize(size(px(640.0), px(200.0)));
    cx.run_until_parked();

    // Enable X11 mouse reporting (`\x1b[?1000h`) and print a selectable URL.
    out.send(SessionEvent::Output(bytes::Bytes::from_static(
        b"\x1b[?1000hVisit https://example.com/first\r\n",
    )))
    .expect("parser alive");
    wait_for_screen_contains(&term, "https://example.com/first", cx);
    sess.writes.lock().expect("lock").clear();

    // 1. Open Quick-Select, then dismiss via left click: overlay closes and NO mouse report
    // reaches the PTY app.
    cx.update(|window, app| {
        let fh = term.read(app).focus.clone();
        window.focus(&fh);
        term.update(app, |v, cx| v.enter_quick_select(window, cx));
    });
    cx.run_until_parked();
    cx.update(|_, app| {
        assert_eq!(term.read(app).mode_badge(), Some("HINTS"));
    });
    let click_pt = cx.update(|_, app| {
        let l = term.read(app).layout().expect("layout");
        point(l.origin.x + l.cw * 4.0, l.origin.y + l.lh * 0.5)
    });
    cx.simulate_mouse_down(click_pt, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_up(click_pt, MouseButton::Left, Modifiers::none());
    cx.run_until_parked();
    cx.update(|_, app| {
        assert_eq!(term.read(app).mode_badge(), None);
    });
    assert!(
        sess.writes.lock().expect("lock").is_empty(),
        "dismissing Quick-Select by click must not leak mouse report bytes to PTY"
    );

    // 2. Open Quick-Select, then live PTY output arrives: Quick-Select auto-cancels so typing
    // `Shift-A` cannot paste stale text!
    cx.update(|window, app| {
        term.update(app, |v, cx| v.enter_quick_select(window, cx));
    });
    cx.run_until_parked();
    cx.update(|_, app| {
        assert_eq!(term.read(app).mode_badge(), Some("HINTS"));
    });

    out.send(SessionEvent::Output(bytes::Bytes::from_static(
        b"new output https://example.com/second\r\n",
    )))
    .expect("parser alive");
    wait_for_screen_contains(&term, "https://example.com/second", cx);
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(250));
    cx.run_until_parked();

    cx.update(|_, app| {
        assert_eq!(
            term.read(app).mode_badge(),
            None,
            "incoming PTY output must invalidate and cancel stale Quick-Select overlay"
        );
    });
    assert!(pasted.lock().expect("lock").is_empty());
}

#[gpui::test]
fn copy_mode_ctrl_shift_c_copies_without_exiting_and_clear_scrollback_reconciles_visual(
    cx: &mut TestAppContext,
) {
    let (term, out, sess) = cx.update(|cx| spawn_view_recorded(cx, TermSettings::default()));
    let t2 = term.clone();
    let (_, cx) = cx.add_window_view(move |_, _| SinglePane { term: t2 });
    cx.simulate_resize(size(px(640.0), px(200.0)));
    cx.run_until_parked();

    let mut body = String::new();
    for i in 0..25 {
        body.push_str(&format!("line{i:02} alpha beta\r\n"));
    }
    out.send(SessionEvent::Output(bytes::Bytes::from(body)))
        .expect("parser alive");
    wait_for_screen_contains(&term, "line24 alpha beta", cx);
    sess.writes.lock().expect("lock").clear();

    cx.update(|window, app| {
        let fh = term.read(app).focus.clone();
        window.focus(&fh);
        term.update(app, |v, cx| v.enter_copy_mode(window, cx));
    });
    cx.run_until_parked();

    // Jump to top, move to "alpha", select 5 chars (`v l l l l`), press Ctrl+Shift+C.
    cx.simulate_keystrokes("g g w v l l l l ctrl-shift-c");
    cx.run_until_parked();
    cx.update(|_, app| {
        let v = term.read(app);
        assert!(
            v.copy_mode_active_for_test(),
            "Ctrl+Shift+C must keep Copy Mode active"
        );
        assert_eq!(
            v.mode_badge(),
            Some("VISUAL"),
            "Ctrl+Shift+C must keep visual selection active"
        );
        assert_eq!(v.selection_text().as_deref(), Some("alpha"));
        let clip = app
            .read_from_clipboard()
            .and_then(|item| item.text())
            .unwrap_or_default();
        assert_eq!(clip, "alpha");
    });

    // Clearing scrollback drops the selection; Copy Mode reconciles badge back to "COPY"
    // without panicking, and `v` immediately starts a new visual selection.
    cx.update(|_, app| {
        term.update(app, |v, cx| {
            let _ = v.clear_scrollback(cx);
        });
    });
    cx.run_until_parked();
    cx.update(|_, app| {
        let v = term.read(app);
        assert!(v.copy_mode_active_for_test());
        assert_eq!(v.mode_badge(), Some("COPY"));
    });
    cx.simulate_keystrokes("v");
    cx.run_until_parked();
    cx.update(|_, app| {
        assert_eq!(term.read(app).mode_badge(), Some("VISUAL"));
    });
    assert!(
        sess.writes.lock().expect("lock").is_empty(),
        "no bytes leaked to PTY"
    );
}
