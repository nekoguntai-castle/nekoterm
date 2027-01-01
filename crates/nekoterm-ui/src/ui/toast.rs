//! Toast notifications: a pure queue (testable) and the host view drawing it.

use crate::ui::palette::{Palette, hsla};
use crate::ui::scale::{T_BODY, srem};
use crate::ui::widgets::FloatFrame;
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
    /// Stays until the person closes it (or its owner takes it back): never pruned by time.
    pub sticky: bool,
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
            && !last.sticky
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
            sticky: false,
        });
        self.make_room();
        id
    }

    /// A toast that stays until it is dismissed (a state, not an event: the owner takes it back when
    /// the state ends). Never merged with another.
    pub fn push_sticky(
        &mut self,
        now: Instant,
        level: ToastLevel,
        text: String,
        action: Option<String>,
    ) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        self.items.push(Toast {
            id,
            level,
            text,
            action,
            expires: now + level.lifetime(),
            sticky: true,
        });
        self.make_room();
        id
    }

    /// Past the cap the oldest toast that expires goes; sticky ones are kept (the cap is theirs only
    /// when nothing else is left).
    fn make_room(&mut self) {
        while self.items.len() > MAX_STORED {
            // Never the newest: it was just pushed and has to be seen.
            let last = self.items.len() - 1;
            match self
                .items
                .iter()
                .position(|t| !t.sticky)
                .filter(|i| *i < last)
            {
                Some(i) => {
                    self.items.remove(i);
                }
                None => break,
            }
        }
    }

    /// Keep toast `id` on screen until at least `until` (a hint that must not be missed).
    pub fn keep_until(&mut self, id: u64, until: Instant) {
        if let Some(t) = self.items.iter_mut().find(|t| t.id == id) {
            t.expires = t.expires.max(until);
        }
    }

    pub fn dismiss(&mut self, id: u64) -> bool {
        let n = self.items.len();
        self.items.retain(|t| t.id != id);
        self.items.len() != n
    }

    /// Drop expired toasts; true when something was removed.
    pub fn prune(&mut self, now: Instant) -> bool {
        let n = self.items.len();
        self.items.retain(|t| t.sticky || t.expires > now);
        self.items.len() != n
    }

    pub fn next_expiry(&self) -> Option<Instant> {
        self.items
            .iter()
            .filter(|t| !t.sticky)
            .map(|t| t.expires)
            .min()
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

    pub fn items(&self) -> &[Toast] {
        &self.items
    }
}

/// Height reserved for the keychain-wait banner (it sits under the tab bar and may wrap).
pub const KEYCHAIN_BANNER_HEIGHT: f32 = 64.0;

/// Distance of the toast stack from the top of the window: under the tab strip (and optional
/// toolbar, so its buttons stay clickable), and under the keychain-wait banner while that is up.
pub fn toast_top(keychain_waiting: bool, toolbar_height: f32) -> f32 {
    let banner = if keychain_waiting {
        8.0 + KEYCHAIN_BANNER_HEIGHT
    } else {
        0.0
    };
    crate::ui::tabs::TAB_BAR_HEIGHT + toolbar_height + banner + 6.0
}

pub enum ToastEvent {
    Action {
        id: u64,
        label: String,
    },
    /// The person closed the toast (its x, or after its button). Not sent when the owner takes a
    /// toast back (ToastHost::dismiss).
    Closed {
        id: u64,
    },
}

pub struct ToastHost {
    queue: ToastQueue,
    palette: Palette,
    timer: Option<Task<()>>,
    top: f32,
}

impl EventEmitter<ToastEvent> for ToastHost {}

impl ToastHost {
    /// Semantic accessibility metadata for a toast notification (`Alert`/`Assertive` for errors
    /// and warnings, `Status`/`Polite` for info and success).
    pub fn toast_a11y(toast: &Toast) -> crate::ui::a11y::A11yProps {
        match toast.level {
            ToastLevel::Error | ToastLevel::Warning => {
                crate::ui::a11y::A11yProps::alert(toast.text.clone())
            }
            ToastLevel::Info | ToastLevel::Success => {
                crate::ui::a11y::A11yProps::status(toast.text.clone())
            }
        }
    }

    pub fn new(palette: Palette) -> ToastHost {
        ToastHost {
            queue: ToastQueue::default(),
            palette,
            timer: None,
            top: toast_top(false, 0.0),
        }
    }

    /// The owner pushes the current palette on each render; no notify needed.
    pub fn set_palette(&mut self, p: Palette) {
        self.palette = p;
    }

