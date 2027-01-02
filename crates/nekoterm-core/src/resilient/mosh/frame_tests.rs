use super::*;
use crate::resilient::pb::Writer;
use alacritty_terminal::event::VoidListener;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::test::TermSize;
use alacritty_terminal::term::{Config, Term, TermMode};
use alacritty_terminal::vte::ansi::{Color as Ansi, NamedColor, Processor, Rgb};

/// A server diff from its entries.
fn output(bytes: &[u8]) -> Vec<u8> {
    entry(2, Writer::new().bytes(4, bytes).finish())
}

fn size(cols: u64, rows: u64) -> Vec<u8> {
    entry(3, Writer::new().uint(5, cols).uint(6, rows).finish())
}

fn entry(kind: u32, body: Vec<u8>) -> Vec<u8> {
    Writer::new()
        .bytes(1, &Writer::new().bytes(kind, &body).finish())
        .finish()
}

/// The emulator the app uses, without history, as a Mosh tab has it.
struct Emulator {
    term: Term<VoidListener>,
    parser: Processor,
}

#[derive(Debug, PartialEq)]
struct Seen {
    c: char,
    extra: String,
    fg: Color,
    bg: Color,
    attrs: u16,
}

fn seen_color(c: Ansi) -> Color {
    match c {
        Ansi::Named(NamedColor::Foreground | NamedColor::Background) => Color::Default,
        Ansi::Named(n) => Color::Indexed(n as u8),
        Ansi::Indexed(n) => Color::Indexed(n),
        Ansi::Spec(Rgb { r, g, b }) => Color::Rgb(r, g, b),
    }
}

impl Emulator {
    fn new(cols: usize, rows: usize) -> Emulator {
        let config = Config {
            scrolling_history: 0,
            ..Config::default()
        };
        Emulator {
            term: Term::new(config, &TermSize::new(cols, rows), VoidListener),
            parser: Processor::new(),
        }
    }

    fn feed(&mut self, bytes: &[u8]) {
        self.parser.advance(&mut self.term, bytes);
    }

    fn resize(&mut self, cols: usize, rows: usize) {
        self.term.resize(TermSize::new(cols, rows));
    }

    /// What is visible, without the halves of wide characters.
    fn cells(&self) -> Vec<Vec<Seen>> {
        let grid = self.term.grid();
        (0..grid.screen_lines())
            .map(|line| {
                (0..grid.columns())
                    .map(|col| &grid[Line(line as i32)][Column(col)])
                    .filter(|c| !c.flags.contains(Flags::WIDE_CHAR_SPACER))
                    .map(|c| {
                        let mut attrs = 0;
                        for (flag, bit) in [
                            (Flags::BOLD, attr::BOLD),
                            (Flags::DIM, attr::DIM),
                            (Flags::ITALIC, attr::ITALIC),
                            (Flags::UNDERLINE, attr::UNDERLINE),
                            (Flags::INVERSE, attr::INVERSE),
                            (Flags::HIDDEN, attr::HIDDEN),
                            (Flags::STRIKEOUT, attr::STRIKE),
                            (Flags::WIDE_CHAR, attr::WIDE),
                        ] {
                            if c.flags.contains(flag) {
                                attrs |= bit;
                            }
                        }
                        Seen {
                            c: c.c,
                            extra: c.zerowidth().into_iter().flatten().collect(),
                            fg: seen_color(c.fg),
                            bg: seen_color(c.bg),
                            attrs,
                        }
                    })
                    .collect()
            })
            .collect()
    }

    fn cursor(&self) -> (usize, usize) {
        let p = self.term.grid().cursor.point;
        (p.line.0 as usize, p.column.0)
    }

    fn text(&self) -> Vec<String> {
        self.cells()
            .iter()
            .map(|l| {
                let s: String = l.iter().map(|c| format!("{}{}", c.c, c.extra)).collect();
                s.trim_end().to_owned()
            })
            .collect()
    }
}

