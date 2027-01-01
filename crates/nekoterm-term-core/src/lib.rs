//! UI-agnostic terminal logic for NekoTerm.

pub mod close_ask;
pub mod find;
pub mod history;
pub mod mouse;
pub mod osc52;
pub mod output;
pub mod quick_select;
pub mod runs;
pub mod shell_state;
pub mod vi_mode;

#[cfg(test)]
mod colour_spec_tests {
    use alacritty_terminal::event::VoidListener;
    use alacritty_terminal::grid::Dimensions;
    use alacritty_terminal::term::{Config, Term};
    use alacritty_terminal::vte::ansi::Processor;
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

    /// The app's path, reduced: the scanner cuts the stream, the pieces go to the emulator's VT
    /// parser, and a cancelled OSC makes the caller drop that parser.
    fn feed(data: &[u8]) {
        let mut term = Term::new(Config::default(), &Dims, VoidListener);
        let mut parser: Processor = Processor::new();
        let mut scanner = StreamScanner::new("box");
        let mut off = 0;
        while off < data.len() {
            let (used, ev) = scanner.scan(&data[off..]);
            let seg = &data[off..off + used];
            match ev {
                Some(StreamEvent::Discard) => {}
                Some(StreamEvent::AbortOsc) => {
                    parser.advance(&mut term, seg);
                    parser = Processor::new();
                }
                _ => parser.advance(&mut term, seg),
            }
            off += used;
        }
    }

    /// vte 0.15 shifts right by 64 on a `#` colour of 49 or more digits: a panic when overflow
    /// checks are on (a plain `cargo test`; the release-derived test profiles have them off, where
    /// this only checks that the filtered path still runs).
    #[test]
    fn long_hash_colours_do_not_reach_the_vte_colour_parser() {
        for num in ["4;0", "10", "11", "12"] {
            for digits in [12, 48, 49, 50, 51, 80] {
                let mut data = format!("\x1b]{num};#").into_bytes();
                data.extend(std::iter::repeat_n(b'0', digits));
                data.push(0x07);
                feed(&data);
                // Split in two, so the cancel crosses a chunk boundary of the stream.
                for cut in [3, 8, 20].into_iter().filter(|&c| c < data.len()) {
                    feed(&data[..cut]);
                    feed(&data[cut..]);
                }
            }
        }
    }
}
