//! Finds the three operating-system commands shell integration needs in the byte stream of a
//! terminal, without changing the stream: OSC 7 and OSC 9;9 (working directory) and OSC 133
//! (prompt and command marks). The emulator ignores them (it has no use for them), so the caller
//! feeds the bytes to the emulator as usual, in pieces that end exactly after each sequence found
//! here; at that point the emulator's cursor is where the program was when it sent the sequence.
//!
//! The scanner keeps its state between calls (a sequence can be split over reads). It looks at
//! every byte only inside an OSC; elsewhere it jumps from one ESC to the next. A sequence that is
//! not one of these three is skipped without being collected; a collected one is bounded.

use super::cwd::{WorkingDir, parse_osc7, parse_osc9_9};
use super::marks::MarkKind;
use super::osc_notify::{Osc99State, parse_osc9, parse_osc777_notify};

/// Most bytes of an OSC's text that are collected. The longest meaningful one is a path of
/// [`super::cwd::MAX_PATH_BYTES`] bytes, escaped (three bytes each), with a host in front.
pub const MAX_OSC_BYTES: usize = 3 * super::cwd::MAX_PATH_BYTES + 512;

/// What was found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShellEvent {
    /// The program reported its working directory.
    Cwd(WorkingDir),
    /// A prompt or command mark; `exit` is the status of a command end (D).
    Mark { kind: MarkKind, exit: Option<i32> },
    /// A terminal notification (`OSC 9`, `OSC 777;notify`, or `OSC 99`).
    Notification { title: String, body: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// Outside any escape sequence.
    Ground,
    /// After ESC.
    Esc,
    /// Inside an OSC whose text is being collected (it can still turn out to be one we ignore).
    Osc,
    /// ESC seen inside a collected OSC (the first half of the string terminator).
    OscEsc,
    /// Inside an OSC that is not ours or too long: skipped to its end.
    Skip,
    /// ESC seen inside a skipped OSC.
    SkipEsc,
}

pub struct OscScanner {
    state: State,
    buf: Vec<u8>,
    local_host: String,
    osc99: Osc99State,
}

impl OscScanner {
    /// `local_host` is this machine's name (an OSC 7 for any other host is a remote path).
    pub fn new(local_host: impl Into<String>) -> OscScanner {
        OscScanner {
            state: State::Ground,
            buf: Vec::new(),
            local_host: local_host.into(),
            osc99: Osc99State::default(),
        }
    }

    /// Scan `data` from its start up to the end of the first sequence of interest. Returns how
    /// many bytes were looked at (the caller feeds exactly those to the emulator next, then calls
    /// again with the rest) and the event, if there was one. Without an event it looked at all of
    /// `data`.
    pub fn scan(&mut self, data: &[u8]) -> (usize, Option<ShellEvent>) {
        let mut i = 0;
        while i < data.len() {
            match self.state {
                State::Ground => match memchr::memchr(0x1b, &data[i..]) {
                    None => return (data.len(), None),
                    Some(off) => {
                        i += off + 1;
                        self.state = State::Esc;
                    }
                },
                State::Esc => {
                    match data[i] {
                        b']' => {
                            self.buf.clear();
                            self.state = State::Osc;
                        }
                        0x1b => {}
                        _ => self.state = State::Ground,
                    }
                    i += 1;
                }
                State::Skip => match memchr::memchr2(0x07, 0x1b, &data[i..]) {
                    None => return (data.len(), None),
                    Some(off) => {
                        let b = data[i + off];
                        i += off + 1;
                        self.state = if b == 0x07 {
                            State::Ground
                        } else {
                            State::SkipEsc
                        };
                    }
                },
                State::Osc => {
                    let b = data[i];
                    i += 1;
                    match b {
                        0x07 => {
                            if let Some(ev) = self.finish() {
                                return (i, Some(ev));
                            }
                            self.state = State::Ground;
                        }
                        0x1b => self.state = State::OscEsc,
                        // CAN and SUB cancel the sequence.
                        0x18 | 0x1a => self.state = State::Ground,
                        _ => self.collect(b),
                    }
                }
                State::OscEsc | State::SkipEsc => {
                    if data[i] == b'\\' {
                        let collecting = self.state == State::OscEsc;
                        i += 1;
                        if collecting && let Some(ev) = self.finish() {
                            return (i, Some(ev));
                        }
                        self.state = State::Ground;
                    } else {
                        // ESC followed by something else ends the string and starts a new
                        // sequence: look at this byte again as the byte after ESC.
                        self.state = State::Esc;
                    }
                }
            }
        }
        (data.len(), None)
    }