    /// The owner says how far from the top to draw on each render (no notify needed).
    pub fn set_top(&mut self, top: f32) {
        self.top = top;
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

    /// A toast that stays until the person closes it (ToastEvent::Closed) or its owner takes it back
    /// with [`Self::dismiss`]: for a state that lasts, not an event.
    pub fn push_sticky(
        &mut self,
        level: ToastLevel,
        text: String,
        action: Option<String>,
        cx: &mut Context<Self>,
    ) -> u64 {
        let id = self.queue.push_sticky(Instant::now(), level, text, action);
        cx.notify();
        id
    }

    /// Like [`Self::push_with_action`], but the toast stays at least `lifetime`.
    pub fn push_with_action_lasting(
        &mut self,
        level: ToastLevel,
        text: String,
        action: String,
        lifetime: Duration,
        cx: &mut Context<Self>,
    ) -> u64 {
        let id = self.push_inner(level, text, Some(action), cx);
        self.queue.keep_until(id, Instant::now() + lifetime);
        self.ensure_timer(cx);
        id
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

    pub fn len(&self) -> usize {
        self.queue.len()
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    pub fn items(&self) -> &[Toast] {
        self.queue.items()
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
        // Full width and centred; the rows are the only things that take the mouse.
        let mut col = div()
            .absolute()
            .top(px(self.top))
            .left_0()
            .right_0()
            .flex()
            .flex_col()
            .gap_2()
            .items_center();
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
                .float_frame(&p, crate::ui::widgets::FLOAT_RADIUS)
                .text_size(srem(T_BODY))
                .text_color(hsla(p.text))
                // The level mark: a short bar inset from the rounded edge (a full-height strip
                // would poke out of the frame's corners, which do not clip).
                .min_h(px(32.0))
                .child(
                    div()
                        .flex_none()
                        .ml(px(8.0))
                        .w(px(3.0))
                        .h(px(18.0))
                        .rounded_full()
                        .bg(hsla(bar)),
                )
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
                            cx.emit(ToastEvent::Closed { id });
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
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.dismiss(id, cx);
                        cx.emit(ToastEvent::Closed { id });
                    })),
            );
            // Each toast fades in once, when it first shows (its id is new).
            col = col.child(crate::ui::motion::fade_in(("toast-fade", id), row));
        }
        col
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toasts_sit_under_the_tab_strip_and_the_keychain_banner() {
        use crate::ui::tabs::TAB_BAR_HEIGHT;
        assert!(
            toast_top(false, 0.0) >= TAB_BAR_HEIGHT,
            "a toast over the tab strip makes its tabs unclickable"
        );
        assert!(toast_top(false, 34.0) >= TAB_BAR_HEIGHT + 34.0);
        // The keychain banner starts at TAB_BAR_HEIGHT + toolbar + 8 and is KEYCHAIN_BANNER_HEIGHT tall.
        assert!(toast_top(true, 0.0) >= TAB_BAR_HEIGHT + 8.0 + KEYCHAIN_BANNER_HEIGHT);
        assert!(toast_top(true, 0.0) > toast_top(false, 0.0));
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

    #[test]
    fn a_sticky_toast_outlives_time_and_is_not_merged() {
        let t0 = Instant::now();
        let mut q = ToastQueue::default();
        let s = q.push_sticky(t0, ToastLevel::Warning, "state".into(), None);
        let again = q.push_sticky(t0, ToastLevel::Warning, "state".into(), None);
        assert_ne!(s, again, "each is its own, so each can be taken back");
        q.push(t0, ToastLevel::Info, "event".into(), None);
        assert!(q.prune(t0 + Duration::from_secs(3600)));
        assert_eq!(q.len(), 2, "only the event expired");
        assert_eq!(q.next_expiry(), None);
        assert!(q.dismiss(s));
        assert_eq!(q.len(), 1);
    }

    #[test]
    fn the_newest_toast_is_never_the_one_dropped_for_room() {
        let t0 = Instant::now();
        let mut q = ToastQueue::default();
        for i in 0..8 {
            q.push_sticky(t0, ToastLevel::Warning, format!("s{i}"), None);
        }
        let id = q.push(t0, ToastLevel::Info, "new".into(), None);
        assert!(q.items().iter().any(|t| t.id == id), "the new toast stays");
    }

    #[test]
    fn sticky_toasts_are_kept_when_the_queue_is_full() {
        let t0 = Instant::now();
        let mut q = ToastQueue::default();
        let s = q.push_sticky(t0, ToastLevel::Warning, "state".into(), None);
        for i in 0..20 {
            q.push(t0, ToastLevel::Info, format!("m{i}"), None);
        }
        assert!(q.items().iter().any(|t| t.id == s));
        assert_eq!(q.len(), 8);
    }
}
