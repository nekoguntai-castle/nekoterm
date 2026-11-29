//! The find bar of a terminal pane: a field, the match count, Previous and Next, the case and
//! regular-expression switches and Close, over the top right of the grid. The search itself is
//! `crate::find` (pure); this file keeps the bar's state, turns keys and clicks into steps, scrolls
//! to the current match and hands the grid painter the cells to mark.

use super::*;
use crate::find::{self, FindOptions, Finder, Step};
use crate::ui::palette::{self, hsla as ui_hsla};
use crate::ui::text_field::{FieldEvent, TextField};
use gpui::{AnyElement, AppContext as _};
use std::ops::RangeInclusive;
use std::sync::atomic::Ordering;
use std::time::Duration;

/// The least time between two searches of the grid while output keeps arriving.
const REFRESH_GAP: Duration = Duration::from_millis(250);

/// The longest selection that is put into the field when the bar opens.
const PREFILL_CHARS: usize = 200;

pub struct FindBar {
    field: Entity<TextField>,
    pub(super) finder: Finder,
    _sub: gpui::Subscription,
    /// The field takes the keyboard at the next draw (the bar was just opened or asked for again;
    /// whatever else moves focus while the action runs, the draw has the last word).
    focus_pending: bool,
    /// Bytes the emulator had parsed when the grid was last searched.
    seen_bytes: u64,
    last_search: Instant,
    refresh_task: Option<gpui::Task<()>>,
}

impl TerminalView {
    /// Every focus handle of this view: the terminal, and the find field while the bar is open.
    pub fn handles(&self, cx: &App) -> Vec<FocusHandle> {
        let mut v = vec![self.focus.clone()];
        if let Some(f) = &self.find {
            v.push(f.field.focus_handle(cx));
        }
        v
    }

    /// The keyboard is in the find field.
    pub(super) fn find_has_focus(&self, window: &Window, cx: &App) -> bool {
        self.find
            .as_ref()
            .is_some_and(|f| f.field.focus_handle(cx).is_focused(window))
    }

