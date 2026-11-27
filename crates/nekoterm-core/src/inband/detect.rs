//! The detector: sits in the session's output path and recognises the start of a transfer.
//!
//! Signatures (from the public protocol descriptions):
//!
//! * ZMODEM: a hex header `ZPAD ZPAD ZDLE 'B'` followed by the frame type in two hex digits:
//!   `**\x18B00` is ZRQINIT (the remote ran `sz`: it sends, we download) and `**\x18B01` is ZRINIT
//!   (the remote ran `rz`: it receives, we upload).
//! * trzsz: the line `::TRZSZ:TRANSFER:<S|R|D>:<version>:...`. `S`: the remote ran `tsz` (it sends);
//!   `R`: `trz` (it receives); `D`: `trz -d`/directory (it receives a directory).
//!
//! Cost model. Ordinary output is never copied: [`Scan::pass_end`] says how much of the chunk
//! passes through as is. The hot path is one branch-free pass over the bytes looking for the two
//! rare bytes `0x18` and `Z` (it vectorises), plus a look at the last 18 bytes of the chunk. Only
//! when a chunk ends in something that could still become a signature (`*`, `**`, `::TR`, ...)
//! are those few bytes (at most 18) withheld, for at most [`DetectorConfig::hold_timeout`]: the
//! next chunk completes or breaks the match, or the timer ([`Detector::deadline`] /
//! [`Detector::flush`]) hands them back. A signature split across chunks in any way is found.

use super::{Direction, Protocol};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct DetectorConfig {
    pub zmodem: bool,
    pub trzsz: bool,
    /// How long bytes that might be the start of a signature may be withheld (default 30 ms).
    pub hold_timeout: Duration,
}

impl Default for DetectorConfig {
    fn default() -> DetectorConfig {
        DetectorConfig {
            zmodem: true,
            trzsz: true,
            hold_timeout: Duration::from_millis(30),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerKind {
    Zmodem,
    Trzsz,
}

/// A recognised start. The transfer's bytes are `pending` followed by `chunk[offset..]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trigger {
    pub kind: TriggerKind,
    pub protocol: Protocol,
    /// Local direction: `Download` when the remote sends.
    pub direction: Direction,
    /// trzsz: the mode letter (`S`, `R` or `D`).
    pub mode: Option<u8>,
    /// Signature bytes that were withheld from earlier chunks.
    pub pending: Vec<u8>,
    pub offset: usize,
}

/// What to do with one chunk, in this order: show `head`, then `chunk[..pass_end]`; if there is a
/// trigger the transfer takes `trigger.pending` and `chunk[trigger.offset..]`; otherwise any bytes
/// after `pass_end` are withheld by the detector (it returns them later).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Scan {
    pub head: Vec<u8>,
    pub pass_end: usize,
    pub trigger: Option<Trigger>,
    /// Bytes now withheld (informational).
    pub held: usize,
}

const ZSIGS: [&[u8]; 2] = [b"**\x18B00", b"**\x18B01"];
const TSIG: &[u8] = b"::TRZSZ:TRANSFER:";
/// Longest signature: `::TRZSZ:TRANSFER:` + mode + `:`.
const MAXSIG: usize = TSIG.len() + 2;

enum M {
    Full(TriggerKind, Direction, Option<u8>),
    Partial,
    No,
}

pub struct Detector {
    cfg: DetectorConfig,
    hold: Vec<u8>,
    hold_since: Option<Instant>,
}

#[inline]
fn is_cand(b: u8) -> bool {
    b == 0x18 || b == b'Z'
}

/// First candidate byte at or after `from`. The block loop has no early exit, so the compiler
/// turns it into vector compares; only a block that holds a candidate is looked at byte by byte.
fn find_cand(chunk: &[u8], from: usize) -> Option<usize> {
    let mut i = from;
    while i + 32 <= chunk.len() {
        let blk = &chunk[i..i + 32];
        let mut acc = 0u8;
        for &b in blk {
            acc |= is_cand(b) as u8;
        }
        if acc != 0
            && let Some(k) = blk.iter().position(|&b| is_cand(b))
        {
            return Some(i + k);
        }
        i += 32;
    }
    chunk[i.min(chunk.len())..]
        .iter()
        .position(|&b| is_cand(b))
        .map(|k| i + k)
}

impl Detector {
    pub fn new(cfg: DetectorConfig) -> Detector {
        Detector {
            cfg,
            hold: Vec::with_capacity(MAXSIG),
            hold_since: None,
        }
    }

