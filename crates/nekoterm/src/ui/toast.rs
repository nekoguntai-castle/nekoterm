//! Toast notifications: a pure queue (testable) and the host view drawing it.

use crate::ui::palette::{Palette, hsla};
use gpui::{
    Context, EventEmitter, InteractiveElement, IntoElement, MouseButton, ParentElement, Render,
    StatefulInteractiveElement, Styled, Task, Window, div, px,
};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToastLevel {
    Info,
    Success,
    Warning,
    Error,
}

impl ToastLevel {
    pub fn lifetime(self) -> Duration {
        match self {
            ToastLevel::Error => Duration::from_secs(8),
            _ => Duration::from_secs(4),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Toast {
    pub id: u64,
    pub level: ToastLevel,
    pub text: String,
    pub action: Option<String>,
    pub expires: Instant,
}

pub const MAX_VISIBLE: usize = 4;
/// Widest a toast gets; longer text wraps (the text itself is capped by `display::message_text`).
pub const TOAST_WIDTH: f32 = 420.0;
const MAX_STORED: usize = 8;

#[derive(Default)]
pub struct ToastQueue {
    items: Vec<Toast>,
    next_id: u64,
}

impl ToastQueue {
    pub fn push(
        &mut self,
        now: Instant,
        level: ToastLevel,
        text: String,
        action: Option<String>,
    ) -> u64 {
        if let Some(last) = self.items.last_mut()
            && last.level == level
            && last.text == text
            && last.action == action
        {
            last.expires = now + level.lifetime();
            return last.id;
        }
        self.next_id += 1;
        let id = self.next_id;
        self.items.push(Toast {
            id,
            level,
            text,
            action,
            expires: now + level.lifetime(),
        });
        while self.items.len() > MAX_STORED {
            self.items.remove(0);
        }
        id
    }

    pub fn dismiss(&mut self, id: u64) -> bool {
        let n = self.items.len();
        self.items.retain(|t| t.id != id);
        self.items.len() != n
    }

    /// Drop expired toasts; true when something was removed.
    pub fn prune(&mut self, now: Instant) -> bool {
        let n = self.items.len();
        self.items.retain(|t| t.expires > now);
        self.items.len() != n
    }

    pub fn next_expiry(&self) -> Option<Instant> {
        self.items.iter().map(|t| t.expires).min()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// The newest `MAX_VISIBLE`, oldest first (newest at the bottom).
    pub fn visible(&self) -> &[Toast] {
        let n = self.items.len();
        &self.items[n.saturating_sub(MAX_VISIBLE)..]
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }
}

/// Where the stack of toasts is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Anchor {
    /// The corner, over the content (no dialog is open).
    BottomRight,
    /// Top centre, over the tab bar and clear of the dialog title: while a dialog is open its footer buttons are at the bottom
    /// of the dialog, usually right of centre, where a bottom-right toast would cover them.
    TopCentre,
}

/// The anchor for the toasts: out of the way of a dialog's footer while one is open.
pub fn anchor_for(modal_open: bool) -> Anchor {
    if modal_open {
        Anchor::TopCentre
    } else {
        Anchor::BottomRight
    }
}

pub enum ToastEvent {
    Action { id: u64, label: String },
}

pub struct ToastHost {
    queue: ToastQueue,
    palette: Palette,
    timer: Option<Task<()>>,
    anchor: Anchor,
}

impl EventEmitter<ToastEvent> for ToastHost {}

impl ToastHost {
    pub fn new(palette: Palette) -> ToastHost {
        ToastHost {
            queue: ToastQueue::default(),
            palette,
            timer: None,
            anchor: Anchor::BottomRight,
        }
    }

    /// The owner pushes the current palette on each render; no notify needed.
    pub fn set_palette(&mut self, p: Palette) {
        self.palette = p;
    }

    /// The owner says where to draw on each render (no notify needed).
    pub fn set_anchor(&mut self, a: Anchor) {
        self.anchor = a;
    }

    pub fn push(&mut self, level: ToastLevel, text: String, cx: &mut Context<Self>) -> u64 {
        self.push_inner(level, text, None, cx)
    }

    pub fn push_with_action(
        &mut self,
        level: ToastLevel,
        text: String,
        action: String,
        cx: &mut Context<Self>,
    ) -> u64 {
        self.push_inner(level, text, Some(action), cx)
    }

    fn push_inner(
        &mut self,
        level: ToastLevel,
        text: String,
        action: Option<String>,
        cx: &mut Context<Self>,
    ) -> u64 {
        let id = self.queue.push(Instant::now(), level, text, action);
        self.ensure_timer(cx);
        cx.notify();
        id
    }

    pub fn dismiss(&mut self, id: u64, cx: &mut Context<Self>) {
        if self.queue.dismiss(id) {
            cx.notify();
        }
    }

    /// One timer task, alive only while toasts exist: sleeps until the earliest expiry.
    fn ensure_timer(&mut self, cx: &mut Context<Self>) {
        if self.timer.is_some() {
            return;
        }
        self.timer = Some(cx.spawn(async move |this, cx| {
            loop {
                let next = this.update(cx, |h, _| h.queue.next_expiry()).ok().flatten();
                let Some(at) = next else { break };
                let wait = at.saturating_duration_since(Instant::now());
                cx.background_executor()
                    .timer(wait + Duration::from_millis(5))
                    .await;
                let alive = this
                    .update(cx, |h, cx| {
                        if h.queue.prune(Instant::now()) {
                            cx.notify();
                        }
                    })
                    .is_ok();
                if !alive {
                    return;
                }
            }
            let _ = this.update(cx, |h, _| h.timer = None);
        }));
    }
}

impl Render for ToastHost {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.palette;
        let mut col = match self.anchor {
            Anchor::BottomRight => div()
                .absolute()
                .right(px(16.0))
                .bottom(px(16.0))
                .max_w(px(TOAST_WIDTH))
                .flex()
                .flex_col()
                .gap_2()
                .items_end(),
            // Full width and centred; the rows are the only things that take the mouse.
            Anchor::TopCentre => div()
                .absolute()
                .top(px(6.0))
                .left_0()
                .right_0()
                .flex()
                .flex_col()
                .gap_2()
                .items_center(),
        };
        for t in self.queue.visible() {
            let bar = match t.level {
                ToastLevel::Info => p.accent,
                ToastLevel::Success => p.ok,
                ToastLevel::Warning => p.warn,
                ToastLevel::Error => p.danger,
            };
            let id = t.id;
            let mut row = div()
                .id(("toast", id))
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .max_w(px(TOAST_WIDTH))
                .min_w_0()
                .overflow_hidden()
                .bg(hsla(p.raised))
                .border_1()
                .border_color(hsla(p.border))
                .rounded(px(4.0))
                .shadow_md()
                .text_size(px(13.0))
                .text_color(hsla(p.text))
                .child(div().w(px(4.0)).h_full().min_h(px(32.0)).bg(hsla(bar)))
                .child(div().flex_1().min_w_0().py_2().child(t.text.clone()));
            if let Some(label) = t.action.clone() {
                row = row.child(
                    div()
                        .id(("toast-action", id))
                        .px_2()
                        .py_1()
                        .cursor_pointer()
                        .text_color(hsla(p.accent_fg))
                        .hover(|s| s.bg(hsla(p.hover)))
                        .child(label.clone())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.emit(ToastEvent::Action {
                                id,
                                label: label.clone(),
                            });
                            this.dismiss(id, cx);
                        })),
                );
            }
            row = row.child(
                div()
                    .id(("toast-close", id))
                    .px_2()
                    .cursor_pointer()
                    .text_color(hsla(p.text_dim))
                    .hover(|s| s.text_color(hsla(p.text)))
                    .child("\u{00d7}")
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, _, cx| this.dismiss(id, cx))),
            );
            col = col.child(row);
        }
        col
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toasts_leave_the_corner_while_a_dialog_is_open() {
        assert_eq!(anchor_for(false), Anchor::BottomRight);
        assert_eq!(
            anchor_for(true),
            Anchor::TopCentre,
            "a bottom-right toast covers a dialog's footer buttons"
        );
    }

    #[test]
    fn expiry_depends_on_level_and_injected_time() {
        let t0 = Instant::now();
        let mut q = ToastQueue::default();
        q.push(t0, ToastLevel::Info, "a".into(), None);
        q.push(t0, ToastLevel::Error, "b".into(), None);
        assert_eq!(q.next_expiry(), Some(t0 + Duration::from_secs(4)));
        assert!(!q.prune(t0 + Duration::from_secs(3)));
        assert!(q.prune(t0 + Duration::from_secs(5)));
        assert_eq!(q.len(), 1);
        assert!(q.prune(t0 + Duration::from_secs(9)));
        assert!(q.is_empty());
        assert_eq!(q.next_expiry(), None);
    }

    #[test]
    fn identical_consecutive_messages_are_merged_and_refreshed() {
        let t0 = Instant::now();
        let mut q = ToastQueue::default();
        let a = q.push(t0, ToastLevel::Warning, "x".into(), None);
        let b = q.push(
            t0 + Duration::from_secs(2),
            ToastLevel::Warning,
            "x".into(),
            None,
        );
        assert_eq!(a, b);
        assert_eq!(q.len(), 1);
        assert_eq!(q.next_expiry(), Some(t0 + Duration::from_secs(6)));
        q.push(t0, ToastLevel::Error, "x".into(), None);
        q.push(t0, ToastLevel::Warning, "x".into(), None);
        assert_eq!(q.len(), 3);
    }

    #[test]
    fn cap_and_visible_window() {
        let t0 = Instant::now();
        let mut q = ToastQueue::default();
        for i in 0..12 {
            q.push(t0, ToastLevel::Info, format!("m{i}"), None);
        }
        assert_eq!(q.len(), 8);
        let v: Vec<_> = q.visible().iter().map(|t| t.text.as_str()).collect();
        assert_eq!(v, ["m8", "m9", "m10", "m11"], "newest last");
    }

    #[test]
    fn dismiss_by_id() {
        let t0 = Instant::now();
        let mut q = ToastQueue::default();
        let a = q.push(t0, ToastLevel::Info, "a".into(), None);
        q.push(t0, ToastLevel::Info, "b".into(), Some("Undo".into()));
        assert!(q.dismiss(a));
        assert!(!q.dismiss(a));
        assert_eq!(q.visible()[0].action.as_deref(), Some("Undo"));
    }
}
