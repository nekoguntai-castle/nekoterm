//! The find bar of a terminal pane: a field, the match count, Previous and Next, the case and
//! regular-expression switches and Close, over the top right of the grid. The search itself is
//! `crate::find` (pure); this file keeps the bar's state, turns keys and clicks into steps, scrolls
//! to the current match and hands the grid painter the cells to mark.

use super::*;
use crate::find::{self, FindOptions, Finder, Step};
use crate::ui::flex::LayoutExt;
use crate::ui::palette::{self, hsla as ui_hsla};
use crate::ui::scale::{R_CARD, R_CONTROL, T_SMALL};
use crate::ui::text_field::{FieldEvent, TextField};
use gpui::{AnyElement, AppContext as _};
use std::ops::RangeInclusive;
use std::sync::atomic::Ordering;
use std::time::Duration;

/// The least time between two searches of the grid while output keeps arriving.
const REFRESH_GAP: Duration = Duration::from_millis(250);

/// How long typing (or resizing) must pause before the grid is searched.
const DEBOUNCE: Duration = Duration::from_millis(150);

/// The longest selection that is put into the field when the bar opens.
const PREFILL_CHARS: usize = 200;

/// The bar's distance from the top of the pane, and the height of one row of it (logical px).
const FIND_BAR_TOP: f32 = 6.0;
const FIND_BAR_ROW: f32 = 34.0;
/// The width the bar takes on one line (field, count, buttons, padding), plus its margins.
const FIND_BAR_ONE_LINE: f32 = 680.0;

/// Maximum unique matching lines extracted for the collapsible "Lines" drawer.
const MAX_MATCHING_LINES: usize = 500;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FindToggle {
    Case,
    WholeWord,
    Regex,
}

/// Is a pane of `width` logical px too narrow for the bar on one line?
fn find_bar_is_narrow(width: f32) -> bool {
    width < FIND_BAR_ONE_LINE
}

/// How the bar is laid out in a pane.
#[derive(Clone, Copy, Debug, PartialEq)]
struct BarLayout {
    /// The match count sits on the field's line, after it.
    count_beside_field: bool,
    /// The space between the field's line and the line under it (narrow only).
    row_gap: f32,
    /// The least width of the field's box.
    field_min: f32,
}

/// The room a focused field's ring takes outside the field: its spread plus the blur's tail.
const RING_ROOM: f32 = crate::ui::widgets::RING_WIDTH + 4.0 * crate::ui::widgets::RING_BLUR;
// At least the solid ring and three blurs (where gpui's shadow shader stops sampling).
const _: () =
    assert!(RING_ROOM >= crate::ui::widgets::RING_WIDTH + 3.0 * crate::ui::widgets::RING_BLUR);

/// The bar's layout for a pane `narrow` or not (see [`find_bar_is_narrow`]). Narrow: the field
/// takes a line of its own across the bar (never narrower than the field's own least width, or
/// the field runs over what follows it), and the count and the buttons go on the line below,
/// far enough down that they never paint over the field's focus ring.
fn bar_layout(narrow: bool) -> BarLayout {
    let field_min = crate::ui::text_field::MIN_FIELD_WIDTH;
    if narrow {
        BarLayout {
            count_beside_field: false,
            row_gap: RING_ROOM,
            field_min,
        }
    } else {
        BarLayout {
            count_beside_field: true,
            row_gap: 0.0,
            field_min,
        }
    }
}

/// Grid rows of line height `lh` that the bar covers: from its laid-out height when known (a narrow
/// pane wraps it onto two or three lines), else from an estimate.
fn covered_rows(laid_out: f32, narrow: bool, lh: f32) -> usize {
    let h = if laid_out > 0.0 {
        laid_out
    } else if narrow {
        2.0 * FIND_BAR_ROW
    } else {
        FIND_BAR_ROW
    };
    ((FIND_BAR_TOP + h) / lh.max(1.0)).ceil() as usize
}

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
    /// The wait before a search that typing or a resize asked for.
    debounce: Option<gpui::Task<()>>,
    /// The slices of the running search.
    scan_task: Option<gpui::Task<()>>,
    /// Show the current match when the running search ends.
    scroll_after: bool,
    /// Deferred step requested while a search scan is still running.
    pending_step: Option<bool>,
    /// The rows were renumbered (a resize, a new session): search again after a pause.
    pub(super) needs_search: bool,
    /// The height the bar was laid out at, last frame (0 before its first frame): a narrow pane
    /// wraps it onto two or three lines.
    bar_h: std::rc::Rc<std::cell::Cell<f32>>,
    /// Collapsible read-only drawer listing unique matching lines.
    show_lines: bool,
    matching_lines: Vec<(i64, String)>,
    matching_lines_truncated: bool,
    lines_scroll: gpui::ScrollHandle,
    /// Target stable row requested by cross-tab search (`jump_to_find_row`) while a scan finishes.
    pending_jump_row: Option<i64>,
}