/// What the model says is visible, in the emulator's terms.
fn model(f: &Frame) -> Vec<Vec<Seen>> {
    f.lines
        .iter()
        .map(|line| {
            let mut out = Vec::new();
            let mut col = 0;
            while col < line.len() {
                let c = &line[col];
                let cut = c.wide() && col + 1 == line.len();
                out.push(Seen {
                    c: if cut { ' ' } else { c.c },
                    extra: c
                        .extra
                        .as_deref()
                        .filter(|_| !cut)
                        .cloned()
                        .unwrap_or_default(),
                    fg: c.style.fg,
                    bg: c.style.bg,
                    attrs: c.style.attrs & !attr::BLINK & !if cut { attr::WIDE } else { 0 },
                });
                col += if c.wide() && !cut { 2 } else { 1 };
            }
            out
        })
        .collect()
}

/// The emulator shows the model's newest state, cursor and modes included.
fn check(e: &Emulator, s: &Screen) {
    let f = s.frame();
    assert_eq!(e.cells(), model(f));
    assert_eq!(e.cursor(), (f.cursor.0.into(), f.cursor.1.into()));
    let mode = e.term.mode();
    let on = |m| f.modes & mode_bit(m).unwrap() != 0;
    for (m, flag) in [
        (25, TermMode::SHOW_CURSOR),
        (1004, TermMode::FOCUS_IN_OUT),
        (2004, TermMode::BRACKETED_PASTE),
    ] {
        assert_eq!(mode.contains(flag), on(m), "mode {m}");
    }
    // An emulator keeps one mouse mode of a kind: the highest of those that are on.
    for group in [
        &[
            (1003, TermMode::MOUSE_MOTION),
            (1002, TermMode::MOUSE_DRAG),
            (1000, TermMode::MOUSE_REPORT_CLICK),
        ][..],
        &[(1006, TermMode::SGR_MOUSE), (1005, TermMode::UTF8_MOUSE)][..],
    ] {
        let highest = group.iter().find(|(m, _)| on(*m)).map(|(m, _)| *m);
        for (m, flag) in group {
            assert_eq!(mode.contains(*flag), highest == Some(*m), "mode {m}");
        }
    }
}

/// A screen of `cols` by `rows` as the server would have made it.
fn screen(cols: u16, rows: u16) -> (Screen, Emulator) {
    let mut s = Screen::new(cols, rows);
    assert!(s.apply(0, 1, &size(cols.into(), rows.into())));
    let mut e = Emulator::new(cols.into(), rows.into());
    e.feed(&s.take_output().unwrap());
    (s, e)
}

fn step(s: &mut Screen, e: &mut Emulator, bytes: &[u8]) {
    let n = s.newest();
    assert!(s.apply(n, n + 1, &output(bytes)));
    if let Some(out) = s.take_output() {
        e.feed(&out);
    }
    check(e, s);
}

#[test]
fn nothing_is_drawn_before_the_server_said_anything() {
    let mut s = Screen::new(80, 24);
    assert_eq!(s.take_output(), None);
    s.redraw();
    assert_eq!(s.take_output(), None);
}

