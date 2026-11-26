//! The telnet byte-level state machine (RFC 854/855), sans I/O.
//!
//! [`Parser::feed`] takes any chunking of the stream and reports, in order, data runs,
//! commands, option negotiations and subnegotiations to a [`Handler`]. Output is identical for
//! every way of splitting the input (tested for every split point and for random chunkings).
//!
//! Hostile input limits: a subnegotiation keeps at most [`MAX_SB`] bytes (the rest is counted
//! and dropped); one that does not end within [`SB_ABORT`] bytes is abandoned and the stream
//! resumes as data, so memory is bounded and the parser never wedges in a state.

pub const IAC: u8 = 255;
pub const DONT: u8 = 254;
pub const DO: u8 = 253;
pub const WONT: u8 = 252;
pub const WILL: u8 = 251;
pub const SB: u8 = 250;
pub const SE: u8 = 240;
#[cfg(test)]
pub const NOP: u8 = 241;

/// Subnegotiation payload kept, in bytes.
pub const MAX_SB: usize = 4096;
/// A subnegotiation longer than this (payload bytes seen) is abandoned.
pub const SB_ABORT: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verb {
    Will,
    Wont,
    Do,
    Dont,
}

/// Receives what the parser finds. Calls come in stream order.
pub trait Handler {
    /// A run of application data (IAC IAC already collapsed to one 0xFF, CR NUL to CR in NVT mode).
    fn data(&mut self, run: &[u8]);
    /// A two-byte command other than IAC IAC and the negotiation family (NOP, GA, AYT, BRK, ...).
    fn command(&mut self, cmd: u8);
    fn negotiate(&mut self, verb: Verb, option: u8);
    /// A complete subnegotiation. `truncated` is true when more than [`MAX_SB`] bytes arrived
    /// (then `data` holds only the first [`MAX_SB`]).
    fn subnegotiation(&mut self, option: u8, data: &[u8], truncated: bool);
    /// A subnegotiation that never ended was abandoned.
    fn sb_aborted(&mut self, option: u8);
    /// Whether the peer-to-us direction is in BINARY mode right now (no CR NUL translation).
    /// Asked at each CR, so negotiation inside the same chunk takes effect immediately.
    fn binary_rx(&self) -> bool;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum St {
    Data,
    Iac,
    Neg(Verb),
    SbOpt,
    SbData,
    SbIac,
}

pub struct Parser {
    st: St,
    /// The previous data byte was a CR (NVT mode: a following NUL is dropped).
    after_cr: bool,
    /// The previous emitted byte was CR (for `lf_to_crlf`).
    last_cr: bool,
    lf_to_crlf: bool,
    sb_opt: u8,
    sb: Vec<u8>,
    sb_seen: usize,
}

impl Parser {
    /// `lf_to_crlf`: a bare LF in the data becomes CR LF (for servers that send LF only).
    pub fn new(lf_to_crlf: bool) -> Parser {
        Parser {
            st: St::Data,
            after_cr: false,
            last_cr: false,
            lf_to_crlf,
            sb_opt: 0,
            sb: Vec::new(),
            sb_seen: 0,
        }
    }

