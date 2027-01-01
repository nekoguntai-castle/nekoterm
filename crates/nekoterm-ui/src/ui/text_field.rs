//! The one text input of the app: single line or multi-line, selection, clipboard,
//! IME through gpui's input handler, masked mode for secrets. Quick connect, the SSH
//! prompts, every dialog field and the search box use this entity.
//!
//! Editing logic lives in [`TextBuffer`]; this file maps keys to it, paints, and
//! implements `EntityInputHandler`.

use crate::ui::palette::{Palette, hsla, hsla_a};
use crate::ui::scale::{R_CONTROL, T_BODY, srem};
use crate::ui::text_buffer::{Charset, TextBuffer};
use gpui::{
    App, Bounds, ClipboardItem, Context, CursorStyle, Element, ElementId, ElementInputHandler,
    Entity, EntityInputHandler, EventEmitter, FocusHandle, Focusable, GlobalElementId,
    InspectorElementId, InteractiveElement, IntoElement, KeyDownEvent, LayoutId, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point, Render, ShapedLine,
    SharedString, Style, Styled, TextRun, UTF16Selection, UnderlineStyle, Window, div, fill, point,
    px, relative, size,
};
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use unicode_segmentation::UnicodeSegmentation;

const BULLET: &str = "\u{2022}";
/// Upper bound on cached shaped lines kept per field when scrolling a large multiline buffer.
const MAX_CACHED_SHAPED_LINES: usize = 512;

#[inline]
fn f32_bits(v: f32) -> u32 {
    if v == 0.0 {
        0.0f32.to_bits()
    } else if v.is_nan() {
        f32::NAN.to_bits()
    } else {
        v.to_bits()
    }
}

#[inline]
fn hsla_bits(c: gpui::Hsla) -> [u32; 4] {
    [f32_bits(c.h), f32_bits(c.s), f32_bits(c.l), f32_bits(c.a)]
}

fn compute_line_spans(text: &str, placeholder: &str, empty: bool) -> Vec<(usize, usize)> {
    if empty {
        return vec![(0, placeholder.len())];
    }
    let mut spans = Vec::new();
    let mut start = 0usize;
    for src in text.split('\n') {
        let end = start + src.len();
        spans.push((start, end));
        start = end + 1;
    }
    spans
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ShapeCacheKey {
    content_gen: u64,
    font: gpui::Font,
    font_size_bits: u32,
    text_color_bits: [u32; 4],
    muted_color_bits: [u32; 4],
    show_placeholder: bool,
    bullets: bool,
    marked_range: Option<(usize, usize)>,
    scale_factor_bits: u32,
}

#[derive(Default)]
struct ShapeCache {
    key: Option<ShapeCacheKey>,
    /// Byte `(start, end)` of each line in `buf.text()` (or `[(0, placeholder.len())]` when empty).
    line_spans: Vec<(usize, usize)>,
    /// On-demand shaped lines indexed by line number (only visible + hit-test/IME lines are shaped).
    lines: HashMap<usize, Rc<ShapedLine>>,
    #[cfg(all(test, not(windows)))]
    shape_count: usize,
}

impl ShapeCache {
    fn clear(&mut self) {
        self.key = None;
        self.line_spans.clear();
        self.lines.clear();
    }
}

pub enum FieldEvent {
    /// The text changed (typing, paste, IME commit, `set_text` does not emit).
    Changed,
    /// Enter in a single-line field (Ctrl+Enter in a multi-line one).
    Submit,
    /// Escape.
    Cancel,
}

/// A keyboard command a field understands. Pure, so the key table is testable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditCmd {
    Left { extend: bool },
    Right { extend: bool },
    WordLeft { extend: bool },
    WordRight { extend: bool },
    Home { extend: bool },
    End { extend: bool },
    DocStart { extend: bool },
    DocEnd { extend: bool },
    Up { extend: bool },
    Down { extend: bool },
    Backspace,
    Delete,
    DeleteWordBack,
    DeleteWordForward,
    DeleteToLineStart,
    DeleteToLineEnd,
    SelectAll,
    Copy,
    Cut,
    Paste,
    Enter,
    Newline,
    Escape,
    FocusNext,
    FocusPrev,
}

/// Map a keystroke to a command. `None` means "not ours": plain printable keys fall
/// through to gpui's input handler (which is also how IME and dead keys arrive), and
/// unknown shortcuts bubble up to the app.
#[cfg_attr(not(test), allow(dead_code))]
pub fn command_for(
    key: &str,
    ctrl: bool,
    alt: bool,
    shift: bool,
    multiline: bool,
) -> Option<EditCmd> {
    command_for_os(key, ctrl, alt, shift, false, false, multiline)
}

/// Platform-aware variant of [`command_for`] that handles macOS `Cmd+...` editing shortcuts.
pub fn command_for_os(
    key: &str,
    ctrl: bool,
    alt: bool,
    shift: bool,
    platform: bool,
    is_macos: bool,
    multiline: bool,
) -> Option<EditCmd> {
    use EditCmd::*;
    if platform {
        if !is_macos || ctrl || alt {
            return None;
        }
        return match (key, shift) {
            ("a", false) => Some(SelectAll),
            ("c", _) => Some(Copy),
            ("x", false) => Some(Cut),
            ("v", _) => Some(Paste),
            ("left", s) => Some(Home { extend: s }),
            ("right", s) => Some(End { extend: s }),
            ("up", s) if multiline => Some(DocStart { extend: s }),
            ("down", s) if multiline => Some(DocEnd { extend: s }),
            ("backspace", _) => Some(DeleteToLineStart),
            ("enter", _) => Some(Enter),
            _ => None,
        };
    }
    if alt && !ctrl {
        return match key {
            "b" | "left" => Some(WordLeft { extend: shift }),
            "f" | "right" => Some(WordRight { extend: shift }),
            "backspace" => Some(DeleteWordBack),
            "d" => Some(DeleteWordForward),
            _ => None,
        };
    }
    if ctrl && !alt {
        return match (key, shift) {
            ("left", s) => Some(WordLeft { extend: s }),
            ("right", s) => Some(WordRight { extend: s }),
            ("home", s) => Some(DocStart { extend: s }),
            ("end", s) => Some(DocEnd { extend: s }),
            ("a", false) => Some(SelectAll),
            ("c", _) => Some(Copy),
            ("x", false) => Some(Cut),
            ("v", _) => Some(Paste),
            ("backspace", _) => Some(DeleteWordBack),
            ("delete", _) => Some(DeleteWordForward),
            ("u", false) => Some(DeleteToLineStart),
            ("k", false) => Some(DeleteToLineEnd),
            ("enter", _) => Some(Enter),
            _ => None,
        };
    }
    match (key, shift) {
        ("left", s) => Some(Left { extend: s }),
        ("right", s) => Some(Right { extend: s }),
        ("home", s) => Some(Home { extend: s }),
        ("end", s) => Some(End { extend: s }),
        ("up", s) if multiline => Some(Up { extend: s }),
        ("down", s) if multiline => Some(Down { extend: s }),
        ("backspace", _) => Some(Backspace),
        ("delete", false) => Some(Delete),
        ("delete", true) => Some(Cut),
        ("insert", true) => Some(Paste),
        ("insert", false) => None,
        ("enter", false) if multiline => Some(Newline),
        ("enter", _) => Some(Enter),
        ("escape", _) => Some(Escape),
        ("tab", false) => Some(FocusNext),
        ("tab", true) => Some(FocusPrev),
        _ => None,
    }
}

