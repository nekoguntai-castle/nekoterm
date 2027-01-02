//! The screen a `mosh-server` describes, as numbered states.
//!
//! A server diff is bytes for a terminal, computed from an older state (`old`) to a newer one (`new`). [`Screen`] keeps
//! a few states as [`Frame`]s (rows are shared, so a copy costs one pointer per row), applies a diff to a copy of the
//! state it names, and writes the difference between what the emulator shows and the newest state (`render`). The
//! server's own escape sequences never reach the emulator: only what `render` writes from the model does.
//!
//! What the model does was observed on a real server (mosh 1.4.0), not read in its source:
//! * the cursor, the pen and the scroll region belong to the state: a diff starts without setting them again;
//! * text wraps at the last column as in xterm, a wide character that does not fit moving to the next line;
//! * each column is a cell of its own. A wide character hides the cell to its right, which keeps what is written to it
//!   and shows again when the wide character is overwritten. Writing a wide character blanks that cell;
//! * a resize is followed by a clear and a full repaint.

use super::RemoteScreen;
use super::render;
use crate::resilient::pb::{Malformed, Reader};
use bytes::Bytes;
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use unicode_width::UnicodeWidthChar;

/// Largest side of a screen.
const MAX_SIDE: u16 = 1000;
/// Largest number of cells of a screen; a larger one loses rows.
const MAX_CELLS: usize = 300_000;
/// States kept as possible bases.
const MAX_FRAMES: usize = 32;
/// Memory for the rows of all states together.
const MAX_BYTES: usize = 64 * 1024 * 1024;
/// Combining characters on one cell; more are dropped.
const MAX_COMBINING: usize = 8;
/// Bytes of a title.
const MAX_TITLE: usize = 1024;
/// Bytes of an OSC 52 payload: the app accepts 1 MiB of text, which is this much base64.
const MAX_CLIPBOARD: usize = 1_398_104;
/// Cells and rows one diff may touch. A hostile diff ("scroll a large screen millions of times") stops here and is
/// refused; a real one is nowhere near.
const MAX_WORK: u64 = 64 * 1024 * 1024;

/// A colour: the default, one of the 256, or a true colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Color {
    #[default]
    Default,
    Indexed(u8),
    Rgb(u8, u8, u8),
}

/// Cell and pen attributes.
pub(crate) mod attr {
    pub const BOLD: u16 = 1;
    pub const DIM: u16 = 1 << 1;
    pub const ITALIC: u16 = 1 << 2;
    pub const UNDERLINE: u16 = 1 << 3;
    pub const BLINK: u16 = 1 << 4;
    pub const INVERSE: u16 = 1 << 5;
    pub const HIDDEN: u16 = 1 << 6;
    pub const STRIKE: u16 = 1 << 7;
    /// On a cell only: it holds a character two columns wide.
    pub const WIDE: u16 = 1 << 15;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Style {
    pub fg: Color,
    pub bg: Color,
    pub attrs: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Cell {
    /// Never a control character.
    pub c: char,
    pub style: Style,
    /// Characters of no width that belong to `c`.
    pub extra: Option<Arc<String>>,
}

impl Cell {
    /// What erasing leaves: a space with the background of the pen and nothing else.
    pub fn blank(bg: Color) -> Cell {
        Cell {
            c: ' ',
            style: Style {
                bg,
                ..Style::default()
            },
            extra: None,
        }
    }

    pub fn is_default_blank(&self) -> bool {
        self.c == ' ' && self.style == Style::default() && self.extra.is_none()
    }

    pub fn wide(&self) -> bool {
        self.style.attrs & attr::WIDE != 0
    }
}

pub(crate) type Row = Arc<Vec<Cell>>;

/// The DEC private modes a server sends, as bits of [`Frame::modes`].
pub(crate) const MODES: [u16; 10] = [25, 5, 1000, 1001, 1002, 1003, 1004, 1005, 1006, 1015];
/// Bracketed paste, which does not fit the table above.
pub(crate) const BRACKETED_PASTE: u16 = 2004;

pub(crate) fn mode_bit(mode: u16) -> Option<u16> {
    if mode == BRACKETED_PASTE {
        return Some(1 << MODES.len());
    }
    MODES.iter().position(|m| *m == mode).map(|i| 1 << i)
}

/// One state of the server's terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Frame {
    pub cols: u16,
    pub lines: Vec<Row>,
    /// Row and column, from 0.
    pub cursor: (u16, u16),
    /// The cursor is past the last column: the next character goes to the next line.
    wrap: bool,
    pen: Style,
    /// Scroll region, inclusive.
    top: u16,
    bottom: u16,
    pub modes: u16,
    /// Without control characters.
    pub title: Arc<str>,
    /// Selection and data of the last OSC 52, already checked.
    pub clipboard: Option<Arc<(String, String)>>,
}

fn blank_row(cols: u16, bg: Color) -> Row {
    Arc::new(vec![Cell::blank(bg); usize::from(cols)])
}

/// The size a screen can have.
fn clamp_size(cols: u64, rows: u64) -> (u16, u16) {
    let cols = cols.clamp(1, MAX_SIDE.into());
    let rows = rows.clamp(1, MAX_SIDE.into()).min(MAX_CELLS as u64 / cols);
    (cols as u16, rows as u16)
}

impl Frame {
    pub fn blank(cols: u16, rows: u16) -> Frame {
        let (cols, rows) = clamp_size(cols.into(), rows.into());
        let line = blank_row(cols, Color::Default);
        Frame {
            cols,
            lines: vec![line; usize::from(rows)],
            cursor: (0, 0),
            wrap: false,
            pen: Style::default(),
            top: 0,
            bottom: rows - 1,
            modes: mode_bit(25).unwrap_or(0),
            title: "".into(),
            clipboard: None,
        }
    }