/// The diffs a real `mosh-server` 1.4.0 sent while a program ran in it draw what the program itself draws.
#[test]
fn recorded_diffs_of_a_real_server_match_the_program() {
    let mut s = Screen::new(80, 24);
    let mut e = Emulator::new(80, 24);
    let mut states = 0;
    for line in include_str!("testdata/mosh-1.4.0.diffs").lines() {
        let mut part = line.split(' ');
        let old = part.next().unwrap().parse().unwrap();
        let new = part.next().unwrap().parse().unwrap();
        let hex = part.next().unwrap();
        let diff: Vec<u8> = (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect();
        assert!(s.apply(old, new, &diff), "state {new}");
        if let Some(out) = s.take_output() {
            e.feed(&out);
        }
        check(&e, &s);
        states += 1;
    }
    assert!(states > 20);
    let mut reference = Emulator::new(80, 24);
    let program = include_str!("testdata/mosh-1.4.0.program").replace('\n', "\r\n");
    reference.feed(program.as_bytes());
    assert_eq!(e.text(), reference.text());
    assert_eq!(e.cursor(), reference.cursor());
}

/// What a real `mosh-client` 1.4.0 shows for these two diffs of its server (seen in a tmux pane): the wide character
/// ends up left of where the program wrote it, because of how the server counts after the last column. We show the same.
#[test]
fn a_backspace_after_the_last_column_moves_left_as_in_mosh_client() {
    let (mut s, mut e) = screen(80, 24);
    step(&mut s, &mut e, b"\x1b[?25l\x1b[24;80Hz\x08\x1b[?25h");
    step(&mut s, &mut e, "\x1b[?25l\x08漢\x08\x1b[?25h".as_bytes());
    assert_eq!(e.text()[23], format!("{}漢z", " ".repeat(77)));
    assert_eq!(e.cursor(), (23, 78));
}

struct Random(u64);

impl Random {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }

    /// Output of the kind a server sends, and a bit more.
    fn program(&mut self) -> Vec<u8> {
        let mut out = String::new();
        for _ in 0..self.below(30) {
            let (a, b) = (self.below(14), self.below(30));
            match self.below(22) {
                0..=5 => {
                    let words = [
                        "a",
                        "bc",
                        "漢",
                        "字テ",
                        "e\u{301}",
                        "漢\u{301}",
                        " ",
                        "xyzzy",
                    ];
                    for _ in 0..self.below(20) {
                        out.push_str(words[self.below(words.len() as u64) as usize]);
                    }
                }
                6 => out += &format!("\x1b[{a};{b}H"),
                7 => out += "\r\n",
                8 => out += "\n",
                9 => out += "\x08",
                10 => out += &format!("\x1b[{}J", self.below(3)),
                11 => out += &format!("\x1b[{}K", self.below(3)),
                12 => out += &format!("\x1b[{a}X"),
                13 => out += &format!("\x1b[{a};{b}r"),
                14 => {
                    let sgr = [
                        "0",
                        "1",
                        "7",
                        "4",
                        "31",
                        "44",
                        "38;5;200",
                        "48;2;1;2;3",
                        "38:2::9:8:7",
                        "95",
                        "2",
                        "3",
                        "8",
                        "9",
                        "22",
                        "27",
                    ];
                    out += &format!("\x1b[{}m", sgr[self.below(sgr.len() as u64) as usize]);
                }
                15 => out += &format!("\x1b[{}@", a),
                16 => out += &format!("\x1b[{}P", a),
                17 => {
                    out +=
                        ["\x1b[L", "\x1b[2M", "\x1b[S", "\x1b[T", "\x1bM"][self.below(5) as usize]
                }
                18 => {
                    let m = [25, 1000, 1002, 1003, 1004, 1005, 1006, 2004][self.below(8) as usize];
                    out += &format!("\x1b[?{m}{}", if self.below(2) == 0 { 'h' } else { 'l' });
                }
                19 => out += &format!("\x1b[{}G漢字", b),
                _ => out += "line\r\n",
            }
        }
        out.into_bytes()
    }
}

/// After any sequence of states, some from old bases, some resized, the emulator fed with differences shows the model,
/// and the same as one that gets a full repaint.
#[test]
fn differences_add_up_to_a_full_repaint() {
    for seed in 1..=300u64 {
        let mut r = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let cols = 2 + r.below(20) as u16;
        let rows = 2 + r.below(8) as u16;
        let (mut s, mut e) = screen(cols, rows);
        let mut states = vec![1];
        for n in 2..40 {
            let base = states[states.len() - 1 - r.below(3.min(states.len() as u64)) as usize];
            let mut diff = output(&r.program());
            if r.below(12) == 0 {
                let (c, w) = (2 + r.below(20), 2 + r.below(8));
                diff = [size(c, w), diff].concat();
            }
            assert!(s.apply(base, n, &diff), "seed {seed} state {n}");
            states.push(n);
            if r.below(4) == 0 {
                continue; // the view is busy: states merge
            }
            let (c, w) = (usize::from(s.frame().cols), usize::from(s.frame().rows()));
            if c != e.term.columns() || w != e.term.screen_lines() {
                e.resize(c, w);
                s.redraw();
            }
            if let Some(out) = s.take_output() {
                e.feed(&out);
            }
            check(&e, &s);
            let mut fresh = Emulator::new(c, w);
            let mut full = Vec::new();
            render::difference(None, s.frame(), &mut full);
            fresh.feed(&full);
            assert_eq!(e.cells(), fresh.cells(), "seed {seed} state {n}");
        }
    }
}

