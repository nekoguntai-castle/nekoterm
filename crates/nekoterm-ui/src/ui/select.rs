//! Dropdown / select: pure navigation (`SelectNav`) plus the entity.

use crate::ui::palette::{Palette, hsla};
use crate::ui::scale::{R_CONTROL, T_BODY, srem};
use gpui::{
    App, Context, EventEmitter, FocusHandle, Focusable, InteractiveElement, IntoElement,
    KeyDownEvent, MouseButton, ParentElement, Pixels, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement, Styled, Window, anchored, deferred, div, point, px,
};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectOption {
    pub value: String,
    pub label: String,
}

impl SelectOption {
    pub fn new(value: impl Into<String>, label: impl Into<String>) -> SelectOption {
        SelectOption {
            value: value.into(),
            label: label.into(),
        }
    }
}

const TYPEAHEAD_RESET: Duration = Duration::from_millis(800);
const PAGE: usize = 8;

/// Highlighted index plus type-ahead state.
#[derive(Clone, Debug, Default)]
pub struct SelectNav {
    labels: Vec<String>,
    pub index: Option<usize>,
    buffer: String,
    last_key: Option<Instant>,
}

impl SelectNav {
    pub fn new(labels: Vec<String>, index: Option<usize>) -> SelectNav {
        let mut n = SelectNav {
            labels: labels.into_iter().map(|l| l.to_lowercase()).collect(),
            index,
            ..Default::default()
        };
        n.clamp();
        n
    }

    pub fn len(&self) -> usize {
        self.labels.len()
    }

    pub fn is_empty(&self) -> bool {
        self.labels.is_empty()
    }

    fn clamp(&mut self) {
        let n = self.labels.len();
        self.index = match (self.index, n) {
            (_, 0) => None,
            (Some(i), n) => Some(i.min(n - 1)),
            (None, _) => None,
        };
    }

    /// Move by `delta`; clamps at the ends unless `wrap`. With nothing highlighted, the first
    /// move goes to the first (down) or last (up) entry.
    pub fn step(&mut self, delta: isize, wrap: bool) {
        let n = self.labels.len() as isize;
        if n == 0 {
            return;
        }
        let next = match self.index {
            None => {
                if delta >= 0 {
                    0
                } else {
                    n - 1
                }
            }
            Some(i) => {
                let t = i as isize + delta;
                if wrap {
                    t.rem_euclid(n)
                } else {
                    t.clamp(0, n - 1)
                }
            }
        };
        self.index = Some(next as usize);
    }

    pub fn first(&mut self) {
        if !self.labels.is_empty() {
            self.index = Some(0);
        }
    }

    pub fn last(&mut self) {
        if !self.labels.is_empty() {
            self.index = Some(self.labels.len() - 1);
        }
    }

    pub fn page(&mut self, dir: isize) {
        self.step(dir * PAGE as isize, false);
    }

    /// Type-ahead: characters typed within the reset window accumulate into a prefix; a
    /// repeated single letter cycles through entries starting with it.
    pub fn type_char(&mut self, c: char, now: Instant) -> bool {
        if self
            .last_key
            .is_none_or(|t| now.duration_since(t) > TYPEAHEAD_RESET)
        {
            self.buffer.clear();
        }
        self.last_key = Some(now);
        let lc = c.to_lowercase().next().unwrap_or(c);
        let cycling = self.buffer.chars().all(|b| b == lc) && !self.buffer.is_empty();
        self.buffer.push(lc);
        let n = self.labels.len();
        if n == 0 {
            return false;
        }
        let (prefix, start) = if cycling {
            (lc.to_string(), self.index.map_or(0, |i| i + 1))
        } else {
            (self.buffer.clone(), self.index.unwrap_or(0))
        };
        for k in 0..n {
            let i = (start + k) % n;
            if self.labels[i].starts_with(&prefix) {
                self.index = Some(i);
                return true;
            }
        }
        false
    }
}