impl TerminalView {
    /// Every focus handle of this view: the terminal, the find field, and any in-band path field.
    pub fn handles(&self, cx: &App) -> Vec<FocusHandle> {
        let mut v = vec![self.focus.clone()];
        if let Some(f) = &self.find {
            v.push(f.field.focus_handle(cx));
        }
        v.extend(self.inband_handles(cx));
        v
    }

    /// The keyboard is in the find field.
    pub(crate) fn find_has_focus(&self, window: &Window, cx: &App) -> bool {
        self.find
            .as_ref()
            .is_some_and(|f| f.field.focus_handle(cx).is_focused(window))
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn find_open(&self) -> bool {
        self.find.is_some()
    }

    /// Open the find bar (or take the keyboard to it again, with its text selected). A selection
    /// of one short line in the grid becomes the query.
    pub fn open_find(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.exit_copy_mode(false, cx);
        self.cancel_quick_select(cx);
        if let Some(f) = self.find.as_mut() {
            f.focus_pending = true;
            f.field.update(cx, |f, cx| f.select_all(cx));
            cx.notify();
            return;
        }
        let prefill = self
            .selection_text()
            .filter(|s| !s.contains(['\n', '\r']) && s.chars().count() <= PREFILL_CHARS);
        let field = cx.new(|cx| {
            TextField::new("find-field", cx)
                .placeholder("Find in terminal")
                .with_max_chars(find::MAX_QUERY_CHARS)
        });
        if let Some(text) = &prefill {
            field.update(cx, |f, cx| {
                f.set_text(text, cx);
                f.select_all(cx);
            });
        }
        let sub = cx.subscribe(&field, |this, _field, ev: &FieldEvent, cx| match ev {
            FieldEvent::Changed => this.find_query_changed(cx),
            FieldEvent::Submit => this.find_step(true, cx),
            FieldEvent::Cancel => this.close_find_deferred(cx),
        });
        self.find = Some(FindBar {
            field,
            finder: Finder::new(),
            _sub: sub,
            focus_pending: true,
            seen_bytes: 0,
            last_search: Instant::now(),
            refresh_task: None,
            debounce: None,
            scan_task: None,
            scroll_after: false,
            pending_step: None,
            needs_search: false,
            bar_h: Default::default(),
            show_lines: false,
            matching_lines: Vec::new(),
            matching_lines_truncated: false,
            lines_scroll: gpui::ScrollHandle::new(),
            pending_jump_row: None,
        });
        if prefill.is_some() {
            self.find_query_changed(cx);
        }
        cx.notify();
    }

    /// Open the find bar seeded with `(query, opts)` and jump directly to `stable_row` (used by
    /// Search All Tabs when clicking a result).
    pub fn jump_to_find_row(
        &mut self,
        query: &str,
        opts: FindOptions,
        stable_row: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_find(window, cx);
        if let Some(f) = self.find.as_mut() {
            f.focus_pending = false;
            f.field.update(cx, |field, cx| {
                field.set_text(query, cx);
            });
            f.finder.set_query(query);
            f.finder.set_options(opts);
            f.pending_jump_row = Some(stable_row);
            f.debounce = None;
        }
        // Scroll to the target row immediately so large scrollbacks feel instant even while the
        // highlight scan runs.
        self.find_scroll_to_row(stable_row, cx);
        self.find_start(false, cx);
        cx.notify();
    }

    /// Close the bar; the keyboard goes back to the terminal.
    pub fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.find_restore_focus = false;
        if self.find.take().is_some() {
            window.focus(&self.focus);
            cx.notify();
        }
    }