#[test]
fn a_resized_emulator_is_repainted_when_asked() {
    let (mut s, mut e) = screen(20, 5);
    step(&mut s, &mut e, b"one\r\ntwo\r\nthree\r\nfour\r\nfive");
    e.resize(10, 3);
    e.resize(20, 5);
    assert_ne!(e.cells(), model(s.frame()));
    assert_eq!(s.take_output(), None);
    s.redraw();
    e.feed(&s.take_output().unwrap());
    check(&e, &s);
}

#[test]
fn an_emulator_that_is_still_larger_or_smaller_does_not_scroll() {
    let (mut s, _) = screen(20, 5);
    assert!(s.apply(1, 2, &output(b"top\x1b[5;20Hz")));
    let mut small = Emulator::new(8, 3);
    small.feed(&s.take_output().unwrap());
    assert_eq!(small.text()[0], "top");
    let mut large = Emulator::new(30, 8);
    large.feed(b"\x1b[8;1Hleft over");
    s.redraw();
    large.feed(&s.take_output().unwrap());
    assert_eq!(large.text()[0], "top");
    assert_eq!(large.text()[7], "");
}

#[test]
fn a_diff_builds_on_the_state_it_names() {
    let (mut s, mut e) = screen(20, 3);
    step(&mut s, &mut e, b"ab");
    // From state 1, not from the newest: the cursor and the text are those of state 1.
    assert!(s.apply(1, 3, &output(b"cd")));
    e.feed(&s.take_output().unwrap());
    assert_eq!(e.text()[0], "cd");
    assert_eq!(s.newest(), 3);
    // A base that is not held changes nothing, nor does a state that goes backwards.
    assert!(!s.apply(99, 100, &output(b"x")));
    assert!(!s.apply(3, 3, &output(b"x")));
    assert_eq!(s.newest(), 3);
    assert_eq!(s.take_output(), None);
    // A state already held is acknowledged again and not drawn again.
    assert!(s.apply(1, 2, &output(b"zz")));
    assert_eq!(s.take_output(), None);
    s.throwaway(3);
    assert!(!s.apply(1, 4, &output(b"x")));
    assert!(!s.apply(2, 4, &output(b"x")));
    assert!(s.apply(3, 4, &output(b"x")));
    // The number that ends the session comes with the program's last words, and is drawn like any other.
    assert!(s.apply(3, u64::MAX, &output(b"bye")));
    e.feed(&s.take_output().unwrap());
    assert_eq!(e.text()[0], "cdbye");
}

#[test]
fn a_late_older_state_is_kept_but_not_shown() {
    let (mut s, mut e) = screen(20, 3);
    assert!(s.apply(1, 5, &output(b"five")));
    e.feed(&s.take_output().unwrap());
    assert!(s.apply(1, 3, &output(b"three\x07")));
    assert_eq!(s.take_output(), None);
    assert_eq!(s.newest(), 5);
    assert!(s.apply(3, 6, &output(b"!")));
    e.feed(&s.take_output().unwrap());
    assert_eq!(e.text()[0], "three!");
}

#[test]
fn a_malformed_diff_changes_nothing() {
    let (mut s, mut e) = screen(20, 3);
    step(&mut s, &mut e, b"ab");
    let mut cut = output(b"cd");
    cut.pop();
    for diff in [cut, size(0, 3), size(3, 0), vec![0xff; 9]] {
        assert!(!s.apply(2, 3, &diff));
    }
    assert_eq!(s.newest(), 2);
    assert_eq!(s.take_output(), None);
    assert!(s.apply(2, 3, &[]));
}