/// Where a click lands, for selection by click count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClickKind {
    Place,
    Word,
    Line,
}

pub fn click_kind(count: usize) -> ClickKind {
    match count {
        0 | 1 => ClickKind::Place,
        2 => ClickKind::Word,
        _ => ClickKind::Line,
    }
}

#[derive(Default)]
struct Layout {
    bounds: Bounds<Pixels>,
    /// Line index -> (byte start of the line in the real text, shaped display line).
    lines: HashMap<usize, (usize, Rc<ShapedLine>)>,
    /// Total logical line count of the non-empty buffer (0 when empty).
    total_lines: usize,
    line_height: Pixels,
    /// First visible line index and horizontal offset used for the last paint.
    first_line: usize,
    scroll_x: Pixels,
}

/// A field never shrinks below this, whatever its parent's width does (a parent without a
/// definite width would otherwise collapse it to a few pixels).
pub const MIN_FIELD_WIDTH: f32 = 120.0;

pub struct TextField {
    buf: TextBuffer,
    focus: FocusHandle,
    placeholder: SharedString,
    masked: bool,
    reveal: bool,
    enabled: bool,
    invalid: bool,
    rows: usize,
    palette: Palette,
    selecting: bool,
    layout: Layout,
    content_gen: u64,
    shape_cache: ShapeCache,
    scroll_x: Pixels,
    first_line: usize,
    id: SharedString,
    /// A font family for the text (a field that holds code or a command); `None`: the window's.
    family: Option<SharedString>,
    /// Semantic accessibility label (falls back to placeholder when unset).
    a11y_label: Option<SharedString>,
    /// Room left and right of the text, for something drawn over the field (an icon, a hint).
    pad: (Pixels, Pixels),
}

impl EventEmitter<FieldEvent> for TextField {}

impl Focusable for TextField {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl TextField {
    pub fn new(id: impl Into<SharedString>, cx: &mut Context<Self>) -> TextField {
        TextField {
            buf: TextBuffer::new(false),
            focus: cx.focus_handle().tab_stop(true),
            placeholder: SharedString::default(),
            masked: false,
            reveal: false,
            enabled: true,
            invalid: false,
            rows: 1,
            palette: crate::ui::palette::current(cx),
            selecting: false,
            layout: Layout::default(),
            content_gen: 0,
            shape_cache: ShapeCache::default(),
            scroll_x: px(0.0),
            first_line: 0,
            id: id.into(),
            family: None,
            a11y_label: None,
            pad: (px(6.0), px(6.0)),
        }
    }

    /// Attach an explicit semantic accessibility label (AccessKit-ready).
    pub fn with_a11y_label(mut self, label: impl Into<SharedString>) -> Self {
        self.a11y_label = Some(label.into());
        self
    }

    /// Semantic accessibility metadata for this text field.
    pub fn a11y_props(&self) -> crate::ui::a11y::A11yProps {
        let lbl = self
            .a11y_label
            .clone()
            .unwrap_or_else(|| self.placeholder.clone());
        crate::ui::a11y::A11yProps::text_input(lbl)
            .disabled(!self.enabled)
            .invalid(self.invalid)
            .password(self.masked && !self.reveal)
    }

    /// Leave `left` and `right` pixels of room beside the text (default 6 each).
    pub fn with_padding(mut self, left: f32, right: f32) -> Self {
        self.pad = (px(left), px(right));
        self
    }

    /// Draw the text in this font family (for text that is code).
    pub fn with_family(mut self, family: impl Into<SharedString>) -> Self {
        self.family = Some(family.into());
        self
    }

    /// Change the family of an existing field (the user's font setting changed).
    pub fn set_family(&mut self, family: Option<SharedString>, cx: &mut Context<Self>) {
        if self.family != family {
            self.family = family;
            cx.notify();
        }
    }

    pub fn multiline(mut self, rows: usize) -> Self {
        self.buf = TextBuffer::new(true);
        self.rows = rows.max(2);
        self
    }

    pub fn masked(mut self) -> Self {
        self.masked = true;
        self.buf.set_secret(true);
        self
    }

    pub fn placeholder(mut self, p: impl Into<SharedString>) -> Self {
        self.placeholder = p.into();
        self.invalidate_content();
        self
    }

    pub fn with_text(mut self, t: &str) -> Self {
        self.buf.set_text(t);
        self.invalidate_content();
        self
    }

    pub fn with_charset(mut self, c: Charset) -> Self {
        self.buf.set_charset(c);
        self
    }

    pub fn with_max_chars(mut self, n: usize) -> Self {
        self.buf.set_max_chars(Some(n));
        self
    }

    pub fn text(&self) -> &str {
        self.buf.text()
    }

    pub fn is_masked(&self) -> bool {
        self.masked
    }

    pub fn buffer(&self) -> &TextBuffer {
        &self.buf
    }

    fn invalidate_content(&mut self) {
        self.content_gen = self.content_gen.wrapping_add(1);
        self.layout.lines.clear();
        self.layout.total_lines = 0;
        self.shape_cache.clear();
    }

    pub fn set_text(&mut self, t: &str, cx: &mut Context<Self>) {
        self.buf.set_text(t);
        self.invalidate_content();
        self.scroll_x = px(0.0);
        cx.notify();
    }

    /// Type `t` at the cursor as if the user had (emits `Changed`).
    pub fn insert_text(&mut self, t: &str, cx: &mut Context<Self>) {
        self.buf.insert(t);
        self.changed(cx);
    }

    /// Move the text out and clear the field (secrets: the buffer is zeroised).
    pub fn take_text(&mut self, cx: &mut Context<Self>) -> String {
        let t = self.buf.text().to_string();
        self.buf.clear();
        self.invalidate_content();
        cx.notify();
        t
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        self.buf.clear();
        self.invalidate_content();
        cx.notify();
    }

