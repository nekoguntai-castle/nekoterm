//! UI-agnostic terminal stream extensions: inline graphics protocols (Kitty, iTerm2, Sixel),
//! unified escape stream scanning, and bounded asciinema `.cast` v2 recording/export.

pub mod asciinema;
pub mod graphics;

use crate::shell_integration::osc::{self, MAX_OSC_BYTES, ShellEvent};
use crate::shell_integration::osc_notify::Osc99State;
use graphics::{GraphicsEvent, MAX_IMAGE_ENCODED_BYTES};

/// Maximum control header bytes collected before an image payload.
const MAX_CONTROL_HEADER_BYTES: usize = 4096;
/// Maximum DCS parameter bytes before the final byte.
const MAX_DCS_PARAMS_BYTES: usize = 64;

/// Event extracted from the raw terminal output stream without modifying the stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamEvent {
    Shell(ShellEvent),
    Graphics(GraphicsEvent),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OscKind {
    Unknown,
    Shell,
    ITerm2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Ground,
    Esc,
    Osc(OscKind),
    OscEsc(OscKind),
    SkipOsc,
    SkipOscEsc,
    ApcStart,
    ApcKitty,
    ApcKittyEsc,
    DcsEntry,
    DcsSixel,
    DcsSixelEsc,
    SkipStr,
    SkipStrEsc,
}

/// Scans a terminal output byte stream for shell integration (`OSC 7`, `OSC 9;9`, `OSC 133`)
/// and inline graphics (`APC G` Kitty, `OSC 1337;File=` iTerm2, `DCS ... q` Sixel), stopping
/// immediately after each recognized sequence so the caller can feed exact slices to the VT
/// emulator and read the cursor position at that point.
pub struct StreamScanner {
    state: State,
    buf: Vec<u8>,
    dcs_params: Vec<u8>,
    local_host: String,
    osc99: Osc99State,
}

impl StreamScanner {
    /// Create a scanner using `local_host` to distinguish local vs remote `OSC 7` reports.
    pub fn new(local_host: impl Into<String>) -> Self {
        Self {
            state: State::Ground,
            buf: Vec::new(),
            dcs_params: Vec::new(),
            local_host: local_host.into(),
            osc99: Osc99State::default(),
        }
    }