#[test]
fn the_echo_acknowledgement_only_grows() {
    let mut s = Screen::new(80, 24);
    let ack = |n| entry(7, Writer::new().uint(8, n).finish());
    assert!(s.apply(0, 1, &ack(7)));
    assert!(s.apply(1, 2, &ack(3)));
    assert_eq!(s.echo_ack(), 7);
}

fn drawn(s: &mut Screen) -> String {
    String::from_utf8(s.take_output().map(|b| b.to_vec()).unwrap_or_default()).unwrap()
}

#[test]
fn the_bell_rings_once_for_states_that_repeat_it() {
    let (mut s, _) = screen(20, 3);
    assert!(s.apply(1, 2, &output(b"\x07")));
    assert!(drawn(&mut s).ends_with('\x07'));
    // The server did not hear of state 2 yet and sends the same change from state 1, as state 3.
    assert!(s.apply(1, 3, &output(b"\x07")));
    assert!(!drawn(&mut s).contains('\x07'));
    // From a state that has the bell, a new one rings.
    assert!(s.apply(2, 4, &output(b"\x07")));
    assert!(drawn(&mut s).ends_with('\x07'));
}

#[test]
fn a_clipboard_is_passed_on_once_and_checked() {
    let (mut s, _) = screen(20, 3);
    let copy = b"\x1b]52;c;aGVsbG8=\x07";
    assert!(s.apply(1, 2, &output(copy)));
    assert!(drawn(&mut s).ends_with("\x1b]52;c;aGVsbG8=\x07"));
    assert!(s.apply(1, 3, &output(copy)));
    assert!(!drawn(&mut s).contains("]52"));
    assert!(s.apply(3, 4, &output(b"\x1b]52;c;?\x07")));
    assert!(drawn(&mut s).ends_with("\x1b]52;c;?\x07"));
    let big = format!("\x1b]52;c;{}\x07", "A".repeat(MAX_CLIPBOARD + 1));
    for bad in [
        &b"\x1b]52;c;not base64!\x07"[..],
        b"\x1b]52;z;aGVsbG8=\x07",
        big.as_bytes(),
    ] {
        let n = s.newest();
        assert!(s.apply(n, n + 1, &output(bad)));
        assert!(!drawn(&mut s).contains("]52"));
    }
    // A large one arrives whole.
    let long = "A".repeat(100_000);
    let n = s.newest();
    assert!(s.apply(
        n,
        n + 1,
        &output(format!("\x1b]52;c;{long}\x07").as_bytes())
    ));
    assert!(drawn(&mut s).contains(&long));
}

#[test]
fn only_what_the_writer_makes_reaches_the_emulator() {
    let (mut s, _) = screen(40, 3);
    let hostile = b"\x1b]0;a;b\x1b\\\x1b]8;;http://x\x07\x1bP+q\x1b\\\x1b[c\x1b[6n\x05\x0e\x1b(0\x1b[?1049h\x1b[?47h\x1b[!p\x1bcq\x7f";
    assert!(s.apply(1, 2, &output(hostile)));
    let out = drawn(&mut s);
    for bad in [
        "\x1b]8", "\x1bP", "[c", "6n", "\x05", "\x0e", "(0", "1049", "?47", "!p", "\x1bc", "\x7f",
    ] {
        assert!(!out.contains(bad), "{bad:?} in {out:?}");
    }
    assert!(out.contains("\x1b]2;a;b\x07"), "{out:?}");
    // A title cannot carry a sequence out, and has a limit.
    let title = format!("\x1b]0;{}\u{9c}\u{85}t\x07", "é".repeat(2000));
    assert!(s.apply(2, 3, &output(title.as_bytes())));
    assert!(s.frame().title.len() <= MAX_TITLE);
    assert!(!s.frame().title.chars().any(char::is_control));
}