    pub fn set_placeholder(&mut self, p: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.placeholder = p.into();
        self.invalidate_content();
        cx.notify();
    }

    pub fn set_masked(&mut self, masked: bool, cx: &mut Context<Self>) {
        self.masked = masked;
        self.buf.set_secret(masked);
        self.invalidate_content();
        cx.notify();
    }

    /// Show a masked field's text (the user pressed "show").
    pub fn set_reveal(&mut self, reveal: bool, cx: &mut Context<Self>) {
        self.reveal = reveal;
        self.invalidate_content();
        cx.notify();
    }

    pub fn set_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.enabled = enabled;
        cx.notify();
    }

    pub fn set_invalid(&mut self, invalid: bool, cx: &mut Context<Self>) {
        if self.invalid != invalid {
            self.invalid = invalid;
            cx.notify();
        }
    }

    pub fn set_palette(&mut self, p: Palette) {
        self.palette = p;
    }

    pub fn select_all(&mut self, cx: &mut Context<Self>) {
        self.buf.select_all();
        cx.notify();
    }

    pub fn focus(&self, window: &mut Window) {
        window.focus(&self.focus);
    }

    fn shows_bullets(&self) -> bool {
        self.masked && !self.reveal
    }

    fn changed(&mut self, cx: &mut Context<Self>) {
        self.invalidate_content();
        cx.emit(FieldEvent::Changed);
        cx.notify();
    }

    fn run(&mut self, cmd: EditCmd, window: &mut Window, cx: &mut Context<Self>) {
        use EditCmd::*;
        match cmd {
            Left { extend } => self.buf.left(extend),
            Right { extend } => self.buf.right(extend),
            WordLeft { extend } => self.buf.word_left(extend),
            WordRight { extend } => self.buf.word_right(extend),
            Home { extend } => self.buf.home(extend),
            End { extend } => self.buf.end(extend),
            DocStart { extend } => self.buf.doc_start(extend),
            DocEnd { extend } => self.buf.doc_end(extend),
            Up { extend } => self.buf.up(extend),
            Down { extend } => self.buf.down(extend),
            SelectAll => self.buf.select_all(),
            Backspace => {
                if self.buf.backspace() {
                    self.changed(cx);
                }
            }
            Delete => {
                if self.buf.delete() {
                    self.changed(cx);
                }
            }
            DeleteWordBack => {
                if self.buf.delete_word_back() {
                    self.changed(cx);
                }
            }
            DeleteWordForward => {
                if self.buf.delete_word_forward() {
                    self.changed(cx);
                }
            }
            DeleteToLineStart => {
                if self.buf.delete_to_line_start() {
                    self.changed(cx);
                }
            }
            DeleteToLineEnd => {
                if self.buf.delete_to_line_end() {
                    self.changed(cx);
                }
            }
            Copy => {
                // A masked field never puts its text on the clipboard.
                if !self.shows_bullets() && self.buf.has_selection() {
                    cx.write_to_clipboard(ClipboardItem::new_string(
                        self.buf.selected_text().to_string(),
                    ));
                }
            }
            Cut => {
                if !self.shows_bullets() && self.buf.has_selection() {
                    cx.write_to_clipboard(ClipboardItem::new_string(
                        self.buf.selected_text().to_string(),
                    ));
                    self.buf.backspace();
                    self.changed(cx);
                }
            }
            Paste => {
                if let Some(t) = cx.read_from_clipboard().and_then(|c| c.text()) {
                    self.buf.insert(&t);
                    self.changed(cx);
                }
            }
            Enter => cx.emit(FieldEvent::Submit),
            Newline => {
                self.buf.insert("\n");
                self.changed(cx);
            }
            Escape => cx.emit(FieldEvent::Cancel),
            FocusNext => crate::ui::focus::move_focus(window, cx, true),
            FocusPrev => crate::ui::focus::move_focus(window, cx, false),
        }
        cx.notify();
    }

    fn on_key_down(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.enabled {
            return;
        }
        let ks = &ev.keystroke;
        let m = ks.modifiers;
        if let Some(cmd) = command_for_os(
            &ks.key,
            m.control,
            m.alt,
            m.shift,
            m.platform,
            cfg!(target_os = "macos"),
            self.buf.is_multiline(),
        ) {
            self.run(cmd, window, cx);
            cx.stop_propagation();
        }
    }

    // ------------------------------------------------------------- mouse

    fn real_offset(&self, line: usize, display_x: Pixels) -> usize {
        let Some((start, shaped)) = self.layout.lines.get(&line) else {
            return self.buf.len();
        };
        if *start > self.buf.len() || !self.buf.text().is_char_boundary(*start) {
            return self.buf.len();
        }
        let di = shaped.closest_index_for_x(display_x);
        let line_text_end = self.buf.line_end(*start);
        if self.shows_bullets() {
            let n = di / BULLET.len();
            let line_text = &self.buf.text()[*start..line_text_end];
            line_text
                .grapheme_indices(true)
                .nth(n)
                .map_or(line_text_end, |(i, _)| start + i)
        } else {
            let raw = start.saturating_add(di).min(line_text_end);
            // Snap to a valid char boundary so callers (`line_start`, `line_end`) never panic.
            let mut off = raw;
            while off > *start && !self.buf.text().is_char_boundary(off) {
                off -= 1;
            }
            off
        }
    }

    fn offset_at(&self, pos: Point<Pixels>) -> usize {
        let l = &self.layout;
        if l.total_lines == 0 {
            return 0;
        }
        let rel_y = pos.y - l.bounds.top();
        let row = if rel_y < px(0.0) {
            0
        } else {
            (f32::from(rel_y) / f32::from(l.line_height.max(px(1.0)))) as usize
        };
        let line = (l.first_line + row).min(l.total_lines.saturating_sub(1));
        let line = if pos.y > l.bounds.bottom() {
            l.total_lines - 1
        } else {
            line
        };
        self.real_offset(line, pos.x - l.bounds.left() + l.scroll_x)
    }

    fn on_mouse_down(&mut self, ev: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus);
        if !self.enabled || ev.button != MouseButton::Left {
            return;
        }
        let off = self.offset_at(ev.position);
        match click_kind(ev.click_count) {
            ClickKind::Place => {
                self.buf.set_cursor(off, ev.modifiers.shift);
                self.selecting = true;
            }
            ClickKind::Word => {
                let r = self.buf.word_range_at(off);
                self.buf.select_range(r);
            }
            ClickKind::Line => {
                let (s, e) = (self.buf.line_start(off), self.buf.line_end(off));
                self.buf.select_range(s..e);
            }
        }
        cx.notify();
    }

    fn on_mouse_move(&mut self, ev: &MouseMoveEvent, _w: &mut Window, cx: &mut Context<Self>) {
        if self.selecting && ev.pressed_button == Some(MouseButton::Left) {
            let off = self.offset_at(ev.position);
            self.buf.set_cursor(off, true);
            cx.notify();
        }
    }

    fn on_mouse_up(&mut self, _ev: &MouseUpEvent, _w: &mut Window, _cx: &mut Context<Self>) {
        self.selecting = false;
    }
}

