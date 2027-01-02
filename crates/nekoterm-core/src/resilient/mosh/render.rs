//! Writes what takes the emulator from one [`Frame`] to another.
//!
//! Only characters of the model (never a control character), colours, cursor positions, the listed modes, a title
//! without control characters and a checked OSC 52 can come out of here. A row that differs is erased and written
//! whole, so that no half of a wide character survives in the emulator.

use super::frame::{BRACKETED_PASTE, Cell, Color, Frame, MODES, Style, attr, mode_bit};
use std::io::Write;

fn push(out: &mut Vec<u8>, args: std::fmt::Arguments<'_>) {
    // Writing to a Vec cannot fail.
    let _ = out.write_fmt(args);
}

fn goto(out: &mut Vec<u8>, row: u16, col: u16) {
    push(out, format_args!("\x1b[{};{}H", row + 1, col + 1));
}

fn color(out: &mut Vec<u8>, base: u8, c: Color) {
    match c {
        Color::Default => {}
        Color::Indexed(n) if n < 8 => push(out, format_args!(";{}", base + n)),
        Color::Indexed(n) if n < 16 => push(out, format_args!(";{}", base + 60 + n - 8)),
        Color::Indexed(n) => push(out, format_args!(";{};5;{n}", base + 8)),
        Color::Rgb(r, g, b) => push(out, format_args!(";{};2;{r};{g};{b}", base + 8)),
    }
}

fn sgr(out: &mut Vec<u8>, style: Style) {
    out.extend_from_slice(b"\x1b[0");
    for (bit, code) in [
        (attr::BOLD, 1),
        (attr::DIM, 2),
        (attr::ITALIC, 3),
        (attr::UNDERLINE, 4),
        (attr::BLINK, 5),
        (attr::INVERSE, 7),
        (attr::HIDDEN, 8),
        (attr::STRIKE, 9),
    ] {
        if style.attrs & bit != 0 {
            push(out, format_args!(";{code}"));
        }
    }
    color(out, 30, style.fg);
    color(out, 40, style.bg);
    out.push(b'm');
}

fn ch(out: &mut Vec<u8>, c: char) {
    let mut buf = [0; 4];
    out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
}

/// Row `row`, from scratch.
fn row(out: &mut Vec<u8>, row: u16, cells: &[Cell]) {
    goto(out, row, 0);
    out.extend_from_slice(b"\x1b[0m\x1b[2K");
    let end = cells
        .iter()
        .rposition(|c| !c.is_default_blank())
        .map_or(0, |i| i + 1);
    let mut style = Style::default();
    let mut col = 0;
    while col < end {
        let cell = &cells[col];
        // A wide character that was cut by a resize has no room left.
        let cut = cell.wide() && col + 1 == cells.len();
        let want = Style {
            attrs: cell.style.attrs & !attr::WIDE,
            ..cell.style
        };
        if want != style {
            sgr(out, want);
            style = want;
        }
        if cut {
            out.push(b' ');
            col += 1;
            continue;
        }
        ch(out, cell.c);
        if let Some(extra) = &cell.extra {
            out.extend_from_slice(extra.as_bytes());
        }
        col += if cell.wide() { 2 } else { 1 };
    }
    if style != Style::default() {
        out.extend_from_slice(b"\x1b[0m");
    }
}

fn mode(out: &mut Vec<u8>, m: u16, on: bool) {
    let c = if on { 'h' } else { 'l' };
    push(out, format_args!("\x1b[?{m}{c}"));
}

/// The mouse modes: an emulator keeps only one of each kind, so they are set again as a whole.
const MOUSE: [u16; 7] = [1000, 1001, 1002, 1003, 1005, 1006, 1015];

fn modes(out: &mut Vec<u8>, was: Option<u16>, now: u16) {
    let on = |bits: u16, m: u16| mode_bit(m).is_some_and(|b| bits & b != 0);
    let changed = |m: u16| was.is_none_or(|w| on(w, m) != on(now, m));
    if MOUSE.iter().any(|m| changed(*m)) {
        for m in MOUSE {
            mode(out, m, false);
        }
        for m in MOUSE.iter().filter(|m| on(now, **m)) {
            mode(out, *m, true);
        }
    }
    for m in MODES.into_iter().chain([BRACKETED_PASTE]) {
        if !MOUSE.contains(&m) && changed(m) {
            mode(out, m, on(now, m));
        }
    }
}

/// What takes an emulator showing `from` to `to`. `from` is `None` when what it shows is not known.
pub(super) fn difference(from: Option<&Frame>, to: &Frame, out: &mut Vec<u8>) {
    // A different size: nothing on the emulator can be counted on.
    let from = from.filter(|f| f.cols == to.cols && f.lines.len() == to.lines.len());
    let start = out.len();
    // No autowrap while painting: an emulator that is smaller for a moment must not scroll.
    out.extend_from_slice(b"\x1b[?7l");
    let head = out.len();
    if from.is_none() {
        out.extend_from_slice(b"\x1b[?6l\x1b[4l\x1b[r\x1b[0m\x1b[H\x1b[2J");
    }
    for (i, line) in to.lines.iter().enumerate() {
        let same = match from {
            Some(f) => std::sync::Arc::ptr_eq(&f.lines[i], line) || f.lines[i] == *line,
            // The screen was just cleared.
            None => line.iter().all(Cell::is_default_blank),
        };
        if !same {
            row(out, i as u16, line);
        }
    }
    let painted = out.len() > head;
    if painted {
        out.extend_from_slice(b"\x1b[?7h");
    } else {
        out.truncate(start);
    }
    modes(out, from.map(|f| f.modes), to.modes);
    let title_changed = match from {
        Some(f) => f.title != to.title,
        None => !to.title.is_empty(),
    };
    if title_changed {
        push(out, format_args!("\x1b]2;{}\x07", to.title));
    }
    if painted || from.is_none_or(|f| f.cursor != to.cursor) {
        goto(out, to.cursor.0, to.cursor.1);
    }
}

pub(super) fn clipboard(selection: &str, data: &str, out: &mut Vec<u8>) {
    push(out, format_args!("\x1b]52;{selection};{data}\x07"));
}
