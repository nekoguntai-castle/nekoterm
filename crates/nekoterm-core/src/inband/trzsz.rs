//! trzsz: file transfer through a terminal session (the remote runs `trz` to receive or `tsz` to
//! send). This file implements the client side (the terminal's side) of the protocol, sender and
//! receiver, as sans-IO [`Machine`]s, plus a server-side mode used only by tests.
//!
//! # Consulted
//!
//! No wire description of trzsz is published (the project's site documents only the tools; the
//! repositories' READMEs do not describe the wire format). The protocol below was therefore
//! derived from:
//!
//! * the public `trzsz-libs` / `trzsz-svr` 1.1.7 Python sources from PyPI (read, not copied; the
//!   implementation here is written from scratch), for: the trigger line, the message names and
//!   their payload encodings, the order of the exchange, the JSON keys of the `ACT`, `CFG` and
//!   directory `NAME` messages, the escape table used in binary mode, and how `FAIL`/`fail`/`EXIT`
//!   end a transfer;
//! * black-box runs of the reference `tsz`/`trz` (see `tests/inband_trzsz_interop.rs`).
//!
//! The Go and JavaScript implementations were not consulted and are not tested: they are said to
//! be compatible with the Python tools at protocol version 1, which is what this announces.
//!
//! # The protocol as implemented
//!
//! The remote tool prints `ESC 7 ::TRZSZ:TRANSFER:<mode>:<version>:<id>[:<port>] CR LF`. The mode
//! is `S` (remote `tsz` sends, we receive), `R` (remote `trz` receives, we send) or `D` (`trz -d`:
//! like `R`, directories wanted). The detector hands over the bytes from `::TRZSZ:` on. Every
//! message is one line `#<TYPE>:<payload>\n` (a `\r` before the `\n` and NULs are ignored; text
//! before the `#` of the last `#<LETTERS>:` on a line is junk and ignored, which tolerates
//! terminal echo and multiplexer noise). Payload kinds:
//!
//! * integer: decimal text;
//! * string / binary / JSON: base64 (standard alphabet) of a zlib stream of the bytes (JSON is
//!   UTF-8). This side writes zlib streams made of stored blocks (no compression work); it reads any
//!   zlib stream (own inflate);
//! * `DATA` in base64 mode: base64(zlib(chunk)); in binary mode: `#DATA:<n>\n` followed by exactly
//!   `n` raw bytes (the chunk after escaping, no newline).
//!
//! Exchange (client = us): `ACT` (client -> remote: `{lang, confirm, version, support_dir,
//! protocol:1[, binary:false]}`), `CFG` (remote -> client: `{binary, directory, bufsize, timeout,
//! overwrite, quiet, escape_chars:[[raw, escaped],...], protocol, ...}`), `NUM:<n>` (sender ->
//! receiver, receiver answers `SUCC:<n>`), then per entry: `NAME` (string, or JSON `{path_id,
//! path_name:[components], is_dir}` when `directory` is set; answered by `SUCC:<string>` with the
//! local name); for files: `SIZE:<n>` (answered `SUCC:<n>`), `DATA` chunks (each answered
//! `SUCC:<chunk length>`), `MD5:<binary digest>` (answered `SUCC:<binary digest>`); finally the
//! client sends `EXIT:<string>` (the remote prints that text on download). Either side ends early
//! with `FAIL:`/`fail:<string>` (lower case: no stack trace expected); that is also what
//! [`Control::Cancel`] sends (`fail`, "Stopped"). The escape table of binary mode comes from the
//! receiving side in `CFG` (`0xEE` -> `EE EE`, `0x7E` -> `EE 31`, and with `-e` the control
//! characters `EE 41`...); the sender applies it, the receiver undoes it.
//!
//! # Behaviour notes
//!
//! * Resume: trzsz has none, and this side never resumes a received file.
//! * Skip: the protocol cannot skip a file the sender announced. [`Control::Skip`] on the
//!   receiver stops writing the current file (the rest is read and discarded, result `Skipped`);
//!   on the sender it is ignored. A [`SinkOpen::Skip`] answer is handled the same way.
//! * Binary mode is accepted only on an 8-bit clean pipe (`props.eight_bit`); a pipe that needs
//!   control-character escaping ([`PipeProps::escape_ctl`]) additionally requires the remote's escape
//!   table to cover XON, XOFF and CR. The `ACT` says `binary:false` when the pipe is not clean.
//! * Text mode chunks come as one line; chunks and lines are capped (16 MiB of data, a 24 MiB
//!   line) so memory is bounded by about 60 MiB at the worst, usually far less.
//! * Directory transfers refuse (never repair) a path component with a separator, `.`, `..` or
//!   an empty name; the batch ends in `Failed(BadName)` with `fail` sent to the remote.

use super::common::{Batch, Watchdog};
use super::names::{MAX_PATH_DEPTH, sanitize_name, sanitize_rel_path};
use super::*;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use std::collections::VecDeque;

const TRIGGER: &[u8] = b"::TRZSZ:TRANSFER:";
/// Largest chunk of file data accepted in one `DATA` message.
const MAX_CHUNK: usize = 16 << 20;
/// Longest line other than a `DATA` line.
const MAX_LINE: usize = 64 << 10;
/// Longest `DATA` line (base64 of a zlib stream of up to `MAX_CHUNK` bytes).
const MAX_DATA_LINE: usize = MAX_CHUNK / 3 * 4 + (MAX_CHUNK >> 10) + 4096;
/// Longest binary payload (a chunk after escaping).
const MAX_BIN: usize = MAX_CHUNK * 2 + 4096;
/// Bytes of ignored text tolerated before the transfer is declared broken.
const JUNK_CAP: usize = 256 << 10;
/// Our own chunk sizes when sending: start and ceiling.
const SEND_CHUNK_START: usize = 16 << 10;
const SEND_CHUNK_MAX: usize = 256 << 10;
/// Output per `pump`.
const PUMP_BYTES: usize = 48 << 10;
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// What to send to the remote when the caller declines the offer: `ACT` with `confirm:false`
/// (the remote tool then exits with "Cancelled").
pub fn decline_bytes() -> Vec<u8> {
    line_out("ACT", &enc_str(act_json(false, true).as_bytes()))
}

// =================================================================================================
// small codecs: zlib (stored writer, full reader), base64, JSON, MD5
// =================================================================================================

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for ch in data.chunks(5552) {
        for &x in ch {
            a += x as u32;
            b += a;
        }
        a %= 65521;
        b %= 65521;
    }
    (b << 16) | a
}

/// A valid zlib stream holding `data` in stored blocks.
fn zlib_stored(data: &[u8]) -> Vec<u8> {
    let mut o = Vec::with_capacity(data.len() + data.len() / 65535 * 5 + 16);
    o.extend_from_slice(&[0x78, 0x01]);
    if data.is_empty() {
        o.extend_from_slice(&[1, 0, 0, 0xff, 0xff]);
    }
    let mut it = data.chunks(65535).peekable();
    while let Some(c) = it.next() {
        let last = it.peek().is_none();
        o.push(last as u8);
        o.extend_from_slice(&(c.len() as u16).to_le_bytes());
        o.extend_from_slice(&(!(c.len() as u16)).to_le_bytes());
        o.extend_from_slice(c);
    }
    o.extend_from_slice(&adler32(data).to_be_bytes());
    o
}

struct Bits<'a> {
    d: &'a [u8],
    pos: usize,
    bit: u32,
    nbits: u32,
}

impl Bits<'_> {
    fn need(&mut self, n: u32) -> Result<(), ()> {
        while self.nbits < n {
            let b = *self.d.get(self.pos).ok_or(())?;
            self.pos += 1;
            self.bit |= (b as u32) << self.nbits;
            self.nbits += 8;
        }
        Ok(())
    }
    fn get(&mut self, n: u32) -> Result<u32, ()> {
        if n == 0 {
            return Ok(0);
        }
        self.need(n)?;
        let v = self.bit & ((1u32 << n) - 1);
        self.bit >>= n;
        self.nbits -= n;
        Ok(v)
    }
}

struct Huff {
    count: [u16; 16],
    sym: Vec<u16>,
}

fn huff(lengths: &[u8]) -> Result<Huff, ()> {
    let mut count = [0u16; 16];
    for &l in lengths {
        count[l as usize & 15] += 1;
    }
    let mut left: i32 = 1;
    for &c in &count[1..] {
        left = (left << 1) - c as i32;
        if left < 0 {
            return Err(());
        }
    }
    let mut offs = [0u16; 16];
    for i in 1..15 {
        offs[i + 1] = offs[i] + count[i];
    }
    let mut sym = vec![0u16; lengths.len()];
    for (s, &l) in lengths.iter().enumerate() {
        if l != 0 {
            sym[offs[l as usize] as usize] = s as u16;
            offs[l as usize] += 1;
        }
    }
    Ok(Huff { count, sym })
}

fn decode_sym(b: &mut Bits, h: &Huff) -> Result<u16, ()> {
    let (mut code, mut first, mut index) = (0i32, 0i32, 0i32);
    for len in 1..16 {
        code |= b.get(1)? as i32;
        let count = h.count[len] as i32;
        if code - count < first {
            return h
                .sym
                .get((index + (code - first)) as usize)
                .copied()
                .ok_or(());
        }
        index += count;
        first += count;
        first <<= 1;
        code <<= 1;
    }
    Err(())
}

const LBASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LEXT: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DBASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DEXT: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

fn inflate_codes(
    b: &mut Bits,
    out: &mut Vec<u8>,
    max: usize,
    lit: &Huff,
    dist: &Huff,
) -> Result<(), ()> {
    loop {
        let s = decode_sym(b, lit)? as usize;
        if s < 256 {
            if out.len() >= max {
                return Err(());
            }
            out.push(s as u8);
        } else if s == 256 {
            return Ok(());
        } else {
            let s = s - 257;
            if s >= 29 {
                return Err(());
            }
            let len = LBASE[s] as usize + b.get(LEXT[s] as u32)? as usize;
            let ds = decode_sym(b, dist)? as usize;
            if ds >= 30 {
                return Err(());
            }
            let d = DBASE[ds] as usize + b.get(DEXT[ds] as u32)? as usize;
            if d > out.len() || out.len() + len > max {
                return Err(());
            }
            for _ in 0..len {
                let x = out[out.len() - d];
                out.push(x);
            }
        }
    }
}

/// Decompress a zlib stream, refusing more than `max` bytes of output and checking the Adler-32.
fn zlib_decode(d: &[u8], max: usize) -> Result<Vec<u8>, ()> {
    if d.len() < 6
        || d[0] & 0x0f != 8
        || !((d[0] as u32) << 8 | d[1] as u32).is_multiple_of(31)
        || d[1] & 0x20 != 0
    {
        return Err(());
    }
    let mut b = Bits {
        d,
        pos: 2,
        bit: 0,
        nbits: 0,
    };
    let mut out = Vec::new();
    loop {
        let last = b.get(1)?;
        match b.get(2)? {
            0 => {
                b.bit = 0;
                b.nbits = 0;
                let len =
                    u16::from_le_bytes([*d.get(b.pos).ok_or(())?, *d.get(b.pos + 1).ok_or(())?])
                        as usize;
                let nlen = u16::from_le_bytes([
                    *d.get(b.pos + 2).ok_or(())?,
                    *d.get(b.pos + 3).ok_or(())?,
                ]);
                if nlen != !(len as u16) {
                    return Err(());
                }
                let s = d.get(b.pos + 4..b.pos + 4 + len).ok_or(())?;
                if out.len() + len > max {
                    return Err(());
                }
                out.extend_from_slice(s);
                b.pos += 4 + len;
            }
            1 => {
                let mut l = [0u8; 288];
                for (i, x) in l.iter_mut().enumerate() {
                    *x = match i {
                        0..=143 => 8,
                        144..=255 => 9,
                        256..=279 => 7,
                        _ => 8,
                    };
                }
                inflate_codes(&mut b, &mut out, max, &huff(&l)?, &huff(&[5u8; 30])?)?;
            }
            2 => {
                let nlen = b.get(5)? as usize + 257;
                let ndist = b.get(5)? as usize + 1;
                let ncode = b.get(4)? as usize + 4;
                if nlen > 286 || ndist > 30 {
                    return Err(());
                }
                const ORDER: [usize; 19] = [
                    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
                ];
                let mut cl = [0u8; 19];
                for &o in ORDER.iter().take(ncode) {
                    cl[o] = b.get(3)? as u8;
                }
                let clh = huff(&cl)?;
                let mut lens = vec![0u8; nlen + ndist];
                let mut i = 0;
                while i < nlen + ndist {
                    let s = decode_sym(&mut b, &clh)?;
                    if s < 16 {
                        lens[i] = s as u8;
                        i += 1;
                    } else {
                        let (v, rep) = match s {
                            16 => {
                                if i == 0 {
                                    return Err(());
                                }
                                (lens[i - 1], 3 + b.get(2)? as usize)
                            }
                            17 => (0, 3 + b.get(3)? as usize),
                            _ => (0, 11 + b.get(7)? as usize),
                        };
                        if i + rep > nlen + ndist {
                            return Err(());
                        }
                        for _ in 0..rep {
                            lens[i] = v;
                            i += 1;
                        }
                    }
                }
                if lens[256] == 0 {
                    return Err(());
                }
                inflate_codes(
                    &mut b,
                    &mut out,
                    max,
                    &huff(&lens[..nlen])?,
                    &huff(&lens[nlen..])?,
                )?;
            }
            _ => return Err(()),
        }
        if last == 1 {
            break;
        }
    }
    // Whole bytes consumed so far (the bit buffer holds only unread bits of the last byte).
    let end = b.pos - (b.nbits / 8) as usize;
    let sum = d.get(end..end + 4).ok_or(())?;
    if u32::from_be_bytes([sum[0], sum[1], sum[2], sum[3]]) != adler32(&out) {
        return Err(());
    }
    Ok(out)
}

fn enc_str(data: &[u8]) -> String {
    B64.encode(zlib_stored(data))
}

fn dec_str(payload: &[u8], max: usize) -> Result<Vec<u8>, ()> {
    let t: Vec<u8> = payload
        .iter()
        .copied()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    let raw = B64.decode(&t).map_err(|_| ())?;
    zlib_decode(&raw, max)
}

fn line_out(typ: &str, payload: &str) -> Vec<u8> {
    let mut v = Vec::with_capacity(payload.len() + typ.len() + 3);
    v.push(b'#');
    v.extend_from_slice(typ.as_bytes());
    v.push(b':');
    v.extend_from_slice(payload.as_bytes());
    v.push(b'\n');
    v
}

// ----- JSON (just enough: small, bounded) --------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum J {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<J>),
    Obj(Vec<(String, J)>),
}