    pub fn rows(&self) -> u16 {
        self.lines.len() as u16
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        if cols != self.cols {
            for line in &mut self.lines {
                Arc::make_mut(line).resize(cols.into(), Cell::blank(Color::Default));
            }
            self.cols = cols;
        }
        self.lines
            .resize(rows.into(), blank_row(cols, Color::Default));
        self.top = 0;
        self.bottom = rows - 1;
        self.cursor = (self.cursor.0.min(rows - 1), self.cursor.1.min(cols - 1));
        self.wrap = false;
    }
}

/// Applies the bytes of one diff to a frame.
struct Terminal<'a> {
    f: &'a mut Frame,
    work: u64,
    /// A BEL was among the bytes.
    bell: bool,
    /// An OSC 52 was among the bytes.
    clipboard: bool,
}

impl Terminal<'_> {
    fn charge(&mut self, n: usize) -> bool {
        self.work = self.work.saturating_add(n as u64);
        self.work <= MAX_WORK
    }

    fn row_mut(&mut self, row: u16) -> &mut Vec<Cell> {
        let line = &mut self.f.lines[usize::from(row)];
        if Arc::strong_count(line) > 1 {
            // The copy is the expensive part.
            self.work = self.work.saturating_add(line.len() as u64);
        }
        Arc::make_mut(line)
    }

    fn goto(&mut self, row: u16, col: u16) {
        self.f.cursor = (row.min(self.f.rows() - 1), col.min(self.f.cols - 1));
        self.f.wrap = false;
    }

    /// Move the lines `from..=to` up by `n` (or down), blank lines coming in.
    fn scroll(&mut self, from: u16, to: u16, n: u16, up: bool) {
        if from > to {
            return;
        }
        let len = usize::from(to - from) + 1;
        let n = usize::from(n).min(len);
        if !self.charge(len + usize::from(self.f.cols)) {
            return;
        }
        let blank = blank_row(self.f.cols, self.f.pen.bg);
        let region = &mut self.f.lines[usize::from(from)..=usize::from(to)];
        if up {
            region.rotate_left(n);
            region[len - n..].fill(blank);
        } else {
            region.rotate_right(n);
            region[..n].fill(blank);
        }
    }

    fn line_feed(&mut self) {
        self.f.wrap = false;
        if self.f.cursor.0 == self.f.bottom {
            self.scroll(self.f.top, self.f.bottom, 1, true);
        } else if self.f.cursor.0 + 1 < self.f.rows() {
            self.f.cursor.0 += 1;
        }
    }

    fn reverse_index(&mut self) {
        self.f.wrap = false;
        if self.f.cursor.0 == self.f.top {
            self.scroll(self.f.top, self.f.bottom, 1, false);
        } else {
            self.f.cursor.0 = self.f.cursor.0.saturating_sub(1);
        }
    }

    fn put(&mut self, c: char) {
        let Some(width) = c.width() else { return };
        if width == 0 {
            return self.combine(c);
        }
        let width = width as u16;
        if width > self.f.cols || !self.charge(1) {
            return;
        }
        if self.f.wrap || self.f.cursor.1 + width > self.f.cols {
            self.f.cursor.1 = 0;
            self.line_feed();
        }
        let (row, col) = self.f.cursor;
        let mut style = self.f.pen;
        if width == 2 {
            style.attrs |= attr::WIDE;
        }
        let bg = self.f.pen.bg;
        let line = self.row_mut(row);
        line[usize::from(col)] = Cell {
            c,
            style,
            extra: None,
        };
        if width == 2 {
            line[usize::from(col) + 1] = Cell::blank(bg);
        }
        if col + width < self.f.cols {
            self.f.cursor.1 = col + width;
        } else {
            self.f.cursor.1 = self.f.cols - 1;
            self.f.wrap = true;
        }
    }

    /// Add a character of no width to the one before the cursor.
    fn combine(&mut self, c: char) {
        let (row, mut col) = self.f.cursor;
        if !self.f.wrap {
            col = col.saturating_sub(1);
        }
        if col > 0 && self.f.lines[usize::from(row)][usize::from(col) - 1].wide() {
            col -= 1;
        }
        if !self.charge(MAX_COMBINING) {
            return;
        }
        let cell = &mut self.row_mut(row)[usize::from(col)];
        let mut extra = cell.extra.as_deref().cloned().unwrap_or_default();
        if extra.chars().count() < MAX_COMBINING {
            extra.push(c);
            cell.extra = Some(Arc::new(extra));
        }
    }

    /// Blank the columns `from..to` of a row.
    fn erase_cells(&mut self, row: u16, from: u16, to: u16) {
        let to = to.min(self.f.cols);
        if from >= to || !self.charge(usize::from(to - from)) {
            return;
        }
        let bg = self.f.pen.bg;
        self.row_mut(row)[usize::from(from)..usize::from(to)].fill(Cell::blank(bg));
    }

    /// Blank the rows `from..to`.
    fn erase_rows(&mut self, from: u16, to: u16) {
        if from >= to || !self.charge(usize::from(to - from) + usize::from(self.f.cols)) {
            return;
        }
        let blank = blank_row(self.f.cols, self.f.pen.bg);
        self.f.lines[usize::from(from)..usize::from(to)].fill(blank);
    }

    fn erase_display(&mut self, how: u16) {
        let (row, col) = self.f.cursor;
        let (rows, cols) = (self.f.rows(), self.f.cols);
        match how {
            0 => {
                self.erase_cells(row, col, cols);
                self.erase_rows(row + 1, rows);
            }
            1 => {
                self.erase_rows(0, row);
                self.erase_cells(row, 0, col + 1);
            }
            2 => self.erase_rows(0, rows),
            _ => {}
        }
    }

    fn erase_line(&mut self, how: u16) {
        let (row, col) = self.f.cursor;
        let cols = self.f.cols;
        match how {
            0 => self.erase_cells(row, col, cols),
            1 => self.erase_cells(row, 0, col + 1),
            2 => self.erase_cells(row, 0, cols),
            _ => {}
        }
    }

    /// ICH and DCH.
    fn shift_cells(&mut self, n: u16, insert: bool) {
        let (row, col) = self.f.cursor;
        let n = usize::from(n.min(self.f.cols - col));
        let bg = self.f.pen.bg;
        if !self.charge(usize::from(self.f.cols - col)) {
            return;
        }
        let rest = &mut self.row_mut(row)[usize::from(col)..];
        let len = rest.len();
        if insert {
            rest.rotate_right(n);
            rest[..n].fill(Cell::blank(bg));
        } else {
            rest.rotate_left(n);
            rest[len - n..].fill(Cell::blank(bg));
        }
    }

    fn sgr(&mut self, params: &vte::Params) {
        let mut all = params.iter();
        while let Some(group) = all.next() {
            let pen = &mut self.f.pen;
            let code = group.first().copied().unwrap_or(0);
            match code {
                0 => *pen = Style::default(),
                1 => pen.attrs |= attr::BOLD,
                2 => pen.attrs |= attr::DIM,
                3 => pen.attrs |= attr::ITALIC,
                4 => match group.get(1) {
                    Some(0) => pen.attrs &= !attr::UNDERLINE,
                    _ => pen.attrs |= attr::UNDERLINE,
                },
                5 | 6 => pen.attrs |= attr::BLINK,
                7 => pen.attrs |= attr::INVERSE,
                8 => pen.attrs |= attr::HIDDEN,
                9 => pen.attrs |= attr::STRIKE,
                21 | 22 => pen.attrs &= !(attr::BOLD | attr::DIM),
                23 => pen.attrs &= !attr::ITALIC,
                24 => pen.attrs &= !attr::UNDERLINE,
                25 => pen.attrs &= !attr::BLINK,
                27 => pen.attrs &= !attr::INVERSE,
                28 => pen.attrs &= !attr::HIDDEN,
                29 => pen.attrs &= !attr::STRIKE,
                30..=37 => pen.fg = Color::Indexed((code - 30) as u8),
                39 => pen.fg = Color::Default,
                40..=47 => pen.bg = Color::Indexed((code - 40) as u8),
                49 => pen.bg = Color::Default,
                90..=97 => pen.fg = Color::Indexed((code - 90 + 8) as u8),
                100..=107 => pen.bg = Color::Indexed((code - 100 + 8) as u8),
                38 | 48 => {
                    // `38;5;n`, `38;2;r;g;b`, or the same with colons in one group.
                    let mut rest: Vec<u16> = group[1..].to_vec();
                    let mut next = || all.next().and_then(|g| g.first().copied());
                    if rest.is_empty() {
                        match next() {
                            Some(5) => rest = vec![5, next().unwrap_or(0)],
                            Some(2) => {
                                rest = vec![2];
                                rest.extend((0..3).map(|_| next().unwrap_or(0)));
                            }
                            _ => {}
                        }
                    }
                    let byte = |v: u16| v.min(255) as u8;
                    let color = match rest[..] {
                        [5, n] => Color::Indexed(byte(n)),
                        // With colons there may be a colour space id before the values.
                        [2, .., r, g, b] => Color::Rgb(byte(r), byte(g), byte(b)),
                        _ => continue,
                    };
                    if code == 38 {
                        self.f.pen.fg = color;
                    } else {
                        self.f.pen.bg = color;
                    }
                }
                _ => {}
            }
        }
    }

    fn set_mode(&mut self, mode: u16, on: bool) {
        if let Some(bit) = mode_bit(mode) {
            if on {
                self.f.modes |= bit;
            } else {
                self.f.modes &= !bit;
            }
        }
    }
}

