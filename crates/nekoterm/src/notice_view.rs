//! Two kinds of tab that hold no session: the "What's new" tab shown once after an update, and a
//! Reconnect tab, the placeholder for a session that was open before the update restarted
//! NekoTerm. Neither connects to anything by itself: the Reconnect tab waits for Enter or a click
//! and then asks the window to open the session the usual way (with all the usual questions:
//! host key, unlock, password).
//!
//! The text shown is untrusted (release notes come from a server, titles from remote programs):
//! it was written out and bounded before it got here (`update::restore`), and is drawn as plain
//! text, never as markup or a link.

use crate::ui::palette::{self, hsla};
use crate::ui::scroll::scroll_container;
use crate::ui::widgets::{ButtonKind, button};
use crate::update::restore::{TabKind, TabRecord};
use crate::whats_new::WhatsNew;
use gpui::{
    Context, EventEmitter, FocusHandle, Focusable, InteractiveElement, IntoElement, KeyDownEvent,
    ParentElement, Render, ScrollHandle, Styled, Window, div, px,
};

pub enum NoticeKind {
    WhatsNew(WhatsNew),
    /// A session from before the update; Reconnect opens it and closes this tab.
    Reconnect(TabRecord),
}

pub enum NoticeEvent {
    Reconnect,
}

pub struct NoticeView {
    kind: NoticeKind,
    gate: ReconnectGate,
    focus: FocusHandle,
    scroll: ScrollHandle,
}

impl EventEmitter<NoticeEvent> for NoticeView {}

impl Focusable for NoticeView {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

/// The tab's title.
pub fn title_of(kind: &NoticeKind) -> String {
    match kind {
        NoticeKind::WhatsNew(w) => format!("What's new in {}", w.version),
        NoticeKind::Reconnect(r) => {
            if let Some(n) = &r.name {
                n.clone()
            } else if r.title.is_empty() {
                "Reconnect".to_string()
            } else {
                r.title.clone()
            }
        }
    }
}

/// What the Reconnect tab says about the session it stands for (no address is shown: it may be
/// long, and the title already names it).
pub fn describe(r: &TabRecord) -> &'static str {
    match r.kind {
        TabKind::Local => "A local shell",
        TabKind::Bookmark { .. } => "A saved connection",
        TabKind::Quick { .. } => "A quick connect",
    }
}

/// The address a Reconnect tab shows, so the tab's title (which a planted file could set to
/// anything) is never the only thing saying where Reconnect goes: written out and cut to one
/// line. Only a quick connect has one; a bookmark is opened by its id, and the tab says so.
pub fn address_of(r: &TabRecord) -> Option<String> {
    match &r.kind {
        TabKind::Quick { text } => Some(nekoterm_core::update::text::title(text, ADDRESS_MAX)),
        TabKind::Local | TabKind::Bookmark { .. } => None,
    }
}

/// Most characters of an address shown.
const ADDRESS_MAX: usize = 80;

/// Enter on a Reconnect tab: a plain Enter pressed once. A held key repeats, and the repeat must
/// not reconnect (or reconnect again) behind the person's back.
pub fn enter_reconnects(key: &str, ctrl: bool, alt: bool, shift: bool, held: bool) -> bool {
    key == "enter" && !ctrl && !alt && !shift && !held
}

/// Whether a Reconnect press may start a connect. The connect is asynchronous (it prepares the
/// bookmark off the UI thread), so a second press before it answers must not start another one.
#[derive(Debug, Default)]
pub struct ReconnectGate {
    busy: bool,
}

impl ReconnectGate {
    /// True when this press starts the connect; false while one is already in flight.
    pub fn begin(&mut self) -> bool {
        !std::mem::replace(&mut self.busy, true)
    }

    /// The connect answered (it opened, asked a question, or failed): the next press may retry.
    pub fn end(&mut self) {
        self.busy = false;
    }
}

impl NoticeView {
    pub fn new(kind: NoticeKind, cx: &mut Context<Self>) -> NoticeView {
        NoticeView {
            kind,
            gate: ReconnectGate::default(),
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
        }
    }

    pub fn title(&self) -> String {
        title_of(&self.kind)
    }

    /// A Reconnect press: true when it may start a connect (none is in flight).
    pub fn begin_reconnect(&mut self) -> bool {
        self.gate.begin()
    }

    /// The connect answered; the next press may retry.
    pub fn end_reconnect(&mut self) {
        self.gate.end();
    }

    /// The record of a Reconnect tab (what the next update writes down again), or None.
    pub fn record(&self) -> Option<&TabRecord> {
        match &self.kind {
            NoticeKind::Reconnect(r) => Some(r),
            NoticeKind::WhatsNew(_) => None,
        }
    }

    pub fn handles(&self) -> Vec<FocusHandle> {
        vec![self.focus.clone()]
    }