    /// Scan `data` from the start up to the end of the first recognized event.
    /// Returns `(bytes_consumed, Option<StreamEvent>)`.
    pub fn scan(&mut self, data: &[u8]) -> (usize, Option<StreamEvent>) {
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
                            self.state = State::Osc(OscKind::Unknown);
                        }
                        b'_' => {
                            self.buf.clear();
                            self.state = State::ApcStart;
                        }
                        b'P' => {
                            self.buf.clear();
                            self.dcs_params.clear();
                            self.state = State::DcsEntry;
                        }
                        0x1b => {}
                        _ => self.state = State::Ground,
                    }
                    i += 1;
                }
                State::SkipOsc => match memchr::memchr2(0x07, 0x1b, &data[i..]) {
                    None => return (data.len(), None),
                    Some(off) => {
                        let b = data[i + off];
                        i += off + 1;
                        self.state = if b == 0x07 {
                            State::Ground
                        } else {
                            State::SkipOscEsc
                        };
                    }
                },
                State::SkipOscEsc => {
                    if data[i] == b'\\' {
                        i += 1;
                        self.state = State::Ground;
                    } else {
                        self.state = State::Esc;
                    }
                }
                State::Osc(kind) => {
                    if kind == OscKind::Unknown {
                        let b = data[i];
                        i += 1;
                        match b {
                            0x07 => {
                                if let Some(ev) = self.finish_osc(kind) {
                                    return (i, Some(ev));
                                }
                                self.state = State::Ground;
                            }
                            0x1b => self.state = State::OscEsc(kind),
                            0x18 | 0x1a => {
                                self.reset_buf();
                                self.state = State::Ground;
                            }
                            _ => self.collect_osc_prefix(b),
                        }
                    } else {
                        let next = match (
                            memchr::memchr3(0x07, 0x1b, 0x18, &data[i..]),
                            memchr::memchr(0x1a, &data[i..]),
                        ) {
                            (Some(a), Some(b)) => Some(a.min(b)),
                            (Some(a), None) | (None, Some(a)) => Some(a),
                            (None, None) => None,
                        };
                        match next {
                            None => {
                                let rem = &data[i..];
                                self.push_osc_slice(kind, rem);
                                return (data.len(), None);
                            }
                            Some(off) => {
                                if off > 0 {
                                    self.push_osc_slice(kind, &data[i..i + off]);
                                }
                                // Check if we overflowed into SkipOsc during push_osc_slice.
                                let b = data[i + off];
                                i += off + 1;
                                if self.state == State::SkipOsc {
                                    if b == 0x07 || b == 0x18 || b == 0x1a {
                                        self.state = State::Ground;
                                    } else if b == 0x1b {
                                        self.state = State::SkipOscEsc;
                                    }
                                    continue;
                                }
                                match b {
                                    0x07 => {
                                        if let Some(ev) = self.finish_osc(kind) {
                                            return (i, Some(ev));
                                        }
                                        self.state = State::Ground;
                                    }
                                    0x1b => self.state = State::OscEsc(kind),
                                    0x18 | 0x1a => {
                                        self.reset_buf();
                                        self.state = State::Ground;
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }
                State::OscEsc(kind) => {
                    if data[i] == b'\\' {
                        i += 1;
                        if let Some(ev) = self.finish_osc(kind) {
                            return (i, Some(ev));
                        }
                        self.state = State::Ground;
                    } else {
                        self.reset_buf();
                        self.state = State::Esc;
                    }
                }
                State::ApcStart => {
                    let b = data[i];
                    i += 1;
                    match b {
                        b'G' => {
                            self.buf.clear();
                            self.state = State::ApcKitty;
                        }
                        0x1b => self.state = State::SkipStrEsc,
                        0x18 | 0x1a => self.state = State::Ground,
                        _ => self.state = State::SkipStr,
                    }
                }
                State::ApcKitty => match memchr::memchr3(0x1b, 0x18, 0x1a, &data[i..]) {
                    None => {
                        self.push_kitty_slice(&data[i..]);
                        return (data.len(), None);
                    }
                    Some(off) => {
                        if off > 0 {
                            self.push_kitty_slice(&data[i..i + off]);
                        }
                        let b = data[i + off];
                        i += off + 1;
                        if self.state == State::SkipStr {
                            if b == 0x1b {
                                self.state = State::SkipStrEsc;
                            } else {
                                self.state = State::Ground;
                            }
                            continue;
                        }
                        match b {
                            0x1b => self.state = State::ApcKittyEsc,
                            0x18 | 0x1a => {
                                self.reset_buf();
                                self.state = State::Ground;
                            }
                            _ => {}
                        }
                    }
                },
                State::ApcKittyEsc => {
                    if data[i] == b'\\' {
                        i += 1;
                        if let Some(ev) = self.finish_kitty() {
                            return (i, Some(ev));
                        }
                        self.state = State::Ground;
                    } else {
                        self.reset_buf();
                        self.state = State::Esc;
                    }
                }
                State::DcsEntry => {
                    let b = data[i];
                    i += 1;
                    match b {
                        0x1b => {
                            self.dcs_params.clear();
                            self.state = State::SkipStrEsc;
                        }
                        0x18 | 0x1a => {
                            self.dcs_params.clear();
                            self.state = State::Ground;
                        }
                        0x40..=0x7e => {
                            if b == b'q' {
                                self.buf.clear();
                                self.state = State::DcsSixel;
                            } else {
                                self.dcs_params.clear();
                                self.state = State::SkipStr;
                            }
                        }
                        _ => {
                            if self.dcs_params.len() < MAX_DCS_PARAMS_BYTES {
                                self.dcs_params.push(b);
                            } else {
                                self.dcs_params.clear();
                                self.state = State::SkipStr;
                            }
                        }
                    }
                }
                State::DcsSixel => match memchr::memchr3(0x1b, 0x18, 0x1a, &data[i..]) {
                    None => {
                        self.push_sixel_slice(&data[i..]);
                        return (data.len(), None);
                    }
                    Some(off) => {
                        if off > 0 {
                            self.push_sixel_slice(&data[i..i + off]);
                        }
                        let b = data[i + off];
                        i += off + 1;
                        if self.state == State::SkipStr {
                            if b == 0x1b {
                                self.state = State::SkipStrEsc;
                            } else {
                                self.state = State::Ground;
                            }
                            continue;
                        }
                        match b {
                            0x1b => self.state = State::DcsSixelEsc,
                            0x18 | 0x1a => {
                                self.reset_buf();
                                self.dcs_params.clear();
                                self.state = State::Ground;
                            }
                            _ => {}
                        }
                    }
                },
                State::DcsSixelEsc => {
                    if data[i] == b'\\' {
                        i += 1;
                        if let Some(ev) = self.finish_sixel() {
                            return (i, Some(ev));
                        }
                        self.state = State::Ground;
                    } else {
                        self.reset_buf();
                        self.dcs_params.clear();
                        self.state = State::Esc;
                    }
                }
                State::SkipStr => match memchr::memchr3(0x1b, 0x18, 0x1a, &data[i..]) {
                    None => return (data.len(), None),
                    Some(off) => {
                        let b = data[i + off];
                        i += off + 1;
                        self.state = if b == 0x1b {
                            State::SkipStrEsc
                        } else {
                            State::Ground
                        };
                    }
                },
                State::SkipStrEsc => {
                    if data[i] == b'\\' {
                        i += 1;
                        self.state = State::Ground;
                    } else {
                        self.state = State::Esc;
                    }
                }
            }
        }
        (data.len(), None)
    }

    fn reset_buf(&mut self) {
        self.buf.clear();
        self.buf.shrink_to(MAX_OSC_BYTES);
    }

    fn collect_osc_prefix(&mut self, b: u8) {
        self.buf.push(b);
        const SHELL_PREFIXES: [&[u8]; 5] = [b"7;", b"9;", b"133;", b"777;notify;", b"99;"];
        const ITERM2_PREFIX: &[u8] = b"1337;File=";

        if SHELL_PREFIXES.contains(&self.buf.as_slice()) {
            self.state = State::Osc(OscKind::Shell);
            return;
        }
        if self.buf.as_slice() == ITERM2_PREFIX {
            self.state = State::Osc(OscKind::ITerm2);
            return;
        }
        let maybe_shell = SHELL_PREFIXES
            .iter()
            .any(|p| self.buf.len() < p.len() && p.starts_with(&self.buf));
        let maybe_iterm2 =
            self.buf.len() < ITERM2_PREFIX.len() && ITERM2_PREFIX.starts_with(&self.buf);
        if !maybe_shell && !maybe_iterm2 {
            self.reset_buf();
            self.state = State::SkipOsc;
        }
    }

    fn push_osc_slice(&mut self, kind: OscKind, slice: &[u8]) {
        let limit = match kind {
            OscKind::Shell => MAX_OSC_BYTES,
            OscKind::ITerm2 => MAX_IMAGE_ENCODED_BYTES + MAX_CONTROL_HEADER_BYTES,
            OscKind::Unknown => MAX_OSC_BYTES,
        };
        if self.buf.len().saturating_add(slice.len()) > limit {
            self.reset_buf();
            self.state = State::SkipOsc;
            return;
        }
        if memchr::memchr(0x1a, slice).is_some() {
            self.reset_buf();
            self.state = State::Ground;
            return;
        }
        self.buf.extend_from_slice(slice);
    }

    fn push_kitty_slice(&mut self, slice: &[u8]) {
        let limit = MAX_IMAGE_ENCODED_BYTES + MAX_CONTROL_HEADER_BYTES;
        if self.buf.len().saturating_add(slice.len()) > limit {
            self.reset_buf();
            self.state = State::SkipStr;
            return;
        }
        self.buf.extend_from_slice(slice);
    }

    fn push_sixel_slice(&mut self, slice: &[u8]) {
        if self.buf.len().saturating_add(slice.len()) > MAX_IMAGE_ENCODED_BYTES {
            self.reset_buf();
            self.dcs_params.clear();
            self.state = State::SkipStr;
            return;
        }
        self.buf.extend_from_slice(slice);
    }

    fn finish_osc(&mut self, kind: OscKind) -> Option<StreamEvent> {
        self.state = State::Ground;
        let ev = match kind {
            OscKind::Shell => {
                osc::parse(&self.buf, &self.local_host, &mut self.osc99).map(StreamEvent::Shell)
            }
            OscKind::ITerm2 => self
                .buf
                .strip_prefix(b"1337;File=")
                .and_then(graphics::parse_iterm2)
                .map(|img| StreamEvent::Graphics(GraphicsEvent::ITerm2(img))),
            OscKind::Unknown => None,
        };
        self.reset_buf();
        ev
    }

    fn finish_kitty(&mut self) -> Option<StreamEvent> {
        self.state = State::Ground;
        let ev = graphics::parse_kitty(&self.buf)
            .map(|cmd| StreamEvent::Graphics(GraphicsEvent::Kitty(cmd)));
        self.reset_buf();
        ev
    }

    fn finish_sixel(&mut self) -> Option<StreamEvent> {
        self.state = State::Ground;
        let ev = graphics::parse_sixel(&self.dcs_params, &self.buf)
            .map(|s| StreamEvent::Graphics(GraphicsEvent::Sixel(s)));
        self.reset_buf();
        self.dcs_params.clear();
        ev
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell_integration::marks::MarkKind;

    fn run_all(chunks: &[&[u8]]) -> Vec<StreamEvent> {
        let mut s = StreamScanner::new("box");
        let mut out = Vec::new();
        for c in chunks {
            let mut rest = *c;
            while !rest.is_empty() {
                let (n, ev) = s.scan(rest);
                assert!(n > 0 && n <= rest.len());
                rest = &rest[n..];
                out.extend(ev);
            }
        }
        out
    }

    #[test]
    fn scans_shell_and_all_three_graphics_protocols_in_stream() {
        let stream = b"\x1b]133;A\x07$ \x1b_Ga=T,f=24,s=1,v=1;/wAA\x1b\\\x1b]1337;File=inline=1:AAAA\x07\x1bP0;1;0q#0;2;100;0;0~\x1b\\\x1b]133;D;0\x07";
        let events = run_all(&[stream]);
        assert_eq!(events.len(), 5);
        assert!(matches!(
            events[0],
            StreamEvent::Shell(ShellEvent::Mark {
                kind: MarkKind::PromptStart,
                ..
            })
        ));
        assert!(matches!(
            events[1],
            StreamEvent::Graphics(GraphicsEvent::Kitty(_))
        ));
        assert!(matches!(
            events[2],
            StreamEvent::Graphics(GraphicsEvent::ITerm2(_))
        ));
        assert!(matches!(
            events[3],
            StreamEvent::Graphics(GraphicsEvent::Sixel(_))
        ));
        assert!(matches!(
            events[4],
            StreamEvent::Shell(ShellEvent::Mark {
                kind: MarkKind::CommandEnd,
                exit: Some(0)
            })
        ));
    }

    #[test]
    fn split_sequences_across_reads_are_parsed() {
        let whole = b"hi\x1b_Ga=T,f=24,s=1,v=1;/wAA\x1b\\bye";
        for cut in 1..whole.len() {
            let events = run_all(&[&whole[..cut], &whole[cut..]]);
            assert_eq!(events.len(), 1, "cut at {cut}");
            assert!(matches!(
                events[0],
                StreamEvent::Graphics(GraphicsEvent::Kitty(_))
            ));
        }
    }

    #[test]
    fn oversized_apc_and_dcs_are_bounded_and_skipped() {
        let mut big = b"\x1b_Ga=T,f=24;".to_vec();
        big.extend(std::iter::repeat_n(b'A', MAX_IMAGE_ENCODED_BYTES + 8192));
        big.extend_from_slice(b"\x1b\\\x1b]133;A\x07");
        let events = run_all(&[&big]);
        assert_eq!(events.len(), 1);
        assert!(matches!(
            events[0],
            StreamEvent::Shell(ShellEvent::Mark {
                kind: MarkKind::PromptStart,
                ..
            })
        ));
    }

    #[test]
    fn aborted_or_overflowed_apc_shrinks_buffer_capacity() {
        let mut s = StreamScanner::new("box");
        let mut big = b"\x1b_Ga=T,f=24;".to_vec();
        big.extend(std::iter::repeat_n(b'A', MAX_IMAGE_ENCODED_BYTES + 8192));
        big.extend_from_slice(b"\x1b\\");
        let mut rest = big.as_slice();
        while !rest.is_empty() {
            let (n, _) = s.scan(rest);
            rest = &rest[n..];
        }
        assert!(
            s.buf.capacity() <= MAX_OSC_BYTES,
            "overflowed APC must shrink capacity, got {}",
            s.buf.capacity()
        );

        // Also when aborted mid-transfer via CAN (0x18).
        let mut aborted = b"\x1b_Ga=T,f=24;".to_vec();
        aborted.extend(std::iter::repeat_n(b'B', 1024 * 1024));
        aborted.push(0x18);
        let mut rest2 = aborted.as_slice();
        while !rest2.is_empty() {
            let (n, _) = s.scan(rest2);
            rest2 = &rest2[n..];
        }
        assert!(
            s.buf.capacity() <= MAX_OSC_BYTES,
            "aborted APC must shrink capacity, got {}",
            s.buf.capacity()
        );
    }

    /// What the emulator is fed for `frames`, the way the app feeds it: every scanned segment.
    fn emulator_input(frames: &[&[u8]]) -> Vec<u8> {
        let mut s = StreamScanner::new("box");
        let mut fed = Vec::new();
        for frame in frames {
            let mut rest = *frame;
            while !rest.is_empty() {
                let (n, _ev) = s.scan(rest);
                assert!(n > 0 && n <= rest.len());
                fed.extend_from_slice(&rest[..n]);
                rest = &rest[n..];
            }
        }
        fed
    }

    #[test]
    fn an_unterminated_osc_reaches_the_emulator_bounded_and_text_after_it_prints() {
        const LIMIT: usize = 2 * 1024 * 1024;
        let mut data = b"before\x1b]0;".to_vec();
        data.extend(std::iter::repeat_n(b'A', 64 * 1024 * 1024));
        data.extend_from_slice(b"\x07after");
        let frames: Vec<&[u8]> = data.chunks(64 * 1024).collect();
        let fed = emulator_input(&frames);
        assert!(
            fed.len() <= LIMIT + 64,
            "the emulator was handed {} bytes of one OSC",
            fed.len()
        );
        assert!(fed.starts_with(b"before\x1b]0;"));
        assert!(
            fed.ends_with(b"\x18after"),
            "CAN must cancel the OSC and the text after the terminator must follow"
        );
    }

    #[test]
    fn sub_inside_osc_returns_to_ground_immediately() {
        let stream =
            b"\x1b]133;A\x1ahello\x1b]133;B\x07\x1b]1337;File=inline=1:AAAA\x1a\x1b]133;A\x07";
        let events = run_all(&[stream]);
        assert_eq!(events.len(), 2);
        assert!(matches!(
            events[0],
            StreamEvent::Shell(ShellEvent::Mark {
                kind: MarkKind::CommandStart,
                ..
            })
        ));
        assert!(matches!(
            events[1],
            StreamEvent::Shell(ShellEvent::Mark {
                kind: MarkKind::PromptStart,
                ..
            })
        ));
    }
}