impl vte::Perform for Terminal<'_> {
    fn print(&mut self, c: char) {
        self.put(c);
    }

    fn execute(&mut self, byte: u8) {
        match byte {
            0x07 => self.bell = true,
            0x08 => {
                let (row, col) = self.f.cursor;
                self.goto(row, col.saturating_sub(1));
            }
            0x0a..=0x0c => self.line_feed(),
            0x0d => self.goto(self.f.cursor.0, 0),
            _ => {}
        }
    }

    fn csi_dispatch(&mut self, params: &vte::Params, inter: &[u8], ignore: bool, action: char) {
        if ignore {
            return;
        }
        if inter == b"?" {
            if action == 'h' || action == 'l' {
                for p in params.iter().filter_map(|g| g.first()) {
                    self.set_mode(*p, action == 'h');
                }
            }
            return;
        }
        if !inter.is_empty() {
            return;
        }
        if action == 'm' {
            return self.sgr(params);
        }
        let mut it = params.iter().map(|g| g.first().copied().unwrap_or(0));
        let first = it.next().unwrap_or(0);
        let second = it.next().unwrap_or(0);
        let n = first.max(1);
        let (row, col) = self.f.cursor;
        let rows = self.f.rows();
        match action {
            'H' | 'f' => self.goto(n - 1, second.max(1) - 1),
            'J' => self.erase_display(first),
            'K' => self.erase_line(first),
            'X' => self.erase_cells(row, col, col.saturating_add(n)),
            'A' => self.goto(row.saturating_sub(n), col),
            'B' => self.goto(row.saturating_add(n), col),
            'C' => self.goto(row, col.saturating_add(n)),
            'D' => self.goto(row, col.saturating_sub(n)),
            'E' => self.goto(row.saturating_add(n), 0),
            'F' => self.goto(row.saturating_sub(n), 0),
            'G' => self.goto(row, n - 1),
            'd' => self.goto(n - 1, col),
            '@' => self.shift_cells(n, true),
            'P' => self.shift_cells(n, false),
            'S' => self.scroll(self.f.top, self.f.bottom, n, true),
            'T' => self.scroll(self.f.top, self.f.bottom, n, false),
            'L' | 'M' if row >= self.f.top && row <= self.f.bottom => {
                self.scroll(row, self.f.bottom, n, action == 'M');
                self.goto(row, 0);
            }
            'r' => {
                let top = n - 1;
                let bottom = if second == 0 { rows } else { second.min(rows) } - 1;
                if top < bottom {
                    self.f.top = top;
                    self.f.bottom = bottom;
                    self.goto(0, 0);
                }
            }
            _ => {}
        }
    }

    fn esc_dispatch(&mut self, inter: &[u8], ignore: bool, byte: u8) {
        if ignore || !inter.is_empty() {
            return;
        }
        match byte {
            b'M' => self.reverse_index(),
            b'D' => self.line_feed(),
            b'E' => {
                self.goto(self.f.cursor.0, 0);
                self.line_feed();
            }
            _ => {}
        }
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], _bell_terminated: bool) {
        match params {
            [b"0" | b"2", text @ ..] => {
                // The parser splits at every `;`; the title may hold some.
                let text = String::from_utf8_lossy(&text.join(&b';')).into_owned();
                let mut title = String::new();
                for c in text.chars().filter(|c| !c.is_control()) {
                    if title.len() + c.len_utf8() > MAX_TITLE {
                        break;
                    }
                    title.push(c);
                }
                self.f.title = title.into();
            }
            [b"52", selection, data] => {
                let selection_ok =
                    selection.len() <= 8 && selection.iter().all(|b| b"cpqs01234567".contains(b));
                let data_ok = data.len() <= MAX_CLIPBOARD
                    && (*data == b"?"
                        || data
                            .iter()
                            .all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(b)));
                if let (true, true, Ok(s), Ok(d)) = (
                    selection_ok,
                    data_ok,
                    std::str::from_utf8(selection),
                    std::str::from_utf8(data),
                ) {
                    self.f.clipboard = Some(Arc::new((s.to_owned(), d.to_owned())));
                    self.clipboard = true;
                }
            }
            _ => {}
        }
    }
}