pub enum SelectEvent {
    Changed(String),
}

pub struct Select {
    options: Vec<SelectOption>,
    selected: Option<usize>,
    placeholder: SharedString,
    palette: Palette,
    focus: FocusHandle,
    open: bool,
    nav: SelectNav,
    disabled: bool,
    width: Pixels,
    max_height: Pixels,
    scroll: ScrollHandle,
}

impl EventEmitter<SelectEvent> for Select {}

impl Focusable for Select {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

const TRIGGER_HEIGHT: f32 = 28.0;

impl Select {
    pub fn new(
        options: Vec<SelectOption>,
        selected: Option<String>,
        palette: Palette,
        cx: &mut Context<Self>,
    ) -> Select {
        let mut s = Select {
            options: Vec::new(),
            selected: None,
            placeholder: "Select...".into(),
            palette,
            focus: cx.focus_handle().tab_stop(true),
            open: false,
            nav: SelectNav::default(),
            disabled: false,
            width: px(220.0),
            max_height: px(240.0),
            scroll: ScrollHandle::new(),
        };
        s.options = options;
        s.selected = selected.and_then(|v| s.options.iter().position(|o| o.value == v));
        s.rebuild_nav();
        s
    }

    fn rebuild_nav(&mut self) {
        self.nav = SelectNav::new(
            self.options.iter().map(|o| o.label.clone()).collect(),
            self.selected,
        );
    }

    pub fn set_palette(&mut self, p: Palette) {
        self.palette = p;
    }

    pub fn set_options(&mut self, options: Vec<SelectOption>, cx: &mut Context<Self>) {
        let keep = self.selected().map(str::to_string);
        self.options = options;
        self.selected = keep.and_then(|v| self.options.iter().position(|o| o.value == v));
        self.rebuild_nav();
        cx.notify();
    }

    pub fn set_selected(&mut self, value: Option<&str>, cx: &mut Context<Self>) {
        self.selected = value.and_then(|v| self.options.iter().position(|o| o.value == v));
        self.nav.index = self.selected;
        cx.notify();
    }

    pub fn selected(&self) -> Option<&str> {
        self.selected
            .and_then(|i| self.options.get(i))
            .map(|o| o.value.as_str())
    }

    pub fn set_placeholder(&mut self, p: impl Into<SharedString>) {
        self.placeholder = p.into();
    }

    pub fn is_disabled(&self) -> bool {
        self.disabled
    }

    pub fn set_disabled(&mut self, d: bool, cx: &mut Context<Self>) {
        self.disabled = d;
        if d {
            self.open = false;
        }
        cx.notify();
    }

    pub fn set_width(&mut self, w: Pixels) {
        self.width = w;
    }

