//! The editing model behind every text field: a string, a cursor and a selection
//! anchor, all as byte offsets on grapheme boundaries. No drawing, no gpui types, so
//! every operation is unit tested (cursor movement, selection, word operations, UTF-8
//! and wide characters, IME ranges).
//!
//! The text is zeroised on drop and on `clear`, because masked fields hold secrets.

use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;
use zeroize::Zeroize;

/// What a field accepts. Applied to everything inserted (typing, paste, IME commit).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Charset {
    /// Any text (control characters are always dropped; newlines only in multi-line buffers).
    #[default]
    Any,
    /// ASCII digits only.
    Digits,
    /// Digits and one leading minus sign / decimal point as typed (validated by the field).
    Number,
}

impl Charset {
    fn accepts(self, c: char) -> bool {
        match self {
            Charset::Any => true,
            Charset::Digits => c.is_ascii_digit(),
            Charset::Number => c.is_ascii_digit() || matches!(c, '-' | '.'),
        }
    }
}

#[derive(Clone, Debug)]
pub struct TextBuffer {
    text: String,
    /// The end of the selection that does not move when extending.
    anchor: usize,
    /// The caret.
    cursor: usize,
    multiline: bool,
    charset: Charset,
    max_chars: Option<usize>,
    /// Remembered column (in graphemes) for vertical movement.
    goal_col: Option<usize>,
    /// IME composition range (byte offsets into `text`).
    marked: Option<Range<usize>>,
    /// Holds a secret: the whole text is one "word" (word movement and double click reveal no
    /// boundaries), the length is capped, and the storage is reserved up front so typing never
    /// reallocates and leaves an unzeroised copy of the secret behind.
    secret: bool,
}

/// Longest secret a masked field takes, in characters.
pub const SECRET_MAX_CHARS: usize = 512;

impl Drop for TextBuffer {
    fn drop(&mut self) {
        self.text.zeroize();
    }
}

impl Default for TextBuffer {
    fn default() -> Self {
        TextBuffer::new(false)
    }
}

/// Is this a word character for word movement (letters, digits, underscore and CJK ideographs).
fn is_word(s: &str) -> bool {
    s.chars().any(|c| c.is_alphanumeric() || c == '_')
}

impl TextBuffer {
    pub fn new(multiline: bool) -> TextBuffer {
        TextBuffer {
            text: String::new(),
            anchor: 0,
            cursor: 0,
            multiline,
            charset: Charset::Any,
            max_chars: None,
            goal_col: None,
            marked: None,
            secret: false,
        }
    }

    pub fn with_text(multiline: bool, text: &str) -> TextBuffer {
        let mut b = TextBuffer::new(multiline);
        b.set_text(text);
        b
    }

    pub fn set_charset(&mut self, c: Charset) {
        self.charset = c;
    }

    pub fn set_max_chars(&mut self, n: Option<usize>) {
        self.max_chars = if self.secret {
            Some(n.map_or(SECRET_MAX_CHARS, |m| m.min(SECRET_MAX_CHARS)))
        } else {
            n
        };
    }

    /// Mark this buffer as holding a secret (masked field). See the `secret` field.
    pub fn set_secret(&mut self, on: bool) {
        self.secret = on;
        if on {
            self.max_chars = Some(
                self.max_chars
                    .map_or(SECRET_MAX_CHARS, |m| m.min(SECRET_MAX_CHARS)),
            );
            let want = SECRET_MAX_CHARS * 4;
            if self.text.capacity() < want {
                let mut fresh = String::with_capacity(want);
                fresh.push_str(&self.text);
                self.text.zeroize();
                self.text = fresh;
            }
            self.truncate_chars(SECRET_MAX_CHARS);
            self.cursor = self.cursor.min(self.text.len());
            self.anchor = self.anchor.min(self.text.len());
        }
    }

    pub fn is_secret(&self) -> bool {
        self.secret
    }