    fn collect(&mut self, b: u8) {
        if self.buf.len() >= MAX_OSC_BYTES {
            self.buf.clear();
            self.state = State::Skip;
            return;
        }
        self.buf.push(b);
        if self.buf.len() <= 4 && !could_be_ours(&self.buf) {
            self.buf.clear();
            self.state = State::Skip;
        }
    }

    /// The collected text is complete: parse it. The state goes back to ground.
    fn finish(&mut self) -> Option<ShellEvent> {
        self.state = State::Ground;
        let ev = parse(&self.buf, &self.local_host, &mut self.osc99);
        self.buf.clear();
        ev
    }
}

/// Is `buf` the start of one of the tracked OSC commands (or all of one)?
fn could_be_ours(buf: &[u8]) -> bool {
    const PREFIXES: [&[u8]; 5] = [b"7;", b"9;", b"133;", b"777;notify;", b"99;"];
    PREFIXES.iter().any(|p| {
        if buf.len() <= p.len() {
            p.starts_with(buf)
        } else {
            buf.starts_with(p)
        }
    })
}

/// Parse a collected shell-integration or notification OSC payload (`7;...`, `9;...`, `777;notify;...`, `99;...`, or `133;...`).
pub(crate) fn parse(text: &[u8], local_host: &str, osc99: &mut Osc99State) -> Option<ShellEvent> {
    if let Some(rest) = text.strip_prefix(b"7;") {
        return parse_osc7(rest, local_host).map(ShellEvent::Cwd);
    }
    if let Some(rest) = text.strip_prefix(b"9;9;") {
        return parse_osc9_9(rest).map(ShellEvent::Cwd);
    }
    if let Some(rest) = text.strip_prefix(b"9;") {
        // ConEmu / Windows Terminal progress (`9;4;...`) and bare `9;9` are not notifications.
        return parse_osc9(rest).map(|n| ShellEvent::Notification {
            title: n.title,
            body: n.body,
        });
    }
    if let Some(rest) = text.strip_prefix(b"777;notify;") {
        return parse_osc777_notify(rest).map(|n| ShellEvent::Notification {
            title: n.title,
            body: n.body,
        });
    }
    if let Some(rest) = text.strip_prefix(b"99;") {
        return osc99.feed(rest).map(|n| ShellEvent::Notification {
            title: n.title,
            body: n.body,
        });
    }
    let rest = text.strip_prefix(b"133;")?;
    let (&letter, params) = rest.split_first()?;
    let kind = match letter {
        b'A' => MarkKind::PromptStart,
        b'B' => MarkKind::CommandStart,
        b'C' => MarkKind::OutputStart,
        b'D' => MarkKind::CommandEnd,
        _ => return None,
    };
    // "A;key=value" and "D;0;key=value": the letter is followed by nothing or by ';'.
    let params = match params.first() {
        None => &[][..],
        Some(b';') => &params[1..],
        Some(_) => return None,
    };
    let exit = if kind == MarkKind::CommandEnd {
        parse_exit(params)
    } else {
        None
    };
    Some(ShellEvent::Mark { kind, exit })
}