    pub fn set_max_height(&mut self, h: Pixels) {
        self.max_height = h;
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    fn open_popup(&mut self, cx: &mut Context<Self>) {
        if self.disabled || self.open {
            return;
        }
        self.open = true;
        self.nav.index = self.selected.or(if self.options.is_empty() {
            None
        } else {
            Some(0)
        });
        if let Some(i) = self.nav.index {
            self.scroll.scroll_to_item(i);
        }
        cx.notify();
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        if self.open {
            self.open = false;
            cx.notify();
        }
    }

    fn pick(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(o) = self.options.get(i) else { return };
        let changed = self.selected != Some(i);
        self.selected = Some(i);
        self.open = false;
        window.focus(&self.focus);
        if changed {
            cx.emit(SelectEvent::Changed(o.value.clone()));
        }
        cx.notify();
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.disabled {
            return;
        }
        let ks = &ev.keystroke;
        let key = ks.key.as_str();
        if !self.open {
            if matches!(key, "enter" | "space" | "down" | "up")
                && !ks.modifiers.control
                && !ks.modifiers.alt
            {
                self.open_popup(cx);
                cx.stop_propagation();
            }
            return;
        }
        cx.stop_propagation();
        match key {
            "escape" => self.close(cx),
            "tab" => self.close(cx),
            "enter" | "space" => {
                if let Some(i) = self.nav.index {
                    self.pick(i, window, cx);
                }
            }
            "down" => self.nav.step(1, false),
            "up" => self.nav.step(-1, false),
            "home" => self.nav.first(),
            "end" => self.nav.last(),
            "pagedown" => self.nav.page(1),
            "pageup" => self.nav.page(-1),
            _ => {
                if !ks.modifiers.control
                    && !ks.modifiers.alt
                    && let Some(c) = ks.key_char.as_deref().and_then(|s| s.chars().next())
                    && !c.is_control()
                {
                    self.nav.type_char(c, Instant::now());
                }
            }
        }
        if let Some(i) = self.nav.index {
            self.scroll.scroll_to_item(i);
        }
        cx.notify();
    }
}

impl Render for Select {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.palette;
        let focused = self.focus.is_focused(window);
        let label: SharedString = match self.selected.and_then(|i| self.options.get(i)) {
            Some(o) => o.label.clone().into(),
            None => self.placeholder.clone(),
        };
        let text_color = if self.disabled || self.selected.is_none() {
            p.text_dim
        } else {
            p.text
        };
        let mut trigger = div()
            .id("select-trigger")
            .track_focus(&self.focus)
            .key_context("Select")
            .on_key_down(
                cx.listener(|this, ev: &KeyDownEvent, window, cx| this.on_key(ev, window, cx)),
            )
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .w(self.width)
            .h(px(TRIGGER_HEIGHT))
            .px_2()
            .rounded(px(R_CONTROL))
            .bg(hsla(p.input_bg))
            .border_1()
            .border_color(hsla(if focused { p.focus_ring } else { p.border }))
            .text_size(srem(T_BODY))
            .text_color(hsla(text_color))
            .child(div().flex_1().truncate().child(label))
            .child(
                div()
                    .text_color(hsla(p.text_dim))
                    .text_size(px(10.0))
                    .child(if self.open { "\u{25b2}" } else { "\u{25bc}" }),
            );
        if focused {
            trigger = trigger.border_2();
        }
        if !self.disabled {
            trigger = trigger
                .cursor_pointer()
                .on_click(cx.listener(|this, _, window, cx| {
                    window.focus(&this.focus);
                    if this.open {
                        this.close(cx);
                    } else {
                        this.open_popup(cx);
                    }
                }));
        }
        let mut root = div().relative().w(self.width).child(trigger);
        if self.open {
            let mut list = div()
                .id("select-list")
                .occlude()
                .w(self.width)
                .max_h(self.max_height)
                .overflow_y_scroll()
                .track_scroll(&self.scroll)
                .py_1()
                .bg(hsla(p.raised))
                .border_1()
                .border_color(hsla(p.border))
                .rounded(px(R_CONTROL))
                .shadow_md()
                .text_size(srem(T_BODY))
                .on_mouse_down_out(cx.listener(|this, _, _, cx| this.close(cx)));
            for (i, o) in self.options.iter().enumerate() {
                let hi = self.nav.index == Some(i);
                let chosen = self.selected == Some(i);
                let mut row = div()
                    .id(("select-opt", i))
                    .px_2()
                    .h(px(24.0))
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .text_color(hsla(if hi { p.selected_text } else { p.text }))
                    .child(o.label.clone())
                    .on_mouse_move(cx.listener(move |this, _, _, cx| {
                        if this.nav.index != Some(i) {
                            this.nav.index = Some(i);
                            cx.notify();
                        }
                    }))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, window, cx| this.pick(i, window, cx)));
                if hi {
                    row = row.bg(hsla(p.selected));
                }
                if chosen {
                    row = row.font_weight(gpui::FontWeight::BOLD);
                }
                list = list.child(row);
            }
            root = root.child(
                // The list is placed from its own origin: pinned to the field's corner, or it would
                // start below the field and leave a gap as high as the field.
                div().absolute().top_0().left_0().child(
                    deferred(
                        anchored()
                            .offset(point(px(0.0), px(TRIGGER_HEIGHT + 2.0)))
                            .snap_to_window_with_margin(px(4.0))
                            .child(list),
                    )
                    .with_priority(10),
                ),
            );
        }
        root
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nav(labels: &[&str], index: Option<usize>) -> SelectNav {
        SelectNav::new(labels.iter().map(|s| s.to_string()).collect(), index)
    }