    pub fn feed<H: Handler>(&mut self, input: &[u8], h: &mut H) {
        let mut i = 0;
        while i < input.len() {
            match self.st {
                St::Data => i += self.data_run(&input[i..], h),
                St::Iac => {
                    let b = input[i];
                    i += 1;
                    // Any command between a CR and its NUL/LF ends the CR pairing.
                    self.after_cr = false;
                    match b {
                        IAC => {
                            self.emit(&[IAC], h);
                            self.st = St::Data;
                        }
                        WILL => self.st = St::Neg(Verb::Will),
                        WONT => self.st = St::Neg(Verb::Wont),
                        DO => self.st = St::Neg(Verb::Do),
                        DONT => self.st = St::Neg(Verb::Dont),
                        SB => self.st = St::SbOpt,
                        c => {
                            h.command(c);
                            self.st = St::Data;
                        }
                    }
                }
                St::Neg(v) => {
                    h.negotiate(v, input[i]);
                    i += 1;
                    self.st = St::Data;
                }
                St::SbOpt => {
                    self.sb_opt = input[i];
                    i += 1;
                    self.sb.clear();
                    self.sb_seen = 0;
                    self.st = St::SbData;
                }
                St::SbData => {
                    if self.sb_seen >= SB_ABORT {
                        self.abort_sb(h);
                        continue;
                    }
                    // Copy the run up to the next IAC in one go, never past the abort point,
                    // so where a subnegotiation is abandoned does not depend on chunking.
                    let rest = &input[i..];
                    let scan = &rest[..rest.len().min(SB_ABORT - self.sb_seen)];
                    let n = scan.iter().position(|&b| b == IAC).unwrap_or(scan.len());
                    self.sb_push(&scan[..n]);
                    i += n;
                    if n < scan.len() {
                        i += 1;
                        self.st = St::SbIac;
                    }
                }
                St::SbIac => {
                    let b = input[i];
                    i += 1;
                    match b {
                        IAC => {
                            self.sb_push(&[IAC]);
                            self.st = St::SbData;
                        }
                        SE => {
                            let truncated = self.sb_seen > MAX_SB;
                            h.subnegotiation(self.sb_opt, &self.sb, truncated);
                            self.sb.clear();
                            self.st = St::Data;
                        }
                        // IAC followed by anything else inside a subnegotiation: it was cut
                        // short. Drop it and treat the byte as the command it is.
                        other => {
                            h.sb_aborted(self.sb_opt);
                            self.sb.clear();
                            self.st = St::Iac;
                            // Re-dispatch `other` as the byte after IAC.
                            let one = [other];
                            self.feed(&one, h);
                        }
                    }
                }
            }
        }
    }

    fn abort_sb<H: Handler>(&mut self, h: &mut H) {
        h.sb_aborted(self.sb_opt);
        self.sb.clear();
        self.sb_seen = 0;
        self.st = St::Data;
    }

    fn sb_push(&mut self, b: &[u8]) {
        self.sb_seen = self.sb_seen.saturating_add(b.len());
        let room = MAX_SB.saturating_sub(self.sb.len());
        self.sb.extend_from_slice(&b[..b.len().min(room)]);
    }

    fn emit<H: Handler>(&mut self, b: &[u8], h: &mut H) {
        if let Some(&l) = b.last() {
            self.last_cr = l == b'\r';
        }
        h.data(b);
    }