    fn on_key(&mut self, ev: &KeyDownEvent, _w: &mut Window, cx: &mut Context<Self>) {
        let m = ev.keystroke.modifiers;
        if matches!(self.kind, NoticeKind::Reconnect(_))
            && enter_reconnects(&ev.keystroke.key, m.control, m.alt, m.shift, ev.is_held)
        {
            cx.stop_propagation();
            cx.emit(NoticeEvent::Reconnect);
        }
    }
}

impl Render for NoticeView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        let mut col = div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .p(px(24.0))
            .max_w(px(760.0))
            .text_color(hsla(p.text));
        match &self.kind {
            NoticeKind::WhatsNew(w) => {
                col = col.child(
                    div()
                        .text_size(px(20.0))
                        .child(format!("What's new in {}", w.version)),
                );
                col = col.child(
                    div()
                        .text_color(hsla(p.text_dim))
                        .child("NekoTerm was updated. This is what changed in this version."),
                );
                if w.notes.is_empty() {
                    col = col.child(
                        div()
                            .text_color(hsla(p.text_dim))
                            .child("This release has no notes."),
                    );
                } else {
                    let mut lines = div().flex().flex_col().px_2().py_1().text_size(px(13.0));
                    for line in w.notes.lines() {
                        lines = lines.child(div().min_h(px(8.0)).child(line.to_string()));
                    }
                    col = col.child(
                        scroll_container("whats-new-notes", &self.scroll, &p)
                            .max_h(px(420.0))
                            .border_1()
                            .border_color(hsla(p.border))
                            .rounded(px(4.0))
                            .child(lines),
                    );
                }
                col = col.child(div().text_color(hsla(p.text_dim)).child(
                    "Close this tab with Ctrl+Shift+X when you are done. It is not shown again.",
                ));
            }
            NoticeKind::Reconnect(r) => {
                col = col.child(div().text_size(px(20.0)).child(title_of(&self.kind)));
                col = col.child(div().text_color(hsla(p.text_dim)).child(format!(
                    "{} that was open before NekoTerm updated. It is not connected: nothing reconnects by itself, and no password was kept.",
                    describe(r)
                )));
                if let Some(a) = address_of(r) {
                    col = col.child(div().child(format!("Address: {a}")));
                }
                col = col.child(
                    div()
                        .flex()
                        .gap(px(8.0))
                        .child(button(
                            "restored-reconnect",
                            "Reconnect",
                            ButtonKind::Primary,
                            true,
                            &p,
                            cx.listener(|_this, _e: &gpui::ClickEvent, _w, cx| {
                                cx.emit(NoticeEvent::Reconnect)
                            }),
                        ))
                        .child(
                            div()
                                .text_color(hsla(p.text_dim))
                                .child("or press Enter. Ctrl+Shift+X closes this tab."),
                        ),
                );
            }
        }
        div()
            .id("notice-view")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            .size_full()
            .bg(hsla(p.bg))
            .child(col)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quick(text: &str) -> TabRecord {
        TabRecord::new(TabKind::Quick { text: text.into() }, "prod").unwrap()
    }

    #[test]
    fn a_quick_connect_tab_shows_its_address_written_out_and_cut() {
        assert_eq!(
            address_of(&quick("me@host:2222")).as_deref(),
            Some("me@host:2222")
        );
        let hostile = address_of(&quick("a\u{202e}b\nc")).unwrap();
        assert!(
            !hostile.contains('\u{202e}') && !hostile.contains('\n'),
            "{hostile}"
        );
        let long = address_of(&quick(&"h".repeat(400))).unwrap();
        assert!(long.chars().count() <= 81, "{}", long.chars().count());
        let b = TabRecord::new(TabKind::Bookmark { id: "b1".into() }, "prod").unwrap();
        assert_eq!(address_of(&b), None);
        assert_eq!(
            address_of(&TabRecord::new(TabKind::Local, "").unwrap()),
            None
        );
    }

    #[test]
    fn enter_reconnects_once_and_a_held_key_does_not() {
        assert!(enter_reconnects("enter", false, false, false, false));
        assert!(
            !enter_reconnects("enter", false, false, false, true),
            "key repeat"
        );
        assert!(!enter_reconnects("enter", true, false, false, false));
        assert!(!enter_reconnects("enter", false, true, false, false));
        assert!(!enter_reconnects("enter", false, false, true, false));
        assert!(!enter_reconnects("a", false, false, false, false));
    }

    #[test]
    fn a_second_reconnect_press_waits_for_the_first_to_answer() {
        let mut g = ReconnectGate::default();
        assert!(g.begin());
        assert!(!g.begin(), "in flight: a second press starts nothing");
        g.end();
        assert!(
            g.begin(),
            "after a failed or finished connect the user can retry"
        );
    }
}