    #[test]
    fn step_clamps_or_wraps() {
        let mut n = nav(&["a", "b", "c"], Some(2));
        n.step(1, false);
        assert_eq!(n.index, Some(2));
        n.step(1, true);
        assert_eq!(n.index, Some(0));
        n.step(-1, true);
        assert_eq!(n.index, Some(2));
        n.step(-10, false);
        assert_eq!(n.index, Some(0));
    }

    #[test]
    fn first_move_from_nothing() {
        let mut n = nav(&["a", "b"], None);
        n.step(1, false);
        assert_eq!(n.index, Some(0));
        let mut n = nav(&["a", "b"], None);
        n.step(-1, false);
        assert_eq!(n.index, Some(1));
        let mut e = nav(&[], None);
        e.step(1, true);
        e.first();
        e.last();
        assert_eq!(e.index, None);
    }

    #[test]
    fn home_end_page() {
        let labels: Vec<String> = (0..30).map(|i| format!("o{i}")).collect();
        let mut n = SelectNav::new(labels, Some(5));
        n.page(1);
        assert_eq!(n.index, Some(13));
        n.page(-1);
        n.page(-1);
        assert_eq!(n.index, Some(0));
        n.last();
        assert_eq!(n.index, Some(29));
        n.page(1);
        assert_eq!(n.index, Some(29));
        n.first();
        assert_eq!(n.index, Some(0));
    }

    #[test]
    fn out_of_range_initial_index_is_clamped() {
        assert_eq!(nav(&["a"], Some(9)).index, Some(0));
        assert_eq!(nav(&[], Some(3)).index, None);
    }

    #[test]
    fn typeahead_builds_a_prefix_and_resets() {
        let mut n = nav(&["Alpha", "Beta", "Berlin", "Gamma"], None);
        let t0 = Instant::now();
        assert!(n.type_char('b', t0));
        assert_eq!(n.index, Some(1));
        assert!(n.type_char('e', t0 + Duration::from_millis(100)));
        assert!(n.type_char('r', t0 + Duration::from_millis(200)));
        assert_eq!(n.index, Some(2), "'ber' -> Berlin");
        // After the pause a new prefix starts.
        assert!(n.type_char('g', t0 + Duration::from_secs(5)));
        assert_eq!(n.index, Some(3));
        assert!(!n.type_char('z', t0 + Duration::from_secs(10)));
    }

    #[test]
    fn repeated_letter_cycles() {
        let mut n = nav(&["Beta", "Berlin", "Bonn"], None);
        let t0 = Instant::now();
        n.type_char('b', t0);
        assert_eq!(n.index, Some(0));
        n.type_char('b', t0 + Duration::from_millis(50));
        assert_eq!(n.index, Some(1));
        n.type_char('b', t0 + Duration::from_millis(100));
        assert_eq!(n.index, Some(2));
        n.type_char('b', t0 + Duration::from_millis(150));
        assert_eq!(n.index, Some(0), "wraps");
    }

    #[test]
    fn typeahead_is_case_insensitive_and_unicode_safe() {
        let mut n = nav(&["\u{00c4}pfel", "Zebra"], None);
        assert!(n.type_char('\u{00e4}', Instant::now()));
        assert_eq!(n.index, Some(0));
    }
}
