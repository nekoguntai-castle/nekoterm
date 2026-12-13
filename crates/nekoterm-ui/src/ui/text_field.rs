//! The one text input of the app: single line or multi-line, selection, clipboard,
//! IME through gpui's input handler, masked mode for secrets. Quick connect, the SSH
//! prompts, every dialog field and the search box use this entity.
//!
//! Editing logic lives in [`TextBuffer`]; this file maps keys to it, paints, and
//! implements `EntityInputHandler`.

use crate::ui::palette::{Palette, hsla, hsla_a};
use crate::ui::scale::{R_CONTROL, T_BODY};
use crate::ui::text_buffer::{Charset, TextBuffer};
use gpui::{
    App, Bounds, ClipboardItem, Context, CursorStyle, Element, ElementId, ElementInputHandler,
    Entity, EntityInputHandler, EventEmitter, FocusHandle, Focusable, GlobalElementId,
    InspectorElementId, InteractiveElement, IntoElement, KeyDownEvent, LayoutId, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point, Render, ShapedLine,
    SharedString, Style, Styled, TextRun, UTF16Selection, UnderlineStyle, Window, div, fill, point,
    px, relative, size,
};
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;

const BULLET: &str = "\u{2022}";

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
    /// (byte start of the line in the real text, shaped display line)
    lines: Vec<(usize, ShapedLine)>,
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
    scroll_x: Pixels,
    first_line: usize,
    id: SharedString,
    /// A font family for the text (a field that holds code or a command); `None`: the window's.
    family: Option<SharedString>,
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
            scroll_x: px(0.0),
            first_line: 0,
            id: id.into(),
            family: None,
            pad: (px(6.0), px(6.0)),
        }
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
        self
    }

    pub fn with_text(mut self, t: &str) -> Self {
        self.buf.set_text(t);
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

    pub fn set_text(&mut self, t: &str, cx: &mut Context<Self>) {
        self.buf.set_text(t);
        self.layout.lines.clear();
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
        self.layout.lines.clear();
        cx.notify();
        t
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        self.buf.clear();
        self.layout.lines.clear();
        cx.notify();
    }

    pub fn set_placeholder(&mut self, p: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.placeholder = p.into();
        cx.notify();
    }

    pub fn set_masked(&mut self, masked: bool, cx: &mut Context<Self>) {
        self.masked = masked;
        self.buf.set_secret(masked);
        self.layout.lines.clear();
        cx.notify();
    }

    /// Show a masked field's text (the user pressed "show").
    pub fn set_reveal(&mut self, reveal: bool, cx: &mut Context<Self>) {
        self.reveal = reveal;
        self.layout.lines.clear();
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
        self.layout.lines.clear();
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
        let Some((start, shaped)) = self.layout.lines.get(line) else {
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
        if l.lines.is_empty() {
            return 0;
        }
        let rel_y = pos.y - l.bounds.top();
        let row = if rel_y < px(0.0) {
            0
        } else {
            (f32::from(rel_y) / f32::from(l.line_height.max(px(1.0)))) as usize
        };
        let line = (l.first_line + row).min(l.lines.len().saturating_sub(1));
        let line = if pos.y > l.bounds.bottom() {
            l.lines.len() - 1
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

    fn unmark_text(&mut self, _w: &mut Window, _cx: &mut Context<Self>) {
        self.buf.unmark();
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
        let (start, shaped) = self.layout.lines.get(line)?;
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
    lines: Vec<(usize, ShapedLine)>,
    first_line: usize,
    scroll_x: Pixels,
    line_height: Pixels,
    placeholder: bool,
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
        let f = self.field.read(cx);
        let style = window.text_style();
        let font_size = style.font_size.to_pixels(window.rem_size());
        let line_height = window.line_height();
        let bullets = f.shows_bullets();
        let empty = f.buf.is_empty();
        let text = f.buf.text();
        let color = if empty {
            hsla_a(f.palette.text_dim, 1.0)
        } else {
            hsla(f.palette.text)
        };
        let marked = f.buf.marked();
        let mut lines = Vec::new();
        let mut start = 0usize;
        let source: Vec<&str> = if empty {
            vec![f.placeholder.as_ref()]
        } else {
            text.split('\n').collect()
        };
        for src in source {
            let display: SharedString = if bullets && !empty {
                BULLET.repeat(src.graphemes(true).count()).into()
            } else {
                src.to_string().into()
            };
            let mut runs = Vec::new();
            let run = TextRun {
                len: display.len(),
                font: style.font(),
                color,
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            match (&marked, bullets, empty) {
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
            let shaped = if display.is_empty() {
                window
                    .text_system()
                    .shape_line("".into(), font_size, &[], None)
            } else {
                window
                    .text_system()
                    .shape_line(display, font_size, &runs, None)
            };
            lines.push((start, shaped));
            start += src.len() + 1;
        }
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
        let mut scroll_x = f.scroll_x;
        if !empty && let Some((ls, shaped)) = lines.get(cline) {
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
            lines,
            first_line,
            scroll_x,
            line_height,
            placeholder: empty,
        }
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
            let mut ls_cache: Vec<(usize, usize)> = Vec::new();
            for (n, (start, shaped)) in pp.lines.iter().enumerate() {
                ls_cache.push((n, *start));
                if n < pp.first_line || n >= pp.first_line + rows {
                    continue;
                }
                let y = bounds.top() + pp.line_height * (n - pp.first_line) as f32;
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
                if focused
                    && enabled
                    && sel.start == sel.end
                    && cur >= *start
                    && cur <= line_end
                    && (n + 1 == pp.lines.len() || cur < pp.lines[n + 1].0)
                {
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
        let lines = std::mem::take(&mut pp.lines);
        let (first_line, scroll_x, lh) = (pp.first_line, pp.scroll_x, pp.line_height);
        self.field.update(cx, |f, _| {
            f.layout = Layout {
                bounds,
                lines: if f.buf.is_empty() { Vec::new() } else { lines },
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
            .text_size(px(T_BODY))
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
}