    fn close_find_deferred(&mut self, cx: &mut Context<Self>) {
        if self.find.take().is_some() {
            self.find_restore_focus = true;
            cx.notify();
        }
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn cancel_find_field_for_test(&mut self, cx: &mut Context<Self>) {
        if let Some(f) = &self.find {
            f.field.update(cx, |_, cx| cx.emit(FieldEvent::Cancel));
        }
    }

    fn find_query_changed(&mut self, cx: &mut Context<Self>) {
        let Some(f) = self.find.as_mut() else { return };
        let text = f.field.read(cx).text().to_string();
        f.pending_step = None;
        f.finder.set_query(&text);
        // Typing is not a search per key: one starts when the typing pauses.
        self.find_debounced(true, cx);
        cx.notify();
    }

    /// Start a search after the typing (or the resizing) has paused for [`DEBOUNCE`]; a new call
    /// replaces the one waiting.
    pub(super) fn find_debounced(&mut self, scroll: bool, cx: &mut Context<Self>) {
        let Some(f) = self.find.as_mut() else { return };
        f.needs_search = false;
        f.debounce = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(DEBOUNCE).await;
            let _ = this.update(cx, |v, cx| {
                if let Some(f) = v.find.as_mut() {
                    f.debounce = None;
                }
                v.find_start(scroll, cx);
            });
        }));
    }

    /// Start searching the whole grid (a new query, new options, a resize, or output after the
    /// throttle): the first slice runs now, the rest in later turns of the event loop, each holding
    /// the terminal's lock for [`find::SLICE`] at most. The view is not moved, except to the current
    /// match when `scroll` (once the search ends).
    pub(super) fn find_start(&mut self, scroll: bool, cx: &mut Context<Self>) {
        let (Some(f), Some(t)) = (self.find.as_mut(), self.lifecycle.terminal()) else {
            return;
        };
        // Stamped first: whatever happens during the search, the next one is a gap away.
        f.last_search = Instant::now();
        f.needs_search = false;
        f.debounce = None;
        f.refresh_task = None;
        f.scan_task = None;
        f.pending_step = None;
        f.scroll_after = scroll;
        f.seen_bytes = t.shared.bytes.load(Ordering::Relaxed);
        f.finder.prepare();
        {
            let term = t.term.lock();
            let anchor = find::viewport_anchor(&term);
            f.finder.begin(anchor);
            f.finder.advance(&term, find::SLICE);
        }
        if f.finder.is_scanning() {
            f.scan_task = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(2))
                        .await;
                    let more = this.update(cx, |v, cx| v.find_slice(cx)).unwrap_or(false);
                    if !more {
                        break;
                    }
                }
            }));
        } else {
            self.find_after_scan_done(scroll, cx);
        }
        cx.notify();
    }

    /// Rebuild cached matching lines (when the Lines drawer is open) and apply any deferred jump
    /// or scroll once a scan completes.
    fn find_after_scan_done(&mut self, scroll: bool, cx: &mut Context<Self>) {
        self.rebuild_matching_lines();
        let jump_row = self.find.as_mut().and_then(|f| f.pending_jump_row.take());
        if let Some(row) = jump_row {
            self.find_jump_to_row(row, cx);
        } else if scroll {
            self.find_scroll_to_current(cx);
        }
    }

    fn rebuild_matching_lines(&mut self) {
        let (Some(f), Some(t)) = (self.find.as_mut(), self.lifecycle.terminal()) else {
            return;
        };
        if !f.show_lines {
            f.matching_lines.clear();
            f.matching_lines_truncated = false;
            return;
        }
        let term = t.term.lock();
        let (lines, truncated) =
            find::extract_matching_lines(&term, f.finder.matches(), MAX_MATCHING_LINES);
        f.matching_lines = lines;
        f.matching_lines_truncated = truncated;
    }

    fn toggle_find_lines(&mut self, cx: &mut Context<Self>) {
        let Some(f) = self.find.as_mut() else { return };
        f.show_lines = !f.show_lines;
        if f.show_lines {
            if !f.finder.is_scanning() {
                self.rebuild_matching_lines();
            }
        } else {
            f.matching_lines.clear();
            f.matching_lines_truncated = false;
        }
        self.find_refocus();
        cx.notify();
    }

    fn copy_matching_lines(&mut self, cx: &mut Context<Self>) {
        let Some(f) = self.find.as_ref() else { return };
        if f.matching_lines.is_empty() {
            return;
        }
        let joined = f
            .matching_lines
            .iter()
            .map(|(_, line)| line.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(joined));
        self.find_refocus();
        cx.notify();
    }

    fn find_scroll_to_row(&mut self, stable_row: i64, cx: &mut Context<Self>) {
        let Some(t) = self.lifecycle.terminal() else {
            return;
        };
        let covered = self.find_covered_rows();
        let mut term = t.term.lock();
        let line = find::line_of_row(&term, stable_row);
        let offset = term.grid().display_offset();
        let wanted = find::offset_to_show(
            line,
            offset,
            term.screen_lines(),
            term.grid().history_size(),
            covered,
        );
        if let Some(new) = wanted {
            term.scroll_display(Scroll::Delta(new as i32 - offset as i32));
            t.shared.bump_scroll(&term);
        }
        drop(term);
        self.sync_scroll_event(cx);
    }

    /// Jump the terminal to `stable_row` and select the match on that row.
    pub(super) fn find_jump_to_row(&mut self, stable_row: i64, cx: &mut Context<Self>) {
        if let Some(f) = self.find.as_mut() {
            f.finder.set_current_for_row(stable_row);
        }
        self.find_scroll_to_row(stable_row, cx);
        cx.notify();
    }

    /// One more slice of the running search. `true` while there is more to do.
    fn find_slice(&mut self, cx: &mut Context<Self>) -> bool {
        let (Some(f), Some(t)) = (self.find.as_mut(), self.lifecycle.terminal()) else {
            return false;
        };
        let done = {
            let term = t.term.lock();
            f.finder.advance(&term, find::SLICE)
        };
        if !done {
            return true;
        }
        f.scan_task = None;
        let pending_step = f.pending_step.take();
        let pending_jump = f.pending_jump_row.take();
        let bytes_changed =
            !f.finder.query().is_empty() && t.shared.bytes.load(Ordering::Relaxed) != f.seen_bytes;
        let need_followup = f.needs_search || bytes_changed;
        self.rebuild_matching_lines();
        let mut scrolled = false;
        if let Some(row) = pending_jump {
            self.find_jump_to_row(row, cx);
            scrolled = true;
        } else if let Some(forward) = pending_step {
            let step = if let Some(f) = self.find.as_mut() {
                if forward {
                    f.finder.next()
                } else {
                    f.finder.previous()
                }
            } else {
                Step::None
            };
            if step != Step::None {
                self.find_scroll_to_current(cx);
                scrolled = true;
            }
        }
        if !scrolled && self.find.as_ref().is_some_and(|f| f.scroll_after) {
            self.find_scroll_to_current(cx);
        }
        if need_followup {
            self.find_follow_output(cx);
        }
        cx.notify();
        false
    }

    /// Output arrived: search again, at most every [`REFRESH_GAP`] (one search is scheduled for the
    /// end of the gap when it falls inside it), and never while one is going.
    pub(super) fn find_follow_output(&mut self, cx: &mut Context<Self>) {
        let Some(bytes) = self
            .lifecycle
            .terminal()
            .map(|t| t.shared.bytes.load(Ordering::Relaxed))
        else {
            return;
        };
        let Some(f) = self.find.as_mut() else { return };
        if f.finder.query().is_empty()
            || (bytes == f.seen_bytes && !f.needs_search)
            || f.finder.is_scanning()
            || f.finder.is_stale()
            || f.debounce.is_some()
        {
            return;
        }
        let since = f.last_search.elapsed();
        if since >= REFRESH_GAP {
            self.find_start(false, cx);
        } else if f.refresh_task.is_none() {
            let wait = REFRESH_GAP - since;
            f.refresh_task = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(wait).await;
                let _ = this.update(cx, |v, cx| {
                    if let Some(f) = v.find.as_mut() {
                        f.refresh_task = None;
                    }
                    v.find_start(false, cx);
                });
            }));
        }
    }

    /// The terminal under the bar changed size, or a new session started in the view: the rows
    /// were renumbered or replaced, so the list is searched again (after a pause, see
    /// [`FindBar::needs_search`]).
    pub(super) fn find_mark_stale(&mut self) {
        if let Some(f) = self.find.as_mut() {
            f.needs_search = true;
            f.scan_task = None;
            f.refresh_task = None;
            f.pending_step = None;
            f.matching_lines.clear();
            f.matching_lines_truncated = false;
            f.finder.abort_scan();
            f.finder.invalidate_incremental();
        }
    }

    /// Bring the current match into view (centred when it was out of sight).
    fn find_scroll_to_current(&mut self, cx: &mut Context<Self>) {
        let (Some(f), Some(t)) = (self.find.as_ref(), self.lifecycle.terminal()) else {
            return;
        };
        let Some(span) = f.finder.current() else {
            return;
        };
        let covered = self.find_covered_rows();
        let mut term = t.term.lock();
        let line = find::line_of_row(&term, span.start.row);
        let offset = term.grid().display_offset();
        let wanted = find::offset_to_show(
            line,
            offset,
            term.screen_lines(),
            term.grid().history_size(),
            covered,
        );
        if let Some(new) = wanted {
            term.scroll_display(Scroll::Delta(new as i32 - offset as i32));
            t.shared.bump_scroll(&term);
        }
        drop(term);
        self.sync_scroll_event(cx);
    }

    /// Go to the next or previous match and show it.
    pub(super) fn find_step(&mut self, forward: bool, cx: &mut Context<Self>) {
        // A query typed a moment ago or marked stale is searched now, not after the pause.
        if self
            .find
            .as_ref()
            .is_some_and(|f| f.finder.is_stale() || f.needs_search)
        {
            self.find_start(false, cx);
        }
        let Some(f) = self.find.as_mut() else { return };
        if f.finder.is_scanning() {
            f.pending_step = Some(forward);
            cx.notify();
            return;
        }
        let step = if forward {
            f.finder.next()
        } else {
            f.finder.previous()
        };
        if step != Step::None {
            self.find_scroll_to_current(cx);
        }
        cx.notify();
    }

    fn find_toggle(&mut self, which: FindToggle, cx: &mut Context<Self>) {
        let Some(f) = self.find.as_mut() else { return };
        let mut o = f.finder.options();
        match which {
            FindToggle::Case => o.case_sensitive = !o.case_sensitive,
            FindToggle::WholeWord => o.whole_word = !o.whole_word,
            FindToggle::Regex => o.regex = !o.regex,
        }
        f.finder.set_options(o);
        f.focus_pending = true;
        self.find_start(true, cx);
    }

    /// Keys of the bar, ahead of the field: Enter / F3 next, with Shift previous, Esc close,
    /// Alt+C (case), Alt+W (whole word), and Alt+R (regex). Everything else is the field's own.
    fn find_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        let m = ks.modifiers;
        if m.control || m.platform {
            return;
        }
        match (ks.key.as_str(), m.alt, m.shift) {
            ("escape", false, _) => self.close_find(window, cx),
            ("enter" | "f3", false, shift) => self.find_step(!shift, cx),
            ("c", true, false) => self.find_toggle(FindToggle::Case, cx),
            ("w", true, false) => self.find_toggle(FindToggle::WholeWord, cx),
            ("r", true, false) => self.find_toggle(FindToggle::Regex, cx),
            _ => return,
        }
        cx.stop_propagation();
    }

    /// The pane is too narrow for the bar on one line at the top right: it then spans the pane
    /// and wraps (rc.4 on-screen item 5: the bar spilled over the sidebar and the start of the
    /// query was off the window).
    fn find_bar_narrow(&self) -> bool {
        self.bounds
            .is_some_and(|b| find_bar_is_narrow(f32::from(b.size.width)))
    }

    /// Grid rows at the top that the bar covers.
    fn find_covered_rows(&self) -> usize {
        let Some(m) = self.metrics else { return 0 };
        let laid_out = self.find.as_ref().map_or(0.0, |f| f.bar_h.get());
        covered_rows(laid_out, self.find_bar_narrow(), f32::from(m.lh))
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

    /// Borrow all current find matches and the active match index for the scrollbar overview rail.
    pub(super) fn find_scrollbar_spans(
        &self,
    ) -> (&[nekoterm_term_core::find::Span], Option<usize>) {
        match &self.find {
            Some(f) => (f.finder.matches(), f.finder.current_index()),
            None => (&[], None),
        }
    }

    /// The bar, to be a child of the terminal's root element.
    pub(super) fn render_find_bar(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        // A resize or a new session renumbered the rows: search again once things settle.
        if self.find.as_ref().is_some_and(|f| f.needs_search) {
            self.find_debounced(false, cx);
        }
        let p = palette::current(cx);
        let f = self.find.as_mut()?;
        if f.focus_pending {
            f.focus_pending = false;
            f.field.read(cx).focus(window);
        }
        let label = f.finder.label();
        let o: FindOptions = f.finder.options();
        let no_hit = !f.finder.query().is_empty() && f.finder.current().is_none();
        let show_lines = f.show_lines;
        let current_row = f.finder.current().map(|s| s.start.row);
        let matching_lines = if show_lines {
            f.matching_lines.clone()
        } else {
            Vec::new()
        };
        let matching_lines_truncated = f.matching_lines_truncated;
        let lines_scroll = f.lines_scroll.clone();
        let field = f.field.clone();
        let bar_h = f.bar_h.clone();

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
                    .flex_items_center()
                    .rounded(px(R_CONTROL))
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
        let narrow = self.find_bar_narrow();
        let layout = bar_layout(narrow);
        let count = div()
            .flex_none()
            .min_w(px(72.0))
            .px_1()
            .text_color(ui_hsla(if no_hit { p.danger } else { p.text_dim }))
            .child(label);
        let lines_tip = if show_lines {
            "Hide matching lines"
        } else {
            "Show matching lines"
        };
        let buttons = [
            button(
                "find-prev",
                "Prev",
                "Previous match (Shift+Enter, Shift+F3)",
                false,
                |v, _w, cx| {
                    v.find_step(false, cx);
                    v.find_refocus();
                },
            ),
            button(
                "find-next",
                "Next",
                "Next match (Enter, F3)",
                false,
                |v, _w, cx| {
                    v.find_step(true, cx);
                    v.find_refocus();
                },
            ),
            button(
                "find-case",
                "Aa",
                "Match case (Alt+C)",
                o.case_sensitive,
                |v, _w, cx| v.find_toggle(FindToggle::Case, cx),
            ),
            button(
                "find-word",
                "Ab",
                "Match whole word (Alt+W)",
                o.whole_word,
                |v, _w, cx| v.find_toggle(FindToggle::WholeWord, cx),
            ),
            button(
                "find-regex",
                ".*",
                "Regular expression (Alt+R)",
                o.regex,
                |v, _w, cx| v.find_toggle(FindToggle::Regex, cx),
            ),
            button(
                "find-filter",
                "Lines",
                lines_tip,
                show_lines,
                |v, _w, cx| v.toggle_find_lines(cx),
            ),
            button(
                "find-all-tabs",
                "All tabs",
                "Search across all open tabs",
                false,
                |v, _w, cx| {
                    if let Some(f) = v.find.as_ref() {
                        let query = f.field.read(cx).text().to_string();
                        let opts = f.finder.options();
                        cx.emit(ViewEvent::SearchAllTabs { query, opts });
                    }
                },
            ),
            button("find-close", "Close", "Close (Esc)", false, |v, w, cx| {
                v.close_find(w, cx)
            }),
        ];
        // Wide: one line, a fixed field at the top right. Narrow: the bar spans the pane (never
        // past its edges); the field has the first line to itself and the count and buttons wrap
        // below it (`bar_layout`).
        let bar = div().id("find-bar").absolute().top(px(FIND_BAR_TOP));
        let bar = if narrow {
            bar.left(px(4.0)).right(px(4.0))
        } else {
            bar.right(px(16.0))
        };
        let field_box = div()
            .flex_none()
            .min_w(px(layout.field_min))
            .h(px(24.0))
            .child(field);
        let field_box = if narrow {
            field_box.w_full()
        } else {
            field_box.w(px(200.0))
        };
        let top_controls = if layout.count_beside_field {
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_1()
                .child(field_box)
                .child(count)
                .children(buttons)
        } else {
            div()
                .flex()
                .flex_col()
                .gap(px(layout.row_gap))
                .child(field_box)
                .child(
                    div()
                        .hbox()
                        .flex_wrap()
                        .items_center()
                        .gap_1()
                        .child(count)
                        .children(buttons),
                )
        };
        let mut bar = bar
            .flex()
            .flex_col()
            .px_2()
            .py(px(4.0))
            .bg(ui_hsla(p.raised))
            .border_1()
            .border_color(ui_hsla(p.border))
            .rounded(px(R_CARD))
            .shadow_md()
            .text_size(px(T_SMALL))
            .text_color(ui_hsla(p.text))
            .capture_key_down(
                cx.listener(|this, ev: &KeyDownEvent, window, cx| this.find_key(ev, window, cx)),
            )
            .on_mouse_down(MouseButton::Left, stop)
            .on_mouse_down(MouseButton::Right, stop)
            .on_mouse_down(MouseButton::Middle, stop)
            .on_scroll_wheel(|_e, _w, cx| cx.stop_propagation())
            // The height the bar is laid out at (it wraps in a narrow pane), for scrolling the
            // current match clear of it.
            .child(
                gpui::canvas(
                    move |bounds, _, _| bar_h.set(f32::from(bounds.size.height)),
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .child(top_controls);

        if show_lines {
            let line_count = matching_lines.len();
            let header_text = if line_count == 0 {
                "No matching lines".to_string()
            } else if matching_lines_truncated {
                format!("{line_count}+ matching lines")
            } else if line_count == 1 {
                "1 matching line".to_string()
            } else {
                format!("{line_count} matching lines")
            };
            let copy_btn = div()
                .id("find-copy-lines")
                .px(px(6.0))
                .h(px(20.0))
                .flex_items_center()
                .rounded(px(R_CONTROL))
                .border_1()
                .border_color(ui_hsla(p.border))
                .bg(ui_hsla(p.panel))
                .text_color(ui_hsla(if line_count == 0 { p.text_dim } else { p.text }))
                .cursor_pointer()
                .hover(move |s| s.bg(ui_hsla(p.hover)))
                .child("Copy lines")
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _e: &MouseDownEvent, _window, cx| {
                        cx.stop_propagation();
                        this.copy_matching_lines(cx);
                    }),
                );
            let mut list = div()
                .id("find-lines-list")
                .flex()
                .flex_col()
                .max_h(px(220.0))
                .overflow_y_scroll()
                .track_scroll(&lines_scroll)
                .gap(px(1.0));
            for (idx, (row, text)) in matching_lines.into_iter().enumerate() {
                let is_cur = current_row == Some(row);
                let shown = crate::ui::display::display_text(&text, 240);
                list = list.child(
                    div()
                        .id(("find-line-row", idx))
                        .px(px(6.0))
                        .py(px(2.0))
                        .rounded(px(R_CONTROL))
                        .bg(ui_hsla(if is_cur { p.selected } else { p.panel }))
                        .text_color(ui_hsla(if is_cur { p.selected_text } else { p.text }))
                        .cursor_pointer()
                        .hover(move |s| s.bg(ui_hsla(p.hover)))
                        .truncate()
                        .child(if shown.is_empty() {
                            " ".to_string()
                        } else {
                            shown
                        })
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _e: &MouseDownEvent, _window, cx| {
                                cx.stop_propagation();
                                this.find_jump_to_row(row, cx);
                            }),
                        ),
                );
            }
            let drawer = div()
                .id("find-lines-drawer")
                .mt(px(4.0))
                .pt(px(4.0))
                .border_t_1()
                .border_color(ui_hsla(p.border))
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(div().text_color(ui_hsla(p.text_dim)).child(header_text))
                        .child(copy_btn),
                )
                .child(list);
            bar = bar.child(drawer);
        }
        Some(bar.into_any_element())
    }

    /// After a click on a button of the bar the keyboard returns to the field.
    fn find_refocus(&mut self) {
        if let Some(f) = self.find.as_mut() {
            f.focus_pending = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_narrow_pane_gets_the_wrapping_bar() {
        // rc.4 on-screen item 5: a pane of about 240 px had a 520 px bar sticking out of it.
        assert!(find_bar_is_narrow(240.0));
        assert!(find_bar_is_narrow(FIND_BAR_ONE_LINE - 1.0));
        assert!(!find_bar_is_narrow(FIND_BAR_ONE_LINE));
        assert!(!find_bar_is_narrow(1200.0));
    }

    #[test]
    fn a_narrow_bar_keeps_the_count_off_the_field_and_room_for_its_ring() {
        // rc.4 second on-screen check, item 2: in a narrow pane the field's box (80 px least)
        // was narrower than the field itself (it never shrinks below MIN_FIELD_WIDTH), so the
        // match count ran over the field's end, and the buttons wrapped 4 px under the field
        // and drew over its focus ring (notches).
        let n = bar_layout(true);
        assert!(!n.count_beside_field, "the count goes under the field");
        assert!(n.field_min >= crate::ui::text_field::MIN_FIELD_WIDTH);
        assert!(
            n.row_gap >= RING_ROOM,
            "the next line clears the field's ring"
        );
        // One line: the count after a fixed field, as before.
        let w = bar_layout(false);
        assert!(w.count_beside_field);
        assert!(w.field_min >= crate::ui::text_field::MIN_FIELD_WIDTH);
    }

    #[test]
    fn the_rows_under_the_bar_follow_its_laid_out_height() {
        // Review of the rc.4 polish: a pane under 300 px wraps the bar onto three lines, and the
        // estimate of two left the current match under the third.
        assert_eq!(
            covered_rows(0.0, false, 16.0),
            3,
            "one line, before the first frame"
        );
        assert_eq!(
            covered_rows(0.0, true, 16.0),
            5,
            "estimate for a narrow pane"
        );
        assert_eq!(
            covered_rows(3.0 * FIND_BAR_ROW, true, 16.0),
            7,
            "three lines laid out"
        );
    }

    #[cfg(not(windows))]
    struct TestHost {
        view: Entity<TerminalView>,
    }

    #[cfg(not(windows))]
    impl Render for TestHost {
        fn render(
            &mut self,
            _w: &mut gpui::Window,
            _cx: &mut gpui::Context<Self>,
        ) -> impl IntoElement {
            div().size_full().child(self.view.clone())
        }
    }

    #[cfg(not(windows))]
    impl TerminalView {
        /// Run the slices of the search until it ends. One slice works for at most
        /// [`find::SLICE`] of the clock, so how many a search takes depends on how busy the
        /// machine is: a test that needs the result runs slices until there are none left
        /// instead of assuming the first one is the last.
        fn drain_find_slices(&mut self, cx: &mut gpui::Context<Self>) {
            while self.find_slice(cx) {}
        }
    }

    #[cfg(not(windows))]
    struct DummySession;
    #[cfg(not(windows))]
    impl crate::session::Session for DummySession {
        fn write(&self, _data: &[u8]) {}
        fn resize(&self, _cols: u16, _rows: u16) {}
        fn close(&self) {}
    }

    #[cfg(not(windows))]
    struct ChannelEvents(std::sync::mpsc::Receiver<crate::session::SessionEvent>);
    #[cfg(not(windows))]
    impl crate::session::EventSource for ChannelEvents {
        fn recv(&mut self) -> Option<crate::session::SessionEvent> {
            self.0.recv().ok()
        }
    }

    #[cfg(not(windows))]
    fn spawn_find_view(
        cx: &mut gpui::TestAppContext,
    ) -> (
        Entity<TerminalView>,
        std::sync::mpsc::Sender<crate::session::SessionEvent>,
        &mut gpui::VisualTestContext,
    ) {
        let (tx, rx) = std::sync::mpsc::channel();
        let view = cx.update(|app| {
            app.new(|cx| {
                TerminalView::from_connected_with(
                    TermSettings::default(),
                    std::sync::Arc::new(crate::theme::Theme::default()),
                    "find-test".into(),
                    crate::session::Connected {
                        session: std::sync::Arc::new(DummySession),
                        events: Box::new(ChannelEvents(rx)),
                    },
                    None,
                    40,
                    6,
                    cx,
                )
            })
        });
        let v2 = view.clone();
        let (_, vcx) = cx.add_window_view(move |_, _| TestHost { view: v2 });
        (view, tx, vcx)
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn find_mark_stale_cancels_scan_and_step_defers_while_scanning(cx: &mut gpui::TestAppContext) {
        let (view, tx, vcx) = spawn_find_view(cx);
        let mut payload = String::new();
        for i in 0..60 {
            payload.push_str(&format!("alpha beta {i}\r\n"));
        }
        tx.send(crate::session::SessionEvent::Output(bytes::Bytes::from(
            payload,
        )))
        .expect("send");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while vcx.update(|_, app| {
            view.read(app)
                .terminal()
                .is_some_and(|t| t.shared.bytes.load(Ordering::Relaxed) == 0)
        }) {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(2));
        }

        vcx.update(|window, app| {
            view.update(app, |v, cx| {
                v.open_find(window, cx);
                let f = v.find.as_mut().expect("find bar");
                f.finder.set_query("alpha");
                v.find_start(false, cx);
                v.drain_find_slices(cx);
            });
        });

        // Simulate an in-flight scan by injecting a fresh multi-step scan state and calling find_step.
        vcx.update(|_, app| {
            view.update(app, |v, cx| {
                let anchor = {
                    let t = v.lifecycle.terminal().expect("term").term.lock();
                    find::viewport_anchor(&t)
                };
                let f = v.find.as_mut().expect("find bar");
                let before_idx = f.finder.current_index();
                assert!(before_idx.is_some());
                // Switch query to "beta", begin a scan without finishing, then step.
                f.finder.set_query("beta");
                f.finder.prepare();
                f.finder.begin(anchor);
                assert!(f.finder.is_scanning());
                // Step while scanning must record pending_step rather than stepping old "alpha" matches.
                v.find_step(false, cx);
                let f = v.find.as_ref().expect("find bar");
                assert_eq!(f.pending_step, Some(false));
                assert_eq!(f.finder.current_index(), before_idx);

                // Finishing the slice executes the deferred step on "beta" matches.
                v.drain_find_slices(cx);
                let f = v.find.as_ref().expect("find bar");
                assert_eq!(f.pending_step, None);
                assert!(f.finder.current().is_some());
            });
        });

        // Verify find_mark_stale aborts scan + clears tasks, and find_slice detects mid-scan bytes.
        vcx.update(|_, app| {
            view.update(app, |v, cx| {
                let anchor = {
                    let t = v.lifecycle.terminal().expect("term").term.lock();
                    find::viewport_anchor(&t)
                };
                let f = v.find.as_mut().expect("find bar");
                f.finder.begin(anchor);
                f.scan_task = Some(cx.spawn(async move |_, _| {}));
                f.refresh_task = Some(cx.spawn(async move |_, _| {}));
                assert!(f.finder.is_scanning());
                v.find_mark_stale();
                let f = v.find.as_ref().expect("find bar");
                assert!(!f.finder.is_scanning());
                assert!(f.scan_task.is_none());
                assert!(f.refresh_task.is_none());
                assert!(f.needs_search);

                // Now simulate output arriving during scan: seen_bytes < shared.bytes triggers follow-up.
                v.find_start(false, cx);
                let shared = v.lifecycle.terminal().expect("term").shared.clone();
                shared.bytes.fetch_add(10, Ordering::Relaxed);
                let f = v.find.as_mut().expect("find bar");
                f.finder.begin(anchor);
                v.drain_find_slices(cx);
                let f = v.find.as_ref().expect("find bar");
                assert!(
                    f.refresh_task.is_some()
                        || f.seen_bytes == shared.bytes.load(Ordering::Relaxed),
                    "find_slice must schedule or run follow-up search when bytes arrived mid-scan"
                );
            });
        });
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn find_whole_word_and_lines_drawer_and_jump_to_row(cx: &mut gpui::TestAppContext) {
        let (view, tx, vcx) = spawn_find_view(cx);
        let payload = "foo bar\r\nfoobar baz\r\nplain line\r\nfoo again\r\n";
        tx.send(crate::session::SessionEvent::Output(bytes::Bytes::from(
            payload,
        )))
        .expect("send");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while vcx.update(|_, app| {
            view.read(app)
                .terminal()
                .is_some_and(|t| t.shared.bytes.load(Ordering::Relaxed) == 0)
        }) {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(2));
        }

        vcx.update(|window, app| {
            view.update(app, |v, cx| {
                v.open_find(window, cx);
                let f = v.find.as_mut().expect("find bar");
                f.finder.set_query("foo");
                v.find_start(false, cx);
                v.drain_find_slices(cx);
                assert_eq!(v.find.as_ref().unwrap().finder.matches().len(), 3);

                // Toggle whole-word on: "foobar" excluded -> 2 matches.
                v.find_toggle(FindToggle::WholeWord, cx);
                v.drain_find_slices(cx);
                assert!(v.find.as_ref().unwrap().finder.options().whole_word);
                assert_eq!(v.find.as_ref().unwrap().finder.matches().len(), 2);

                // Open matching-lines drawer: 2 unique lines extracted.
                v.toggle_find_lines(cx);
                let lines = &v.find.as_ref().unwrap().matching_lines;
                assert_eq!(lines.len(), 2);
                assert_eq!(lines[0].1, "foo bar");
                assert_eq!(lines[1].1, "foo again");

                // Jumping to first matching line sets current match to that row.
                let first_row = lines[0].0;
                v.jump_to_find_row(
                    "foo",
                    FindOptions {
                        case_sensitive: false,
                        whole_word: true,
                        regex: false,
                    },
                    first_row,
                    window,
                    cx,
                );
                v.drain_find_slices(cx);
                assert_eq!(
                    v.find
                        .as_ref()
                        .unwrap()
                        .finder
                        .current()
                        .map(|s| s.start.row),
                    Some(first_row)
                );

                // Marking find stale (e.g. clear_scrollback or restart) must clear cached lines.
                assert!(!v.find.as_ref().unwrap().matching_lines.is_empty());
                v.find_mark_stale();
                assert!(v.find.as_ref().unwrap().matching_lines.is_empty());
            });
        });
    }
}