    /// Open the find bar (or take the keyboard to it again, with its text selected). A selection
    /// of one short line in the grid becomes the query.
    pub fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(f) = self.find.as_mut() {
            f.focus_pending = true;
            f.field.update(cx, |f, cx| f.select_all(cx));
            cx.notify();
            return;
        }
        let prefill = self
            .selection_text()
            .filter(|s| !s.contains(['\n', '\r']) && s.chars().count() <= PREFILL_CHARS);
        let field = cx.new(|cx| TextField::new("find-field", cx).placeholder("Find in terminal"));
        if let Some(text) = &prefill {
            field.update(cx, |f, cx| {
                f.set_text(text, cx);
                f.select_all(cx);
            });
        }
        let sub = cx.subscribe_in(
            &field,
            window,
            |this, _field, ev: &FieldEvent, window, cx| match ev {
                FieldEvent::Changed => this.find_query_changed(cx),
                FieldEvent::Submit => this.find_step(true, cx),
                FieldEvent::Cancel => this.close_find(window, cx),
            },
        );
        self.find = Some(FindBar {
            field,
            finder: Finder::new(),
            _sub: sub,
            focus_pending: true,
            seen_bytes: 0,
            last_search: Instant::now(),
            refresh_task: None,
        });
        if prefill.is_some() {
            self.find_query_changed(cx);
        }
        cx.notify();
    }

    /// Close the bar; the keyboard goes back to the terminal.
    pub fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.find.take().is_some() {
            window.focus(&self.focus);
            cx.notify();
        }
    }

    fn find_query_changed(&mut self, cx: &mut Context<Self>) {
        let Some(f) = self.find.as_mut() else { return };
        let text = f.field.read(cx).text().to_string();
        f.finder.set_query(&text);
        self.find_search_now();
        self.find_scroll_to_current();
        cx.notify();
    }

    /// Search the whole grid again now (a new query, new options, a resize, or output after the
    /// throttle). Does not move the view.
    pub(super) fn find_search_now(&mut self) {
        let (Some(f), Some(t)) = (self.find.as_mut(), self.terminal.as_ref()) else {
            return;
        };
        {
            let term = t.term.lock();
            let anchor = find::viewport_anchor(&term);
            f.finder.search(&term, anchor);
        }
        f.seen_bytes = t.shared.bytes.load(Ordering::Relaxed);
        f.last_search = Instant::now();
    }

    /// Output arrived: search again, at most every [`REFRESH_GAP`] (one search is scheduled for the
    /// end of the gap when it falls inside it).
    pub(super) fn find_follow_output(&mut self, cx: &mut Context<Self>) {
        let Some(bytes) = self
            .terminal
            .as_ref()
            .map(|t| t.shared.bytes.load(Ordering::Relaxed))
        else {
            return;
        };
        let Some(f) = self.find.as_mut() else { return };
        if f.finder.query().is_empty() || bytes == f.seen_bytes {
            return;
        }
        let since = f.last_search.elapsed();
        if since >= REFRESH_GAP {
            self.find_search_now();
        } else if f.refresh_task.is_none() {
            let wait = REFRESH_GAP - since;
            f.refresh_task = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(wait).await;
                let _ = this.update(cx, |v, cx| {
                    if let Some(f) = v.find.as_mut() {
                        f.refresh_task = None;
                    }
                    v.find_search_now();
                    cx.notify();
                });
            }));
        }
    }

    /// Bring the current match into view (centred when it was out of sight).
    fn find_scroll_to_current(&mut self) {
        let (Some(f), Some(t)) = (self.find.as_ref(), self.terminal.as_ref()) else {
            return;
        };
        let Some(span) = f.finder.current() else {
            return;
        };
        let mut term = t.term.lock();
        let line = find::line_of_row(&term, span.start.row);
        let offset = term.grid().display_offset();
        let wanted = find::offset_to_show(
            line,
            offset,
            term.screen_lines(),
            term.grid().history_size(),
        );
        if let Some(new) = wanted {
            term.scroll_display(Scroll::Delta(new as i32 - offset as i32));
        }
    }

    /// Go to the next or previous match and show it.
    pub(super) fn find_step(&mut self, forward: bool, cx: &mut Context<Self>) {
        // Output may have moved the matches since the list was made.
        let stale = match (self.find.as_ref(), self.terminal.as_ref()) {
            (Some(f), Some(t)) => t.shared.bytes.load(Ordering::Relaxed) != f.seen_bytes,
            _ => false,
        };
        if stale {
            self.find_search_now();
        }
        let Some(f) = self.find.as_mut() else { return };
        let step = if forward {
            f.finder.next()
        } else {
            f.finder.previous()
        };
        if step != Step::None {
            self.find_scroll_to_current();
        }
        cx.notify();
    }

    fn find_toggle(&mut self, regex: bool, cx: &mut Context<Self>) {
        let Some(f) = self.find.as_mut() else { return };
        let mut o = f.finder.options();
        if regex {
            o.regex = !o.regex;
        } else {
            o.case_sensitive = !o.case_sensitive;
        }
        f.finder.set_options(o);
        f.focus_pending = true;
        self.find_search_now();
        self.find_scroll_to_current();
        cx.notify();
    }

    /// Keys of the bar, ahead of the field: Enter / F3 next, with Shift previous, Esc close, Alt+C
    /// and Alt+R the switches. Everything else is the field's own.
    fn find_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        let m = ks.modifiers;
        if m.control || m.platform {
            return;
        }
        match (ks.key.as_str(), m.alt, m.shift) {
            ("escape", false, _) => self.close_find(window, cx),
            ("enter" | "f3", false, shift) => self.find_step(!shift, cx),
            ("c", true, false) => self.find_toggle(false, cx),
            ("r", true, false) => self.find_toggle(true, cx),
            _ => return,
        }
        cx.stop_propagation();
    }

    /// The cells to mark in the rows shown: `(screen row, columns, is the current match)`.
    /// `first_row` is the stable row of the top screen row.
    pub(super) fn find_marks(
        &self,
        first_row: i64,
        rows: usize,
        cols: usize,
    ) -> Vec<(usize, RangeInclusive<usize>, bool)> {
        let Some(f) = &self.find else {
            return Vec::new();
        };
        if rows == 0 {
            return Vec::new();
        }
        let last_row = first_row + rows as i64 - 1;
        let current = f.finder.current_index();
        let mut out = Vec::new();
        for (i, s) in f.finder.visible(first_row, last_row) {
            let from = s.start.row.max(first_row);
            let to = s.end.row.min(last_row);
            for row in from..=to {
                if let Some(c) = s.cols_on(row, cols) {
                    out.push(((row - first_row) as usize, c, Some(i) == current));
                }
            }
        }
        out
    }

    /// The bar, to be a child of the terminal's root element.
    pub(super) fn render_find_bar(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let p = palette::current(cx);
        let f = self.find.as_mut()?;
        if f.focus_pending {
            f.focus_pending = false;
            f.field.read(cx).focus(window);
        }
        let label = f.finder.label();
        let o: FindOptions = f.finder.options();
        let no_hit = !f.finder.query().is_empty() && f.finder.current().is_none();
        let field = f.field.clone();

        let button =
            |id: &'static str,
             text: &'static str,
             tip: &'static str,
             on: bool,
             run: fn(&mut TerminalView, &mut Window, &mut Context<TerminalView>)| {
                let el = div()
                    .id(id)
                    .px(px(6.0))
                    .h(px(22.0))
                    .flex()
                    .items_center()
                    .rounded(px(4.0))
                    .border_1()
                    .border_color(ui_hsla(if on { p.accent } else { p.raised }))
                    .bg(ui_hsla(if on { p.selected } else { p.raised }))
                    .text_color(ui_hsla(if on { p.selected_text } else { p.text }))
                    .cursor_pointer()
                    .hover(move |s| s.bg(ui_hsla(p.hover)))
                    .child(text)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _e: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            run(this, window, cx);
                        }),
                    );
                crate::ui::tooltip::with_tooltip(el, tip, p)
            };

        let stop = |_e: &MouseDownEvent, _w: &mut Window, cx: &mut App| cx.stop_propagation();
        Some(
            div()
                .id("find-bar")
                .absolute()
                .top(px(6.0))
                .right(px(16.0))
                .flex()
                .items_center()
                .gap_1()
                .px_2()
                .py(px(4.0))
                .bg(ui_hsla(p.raised))
                .border_1()
                .border_color(ui_hsla(p.border))
                .rounded(px(6.0))
                .shadow_md()
                .text_size(px(12.0))
                .text_color(ui_hsla(p.text))
                .capture_key_down(
                    cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                        this.find_key(ev, window, cx)
                    }),
                )
                .on_mouse_down(MouseButton::Left, stop)
                .on_mouse_down(MouseButton::Right, stop)
                .on_mouse_down(MouseButton::Middle, stop)
                .on_scroll_wheel(|_e, _w, cx| cx.stop_propagation())
                .child(div().w(px(200.0)).h(px(24.0)).child(field))
                .child(
                    div()
                        .min_w(px(72.0))
                        .px_1()
                        .text_color(ui_hsla(if no_hit { p.danger } else { p.text_dim }))
                        .child(label),
                )
                .child(button(
                    "find-prev",
                    "Prev",
                    "Previous match (Shift+Enter, Shift+F3)",
                    false,
                    |v, _w, cx| {
                        v.find_step(false, cx);
                        v.find_refocus();
                    },
                ))
                .child(button(
                    "find-next",
                    "Next",
                    "Next match (Enter, F3)",
                    false,
                    |v, _w, cx| {
                        v.find_step(true, cx);
                        v.find_refocus();
                    },
                ))
                .child(button(
                    "find-case",
                    "Aa",
                    "Match case (Alt+C)",
                    o.case_sensitive,
                    |v, _w, cx| v.find_toggle(false, cx),
                ))
                .child(button(
                    "find-regex",
                    ".*",
                    "Regular expression (Alt+R)",
                    o.regex,
                    |v, _w, cx| v.find_toggle(true, cx),
                ))
                .child(button(
                    "find-close",
                    "Close",
                    "Close (Esc)",
                    false,
                    |v, w, cx| v.close_find(w, cx),
                ))
                .into_any_element(),
        )
    }

    /// After a click on a button of the bar the keyboard returns to the field.
    fn find_refocus(&mut self) {
        if let Some(f) = self.find.as_mut() {
            f.focus_pending = true;
        }
    }
}
