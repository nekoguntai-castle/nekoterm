//! A streaming escape-sequence stripper for plain-text session logs.
//!
//! Removes CSI, OSC, DCS, SOS, PM, APC, two-byte and charset-designation escapes, in their 7-bit
//! form (`ESC [`) and in the UTF-8 encoded C1 form (`C2 9B`). Everything else, including C0
//! controls and UTF-8 text, passes through for the line filter to deal with. The state is kept
//! between calls, so a sequence split across reads is removed as a whole; the result is the same
//! for every chunking of the input.
//!
//! Malformed sequences never wedge it: CAN (0x18) and SUB (0x1A) abort a sequence, and an ESC
//! inside one starts a new one, as xterm does. A string (OSC, DCS...) that never ends is
//! abandoned after [`MAX_STRING`] bytes (a CSI after [`MAX_CSI`]): the stripper returns to the
//! ground state, the rest of the payload shows up as ordinary text, and [`Stripper::take_overlong`]
//! counts the event so the log can say so. Without the cap one stray `ESC ]` would erase the
//! rest of the session from the log. Memory use stays constant. [`Stripper::reset`] returns to
//! the ground state (the log calls it wherever it dropped input).
//!
//! [`Utf8Clean`] runs before and after it in the text log: it makes the bytes valid UTF-8
//! (invalid sequences become U+FFFD), so a raw 8-bit C1 control such as 0x9B (CSI on an 8-bit
//! terminal) cannot reach the log file.

/// A string sequence (OSC, DCS, SOS, PM, APC) longer than this is abandoned.
pub const MAX_STRING: usize = 64 * 1024;
/// A CSI or ESC-intermediate sequence longer than this is abandoned.
pub const MAX_CSI: usize = 4 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum St {
    Ground,
    Esc,
    /// ESC followed by intermediates (0x20..=0x2f), waiting for the final byte (charset designation etc.).
    EscInt,
    Csi,
    Osc,
    /// DCS, SOS, PM, APC: terminated by ST only.
    Str,
    /// Inside Osc/Str, just saw ESC: `\` ends the string, anything else starts a new escape.
    StrEsc,
}

impl St {
    fn is_string(self) -> bool {
        matches!(self, St::Osc | St::Str | St::StrEsc)
    }
}

pub struct Stripper {
    st: St,
    /// The previous byte was 0xC2 (possible UTF-8 C1 control) and has not been resolved yet.
    c2: bool,
    /// Bytes consumed by the sequence in progress.
    seq_len: usize,
    /// Sequences abandoned for being too long since the last [`take_overlong`](Self::take_overlong).
    overlong: u64,
}

impl Default for Stripper {
    fn default() -> Self {
        Stripper::new()
    }
}

impl Stripper {
    pub fn new() -> Stripper {
        Stripper {
            st: St::Ground,
            c2: false,
            seq_len: 0,
            overlong: 0,
        }
    }

    /// Strip `input`, appending what remains to `out`.
    pub fn feed(&mut self, input: &[u8], out: &mut Vec<u8>) {
        let mut i = 0;
        while i < input.len() {
            if self.st == St::Ground && !self.c2 {
                // Fast path: copy the run up to the next ESC or 0xC2.
                let n = memchr::memchr2(0x1b, 0xc2, &input[i..]).unwrap_or(input.len() - i);
                out.extend_from_slice(&input[i..i + n]);
                i += n;
                if i >= input.len() {
                    break;
                }
            }
            self.byte(input[i], out);
            i += 1;
        }
    }

    /// Forget any sequence in progress (input was lost, so its terminator may never come).
    pub fn reset(&mut self) {
        self.st = St::Ground;
        self.c2 = false;
        self.seq_len = 0;
    }

    /// How many sequences were abandoned for being too long since the last call.
    pub fn take_overlong(&mut self) -> u64 {
        std::mem::take(&mut self.overlong)
    }

    /// The input ended; a half-read sequence is dropped (a pending 0xC2 is real text).
    pub fn finish(&mut self, out: &mut Vec<u8>) {
        if self.c2 && self.st == St::Ground {
            out.push(0xc2);
        }
        self.c2 = false;
        self.st = St::Ground;
    }