/// One entry of a server diff.
enum Step<'a> {
    Output(&'a [u8]),
    Resize(u64, u64),
    EchoAck(u64),
}

/// The entries of a server diff, in order: field 1, each holding field 2 (output), 3 (resize) or 7 (echo
/// acknowledgement). Unknown fields are skipped.
fn steps(diff: &[u8]) -> Result<Vec<Step<'_>>, Malformed> {
    let mut out = Vec::new();
    for field in Reader::new(diff) {
        let (number, value) = field?;
        if number != 1 {
            continue;
        }
        for entry in Reader::new(value.bytes()?) {
            let (kind, value) = entry?;
            if !matches!(kind, 2 | 3 | 7) {
                continue;
            }
            let (mut a, mut b, mut bytes) = (0, 0, None);
            for part in Reader::new(value.bytes()?) {
                match (kind, part?) {
                    (2, (4, v)) => bytes = Some(v.bytes()?),
                    (3, (5, v)) => a = v.uint()?,
                    (3, (6, v)) => b = v.uint()?,
                    (7, (8, v)) => a = v.uint()?,
                    _ => {}
                }
            }
            match kind {
                2 => out.extend(bytes.map(Step::Output)),
                3 if a == 0 || b == 0 => return Err(Malformed),
                3 => out.push(Step::Resize(a, b)),
                _ => out.push(Step::EchoAck(a)),
            }
        }
    }
    Ok(out)
}