    /// Consume plain data up to the next IAC; returns bytes consumed.
    fn data_run<H: Handler>(&mut self, input: &[u8], h: &mut H) -> usize {
        let lf = self.lf_to_crlf;
        let mut i = 0;
        while i < input.len() {
            let b = input[i];
            if self.after_cr {
                // The byte after a CR: NUL is dropped in NVT mode, anything else is normal.
                self.after_cr = false;
                if b == 0 && !h.binary_rx() {
                    i += 1;
                    continue;
                }
            }
            if b == IAC {
                self.st = St::Iac;
                return i + 1;
            } else if b == b'\r' {
                self.emit(&input[i..=i], h);
                self.after_cr = true;
                i += 1;
            } else if lf && b == b'\n' {
                if self.last_cr {
                    self.emit(b"\n", h)
                } else {
                    self.emit(b"\r\n", h)
                }
                i += 1;
            } else {
                let mut j = i + 1;
                while j < input.len()
                    && input[j] != IAC
                    && input[j] != b'\r'
                    && !(lf && input[j] == b'\n')
                {
                    j += 1;
                }
                self.emit(&input[i..j], h);
                i = j;
            }
        }
        i
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Rec {
        Data(Vec<u8>),
        Cmd(u8),
        Neg(Verb, u8),
        Sb(u8, Vec<u8>, bool),
        Abort(u8),
    }

    #[derive(Default)]
    struct Recorder {
        recs: Vec<Rec>,
        binary: bool,
    }

    impl Handler for Recorder {
        fn data(&mut self, run: &[u8]) {
            if let Some(Rec::Data(d)) = self.recs.last_mut() {
                d.extend_from_slice(run);
            } else {
                self.recs.push(Rec::Data(run.to_vec()));
            }
        }
        fn command(&mut self, c: u8) {
            self.recs.push(Rec::Cmd(c));
        }
        fn negotiate(&mut self, v: Verb, o: u8) {
            self.recs.push(Rec::Neg(v, o));
        }
        fn subnegotiation(&mut self, o: u8, d: &[u8], t: bool) {
            self.recs.push(Rec::Sb(o, d.to_vec(), t));
        }
        fn sb_aborted(&mut self, o: u8) {
            self.recs.push(Rec::Abort(o));
        }
        fn binary_rx(&self) -> bool {
            self.binary
        }
    }

    fn parse_chunks(chunks: &[&[u8]], lf: bool, binary: bool) -> Vec<Rec> {
        let mut p = Parser::new(lf);
        let mut r = Recorder {
            binary,
            ..Default::default()
        };
        for c in chunks {
            p.feed(c, &mut r);
        }
        r.recs
    }

    fn whole(s: &[u8]) -> Vec<Rec> {
        parse_chunks(&[s], false, false)
    }

    const SAMPLE: &[u8] = b"ab\xff\xfb\x18cd\xff\xff\xff\xfa\x18\x01\xff\xff\xff\xf0e\r\x00f\r\ng\xff\xf1\xff\xfd\x1fh\r\x00\x00\xff\xfa\x1f\x00";

    #[test]
    fn basic_sequences() {
        let r = whole(SAMPLE);
        assert_eq!(r[0], Rec::Data(b"ab".to_vec()));
        assert_eq!(r[1], Rec::Neg(Verb::Will, 24));
        assert_eq!(r[2], Rec::Data(b"cd\xff".to_vec()));
        assert_eq!(r[3], Rec::Sb(24, vec![1, 255], false));
        // CR NUL becomes CR; CR LF stays.
        assert_eq!(r[4], Rec::Data(b"e\rf\r\ng".to_vec()));
        assert_eq!(r[5], Rec::Cmd(NOP));
        assert_eq!(r[6], Rec::Neg(Verb::Do, 31));
        // Unterminated SB at the end yields nothing yet.
        assert_eq!(r.len(), 8, "{r:?}");
        assert_eq!(r[7], Rec::Data(b"h\r\x00".to_vec()));
    }

    #[test]
    fn every_split_point_gives_the_same_result() {
        let want = whole(SAMPLE);
        for k in 0..=SAMPLE.len() {
            let got = parse_chunks(&[&SAMPLE[..k], &SAMPLE[k..]], false, false);
            assert_eq!(got, want, "split at {k}");
        }
        // Every pair of split points.
        for a in 0..SAMPLE.len() {
            for b in a..=SAMPLE.len() {
                let got = parse_chunks(&[&SAMPLE[..a], &SAMPLE[a..b], &SAMPLE[b..]], false, false);
                assert_eq!(got, want, "split at {a},{b}");
            }
        }
    }

    #[test]
    fn byte_at_a_time_matches_whole_with_all_modes() {
        for (lf, bin) in [(false, false), (true, false), (false, true), (true, true)] {
            let want = parse_chunks(&[SAMPLE], lf, bin);
            let singles: Vec<&[u8]> = SAMPLE.chunks(1).collect();
            assert_eq!(parse_chunks(&singles, lf, bin), want, "lf={lf} bin={bin}");
        }
    }

    #[test]
    fn random_chunkings_agree() {
        // A small xorshift keeps this deterministic without a dependency.
        let mut x = 0x2545F491u32;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x
        };
        let mut stream = Vec::new();
        for _ in 0..200 {
            let pick = next() % 9;
            match pick {
                0 => stream.extend_from_slice(&[IAC, WILL, (next() % 40) as u8]),
                1 => stream.extend_from_slice(&[IAC, DONT, (next() % 40) as u8]),
                2 => stream.extend_from_slice(&[IAC, SB, 24, 1, IAC, SE]),
                3 => stream.extend_from_slice(&[IAC, IAC]),
                4 => stream.extend_from_slice(b"\r\0"),
                5 => stream.extend_from_slice(b"\r\n"),
                6 => stream.extend_from_slice(&[IAC, NOP]),
                7 => stream.extend_from_slice(&[IAC, SB, 39, 0, IAC, IAC, 2, IAC, SE]),
                _ => stream.extend_from_slice(b"text \xe3\x81\x93 \n"),
            }
        }
        for (lf, bin) in [(false, false), (true, false), (false, true)] {
            let want = parse_chunks(&[&stream], lf, bin);
            for _ in 0..300 {
                let mut chunks = Vec::new();
                let mut at = 0;
                while at < stream.len() {
                    let n = 1 + (next() as usize % 17);
                    let end = (at + n).min(stream.len());
                    chunks.push(&stream[at..end]);
                    at = end;
                }
                assert_eq!(parse_chunks(&chunks, lf, bin), want);
            }
        }
    }