    /// Match a signature starting at `buf[0]`.
    fn match_at(&self, buf: &[u8]) -> M {
        let mut partial = false;
        if self.cfg.zmodem {
            for (i, sig) in ZSIGS.iter().enumerate() {
                let n = sig.len().min(buf.len());
                if buf[..n] == sig[..n] {
                    if buf.len() >= sig.len() {
                        return M::Full(
                            TriggerKind::Zmodem,
                            if i == 0 {
                                Direction::Download
                            } else {
                                Direction::Upload
                            },
                            None,
                        );
                    }
                    partial = true;
                }
            }
        }
        if self.cfg.trzsz {
            let n = TSIG.len().min(buf.len());
            if buf[..n] == TSIG[..n] {
                if buf.len() < TSIG.len() {
                    partial = true;
                } else {
                    match buf.get(TSIG.len()) {
                        None => partial = true,
                        Some(&m @ (b'S' | b'R' | b'D')) => match buf.get(TSIG.len() + 1) {
                            None => partial = true,
                            Some(b':') => {
                                return M::Full(
                                    TriggerKind::Trzsz,
                                    if m == b'S' {
                                        Direction::Download
                                    } else {
                                        Direction::Upload
                                    },
                                    Some(m),
                                );
                            }
                            Some(_) => {}
                        },
                        Some(_) => {}
                    }
                }
            }
        }
        if partial { M::Partial } else { M::No }
    }

    fn trigger(
        &self,
        kind: TriggerKind,
        direction: Direction,
        mode: Option<u8>,
        pending: Vec<u8>,
        offset: usize,
    ) -> Trigger {
        let protocol = if kind == TriggerKind::Zmodem {
            Protocol::Zmodem
        } else {
            Protocol::Trzsz
        };
        Trigger {
            kind,
            protocol,
            direction,
            mode,
            pending,
            offset,
        }
    }

    /// Longest suffix of `chunk` that is a proper prefix of a signature (0 when none).
    fn tail_hold(&self, chunk: &[u8]) -> usize {
        let max = (MAXSIG - 1).min(chunk.len());
        for k in (1..=max).rev() {
            let s = &chunk[chunk.len() - k..];
            let first = s[0];
            if !((self.cfg.zmodem && first == b'*') || (self.cfg.trzsz && first == b':')) {
                continue;
            }
            if matches!(self.match_at(s), M::Partial) {
                return k;
            }
        }
        0
    }

    /// Process one chunk of output.
    pub fn feed(&mut self, chunk: &[u8], now: Instant) -> Scan {
        let mut scan = Scan::default();
        let mut start = 0;
        if !self.hold.is_empty() {
            // Withheld bytes plus the beginning of this chunk: retry the match at every
            // offset inside the withheld bytes (a shorter overlap may now complete).
            let h = self.hold.len();
            let mut comb = std::mem::take(&mut self.hold);
            self.hold_since = None;
            comb.extend_from_slice(&chunk[..chunk.len().min(MAXSIG)]);
            for i in 0..h {
                match self.match_at(&comb[i..]) {
                    M::Full(kind, dir, mode) => {
                        scan.head = comb[..i].to_vec();
                        scan.pass_end = 0;
                        scan.trigger = Some(self.trigger(kind, dir, mode, comb[i..h].to_vec(), 0));
                        return scan;
                    }
                    M::Partial if chunk.len() < MAXSIG => {
                        // Still undecided and the chunk is used up: keep waiting.
                        scan.head = comb[..i].to_vec();
                        self.hold = comb[i..].to_vec();
                        self.hold_since = Some(now);
                        scan.held = self.hold.len();
                        return scan;
                    }
                    M::Partial | M::No => {}
                }
            }
            scan.head = comb[..h].to_vec();
            start = 0;
        }
        let mut from = start;
        while let Some(p) = find_cand(chunk, from) {
            from = p + 1;
            let cands: [usize; 2] = if chunk[p] == 0x18 {
                [2, usize::MAX]
            } else {
                [4, 6]
            };
            for back in cands {
                if back == usize::MAX || p < back {
                    continue;
                }
                let s = p - back;
                if let M::Full(kind, dir, mode) = self.match_at(&chunk[s..]) {
                    scan.pass_end = s;
                    scan.trigger = Some(self.trigger(kind, dir, mode, Vec::new(), s));
                    return scan;
                }
            }
        }
        let k = self.tail_hold(chunk);
        scan.pass_end = chunk.len() - k;
        if k > 0 {
            self.hold.extend_from_slice(&chunk[chunk.len() - k..]);
            self.hold_since = Some(now);
            scan.held = k;
        }
        scan
    }