    fn byte(&mut self, b: u8, out: &mut Vec<u8>) {
        let before = self.st;
        if before != St::Ground {
            self.seq_len += 1;
            let cap = if before.is_string() {
                MAX_STRING
            } else {
                MAX_CSI
            };
            if self.seq_len > cap {
                // Abandon the sequence; this byte is ordinary input again.
                self.st = St::Ground;
                self.c2 = false;
                self.overlong += 1;
            }
        }
        self.step(b, out);
        // A new kind of sequence starts counting from zero.
        if self.st == St::Ground || self.st.is_string() != before.is_string() {
            self.seq_len = 0;
        }
    }

    fn step(&mut self, b: u8, out: &mut Vec<u8>) {
        if self.c2 {
            self.c2 = false;
            if (0x80..=0x9f).contains(&b) {
                self.c1(b);
                return;
            }
            // Not a C1 control: the 0xC2 was ordinary (a lead byte of U+0080..U+00BF).
            if self.st == St::Ground {
                out.push(0xc2);
            }
            // Inside a sequence both bytes are content of it; fall through for `b`.
        }
        match self.st {
            St::Ground => match b {
                0x1b => self.st = St::Esc,
                0xc2 => self.c2 = true,
                _ => out.push(b),
            },
            St::Esc => match b {
                b'[' => self.st = St::Csi,
                b']' => self.st = St::Osc,
                b'P' | b'X' | b'^' | b'_' => self.st = St::Str,
                0x20..=0x2f => self.st = St::EscInt,
                0x1b => {}
                0x18 | 0x1a => self.st = St::Ground,
                0x00..=0x1f => out.push(b),
                _ => self.st = St::Ground,
            },
            St::EscInt => match b {
                0x20..=0x2f => {}
                0x1b => self.st = St::Esc,
                0x18 | 0x1a => self.st = St::Ground,
                0x00..=0x1f => out.push(b),
                _ => self.st = St::Ground,
            },
            St::Csi => match b {
                0x20..=0x3f => {}
                0x40..=0x7e => self.st = St::Ground,
                0x1b => self.st = St::Esc,
                0x18 | 0x1a => self.st = St::Ground,
                0x00..=0x1f => out.push(b),
                // 0x7f and 8-bit bytes: malformed. Give up on the sequence, drop the byte.
                _ => self.st = St::Ground,
            },
            St::Osc => match b {
                0x07 => self.st = St::Ground,
                0x1b => self.st = St::StrEsc,
                0x18 | 0x1a => self.st = St::Ground,
                0xc2 => self.c2 = true,
                _ => {}
            },
            St::Str => match b {
                0x1b => self.st = St::StrEsc,
                0x18 | 0x1a => self.st = St::Ground,
                0xc2 => self.c2 = true,
                _ => {}
            },
            St::StrEsc => {
                if b == b'\\' {
                    self.st = St::Ground;
                } else {
                    self.st = St::Esc;
                    self.step(b, out);
                }
            }
        }
    }

    /// A UTF-8 encoded C1 control (second byte `b` in 0x80..=0x9f).
    fn c1(&mut self, b: u8) {
        match b {
            0x9b => self.st = St::Csi,
            0x9d => self.st = St::Osc,
            0x90 | 0x98 | 0x9e | 0x9f => self.st = St::Str,
            0x9c => {
                if matches!(self.st, St::Osc | St::Str | St::StrEsc) {
                    self.st = St::Ground;
                }
            }
            // Other C1 controls (IND, NEL, ...) carry no text: dropped. Inside a sequence they are ignored.
            _ => {}
        }
    }
}

/// Streaming UTF-8 validation: bytes that are not valid UTF-8 become U+FFFD (one per maximal
/// invalid subpart), and a sequence cut off by the end of a chunk is held for the next one.
/// After this stage no byte 0x80..=0x9F can appear outside a valid multi-byte sequence, so a
/// raw 8-bit C1 control (0x9B is CSI on an 8-bit terminal) never reaches a text log.
#[derive(Debug, Default)]
pub struct Utf8Clean {
    /// An incomplete sequence from the end of the previous chunk (at most 3 bytes).
    held: [u8; 3],
    held_len: u8,
}

impl Utf8Clean {
    pub fn new() -> Utf8Clean {
        Utf8Clean::default()
    }

    pub(crate) fn has_held(&self) -> bool {
        self.held_len > 0
    }

    /// Forget a held partial sequence (input was lost).
    pub fn reset(&mut self) {
        self.held_len = 0;
    }