    #[cfg(test)]
    fn capacity(&self) -> usize {
        self.text.capacity()
    }

    pub fn is_multiline(&self) -> bool {
        self.multiline
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn len(&self) -> usize {
        self.text.len()
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn anchor(&self) -> usize {
        self.anchor
    }

    pub fn selection(&self) -> Range<usize> {
        self.anchor.min(self.cursor)..self.anchor.max(self.cursor)
    }

    pub fn has_selection(&self) -> bool {
        self.anchor != self.cursor
    }

    pub fn selected_text(&self) -> &str {
        &self.text[self.selection()]
    }

    pub fn marked(&self) -> Option<Range<usize>> {
        self.marked.clone()
    }

    /// Replace the whole content (cursor at the end, no selection).
    pub fn set_text(&mut self, text: &str) {
        self.text.zeroize();
        self.text.clear();
        let mut clean = self.clean(text);
        if let Some(m) = self.max_chars
            && let Some((i, _)) = clean.char_indices().nth(m)
        {
            // Cut before copying in, so a secret's reserved buffer never has to grow.
            clean.truncate(i);
        }
        self.text.push_str(&clean);
        clean.zeroize();
        self.cursor = self.text.len();
        self.anchor = self.cursor;
        self.goal_col = None;
        self.marked = None;
    }

    pub fn clear(&mut self) {
        self.set_text("");
    }

    fn truncate_chars(&mut self, max: usize) {
        if let Some((i, _)) = self.text.char_indices().nth(max) {
            self.text.truncate(i);
        }
    }

    /// Drop what the buffer cannot hold: control characters, newlines in a single line,
    /// characters the charset refuses.
    fn clean(&self, s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        let mut chars = s.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\r' {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                if self.multiline {
                    out.push('\n');
                }
                continue;
            }
            if c == '\n' {
                if self.multiline {
                    out.push('\n');
                }
                continue;
            }
            if c == '\t' {
                if self.multiline {
                    out.push_str("    ");
                }
                continue;
            }
            if c.is_control() || !self.charset.accepts(c) {
                continue;
            }
            out.push(c);
        }
        out
    }

    // ------------------------------------------------------------- boundaries

    fn prev_boundary(&self, off: usize) -> usize {
        self.text[..off]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(i, _)| i)
    }

    fn next_boundary(&self, off: usize) -> usize {
        self.text[off..]
            .graphemes(true)
            .next()
            .map_or(self.text.len(), |g| off + g.len())
    }

    /// Start of the previous word (skipping whitespace and punctuation first).
    pub fn word_start_before(&self, off: usize) -> usize {
        if self.secret {
            return 0;
        }
        let mut pos = off;
        let mut seen_word = false;
        for (i, seg) in self.text[..off].split_word_bound_indices().rev() {
            if is_word(seg) {
                seen_word = true;
                pos = i;
            } else if seen_word {
                break;
            } else {
                pos = i;
            }
        }
        if seen_word { pos } else { 0 }
    }

    /// End of the next word (skipping non-word text first).
    pub fn word_end_after(&self, off: usize) -> usize {
        if self.secret {
            return self.text.len();
        }
        let mut pos = off;
        let mut seen_word = false;
        for (i, seg) in self.text[off..].split_word_bound_indices() {
            if is_word(seg) {
                seen_word = true;
                pos = off + i + seg.len();
            } else if seen_word {
                break;
            } else {
                pos = off + i + seg.len();
            }
        }
        pos
    }

    /// The word (or run of spaces / punctuation) around `off`, for double click.
    pub fn word_range_at(&self, off: usize) -> Range<usize> {
        if self.secret {
            return 0..self.text.len();
        }
        let off = off.min(self.text.len());
        for (i, seg) in self.text.split_word_bound_indices() {
            if off >= i && off < i + seg.len() {
                return i..i + seg.len();
            }
        }
        self.text.len()..self.text.len()
    }

    pub fn line_start(&self, off: usize) -> usize {
        if !self.multiline {
            return 0;
        }
        let off = self.snap(off.min(self.text.len()));
        self.text[..off].rfind('\n').map_or(0, |i| i + 1)
    }

    pub fn line_end(&self, off: usize) -> usize {
        if !self.multiline {
            return self.text.len();
        }
        let off = self.snap(off.min(self.text.len()));
        self.text[off..]
            .find('\n')
            .map_or(self.text.len(), |i| off + i)
    }

    /// Line index (0 based) and column (in graphemes) of a byte offset.
    pub fn line_col(&self, off: usize) -> (usize, usize) {
        let off = self.snap(off.min(self.text.len()));
        let ls = self.line_start(off);
        let line = self.text[..ls].matches('\n').count();
        (line, self.text[ls..off].graphemes(true).count())
    }

    pub fn line_count(&self) -> usize {
        if self.multiline {
            self.text.matches('\n').count() + 1
        } else {
            1
        }
    }

    fn offset_for_line_col(&self, line: usize, col: usize) -> usize {
        let mut start = 0;
        for _ in 0..line {
            match self.text[start..].find('\n') {
                Some(i) => start += i + 1,
                None => return self.text.len(),
            }
        }
        let end = self.line_end(start);
        let mut off = start;
        for (n, (i, g)) in self.text[start..end].grapheme_indices(true).enumerate() {
            if n == col {
                return start + i;
            }
            off = start + i + g.len();
        }
        off.min(end)
    }

    // ---------------------------------------------------------------- movement

    fn place(&mut self, off: usize, extend: bool) {
        self.cursor = off.min(self.text.len());
        if !extend {
            self.anchor = self.cursor;
        }
    }

    pub fn set_cursor(&mut self, off: usize, extend: bool) {
        let off = self.snap(off);
        self.goal_col = None;
        self.place(off, extend);
    }

    /// Round a byte offset down to a grapheme boundary.
    fn snap(&self, off: usize) -> usize {
        let off = off.min(self.text.len());
        if off == self.text.len() {
            return off;
        }
        let mut last = 0;
        for (i, _) in self.text.grapheme_indices(true) {
            if i > off {
                break;
            }
            last = i;
        }
        last
    }

    pub fn left(&mut self, extend: bool) {
        self.goal_col = None;
        if self.has_selection() && !extend {
            let s = self.selection().start;
            return self.place(s, false);
        }
        let p = self.prev_boundary(self.cursor);
        self.place(p, extend);
    }

    pub fn right(&mut self, extend: bool) {
        self.goal_col = None;
        if self.has_selection() && !extend {
            let e = self.selection().end;
            return self.place(e, false);
        }
        let n = self.next_boundary(self.cursor);
        self.place(n, extend);
    }

    pub fn word_left(&mut self, extend: bool) {
        self.goal_col = None;
        let p = self.word_start_before(self.cursor);
        self.place(p, extend);
    }

    pub fn word_right(&mut self, extend: bool) {
        self.goal_col = None;
        let p = self.word_end_after(self.cursor);
        self.place(p, extend);
    }

    pub fn home(&mut self, extend: bool) {
        self.goal_col = None;
        let p = self.line_start(self.cursor);
        self.place(p, extend);
    }

    pub fn end(&mut self, extend: bool) {
        self.goal_col = None;
        let p = self.line_end(self.cursor);
        self.place(p, extend);
    }

    pub fn doc_start(&mut self, extend: bool) {
        self.goal_col = None;
        self.place(0, extend);
    }

    pub fn doc_end(&mut self, extend: bool) {
        self.goal_col = None;
        self.place(self.text.len(), extend);
    }

    /// Move one line up; on the first line goes to the start (multi-line only).
    pub fn up(&mut self, extend: bool) {
        let (line, col) = self.line_col(self.cursor);
        let col = *self.goal_col.get_or_insert(col);
        if line == 0 {
            self.place(0, extend);
            return;
        }
        let off = self.offset_for_line_col(line - 1, col);
        self.place(off, extend);
    }

    pub fn down(&mut self, extend: bool) {
        let (line, col) = self.line_col(self.cursor);
        let col = *self.goal_col.get_or_insert(col);
        if line + 1 >= self.line_count() {
            self.place(self.text.len(), extend);
            return;
        }
        let off = self.offset_for_line_col(line + 1, col);
        self.place(off, extend);
    }

    pub fn select_all(&mut self) {
        self.goal_col = None;
        self.anchor = 0;
        self.cursor = self.text.len();
    }

    pub fn select_range(&mut self, r: Range<usize>) {
        let s = self.snap(r.start);
        let e = self.snap(r.end);
        self.anchor = s;
        self.cursor = e;
        self.goal_col = None;
    }

    // ----------------------------------------------------------------- editing

    /// Replace the byte range with `s` (cleaned), cursor after it. The primitive all edits use.
    pub fn replace_range(&mut self, range: Range<usize>, s: &str) {
        let start = self.snap(range.start.min(self.text.len()));
        let end = if range.end >= self.text.len() {
            self.text.len()
        } else {
            self.snap(range.end).max(start)
        };
        let mut clean = self.clean(s);
        if let Some(max) = self.max_chars {
            let have = self.text.chars().count() - self.text[start..end].chars().count();
            let room = max.saturating_sub(have);
            if let Some((i, _)) = clean.char_indices().nth(room) {
                clean.truncate(i);
            }
        }
        let new_len = self.text.len() - (end - start) + clean.len();
        if self.secret && new_len > self.text.capacity() {
            // Never let a secret's buffer grow in place (the old allocation would be freed with
            // the secret still in it): copy into a bigger one and zero the old.
            let mut fresh = String::with_capacity(new_len.max(self.text.capacity() * 2));
            fresh.push_str(&self.text[..start]);
            fresh.push_str(&clean);
            fresh.push_str(&self.text[end..]);
            self.text.zeroize();
            self.text = fresh;
        } else {
            self.text.replace_range(start..end, &clean);
        }
        self.cursor = start + clean.len();
        clean.zeroize();
        self.anchor = self.cursor;
        self.goal_col = None;
        self.marked = None;
    }

    /// Insert at the cursor, replacing the selection. Returns whether the text changed.
    pub fn insert(&mut self, s: &str) -> bool {
        let before = self.text.len();
        let sel = self.selection();
        let old_sel_len = sel.len();
        self.replace_range(sel, s);
        self.text.len() != before || old_sel_len != 0 || !s.is_empty()
    }

    pub fn backspace(&mut self) -> bool {
        if self.has_selection() {
            let r = self.selection();
            self.replace_range(r, "");
            return true;
        }
        if self.cursor == 0 {
            return false;
        }
        let p = self.prev_boundary(self.cursor);
        self.replace_range(p..self.cursor, "");
        true
    }

    pub fn delete(&mut self) -> bool {
        if self.has_selection() {
            let r = self.selection();
            self.replace_range(r, "");
            return true;
        }
        if self.cursor >= self.text.len() {
            return false;
        }
        let n = self.next_boundary(self.cursor);
        self.replace_range(self.cursor..n, "");
        true
    }

    pub fn delete_word_back(&mut self) -> bool {
        if self.has_selection() {
            return self.backspace();
        }
        let p = self.word_start_before(self.cursor);
        if p == self.cursor {
            return false;
        }
        self.replace_range(p..self.cursor, "");
        true
    }

    pub fn delete_word_forward(&mut self) -> bool {
        if self.has_selection() {
            return self.delete();
        }
        let n = self.word_end_after(self.cursor);
        if n == self.cursor {
            return false;
        }
        self.replace_range(self.cursor..n, "");
        true
    }

    /// Ctrl+U: delete from the line start to the cursor.
    pub fn delete_to_line_start(&mut self) -> bool {
        let s = self.line_start(self.cursor);
        if s == self.cursor {
            return false;
        }
        self.replace_range(s..self.cursor, "");
        true
    }

    /// Ctrl+K: delete from the cursor to the line end.
    pub fn delete_to_line_end(&mut self) -> bool {
        let e = self.line_end(self.cursor);
        if e == self.cursor {
            return false;
        }
        self.replace_range(self.cursor..e, "");
        true
    }

    // --------------------------------------------------------------------- IME

    pub fn byte_to_utf16(&self, off: usize) -> usize {
        self.text[..off.min(self.text.len())].encode_utf16().count()
    }

    pub fn utf16_to_byte(&self, off: usize) -> usize {
        let mut u = 0;
        for (i, c) in self.text.char_indices() {
            if u >= off {
                return i;
            }
            u += c.len_utf16();
        }
        self.text.len()
    }

    pub fn range_to_utf16(&self, r: &Range<usize>) -> Range<usize> {
        self.byte_to_utf16(r.start)..self.byte_to_utf16(r.end)
    }

    pub fn range_from_utf16(&self, r: &Range<usize>) -> Range<usize> {
        self.utf16_to_byte(r.start)..self.utf16_to_byte(r.end)
    }

    /// The platform commits text: replaces `range` (or the composition, or the selection).
    pub fn ime_commit(&mut self, range: Option<Range<usize>>, text: &str) {
        let r = range
            .or_else(|| self.marked.clone())
            .unwrap_or_else(|| self.selection());
        self.replace_range(r, text);
    }

    /// The platform starts or updates a composition: `text` replaces the target range and
    /// is marked; `sel` (relative to the new text, in bytes) places the caret inside it.
    pub fn ime_mark(&mut self, range: Option<Range<usize>>, text: &str, sel: Option<Range<usize>>) {
        let r = range
            .or_else(|| self.marked.clone())
            .unwrap_or_else(|| self.selection());
        let start = self.snap(r.start.min(self.text.len()));
        self.replace_range(r, text);
        let end = self.cursor.max(start);
        let inserted = end - start;
        self.marked = (inserted > 0).then_some(start..end);
        match sel {
            Some(s) if inserted > 0 => {
                let a = self.snap((start + s.start).min(end));
                let c = self.snap((start + s.end).min(end));
                self.anchor = a;
                self.cursor = c;
            }
            _ => {}
        }
    }

    /// Variant of [`Self::ime_mark`] taking `sel` in UTF-16 code units relative to the actual
    /// inserted (cleaned & truncated) text so multiline/charset/max_chars transformations never
    /// produce invalid UTF-8 byte offsets.
    pub fn ime_mark_utf16(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        sel_utf16: Option<Range<usize>>,
    ) {
        let r = range
            .or_else(|| self.marked.clone())
            .unwrap_or_else(|| self.selection());
        let start = self.snap(r.start.min(self.text.len()));
        self.replace_range(r, text);
        let end = self.cursor.max(start);
        let inserted = end - start;
        self.marked = (inserted > 0).then_some(start..end);
        if let Some(s) = sel_utf16
            && inserted > 0
        {
            let slice = &self.text[start..end];
            let utf16_in = |u_off: usize| -> usize {
                let mut u = 0;
                for (i, c) in slice.char_indices() {
                    if u >= u_off {
                        return i;
                    }
                    u += c.len_utf16();
                }
                slice.len()
            };
            let a = self.snap(start + utf16_in(s.start));
            let c = self.snap(start + utf16_in(s.end));
            self.anchor = a;
            self.cursor = c;
        }
    }

    pub fn unmark(&mut self) {
        self.marked = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn buf(t: &str) -> TextBuffer {
        TextBuffer::with_text(false, t)
    }

    fn secret_buf(t: &str) -> TextBuffer {
        let mut b = TextBuffer::new(false);
        b.set_secret(true);
        b.set_text(t);
        b
    }

    #[test]
    fn a_secret_is_one_word_so_boundaries_are_not_revealed() {
        let mut b = secret_buf("correct horse battery staple");
        b.doc_start(false);
        b.word_right(false);
        assert_eq!(b.cursor(), b.len(), "Ctrl+Right jumps to the end");
        b.word_left(false);
        assert_eq!(b.cursor(), 0, "Ctrl+Left jumps to the start");
        assert_eq!(
            b.word_range_at(3),
            0..b.len(),
            "double click selects everything"
        );
        b.doc_end(false);
        assert!(b.delete_word_back());
        assert!(
            b.is_empty(),
            "Ctrl+Backspace deletes everything before the caret"
        );
        let mut c = secret_buf("one two");
        c.doc_start(false);
        assert!(c.delete_word_forward());
        assert!(c.is_empty());
        // A plain buffer still has word boundaries.
        let mut p = buf("one two");
        p.doc_start(false);
        p.word_right(false);
        assert_eq!(p.cursor(), 3);
    }

    #[test]
    fn a_secret_buffer_is_capped_and_never_reallocates_while_typing() {
        let mut b = secret_buf("");
        let cap = b.capacity();
        assert!(cap >= SECRET_MAX_CHARS * 4);
        for _ in 0..SECRET_MAX_CHARS + 50 {
            b.insert("\u{1F600}");
        }
        assert_eq!(
            b.text().chars().count(),
            SECRET_MAX_CHARS,
            "the length cap holds"
        );
        assert_eq!(
            b.capacity(),
            cap,
            "no growth: no stale copy of the secret was freed"
        );
        b.set_text(&"x".repeat(5000));
        assert_eq!(b.text().chars().count(), SECRET_MAX_CHARS);
        assert_eq!(b.capacity(), cap);
        b.set_max_chars(Some(10_000));
        assert_eq!(
            b.max_chars,
            Some(SECRET_MAX_CHARS),
            "a caller cannot lift the cap"
        );
    }

    #[test]
    fn making_a_buffer_secret_moves_existing_text_into_reserved_storage() {
        let mut b = buf("hunter2");
        b.set_secret(true);
        assert_eq!(b.text(), "hunter2");
        assert!(b.capacity() >= SECRET_MAX_CHARS * 4);
        assert!(b.is_secret());
    }

    #[test]
    fn insert_and_cursor() {
        let mut b = buf("");
        b.insert("abc");
        assert_eq!((b.text(), b.cursor()), ("abc", 3));
        b.left(false);
        b.insert("X");
        assert_eq!(b.text(), "abXc");
        assert_eq!(b.cursor(), 3);
    }

    #[test]
    fn left_right_cross_multibyte_and_wide_characters() {
        let mut b = buf("a\u{65e5}\u{672c}\u{1f600}b");
        b.doc_start(false);
        b.right(false);
        assert_eq!(b.cursor(), 1);
        b.right(false);
        assert_eq!(b.cursor(), 4, "CJK is 3 bytes");
        b.right(false);
        b.right(false);
        assert_eq!(b.cursor(), 11, "emoji is 4 bytes");
        b.left(false);
        assert_eq!(b.cursor(), 7);
    }

    #[test]
    fn grapheme_clusters_move_as_one() {
        // e + combining acute, and a family ZWJ sequence.
        let mut b = buf("e\u{301}\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}x");
        b.doc_start(false);
        b.right(false);
        assert_eq!(b.cursor(), 3);
        b.right(false);
        assert_eq!(b.text()[b.cursor()..].to_string(), "x");
        b.backspace();
        assert_eq!(b.text(), "e\u{301}x");
        b.left(false);
        b.delete();
        assert_eq!(b.text(), "x");
    }

    #[test]
    fn selection_extend_and_collapse() {
        let mut b = buf("hello world");
        b.doc_start(false);
        b.right(true);
        b.right(true);
        assert_eq!(b.selected_text(), "he");
        b.left(true);
        assert_eq!(b.selected_text(), "h");
        b.right(true);
        b.right(false);
        assert!(!b.has_selection());
        assert_eq!(
            b.cursor(),
            2,
            "collapsing to the right edge of the selection"
        );
        b.select_all();
        assert_eq!(b.selected_text(), "hello world");
        b.left(false);
        assert_eq!(b.cursor(), 0);
    }

    #[test]
    fn typing_replaces_the_selection() {
        let mut b = buf("hello world");
        b.select_range(0..5);
        b.insert("bye");
        assert_eq!(b.text(), "bye world");
        assert_eq!(b.cursor(), 3);
        b.select_all();
        assert!(b.backspace());
        assert!(b.is_empty());
        assert!(!b.backspace());
        assert!(!b.delete());
    }

    #[test]
    fn word_movement_and_deletion() {
        let mut b = buf("foo bar_baz  qux");
        b.doc_start(false);
        b.word_right(false);
        assert_eq!(b.cursor(), 3);
        b.word_right(false);
        assert_eq!(b.cursor(), 11);
        b.word_right(false);
        assert_eq!(b.cursor(), 16);
        b.word_left(false);
        assert_eq!(b.cursor(), 13);
        b.word_left(false);
        assert_eq!(b.cursor(), 4);
        b.word_left(false);
        assert_eq!(b.cursor(), 0);
        b.doc_end(false);
        assert!(b.delete_word_back());
        assert_eq!(b.text(), "foo bar_baz  ");
        assert!(b.delete_word_back());
        assert_eq!(b.text(), "foo ");
        b.doc_start(false);
        assert!(b.delete_word_forward());
        assert_eq!(b.text(), " ");
    }

    #[test]
    fn word_range_for_double_click() {
        let b = buf("ssh user@host");
        assert_eq!(&b.text()[b.word_range_at(1)], "ssh");
        assert_eq!(&b.text()[b.word_range_at(4)], "user");
        assert_eq!(&b.text()[b.word_range_at(3)], " ");
        assert_eq!(b.word_range_at(99), 13..13);
    }

    #[test]
    fn home_end_and_line_kills() {
        let mut b = buf("abc def");
        b.set_cursor(4, false);
        assert!(b.delete_to_line_start());
        assert_eq!(b.text(), "def");
        b.set_cursor(1, false);
        assert!(b.delete_to_line_end());
        assert_eq!(b.text(), "d");
        b.home(true);
        assert_eq!(b.selected_text(), "d");
        b.end(true);
        assert_eq!(b.selected_text(), "");
    }

    #[test]
    fn single_line_drops_newlines_and_controls() {
        let mut b = buf("");
        b.insert("a\nb\r\nc\td\x07e");
        assert_eq!(b.text(), "abcde");
    }

    #[test]
    fn multiline_keeps_newlines_and_moves_vertically() {
        let mut b = TextBuffer::with_text(true, "one\r\ntwo\nthree");
        assert_eq!(b.text(), "one\ntwo\nthree");
        assert_eq!(b.line_count(), 3);
        b.doc_start(false);
        b.set_cursor(2, false);
        b.down(false);
        assert_eq!(b.line_col(b.cursor()), (1, 2));
        b.down(false);
        assert_eq!(b.line_col(b.cursor()), (2, 2));
        b.up(false);
        b.up(false);
        assert_eq!(b.cursor(), 2);
        b.up(false);
        assert_eq!(b.cursor(), 0, "up on the first line goes to the start");
        // The goal column survives a short line.
        let mut b = TextBuffer::with_text(true, "abcdef\nx\nabcdef");
        b.set_cursor(5, false);
        b.down(false);
        assert_eq!(b.line_col(b.cursor()), (1, 1));
        b.down(false);
        assert_eq!(b.line_col(b.cursor()), (2, 5));
        b.set_cursor(8, false);
        b.home(false);
        assert_eq!(b.cursor(), 7);
        b.end(false);
        assert_eq!(b.cursor(), 8);
    }

    #[test]
    fn charset_and_max_chars() {
        let mut b = buf("");
        b.set_charset(Charset::Digits);
        b.insert("1a2b3");
        assert_eq!(b.text(), "123");
        b.set_max_chars(Some(4));
        b.insert("999");
        assert_eq!(b.text(), "1239");
        b.set_text("123456");
        assert_eq!(b.text(), "1234");
    }

    #[test]
    fn utf16_offsets_for_the_ime() {
        let b = buf("a\u{1f600}\u{65e5}");
        assert_eq!(b.byte_to_utf16(1), 1);
        assert_eq!(b.byte_to_utf16(5), 3, "an emoji is two UTF-16 units");
        assert_eq!(b.utf16_to_byte(3), 5);
        assert_eq!(b.utf16_to_byte(99), b.len());
        assert_eq!(b.range_from_utf16(&(1..3)), 1..5);
        assert_eq!(b.range_to_utf16(&(5..8)), 3..4);
    }

    #[test]
    fn ime_composition_is_replaced_then_committed() {
        let mut b = buf("ab");
        b.set_cursor(1, false);
        b.ime_mark(None, "\u{306b}", Some(0..3));
        assert_eq!(b.text(), "a\u{306b}b");
        assert_eq!(b.marked(), Some(1..4));
        // The composition grows: the whole marked range is replaced.
        b.ime_mark(None, "\u{306b}\u{307b}", None);
        assert_eq!(b.text(), "a\u{306b}\u{307b}b");
        assert_eq!(b.marked(), Some(1..7));
        b.ime_commit(None, "\u{65e5}\u{672c}");
        assert_eq!(b.text(), "a\u{65e5}\u{672c}b");
        assert_eq!(b.marked(), None);
        assert_eq!(b.cursor(), 7);
        // Committing with nothing marked inserts at the cursor.
        b.ime_commit(None, "!");
        assert_eq!(b.text(), "a\u{65e5}\u{672c}!b");
    }

    #[test]
    fn masked_content_is_kept_exactly_and_cleared() {
        let mut b = buf("");
        b.insert("p\u{e4}ss w0rd");
        assert_eq!(b.text(), "p\u{e4}ss w0rd");
        b.clear();
        assert!(b.is_empty());
        assert_eq!(b.cursor(), 0);
    }

    #[test]
    fn set_cursor_snaps_into_grapheme_boundaries() {
        let mut b = buf("\u{65e5}x");
        b.set_cursor(1, false);
        assert_eq!(b.cursor(), 0);
        b.set_cursor(99, false);
        assert_eq!(b.cursor(), 4);
    }

    #[test]
    fn ime_mark_utf16_handles_multiline_and_grapheme_boundaries_without_panicking() {
        let mut m = TextBuffer::new(true);
        // UTF-16 offset 1..1 inside "\nあ" must land on the boundary after '\n', never inside 'あ'.
        m.ime_mark_utf16(None, "\n\u{3042}", Some(1..1));
        assert!(m.text().is_char_boundary(m.cursor()));
        assert!(m.text().is_char_boundary(m.anchor()));
        let _ = m.line_col(m.cursor());
        if let Some(mr) = m.marked() {
            assert!(m.text().is_char_boundary(mr.start));
            assert!(m.text().is_char_boundary(mr.end));
            let _ = m.range_to_utf16(&mr);
        }

        // Mid-grapheme replacement start must snap before setting `marked`.
        let mut g = TextBuffer::with_text(false, "e\u{301}");
        g.ime_mark_utf16(Some(1..3), "\u{3042}", Some(0..1));
        let mr = g.marked().expect("marked");
        assert!(g.text().is_char_boundary(mr.start));
        assert!(g.text().is_char_boundary(mr.end));
        let _ = g.range_to_utf16(&mr);
    }
}
