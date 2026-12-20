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
/// Most bytes of one OSC (the number is the whole sequence) that are passed on to the emulator. The
/// emulator keeps an OSC whole until its terminator, so without a bound a peer that never sends one
/// makes it hold all the output. Larger than the biggest passed-through OSC the app uses: OSC 52 at
/// its 1 MiB limit is about 1.4 MiB of base64. (An iTerm2 image, `OSC 1337;File=`, has its own,
/// larger cap and is held to it.)
pub const MAX_PASSTHROUGH_OSC_BYTES: usize = 2 * 1024 * 1024;

/// Most characters of a `#` colour in OSC 4, 10, 11 and 12 that are passed on to the emulator. Its
/// parser (vte 0.15, no fix released) shifts right by 4 per character of each third of the spec,
/// which overflows once the third holds 17 (a panic in a debug build, a wrong colour in release).
/// The remainder of the length division goes to the third, so 49 characters already panic and 48
/// is the most that parser takes safely: do not raise this. 12 is the most a real program sends
/// (`#rrrrggggbbbb`).
pub const MAX_COLOUR_SPEC_DIGITS: usize = 48;

/// Event extracted from the raw terminal output stream without modifying the stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamEvent {
    Shell(ShellEvent),
    Graphics(GraphicsEvent),
    /// The OSC being passed through to the emulator grew past [`MAX_PASSTHROUGH_OSC_BYTES`]: the
    /// caller feeds the segment, then throws away the emulator's VT parser and starts a new one,
    /// which drops what the parser buffered without acting on it (a CAN or ESC would make the
    /// parser dispatch the OSC it holds). The rest of the OSC follows as [`StreamEvent::Discard`].
    /// (The segment can be empty.)
    AbortOsc,
    /// The segment is the rest of an aborted OSC: the caller must not feed it to the emulator.
    Discard,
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
    DropOsc,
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
    /// Bytes of the OSC in `SkipOsc` that may still go to the emulator.
    skip_budget: usize,
    /// The OSC in `SkipOsc` is one that sets a colour (4, 10, 11, 12): see [`MAX_COLOUR_SPEC_DIGITS`].
    colour_watch: bool,
    /// Bytes of the current `#` colour spec so far, when inside one.
    colour_spec_len: Option<usize>,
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
            skip_budget: 0,
            colour_watch: false,
            colour_spec_len: None,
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
                        // The emulator stays in its escape state for these (C0 controls but CAN and
                        // SUB, DEL, and 0x80 and up), so an OSC can still follow.
                        0x00..=0x17 | 0x19 | 0x1b..=0x1f | 0x7f..=0xff => {}
                        _ => self.state = State::Ground,
                    }
                    i += 1;
                }
                State::SkipOsc => {
                    let window = (data.len() - i).min(self.skip_budget);
                    // The emulator's parser ends an OSC at BEL, ESC, CAN and SUB.
                    let term = data[i..i + window]
                        .iter()
                        .position(|&b| matches!(b, 0x07 | 0x1b | 0x18 | 0x1a));
                    if self.colour_watch
                        && let Some(at) =
                            self.colour_spec_overrun(&data[i..i + term.unwrap_or(window)])
                    {
                        // The emulator is told to cancel the OSC, and the rest of it is dropped.
                        self.colour_watch = false;
                        self.state = State::DropOsc;
                        return (i + at + 1, Some(StreamEvent::AbortOsc));
                    }
                    match term {
                        None => {
                            i += window;
                            self.skip_budget -= window;
                            if self.skip_budget == 0 {
                                // Too long: the emulator is told to cancel the OSC, and the rest
                                // of it is dropped here.
                                self.colour_watch = false;
                                self.state = State::DropOsc;
                                return (i, Some(StreamEvent::AbortOsc));
                            }
                            return (data.len(), None);
                        }
                        Some(off) => {
                            let b = data[i + off];
                            i += off + 1;
                            self.skip_budget = self.skip_budget.saturating_sub(off + 1);
                            self.colour_watch = false;
                            self.state = if b != 0x1b {
                                State::Ground
                            } else {
                                State::SkipOscEsc
                            };
                        }
                    }
                }
                State::DropOsc => match memchr::memchr3(0x07, 0x18, 0x1a, &data[i..]) {
                    // ESC is not dropped: the emulator is in its ground state and treats `ESC \`
                    // as nothing, and a new sequence starting here must reach it.
                    None => match memchr::memchr(0x1b, &data[i..]) {
                        None => return (data.len(), Some(StreamEvent::Discard)),
                        Some(off) => {
                            self.state = State::Ground;
                            if off == 0 {
                                continue;
                            }
                            return (i + off, Some(StreamEvent::Discard));
                        }
                    },
                    Some(term) => {
                        self.state = State::Ground;
                        let end = memchr::memchr(0x1b, &data[i..i + term]).unwrap_or(term + 1);
                        if end == 0 {
                            continue;
                        }
                        return (i + end, Some(StreamEvent::Discard));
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
            let seen = self.buf.len();
            // The number is all that has been read: `4` (also 40..49), `10`, `11`, `12` (also
            // 100..129). Taking a few more numbers in only costs a cancel on a 49-digit `#` run.
            let colour = matches!(self.buf.as_slice(), b"4" | b"10" | b"11" | b"12");
            self.reset_buf();
            self.skip_osc(seen, colour);
        }
    }

    /// Where in `bytes` (a piece of a passed-through colour OSC) a `#` colour spec gets longer than
    /// [`MAX_COLOUR_SPEC_DIGITS`], if it does. A spec runs from `#` to the next `;`.
    fn colour_spec_overrun(&mut self, bytes: &[u8]) -> Option<usize> {
        for (at, &b) in bytes.iter().enumerate() {
            match (b, self.colour_spec_len) {
                (b';', _) => self.colour_spec_len = None,
                (b'#', None) => self.colour_spec_len = Some(0),
                (_, Some(n)) if n >= MAX_COLOUR_SPEC_DIGITS => return Some(at),
                (_, Some(n)) => self.colour_spec_len = Some(n + 1),
                _ => {}
            }
        }
        None
    }

    /// Pass the rest of an OSC to the emulator unread, `seen` bytes of it having gone by.
    fn skip_osc(&mut self, seen: usize, colour: bool) {
        self.colour_watch = colour;
        self.colour_spec_len = None;
        self.skip_budget = MAX_PASSTHROUGH_OSC_BYTES.saturating_sub(seen);
        self.state = State::SkipOsc;
    }

    fn push_osc_slice(&mut self, kind: OscKind, slice: &[u8]) {
        let limit = match kind {
            OscKind::Shell => MAX_OSC_BYTES,
            OscKind::ITerm2 => MAX_IMAGE_ENCODED_BYTES + MAX_CONTROL_HEADER_BYTES,
            OscKind::Unknown => MAX_OSC_BYTES,
        };
        if self.buf.len().saturating_add(slice.len()) > limit {
            let seen = self.buf.len().saturating_add(slice.len());
            self.reset_buf();
            self.skip_osc(seen, false);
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

    /// What the emulator is fed for `frames`, the way the app feeds it: every scanned segment,
    /// except that the rest of a cancelled OSC is dropped and a cancel starts the emulator's
    /// parser afresh (the app replaces it: a CAN would make it dispatch the OSC it holds). One
    /// entry for each parser the bytes went to.
    fn emulator_input(frames: &[&[u8]]) -> Vec<Vec<u8>> {
        let mut s = StreamScanner::new("box");
        let mut parsers = vec![Vec::new()];
        for frame in frames {
            let mut rest = *frame;
            while !rest.is_empty() {
                let (n, ev) = s.scan(rest);
                assert!(n <= rest.len());
                assert!(n > 0 || ev.is_some());
                match ev {
                    Some(StreamEvent::Discard) => {}
                    Some(StreamEvent::AbortOsc) => {
                        if let Some(cur) = parsers.last_mut() {
                            cur.extend_from_slice(&rest[..n]);
                        }
                        parsers.push(Vec::new());
                    }
                    _ => {
                        if let Some(cur) = parsers.last_mut() {
                            cur.extend_from_slice(&rest[..n]);
                        }
                    }
                }
                rest = &rest[n..];
            }
        }
        parsers
    }

    #[test]
    fn an_unterminated_osc_reaches_the_emulator_bounded_and_text_after_it_prints() {
        const LIMIT: usize = 2 * 1024 * 1024;
        let mut data = b"before\x1b]0;".to_vec();
        data.extend(std::iter::repeat_n(b'A', 64 * 1024 * 1024));
        data.extend_from_slice(b"\x07after");
        let frames: Vec<&[u8]> = data.chunks(64 * 1024).collect();
        let parsers = emulator_input(&frames);
        assert_eq!(parsers.len(), 2, "one cancel");
        assert!(
            parsers[0].len() <= LIMIT + 64,
            "the emulator was handed {} bytes of one OSC",
            parsers[0].len()
        );
        assert!(parsers[0].starts_with(b"before\x1b]0;"));
        assert_eq!(
            parsers[1], b"after",
            "the terminator is dropped and the text after it follows"
        );
    }

    #[test]
    fn a_cancelled_osc_ends_at_st_or_at_an_escape_that_starts_something_else() {
        let long = vec![b'A'; MAX_PASSTHROUGH_OSC_BYTES + 100];
        for (end, rest) in [
            (&b"\x1b\\"[..], &b"x"[..]),
            (&b"\x1b[31m"[..], &b"x"[..]),
            (&b"\x18"[..], &b"x"[..]),
            (&b"\x07"[..], &b"x"[..]),
        ] {
            let mut data = b"\x1b]2;".to_vec();
            data.extend_from_slice(&long);
            data.extend_from_slice(end);
            data.extend_from_slice(rest);
            let frames: Vec<&[u8]> = data.chunks(1000).collect();
            let parsers = emulator_input(&frames);
            assert_eq!(parsers.len(), 2, "{end:?}");
            assert!(parsers[0].len() < MAX_PASSTHROUGH_OSC_BYTES + 64, "{end:?}");
            // An ESC reaches the emulator (it starts the next sequence); BEL and CAN are dropped
            // with the rest of the OSC.
            let tail = if end[0] == 0x1b {
                [end, rest].concat()
            } else {
                rest.to_vec()
            };
            assert_eq!(parsers[1], tail, "{end:?}");
        }
    }

    #[test]
    fn an_osc_ended_by_can_or_sub_is_over_for_the_scanner_too() {
        // The emulator's parser ends an OSC at CAN and SUB: the plain text after it is output, however
        // much of it follows.
        for end in [0x18u8, 0x1a] {
            let mut data = b"\x1b]2;x".to_vec();
            data.push(end);
            data.extend(std::iter::repeat_n(b'A', MAX_PASSTHROUGH_OSC_BYTES + 1000));
            let frames: Vec<&[u8]> = data.chunks(4096).collect();
            let parsers = emulator_input(&frames);
            assert_eq!(parsers.len(), 1, "end byte {end:#x}: no cancel");
            assert!(parsers[0] == data, "end byte {end:#x}: nothing is dropped");
        }
    }

    #[test]
    fn an_osc_52_at_its_size_limit_reaches_the_emulator_whole() {
        // 1 MiB decoded is about 1.4 MiB of base64.
        let mut data = b"\x1b]52;c;".to_vec();
        data.extend(std::iter::repeat_n(b'A', 1_400_000));
        data.extend_from_slice(b"\x07z");
        let frames: Vec<&[u8]> = data.chunks(4096).collect();
        assert_eq!(emulator_input(&frames), vec![data]);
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

    /// `OSC <num> ; <prefix> # <digits> BEL`
    fn colour_osc(num: &str, prefix: &str, digits: usize) -> Vec<u8> {
        let mut v = format!("\x1b]{num};{prefix}#").into_bytes();
        v.extend(std::iter::repeat_n(b'0', digits));
        v.push(0x07);
        v
    }

    #[test]
    fn colour_spec_up_to_the_vte_limit_is_passed_on_whole() {
        // vte's `#` colour parser shifts by 4 per digit of each third, so a spec of 49 or more
        // digits panics a debug build. 48 is the longest it handles.
        for num in ["4", "10", "11", "12"] {
            let prefix = if num == "4" { "0;" } else { "" };
            let data = colour_osc(num, prefix, 48);
            assert!(run_all(&[&data]).is_empty(), "OSC {num}");
            let data = colour_osc(num, prefix, 12);
            assert!(run_all(&[&data]).is_empty(), "OSC {num}");
        }
    }

    #[test]
    fn over_long_colour_spec_cancels_the_osc_before_it_ends() {
        for (num, digits) in [("4", 49), ("10", 50), ("11", 51), ("12", 49), ("4", 51)] {
            let prefix = if num == "4" { "0;" } else { "" };
            let data = colour_osc(num, prefix, digits);
            let mut s = StreamScanner::new("box");
            let (n, ev) = s.scan(&data);
            assert_eq!(ev, Some(StreamEvent::AbortOsc), "OSC {num}");
            // The emulator is given the bytes up to the 49th digit and no terminator.
            assert!(!data[..n].contains(&0x07), "OSC {num}");
            // The rest of the sequence is dropped.
            let (m, ev) = s.scan(&data[n..]);
            assert_eq!(
                (n + m, ev),
                (data.len(), Some(StreamEvent::Discard)),
                "OSC {num}"
            );
        }
    }

    #[test]
    fn over_long_colour_spec_is_cancelled_across_chunk_boundaries() {
        let data = colour_osc("4", "0;", 60);
        for size in [1, 2, 7] {
            let events = run_all(&data.chunks(size).collect::<Vec<_>>());
            assert!(
                events.contains(&StreamEvent::AbortOsc),
                "chunk size {size}: {events:?}"
            );
        }
    }

    #[test]
    fn a_long_run_after_a_semicolon_is_not_a_colour_spec() {
        // Many short colours in one OSC 4 are fine; only one `#` run counts, and it ends at `;`.
        let mut data = b"\x1b]4".to_vec();
        for i in 0..40 {
            data.extend_from_slice(format!(";{i};#ffffffffffff").as_bytes());
        }
        data.push(0x07);
        assert!(run_all(&[&data]).is_empty());
        // A long OSC 11 without `#` is passed on as before.
        let mut data = b"\x1b]11;rgb:".to_vec();
        data.extend(std::iter::repeat_n(b'f', 500));
        data.push(0x07);
        assert!(run_all(&[&data]).is_empty());
    }

    #[test]
    fn the_crash_input_from_the_fuzz_job_is_cancelled() {
        let mut data = b"\x1b]4;0;#".to_vec();
        data.extend(std::iter::repeat_n(b'0', 51));
        data.push(0x07);
        assert!(run_all(&[&data]).contains(&StreamEvent::AbortOsc));
    }

    #[test]
    fn a_byte_the_emulator_ignores_after_esc_does_not_hide_an_osc_from_the_scanner() {
        // In the emulator's parser, `ESC` stays in its escape state for C0 controls (not CAN and
        // SUB), DEL and bytes 0x80 and up, so `ESC <byte> ] 4 ; ...` is still an OSC there. The
        // fuzzer found this one with a too long colour in it.
        for gap in [0x00u8, 0x07, 0x0a, 0x19, 0x1c, 0x7f, 0x80, 0xd3, 0xff] {
            let mut data = vec![0x1b, gap];
            data.extend_from_slice(b"]4;0;#");
            data.extend(std::iter::repeat_n(b'0', 51));
            data.push(0x07);
            assert!(
                run_all(&[&data]).contains(&StreamEvent::AbortOsc),
                "gap byte {gap:#04x}"
            );
        }
        // CAN and SUB end the escape in both.
        for gap in [0x18u8, 0x1a] {
            let mut data = vec![0x1b, gap];
            data.extend_from_slice(b"]4;0;#");
            data.extend(std::iter::repeat_n(b'0', 51));
            data.push(0x07);
            assert!(run_all(&[&data]).is_empty(), "gap byte {gap:#04x}");
        }
        // The shell events behind such a byte are seen too.
        let events = run_all(&[b"\x1b\x00]133;A\x07"]);
        assert!(
            matches!(events.as_slice(), [StreamEvent::Shell(_)]),
            "{events:?}"
        );
    }

    #[test]
    fn a_colour_osc_that_ended_leaves_no_watch_behind() {
        // A colour OSC ends normally, then an over-size OSC 133 with a long `#` run in the part
        // that is passed on: the cancel comes at the byte cap, not at the `#` run.
        let mut data = b"\x1b]4;0;#ff\x07\x1b]133;".to_vec();
        data.extend(std::iter::repeat_n(b'a', MAX_OSC_BYTES + 10));
        data.push(b'#');
        data.extend(std::iter::repeat_n(b'0', 60));
        data.extend(std::iter::repeat_n(b'b', MAX_PASSTHROUGH_OSC_BYTES));
        let mut s = StreamScanner::new("box");
        let mut done = 0;
        let mut at = None;
        'feed: for chunk in data.chunks(4096) {
            let mut off = 0;
            while off < chunk.len() {
                let (n, ev) = s.scan(&chunk[off..]);
                off += n;
                if ev == Some(StreamEvent::AbortOsc) {
                    at = Some(done + off);
                    break 'feed;
                }
            }
            done += chunk.len();
        }
        let at = at.expect("the OSC is cancelled at the cap");
        assert!(
            at > MAX_PASSTHROUGH_OSC_BYTES,
            "cancelled early, at byte {at}"
        );
    }
}