    pub fn feed(&mut self, mut input: &[u8], out: &mut Vec<u8>) {
        while self.held_len > 0 && !input.is_empty() {
            let h = self.held_len as usize;
            let take = input.len().min(4 - h);
            let mut tmp = [0u8; 4];
            tmp[..h].copy_from_slice(&self.held[..h]);
            tmp[h..h + take].copy_from_slice(&input[..take]);
            let total = h + take;
            match std::str::from_utf8(&tmp[..total]) {
                Ok(s) => {
                    out.extend_from_slice(s.as_bytes());
                    self.held_len = 0;
                    input = &input[take..];
                }
                Err(e) if e.valid_up_to() > 0 => {
                    let v = e.valid_up_to();
                    out.extend_from_slice(&tmp[..v]);
                    self.held_len = 0;
                    input = &input[v - h..];
                }
                Err(e) => match e.error_len() {
                    None => {
                        self.held[h..h + take].copy_from_slice(&input[..take]);
                        self.held_len = total as u8;
                        input = &input[take..];
                    }
                    Some(n) => {
                        out.extend_from_slice("\u{fffd}".as_bytes());
                        if n < h {
                            self.held.copy_within(n..h, 0);
                            self.held_len = (h - n) as u8;
                        } else {
                            self.held_len = 0;
                            input = &input[n - h..];
                        }
                    }
                },
            }
        }
        if !input.is_empty() {
            self.run(input, out);
        }
    }

    fn run(&mut self, mut buf: &[u8], out: &mut Vec<u8>) {
        loop {
            match std::str::from_utf8(buf) {
                Ok(s) => {
                    out.extend_from_slice(s.as_bytes());
                    return;
                }
                Err(e) => {
                    let (good, rest) = buf.split_at(e.valid_up_to());
                    out.extend_from_slice(good);
                    match e.error_len() {
                        Some(n) => {
                            out.extend_from_slice("\u{fffd}".as_bytes());
                            buf = &rest[n..];
                        }
                        None => {
                            // A valid prefix of a longer sequence: wait for the rest.
                            let n = rest.len().min(3);
                            self.held[..n].copy_from_slice(&rest[..n]);
                            self.held_len = n as u8;
                            return;
                        }
                    }
                }
            }
        }
    }