/// The first parameter of a command end, a decimal exit status.
fn parse_exit(params: &[u8]) -> Option<i32> {
    let first = params.split(|&b| b == b';').next()?;
    if first.is_empty() || first.len() > 11 {
        return None;
    }
    std::str::from_utf8(first).ok()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Everything found in `chunks`, with the bytes each stop consumed.
    fn run(chunks: &[&[u8]]) -> Vec<ShellEvent> {
        let mut s = OscScanner::new("box");
        let mut out = Vec::new();
        for c in chunks {
            let mut rest = *c;
            let mut fed = 0;
            while !rest.is_empty() {
                let (n, ev) = s.scan(rest);
                assert!(n > 0 && n <= rest.len());
                fed += n;
                rest = &rest[n..];
                out.extend(ev);
            }
            assert_eq!(fed, c.len(), "every byte is consumed exactly once");
        }
        out
    }

    fn mark(kind: MarkKind, exit: Option<i32>) -> ShellEvent {
        ShellEvent::Mark { kind, exit }
    }

    #[test]
    fn the_four_marks() {
        let ev =
            run(&[b"\x1b]133;A\x07$ \x1b]133;B\x07ls\r\n\x1b]133;C\x07out\r\n\x1b]133;D;3\x07"]);
        assert_eq!(
            ev,
            vec![
                mark(MarkKind::PromptStart, None),
                mark(MarkKind::CommandStart, None),
                mark(MarkKind::OutputStart, None),
                mark(MarkKind::CommandEnd, Some(3)),
            ]
        );
    }

    #[test]
    fn stops_right_after_the_terminator() {
        let mut s = OscScanner::new("box");
        let data = b"abc\x1b]133;A\x07def";
        let (n, ev) = s.scan(data);
        assert_eq!(&data[..n], b"abc\x1b]133;A\x07");
        assert_eq!(ev, Some(mark(MarkKind::PromptStart, None)));
        let (n2, ev2) = s.scan(&data[n..]);
        assert_eq!((n2, ev2), (3, None));
    }

    #[test]
    fn string_terminator_form() {
        let ev = run(&[b"\x1b]133;D;0\x1b\\x"]);
        assert_eq!(ev, vec![mark(MarkKind::CommandEnd, Some(0))]);
    }

    #[test]
    fn a_sequence_split_over_reads_is_found() {
        let whole: &[u8] = b"xx\x1b]133;D;12\x07yy";
        for cut in 1..whole.len() {
            let ev = run(&[&whole[..cut], &whole[cut..]]);
            assert_eq!(
                ev,
                vec![mark(MarkKind::CommandEnd, Some(12))],
                "cut at {cut}"
            );
        }
        // Split between ESC and the backslash.
        let ev = run(&[b"\x1b]133;A\x1b", b"\\"]);
        assert_eq!(ev, vec![mark(MarkKind::PromptStart, None)]);
    }

    #[test]
    fn directory_reports() {
        let ev = run(&[b"\x1b]7;file://box/home/u\x07\x1b]9;9;/tmp/x\x07"]);
        assert_eq!(
            ev,
            vec![
                ShellEvent::Cwd(WorkingDir::local("/home/u")),
                ShellEvent::Cwd(WorkingDir::local("/tmp/x")),
            ]
        );
        let ev = run(&[b"\x1b]7;file://other/srv\x07"]);
        assert_eq!(
            ev,
            vec![ShellEvent::Cwd(WorkingDir {
                host: Some("other".into()),
                path: "/srv".into(),
                altered: false
            })]
        );
    }

    #[test]
    fn extra_parameters_and_unknown_letters() {
        assert_eq!(
            run(&[b"\x1b]133;A;cl=m;aid=1\x07"]),
            vec![mark(MarkKind::PromptStart, None)]
        );
        assert_eq!(
            run(&[b"\x1b]133;D;7;err=x\x07"]),
            vec![mark(MarkKind::CommandEnd, Some(7))]
        );
        assert_eq!(
            run(&[b"\x1b]133;D\x07"]),
            vec![mark(MarkKind::CommandEnd, None)]
        );
        assert_eq!(
            run(&[b"\x1b]133;D;abc\x07"]),
            vec![mark(MarkKind::CommandEnd, None)],
            "an exit status that is not a number is unknown"
        );
        assert!(run(&[b"\x1b]133;P;k=v\x07\x1b]133;Ax\x07\x1b]133;\x07"]).is_empty());
        assert_eq!(
            run(&[b"\x1b]133;D;-1\x07"]),
            vec![mark(MarkKind::CommandEnd, Some(-1))]
        );
    }

    #[test]
    fn other_sequences_are_ignored_and_do_not_confuse_the_scanner() {
        let ev =
            run(&[b"\x1b[31mred\x1b[0m\x1b]0;title\x07\x1b]8;;http://x\x1b\\link\x1b]133;A\x07"]);
        assert_eq!(ev, vec![mark(MarkKind::PromptStart, None)]);
        // OSC 13 and OSC 1337 are not OSC 133.
        assert!(run(&[b"\x1b]13;A\x07\x1b]1337;A\x07\x1b]1330;A\x07"]).is_empty());
    }

    #[test]
    fn an_unterminated_or_cancelled_sequence_is_dropped() {
        assert!(run(&[b"\x1b]133;A\x18\x1b]133;B"]).is_empty());
        // ESC inside an OSC followed by something else ends it, and that starts a new sequence.
        let ev = run(&[b"\x1b]7;file:///a\x1b]133;C\x07"]);
        assert_eq!(ev, vec![mark(MarkKind::OutputStart, None)]);
        // A second ESC in a row.
        let ev = run(&[b"\x1b\x1b]133;A\x07"]);
        assert_eq!(ev, vec![mark(MarkKind::PromptStart, None)]);
    }

    #[test]
    fn a_huge_sequence_is_bounded_and_skipped() {
        let mut big = b"\x1b]7;file:///".to_vec();
        big.extend(std::iter::repeat_n(b'a', 1 << 20));
        big.extend_from_slice(b"\x07\x1b]133;A\x07");
        let mut s = OscScanner::new("box");
        let (n, ev) = s.scan(&big);
        // The oversized report gives no event; the mark after it is still found.
        assert_eq!(ev, Some(mark(MarkKind::PromptStart, None)));
        assert_eq!(n, big.len());
        assert!(
            s.buf.capacity() <= 2 * MAX_OSC_BYTES + 64,
            "the buffer stays bounded"
        );
    }

    #[test]
    fn hostile_text_in_a_path_is_only_data() {
        let ev = run(&[b"\x1b]7;file://evil/$(touch /tmp/x)\x07"]);
        // A space is allowed in the text; nothing is run, and the path is plain text.
        assert!(matches!(
            ev.as_slice(),
            [ShellEvent::Cwd(w)] if w.path == "/$(touch /tmp/x)" && w.host.as_deref() == Some("evil")
        ));
    }

    #[test]
    fn plain_output_has_no_events_and_is_consumed_whole() {
        let mut s = OscScanner::new("box");
        let data = vec![b'x'; 100_000];
        assert_eq!(s.scan(&data), (100_000, None));
    }

    #[test]
    fn notification_sequences_and_osc9_disambiguation() {
        // OSC 9;9; is CWD, OSC 9;4; is ConEmu progress (ignored), OSC 9;<msg> is notification.
        let ev = run(&[b"\x1b]9;9;/tmp/work\x07\x1b]9;4;1;50\x07\x1b]9;4;0\x07\x1b]9;Done!\x07"]);
        assert_eq!(
            ev,
            vec![
                ShellEvent::Cwd(WorkingDir::local("/tmp/work")),
                ShellEvent::Notification {
                    title: String::new(),
                    body: "Done!".into(),
                },
            ]
        );
        // Invalid 9;9; path does not fall back to a notification.
        assert!(run(&[b"\x1b]9;9;relative/path\x07"]).is_empty());

        // OSC 777;notify;<title>;<body> and other OSC 777; sequences are distinguished.
        let ev = run(&[b"\x1b]777;other;foo\x07\x1b]777;notify;Tests;All passed\x1b\\"]);
        assert_eq!(
            ev,
            vec![ShellEvent::Notification {
                title: "Tests".into(),
                body: "All passed".into(),
            }]
        );

        // OSC 99 split across chunks and multi-part title + body.
        let ev = run(&[
            b"\x1b]99;i=n1:d=0:p=title;Build",
            b"\x1b\\\x1b]99;i=n1:d=1:p=body;Succeeded\x07",
        ]);
        assert_eq!(
            ev,
            vec![ShellEvent::Notification {
                title: "Build".into(),
                body: "Succeeded".into(),
            }]
        );
    }
}
