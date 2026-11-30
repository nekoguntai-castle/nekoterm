//! Copy on select copies only when the user makes or changes a selection (rc.4 on-screen item 3):
//! a mouse release somewhere else (a tab, the sidebar, another pane) must never copy a selection
//! that was already there, or it overwrites what the user copied since.

use super::*;
use crate::session::{EventSource, Session, SessionEvent};
use gpui::{
    AppContext as _, Entity, IntoElement, MouseButton, ParentElement, Render, Styled,
    TestAppContext, VisualTestContext, div, point, px, size,
};
use std::sync::mpsc::{Receiver, Sender, channel};

struct NullSession;

impl Session for NullSession {
    fn write(&self, _data: &[u8]) {}
    fn resize(&self, _cols: u16, _rows: u16) {}
    fn close(&self) {}
}

struct Events(Receiver<SessionEvent>);

impl EventSource for Events {
    fn recv(&mut self) -> Option<SessionEvent> {
        self.0.recv().ok()
    }
}

/// A window with a strip on the left (standing in for the tab bar or another pane) and the
/// terminal on the right of it, from x = 200.
struct Probe {
    term: Entity<TerminalView>,
}

impl Render for Probe {
    fn render(&mut self, _w: &mut gpui::Window, _cx: &mut gpui::Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_row()
            .size_full()
            .child(div().w(px(200.0)).h_full())
            .child(div().flex_1().h_full().child(self.term.clone()))
    }
}

fn rig(
    cx: &mut TestAppContext,
) -> (
    Entity<TerminalView>,
    Sender<SessionEvent>,
    &mut VisualTestContext,
) {
    let (out, rx) = channel();
    let term = cx.update(|cx| {
        cx.new(|cx| {
            let settings = TermSettings {
                copy_on_select: true,
                ..TermSettings::default()
            };
            TerminalView::from_connected_with(
                settings,
                Arc::new(Theme::default()),
                "probe".into(),
                Connected {
                    session: Arc::new(NullSession),
                    events: Box::new(Events(rx)),
                },
                None,
                60,
                20,
                cx,
            )
        })
    });
    let t2 = term.clone();
    let (_, cx) = cx.add_window_view(move |_, _| Probe { term: t2 });
    cx.simulate_resize(size(px(900.0), px(500.0)));
    cx.run_until_parked();
    (term, out, cx)
}

/// Wait until the parser has put `text` on the screen.
fn wait_for_text(term: &Entity<TerminalView>, text: &str, cx: &mut VisualTestContext) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let found = cx.update(|_, app| {
            term.read(app).terminal().is_some_and(|t| {
                let g = t.term.lock();
                let line = g.bounds_to_string(
                    GridPoint::new(
                        alacritty_terminal::index::Line(0),
                        alacritty_terminal::index::Column(0),
                    ),
                    GridPoint::new(alacritty_terminal::index::Line(0), g.last_column()),
                );
                line.contains(text)
            })
        });
        if found {
            return;
        }
        assert!(std::time::Instant::now() < deadline, "no output on screen");
        std::thread::sleep(std::time::Duration::from_millis(5));
        cx.run_until_parked();
    }
}

fn clip(cx: &mut VisualTestContext) -> Option<String> {
    cx.read_from_clipboard().and_then(|c| c.text())
}

/// Drag across the first terminal row: a selection made by the user.
fn drag_select(cx: &mut VisualTestContext) {
    let m = gpui::Modifiers::none();
    cx.simulate_mouse_down(point(px(203.0), px(6.0)), MouseButton::Left, m);
    cx.simulate_mouse_move(point(px(260.0), px(6.0)), MouseButton::Left, m);
    cx.simulate_mouse_up(point(px(260.0), px(6.0)), MouseButton::Left, m);
    cx.run_until_parked();
}

#[gpui::test]
fn a_click_elsewhere_never_copies_a_selection_that_was_already_there(cx: &mut TestAppContext) {
    let (term, out, cx) = rig(cx);
    out.send(SessionEvent::Output(bytes::Bytes::from_static(
        b"hello selection world",
    )))
    .expect("parser alive");
    wait_for_text(&term, "hello", cx);

    drag_select(cx);
    let first = clip(cx).unwrap_or_default();
    assert!(
        first.starts_with("hello"),
        "the user's selection was copied: {first:?}"
    );

    // The user copies something else, then clicks a tab (outside the terminal): the selection
    // is still there, and must not be copied again.
    cx.write_to_clipboard(gpui::ClipboardItem::new_string("newer".into()));
    let m = gpui::Modifiers::none();
    cx.simulate_mouse_down(point(px(50.0), px(50.0)), MouseButton::Left, m);
    cx.simulate_mouse_up(point(px(50.0), px(50.0)), MouseButton::Left, m);
    cx.run_until_parked();
    assert!(
        cx.update(|_, app| term.read(app).selection_text().is_some()),
        "the selection stays"
    );
    assert_eq!(
        clip(cx).as_deref(),
        Some("newer"),
        "a click elsewhere copied again"
    );

    // A drag that starts outside and ends over the terminal is not a selection gesture either.
    cx.simulate_mouse_down(point(px(50.0), px(6.0)), MouseButton::Left, m);
    cx.simulate_mouse_move(point(px(300.0), px(6.0)), MouseButton::Left, m);
    cx.simulate_mouse_up(point(px(300.0), px(6.0)), MouseButton::Left, m);
    cx.run_until_parked();
    assert_eq!(
        clip(cx).as_deref(),
        Some("newer"),
        "a drag from elsewhere copied"
    );

    // A re-render, a resize, or the view being shown again copies nothing.
    cx.simulate_resize(size(px(800.0), px(480.0)));
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    assert_eq!(clip(cx).as_deref(), Some("newer"));

    // A new selection by the user is copied.
    drag_select(cx);
    assert!(clip(cx).unwrap_or_default().starts_with("hello"));
}