impl J {
    fn get(&self, k: &str) -> Option<&J> {
        match self {
            J::Obj(v) => v.iter().find(|(n, _)| n == k).map(|(_, v)| v),
            _ => None,
        }
    }
    fn as_u64(&self) -> Option<u64> {
        match self {
            J::Num(n) if n.is_finite() && *n >= 0.0 && n.fract() == 0.0 && *n < 1.8e19 => {
                Some(*n as u64)
            }
            _ => None,
        }
    }
}

struct JP<'a> {
    s: &'a [u8],
    i: usize,
}

impl JP<'_> {
    fn ws(&mut self) {
        while self.i < self.s.len() && matches!(self.s[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }
    fn lit(&mut self, w: &[u8]) -> Result<(), ()> {
        if self.s[self.i..].starts_with(w) {
            self.i += w.len();
            Ok(())
        } else {
            Err(())
        }
    }
    fn value(&mut self, depth: u32) -> Result<J, ()> {
        if depth > 8 {
            return Err(());
        }
        self.ws();
        match *self.s.get(self.i).ok_or(())? {
            b'n' => self.lit(b"null").map(|_| J::Null),
            b't' => self.lit(b"true").map(|_| J::Bool(true)),
            b'f' => self.lit(b"false").map(|_| J::Bool(false)),
            b'"' => self.string().map(J::Str),
            b'[' => {
                self.i += 1;
                let mut v = Vec::new();
                loop {
                    self.ws();
                    if self.s.get(self.i) == Some(&b']') {
                        self.i += 1;
                        return Ok(J::Arr(v));
                    }
                    if !v.is_empty() {
                        if self.s.get(self.i) != Some(&b',') {
                            return Err(());
                        }
                        self.i += 1;
                    }
                    if v.len() > 4096 {
                        return Err(());
                    }
                    v.push(self.value(depth + 1)?);
                }
            }
            b'{' => {
                self.i += 1;
                let mut v: Vec<(String, J)> = Vec::new();
                loop {
                    self.ws();
                    if self.s.get(self.i) == Some(&b'}') {
                        self.i += 1;
                        return Ok(J::Obj(v));
                    }
                    if !v.is_empty() {
                        if self.s.get(self.i) != Some(&b',') {
                            return Err(());
                        }
                        self.i += 1;
                        self.ws();
                    }
                    if v.len() > 256 {
                        return Err(());
                    }
                    let k = self.string()?;
                    self.ws();
                    if self.s.get(self.i) != Some(&b':') {
                        return Err(());
                    }
                    self.i += 1;
                    v.push((k, self.value(depth + 1)?));
                }
            }
            b'-' | b'0'..=b'9' => {
                let st = self.i;
                while self.i < self.s.len()
                    && matches!(
                        self.s[self.i],
                        b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9'
                    )
                {
                    self.i += 1;
                }
                std::str::from_utf8(&self.s[st..self.i])
                    .ok()
                    .and_then(|t| t.parse::<f64>().ok())
                    .map(J::Num)
                    .ok_or(())
            }
            _ => Err(()),
        }
    }
    fn hex4(&mut self) -> Result<u32, ()> {
        let h = self.s.get(self.i..self.i + 4).ok_or(())?;
        self.i += 4;
        u32::from_str_radix(std::str::from_utf8(h).map_err(|_| ())?, 16).map_err(|_| ())
    }
    fn string(&mut self) -> Result<String, ()> {
        if self.s.get(self.i) != Some(&b'"') {
            return Err(());
        }
        self.i += 1;
        let mut out: Vec<u8> = Vec::new();
        loop {
            let c = *self.s.get(self.i).ok_or(())?;
            self.i += 1;
            match c {
                b'"' => return String::from_utf8(out).map_err(|_| ()),
                b'\\' => {
                    let e = *self.s.get(self.i).ok_or(())?;
                    self.i += 1;
                    let ch = match e {
                        b'"' => '"',
                        b'\\' => '\\',
                        b'/' => '/',
                        b'b' => '\u{8}',
                        b'f' => '\u{c}',
                        b'n' => '\n',
                        b'r' => '\r',
                        b't' => '\t',
                        b'u' => {
                            let mut u = self.hex4()?;
                            if (0xd800..0xdc00).contains(&u) {
                                if self.s.get(self.i..self.i + 2) != Some(b"\\u") {
                                    return Err(());
                                }
                                self.i += 2;
                                let lo = self.hex4()?;
                                if !(0xdc00..0xe000).contains(&lo) {
                                    return Err(());
                                }
                                u = 0x10000 + ((u - 0xd800) << 10) + (lo - 0xdc00);
                            }
                            char::from_u32(u).ok_or(())?
                        }
                        _ => return Err(()),
                    };
                    let mut b = [0u8; 4];
                    out.extend_from_slice(ch.encode_utf8(&mut b).as_bytes());
                }
                c if c < 0x20 => return Err(()),
                c => out.push(c),
            }
        }
    }
}

fn json_parse(s: &[u8]) -> Result<J, ()> {
    if s.len() > 256 << 10 {
        return Err(());
    }
    let mut p = JP { s, i: 0 };
    let v = p.value(0)?;
    p.ws();
    if p.i != s.len() {
        return Err(());
    }
    Ok(v)
}

fn json_str(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

// ----- MD5 (RFC 1321) ----------------------------------------------------------------------------

#[derive(Clone)]
struct Md5 {
    s: [u32; 4],
    buf: [u8; 64],
    n: usize,
    len: u64,
    k: [u32; 64],
}

const MD5_S: [u32; 64] = [
    7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9,
    14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10, 15,
    21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
];

impl Md5 {
    fn new() -> Md5 {
        let mut k = [0u32; 64];
        for (i, x) in k.iter_mut().enumerate() {
            *x = ((i as f64 + 1.0).sin().abs() * 4294967296.0) as u32;
        }
        Md5 {
            s: [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476],
            buf: [0; 64],
            n: 0,
            len: 0,
            k,
        }
    }
    fn block(&mut self, b: &[u8]) {
        let mut m = [0u32; 16];
        for (i, w) in m.iter_mut().enumerate() {
            *w = u32::from_le_bytes([b[i * 4], b[i * 4 + 1], b[i * 4 + 2], b[i * 4 + 3]]);
        }
        let [mut a, mut bb, mut c, mut d] = self.s;
        for (i, &sh) in MD5_S.iter().enumerate() {
            let (f, g) = match i / 16 {
                0 => ((bb & c) | (!bb & d), i),
                1 => ((d & bb) | (!d & c), (5 * i + 1) % 16),
                2 => (bb ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (bb | !d), (7 * i) % 16),
            };
            let t = a.wrapping_add(f).wrapping_add(self.k[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = bb;
            bb = bb.wrapping_add(t.rotate_left(sh));
        }
        self.s[0] = self.s[0].wrapping_add(a);
        self.s[1] = self.s[1].wrapping_add(bb);
        self.s[2] = self.s[2].wrapping_add(c);
        self.s[3] = self.s[3].wrapping_add(d);
    }
    fn update(&mut self, mut d: &[u8]) {
        self.len = self.len.wrapping_add(d.len() as u64);
        if self.n > 0 {
            let t = (64 - self.n).min(d.len());
            self.buf[self.n..self.n + t].copy_from_slice(&d[..t]);
            self.n += t;
            d = &d[t..];
            if self.n == 64 {
                let b = self.buf;
                self.block(&b);
                self.n = 0;
            }
        }
        while d.len() >= 64 {
            self.block(&d[..64]);
            d = &d[64..];
        }
        if !d.is_empty() {
            self.buf[..d.len()].copy_from_slice(d);
            self.n = d.len();
        }
    }
    fn finish(mut self) -> [u8; 16] {
        let bits = self.len.wrapping_mul(8);
        let mut pad = vec![0x80u8];
        while (self.n + pad.len()) % 64 != 56 {
            pad.push(0);
        }
        pad.extend_from_slice(&bits.to_le_bytes());
        let l = self.len;
        self.update(&pad);
        self.len = l;
        let mut o = [0u8; 16];
        for (i, w) in self.s.iter().enumerate() {
            o[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
        }
        o
    }
}

// =================================================================================================
// escape table and configuration
// =================================================================================================

#[derive(Debug, Clone, Default)]
struct Esc {
    /// (raw byte, escaped sequence)
    pairs: Vec<(u8, Vec<u8>)>,
    raw: Vec<bool>,
    first: Vec<bool>,
}

impl Esc {
    fn new(pairs: Vec<(u8, Vec<u8>)>) -> Esc {
        let mut raw = vec![false; 256];
        let mut first = vec![false; 256];
        for (r, s) in &pairs {
            raw[*r as usize] = true;
            if let Some(&f) = s.first() {
                first[f as usize] = true;
            }
        }
        Esc { pairs, raw, first }
    }
    fn escape(&self, data: &[u8], out: &mut Vec<u8>) {
        if self.pairs.is_empty() {
            out.extend_from_slice(data);
            return;
        }
        for &b in data {
            if self.raw[b as usize]
                && let Some((_, s)) = self.pairs.iter().find(|(r, _)| *r == b)
            {
                out.extend_from_slice(s);
                continue;
            }
            out.push(b);
        }
    }
    fn unescape(&self, data: &[u8]) -> Vec<u8> {
        if self.pairs.is_empty() {
            return data.to_vec();
        }
        let mut out = Vec::with_capacity(data.len());
        let mut i = 0;
        while i < data.len() {
            if self.first[data[i] as usize]
                && let Some((r, s)) = self.pairs.iter().find(|(_, s)| data[i..].starts_with(s))
            {
                out.push(*r);
                i += s.len();
                continue;
            }
            out.push(data[i]);
            i += 1;
        }
        out
    }
    fn covers(&self, b: u8) -> bool {
        self.raw[b as usize]
    }
}

#[derive(Debug, Clone)]
struct Cfg {
    binary: bool,
    directory: bool,
    bufsize: u64,
    esc: Esc,
}

fn latin1(s: &str) -> Option<Vec<u8>> {
    s.chars().map(|c| u8::try_from(c as u32).ok()).collect()
}

fn parse_cfg(j: &J) -> Result<Cfg, String> {
    let flag = |k: &str| matches!(j.get(k), Some(J::Bool(true)));
    let mut pairs = Vec::new();
    if let Some(J::Arr(a)) = j.get("escape_chars") {
        for p in a {
            let J::Arr(p) = p else {
                return Err("bad escape_chars".into());
            };
            let (Some(J::Str(r)), Some(J::Str(s))) = (p.first(), p.get(1)) else {
                return Err("bad escape_chars".into());
            };
            let (Some(r), Some(s)) = (latin1(r), latin1(s)) else {
                return Err("bad escape_chars".into());
            };
            if r.len() != 1 || s.is_empty() || s.len() > 8 || pairs.len() >= 64 {
                return Err("unsupported escape table".into());
            }
            pairs.push((r[0], s));
        }
    }
    if let Some(J::Str(nl)) = j.get("newline")
        && nl != "\n"
    {
        return Err("unsupported newline setting".into());
    }
    let bufsize = j
        .get("bufsize")
        .and_then(J::as_u64)
        .unwrap_or(10 << 20)
        .clamp(1024, 1 << 30);
    Ok(Cfg {
        binary: flag("binary"),
        directory: flag("directory"),
        bufsize,
        esc: Esc::new(pairs),
    })
}

fn act_json(confirm: bool, binary_ok: bool) -> String {
    let mut s = format!(
        "{{\"lang\":\"rs\",\"confirm\":{confirm},\"version\":{},\"support_dir\":true,\"protocol\":1",
        json_str(VERSION)
    );
    if !binary_ok {
        s.push_str(",\"binary\":false");
    }
    s.push('}');
    s
}

/// Make remote text safe and short for a message: no control, format or bidi characters, 200 at most.
fn tidy(s: &str) -> String {
    super::names::display_text(s, super::names::MAX_TEXT_CHARS)
}

/// Configuration a test server announces.
#[doc(hidden)]
#[derive(Debug, Clone)]
pub struct ServerCfg {
    pub binary: bool,
    pub escape_all: bool,
    pub directory: bool,
    pub bufsize: u64,
}

impl Default for ServerCfg {
    fn default() -> ServerCfg {
        ServerCfg {
            binary: false,
            escape_all: false,
            directory: false,
            bufsize: 10 << 20,
        }
    }
}

fn server_cfg_json(c: &ServerCfg, send_side: bool) -> String {
    // The receiving side announces the escape table; a sending server (tsz) sends none.
    let mut s = String::from("{\"lang\":\"py\"");
    if c.binary {
        s.push_str(",\"binary\":true,\"escape_chars\":[");
        if !send_side {
            let mut pairs: Vec<(u32, Vec<u32>)> =
                vec![(0xee, vec![0xee, 0xee]), (0x7e, vec![0xee, 0x31])];
            if c.escape_all {
                for (i, ch) in [
                    0x02u32, 0x0d, 0x10, 0x11, 0x13, 0x18, 0x1b, 0x1d, 0x8d, 0x90, 0x91, 0x93, 0x9d,
                ]
                .into_iter()
                .enumerate()
                {
                    pairs.push((ch, vec![0xee, 0x41 + i as u32]));
                }
            }
            let t: Vec<String> = pairs
                .iter()
                .map(|(r, e)| {
                    format!(
                        "[\"\\u{:04x}\",\"{}\"]",
                        r,
                        e.iter().map(|x| format!("\\u{x:04x}")).collect::<String>()
                    )
                })
                .collect();
            s.push_str(&t.join(","));
        }
        s.push(']');
    }
    if c.directory {
        s.push_str(",\"directory\":true");
    }
    s.push_str(&format!(
        ",\"bufsize\":{},\"timeout\":20,\"protocol\":1}}",
        c.bufsize
    ));
    s
}

// =================================================================================================
// the machine
// =================================================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum St {
    // handshake
    Trigger,
    ActWait,
    CfgWait,
    // receiving data
    RNum,
    RName,
    RSize,
    RData,
    RMd5,
    // sending data
    SNumAck,
    SNameAck,
    SSizeAck,
    SSending,
    SDataAck,
    SMd5Ack,
    Over,
}

enum Path {
    Recv(RecvPath),
    Send(SendPath),
}

struct RecvPath {
    sink: Box<dyn FileSink>,
    entries: u64,
    seen: u64,
    meta: FileMeta,
    size: u64,
    step: u64,
    md5: Md5,
    open: bool,
    discard: bool,
    local_names: Vec<String>,
}

struct SendPath {
    files: VecDeque<OutFile>,
    total: usize,
    cur: Option<OutFile>,
    announced: usize,
    top_ids: Vec<(String, u64)>,
    size: u64,
    step: u64,
    md5: Md5,
    chunk: usize,
    pending: Vec<u8>,
    pending_off: usize,
    pending_raw: usize,
    last_len: usize,
}

struct Trz {
    path: Path,
    server: Option<ServerCfg>,
    props: PipeProps,
    limits: Limits,
    st: St,
    phase: Phase,
    cfg: Option<Cfg>,
    buf: Vec<u8>,
    scan: usize,
    bin_need: Option<usize>,
    batch: Batch,
    wd: Watchdog,
    junk: usize,
    rest: Vec<u8>,
    sent_trigger: bool,
}

/// Find the last `#<letters>:` on a line; returns the type and the payload.
fn classify(line: &[u8]) -> Option<(&str, &[u8])> {
    let mut end = line.len();
    while let Some(h) = line[..end].iter().rposition(|&b| b == b'#') {
        let rest = &line[h + 1..];
        let l = rest
            .iter()
            .take_while(|b| b.is_ascii_alphanumeric())
            .count();
        if l > 0 && l < 16 && rest[0].is_ascii_alphabetic() && rest.get(l) == Some(&b':') {
            // Safe: ASCII letters only.
            return std::str::from_utf8(&rest[..l])
                .ok()
                .map(|t| (t, &rest[l + 1..]));
        }
        end = h;
    }
    None
}

impl Trz {
    fn new(
        path: Path,
        props: PipeProps,
        limits: Limits,
        start: Instant,
        server: Option<ServerCfg>,
    ) -> Trz {
        let stall = limits.stall_timeout;
        Trz {
            path,
            st: if server.is_some() {
                St::ActWait
            } else {
                St::Trigger
            },
            server,
            props,
            limits,
            phase: Phase::Running,
            cfg: None,
            buf: Vec::new(),
            scan: 0,
            bin_need: None,
            batch: Batch::new(),
            wd: Watchdog::new(start, stall),
            junk: 0,
            rest: Vec::new(),
            sent_trigger: false,
        }
    }

    fn is_recv(&self) -> bool {
        matches!(self.path, Path::Recv(_))
    }

    // ----- ending -------------------------------------------------------------------------------

    /// Close the file in flight (if any) as failed with `why`.
    fn drop_current(&mut self, io: &mut Io, why: &FailReason) {
        match &mut self.path {
            Path::Recv(r) => {
                if r.open {
                    let _ = r.sink.finish(false);
                    r.open = false;
                }
            }
            Path::Send(s) => {
                s.cur = None;
            }
        }
        if self.batch.in_file() {
            self.batch.end_file(io, FileResult::Failed(why.clone()));
        }
    }

    /// End the transfer with a failure. `tell`: the text to send the remote as `fail` (None: send nothing).
    fn fail(&mut self, io: &mut Io, why: FailReason, tell: Option<&str>) {
        if self.phase != Phase::Running {
            return;
        }
        self.drop_current(io, &why);
        if let Some(t) = tell {
            self.flush_partial_chunk(io);
            io.out
                .extend_from_slice(&line_out("fail", &enc_str(t.as_bytes())));
        }
        if let Path::Recv(r) = &mut self.path {
            r.sink.transfer_over(false);
        }
        io.events.push(TransferEvent::Failed(why));
        self.phase = Phase::Aborted;
        self.st = St::Over;
        self.buf = Vec::new();
    }

    fn done(&mut self, io: &mut Io) {
        if self.phase != Phase::Running {
            return;
        }
        let n = self.batch.ok;
        let msg = format!("Saved {n} file(s)");
        io.out
            .extend_from_slice(&line_out("EXIT", &enc_str(msg.as_bytes())));
        if let Path::Recv(r) = &mut self.path {
            r.sink.transfer_over(true);
        }
        io.events.push(self.batch.finished());
        self.phase = Phase::Done;
        self.st = St::Over;
        // What the remote printed after the point where it stopped talking is the terminal's.
        self.rest = std::mem::take(&mut self.buf);
    }

    /// Binary mode: a chunk already announced with its length must be completed before a `fail`
    /// line, or the remote would read the line as data.
    fn flush_partial_chunk(&mut self, io: &mut Io) {
        if let Path::Send(s) = &mut self.path
            && s.pending_off < s.pending.len()
        {
            io.out.extend_from_slice(&s.pending[s.pending_off..]);
            s.pending_off = s.pending.len();
        }
    }

    fn remote_stop(&mut self, io: &mut Io, payload: &[u8]) {
        let text = dec_str(payload, 4096)
            .map(|b| tidy(&String::from_utf8_lossy(&b)))
            .unwrap_or_default();
        self.fail(io, FailReason::RemoteCancelled(text), None);
    }

    // ----- input framing ------------------------------------------------------------------------

    fn process(&mut self, io: &mut Io) {
        loop {
            if self.phase != Phase::Running {
                self.rest.append(&mut self.buf);
                return;
            }
            if let Some(n) = self.bin_need {
                if self.buf.len() < n {
                    return;
                }
                let payload: Vec<u8> = self.buf.drain(..n).collect();
                self.bin_need = None;
                self.scan = 0;
                self.on_data(io, payload, true);
                continue;
            }
            let from = self.scan.min(self.buf.len());
            let Some(p) = self.buf[from..].iter().position(|&b| b == b'\n') else {
                self.scan = self.buf.len();
                let cap = if self.st == St::RData || self.buf.starts_with(b"#DATA:") {
                    MAX_DATA_LINE
                } else {
                    MAX_LINE
                };
                if self.buf.len() > cap {
                    self.fail(
                        io,
                        FailReason::Protocol("message line too long".into()),
                        Some("Protocol error: line too long"),
                    );
                }
                return;
            };
            let end = from + p;
            let mut line: Vec<u8> = self.buf.drain(..=end).collect();
            self.scan = 0;
            line.pop();
            while matches!(line.last(), Some(b'\r' | 0)) {
                line.pop();
            }
            self.on_line(io, &line);
        }
    }

    fn on_line(&mut self, io: &mut Io, line: &[u8]) {
        // The trigger line has no `#TYPE:` form.
        if self.st == St::Trigger {
            self.on_trigger(io, line);
            return;
        }
        let Some((typ, payload)) = classify(line) else {
            if !line.is_empty() {
                self.junk += line.len() + 1;
                if self.junk > JUNK_CAP {
                    self.fail(
                        io,
                        FailReason::Protocol("too much unexpected output".into()),
                        Some("Protocol error: unexpected output"),
                    );
                }
            }
            return;
        };
        match typ {
            // Our own line echoed back by a terminal that was not raw yet.
            "ACT" if self.server.is_none() => return,
            "FAIL" | "fail" | "EXIT" if !(self.server.is_some() && self.st == St::ActWait) => {
                self.remote_stop(io, payload);
                return;
            }
            _ => {}
        }
        let payload = payload.to_vec();
        let typ = typ.to_string();
        self.wd.touch(io.now);
        match self.st {
            St::ActWait => self.on_act(io, &typ, &payload),
            St::CfgWait => self.on_cfg(io, &typ, &payload),
            St::RNum => self.r_num(io, &typ, &payload),
            St::RName => self.r_name(io, &typ, &payload),
            St::RSize => self.r_size(io, &typ, &payload),
            St::RData => {
                if typ == "DATA" {
                    if self.cfg.as_ref().is_some_and(|c| c.binary) {
                        self.begin_binary(io, &payload);
                    } else {
                        match dec_str(&payload, MAX_CHUNK) {
                            Ok(d) => self.on_data(io, d, false),
                            Err(()) => self.fail(
                                io,
                                FailReason::Protocol("undecodable data chunk".into()),
                                Some("Protocol error: bad data"),
                            ),
                        }
                    }
                } else {
                    self.unexpected(io, &typ);
                }
            }
            St::RMd5 => self.r_md5(io, &typ, &payload),
            St::SNumAck | St::SNameAck | St::SSizeAck | St::SDataAck | St::SMd5Ack => {
                self.s_ack(io, &typ, &payload)
            }
            St::SSending => self.unexpected(io, &typ),
            St::Trigger | St::Over => {}
        }
    }

    fn unexpected(&mut self, io: &mut Io, typ: &str) {
        let t = tidy(typ);
        self.fail(
            io,
            FailReason::Protocol(format!("unexpected message {t}")),
            Some("Protocol error: unexpected message"),
        );
    }

    fn parse_int(&mut self, io: &mut Io, payload: &[u8]) -> Option<u64> {
        let v = std::str::from_utf8(payload)
            .ok()
            .map(str::trim)
            .and_then(|t| t.parse::<u64>().ok());
        if v.is_none() {
            self.fail(
                io,
                FailReason::Protocol("bad number".into()),
                Some("Protocol error: bad number"),
            );
        }
        v
    }

    // ----- handshake ----------------------------------------------------------------------------

    fn on_trigger(&mut self, io: &mut Io, line: &[u8]) {
        let Some(at) = line.windows(TRIGGER.len()).position(|w| w == TRIGGER) else {
            self.fail(
                io,
                FailReason::Protocol("the transfer did not start with a trzsz trigger line".into()),
                None,
            );
            return;
        };
        let rest = String::from_utf8_lossy(&line[at + TRIGGER.len()..]).into_owned();
        let mut parts = rest.split(':');
        let mode = parts.next().unwrap_or("");
        let ok = if self.is_recv() {
            mode == "S"
        } else {
            mode == "R" || mode == "D"
        };
        if !ok {
            let why = FailReason::Mismatch(format!(
                "the remote offered mode {:?}, which does not fit this direction",
                tidy(mode)
            ));
            self.fail(io, why, Some("Unexpected transfer direction"));
            return;
        }
        let clean = self.props.eight_bit && !self.props.escape_ctl;
        io.out
            .extend_from_slice(&line_out("ACT", &enc_str(act_json(true, clean).as_bytes())));
        self.st = St::CfgWait;
        self.wd.touch(io.now);
    }

    fn on_act(&mut self, io: &mut Io, typ: &str, payload: &[u8]) {
        if typ != "ACT" {
            return self.unexpected(io, typ);
        }
        let ok = dec_str(payload, 8192)
            .ok()
            .and_then(|b| json_parse(&b).ok());
        let Some(j) = ok else {
            return self.fail(io, FailReason::Protocol("bad ACT".into()), None);
        };
        if !matches!(j.get("confirm"), Some(J::Bool(true))) {
            return self.fail(io, FailReason::RemoteCancelled("declined".into()), None);
        }
        let mut sc = self.server.clone().unwrap_or_default();
        if matches!(j.get("binary"), Some(J::Bool(false))) {
            sc.binary = false;
        }
        let send_side = !self.is_recv();
        let cfg_json = server_cfg_json(&sc, send_side);
        io.out
            .extend_from_slice(&line_out("CFG", &enc_str(cfg_json.as_bytes())));
        let cfg = json_parse(cfg_json.as_bytes())
            .ok()
            .and_then(|j| parse_cfg(&j).ok());
        self.server = Some(sc);
        self.cfg = cfg;
        self.after_cfg(io);
    }

    fn on_cfg(&mut self, io: &mut Io, typ: &str, payload: &[u8]) {
        if typ != "CFG" {
            return self.unexpected(io, typ);
        }
        let parsed = dec_str(payload, 64 << 10)
            .ok()
            .and_then(|b| json_parse(&b).ok())
            .map(|j| parse_cfg(&j));
        let cfg = match parsed {
            Some(Ok(c)) => c,
            Some(Err(e)) => {
                return self.fail(
                    io,
                    FailReason::Protocol(e),
                    Some("Unsupported configuration"),
                );
            }
            None => {
                return self.fail(
                    io,
                    FailReason::Protocol("bad CFG".into()),
                    Some("Protocol error: bad configuration"),
                );
            }
        };
        if cfg.binary {
            let mut why = None;
            if !self.props.eight_bit {
                why = Some("binary mode needs an 8-bit clean pipe");
            } else if self.props.escape_ctl
                && ![0x11u8, 0x13, 0x0d].iter().all(|&b| cfg.esc.covers(b))
            {
                why = Some(
                    "binary mode on this pipe needs the control characters escaped (trz/tsz -e)",
                );
            }
            if let Some(w) = why {
                return self.fail(io, FailReason::Mismatch(w.into()), Some(w));
            }
        }
        self.cfg = Some(cfg);
        self.after_cfg(io);
    }

    fn after_cfg(&mut self, io: &mut Io) {
        let directory = self.cfg.as_ref().is_some_and(|c| c.directory);
        match &mut self.path {
            Path::Recv(_) => {
                if directory {
                    // trzsz says so only after the accept: tell the caller, who can stop it, or
                    // whose sink (default: refuses directories) will fail the entries.
                    io.events.push(TransferEvent::CarriesDirectories);
                }
                self.st = St::RNum;
            }
            Path::Send(s) => {
                if s.files.len() > self.limits.max_files as usize {
                    return self.fail(
                        io,
                        FailReason::LimitExceeded("too many files".into()),
                        Some("Too many files"),
                    );
                }
                let needs_dir = s
                    .files
                    .iter()
                    .any(|f| f.meta.is_dir || !f.meta.dir.is_empty());
                if needs_dir && !directory {
                    return self.fail(
                        io,
                        FailReason::Mismatch("directories need trz -d".into()),
                        Some("Directories need the -d option"),
                    );
                }
                if s.files
                    .iter()
                    .any(|f| !f.meta.is_dir && f.meta.size.is_none())
                {
                    return self.fail(
                        io,
                        FailReason::Mismatch("a file without a known size".into()),
                        Some("Unknown file size"),
                    );
                }
                s.total = s.files.len();
                let n = s.total;
                io.out.extend_from_slice(&line_out("NUM", &n.to_string()));
                self.st = St::SNumAck;
            }
        }
    }

    // ----- receiving ----------------------------------------------------------------------------

    fn r_num(&mut self, io: &mut Io, typ: &str, payload: &[u8]) {
        if typ != "NUM" {
            return self.unexpected(io, typ);
        }
        let Some(n) = self.parse_int(io, payload) else {
            return;
        };
        if n > self.limits.max_files as u64 {
            return self.fail(
                io,
                FailReason::LimitExceeded(format!("{n} files announced")),
                Some("Too many files"),
            );
        }
        io.out.extend_from_slice(&line_out("SUCC", &n.to_string()));
        if let Path::Recv(r) = &mut self.path {
            r.entries = n;
        }
        self.r_next_or_end(io);
    }

    fn r_next_or_end(&mut self, io: &mut Io) {
        let Path::Recv(r) = &self.path else { return };
        if r.seen >= r.entries {
            self.done(io);
        } else {
            self.st = St::RName;
        }
    }

    fn bad_name(&mut self, io: &mut Io, what: &str) {
        self.fail(
            io,
            FailReason::BadName(what.to_string()),
            Some("Refused an unsafe file name"),
        );
    }

    fn r_name(&mut self, io: &mut Io, typ: &str, payload: &[u8]) {
        if typ != "NAME" {
            return self.unexpected(io, typ);
        }
        let Ok(raw) = dec_str(payload, 64 << 10) else {
            return self.fail(
                io,
                FailReason::Protocol("undecodable name".into()),
                Some("Protocol error: bad name"),
            );
        };
        let directory = self.cfg.as_ref().is_some_and(|c| c.directory);
        let mut meta = FileMeta::default();
        if directory {
            let Ok(j) = json_parse(&raw) else {
                return self.fail(
                    io,
                    FailReason::Protocol("bad name record".into()),
                    Some("Protocol error: bad name"),
                );
            };
            let (Some(J::Arr(comps)), Some(J::Bool(is_dir))) =
                (j.get("path_name"), j.get("is_dir"))
            else {
                return self.fail(
                    io,
                    FailReason::Protocol("incomplete name record".into()),
                    Some("Protocol error: bad name"),
                );
            };
            if comps.is_empty() || comps.len() > MAX_PATH_DEPTH {
                return self.bad_name(io, "path depth");
            }
            let mut clean = Vec::new();
            for c in comps {
                let J::Str(c) = c else {
                    return self.bad_name(io, "path component");
                };
                // A component that contains a separator is an attempt to add levels: refuse, do not split.
                if c.contains(['/', '\\']) {
                    return self.bad_name(io, "path component with a separator");
                }
                match sanitize_rel_path(c.as_bytes()) {
                    Ok(mut v) if v.len() == 1 => {
                        let one = v.remove(0);
                        meta.name_changed |= super::names::name_changed(c.as_bytes(), &one);
                        clean.push(one);
                    }
                    _ => return self.bad_name(io, "path component"),
                }
            }
            meta.name = clean.pop().unwrap_or_default();
            meta.dir = clean;
            meta.is_dir = *is_dir;
        } else {
            match sanitize_name(&raw) {
                Ok(n) => {
                    meta.name_changed = super::names::name_changed(&raw, &n);
                    meta.name = n;
                }
                Err(e) => return self.bad_name(io, &e.to_string()),
            }
        }
        let reply = meta
            .dir
            .first()
            .cloned()
            .unwrap_or_else(|| meta.name.clone());
        let Path::Recv(r) = &mut self.path else {
            return;
        };
        r.seen += 1;
        if meta.is_dir {
            let mut full = meta.dir.clone();
            full.push(meta.name.clone());
            if let Err(e) = r.sink.make_dir(&full) {
                return self.fail(
                    io,
                    FailReason::Io(e.to_string()),
                    Some("Cannot create directory"),
                );
            }
            io.out
                .extend_from_slice(&line_out("SUCC", &enc_str(reply.as_bytes())));
            return self.r_next_or_end(io);
        }
        r.local_names.push(reply.clone());
        r.meta = meta;
        io.out
            .extend_from_slice(&line_out("SUCC", &enc_str(reply.as_bytes())));
        self.st = St::RSize;
    }

    fn r_size(&mut self, io: &mut Io, typ: &str, payload: &[u8]) {
        if typ != "SIZE" {
            return self.unexpected(io, typ);
        }
        let Some(size) = self.parse_int(io, payload) else {
            return;
        };
        if let Err(why) = self.batch.within_limits(&self.limits, size) {
            return self.fail(io, why, Some("Size limit exceeded"));
        }
        let Path::Recv(r) = &mut self.path else {
            return;
        };
        r.meta.size = Some(size);
        let meta = r.meta.clone();
        let name = meta.display_path();
        match r.sink.open(&meta) {
            Ok(SinkOpen::Fresh) => {
                r.open = true;
                r.discard = false;
            }
            Ok(SinkOpen::Skip) => {
                r.open = false;
                r.discard = true;
            }
            Err(e) => {
                return self.fail(
                    io,
                    FailReason::Io(e.to_string()),
                    Some("Cannot create the file"),
                );
            }
        }
        r.size = size;
        r.step = 0;
        r.md5 = Md5::new();
        let skipped = r.discard;
        self.batch.start_file(io, &name, Some(size), 0);
        if skipped {
            self.batch.end_file(io, FileResult::Skipped);
        }
        io.out
            .extend_from_slice(&line_out("SUCC", &size.to_string()));
        self.st = if size == 0 { St::RMd5 } else { St::RData };
    }

    fn begin_binary(&mut self, io: &mut Io, payload: &[u8]) {
        let Some(n) = self.parse_int(io, payload) else {
            return;
        };
        if n == 0 || n > MAX_BIN as u64 {
            return self.fail(
                io,
                FailReason::Protocol("bad data length".into()),
                Some("Protocol error: bad data length"),
            );
        }
        self.bin_need = Some(n as usize);
    }

    /// A chunk of file data arrived (receiving).
    fn on_data(&mut self, io: &mut Io, wire: Vec<u8>, binary: bool) {
        let data = if binary {
            match self.cfg.as_ref() {
                Some(c) => c.esc.unescape(&wire),
                None => wire,
            }
        } else {
            wire
        };
        self.wd.touch(io.now);
        let Path::Recv(r) = &mut self.path else {
            return;
        };
        let len = data.len() as u64;
        if len == 0 || r.step + len > r.size {
            return self.fail(
                io,
                FailReason::Protocol("data chunk does not fit the announced size".into()),
                Some("Protocol error: bad data length"),
            );
        }
        if !r.discard
            && let Err(e) = r.sink.write(&data)
        {
            return self.fail(io, FailReason::Io(e.to_string()), Some("Write error"));
        }
        r.md5.update(&data);
        r.step += len;
        let step = r.step;
        let complete = step == r.size;
        io.out
            .extend_from_slice(&line_out("SUCC", &len.to_string()));
        self.batch.progress(io, step);
        if complete {
            self.st = St::RMd5;
        }
    }

    fn r_md5(&mut self, io: &mut Io, typ: &str, payload: &[u8]) {
        if typ != "MD5" {
            return self.unexpected(io, typ);
        }
        let Ok(theirs) = dec_str(payload, 64) else {
            return self.fail(
                io,
                FailReason::Protocol("bad checksum".into()),
                Some("Protocol error: bad checksum"),
            );
        };
        let Path::Recv(r) = &mut self.path else {
            return;
        };
        let ours = r.md5.clone().finish();
        if theirs.as_slice() != ours {
            return self.fail(
                io,
                FailReason::Protocol("checksum mismatch: the file is damaged".into()),
                Some("Check MD5 failed"),
            );
        }
        let size = r.size;
        let discard = r.discard;
        let was_open = r.open;
        let mut stored = None;
        if was_open {
            r.open = false;
            match r.sink.finish(true) {
                Ok(s) => stored = s,
                Err(e) => {
                    return self.fail(
                        io,
                        FailReason::Io(e.to_string()),
                        Some("Cannot finish the file"),
                    );
                }
            }
        }
        // Only tell the remote the file succeeded after flush & atomic publish succeeded.
        io.out.extend_from_slice(&line_out("SUCC", &enc_str(&ours)));
        if !discard {
            self.batch.end_file(
                io,
                FileResult::Done {
                    bytes: size,
                    stored_as: stored,
                },
            );
        }
        self.r_next_or_end(io);
    }

    // ----- sending ------------------------------------------------------------------------------

    fn top_id(s: &mut SendPath, meta: &FileMeta) -> u64 {
        let top = meta
            .dir
            .first()
            .cloned()
            .unwrap_or_else(|| meta.name.clone());
        let standalone = meta.dir.is_empty() && !meta.is_dir;
        if !standalone && let Some((_, id)) = s.top_ids.iter().find(|(n, _)| *n == top) {
            return *id;
        }
        let id = s.top_ids.len() as u64;
        s.top_ids
            .push((if standalone { String::new() } else { top }, id));
        id
    }

    fn s_next_entry(&mut self, io: &mut Io) {
        let directory = self.cfg.as_ref().is_some_and(|c| c.directory);
        let Path::Send(s) = &mut self.path else {
            return;
        };
        let Some(f) = s.files.pop_front() else {
            return self.done(io);
        };
        let id = Trz::top_id(s, &f.meta);
        let payload = if directory {
            let mut comps: Vec<String> = f.meta.dir.iter().map(|c| json_str(c)).collect();
            comps.push(json_str(&f.meta.name));
            format!(
                "{{\"path_id\":{id},\"path_name\":[{}],\"is_dir\":{}}}",
                comps.join(","),
                f.meta.is_dir
            )
        } else {
            f.meta.name.clone()
        };
        io.out
            .extend_from_slice(&line_out("NAME", &enc_str(payload.as_bytes())));
        s.announced += 1;
        let (is_dir, size, shown) = (f.meta.is_dir, f.meta.size, f.meta.display_path());
        s.cur = Some(f);
        if !is_dir {
            self.batch.start_file(io, &shown, size, 0);
        }
        self.st = St::SNameAck;
    }

    fn s_ack(&mut self, io: &mut Io, typ: &str, payload: &[u8]) {
        if typ != "SUCC" {
            return self.unexpected(io, typ);
        }
        match self.st {
            St::SNumAck => {
                let Some(n) = self.parse_int(io, payload) else {
                    return;
                };
                let Path::Send(s) = &self.path else { return };
                if n != s.total as u64 {
                    return self.fail(
                        io,
                        FailReason::Protocol(
                            "the remote acknowledged a different file count".into(),
                        ),
                        Some("Protocol error: count mismatch"),
                    );
                }
                self.s_next_entry(io);
            }
            St::SNameAck => {
                let Path::Send(s) = &mut self.path else {
                    return;
                };
                let Some(f) = s.cur.as_ref() else { return };
                if f.meta.is_dir {
                    s.cur = None;
                    return self.s_next_entry(io);
                }
                let size = f.meta.size.unwrap_or(0);
                if let Err(why) = self.batch.within_limits(&self.limits, 0) {
                    // Only the file count applies to uploads; sizes are ours.
                    return self.fail(io, why, Some("Too many files"));
                }
                s.size = size;
                s.step = 0;
                s.md5 = Md5::new();
                s.chunk = SEND_CHUNK_START;
                s.pending.clear();
                s.pending_off = 0;
                io.out
                    .extend_from_slice(&line_out("SIZE", &size.to_string()));
                self.st = St::SSizeAck;
            }
            St::SSizeAck => {
                let Some(n) = self.parse_int(io, payload) else {
                    return;
                };
                let Path::Send(s) = &mut self.path else {
                    return;
                };
                if n != s.size {
                    return self.fail(
                        io,
                        FailReason::Protocol("size acknowledgement differs".into()),
                        Some("Protocol error: size mismatch"),
                    );
                }
                if s.size == 0 {
                    self.s_send_md5(io);
                } else {
                    self.st = St::SSending;
                }
            }
            St::SDataAck => {
                let Some(n) = self.parse_int(io, payload) else {
                    return;
                };
                let Path::Send(s) = &mut self.path else {
                    return;
                };
                if n != s.last_len as u64 {
                    return self.fail(
                        io,
                        FailReason::Protocol("data acknowledgement differs".into()),
                        Some("Protocol error: length mismatch"),
                    );
                }
                s.step += n;
                s.chunk = (s.chunk * 2).min(SEND_CHUNK_MAX);
                let step = s.step;
                let done = step >= s.size;
                self.batch.progress(io, step);
                if done {
                    self.s_send_md5(io);
                } else {
                    self.st = St::SSending;
                }
            }
            St::SMd5Ack => {
                let Ok(theirs) = dec_str(payload, 64) else {
                    return self.fail(
                        io,
                        FailReason::Protocol("bad checksum acknowledgement".into()),
                        Some("Protocol error: bad checksum"),
                    );
                };
                let Path::Send(s) = &mut self.path else {
                    return;
                };
                let ours = s.md5.clone().finish();
                if theirs.as_slice() != ours {
                    return self.fail(
                        io,
                        FailReason::Protocol(
                            "the remote's checksum differs: the file arrived damaged".into(),
                        ),
                        Some("Check MD5 failed"),
                    );
                }
                let bytes = s.size;
                s.cur = None;
                self.batch.end_file(
                    io,
                    FileResult::Done {
                        bytes,
                        stored_as: None,
                    },
                );
                self.s_next_entry(io);
            }
            _ => {}
        }
    }

    fn s_send_md5(&mut self, io: &mut Io) {
        let Path::Send(s) = &mut self.path else {
            return;
        };
        let d = s.md5.clone().finish();
        io.out.extend_from_slice(&line_out("MD5", &enc_str(&d)));
        self.st = St::SMd5Ack;
    }

    /// Read the next chunk from the file and put its wire form in `pending`.
    fn s_prepare(&mut self, io: &mut Io) -> bool {
        let binary = self.cfg.as_ref().is_some_and(|c| c.binary);
        let bufsize = self.cfg.as_ref().map_or(1 << 20, |c| c.bufsize) as usize;
        let Path::Send(s) = &mut self.path else {
            return false;
        };
        let want = ((s.size - s.step) as usize)
            .min(s.chunk)
            .min(bufsize)
            .max(1);
        let mut raw = vec![0u8; want];
        let mut got = 0;
        let mut err = None;
        while got < want {
            let Some(f) = s.cur.as_mut() else {
                return false;
            };
            match f.source.read(&mut raw[got..]) {
                Ok(0) => {
                    err = Some("the file is shorter than it was when announced".to_string());
                    break;
                }
                Ok(n) => got += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => {
                    err = Some(e.to_string());
                    break;
                }
            }
        }
        if let Some(e) = err {
            self.fail(io, FailReason::Io(e), Some("Cannot read the file"));
            return false;
        }
        s.md5.update(&raw);
        s.pending.clear();
        s.pending_off = 0;
        s.pending_raw = want;
        s.last_len = want;
        if binary {
            let mut esc = Vec::with_capacity(want + 16);
            if let Some(c) = self.cfg.as_ref() {
                c.esc.escape(&raw, &mut esc);
            }
            s.pending
                .extend_from_slice(format!("#DATA:{}\n", esc.len()).as_bytes());
            s.pending.extend_from_slice(&esc);
        } else {
            s.pending.extend_from_slice(b"#DATA:");
            s.pending.extend_from_slice(enc_str(&raw).as_bytes());
            s.pending.push(b'\n');
        }
        true
    }

    fn server_trigger(&mut self, io: &mut Io) {
        let mode = match (&self.path, self.server.as_ref()) {
            (Path::Recv(_), Some(c)) if c.directory => "D",
            (Path::Recv(_), _) => "R",
            (Path::Send(_), _) => "S",
        };
        io.out.extend_from_slice(
            format!("\x1b7::TRZSZ:TRANSFER:{mode}:{VERSION}:0000000000001:0\r\n").as_bytes(),
        );
        self.sent_trigger = true;
    }

    fn do_pump(&mut self, io: &mut Io) {
        if self.phase != Phase::Running {
            return;
        }
        if self.server.is_some() && !self.sent_trigger {
            self.server_trigger(io);
            self.wd.touch(io.now);
            return;
        }
        if self.st != St::SSending {
            return;
        }
        let need_prepare = matches!(&self.path, Path::Send(s) if s.pending_off >= s.pending.len());
        if need_prepare && !self.s_prepare(io) {
            return;
        }
        self.wd.touch(io.now);
        let Path::Send(s) = &mut self.path else {
            return;
        };
        let end = (s.pending_off + PUMP_BYTES).min(s.pending.len());
        io.out.extend_from_slice(&s.pending[s.pending_off..end]);
        s.pending_off = end;
        if end == s.pending.len() {
            s.pending.clear();
            s.pending_off = 0;
            self.st = St::SDataAck;
        }
    }

    fn do_control(&mut self, io: &mut Io, c: Control) {
        if self.phase != Phase::Running {
            return;
        }
        match c {
            Control::Cancel | Control::Decline { .. } => {
                if self.st == St::Trigger {
                    io.out.extend_from_slice(&decline_bytes());
                    io.events.push(TransferEvent::Cancelled { by_user: true });
                    self.phase = Phase::Aborted;
                    self.st = St::Over;
                    return;
                }
                self.drop_current(io, &FailReason::Io("cancelled".into()));
                if let Path::Recv(r) = &mut self.path {
                    r.sink.transfer_over(false);
                }
                self.flush_partial_chunk(io);
                io.out
                    .extend_from_slice(&line_out("fail", &enc_str(b"Stopped")));
                io.events.push(TransferEvent::Cancelled { by_user: true });
                self.phase = Phase::Aborted;
                self.st = St::Over;
                self.buf = Vec::new();
            }
            Control::Skip => {
                if let Path::Recv(r) = &mut self.path
                    && r.open
                    && !r.discard
                {
                    r.discard = true;
                    r.open = false;
                    let _ = r.sink.finish(false);
                    self.batch.end_file(io, FileResult::Skipped);
                }
            }
            _ => {}
        }
    }

    fn do_tick(&mut self, io: &mut Io) {
        if self.phase == Phase::Running && self.wd.expired(io.now) {
            self.fail(io, FailReason::Stalled, Some("Timeout: no progress"));
        }
    }

    fn do_input(&mut self, io: &mut Io, data: &[u8]) {
        if self.phase == Phase::Done {
            self.rest.extend_from_slice(data);
            return;
        }
        if self.phase != Phase::Running {
            return;
        }
        self.buf.extend_from_slice(data);
        self.process(io);
    }
}

macro_rules! machine {
    ($t:ident) => {
        impl Machine for $t {
            fn protocol(&self) -> Protocol {
                Protocol::Trzsz
            }
            fn input(&mut self, io: &mut Io, data: &[u8]) {
                self.0.do_input(io, data)
            }
            fn tick(&mut self, io: &mut Io) {
                self.0.do_tick(io)
            }
            fn pump(&mut self, io: &mut Io) {
                self.0.do_pump(io)
            }
            fn control(&mut self, io: &mut Io, c: Control) {
                self.0.do_control(io, c)
            }
            fn deadline(&self) -> Option<Instant> {
                (self.0.phase == Phase::Running).then(|| self.0.wd.deadline())
            }
            fn phase(&self) -> Phase {
                self.0.phase
            }
            fn take_rest(&mut self) -> Vec<u8> {
                std::mem::take(&mut self.0.rest)
            }
            fn wants_pump(&self) -> bool {
                self.0.phase == Phase::Running
                    && ((self.0.server.is_some() && !self.0.sent_trigger)
                        || self.0.st == St::SSending)
            }
        }
    };
}

/// Receives files the remote sends with `tsz`. Feed it the bytes from `::TRZSZ:TRANSFER:S:` on.
pub struct Receiver(Trz);
/// Sends files to a remote `trz`. Feed it the bytes from `::TRZSZ:TRANSFER:R:` (or `D`) on.
pub struct Sender(Trz);

machine!(Receiver);
machine!(Sender);

impl Receiver {
    pub fn new(
        props: PipeProps,
        limits: Limits,
        sink: Box<dyn FileSink>,
        start: Instant,
    ) -> Receiver {
        Receiver(Trz::new(
            Path::Recv(Self::path(sink)),
            props,
            limits,
            start,
            None,
        ))
    }
    fn path(sink: Box<dyn FileSink>) -> RecvPath {
        RecvPath {
            sink,
            entries: 0,
            seen: 0,
            meta: FileMeta::default(),
            size: 0,
            step: 0,
            md5: Md5::new(),
            open: false,
            discard: false,
            local_names: Vec::new(),
        }
    }
    /// Test support: the remote `trz` side (it receives what a [`Sender`] sends): it prints the trigger,
    /// announces `cfg` and takes the files.
    #[doc(hidden)]
    pub fn server(
        props: PipeProps,
        limits: Limits,
        sink: Box<dyn FileSink>,
        cfg: ServerCfg,
        start: Instant,
    ) -> Receiver {
        Receiver(Trz::new(
            Path::Recv(Self::path(sink)),
            props,
            limits,
            start,
            Some(cfg),
        ))
    }
}

impl Sender {
    pub fn new(props: PipeProps, limits: Limits, files: Vec<OutFile>, start: Instant) -> Sender {
        Sender(Trz::new(
            Path::Send(Self::path(files)),
            props,
            limits,
            start,
            None,
        ))
    }
    fn path(files: Vec<OutFile>) -> SendPath {
        SendPath {
            total: files.len(),
            files: files.into(),
            cur: None,
            announced: 0,
            top_ids: Vec::new(),
            size: 0,
            step: 0,
            md5: Md5::new(),
            chunk: SEND_CHUNK_START,
            pending: Vec::new(),
            pending_off: 0,
            pending_raw: 0,
            last_len: 0,
        }
    }
    /// Test support: the remote `tsz` side (it sends what a [`Receiver`] receives).
    #[doc(hidden)]
    pub fn server(
        props: PipeProps,
        limits: Limits,
        files: Vec<OutFile>,
        cfg: ServerCfg,
        start: Instant,
    ) -> Sender {
        Sender(Trz::new(
            Path::Send(Self::path(files)),
            props,
            limits,
            start,
            Some(cfg),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inband::testkit::*;

    fn hex(d: &[u8]) -> String {
        d.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn md5_rfc1321_vectors() {
        for (i, o) in [
            ("", "d41d8cd98f00b204e9800998ecf8427e"),
            ("a", "0cc175b9c0f1b6a831c399e269772661"),
            ("abc", "900150983cd24fb0d6963f7d28e17f72"),
            ("message digest", "f96b697d7cb7938d525a2f31aaf161d0"),
            (
                "abcdefghijklmnopqrstuvwxyz",
                "c3fcd3d76192e4007dfb496cca67e13b",
            ),
            (
                "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789",
                "d174ab98d277d9f5a5611c2c9f419d9f",
            ),
            (
                "12345678901234567890123456789012345678901234567890123456789012345678901234567890",
                "57edf4a22be3c955ac49da2e2107b67a",
            ),
        ] {
            let mut m = Md5::new();
            // Odd split to exercise buffering.
            let (a, b) = i.as_bytes().split_at(i.len() / 3);
            m.update(a);
            m.update(b);
            assert_eq!(hex(&m.finish()), o, "{i:?}");
        }
    }

    #[test]
    fn zlib_roundtrip_and_real_streams() {
        for n in [0usize, 1, 100, 65535, 65536, 200_000] {
            let d = Rng::new(n as u64).bytes(n);
            assert_eq!(zlib_decode(&zlib_stored(&d), 1 << 30).unwrap(), d);
        }
        // Streams made by CPython's zlib (fixed Huffman with a match; a long run; dynamic Huffman).
        let z = [
            0x78, 0x9c, 0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x57, 0xc8, 0x40, 0x27, 0x1, 0x68, 0x3, 0x8,
            0xb1,
        ];
        assert_eq!(zlib_decode(&z, 100).unwrap(), b"hello hello hello hello");
        let z2 = [
            0x78, 0x9c, 0x4b, 0x4c, 0x1c, 0x5, 0xa3, 0x60, 0x14, 0xc, 0x77, 0x0, 0x0, 0xf9, 0xd8,
            0x7a, 0xf8,
        ];
        assert_eq!(zlib_decode(&z2, 2000).unwrap(), vec![b'a'; 1000]);
        let dynamic = B64.decode(DYN_B64).unwrap();
        let want: Vec<u8> = (0..3000usize)
            .map(|i| ((i * 7 + i / 3 + (i * i) % 13) % 61 + 32) as u8)
            .collect();
        assert_eq!(zlib_decode(&dynamic, 1 << 20).unwrap(), want);
        // Output cap and corruption.
        assert!(zlib_decode(&z, 5).is_err());
        let mut bad = z;
        bad[15] ^= 1;
        assert!(zlib_decode(&bad, 100).is_err());
        assert!(zlib_decode(&[], 10).is_err());
    }

    #[test]
    fn json_parser() {
        let j =
            json_parse(br#"{"a":[1,2,{"b":"\u00ee\ud83d\udc08x"}],"c":true,"d":null,"n":-1.5e2}"#)
                .unwrap();
        assert_eq!(j.get("c"), Some(&J::Bool(true)));
        let J::Arr(a) = j.get("a").unwrap() else {
            panic!()
        };
        assert_eq!(a[2].get("b"), Some(&J::Str("\u{ee}\u{1f408}x".into())));
        assert!(json_parse(b"{").is_err());
        assert!(json_parse(b"[1,]").is_err());
        assert!(json_parse(b"{\"a\":1} x").is_err());
        let deep = "[".repeat(50);
        assert!(json_parse(deep.as_bytes()).is_err());
        assert_eq!(json_str("a\"b\\c\n"), "\"a\\\"b\\\\c\\u000a\"");
    }

    #[test]
    fn classify_finds_the_last_message() {
        assert_eq!(classify(b"#NUM:1"), Some(("NUM", &b"1"[..])));
        assert_eq!(classify(b"\x1b[0K#SUCC:5"), Some(("SUCC", &b"5"[..])));
        assert_eq!(
            classify(b"junk #ACT:xyz #SUCC:7"),
            Some(("SUCC", &b"7"[..]))
        );
        assert_eq!(classify(b"no message here"), None);
        assert_eq!(classify(b"#:x"), None);
    }

    #[test]
    fn escape_roundtrip() {
        let e = Esc::new(vec![
            (0xee, vec![0xee, 0xee]),
            (0x7e, vec![0xee, 0x31]),
            (0x11, vec![0xee, 0x44]),
        ]);
        let all: Vec<u8> = (0..=255u8).collect();
        let mut w = Vec::new();
        e.escape(&all, &mut w);
        assert_eq!(e.unescape(&w), all);
        assert!(!w.contains(&0x7e) && !w.contains(&0x11));
    }

    fn mk_files(sizes: &[usize]) -> (Vec<OutFile>, Vec<Vec<u8>>) {
        let mut files = Vec::new();
        let mut data = Vec::new();
        for (i, &n) in sizes.iter().enumerate() {
            let d = Rng::new(100 + i as u64).bytes(n);
            files.push(MemSource::file(
                &format!("file {i} \u{65e5}\u{672c}.bin"),
                d.clone(),
            ));
            data.push(d);
        }
        (files, data)
    }

    fn check(sink: &MemSink, data: &[Vec<u8>]) {
        let got = sink.taken();
        assert_eq!(got.len(), data.len());
        for (g, d) in got.iter().zip(data) {
            assert!(g.complete);
            assert_eq!(&g.data, d);
        }
    }

    /// Our Sender uploading to the test server (remote `trz`).
    fn upload(
        sizes: &[usize],
        cfg: ServerCfg,
        ch: Chunking,
        props: PipeProps,
    ) -> (Outcome, MemSink, Vec<Vec<u8>>) {
        let (files, data) = mk_files(sizes);
        let sink = MemSink::new();
        let now = Instant::now();
        let s = Sender::new(props, Limits::default(), files, now);
        let r = Receiver::server(props, Limits::default(), Box::new(sink.clone()), cfg, now);
        let mut sim = Sim::new(Box::new(s), Box::new(r), ch);
        let o = sim.run(5_000_000);
        (o, sink, data)
    }

    /// The test server (remote `tsz`) sending to our Receiver.
    fn download(
        sizes: &[usize],
        cfg: ServerCfg,
        ch: Chunking,
        props: PipeProps,
    ) -> (Outcome, MemSink, Vec<Vec<u8>>) {
        let (files, data) = mk_files(sizes);
        let sink = MemSink::new();
        let now = Instant::now();
        let r = Receiver::new(props, Limits::default(), Box::new(sink.clone()), now);
        let s = Sender::server(props, Limits::default(), files, cfg, now);
        let mut sim = Sim::new(Box::new(r), Box::new(s), ch);
        let o = sim.run(5_000_000);
        (o, sink, data)
    }

    fn ok(o: &Outcome, side_a: bool) {
        assert!(!o.stuck, "stuck");
        let ev = if side_a { &o.a_events } else { &o.b_events };
        assert_eq!(final_count(ev), 1, "{ev:?}");
        assert!(
            matches!(final_event(ev), Some(TransferEvent::Finished { .. })),
            "{ev:?}"
        );
    }

    #[test]
    fn upload_and_download_all_modes_sizes_chunkings() {
        let chunkings = [
            Chunking::Whole,
            Chunking::Bytes,
            Chunking::Random { seed: 3, max: 1500 },
        ];
        let mut runs = 0;
        for (binary, esc_all) in [(false, false), (true, false), (true, true)] {
            let cfg = ServerCfg {
                binary,
                escape_all: esc_all,
                ..ServerCfg::default()
            };
            for sizes in [vec![0usize], vec![1], vec![1024, 1025], vec![70_000, 0, 5]] {
                for ch in chunkings {
                    // Byte-by-byte on the larger sizes would take long: keep them to the small cases.
                    if matches!(ch, Chunking::Bytes) && sizes.iter().sum::<usize>() > 5000 {
                        continue;
                    }
                    let (o, sink, data) = upload(&sizes, cfg.clone(), ch, PipeProps::CLEAN);
                    ok(&o, true);
                    ok(&o, false);
                    check(&sink, &data);
                    let (o, sink, data) = download(&sizes, cfg.clone(), ch, PipeProps::CLEAN);
                    ok(&o, true);
                    ok(&o, false);
                    check(&sink, &data);
                    runs += 2;
                }
            }
        }
        assert!(runs > 40);
    }

    #[test]
    fn exact_buffer_boundaries_and_three_mib() {
        for cfg in [
            ServerCfg::default(),
            ServerCfg {
                binary: true,
                ..ServerCfg::default()
            },
        ] {
            for sizes in [
                vec![SEND_CHUNK_START],
                vec![SEND_CHUNK_START + 1],
                vec![3 << 20],
            ] {
                let (o, sink, data) = upload(
                    &sizes,
                    cfg.clone(),
                    Chunking::Random {
                        seed: 9,
                        max: 40_000,
                    },
                    PipeProps::CLEAN,
                );
                ok(&o, true);
                check(&sink, &data);
                let (o, sink, data) =
                    download(&sizes, cfg.clone(), Chunking::Whole, PipeProps::CLEAN);
                ok(&o, true);
                check(&sink, &data);
            }
        }
    }

    #[test]
    fn chunking_does_not_change_the_result() {
        let sizes = [3000usize, 0, 17];
        let cfg = ServerCfg {
            binary: true,
            escape_all: true,
            ..ServerCfg::default()
        };
        let mut wires: Vec<Vec<u8>> = Vec::new();
        for ch in [
            Chunking::Whole,
            Chunking::Bytes,
            Chunking::Random { seed: 1, max: 7 },
            Chunking::Random { seed: 2, max: 300 },
        ] {
            let (files, data) = mk_files(&sizes);
            let sink = MemSink::new();
            let now = Instant::now();
            let s = Sender::new(PipeProps::CLEAN, Limits::default(), files, now);
            let r = Receiver::server(
                PipeProps::CLEAN,
                Limits::default(),
                Box::new(sink.clone()),
                cfg.clone(),
                now,
            );
            let mut sim = Sim::new(Box::new(s), Box::new(r), ch);
            sim.keep_log = true;
            let o = sim.run(1_000_000);
            ok(&o, true);
            check(&sink, &data);
            wires.push(sim.log_a_to_b.clone());
        }
        assert!(
            wires.windows(2).all(|w| w[0] == w[1]),
            "sender output must not depend on how the input was cut"
        );
    }

    #[test]
    fn directory_transfer() {
        let cfg = ServerCfg {
            directory: true,
            ..ServerCfg::default()
        };
        let mk = |p: &str, d: Vec<u8>| {
            let mut f = MemSource::file("x", d);
            let mut parts: Vec<String> = p.split('/').map(String::from).collect();
            f.meta.name = parts.pop().unwrap();
            f.meta.dir = parts;
            f
        };
        let dir = |p: &str| {
            let mut parts: Vec<String> = p.split('/').map(String::from).collect();
            OutFile {
                meta: FileMeta {
                    name: parts.pop().unwrap(),
                    dir: parts,
                    is_dir: true,
                    ..FileMeta::default()
                },
                source: MemSource::file("", vec![]).source,
            }
        };
        let files = vec![
            dir("top"),
            dir("top/sub dir"),
            mk("top/a.txt", vec![1, 2, 3]),
            mk("top/sub dir/b \u{65e5}.txt", vec![9; 5000]),
            mk("loose.bin", vec![7]),
        ];
        let sink = MemSink::new();
        let now = Instant::now();
        let s = Sender::new(PipeProps::CLEAN, Limits::default(), files, now);
        let r = Receiver::server(
            PipeProps::CLEAN,
            Limits::default(),
            Box::new(sink.clone()),
            cfg,
            now,
        );
        let o = Sim::new(
            Box::new(s),
            Box::new(r),
            Chunking::Random { seed: 4, max: 100 },
        )
        .run(1_000_000);
        ok(&o, true);
        let got = sink.taken();
        assert_eq!(got.len(), 3);
        assert_eq!(got[0].meta.dir, ["top"]);
        assert_eq!(got[0].meta.name, "a.txt");
        assert_eq!(got[1].meta.dir, ["top", "sub dir"]);
        assert_eq!(got[1].data, vec![9; 5000]);
        assert!(got[2].meta.dir.is_empty());
        // Files with directories need -d.
        let files = vec![mk("top/a.txt", vec![1])];
        let s = Sender::new(PipeProps::CLEAN, Limits::default(), files, now);
        let r = Receiver::server(
            PipeProps::CLEAN,
            Limits::default(),
            Box::new(MemSink::new()),
            ServerCfg::default(),
            now,
        );
        let o = Sim::new(Box::new(s), Box::new(r), Chunking::Whole).run(10_000);
        assert!(
            matches!(
                final_event(&o.a_events),
                Some(TransferEvent::Failed(FailReason::Mismatch(_)))
            ),
            "{:?}",
            o.a_events
        );
    }

    #[test]
    fn events_progress_and_names() {
        let (o, _s, _d) = upload(
            &[100_000, 3],
            ServerCfg::default(),
            Chunking::Whole,
            PipeProps::CLEAN,
        );
        let ev = &o.a_events;
        assert!(matches!(
            &ev[0],
            TransferEvent::FileStarted {
                index: 0,
                size: Some(100_000),
                ..
            }
        ));
        assert!(ev.iter().any(|e| matches!(
            e,
            TransferEvent::Progress {
                index: 0,
                bytes: 100_000,
                ..
            }
        )));
        assert!(ev.iter().any(|e| matches!(
            e,
            TransferEvent::FileDone {
                index: 1,
                result: FileResult::Done { bytes: 3, .. },
                ..
            }
        )));
        assert!(matches!(
            ev.last(),
            Some(TransferEvent::Finished {
                files_ok: 2,
                bytes: 100_003,
                ..
            })
        ));
    }

    #[test]
    fn not_clean_pipe_uses_base64_and_refuses_binary() {
        // The ACT tells the server `binary:false`, so a test server falls back to text mode.
        let cfg = ServerCfg {
            binary: true,
            ..ServerCfg::default()
        };
        let (o, sink, data) = upload(&[5000], cfg.clone(), Chunking::Whole, PipeProps::CAUTIOUS);
        ok(&o, true);
        check(&sink, &data);
        // A remote that insists on binary anyway is refused (hostile peer script).
        let now = Instant::now();
        let mut rx = Receiver::new(
            PipeProps::CAUTIOUS,
            Limits::default(),
            Box::new(MemSink::new()),
            now,
        );
        let mut out = Vec::new();
        let mut ev = Vec::new();
        let cfgline = line_out("CFG", &enc_str(br#"{"binary":true,"escape_chars":[]}"#));
        let mut io = Io {
            out: &mut out,
            events: &mut ev,
            now,
        };
        rx.input(&mut io, b"::TRZSZ:TRANSFER:S:1.1.7:1:0\r\n");
        rx.input(&mut io, &cfgline);
        assert_eq!(rx.phase(), Phase::Aborted);
        assert!(matches!(
            ev.last(),
            Some(TransferEvent::Failed(FailReason::Mismatch(_)))
        ));
        // CFG without a way to escape XON/XOFF on a serial-like pipe.
        let ser = PipeProps {
            eight_bit: true,
            escape_ctl: true,
        };
        let mut rx = Receiver::new(ser, Limits::default(), Box::new(MemSink::new()), now);
        let (mut out, mut ev) = (Vec::new(), Vec::new());
        let mut io = Io {
            out: &mut out,
            events: &mut ev,
            now,
        };
        rx.input(&mut io, b"::TRZSZ:TRANSFER:S:1.1.7:1:0\r\n");
        rx.input(&mut io, &cfgline);
        assert_eq!(rx.phase(), Phase::Aborted);
    }

    #[test]
    fn cancel_from_each_side() {
        // Receiver cancels mid-transfer (download): sends fail, ends Cancelled, server ends RemoteCancelled.
        let (files, _) = mk_files(&[2 << 20]);
        let now = Instant::now();
        let sink = MemSink::new();
        let r = Receiver::new(
            PipeProps::CLEAN,
            Limits::default(),
            Box::new(sink.clone()),
            now,
        );
        let s = Sender::server(
            PipeProps::CLEAN,
            Limits::default(),
            files,
            ServerCfg {
                binary: true,
                ..ServerCfg::default()
            },
            now,
        );
        let mut sim = Sim::new(
            Box::new(r),
            Box::new(s),
            Chunking::Random { seed: 5, max: 4000 },
        );
        let o1 = sim.run(300);
        assert!(o1.stuck || o1.a_events.len() > 1);
        let mut out = Vec::new();
        let mut ev = Vec::new();
        {
            let mut io = Io {
                out: &mut out,
                events: &mut ev,
                now: sim.now,
            };
            sim.a.m.control(&mut io, Control::Cancel);
        }
        assert!(
            ev.iter()
                .any(|e| matches!(e, TransferEvent::Cancelled { by_user: true }))
        );
        assert!(ev.iter().any(|e| matches!(
            e,
            TransferEvent::FileDone {
                result: FileResult::Failed(_),
                ..
            }
        )));
        assert_eq!(final_count(&ev), 1);
        assert!(out.windows(6).any(|w| w == b"#fail:"));
        assert_eq!(sim.a.m.phase(), Phase::Aborted);
        // The server sees it as a stop with the text.
        let mut out2 = Vec::new();
        let mut ev2 = Vec::new();
        let mut io = Io {
            out: &mut out2,
            events: &mut ev2,
            now: sim.now,
        };
        sim.b.m.input(&mut io, &out);
        assert!(
            matches!(ev2.last(), Some(TransferEvent::Failed(FailReason::RemoteCancelled(t))) if t == "Stopped"),
            "{ev2:?}"
        );

        // Sender cancels (upload) in the middle of a binary chunk: the chunk is completed, then fail.
        let (files, _) = mk_files(&[2 << 20]);
        let mut s = Sender::new(PipeProps::CLEAN, Limits::default(), files, now);
        let mut r = Receiver::server(
            PipeProps::CLEAN,
            Limits::default(),
            Box::new(MemSink::new()),
            ServerCfg {
                binary: true,
                ..ServerCfg::default()
            },
            now,
        );
        let (mut so, mut se, mut ro, mut re) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        r.pump(&mut Io {
            out: &mut ro,
            events: &mut re,
            now,
        });
        for _ in 0..200 {
            s.input(
                &mut Io {
                    out: &mut so,
                    events: &mut se,
                    now,
                },
                &std::mem::take(&mut ro),
            );
            r.input(
                &mut Io {
                    out: &mut ro,
                    events: &mut re,
                    now,
                },
                &std::mem::take(&mut so),
            );
            if matches!(&s.0.path, Path::Send(p) if p.pending_off > 0 && p.pending_off < p.pending.len())
            {
                break;
            }
            s.pump(&mut Io {
                out: &mut so,
                events: &mut se,
                now,
            });
            r.input(
                &mut Io {
                    out: &mut ro,
                    events: &mut re,
                    now,
                },
                &std::mem::take(&mut so),
            );
        }
        assert!(
            matches!(&s.0.path, Path::Send(p) if p.pending_off > 0 && p.pending_off < p.pending.len()),
            "never got into the middle of a chunk"
        );
        let mut out = Vec::new();
        let mut ev = Vec::new();
        s.control(
            &mut Io {
                out: &mut out,
                events: &mut ev,
                now,
            },
            Control::Cancel,
        );
        assert_eq!(final_count(&ev), 1);
        assert!(matches!(
            final_event(&ev),
            Some(TransferEvent::Cancelled { by_user: true })
        ));
        let mut out2 = Vec::new();
        let mut ev2 = Vec::new();
        r.input(
            &mut Io {
                out: &mut out2,
                events: &mut ev2,
                now,
            },
            &out,
        );
        assert!(
            matches!(ev2.last(), Some(TransferEvent::Failed(FailReason::RemoteCancelled(t))) if t == "Stopped"),
            "{ev2:?}"
        );
    }

    fn feed(m: &mut dyn Machine, data: &[u8], now: Instant) -> (Vec<u8>, Vec<TransferEvent>) {
        let mut out = Vec::new();
        let mut ev = Vec::new();
        let mut io = Io {
            out: &mut out,
            events: &mut ev,
            now,
        };
        m.input(&mut io, data);
        (out, ev)
    }

    fn recv_machine() -> (Receiver, MemSink, Instant) {
        let now = Instant::now();
        let sink = MemSink::new();
        (
            Receiver::new(
                PipeProps::CLEAN,
                Limits::default(),
                Box::new(sink.clone()),
                now,
            ),
            sink,
            now,
        )
    }

    fn handshake(m: &mut Receiver, now: Instant, cfg: &str) {
        let (out, _) = feed(m, b"\x1b7::TRZSZ:TRANSFER:S:1.1.7:1:0\r\n", now);
        assert!(out.starts_with(b"#ACT:"));
        let (_, ev) = feed(m, &line_out("CFG", &enc_str(cfg.as_bytes())), now);
        assert!(
            ev.iter().all(|e| *e == TransferEvent::CarriesDirectories),
            "{ev:?}"
        );
    }

    #[test]
    fn hostile_names_and_sizes() {
        // Names that try to leave the destination in plain mode become their leaf; dot names refuse.
        for (name, expect_ok) in [
            ("../../x", Some("x")),
            ("/etc/passwd", Some("passwd")),
            ("..", None),
            ("", None),
        ] {
            let (mut m, sink, now) = recv_machine();
            handshake(&mut m, now, "{}");
            feed(&mut m, &line_out("NUM", "1"), now);
            let (_, ev) = feed(&mut m, &line_out("NAME", &enc_str(name.as_bytes())), now);
            match expect_ok {
                Some(leaf) => {
                    assert_eq!(m.phase(), Phase::Running, "{name}");
                    let (_, ev) = feed(&mut m, &line_out("SIZE", "0"), now);
                    assert!(
                        matches!(&ev[0], TransferEvent::FileStarted { name: n, .. } if n == leaf)
                    );
                    assert!(sink.taken().is_empty());
                }
                None => assert!(
                    matches!(
                        ev.last(),
                        Some(TransferEvent::Failed(FailReason::BadName(_)))
                    ),
                    "{name}: {ev:?}"
                ),
            }
        }
        // Directory mode: any attempt to climb or to add levels is refused, never repaired.
        for rec in [
            r#"{"path_id":0,"path_name":["..","x"],"is_dir":false}"#,
            r#"{"path_id":0,"path_name":["a/../../b"],"is_dir":false}"#,
            r#"{"path_id":0,"path_name":["/abs","x"],"is_dir":false}"#,
            r#"{"path_id":0,"path_name":["a","","x"],"is_dir":false}"#,
            r#"{"path_id":0,"path_name":[],"is_dir":true}"#,
            r#"{"path_id":0,"path_name":["a\\b"],"is_dir":false}"#,
            r#"{"path_id":0,"is_dir":false}"#,
        ] {
            let (mut m, _s, now) = recv_machine();
            handshake(&mut m, now, r#"{"directory":true}"#);
            feed(&mut m, &line_out("NUM", "1"), now);
            let (out, ev) = feed(&mut m, &line_out("NAME", &enc_str(rec.as_bytes())), now);
            assert_eq!(m.phase(), Phase::Aborted, "{rec}");
            assert!(matches!(ev.last(), Some(TransferEvent::Failed(_))), "{rec}");
            assert!(out.starts_with(b"#fail:"), "{rec}");
        }
        // Huge announced size against the caps; and too many files.
        let now = Instant::now();
        let lim = Limits {
            max_file_bytes: 1000,
            ..Limits::default()
        };
        let mut m = Receiver::new(PipeProps::CLEAN, lim, Box::new(MemSink::new()), now);
        feed(&mut m, b"::TRZSZ:TRANSFER:S:1.1.7:1:0\r\n", now);
        feed(&mut m, &line_out("CFG", &enc_str(b"{}")), now);
        feed(&mut m, &line_out("NUM", "1"), now);
        feed(&mut m, &line_out("NAME", &enc_str(b"big")), now);
        let (_, ev) = feed(&mut m, &line_out("SIZE", "999999999999"), now);
        assert!(
            matches!(
                ev.last(),
                Some(TransferEvent::Failed(FailReason::LimitExceeded(_)))
            ),
            "{ev:?}"
        );
        let (mut m, _s, now) = recv_machine();
        handshake(&mut m, now, "{}");
        let (_, ev) = feed(&mut m, &line_out("NUM", "99999999"), now);
        assert!(
            matches!(
                ev.last(),
                Some(TransferEvent::Failed(FailReason::LimitExceeded(_)))
            ),
            "{ev:?}"
        );
    }

    #[test]
    fn wrong_checksum_and_overlong_chunk_fail_without_silent_corruption() {
        let (mut m, sink, now) = recv_machine();
        handshake(&mut m, now, "{}");
        feed(&mut m, &line_out("NUM", "1"), now);
        feed(&mut m, &line_out("NAME", &enc_str(b"f.bin")), now);
        feed(&mut m, &line_out("SIZE", "4"), now);
        feed(&mut m, &line_out("DATA", &enc_str(b"abcd")), now);
        let (_, ev) = feed(&mut m, &line_out("MD5", &enc_str(&[0u8; 16])), now);
        assert!(
            matches!(
                ev.last(),
                Some(TransferEvent::Failed(FailReason::Protocol(_)))
            ),
            "{ev:?}"
        );
        let f = sink.taken();
        assert_eq!(f.len(), 1);
        assert!(
            !f[0].complete,
            "a file that failed its checksum must not be committed"
        );
        // More data than announced.
        let (mut m, _s, now) = recv_machine();
        handshake(&mut m, now, "{}");
        feed(&mut m, &line_out("NUM", "1"), now);
        feed(&mut m, &line_out("NAME", &enc_str(b"f.bin")), now);
        feed(&mut m, &line_out("SIZE", "4"), now);
        let (_, ev) = feed(&mut m, &line_out("DATA", &enc_str(b"abcdefgh")), now);
        assert!(
            matches!(
                ev.last(),
                Some(TransferEvent::Failed(FailReason::Protocol(_)))
            ),
            "{ev:?}"
        );
        // Corrupt zlib / base64 in a chunk.
        let (mut m, _s, now) = recv_machine();
        handshake(&mut m, now, "{}");
        feed(&mut m, &line_out("NUM", "1"), now);
        feed(&mut m, &line_out("NAME", &enc_str(b"f.bin")), now);
        feed(&mut m, &line_out("SIZE", "4"), now);
        let (_, ev) = feed(&mut m, b"#DATA:@@@@\n", now);
        assert!(matches!(ev.last(), Some(TransferEvent::Failed(_))));
    }

    #[test]
    fn garbage_floods_and_endless_lines_end_in_bounded_failure() {
        // Endless line without a newline.
        let (mut m, _s, now) = recv_machine();
        feed(&mut m, b"::TRZSZ:TRANSFER:S:1.1.7:1:0\r\n", now);
        let junk = vec![b'A'; 4096];
        let mut n = 0;
        while m.phase() == Phase::Running && n < 100 {
            feed(&mut m, &junk, now);
            n += 1;
        }
        assert_eq!(m.phase(), Phase::Aborted);
        assert!(
            n * 4096 <= MAX_LINE + 8192,
            "stopped after {} bytes",
            n * 4096
        );
        // Lines of ignorable text forever.
        let (mut m, _s, now) = recv_machine();
        feed(&mut m, b"::TRZSZ:TRANSFER:S:1.1.7:1:0\r\n", now);
        let mut total = 0;
        while m.phase() == Phase::Running && total < 10 << 20 {
            feed(&mut m, b"hello hello hello hello hello hello\n", now);
            total += 36;
        }
        assert_eq!(m.phase(), Phase::Aborted);
        assert!(total <= JUNK_CAP + 100);
        // A trigger that is not a trigger.
        let (mut m, _s, now) = recv_machine();
        let (_, ev) = feed(&mut m, b"hello\n", now);
        assert!(matches!(
            ev.last(),
            Some(TransferEvent::Failed(FailReason::Protocol(_)))
        ));
        // Wrong direction.
        let (mut m, _s, now) = recv_machine();
        let (_, ev) = feed(&mut m, b"::TRZSZ:TRANSFER:R:1.1.7:1:0\r\n", now);
        assert!(matches!(
            ev.last(),
            Some(TransferEvent::Failed(FailReason::Mismatch(_)))
        ));
    }

    #[test]
    fn stall_fails_in_bounded_time() {
        let (mut m, _s, now) = recv_machine();
        feed(&mut m, b"::TRZSZ:TRANSFER:S:1.1.7:1:0\r\n", now);
        let d = m.deadline().unwrap();
        assert!(d > now && d <= now + Limits::default().stall_timeout + Duration::from_secs(1));
        let mut out = Vec::new();
        let mut ev = Vec::new();
        let mut io = Io {
            out: &mut out,
            events: &mut ev,
            now: d,
        };
        m.tick(&mut io);
        assert!(matches!(
            ev.last(),
            Some(TransferEvent::Failed(FailReason::Stalled))
        ));
        assert!(out.starts_with(b"#fail:"));
        assert_eq!(m.deadline(), None);
    }

    #[test]
    fn remote_stop_is_reported_with_safe_text() {
        let (mut m, _s, now) = recv_machine();
        handshake(&mut m, now, "{}");
        let (out, ev) = feed(
            &mut m,
            &line_out("fail", &enc_str(b"disk \x1b[31mfull\x07")),
            now,
        );
        assert!(
            out.is_empty(),
            "nothing is sent back to a remote that stopped"
        );
        assert!(
            matches!(ev.last(), Some(TransferEvent::Failed(FailReason::RemoteCancelled(t))) if t == "disk [31mfull"),
            "{ev:?}"
        );
        assert_eq!(final_count(&ev), 1);
    }

    #[test]
    fn remote_text_loses_bidi_and_format_characters_and_is_capped() {
        let (mut m, _s, now) = recv_machine();
        handshake(&mut m, now, "{}");
        let text = format!(
            "a\u{202e}b\u{200b}c\u{feff}d\u{2066}e\u{00ad}f{}",
            "x".repeat(500)
        );
        let (_, ev) = feed(&mut m, &line_out("fail", &enc_str(text.as_bytes())), now);
        let Some(TransferEvent::Failed(FailReason::RemoteCancelled(t))) = ev.last() else {
            panic!("{ev:?}");
        };
        assert!(t.starts_with("abcdefxxx"), "{t:?}");
        assert!(
            !t.chars()
                .any(|c| "\u{202e}\u{200b}\u{feff}\u{2066}\u{00ad}".contains(c))
        );
        assert!(t.chars().count() <= 201, "{}", t.chars().count());
    }

    #[test]
    fn a_directory_batch_is_reported_as_soon_as_the_remote_says_so() {
        let (mut m, _s, now) = recv_machine();
        let (out, _) = feed(&mut m, b"\x1b7::TRZSZ:TRANSFER:S:1.1.7:1:0\r\n", now);
        assert!(out.starts_with(b"#ACT:"));
        let (_, ev) = feed(
            &mut m,
            &line_out("CFG", &enc_str(br#"{"directory":true}"#)),
            now,
        );
        assert_eq!(ev, vec![TransferEvent::CarriesDirectories]);
        // A plain file batch says nothing of the kind.
        let (mut m, _s, now) = recv_machine();
        handshake(&mut m, now, "{}");
    }

    #[test]
    fn echo_noise_and_prompt_after_the_end() {
        let (mut m, sink, now) = recv_machine();
        let (out, _) = feed(&mut m, b"::TRZSZ:TRANSFER:S:1.1.7:1:0\r\n", now);
        // The terminal echoes our own ACT line back before it goes raw: ignored.
        feed(&mut m, &out, now);
        feed(&mut m, b"\x1b[2K\r", now);
        feed(&mut m, &line_out("CFG", &enc_str(b"{}")), now);
        feed(&mut m, &line_out("NUM", "1"), now);
        feed(&mut m, &line_out("NAME", &enc_str(b"a b.txt")), now);
        feed(&mut m, &line_out("SIZE", "3"), now);
        feed(&mut m, &line_out("DATA", &enc_str(b"xyz")), now);
        let mut d = Md5::new();
        d.update(b"xyz");
        let mut tail = line_out("MD5", &enc_str(&d.finish()));
        tail.extend_from_slice(b"user@host:~$ ");
        let (out, ev) = feed(&mut m, &tail, now);
        assert!(out.windows(6).any(|w| w == b"#EXIT:"));
        assert!(matches!(
            ev.last(),
            Some(TransferEvent::Finished { files_ok: 1, .. })
        ));
        assert_eq!(m.phase(), Phase::Done);
        assert_eq!(m.take_rest(), b"user@host:~$ ");
        feed(&mut m, b"more", now);
        assert_eq!(m.take_rest(), b"more");
        assert_eq!(sink.taken()[0].data, b"xyz");
    }

    #[test]
    fn skip_discards_the_rest_of_the_file() {
        let (mut m, sink, now) = recv_machine();
        handshake(&mut m, now, "{}");
        feed(&mut m, &line_out("NUM", "1"), now);
        feed(&mut m, &line_out("NAME", &enc_str(b"a")), now);
        feed(&mut m, &line_out("SIZE", "6"), now);
        feed(&mut m, &line_out("DATA", &enc_str(b"abc")), now);
        let mut out = Vec::new();
        let mut ev = Vec::new();
        let mut io = Io {
            out: &mut out,
            events: &mut ev,
            now,
        };
        m.control(&mut io, Control::Skip);
        assert!(matches!(
            ev.last(),
            Some(TransferEvent::FileDone {
                result: FileResult::Skipped,
                ..
            })
        ));
        feed(&mut m, &line_out("DATA", &enc_str(b"def")), now);
        let mut d = Md5::new();
        d.update(b"abcdef");
        let (_, ev) = feed(&mut m, &line_out("MD5", &enc_str(&d.finish())), now);
        assert!(
            matches!(
                ev.last(),
                Some(TransferEvent::Finished {
                    files_skipped: 1,
                    files_ok: 0,
                    ..
                })
            ),
            "{ev:?}"
        );
        assert!(!sink.taken()[0].complete);
        // A sink that says Skip: data is read and thrown away.
        let sink = MemSink::new();
        sink.skip.lock().unwrap().push("a".into());
        let mut m = Receiver::new(
            PipeProps::CLEAN,
            Limits::default(),
            Box::new(sink.clone()),
            now,
        );
        handshake(&mut m, now, "{}");
        feed(&mut m, &line_out("NUM", "1"), now);
        feed(&mut m, &line_out("NAME", &enc_str(b"a")), now);
        feed(&mut m, &line_out("SIZE", "3"), now);
        feed(&mut m, &line_out("DATA", &enc_str(b"abc")), now);
        let mut d = Md5::new();
        d.update(b"abc");
        let (_, ev) = feed(&mut m, &line_out("MD5", &enc_str(&d.finish())), now);
        assert!(
            matches!(
                ev.last(),
                Some(TransferEvent::Finished {
                    files_skipped: 1,
                    ..
                })
            ),
            "{ev:?}"
        );
        assert!(sink.taken().is_empty());
    }

    #[test]
    fn decline_message_and_cancel_before_start() {
        assert!(decline_bytes().starts_with(b"#ACT:"));
        let (mut m, _s, now) = recv_machine();
        let mut out = Vec::new();
        let mut ev = Vec::new();
        let mut io = Io {
            out: &mut out,
            events: &mut ev,
            now,
        };
        m.control(&mut io, Control::Cancel);
        assert!(out.starts_with(b"#ACT:"));
        assert_eq!(m.phase(), Phase::Aborted);
        assert!(matches!(
            ev.last(),
            Some(TransferEvent::Cancelled { by_user: true })
        ));
    }

    #[test]
    fn faults_never_deliver_wrong_data() {
        // With bytes corrupted or dropped on the way, a file is either complete and equal, or the
        // transfer fails (trzsz has no retransmission); it never ends "Done" with other content.
        for seed in 0..40u64 {
            for binary in [false, true] {
                let cfg = ServerCfg {
                    binary,
                    ..ServerCfg::default()
                };
                let (files, data) = mk_files(&[30_000, 100]);
                let sink = MemSink::new();
                let now = Instant::now();
                let s = Sender::new(PipeProps::CLEAN, Limits::default(), files, now);
                let r = Receiver::server(
                    PipeProps::CLEAN,
                    Limits::default(),
                    Box::new(sink.clone()),
                    cfg,
                    now,
                );
                let f = Faults {
                    corrupt_ppm: 150,
                    drop_ppm: 60,
                    garbage_ppm: 30,
                    seed,
                    ..Faults::default()
                };
                let mut sim = Sim::new(
                    Box::new(s),
                    Box::new(r),
                    Chunking::Random { seed, max: 900 },
                )
                .faults_a_to_b(f);
                let o = sim.run(500_000);
                for (g, d) in sink.taken().iter().zip(&data) {
                    if g.complete {
                        assert_eq!(
                            &g.data, d,
                            "seed {seed} binary {binary}: wrong data committed"
                        );
                    }
                }
                // Bounded time: either finished, or failed, or stuck waiting for the watchdog (virtual clock).
                assert!(o.elapsed < Duration::from_secs(600), "seed {seed}");
                for ev in [&o.a_events, &o.b_events] {
                    assert!(final_count(ev) <= 1);
                }
            }
        }
    }
}

#[cfg(test)]
const DYN_B64: &str = "eNrt1lWBhUAAAMAqizuLu7u7Q/8c1+K+3qQYQCthNB2AoXXTS5odJww36ZrzQSjJKaoL0DL0w7RZPl7w02ZdUJyBZjKMGA1tMyvb+aFUPW+W92Z5yQzr42QlMwq7Yb1x6Hr9cpO4rFlBOQNUMcOq2I4H54002x5c4G03KoabZpywmIYXITgtaLoP53U1TsvhwCQ5LofzIGlBdYtlpXjVd6t23BHOtOvhQIEoaW7aP6+ouVk6LSeg1TCaD8DSuuUl7Y6Thpt2zfUgtOSU1YXQsuSHWbMAXgjSZltQgoFWMkwYLdlmXrbLQ2l63i7vw/KyGTbHyUlmHHbjehPQ9fvlIXFFs8JyRlDFCqtyO16cN9Nsf3CRt72oGG+adcJyGj6E4LWg7T6C17U4rYYDl+SkHK6DZATVK5aN4jXfrdvxQDjLrscDRURJd9PheaHm5um0noBRw3g+EJY2LC9td4I0vLRrrwelJbesboRWJD/KmhXwYpC224IRjGQl44Qxkm3lZbc8tKYX7fI9rCCbUXNcnGTFYT+uDwE9v18fklA0OywXBFWtsC6388UFM833hxB5x4vK8WZYJyqn8UNIXgvbDhC8ocVZNZy4pCTleB0UI2hesW6UoPle3U4Hwlt2Mx4YIsq6mw3PBzUvT+f1RBg1iucTYRnD8tP2IEjTS/v2elFadsv6RhhFCqKsXYEgBlm7rRjBSlY6TjgjOVZedctLa0bRrt/DCbIVNefFyVYc9eP2EJLnD+tDEYpuh9WCYKoV1eV+voRgZvn+EqLgeHE5PgzrRuU8fijJ62HbA0IwtCSrxhOXlaQar5NiRM0r140WtMCru+lAectpxhNDoKx72fB+UPfybF4vhNGieDkRjjFsP+0OgjK9rG/vF2Vkt6pvlFHkIMrbFRHEMGv3FSNZyU7HGWdkxyqqbn1p3Si69Xs5QbGi9rx42UqiftoeUvKCYX0pQtXtqFpQTLWjutrPjxCsLD9eAgqOH5fTw3BuVM0jQElBD7sekIKhJ1k9noSspNV4nxQran657rSgB17TTSfK204znRgKZcPLxveTdK/I5u1CWC1KlhPlGNP2s+4gKdPP+u5+MUb2qvpBGVUO4rzdEAGGWbevOMnKdjrNOCs7dlH168voRtmt4OVExYrb8+ZlO4mGaXtJyQ+G7aVIVXeiakUxzY6aar8+QrSy4nhJKLh+XE0Py7lxNU8ApQQ96nqEFEw9yevxImQ1rab7pFlR98ttp0U98JtuPlHBdtrpxFGoGF4+vkDS/SJbtgtltThZLpRjTTvIupOkLD8buvvDGMWrmgdlVTmM825DRBjm3b7hJCfb2TQTrOzaRd2vH6ObZbeBlxcVO26vm1fsJB6m/SVlPxi3lyZVw4nqFcU1O26q4/pI0cqL4yOh6PpJNb0s58XVMgGMEoyoGxBSNPU0r6eLUNS0nu6LZqHuV9vOiHroN/18YoLtttOFo5Ji+Pn4Acnwi3zZbpTV42S9UJ41nSDrT5K2/Hzong9jFa9uHoxVlTAuug0VYZR3x4ZTnOxk00KwimuXdb99jGGW/QY+XlTtuLtuQbHTeJj3l5L9cNw+mtQMJ65XDNecuKmPC5CinRfnR0qiGyTV/LK8F9fLhGCUaET9gFCiaaR5M12komb19Fw0B/Wg2g5GNEK/7ecLExy3nS8ckxTTz6cPyIZf5st+o5wep+uF8azlBHl/UrQV5EP/fDir+HXzYqymhEnR7agoRXl/bATFKU42LwSnuE5ZD9vHGmbVb8jHQ9VOuusRFCeNx3n/KDkIx/2jKc1w43rDcN2J2/q4AQntvDw/ShK9IKnnl+O9pF5mBKNFI+4HlBItIy2a6SYVLavn52I4aATVfjDQCIO2Xy5MdNxuvghMUk2/mD5ENoIyX/cb4/QkXW+M5ywnzPuLou0gH/sH4Kzq1+2LcZoSJUW/o1CKiv7YCYpXnHxeSE7xnLIZNsAaVtXvyCdA1Um6+xFUJ03G+fgoJQin/WMozXTjZsMI3Una+rwBBe2iPAElQS9I6/njeD+p1xnBadGM+xGloGVkRTPfpKplzfzcDCcZQb0fLDSioB2WCxcdr5tvApNVMygmgMhmUBbr/mCckaTbjQmc5Yb5cFGMHRRj/wKcU/2mfXFOU6Ok7HcMSnHRnztB84qbzyvJqZ5TNcMOWNOqhh0BAtScpL8fUXWyZFyOj1aCaNoBQ+mmmzQbTuhu0jbnjVDQKcoLUDL0wrRePk7wk2adUZyGZjyMKA0tMyva+aZULW/m92Z4yQjr/WShGQXdsNy46HrdchO4rFpBMQNEMYOqWI8H440k225c4Gw3LIaLZuywGIcXEJwaNO2Hc7oapWV/YFCOi+HcSZpX3XxZSV713KoZd8CZVj3sKBAkzUn7+xVVN0um5QC/Sv0q9V+V+gPmuNXh";

/// Runs against the real reference tools in the Docker fixture image (`nekoterm-inband-fixture:1`),
/// over plain pipes (the tools work without a tty). `cargo test --features inband -- --ignored trzsz_ref`.
#[cfg(test)]
mod reference_tools {
    use super::*;
    use crate::inband::testkit::Rng;
    use std::io::{Read, Write};
    use std::process::{Command, Stdio};
    use std::sync::mpsc;

    const IMAGE: &str = "nekoterm-inband-fixture:1";

    fn drive(script: &str, mut m: Box<dyn Machine>) -> (Vec<TransferEvent>, Vec<u8>, String) {
        let mut child = Command::new("docker")
            .args(["run", "--rm", "-i", IMAGE, "sh", "-c", script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("docker");
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let mut stderr = child.stderr.take().unwrap();
        let errs = std::thread::spawn(move || {
            let mut v = Vec::new();
            let _ = stderr.read_to_end(&mut v);
            v
        });
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            let mut b = vec![0u8; 65536];
            while let Ok(n) = stdout.read(&mut b) {
                if n == 0 || tx.send(b[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        let mut events = Vec::new();
        let mut prelude = Vec::new();
        let mut started = false;
        let mut rest = Vec::new();
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(120) {
            let mut out = Vec::new();
            let got = rx.recv_timeout(Duration::from_millis(20));
            let now = Instant::now();
            match got {
                Ok(d) => {
                    let mut d = d;
                    if !started {
                        prelude.extend_from_slice(&d);
                        match prelude.windows(TRIGGER.len()).position(|w| w == TRIGGER) {
                            Some(p) => {
                                started = true;
                                d = prelude.split_off(p);
                            }
                            None => continue,
                        }
                    }
                    m.input(
                        &mut Io {
                            out: &mut out,
                            events: &mut events,
                            now,
                        },
                        &d,
                    );
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    break;
                }
            }
            if started && m.phase() == Phase::Running {
                m.tick(&mut Io {
                    out: &mut out,
                    events: &mut events,
                    now,
                });
                while m.wants_pump() && out.len() < 1 << 20 {
                    m.pump(&mut Io {
                        out: &mut out,
                        events: &mut events,
                        now,
                    });
                }
            }
            if !out.is_empty() {
                stdin.write_all(&out).unwrap();
                stdin.flush().unwrap();
            }
            if m.phase() != Phase::Running {
                rest.extend(m.take_rest());
                if m.phase() == Phase::Aborted {
                    break;
                }
            }
        }
        drop(stdin);
        while let Ok(d) = rx.recv_timeout(Duration::from_secs(5)) {
            if m.phase() == Phase::Done {
                rest.extend_from_slice(&d);
            }
        }
        let _ = child.wait();
        (
            events,
            rest,
            String::from_utf8_lossy(&errs.join().unwrap_or_default()).into_owned(),
        )
    }

    fn sha(d: &[u8]) -> String {
        // sha256sum is in the image; compute via md5 here would be circular, so compare with the tool.
        let mut m = Md5::new();
        m.update(d);
        hex(&m.finish())
    }
    fn hex(d: &[u8]) -> String {
        d.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn download(flags: &str, size: usize, name: &str) {
        let script = format!(
            "cd /tmp && head -c {size} /dev/urandom > '{name}' && md5sum < '{name}' >&2 && exec tsz {flags} -q '{name}'"
        );
        let sink = MemSink::new();
        let r = Receiver::new(
            PipeProps::CLEAN,
            Limits::default(),
            Box::new(sink.clone()),
            Instant::now(),
        );
        let (ev, rest, err) = drive(&script, Box::new(r));
        let got = sink.taken();
        assert!(
            matches!(ev.last(), Some(TransferEvent::Finished { files_ok: 1, .. })),
            "{ev:?} {err}"
        );
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].meta.name, name);
        assert_eq!(got[0].data.len(), size);
        assert_eq!(
            sha(&got[0].data),
            err.split_whitespace().next().unwrap_or(""),
            "flags {flags} size {size}"
        );
        assert!(
            String::from_utf8_lossy(&rest).contains("Saved"),
            "the remote prints our EXIT text: {rest:?}"
        );
    }

    #[test]
    #[ignore = "needs the Docker fixture image"]
    fn trzsz_ref_download() {
        for flags in ["", "-b", "-b -e"] {
            for size in [0usize, 1, 1000, 300_000] {
                download(flags, size, "ref file \u{e9}.bin");
            }
        }
    }

    fn upload(flags: &str, size: usize, name: &str) {
        let data = Rng::new(size as u64 + 9).bytes(size);
        let script = format!(
            "cd /tmp && rm -rf up && mkdir up && cd up && trz {flags} -q; ls -l; md5sum *; echo END"
        );
        let f = MemSource::file(name, data.clone());
        let s = Sender::new(PipeProps::CLEAN, Limits::default(), vec![f], Instant::now());
        let (ev, rest, _) = drive(&script, Box::new(s));
        assert!(
            matches!(ev.last(), Some(TransferEvent::Finished { files_ok: 1, .. })),
            "{ev:?}"
        );
        let text = String::from_utf8_lossy(&rest).into_owned();
        assert!(
            text.contains(&sha(&data)),
            "flags {flags} size {size}: {text:?}"
        );
        assert!(text.contains("END"), "{text:?}");
    }

    #[test]
    #[ignore = "needs the Docker fixture image"]
    fn trzsz_ref_upload() {
        for flags in ["", "-b", "-b -e"] {
            for size in [0usize, 1, 1000, 300_000] {
                upload(flags, size, "up file.bin");
            }
        }
    }

    #[test]
    #[ignore = "needs the Docker fixture image"]
    fn trzsz_ref_big_download_chunks_grow_to_bufsize() {
        for flags in ["", "-b"] {
            download(flags, 30 << 20, "big.bin");
        }
    }

    #[test]
    #[ignore = "needs the Docker fixture image"]
    fn trzsz_ref_directory_download() {
        let script = "cd /tmp && rm -rf dd && mkdir -p 'dd/sub dir' && echo hello > dd/a.txt && head -c 5000 /dev/urandom > 'dd/sub dir/b.bin' && md5sum 'dd/sub dir/b.bin' >&2 && exec tsz -d -q dd";
        let sink = MemSink::new();
        let r = Receiver::new(
            PipeProps::CLEAN,
            Limits::default(),
            Box::new(sink.clone()),
            Instant::now(),
        );
        let (ev, _rest, err) = drive(script, Box::new(r));
        assert!(
            matches!(ev.last(), Some(TransferEvent::Finished { files_ok: 2, .. })),
            "{ev:?}"
        );
        let got = sink.taken();
        let b = got.iter().find(|f| f.meta.name == "b.bin").expect("b.bin");
        assert_eq!(b.meta.dir, ["dd", "sub dir"]);
        assert_eq!(sha(&b.data), err.split_whitespace().next().unwrap_or(""));
        assert!(
            got.iter()
                .any(|f| f.meta.name == "a.txt" && f.data == b"hello\n" && f.meta.dir == ["dd"])
        );
    }

    #[test]
    #[ignore = "needs the Docker fixture image"]
    fn trzsz_ref_directory_upload() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("tree");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("x.txt"), b"xx").unwrap();
        std::fs::write(root.join("sub/y.bin"), Rng::new(3).bytes(9000)).unwrap();
        let files = DirSource::tree(&root, 100).unwrap();
        let s = Sender::new(PipeProps::CLEAN, Limits::default(), files, Instant::now());
        let script = "cd /tmp && rm -rf up2 && mkdir up2 && cd up2 && trz -d -q; find . -type f | sort; md5sum tree/sub/y.bin; echo END";
        let (ev, rest, _) = drive(script, Box::new(s));
        assert!(
            matches!(ev.last(), Some(TransferEvent::Finished { files_ok: 2, .. })),
            "{ev:?}"
        );
        let text = String::from_utf8_lossy(&rest).into_owned();
        assert!(
            text.contains("./tree/x.txt")
                && text.contains("./tree/sub/y.bin")
                && text.contains("END"),
            "{text:?}"
        );
        assert!(text.contains(&sha(&Rng::new(3).bytes(9000))), "{text:?}");
    }

    #[test]
    #[ignore = "needs the Docker fixture image"]
    fn trzsz_ref_cancel_download_and_upload() {
        // Download: cancel after the first progress.
        struct CancelAfter(Receiver, bool);
        impl Machine for CancelAfter {
            fn protocol(&self) -> Protocol {
                Protocol::Trzsz
            }
            fn input(&mut self, io: &mut Io, d: &[u8]) {
                self.0.input(io, d);
                if !self.1
                    && io
                        .events
                        .iter()
                        .any(|e| matches!(e, TransferEvent::Progress { .. }))
                {
                    self.1 = true;
                    self.0.control(io, Control::Cancel);
                }
            }
            fn tick(&mut self, io: &mut Io) {
                self.0.tick(io)
            }
            fn pump(&mut self, io: &mut Io) {
                self.0.pump(io)
            }
            fn control(&mut self, io: &mut Io, c: Control) {
                self.0.control(io, c)
            }
            fn deadline(&self) -> Option<Instant> {
                self.0.deadline()
            }
            fn phase(&self) -> Phase {
                self.0.phase()
            }
            fn take_rest(&mut self) -> Vec<u8> {
                self.0.take_rest()
            }
            fn wants_pump(&self) -> bool {
                false
            }
        }
        let script =
            "cd /tmp && head -c 50000000 /dev/urandom > cc.bin && tsz -b -q cc.bin; echo AFTER";
        let r = Receiver::new(
            PipeProps::CLEAN,
            Limits::default(),
            Box::new(MemSink::new()),
            Instant::now(),
        );
        let (ev, _rest, _) = drive(script, Box::new(CancelAfter(r, false)));
        assert!(
            matches!(ev.last(), Some(TransferEvent::Cancelled { by_user: true })),
            "{ev:?}"
        );
    }
}
