//! The screen a mosh-server describes: diffs applied to kept states, then the writer that draws them into the emulator.
//! Checked: no panic, and the emulator shows what the model says.
//!
//! The input is a list of steps, `op ‖ length ‖ bytes`: output from some recent state, a diff taken as it is, a resize,
//! or the moment the view draws.

#![no_main]

use alacritty_terminal::event::VoidListener;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::test::TermSize;
use alacritty_terminal::term::{Config, Term};
use alacritty_terminal::vte::ansi::Processor;
use libfuzzer_sys::fuzz_target;
use nekoterm_core::resilient::mosh::fuzzing::{FuzzScreen, diff};

fn rows(term: &Term<VoidListener>) -> Vec<String> {
    let grid = term.grid();
    (0..grid.screen_lines())
        .map(|line| {
            let mut out = String::new();
            for col in 0..grid.columns() {
                let cell = &grid[Line(line as i32)][Column(col)];
                if !cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                    out.push(cell.c);
                    out.extend(cell.zerowidth().into_iter().flatten());
                }
            }
            out
        })
        .collect()
}

fuzz_target!(|data: &[u8]| {
    let mut screen = FuzzScreen::default();
    let config = Config {
        scrolling_history: 0,
        ..Config::default()
    };
    let mut term = Term::new(config, &TermSize::new(80, 24), VoidListener);
    let mut parser: Processor = Processor::new();
    let mut states = vec![0u64];
    let mut rest = data;
    // Each draw compares the whole screen.
    let mut draws = 0;
    for n in 1..200u64 {
        let Some((&[op, len], tail)) = rest.split_first_chunk::<2>() else {
            break;
        };
        let (bytes, tail) = tail.split_at(tail.len().min(len.into()));
        rest = tail;
        let base = states[states.len() - 1 - usize::from(op >> 2) % states.len().min(4)];
        let step = match op & 3 {
            0 => diff(Some(bytes), None),
            1 => bytes.to_vec(),
            2 => {
                let size = |i: usize| u16::from(bytes.get(i).copied().unwrap_or(2));
                diff(None, Some((size(0).max(1), size(1).max(1))))
            }
            _ => {
                draws += 1;
                if draws > 20 {
                    break;
                }
                let (cols, lines) = screen.size();
                let (cols, lines) = (usize::from(cols), usize::from(lines));
                // The emulator cannot be narrower than a wide character.
                if cols < 2 {
                    continue;
                }
                if cols != term.columns() || lines != term.screen_lines() {
                    term.resize(TermSize::new(cols, lines));
                    screen.redraw();
                }
                if let Some(out) = screen.take_output() {
                    parser.advance(&mut term, &out);
                    assert_eq!(rows(&term), screen.rows());
                }
                continue;
            }
        };
        if screen.apply(base, n, &step) {
            states.push(n);
        }
    }
});