    /// When withheld bytes must be given back at the latest (`None` when nothing is withheld).
    pub fn deadline(&self) -> Option<Instant> {
        self.hold_since.map(|t| t + self.cfg.hold_timeout)
    }

    /// Give back whatever is withheld (the timer ran out, or the session ended).
    pub fn flush(&mut self) -> Vec<u8> {
        self.hold_since = None;
        std::mem::take(&mut self.hold)
    }

    pub fn is_holding(&self) -> bool {
        !self.hold.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inband::testkit::Rng;

    const ZRQ: &[u8] = b"rz\r**\x18B00000000000000\r\x8a\x11";
    const ZRI: &[u8] = b"**\x18B0100000023be50\r\x8a";
    const TR: &[u8] = b"::TRZSZ:TRANSFER:R:1.1.5:1700000000000\r\n";

    /// Feed `data` in the given chunk sizes; return (output the terminal would show, trigger and the transfer bytes).
    fn run(data: &[u8], sizes: &mut dyn FnMut() -> usize) -> (Vec<u8>, Option<(Trigger, Vec<u8>)>) {
        let mut d = Detector::new(DetectorConfig::default());
        let t0 = Instant::now();
        let mut shown = Vec::new();
        let mut i = 0;
        while i < data.len() {
            let n = sizes().min(data.len() - i).max(1);
            let chunk = &data[i..i + n];
            let sc = d.feed(chunk, t0);
            shown.extend_from_slice(&sc.head);
            shown.extend_from_slice(&chunk[..sc.pass_end]);
            if let Some(t) = sc.trigger {
                let mut xfer = t.pending.clone();
                xfer.extend_from_slice(&chunk[t.offset..]);
                xfer.extend_from_slice(&data[i + n..]);
                return (shown, Some((t, xfer)));
            }
            i += n;
        }
        shown.extend_from_slice(&d.flush());
        (shown, None)
    }

    #[test]
    fn finds_each_signature_whole() {
        let mut one = || usize::MAX;
        let mut data = b"hello\r\n".to_vec();
        data.extend_from_slice(ZRQ);
        let (shown, t) = run(&data, &mut one);
        let (t, x) = t.expect("zrqinit");
        assert_eq!(
            (t.protocol, t.direction),
            (Protocol::Zmodem, Direction::Download)
        );
        assert_eq!(shown, b"hello\r\nrz\r");
        assert!(x.starts_with(b"**\x18B00"));

        let mut one = || usize::MAX;
        let (_, t) = run(ZRI, &mut one);
        assert_eq!(t.unwrap().0.direction, Direction::Upload);

        let mut one = || usize::MAX;
        let (shown, t) = run(&[b"ls\r\n".as_slice(), TR].concat(), &mut one);
        let (t, x) = t.unwrap();
        assert_eq!(
            (t.protocol, t.direction, t.mode),
            (Protocol::Trzsz, Direction::Upload, Some(b'R'))
        );
        assert_eq!(shown, b"ls\r\n");
        assert_eq!(x, TR);
        for (m, dir) in [(b'S', Direction::Download), (b'D', Direction::Upload)] {
            let line = format!("::TRZSZ:TRANSFER:{}:1.1.5:1\r\n", m as char);
            let mut one = || usize::MAX;
            let (_, t) = run(line.as_bytes(), &mut one);
            assert_eq!(t.unwrap().0.direction, dir);
        }
    }

    #[test]
    fn every_split_point_and_every_chunk_size_find_the_same_trigger() {
        for sig_data in [
            [b"abc ".as_slice(), ZRQ, b"tail"].concat(),
            [b"x:y*z ".as_slice(), TR, b"more"].concat(),
            ZRI.to_vec(),
        ] {
            let mut whole = || usize::MAX;
            let (shown_w, t_w) = run(&sig_data, &mut whole);
            let t_w = t_w.unwrap();
            for n in 1..=24 {
                let mut f = move || n;
                let (shown, t) = run(&sig_data, &mut f);
                let t = t.unwrap_or_else(|| panic!("size {n} missed"));
                assert_eq!(shown, shown_w, "size {n}");
                assert_eq!(t.1, t_w.1, "size {n}");
                assert_eq!(
                    (t.0.protocol, t.0.direction, t.0.mode),
                    (t_w.0.protocol, t_w.0.direction, t_w.0.mode)
                );
            }
            let mut rng = Rng::new(5);
            for _ in 0..300 {
                let mut f = || 1 + rng.below(9) as usize;
                let (shown, t) = run(&sig_data, &mut f);
                assert_eq!(shown, shown_w);
                assert_eq!(t.unwrap().1, t_w.1);
            }
        }
    }

    #[test]
    fn near_misses_pass_through_unchanged_for_every_chunking() {
        let cases: Vec<Vec<u8>> = vec![
            b"**\x18B02 not a signature **\x18A **\x18 ** * ::TRZSZ:TRANSFER:X: ::TRZSZ:TRANSFER ::TRZSZ: :::: ::: *** \x18\x18B00".to_vec(),
            b"* ** *** **\x18B0 **\x18B ::TRZSZ:TRANSFER:R ::TRZSZ:TRANSFER:Rx".to_vec(),
            b"ZZZZ TRZSZ:TRANSFER:R:1 :TRZSZ: ::TRZS".to_vec(),
            (0..=255u8).collect(),
        ];
        for data in cases {
            for n in 1..=20 {
                let mut f = move || n;
                let (shown, t) = run(&data, &mut f);
                assert!(t.is_none(), "false trigger at size {n} in {data:?}");
                assert_eq!(shown, data, "size {n}");
            }
            let mut whole = || usize::MAX;
            let (shown, t) = run(&data, &mut whole);
            assert!(t.is_none());
            assert_eq!(shown, data);
        }
    }

    #[test]
    fn overlapping_prefix_is_found_after_a_failed_hold() {
        // A hold of "::" then ":TRZSZ:..." must still find the signature starting one byte later.
        let data = b":::TRZSZ:TRANSFER:S:1.0.0:1\r\n".to_vec();
        for n in 1..=8 {
            let mut f = move || n;
            let (shown, t) = run(&data, &mut f);
            let (t, x) = t.unwrap_or_else(|| panic!("n={n}"));
            assert_eq!(shown, b":");
            assert_eq!(t.mode, Some(b'S'));
            assert_eq!(x, &data[1..]);
        }
        let data = b"***\x18B00".to_vec();
        for n in 1..=7 {
            let mut f = move || n;
            let (shown, t) = run(&data, &mut f);
            assert_eq!(shown, b"*", "n={n}");
            assert!(t.is_some());
        }
    }

    #[test]
    fn random_streams_are_never_altered() {
        let mut rng = Rng::new(99);
        for round in 0..400 {
            let mut data = Vec::new();
            for _ in 0..rng.below(200) {
                let pick = rng.below(12);
                match pick {
                    0 => data.extend_from_slice(b"**"),
                    1 => data.push(0x18),
                    2 => data.extend_from_slice(b"::TRZSZ"),
                    3 => data.extend_from_slice(b":TRANSFER:"),
                    4 => data.extend_from_slice(b"B0"),
                    5 => data.push(b'Z'),
                    _ => data.push(rng.next() as u8),
                }
            }
            // Remove accidental complete signatures so the stream must pass untouched.
            let s = String::from_utf8_lossy(&data).to_string();
            if s.contains("**\u{18}B00")
                || s.contains("**\u{18}B01")
                || s.contains("::TRZSZ:TRANSFER:")
            {
                continue;
            }
            let mut f = || 1 + rng.below(30) as usize;
            let (shown, t) = run(&data, &mut f);
            assert!(t.is_none(), "round {round}");
            assert_eq!(shown, data, "round {round}");
        }
    }

    #[test]
    fn held_bytes_are_returned_by_flush_and_the_deadline_is_set() {
        let mut d = Detector::new(DetectorConfig::default());
        let t0 = Instant::now();
        let sc = d.feed(b"abc**", t0);
        assert_eq!((sc.pass_end, sc.held), (3, 2));
        assert_eq!(d.deadline(), Some(t0 + Duration::from_millis(30)));
        assert_eq!(d.flush(), b"**");
        assert_eq!(d.deadline(), None);
        // Nothing withheld for ordinary output.
        let text = b"plain text with Z and 5:30\n";
        let sc = d.feed(text, t0);
        assert_eq!((sc.pass_end, sc.held), (text.len(), 0));
    }

    #[test]
    fn disabled_protocols_are_not_matched() {
        let mut d = Detector::new(DetectorConfig {
            zmodem: false,
            trzsz: false,
            ..DetectorConfig::default()
        });
        let sc = d.feed(ZRQ, Instant::now());
        assert!(sc.trigger.is_none() && sc.pass_end == ZRQ.len() && sc.held == 0);
        let mut d = Detector::new(DetectorConfig {
            zmodem: true,
            trzsz: false,
            ..DetectorConfig::default()
        });
        assert!(d.feed(TR, Instant::now()).trigger.is_none());
    }
}