    #[test]
    fn binary_mode_keeps_cr_nul() {
        let r = parse_chunks(&[b"a\r\x00b"], false, true);
        assert_eq!(r, vec![Rec::Data(b"a\r\x00b".to_vec())]);
    }

    #[test]
    fn lf_to_crlf_does_not_double_existing_crlf() {
        let r = parse_chunks(&[b"a\nb\r\nc\r", b"\nd"], true, false);
        assert_eq!(r, vec![Rec::Data(b"a\r\nb\r\nc\r\nd".to_vec())]);
    }

    #[test]
    fn subnegotiation_is_capped_and_flagged() {
        let mut s = vec![IAC, SB, 24];
        s.extend(std::iter::repeat_n(b'x', MAX_SB * 3));
        s.extend_from_slice(&[IAC, SE, b'z']);
        let r = whole(&s);
        match &r[0] {
            Rec::Sb(24, d, true) => assert_eq!(d.len(), MAX_SB),
            o => panic!("{o:?}"),
        }
        assert_eq!(r[1], Rec::Data(b"z".to_vec()));
    }

    #[test]
    fn endless_subnegotiation_is_abandoned_with_bounded_memory() {
        let mut p = Parser::new(false);
        let mut r = Recorder::default();
        p.feed(&[IAC, SB, 24], &mut r);
        let chunk = vec![b'y'; 8192];
        for _ in 0..64 {
            p.feed(&chunk, &mut r);
            assert!(p.sb.len() <= MAX_SB);
        }
        assert!(r.recs.iter().any(|x| matches!(x, Rec::Abort(24))));
        // The parser is back to normal afterwards.
        p.feed(b"ok", &mut r);
        assert!(matches!(r.recs.last(), Some(Rec::Data(d)) if d.ends_with(b"ok")));
    }

    #[test]
    fn iac_other_inside_sb_aborts_it_and_runs_the_command() {
        let r = whole(&[IAC, SB, 24, 1, IAC, NOP, b'a']);
        assert_eq!(
            r,
            vec![Rec::Abort(24), Rec::Cmd(NOP), Rec::Data(b"a".to_vec())]
        );
        let r = whole(&[IAC, SB, 24, 1, IAC, WILL, 3]);
        assert_eq!(r, vec![Rec::Abort(24), Rec::Neg(Verb::Will, 3)]);
    }

    #[test]
    fn truncated_stream_never_panics_or_loops() {
        for k in 0..SAMPLE.len() {
            let _ = whole(&SAMPLE[..k]);
        }
    }
}
