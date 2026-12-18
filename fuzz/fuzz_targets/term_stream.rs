//! The path terminal output takes in the app: [`StreamScanner`] cuts the stream at shell and
//! graphics sequences, the pieces go to the (patched) alacritty_terminal VT processor, decoded
//! images go to a [`GraphicsStore`]. The first byte picks the chunking. Checked: no panic, no hang,
//! the scanner always makes progress, and memory stays under the libFuzzer rss limit (a sequence
//! that never ends must not make the scanner or emulator hold unbounded data).

#![no_main]

use alacritty_terminal::event::VoidListener;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::term::{Config, Term};
use alacritty_terminal::vte::ansi::Processor;
use libfuzzer_sys::fuzz_target;
use nekoterm_core::terminal::graphics::{
    GraphicsEvent, GraphicsStore, PlacementCursor, decode_prepared_graphics,
};
use nekoterm_core::terminal::{StreamEvent, StreamScanner};

struct Dims;
impl Dimensions for Dims {
    fn total_lines(&self) -> usize {
        24
    }
    fn screen_lines(&self) -> usize {
        24
    }
    fn columns(&self) -> usize {
        80
    }
}

fuzz_target!(|data: &[u8]| {
    let Some((&mode, rest)) = data.split_first() else {
        return;
    };
    let chunk = match mode % 4 {
        0 => 1,
        1 => 1 + usize::from(mode >> 2) % 16,
        2 => 1 + usize::from(mode >> 2) * 37,
        _ => rest.len().max(1),
    };
    let mut term = Term::new(Config::default(), &Dims, VoidListener);
    let mut parser: Processor = Processor::new();
    let mut scanner = StreamScanner::new("fuzzhost");
    let mut store = GraphicsStore::new();
    for part in rest.chunks(chunk) {
        let mut off = 0;
        while off < part.len() {
            let (used, ev) = scanner.scan(&part[off..]);
            assert!(
                used > 0 && used <= part.len() - off,
                "scanner made no progress"
            );
            let seg = &part[off..off + used];
            match ev {
                Some(StreamEvent::Discard) => {}
                Some(StreamEvent::AbortOsc) => {
                    parser.advance(&mut term, seg);
                    parser = Processor::new();
                }
                Some(StreamEvent::Graphics(g)) => {
                    parser.advance(&mut term, seg);
                    if let Some(p) = decode_prepared_graphics(g.clone()) {
                        let cur = PlacementCursor {
                            line_id: 0,
                            screen_top_line: 0,
                            col: 0,
                            screen_cols: 80,
                            screen_rows: 24,
                            cell_w_px: 8,
                            cell_h_px: 16,
                            alt_screen: false,
                        };
                        let _ = store.apply_prepared(p, cur);
                    } else if let GraphicsEvent::Kitty(cmd) = g {
                        let _ = store.assemble_kitty_chunk(cmd);
                    }
                }
                _ => parser.advance(&mut term, seg),
            }
            off += used;
        }
    }
});