    /// The input ended: a held partial sequence is invalid.
    pub fn finish(&mut self, out: &mut Vec<u8>) {
        if self.held_len > 0 {
            self.held_len = 0;
            out.extend_from_slice("\u{fffd}".as_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strip_chunks(chunks: &[&[u8]]) -> Vec<u8> {
        let mut s = Stripper::new();
        let mut out = Vec::new();
        for c in chunks {
            s.feed(c, &mut out);
        }
        s.finish(&mut out);
        out
    }

    fn strip(s: &[u8]) -> Vec<u8> {
        strip_chunks(&[s])
    }

    const CASES: &[(&[u8], &[u8])] = &[
        (b"plain text", b"plain text"),
        (b"\x1b[31mred\x1b[0m", b"red"),
        (b"\x1b[1;38;5;196mx\x1b[m", b"x"),
        (b"a\x1b[?25lb\x1b[?25hc", b"abc"),
        (b"a\x1b[2;3Hb\x1b[10Ac", b"abc"),
        (b"a\x1b[ qb", b"ab"),
        (b"\x1b]0;window title\x07after", b"after"),
        (
            b"\x1b]8;;http://x.example/\x1b\\link\x1b]8;;\x1b\\",
            b"link",
        ),
        (b"\x1bP1$r0m\x1b\\after", b"after"),
        (b"\x1bPq#0;2;0;0;0#0~~\x1b\\x", b"x"),
        (b"\x1b_Gf=24;AAAA\x1b\\y", b"y"),
        (b"\x1b^private\x1b\\z", b"z"),
        (b"\x1bXsos\x1b\\w", b"w"),
        (b"\x1b(Bplain\x1b)0", b"plain"),
        (b"\x1b=\x1b>k", b"k"),
        (b"\x1b7saved\x1b8", b"saved"),
        (b"line1\r\nline2\ttab", b"line1\r\nline2\ttab"),
        (
            "\u{3053}\u{3093}\u{00a0}x".as_bytes(),
            "\u{3053}\u{3093}\u{00a0}x".as_bytes(),
        ),
        // C1 controls as UTF-8: CSI (C2 9B), OSC (C2 9D) ended by ST (C2 9C).
        (b"\xc2\x9b31mred\xc2\x9b0m", b"red"),
        (b"\xc2\x9dtitle\xc2\x9cok", b"ok"),
        // Aborted and restarted sequences.
        (b"\x1b[31\x18text", b"text"),
        (b"\x1b[31\x1b[32mgreen", b"green"),
        // A short string that never ends is dropped at the end of the stream.
        (b"\x1b]0;never ends", b""),
        // ESC at the very end, and an unterminated CSI.
        (b"abc\x1b", b"abc"),
        (b"abc\x1b[12", b"abc"),
        // A C0 control inside CSI is executed (kept), the sequence continues.
        (b"\x1b[1\n2mx", b"\nx"),
    ];

    #[test]
    fn known_sequences() {
        for (input, want) in CASES {
            assert_eq!(
                strip(input),
                *want,
                "input {:?}",
                String::from_utf8_lossy(input)
            );
        }
    }

    #[test]
    fn every_split_point_of_every_case_gives_the_same_result() {
        for (input, _) in CASES {
            let want = strip(input);
            for k in 0..=input.len() {
                assert_eq!(
                    strip_chunks(&[&input[..k], &input[k..]]),
                    want,
                    "split {k} of {:?}",
                    String::from_utf8_lossy(input)
                );
            }
            let singles: Vec<&[u8]> = input.chunks(1).collect();
            assert_eq!(strip_chunks(&singles), want);
        }
    }

    #[test]
    fn a_whole_stream_in_one_go_or_in_pieces_agrees() {
        let mut all = Vec::new();
        for (i, _) in CASES {
            all.extend_from_slice(i);
        }
        let whole = strip(&all);
        for n in [1usize, 2, 3, 5, 7, 11, 64] {
            let chunks: Vec<&[u8]> = all.chunks(n).collect();
            assert_eq!(strip_chunks(&chunks), whole, "chunk size {n}");
        }
    }

    #[test]
    fn random_bytes_never_panic_and_never_grow() {
        let mut x = 0x9E3779B9u32;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x
        };
        for _ in 0..200 {
            let len = (next() % 400) as usize;
            let data: Vec<u8> = (0..len)
                .map(|_| match next() % 6 {
                    0 => 0x1b,
                    1 => b'[',
                    2 => 0xc2,
                    3 => (0x80 + next() % 0x20) as u8,
                    _ => next() as u8,
                })
                .collect();
            let out = strip(&data);
            assert!(out.len() <= data.len());
            let chunked: Vec<&[u8]> = data.chunks(3).collect();
            assert_eq!(strip_chunks(&chunked), out);
        }
    }

    #[test]
    fn a_lone_c2_at_the_end_is_text() {
        assert_eq!(strip(b"a\xc2"), b"a\xc2");
    }

    #[test]
    fn an_endless_string_is_abandoned_and_text_resumes() {
        for intro in [&b"\x1b]0;"[..], b"\x1bP", b"\x1b_", b"\xc2\x9d"] {
            let mut s = Stripper::new();
            let mut out = Vec::new();
            s.feed(b"before ", &mut out);
            s.feed(intro, &mut out);
            // Far more than the cap, in chunks: the terminator never comes.
            for _ in 0..(MAX_STRING / 1000 + 20) {
                s.feed(&[b'x'; 1000], &mut out);
            }
            s.feed(b"\nafter\n", &mut out);
            s.finish(&mut out);
            let text = String::from_utf8_lossy(&out).into_owned();
            assert!(text.starts_with("before "), "{text:.40}");
            assert!(
                text.contains("after"),
                "the text after an unterminated string must survive ({intro:?})"
            );
            assert!(out.len() < 21_000 + 64 * 1024, "swallowed at most the cap");
            assert_eq!(s.take_overlong(), 1);
            assert_eq!(s.take_overlong(), 0);
        }
    }

    #[test]
    fn an_endless_csi_is_abandoned_too() {
        let mut s = Stripper::new();
        let mut out = Vec::new();
        s.feed(b"\x1b[", &mut out);
        for _ in 0..10 {
            s.feed(&[b'1'; 1000], &mut out);
        }
        s.feed(b"visible\n", &mut out);
        assert!(String::from_utf8_lossy(&out).contains("visible"));
        assert_eq!(s.take_overlong(), 1);
    }

    #[test]
    fn a_long_string_followed_by_a_new_sequence_is_not_cut_short() {
        // 60 000 bytes of OSC payload is under the cap, and the CSI that follows starts counting afresh.
        let mut data = b"\x1b]0;".to_vec();
        data.extend(std::iter::repeat_n(b'x', 60_000));
        data.extend_from_slice(b"\x1b\\\x1b[31mok");
        let mut s = Stripper::new();
        let mut out = Vec::new();
        s.feed(&data, &mut out);
        assert_eq!(out, b"ok");
        assert_eq!(s.take_overlong(), 0);
    }

    #[test]
    fn reset_returns_to_the_ground_state() {
        let mut s = Stripper::new();
        let mut out = Vec::new();
        s.feed(b"\x1b]0;half a title", &mut out);
        s.reset();
        s.feed(b"visible", &mut out);
        assert_eq!(out, b"visible");
    }

    fn clean(chunks: &[&[u8]]) -> Vec<u8> {
        let mut c = Utf8Clean::new();
        let mut out = Vec::new();
        for ch in chunks {
            c.feed(ch, &mut out);
        }
        c.finish(&mut out);
        out
    }

    #[test]
    fn invalid_utf8_becomes_replacement_characters() {
        assert_eq!(clean(&[b"ok"]), b"ok");
        assert_eq!(
            clean(&["h\u{e9}llo \u{1f600}".as_bytes()]),
            "h\u{e9}llo \u{1f600}".as_bytes()
        );
        // A raw 0x9B (8-bit CSI) and the bytes after it.
        assert_eq!(
            String::from_utf8(clean(&[b"a\x9b31mb"])).unwrap(),
            "a\u{fffd}31mb"
        );
        assert_eq!(
            String::from_utf8(clean(&[b"\xff\xfe"])).unwrap(),
            "\u{fffd}\u{fffd}"
        );
        // Overlong encoding of '/', and a UTF-16 surrogate.
        assert_eq!(
            String::from_utf8(clean(&[b"\xc0\xaf"])).unwrap(),
            "\u{fffd}\u{fffd}"
        );
        assert_eq!(
            String::from_utf8(clean(&[b"\xed\xa0\x80"])).unwrap(),
            "\u{fffd}\u{fffd}\u{fffd}"
        );
        // A sequence cut off at the end of the stream.
        assert_eq!(
            String::from_utf8(clean(&[b"x\xe3\x81"])).unwrap(),
            "x\u{fffd}"
        );
    }

    #[test]
    fn a_character_split_across_chunks_is_kept() {
        let s = "\u{3053}\u{3093}".as_bytes();
        for k in 0..=s.len() {
            assert_eq!(clean(&[&s[..k], &s[k..]]), s, "split {k}");
        }
        let singles: Vec<&[u8]> = s.chunks(1).collect();
        assert_eq!(clean(&singles), s);
    }

    #[test]
    fn utf8_clean_output_is_always_valid_and_chunking_does_not_matter() {
        let mut x = 0x1234_5678u32;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x
        };
        for _ in 0..300 {
            let data: Vec<u8> = (0..(next() % 200))
                .map(|_| {
                    if next() % 3 == 0 {
                        0x80 + (next() % 0x80) as u8
                    } else {
                        next() as u8
                    }
                })
                .collect();
            let whole = clean(&[&data]);
            assert!(std::str::from_utf8(&whole).is_ok());
            let pieces: Vec<&[u8]> = data.chunks(3).collect();
            assert_eq!(clean(&pieces), whole);
        }
    }

    #[test]
    fn split_multibyte_utf8_across_chunk_boundary_with_stack_buf() {
        // 2-byte, 3-byte, and 4-byte characters split at every offset, plus trailing large payload.
        let mut payload = "é\u{3053}\u{1f600}".as_bytes().to_vec();
        payload.extend(std::iter::repeat_n(b'a', 1024));
        for cut in 1..12 {
            assert_eq!(
                clean(&[&payload[..cut], &payload[cut..]]),
                payload,
                "cut at {cut}"
            );
        }
        // Held 2-byte prefix followed by an invalid byte then valid ASCII.
        assert_eq!(
            clean(&[b"\xe3\x81", b"Zok"]),
            b"\xef\xbf\xbdZok",
            "broken prefix emits one U+FFFD and preserves following bytes"
        );
        // Held 1-byte prefix completed by 1 byte, followed immediately by an invalid byte.
        assert_eq!(clean(&[b"\xc3", b"\xa9\xffok"]), b"\xc3\xa9\xef\xbf\xbdok");
    }
}