impl EntityInputHandler for TextField {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted: &mut Option<Range<usize>>,
        _w: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        // A masked field never hands its text to the platform's input method or accessibility layer.
        if self.masked {
            return None;
        }
        let r = self.buf.range_from_utf16(&range);
        let norm = r.start.min(r.end)..r.start.max(r.end);
        *adjusted = Some(self.buf.range_to_utf16(&norm));
        Some(self.buf.text()[norm].to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore: bool,
        _w: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let sel = self.buf.selection();
        Some(UTF16Selection {
            range: self.buf.range_to_utf16(&sel),
            reversed: self.buf.cursor() < self.buf.anchor(),
        })
    }

    fn marked_text_range(&self, _w: &mut Window, _cx: &mut Context<Self>) -> Option<Range<usize>> {
        self.buf.marked().map(|r| self.buf.range_to_utf16(&r))
    }

    fn unmark_text(&mut self, _w: &mut Window, cx: &mut Context<Self>) {
        if self.buf.marked().is_some() {
            self.buf.unmark();
            self.invalidate_content();
            cx.notify();
        }
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        _w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.enabled {
            return;
        }
        let r = range.map(|r| self.buf.range_from_utf16(&r));
        self.buf.ime_commit(r, text);
        self.changed(cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        new_text: &str,
        sel: Option<Range<usize>>,
        _w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // No IME composition in a masked field: the pre-edit text would be shown to the platform.
        // Final text still arrives through `replace_text_in_range`.
        if !self.enabled || self.masked {
            return;
        }
        let r = range.map(|r| self.buf.range_from_utf16(&r));
        self.buf.ime_mark_utf16(r, new_text, sel);
        self.changed(cx);
    }

    fn bounds_for_range(
        &mut self,
        range: Range<usize>,
        bounds: Bounds<Pixels>,
        _w: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        if self.masked {
            return None;
        }
        let r = self.buf.range_from_utf16(&range);
        let norm = r.start.min(r.end)..r.start.max(r.end);
        let (line, _) = self.buf.line_col(norm.start);
        let (start, shaped) = self.layout.lines.get(&line)?;
        if *start > self.buf.len() || !self.buf.text().is_char_boundary(*start) {
            return None;
        }
        let to_disp = |off: usize| display_index(&self.buf, self.shows_bullets(), *start, off);
        let x0 = shaped.x_for_index(to_disp(norm.start).min(shaped.len())) - self.layout.scroll_x;
        let x1 = shaped.x_for_index(to_disp(norm.end).min(shaped.len())) - self.layout.scroll_x;
        let y = bounds.top()
            + self.layout.line_height * (line.saturating_sub(self.layout.first_line)) as f32;
        Some(Bounds::from_corners(
            point(bounds.left() + x0, y),
            point(
                bounds.left() + x1.max(x0 + px(1.0)),
                y + self.layout.line_height,
            ),
        ))
    }

    fn character_index_for_point(
        &mut self,
        p: Point<Pixels>,
        _w: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let off = self.offset_at(p);
        Some(self.buf.byte_to_utf16(off))
    }
}

/// Byte index inside the displayed line for a real byte offset.
fn display_index(buf: &TextBuffer, bullets: bool, line_start: usize, off: usize) -> usize {
    if bullets {
        buf.text()[line_start..off.max(line_start)]
            .graphemes(true)
            .count()
            * BULLET.len()
    } else {
        off.saturating_sub(line_start)
    }
}

// ------------------------------------------------------------------ element

struct FieldElement {
    field: Entity<TextField>,
}

struct Prepaint {
    /// Visible lines in ascending line order: `(line_idx, byte_start, shaped)`.
    visible: Vec<(usize, usize, Rc<ShapedLine>)>,
    /// Sparse shaped lines needed for hit-testing and IME (`visible` + bottom edge + caret + last + marked).
    layout_lines: HashMap<usize, (usize, Rc<ShapedLine>)>,
    total_lines: usize,
    first_line: usize,
    scroll_x: Pixels,
    line_height: Pixels,
    placeholder: bool,
}

#[allow(clippy::too_many_arguments)]
fn shape_field_line(
    src: &str,
    start: usize,
    bullets: bool,
    empty: bool,
    marked: &Option<Range<usize>>,
    font: &gpui::Font,
    font_size: Pixels,
    color: gpui::Hsla,
    window: &Window,
) -> ShapedLine {
    let display: SharedString = if bullets && !empty {
        BULLET.repeat(src.graphemes(true).count()).into()
    } else {
        src.to_string().into()
    };
    if display.is_empty() {
        return window
            .text_system()
            .shape_line("".into(), font_size, &[], None);
    }
    let mut runs = Vec::new();
    let run = TextRun {
        len: display.len(),
        font: font.clone(),
        color,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    match (marked, bullets, empty) {
        (Some(m), false, false) if m.start < start + src.len() && m.end > start => {
            let s = m.start.saturating_sub(start).min(src.len());
            let e = m.end.saturating_sub(start).min(src.len());
            for (len, ul) in [(s, false), (e - s, true), (src.len() - e, false)] {
                if len > 0 {
                    let mut r = run.clone();
                    r.len = len;
                    if ul {
                        r.underline = Some(UnderlineStyle {
                            color: Some(color),
                            thickness: px(1.0),
                            wavy: false,
                        });
                    }
                    runs.push(r);
                }
            }
        }
        _ => runs.push(run),
    }
    window
        .text_system()
        .shape_line(display, font_size, &runs, None)
}

impl IntoElement for FieldElement {
    type Element = Self;
    fn into_element(self) -> Self {
        self
    }
}

impl Element for FieldElement {
    type RequestLayoutState = ();
    type PrepaintState = Prepaint;

    fn id(&self) -> Option<ElementId> {
        None
    }
    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _i: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let rows = self.field.read(cx).rows;
        let mut style = Style::default();
        style.size.width = relative(1.0).into();
        style.size.height = (window.line_height() * rows as f32).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _i: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _rl: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Prepaint {
        let style = window.text_style();
        let font = style.font();
        let font_size = style.font_size.to_pixels(window.rem_size());
        let line_height = window.line_height();
        let scale_factor = window.scale_factor();
        let paint_rows = (f32::from(bounds.size.height) / f32::from(line_height.max(px(1.0))))
            .round()
            .max(1.0) as usize;

        self.field.update(cx, |f, _| {
            let bullets = f.shows_bullets();
            let empty = f.buf.is_empty();
            let text_color = hsla(f.palette.text);
            let muted_color = hsla_a(f.palette.text_dim, 1.0);
            let color = if empty { muted_color } else { text_color };
            let marked = f.buf.marked();
            let key = ShapeCacheKey {
                content_gen: f.content_gen,
                font: font.clone(),
                font_size_bits: f32_bits(f32::from(font_size)),
                text_color_bits: hsla_bits(text_color),
                muted_color_bits: hsla_bits(muted_color),
                show_placeholder: empty,
                bullets,
                marked_range: marked.as_ref().map(|r| (r.start, r.end)),
                scale_factor_bits: f32_bits(scale_factor),
            };
            if f.shape_cache.key.as_ref() != Some(&key) {
                f.shape_cache.lines.clear();
                f.shape_cache.line_spans =
                    compute_line_spans(f.buf.text(), f.placeholder.as_ref(), empty);
                f.shape_cache.key = Some(key);
            }

            let total_lines = f.shape_cache.line_spans.len();
            // Scroll to keep the caret visible.
            let cur = f.buf.cursor();
            let (cline, _) = f.buf.line_col(cur);
            let visible_rows = f.rows;
            let mut first_line = f.first_line;
            if cline < first_line {
                first_line = cline;
            } else if cline >= first_line + visible_rows {
                first_line = cline + 1 - visible_rows;
            }
            first_line = first_line.min(total_lines.saturating_sub(1));

            let vis_end = (first_line + paint_rows.max(visible_rows)).min(total_lines);
            // Include one extra row below the viewport for exact bottom-edge clicks, plus the
            // caret line, the last line (drag below bounds.bottom()), and any IME marked lines.
            let hit_end = (vis_end + 1).min(total_lines);

            if f.shape_cache.lines.len() > MAX_CACHED_SHAPED_LINES {
                f.shape_cache
                    .lines
                    .retain(|&idx, _| idx >= first_line && idx < hit_end);
            }

            let ensure_line = |idx: usize, f: &mut TextField| -> Option<(usize, Rc<ShapedLine>)> {
                let &(start, end) = f.shape_cache.line_spans.get(idx)?;
                if let Some(cached) = f.shape_cache.lines.get(&idx) {
                    return Some((start, Rc::clone(cached)));
                }
                let src = if empty {
                    f.placeholder.as_ref()
                } else {
                    f.buf.text().get(start..end).unwrap_or("")
                };
                let shaped = Rc::new(shape_field_line(
                    src, start, bullets, empty, &marked, &font, font_size, color, window,
                ));
                #[cfg(all(test, not(windows)))]
                {
                    f.shape_cache.shape_count += 1;
                }
                f.shape_cache.lines.insert(idx, Rc::clone(&shaped));
                Some((start, shaped))
            };

            let mut visible = Vec::with_capacity(vis_end.saturating_sub(first_line));
            let mut layout_lines = HashMap::with_capacity(hit_end.saturating_sub(first_line) + 2);
            for idx in first_line..hit_end {
                if let Some((start, shaped)) = ensure_line(idx, f) {
                    if idx < vis_end {
                        visible.push((idx, start, Rc::clone(&shaped)));
                    }
                    layout_lines.insert(idx, (start, shaped));
                }
            }
            if cline < total_lines
                && !layout_lines.contains_key(&cline)
                && let Some(entry) = ensure_line(cline, f)
            {
                layout_lines.insert(cline, entry);
            }
            if total_lines > 0 {
                let last_idx = total_lines - 1;
                if !layout_lines.contains_key(&last_idx)
                    && let Some(entry) = ensure_line(last_idx, f)
                {
                    layout_lines.insert(last_idx, entry);
                }
            }
            if !empty && f.buf.has_selection() {
                let sel_start_line = f.buf.line_col(f.buf.selection().start).0;
                if sel_start_line < total_lines
                    && !layout_lines.contains_key(&sel_start_line)
                    && let Some(entry) = ensure_line(sel_start_line, f)
                {
                    layout_lines.insert(sel_start_line, entry);
                }
            }
            if !empty
                && !bullets
                && let Some(m) = &marked
            {
                let (m_start, _) = f.buf.line_col(m.start);
                let (m_end, _) = f.buf.line_col(m.end);
                let m_end = m_end
                    .min(m_start.saturating_add(64))
                    .min(total_lines.saturating_sub(1));
                for idx in m_start..=m_end {
                    if !layout_lines.contains_key(&idx)
                        && let Some(entry) = ensure_line(idx, f)
                    {
                        layout_lines.insert(idx, entry);
                    }
                }
            }

            let mut scroll_x = f.scroll_x;
            if !empty && let Some((ls, shaped)) = layout_lines.get(&cline) {
                let cx_px = shaped.x_for_index(display_index(&f.buf, bullets, *ls, cur));
                let w = bounds.size.width - px(2.0);
                if cx_px < scroll_x {
                    scroll_x = cx_px;
                } else if cx_px > scroll_x + w {
                    scroll_x = cx_px - w;
                }
            } else {
                scroll_x = px(0.0);
            }
            if f.buf.is_multiline() {
                scroll_x = px(0.0);
            }
            Prepaint {
                visible,
                layout_lines,
                total_lines,
                first_line,
                scroll_x,
                line_height,
                placeholder: empty,
            }
        })
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _i: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _rl: &mut (),
        pp: &mut Prepaint,
        window: &mut Window,
        cx: &mut App,
    ) {
        let (focus, enabled, bullets, sel, cur, palette) = {
            let f = self.field.read(cx);
            (
                f.focus.clone(),
                f.enabled,
                f.shows_bullets(),
                f.buf.selection(),
                f.buf.cursor(),
                f.palette,
            )
        };
        let focused = focus.is_focused(window);
        if focused && enabled {
            window.handle_input(
                &focus,
                ElementInputHandler::new(bounds, self.field.clone()),
                cx,
            );
        }
        let rows = (f32::from(bounds.size.height) / f32::from(pp.line_height))
            .round()
            .max(1.0) as usize;
        window.with_content_mask(Some(gpui::ContentMask { bounds }), |window| {
            for (n, start, shaped) in &pp.visible {
                if *n < pp.first_line || *n >= pp.first_line + rows {
                    continue;
                }
                let y = bounds.top() + pp.line_height * (*n - pp.first_line) as f32;
                let x0 = bounds.left() - pp.scroll_x;
                let (line_end, a, b, ci) = {
                    let f = self.field.read(cx);
                    let le = f.buf.line_end(*start);
                    (
                        le,
                        display_index(&f.buf, bullets, *start, sel.start.max(*start)),
                        display_index(&f.buf, bullets, *start, sel.end.min(le)),
                        display_index(&f.buf, bullets, *start, cur.max(*start)),
                    )
                };
                if !pp.placeholder
                    && sel.start != sel.end
                    && sel.start <= line_end
                    && sel.end >= *start
                {
                    let (xa, xb) = (
                        shaped.x_for_index(a.min(shaped.len())),
                        shaped.x_for_index(b.min(shaped.len())),
                    );
                    let extra = if sel.end > line_end { px(6.0) } else { px(0.0) };
                    window.paint_quad(fill(
                        Bounds::new(point(x0 + xa, y), size(xb - xa + extra, pp.line_height)),
                        hsla_a(palette.accent, 0.35),
                    ));
                }
                let _ = shaped.paint(point(x0, y), pp.line_height, window, cx);
                if focused && enabled && sel.start == sel.end && cur >= *start && cur <= line_end {
                    let cxp = if pp.placeholder {
                        px(0.0)
                    } else {
                        shaped.x_for_index(ci.min(shaped.len()))
                    };
                    window.paint_quad(fill(
                        Bounds::new(point(x0 + cxp, y), size(px(1.5), pp.line_height)),
                        hsla(palette.text),
                    ));
                }
            }
        });
        let layout_lines = std::mem::take(&mut pp.layout_lines);
        let (total_lines, first_line, scroll_x, lh) =
            (pp.total_lines, pp.first_line, pp.scroll_x, pp.line_height);
        self.field.update(cx, |f, _| {
            let empty = f.buf.is_empty();
            f.layout = Layout {
                bounds,
                lines: if empty { HashMap::new() } else { layout_lines },
                total_lines: if empty { 0 } else { total_lines },
                line_height: lh,
                first_line,
                scroll_x,
            };
            f.first_line = first_line;
            f.scroll_x = scroll_x;
        });
    }
}

impl Render for TextField {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.palette;
        let focused = self.focus.is_focused(window);
        let border = if self.invalid {
            p.danger
        } else if focused {
            p.focus_ring
        } else {
            p.border
        };
        let root = div()
            .id(ElementId::Name(self.id.clone()))
            .debug_selector({
                let id = self.id.clone();
                move || format!("field-{id}")
            })
            .key_context("TextField")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key_down))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .cursor(CursorStyle::IBeam)
            .w_full()
            .min_w(px(MIN_FIELD_WIDTH))
            .text_size(srem(T_BODY))
            .pl(self.pad.0)
            .pr(self.pad.1)
            .py(px(3.0))
            .bg(hsla(if self.enabled { p.input_bg } else { p.panel }))
            .text_color(hsla(if self.enabled { p.text } else { p.text_dim }))
            .border_1()
            .border_color(hsla(border))
            .rounded(px(R_CONTROL))
            .when_focused(focused, hsla(p.focus_ring))
            .child(FieldElement { field: cx.entity() });
        match &self.family {
            Some(f) => root.font_family(f.clone()),
            None => root,
        }
    }
}