#[test]
fn sizes_and_combining_characters_are_bounded() {
    let mut s = Screen::new(80, 24);
    assert!(s.apply(0, 1, &size(100_000, 100_000)));
    assert_eq!((s.frame().cols, s.frame().rows()), (1000, 300));
    assert!(s.apply(1, 2, &size(1, 100_000)));
    assert_eq!((s.frame().cols, s.frame().rows()), (1, 1000));
    // A wide character has no room at all on one column.
    assert!(s.apply(2, 3, &output("漢a".as_bytes())));
    assert_eq!(s.frame().lines[0][0].c, 'a');
    let marks = "\u{301}".repeat(50);
    assert!(s.apply(3, 4, &output(marks.as_bytes())));
    let extra = s.frame().lines[0][0].extra.clone().unwrap();
    assert_eq!(extra.chars().count(), MAX_COMBINING);
}

#[test]
fn a_diff_that_would_work_for_ever_is_refused() {
    let mut s = Screen::new(80, 24);
    assert!(s.apply(0, 1, &size(1000, 300)));
    let scroll = b"\x1b[300S".repeat(200_000);
    let started = std::time::Instant::now();
    assert!(!s.apply(1, 2, &output(&scroll)));
    let fill = b"\x1b[H\x1b[2Jx".repeat(200_000);
    assert!(!s.apply(1, 2, &output(&fill)));
    assert!(started.elapsed() < std::time::Duration::from_secs(20));
    assert_eq!(s.newest(), 1);
}

#[test]
fn kept_states_are_limited_and_the_oldest_and_newest_stay() {
    let mut s = Screen::new(80, 24);
    assert!(s.apply(0, 1, &size(1000, 300)));
    s.throwaway(1);
    // Every state paints the whole screen, so no rows are shared.
    for n in 2..60u64 {
        let paint = format!("\x1b[H\x1b[{}m\x1b[2J{}", 31 + n % 7, "x\r\n".repeat(299));
        assert!(s.apply(n - 1, n, &output(paint.as_bytes())), "{n}");
        assert!(s.memory() <= MAX_BYTES + 3 * 1000 * 300 * std::mem::size_of::<Cell>());
        assert!(s.kept.len() <= MAX_FRAMES);
    }
    assert!(s.kept.contains_key(&1) && s.kept.contains_key(&59));
    assert!(s.apply(1, 60, &output(b"from the oldest")));

    let mut s = Screen::new(80, 24);
    for n in 1..100u64 {
        assert!(s.apply(n - 1, n, &output(b".")));
    }
    assert_eq!(s.kept.len(), MAX_FRAMES);
    assert!(s.kept.contains_key(&0) && s.kept.contains_key(&99));
}

#[test]
fn repeated_identical_osc52_emits_each_time_and_extra_combining_memory_is_counted() {
    let mut s = Screen::new(20, 3);
    assert!(s.apply(0, 1, &output(b"\x1b]52;c;?\x07")));
    let first = String::from_utf8_lossy(&s.take_output().unwrap()).into_owned();
    assert!(first.contains("\x1b]52;c;?\x07"), "{first:?}");

    // A second identical OSC 52 query on a newer base must still emit (not be suppressed).
    assert!(s.apply(1, 2, &output(b"\x1b]52;c;?\x07")));
    let second = String::from_utf8_lossy(&s.take_output().unwrap()).into_owned();
    assert!(second.contains("\x1b]52;c;?\x07"), "{second:?}");

    // A diff from an older base (before state 2) repeating the same OSC 52 must NOT emit twice.
    assert!(s.apply(1, 3, &output(b"\x1b]52;c;?\x07")));
    assert!(s.take_output().is_none());

    // Combining characters allocate `Cell::extra`, which `memory()` must account for.
    let base_mem = s.memory();
    let combined = format!("a{}", "\u{301}".repeat(MAX_COMBINING));
    assert!(s.apply(3, 4, &output(combined.as_bytes())));
    assert!(
        s.memory() > base_mem,
        "Cell::extra heap allocations must be counted in Screen::memory()"
    );
}