/// The states of the server's screen and what of them the emulator has been told.
pub(crate) struct Screen {
    /// Possible bases, by state number. State 0 is a blank 80x24 screen.
    kept: BTreeMap<u64, Frame>,
    newest: u64,
    /// The frame of `newest`, also when `kept` has dropped it.
    latest: Frame,
    /// What the emulator shows; `None`: unknown, so the next difference repaints everything.
    shown: Option<Frame>,
    echo_ack: u64,
    bell: bool,
    /// The state that rang last. A diff from an older base may repeat that bell.
    rang_at: Option<u64>,
    copied: Option<Arc<(String, String)>>,
    /// The state that last wrote OSC 52. A diff from an older base may repeat that sequence,
    /// while a new diff from a newer base must emit even when the payload is identical (e.g. `?` queries).
    copied_at: Option<u64>,
}

impl Screen {
    /// For an emulator of this size. The server's screen has its own size, which its diffs set.
    pub fn new(cols: u16, rows: u16) -> Screen {
        // The emulator's size does not matter to the model: a full repaint clears whatever it holds.
        let _ = (cols, rows);
        let first = Frame::blank(80, 24);
        Screen {
            kept: BTreeMap::from([(0, first.clone())]),
            newest: 0,
            latest: first,
            shown: None,
            echo_ack: 0,
            bell: false,
            rang_at: None,
            copied: None,
            copied_at: None,
        }
    }