/// Small extension so the focus ring is a 1px outer glow rather than a colour swap only.
trait FocusedExt: Styled + Sized {
    fn when_focused(self, focused: bool, color: gpui::Hsla) -> Self;
}

impl<T: Styled + Sized> FocusedExt for T {
    fn when_focused(mut self, focused: bool, color: gpui::Hsla) -> Self {
        if focused {
            self.style().box_shadow = Some(vec![crate::ui::widgets::ring_shadow(color, 1.0)]);
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use EditCmd::*;

    #[test]
    fn plain_printable_keys_fall_through_to_the_input_handler() {
        for k in ["a", "z", "1", " ", "-", "\u{e4}"] {
            assert_eq!(command_for(k, false, false, false, false), None, "{k}");
            assert_eq!(command_for(k, false, false, true, false), None, "shift+{k}");
        }
    }

    #[test]
    fn navigation_and_selection_keys() {
        assert_eq!(
            command_for("left", false, false, false, false),
            Some(Left { extend: false })
        );
        assert_eq!(
            command_for("left", false, false, true, false),
            Some(Left { extend: true })
        );
        assert_eq!(
            command_for("left", true, false, true, false),
            Some(WordLeft { extend: true })
        );
        assert_eq!(
            command_for("home", true, false, false, false),
            Some(DocStart { extend: false })
        );
        assert_eq!(
            command_for("end", false, false, true, false),
            Some(End { extend: true })
        );
        assert_eq!(command_for("a", true, false, false, false), Some(SelectAll));
        assert_eq!(
            command_for("backspace", true, false, false, false),
            Some(DeleteWordBack)
        );
        assert_eq!(
            command_for("u", true, false, false, false),
            Some(DeleteToLineStart)
        );
    }

    #[test]
    fn up_down_only_in_multiline_fields() {
        assert_eq!(command_for("up", false, false, false, false), None);
        assert_eq!(
            command_for("up", false, false, false, true),
            Some(Up { extend: false })
        );
    }

    #[test]
    fn enter_submits_single_line_and_adds_newlines_in_multiline() {
        assert_eq!(
            command_for("enter", false, false, false, false),
            Some(Enter)
        );
        assert_eq!(
            command_for("enter", false, false, false, true),
            Some(Newline)
        );
        assert_eq!(command_for("enter", true, false, false, true), Some(Enter));
    }

    #[test]
    fn clipboard_shortcuts() {
        assert_eq!(command_for("c", true, false, false, false), Some(Copy));
        assert_eq!(command_for("c", true, false, true, false), Some(Copy));
        assert_eq!(command_for("v", true, false, true, false), Some(Paste));
        assert_eq!(
            command_for("insert", false, false, true, false),
            Some(Paste)
        );
        assert_eq!(command_for("x", true, false, false, false), Some(Cut));
    }

    #[test]
    fn tab_moves_focus_and_unknown_shortcuts_bubble() {
        assert_eq!(
            command_for("tab", false, false, false, false),
            Some(FocusNext)
        );
        assert_eq!(
            command_for("tab", false, false, true, false),
            Some(FocusPrev)
        );
        assert_eq!(
            command_for("n", true, false, true, false),
            None,
            "Ctrl+Shift+N stays an app shortcut"
        );
        assert_eq!(command_for(",", true, false, false, false), None);
        assert_eq!(command_for("b", true, false, true, false), None);
    }

    #[test]
    fn click_counts() {
        assert_eq!(click_kind(1), ClickKind::Place);
        assert_eq!(click_kind(2), ClickKind::Word);
        assert_eq!(click_kind(3), ClickKind::Line);
    }

    #[test]
    fn display_index_maps_masked_offsets() {
        let b = TextBuffer::with_text(false, "a\u{65e5}b");
        assert_eq!(display_index(&b, true, 0, 4), 2 * BULLET.len());
        assert_eq!(display_index(&b, false, 0, 4), 4);
    }

    #[test]
    fn macos_cmd_editing_shortcuts() {
        assert_eq!(
            command_for_os("c", false, false, false, true, true, false),
            Some(Copy)
        );
        assert_eq!(
            command_for_os("v", false, false, false, true, true, false),
            Some(Paste)
        );
        assert_eq!(
            command_for_os("x", false, false, false, true, true, false),
            Some(Cut)
        );
        assert_eq!(
            command_for_os("a", false, false, false, true, true, false),
            Some(SelectAll)
        );
        assert_eq!(
            command_for_os("left", false, false, true, true, true, false),
            Some(Home { extend: true })
        );
        assert_eq!(
            command_for_os("right", false, false, false, true, true, false),
            Some(End { extend: false })
        );
        assert_eq!(
            command_for_os("backspace", false, false, false, true, true, false),
            Some(DeleteToLineStart)
        );
        // Unbound Cmd+key does not insert or match; non-macOS ignores platform modifier.
        assert_eq!(
            command_for_os("q", false, false, false, true, true, false),
            None
        );
        assert_eq!(
            command_for_os("c", false, false, false, true, false, false),
            None
        );
    }

    #[test]
    fn shape_cache_key_tracks_every_visual_input_and_normalizes_zero() {
        assert_eq!(f32_bits(-0.0), f32_bits(0.0));
        assert_eq!(f32_bits(f32::NAN), f32_bits(-f32::NAN));
        assert_eq!(compute_line_spans("", "hint", true), vec![(0, 4)]);
        assert_eq!(compute_line_spans("abc", "hint", false), vec![(0, 3)]);
        assert_eq!(
            compute_line_spans("a\nb\n", "", false),
            vec![(0, 1), (2, 3), (4, 4)]
        );

        let base = ShapeCacheKey {
            content_gen: 1,
            font: gpui::font("monospace"),
            font_size_bits: f32_bits(13.0),
            text_color_bits: hsla_bits(gpui::white()),
            muted_color_bits: hsla_bits(gpui::black()),
            show_placeholder: false,
            bullets: false,
            marked_range: None,
            scale_factor_bits: f32_bits(1.0),
        };
        let mut diff_gen = base.clone();
        diff_gen.content_gen = 2;
        assert_ne!(base, diff_gen);

        let mut diff_font = base.clone();
        diff_font.font = gpui::font("sans-serif");
        assert_ne!(base, diff_font);

        let mut diff_size = base.clone();
        diff_size.font_size_bits = f32_bits(14.0);
        assert_ne!(base, diff_size);

        let mut diff_text_color = base.clone();
        diff_text_color.text_color_bits = hsla_bits(gpui::red());
        assert_ne!(base, diff_text_color);

        let mut diff_muted = base.clone();
        diff_muted.muted_color_bits = hsla_bits(gpui::blue());
        assert_ne!(base, diff_muted);

        let mut diff_placeholder = base.clone();
        diff_placeholder.show_placeholder = true;
        assert_ne!(base, diff_placeholder);

        let mut diff_bullets = base.clone();
        diff_bullets.bullets = true;
        assert_ne!(base, diff_bullets);

        let mut diff_marked = base.clone();
        diff_marked.marked_range = Some((0, 2));
        assert_ne!(base, diff_marked);

        let mut diff_scale = base.clone();
        diff_scale.scale_factor_bits = f32_bits(2.0);
        assert_ne!(base, diff_scale);
    }
}

#[cfg(all(test, not(windows)))]
mod shape_cache_tests {
    use super::*;
    use gpui::AppContext as _;
    use gpui::TestAppContext;

    struct Host {
        field: Entity<TextField>,
    }

    impl Render for Host {
        fn render(&mut self, _w: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div().w(px(320.0)).child(self.field.clone())
        }
    }

    #[gpui::test]
    fn text_field_cache_hits_and_invalidates_on_content_style_bullets_and_marked_range(
        cx: &mut TestAppContext,
    ) {
        let field = cx.update(|app| {
            app.new(|cx| {
                TextField::new("cache-test", cx)
                    .placeholder("type here")
                    .with_text("hello world")
            })
        });
        let f2 = field.clone();
        let (_, vcx) = cx.add_window_view(move |_, _| Host { field: f2 });
        vcx.refresh().expect("initial draw");

        let c0 = vcx.update(|_, app| field.read(app).shape_cache.shape_count);
        assert_eq!(c0, 1, "initial single-line paint shapes once");

        // Moving cursor / selecting / redrawing without content or style changes hits the cache.
        vcx.update(|_, app| {
            field.update(app, |f, cx| {
                f.buf.left(false);
                f.select_all(cx);
            });
        });
        vcx.refresh().expect("redraw after selection");
        assert_eq!(
            vcx.update(|_, app| field.read(app).shape_cache.shape_count),
            c0,
            "selection/cursor redraw must hit shaped-line cache"
        );

        // Content edit invalidates.
        vcx.update(|_, app| field.update(app, |f, cx| f.insert_text("!", cx)));
        vcx.refresh().expect("redraw after insert");
        let c1 = vcx.update(|_, app| field.read(app).shape_cache.shape_count);
        assert!(c1 > c0, "insert_text must invalidate cache");

        // set_text invalidates.
        vcx.update(|_, app| field.update(app, |f, cx| f.set_text("secret", cx)));
        vcx.refresh().expect("redraw after set_text");
        let c2 = vcx.update(|_, app| field.read(app).shape_cache.shape_count);
        assert!(c2 > c1, "set_text must invalidate cache");

        // Palette text colour change invalidates.
        vcx.update(|_, app| {
            field.update(app, |f, cx| {
                let mut p = f.palette;
                p.text = nekoterm_store::Color::new(10, 200, 30);
                f.set_palette(p);
                cx.notify();
            });
        });
        vcx.refresh().expect("redraw after palette change");
        let c3 = vcx.update(|_, app| field.read(app).shape_cache.shape_count);
        assert!(c3 > c2, "palette change must invalidate cache");

        // Font family change invalidates.
        vcx.update(|_, app| {
            field.update(app, |f, cx| f.set_family(Some("monospace".into()), cx));
        });
        vcx.refresh().expect("redraw after family change");
        let c4 = vcx.update(|_, app| field.read(app).shape_cache.shape_count);
        assert!(c4 > c3, "font family change must invalidate cache");

        // Masked / reveal (bullets toggle) invalidates.
        vcx.update(|_, app| field.update(app, |f, cx| f.set_masked(true, cx)));
        vcx.refresh().expect("redraw masked");
        let c5 = vcx.update(|_, app| field.read(app).shape_cache.shape_count);
        assert!(c5 > c4, "enabling bullets must invalidate cache");

        vcx.update(|_, app| field.update(app, |f, cx| f.set_reveal(true, cx)));
        vcx.refresh().expect("redraw reveal");
        let c6 = vcx.update(|_, app| field.read(app).shape_cache.shape_count);
        assert!(c6 > c5, "revealing masked field must invalidate cache");

        vcx.update(|_, app| field.update(app, |f, cx| f.set_masked(false, cx)));
        vcx.refresh().expect("redraw unmasked");
        let c7 = vcx.update(|_, app| field.read(app).shape_cache.shape_count);
        assert!(c7 > c6, "disabling masked must invalidate cache");

        // IME marked range and unmark invalidate.
        vcx.update(|window, app| {
            field.update(app, |f, cx| {
                f.replace_and_mark_text_in_range(None, "abc", None, window, cx);
            });
        });
        vcx.refresh().expect("redraw marked");
        let c8 = vcx.update(|_, app| field.read(app).shape_cache.shape_count);
        assert!(c8 > c7, "IME mark must invalidate cache");

        vcx.update(|window, app| {
            field.update(app, |f, cx| {
                f.unmark_text(window, cx);
            });
        });
        vcx.refresh().expect("redraw unmarked");
        let (c9, total_after_unmark, bounds_after_unmark) = vcx.update(|window, app| {
            field.update(app, |f, cx| {
                let b = f.layout.bounds;
                (
                    f.shape_cache.shape_count,
                    f.layout.total_lines,
                    f.bounds_for_range(0..1, b, window, cx),
                )
            })
        });
        assert!(c9 > c8, "unmark_text must trigger notify + reshape");
        assert!(total_after_unmark > 0);
        assert!(bounds_after_unmark.is_some());

        // Clearing switches to placeholder; changing placeholder invalidates.
        vcx.update(|_, app| field.update(app, |f, cx| f.clear(cx)));
        vcx.refresh().expect("redraw placeholder");
        let c10 = vcx.update(|_, app| field.read(app).shape_cache.shape_count);
        assert!(c10 > c9, "clear to placeholder must invalidate cache");

        vcx.update(|_, app| field.update(app, |f, cx| f.set_placeholder("new hint", cx)));
        vcx.refresh().expect("redraw new placeholder");
        let c11 = vcx.update(|_, app| field.read(app).shape_cache.shape_count);
        assert!(c11 > c10, "set_placeholder must invalidate cache");
    }

    #[gpui::test]
    fn multiline_viewport_culling_shapes_only_visible_and_preserves_hit_testing(
        cx: &mut TestAppContext,
    ) {
        let lines: Vec<String> = (0..200).map(|i| format!("line-{i:03}")).collect();
        let big_text = lines.join("\n");
        let field = cx.update(|app| {
            app.new(|cx| {
                let mut f = TextField::new("multi-cache", cx)
                    .multiline(4)
                    .with_text(&big_text);
                f.buf.doc_start(false);
                f
            })
        });
        let f2 = field.clone();
        let (_, vcx) = cx.add_window_view(move |_, _| Host { field: f2 });
        vcx.refresh().expect("initial multiline draw");

        let (initial_shapes, bounds, line_height, total_lines) = vcx.update(|_, app| {
            let f = field.read(app);
            (
                f.shape_cache.shape_count,
                f.layout.bounds,
                f.layout.line_height,
                f.layout.total_lines,
            )
        });
        assert_eq!(total_lines, 200);
        assert!(
            initial_shapes <= 8,
            "expected viewport culling to shape ~6 lines, shaped {initial_shapes}"
        );

        // Second draw with no scroll/edit shapes zero additional lines.
        vcx.refresh().expect("second multiline draw");
        assert_eq!(
            vcx.update(|_, app| field.read(app).shape_cache.shape_count),
            initial_shapes
        );

        // Hit-testing works for top visible line, middle visible line, and below bounds.bottom().
        vcx.update(|window, app| {
            field.update(app, |f, cx| {
                let off_top = f.offset_at(point(bounds.left() + px(1.0), bounds.top() + px(1.0)));
                assert_eq!(f.buf.line_col(off_top).0, 0);

                let off_mid = f.offset_at(point(
                    bounds.left() + px(1.0),
                    bounds.top() + line_height * 2.0 + px(1.0),
                ));
                assert_eq!(f.buf.line_col(off_mid).0, 2);

                let off_below =
                    f.offset_at(point(bounds.left() + px(1.0), bounds.bottom() + px(50.0)));
                assert_eq!(f.buf.line_col(off_below).0, 199);

                // IME bounds_for_range works for cursor on line 0.
                assert!(f.bounds_for_range(0..4, bounds, window, cx).is_some());
            });
        });

        // Move caret down to line 100 and redraw: only the newly visible window is shaped.
        vcx.update(|_, app| {
            field.update(app, |f, cx| {
                let target_off = 100 * 9; // each "line-NNN\n" is 9 bytes
                f.buf.set_cursor(target_off, false);
                cx.notify();
            });
        });
        vcx.refresh().expect("scrolled multiline draw");
        let (after_scroll_shapes, first_line, scrolled_off) = vcx.update(|_, app| {
            let f = field.read(app);
            let off = f.offset_at(point(bounds.left() + px(1.0), bounds.top() + px(1.0)));
            (f.shape_cache.shape_count, f.first_line, off)
        });
        assert_eq!(first_line, 97);
        assert!(
            after_scroll_shapes <= initial_shapes + 6,
            "scrolling should shape only newly visible lines ({initial_shapes} -> {after_scroll_shapes})"
        );
        assert_eq!(
            vcx.update(|_, app| field.read(app).buf.line_col(scrolled_off).0),
            97
        );

        // Selection starting above the scrolled viewport (line 0..line 100) still has valid
        // `bounds_for_range` because the off-screen selection start line is shaped.
        vcx.update(|_, app| {
            field.update(app, |f, cx| {
                f.buf.select_range(0..(100 * 9));
                cx.notify();
            });
        });
        vcx.refresh()
            .expect("redraw with off-screen selection start");
        let sel_bounds = vcx.update(|window, app| {
            field.update(app, |f, cx| {
                let r = f.buf.range_to_utf16(&f.buf.selection());
                let b = f.layout.bounds;
                f.bounds_for_range(r, b, window, cx)
            })
        });
        assert!(
            sel_bounds.is_some(),
            "bounds_for_range must succeed when selection starts above the viewport"
        );
    }
}