    /// The newest state.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn frame(&self) -> &Frame {
        &self.latest
    }

    /// Bytes of all rows held (including combining-character heap allocations), shared rows once.
    fn memory(&self) -> usize {
        let mut seen = HashSet::new();
        self.kept
            .values()
            .chain(std::iter::once(&self.latest))
            .chain(self.shown.iter())
            .flat_map(|f| f.lines.iter())
            .filter(|line| seen.insert(Arc::as_ptr(line)))
            .map(|line| {
                let extra: usize = line
                    .iter()
                    .filter_map(|c| c.extra.as_ref())
                    .map(|s| std::mem::size_of::<String>() + s.capacity())
                    .sum();
                line.len() * std::mem::size_of::<Cell>() + extra
            })
            .sum()
    }

    /// Drop states over the limits. The lowest (the one the server is sure we have) and the newest stay, so that it can
    /// always go on from one of them.
    fn limit(&mut self) {
        while self.kept.len() > 2 && (self.kept.len() > MAX_FRAMES || self.memory() > MAX_BYTES) {
            let Some(victim) = self.kept.keys().nth(1).copied() else {
                return;
            };
            if victim == self.newest {
                return;
            }
            self.kept.remove(&victim);
        }
    }
}

impl RemoteScreen for Screen {
    fn apply(&mut self, old: u64, new: u64, diff: &[u8]) -> bool {
        // `u64::MAX` says that the session ends. It still carries the last screen change: the program's last words.
        if new <= old {
            return false;
        }
        if new == self.newest || self.kept.contains_key(&new) {
            return true;
        }
        let Some(mut frame) = self.kept.get(&old).cloned() else {
            return false;
        };
        let Ok(steps) = steps(diff) else {
            return false;
        };
        let mut echo = 0;
        let mut terminal = Terminal {
            f: &mut frame,
            work: 0,
            bell: false,
            clipboard: false,
        };
        for step in steps {
            match step {
                Step::Output(bytes) => {
                    let mut parser = vte::Parser::new();
                    // In pieces, so that a diff over the limit stops early.
                    for piece in bytes.chunks(4096) {
                        parser.advance(&mut terminal, piece);
                        if terminal.work > MAX_WORK {
                            return false;
                        }
                    }
                }
                Step::Resize(cols, rows) => {
                    let (cols, rows) = clamp_size(cols, rows);
                    if (cols, rows) != (terminal.f.cols, terminal.f.rows()) {
                        if !terminal.charge(usize::from(cols) * usize::from(rows)) {
                            return false;
                        }
                        terminal.f.resize(cols, rows);
                    }
                }
                Step::EchoAck(n) => echo = echo.max(n),
            }
        }
        if terminal.work > MAX_WORK {
            return false;
        }
        let (bell, clipboard) = (terminal.bell, terminal.clipboard);
        self.echo_ack = self.echo_ack.max(echo);
        self.kept.insert(new, frame.clone());
        if new > self.newest {
            if bell && self.rang_at.is_none_or(|at| old >= at) {
                self.bell = true;
                self.rang_at = Some(new);
            }
            if clipboard && self.copied_at.is_none_or(|at| old >= at) {
                self.copied = frame.clipboard.clone();
                self.copied_at = Some(new);
            }
            self.newest = new;
            self.latest = frame;
        }
        self.limit();
        true
    }

    fn throwaway(&mut self, below: u64) {
        let newest = self.newest;
        self.kept.retain(|n, _| *n >= below || *n == newest);
    }

    fn newest(&self) -> u64 {
        self.newest
    }

    fn echo_ack(&self) -> u64 {
        self.echo_ack
    }

    fn redraw(&mut self) {
        self.shown = None;
    }

    fn take_output(&mut self) -> Option<Bytes> {
        // Before the first state there is nothing of the server's to show.
        if self.newest == 0 {
            return None;
        }
        let mut out = Vec::new();
        render::difference(self.shown.as_ref(), &self.latest, &mut out);
        if std::mem::take(&mut self.bell) {
            out.push(0x07);
        }
        if let Some(copied) = self.copied.take() {
            render::clipboard(&copied.0, &copied.1, &mut out);
        }
        self.shown = Some(self.latest.clone());
        (!out.is_empty()).then(|| out.into())
    }
}

/// What the fuzz target `mosh_frame` needs of the screen. Not part of the API.
pub mod fuzzing {
    use super::{RemoteScreen, Screen};
    use crate::resilient::pb::Writer;

    pub struct FuzzScreen(Screen);

    impl Default for FuzzScreen {
        fn default() -> Self {
            FuzzScreen(Screen::new(80, 24))
        }
    }

    impl FuzzScreen {
        pub fn apply(&mut self, old: u64, new: u64, diff: &[u8]) -> bool {
            self.0.apply(old, new, diff)
        }

        pub fn throwaway(&mut self, below: u64) {
            self.0.throwaway(below);
        }

        pub fn redraw(&mut self) {
            self.0.redraw();
        }

        pub fn take_output(&mut self) -> Option<bytes::Bytes> {
            self.0.take_output()
        }

        pub fn size(&self) -> (u16, u16) {
            let f = self.0.frame();
            (f.cols, f.rows())
        }

        /// What is visible in each row of the newest state: characters, a wide one once.
        pub fn rows(&self) -> Vec<String> {
            self.0
                .frame()
                .lines
                .iter()
                .map(|line| {
                    let mut out = String::new();
                    let mut col = 0;
                    while col < line.len() {
                        let cell = &line[col];
                        if cell.wide() && col + 1 == line.len() {
                            out.push(' ');
                            break;
                        }
                        out.push(cell.c);
                        out.extend(cell.extra.iter().flat_map(|e| e.chars()));
                        col += if cell.wide() { 2 } else { 1 };
                    }
                    out
                })
                .collect()
        }
    }

    /// A server diff of one output entry, or of one resize.
    pub fn diff(output: Option<&[u8]>, size: Option<(u16, u16)>) -> Vec<u8> {
        let entry = |kind: u32, body: Vec<u8>| {
            Writer::new()
                .bytes(1, &Writer::new().bytes(kind, &body).finish())
                .finish()
        };
        let mut out = Vec::new();
        if let Some((cols, rows)) = size {
            let body = Writer::new()
                .uint(5, cols.into())
                .uint(6, rows.into())
                .finish();
            out = entry(3, body);
        }
        if let Some(bytes) = output {
            out.extend(entry(2, Writer::new().bytes(4, bytes).finish()));
        }
        out
    }
}

#[cfg(test)]
#[path = "frame_tests.rs"]
mod tests;
