//! ZMODEM, written from Chuck Forsberg's "The ZMODEM Inter Application File Transfer Protocol"
//! (1988): headers (ZHEX, ZBIN, ZBIN32), data subpackets (ZCRCE/G/Q/W), CRC-16 and CRC-32, ZDLE
//! escaping, ZRINIT capability flags, ZRPOS error recovery, crash recovery (ZCRECOV), ZSKIP,
//! batches, ZFIN/OO.
//!
//! What is implemented
//!
//! * [`Receiver`] (the remote ran `sz`) and [`Sender`] (the remote ran `rz`).
//! * Frames: ZRQINIT, ZRINIT, ZSINIT (the attention string is read and ignored, never sent
//!   anywhere), ZACK, ZFILE, ZSKIP, ZNAK, ZABORT, ZFIN, ZRPOS, ZDATA, ZEOF, ZFERR, ZCRC (answered),
//!   ZCHALLENGE (answered), ZCOMPL, ZCAN, ZFREECNT (answered), ZCOMMAND (never executed:
//!   answered with a failing ZCOMPL).
//! * Headers are sent as ZHEX when they carry no data, as ZBIN32 when the peer announced CANFC32
//!   (ZBIN otherwise) when data follows. Everything is accepted on input.
//! * Streaming with ZCRCG; the sender falls back to a window of one subpacket (ZCRCW, wait for
//!   ZACK) when the receiver did not announce full duplex and overlapped I/O, and honours a
//!   receiver buffer size from ZRINIT (segmented streaming).
//! * Escaping: ZDLE, DLE, XON, XOFF (and their 8-bit forms) always; CR after `@`; every control
//!   character with ESCCTL (the receiver asks for it in ZRINIT, and this side adds it when the
//!   pipe says so: [`PipeProps::escape_ctl`]); 0x7f/0xff as ZRUB0/ZRUB1 when escaping controls.
//!   ESC8 escapes the C1 controls and 0xFF; bytes 0xA0-0xFE cannot be protected by the protocol,
//!   so a path that strips the 8th bit cannot carry binary ZMODEM data (use trzsz's base64 mode).
//! * Receiver: unescaped XON/XOFF in the stream are ignored; 5 consecutive CAN abort.
//! * Not implemented: ZCOMMAND execution (deliberately), ZMCRC/ZMDIFF/ZMNEW management options on
//!   the sender side (the receiving sink decides), compression/encryption flags (never offered),
//!   ZSINIT-initiated escaping requests from our sender.

use super::common::*;
use super::crc::{crc16_update, crc32_update};
use super::*;
use std::time::Duration;

pub const ZPAD: u8 = b'*';
pub const ZDLE: u8 = 0x18;
pub const ZBIN: u8 = b'A';
pub const ZHEX: u8 = b'B';
pub const ZBIN32: u8 = b'C';

pub const ZRQINIT: u8 = 0;
pub const ZRINIT: u8 = 1;
pub const ZSINIT: u8 = 2;
pub const ZACK: u8 = 3;
pub const ZFILE: u8 = 4;
pub const ZSKIP: u8 = 5;
pub const ZNAK: u8 = 6;
pub const ZABORT: u8 = 7;
pub const ZFIN: u8 = 8;
pub const ZRPOS: u8 = 9;
pub const ZDATA: u8 = 10;
pub const ZEOF: u8 = 11;
pub const ZFERR: u8 = 12;
pub const ZCRC: u8 = 13;
pub const ZCHALLENGE: u8 = 14;
pub const ZCOMPL: u8 = 15;
pub const ZCAN: u8 = 16;
pub const ZFREECNT: u8 = 17;
pub const ZCOMMAND: u8 = 18;
pub const ZSTDERR: u8 = 19;

pub const ZCRCE: u8 = b'h';
pub const ZCRCG: u8 = b'i';
pub const ZCRCQ: u8 = b'j';
pub const ZCRCW: u8 = b'k';
const ZRUB0: u8 = b'l';
const ZRUB1: u8 = b'm';

pub const CANFDX: u8 = 0x01;
pub const CANOVIO: u8 = 0x02;
pub const CANBRK: u8 = 0x04;
pub const CANFC32: u8 = 0x20;
pub const ESCCTL: u8 = 0x40;
pub const ESC8: u8 = 0x80;

pub const ZCBIN: u8 = 1;
pub const ZCRECOV: u8 = 3;

/// Largest data subpacket accepted (the specification's usual maximum is 8192).
const MAX_SUB: usize = 8192 + 64;
/// Bytes of file data per subpacket when sending.
const SUBPACKET: usize = 8192;
/// A burst of output per `pump`.
const BURST: usize = 32 * 1024;
/// Streaming limit: at most this much data is sent ahead of what the receiver acknowledged (a
/// ZCRCQ every `Q_EVERY` bytes asks for an acknowledgement without stopping). Whatever was sent
/// cannot be taken back, and a receiver that finds an error answers every following subpacket
/// with another ZRPOS until it gives up: the window bounds that.
/// The window starts small, doubles each time a full window was acknowledged, up to the limit, and
/// drops back after an error (ZRPOS): a clean pipe streams at full speed after a few round trips,
/// a damaged one never has much in flight.
const FLOW_START: u64 = 32 * 1024;
const FLOW_AFTER_ERROR: u64 = 16 * 1024;
const FLOW_MAX_CLEAN: u64 = 1 << 20;
const FLOW_MAX_CAUTIOUS: u64 = 32 * 1024;

/// The abort sequence: eight CAN then eight backspaces (the backspaces erase the CANs if the
/// other side was not listening).
pub const ABORT: [u8; 16] = [24, 24, 24, 24, 24, 24, 24, 24, 8, 8, 8, 8, 8, 8, 8, 8];

// ----- encoding ---------------------------------------------------------------------------------

/// Which extra characters this side escapes when it sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Esc {
    /// ESCCTL: every control character (0x00-0x1f, 0x80-0x9f, and 0x7f/0xff as ZRUB).
    pub ctl: bool,
    /// ESC8: the 8-bit controls and 0xFF.
    pub hi: bool,
}

/// Per-byte classes for sending: 0 plain, 1 escape, 2 escape only after `@` (CR).
fn esc_table(e: Esc) -> [u8; 256] {
    let mut t = [0u8; 256];
    for c in 0..=255u8 {
        t[c as usize] = match c {
            0x18 | 0x10 | 0x90 | 0x11 | 0x91 | 0x13 | 0x93 => 1,
            0x0d | 0x8d => {
                if e.ctl {
                    1
                } else {
                    2
                }
            }
            0x7f if e.ctl => 1,
            0xff if e.ctl || e.hi => 1,
            _ if e.ctl && c & 0x60 == 0 => 1,
            _ if e.hi && c >= 0x80 && c & 0x60 == 0 => 1,
            _ => 0,
        };
    }
    t
}

#[inline]
fn put_escaped(out: &mut Vec<u8>, c: u8) {
    match c {
        0x7f => out.extend_from_slice(&[ZDLE, ZRUB0]),
        0xff => out.extend_from_slice(&[ZDLE, ZRUB1]),
        _ => out.extend_from_slice(&[ZDLE, c ^ 0x40]),
    }
}

/// Escape `data` into `out`. `prev` is the last original byte sent (for the `@` CR rule).
fn escape_into(out: &mut Vec<u8>, tab: &[u8; 256], data: &[u8], prev: &mut u8) {
    for &c in data {
        match tab[c as usize] {
            0 => out.push(c),
            1 => put_escaped(out, c),
            _ => {
                if *prev & 0x7f == b'@' {
                    put_escaped(out, c)
                } else {
                    out.push(c)
                }
            }
        }
        *prev = c;
    }
}

const HEXD: &[u8; 16] = b"0123456789abcdef";

/// A hex header: `**` ZDLE `B`, type and four bytes and the CRC-16 as 14 lowercase hex digits,
/// CR, LF with the high bit set, and XON (not after ZFIN and ZACK).
pub fn write_hex_header(out: &mut Vec<u8>, typ: u8, p: [u8; 4]) {
    out.extend_from_slice(&[ZPAD, ZPAD, ZDLE, ZHEX]);
    let mut b = [0u8; 7];
    b[0] = typ;
    b[1..5].copy_from_slice(&p);
    let crc = crc16_update(0, &b[..5]);
    b[5] = (crc >> 8) as u8;
    b[6] = crc as u8;
    for x in b {
        out.push(HEXD[(x >> 4) as usize]);
        out.push(HEXD[(x & 15) as usize]);
    }
    out.extend_from_slice(&[b'\r', 0x8a]);
    if typ != ZFIN && typ != ZACK {
        out.push(0x11);
    }
}

/// A binary header (ZBIN with CRC-16 or ZBIN32 with CRC-32), escaped for this side's [`Esc`].
pub fn write_bin_header(out: &mut Vec<u8>, typ: u8, p: [u8; 4], crc32: bool, tab: &[u8; 256]) {
    out.extend_from_slice(&[ZPAD, ZDLE, if crc32 { ZBIN32 } else { ZBIN }]);
    let mut raw = [0u8; 9];
    raw[0] = typ;
    raw[1..5].copy_from_slice(&p);
    let n = if crc32 {
        let c = !crc32_update(0xFFFF_FFFF, &raw[..5]);
        raw[5..9].copy_from_slice(&c.to_le_bytes());
        9
    } else {
        let c = crc16_update(0, &raw[..5]);
        raw[5] = (c >> 8) as u8;
        raw[6] = c as u8;
        7
    };
    let mut prev = 0;
    escape_into(out, tab, &raw[..n], &mut prev);
}

/// One data subpacket: the escaped data, ZDLE and the terminator, and the CRC over data and terminator.
pub fn write_subpacket(out: &mut Vec<u8>, data: &[u8], term: u8, crc32: bool, tab: &[u8; 256]) {
    let mut prev = 0;
    escape_into(out, tab, data, &mut prev);
    out.extend_from_slice(&[ZDLE, term]);
    let mut crc = [0u8; 4];
    let n = if crc32 {
        let c = !crc32_update(crc32_update(0xFFFF_FFFF, data), &[term]);
        crc = c.to_le_bytes();
        4
    } else {
        let c = crc16_update(crc16_update(0, data), &[term]);
        crc[0] = (c >> 8) as u8;
        crc[1] = c as u8;
        2
    };
    escape_into(out, tab, &crc[..n], &mut prev);
}

// ----- decoding ---------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Enc {
    Hex,
    Bin,
    Bin32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hdr {
    pub typ: u8,
    pub p: [u8; 4],
    pub enc: Enc,
}

impl Hdr {
    pub fn pos(&self) -> u32 {
        u32::from_le_bytes(self.p)
    }
    /// ZF0 (the last of the four bytes).
    pub fn zf0(&self) -> u8 {
        self.p[3]
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Frame {
    Hdr(Hdr),
    /// A header that failed its CRC or was malformed.
    BadHdr,
    /// A data subpacket; the data is in [`Parser::data`].
    Sub {
        term: u8,
        ok: bool,
    },
    /// Five consecutive CAN.
    Abort,
}

#[derive(Debug, Clone, Copy)]
enum PS {
    Hunt,
    Pad,
    Type,
    Hex { n: u8 },
    Bin { n: u8, crc32: bool },
    Data { crc32: bool },
    DataCrc { crc32: bool, term: u8, n: u8 },
}

/// Incremental frame parser: any chunking of the input gives the same frames.
pub struct Parser {
    st: PS,
    zdle: bool,
    cans: u8,
    hex_hi: Option<u8>,
    raw: [u8; 16],
    data: Vec<u8>,
    got_crc: [u8; 4],
    /// After which headers a data subpacket follows (the receiving side's view).
    rx: bool,
    bad_data: bool,
    auto_crc: bool,
    /// A HEX header that carries data was just read: its CR, LF are still to come, before the data.
    hex_tail: bool,
}

enum D {
    None,
    Byte(u8),
    Term(u8),
    Err,
}

impl Parser {
    /// `rx`: this side receives files, so ZFILE, ZSINIT, ZDATA and ZCOMMAND headers are followed by data.
    pub fn new(rx: bool) -> Parser {
        Parser {
            st: PS::Hunt,
            zdle: false,
            cans: 0,
            hex_hi: None,
            raw: [0; 16],
            data: Vec::new(),
            got_crc: [0; 4],
            rx,
            bad_data: false,
            auto_crc: false,
            hex_tail: false,
        }
    }

    /// The data of the last [`Frame::Sub`].
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    pub fn take_data(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.data)
    }

    fn hunting(&mut self) {
        self.st = PS::Hunt;
        self.zdle = false;
        self.hex_hi = None;
    }

    fn unescape(&mut self, b: u8) -> D {
        if self.zdle {
            self.zdle = false;
            return match b {
                ZCRCE | ZCRCG | ZCRCQ | ZCRCW => D::Term(b),
                ZRUB0 => D::Byte(0x7f),
                ZRUB1 => D::Byte(0xff),
                _ if b & 0x60 == 0x40 => D::Byte(b ^ 0x40),
                _ => D::Err,
            };
        }
        match b {
            ZDLE => {
                self.zdle = true;
                D::None
            }
            0x11 | 0x13 | 0x91 | 0x93 => D::None,
            _ => D::Byte(b),
        }
    }

    /// Consume bytes of `input` from `*i` until a frame completes (returned) or the input ends.
    pub fn step(&mut self, input: &[u8], i: &mut usize) -> Option<Frame> {
        while *i < input.len() {
            // Fast path: plain data bytes go straight to the buffer.
            if let PS::Data { .. } = self.st
                && !self.zdle
                && !self.hex_tail
            {
                let run = input[*i..]
                    .iter()
                    .position(|&b| matches!(b, ZDLE | 0x11 | 0x13 | 0x91 | 0x93))
                    .unwrap_or(input.len() - *i);
                if run > 0 {
                    self.cans = 0;
                    if self.data.len() + run > MAX_SUB {
                        self.data.clear();
                        self.hunting();
                        *i += run;
                        return Some(Frame::Sub { term: 0, ok: false });
                    }
                    self.data.extend_from_slice(&input[*i..*i + run]);
                    *i += run;
                    continue;
                }
            }
            let b = input[*i];
            *i += 1;
            if b == ZDLE {
                self.cans = self.cans.saturating_add(1);
                if self.cans >= 5 {
                    self.cans = 0;
                    self.data.clear();
                    self.hunting();
                    return Some(Frame::Abort);
                }
            } else {
                self.cans = 0;
            }
            match self.st {
                PS::Hunt => {
                    if b == ZPAD {
                        self.st = PS::Pad;
                    }
                }
                PS::Pad => match b {
                    ZPAD => {}
                    ZDLE => self.st = PS::Type,
                    _ => self.hunting(),
                },
                PS::Type => match b {
                    ZBIN => self.st = PS::Bin { n: 0, crc32: false },
                    ZBIN32 => self.st = PS::Bin { n: 0, crc32: true },
                    ZHEX => self.st = PS::Hex { n: 0 },
                    ZPAD => self.st = PS::Pad,
                    _ => self.hunting(),
                },
                PS::Hex { n } => {
                    let v = match b {
                        b'0'..=b'9' => b - b'0',
                        b'a'..=b'f' => b - b'a' + 10,
                        _ => {
                            // Not a hex digit (uppercase is not allowed by the specification either).
                            self.hunting();
                            if b == ZPAD {
                                self.st = PS::Pad;
                            }
                            return Some(Frame::BadHdr);
                        }
                    };
                    match self.hex_hi.take() {
                        None => self.hex_hi = Some(v),
                        Some(h) => {
                            self.raw[n as usize] = (h << 4) | v;
                            if n == 6 {
                                self.hunting();
                                let crc = crc16_update(0, &self.raw[..5]);
                                if crc == u16::from_be_bytes([self.raw[5], self.raw[6]]) {
                                    return Some(self.header(Enc::Hex));
                                }
                                return Some(Frame::BadHdr);
                            }
                            self.st = PS::Hex { n: n + 1 };
                        }
                    }
                }
                PS::Bin { n, crc32 } => match self.unescape(b) {
                    D::Byte(v) => {
                        self.raw[n as usize] = v;
                        let need = if crc32 { 9 } else { 7 };
                        if n + 1 == need {
                            self.hunting();
                            let ok = if crc32 {
                                !crc32_update(0xFFFF_FFFF, &self.raw[..5])
                                    == u32::from_le_bytes([
                                        self.raw[5],
                                        self.raw[6],
                                        self.raw[7],
                                        self.raw[8],
                                    ])
                            } else {
                                crc16_update(0, &self.raw[..5])
                                    == u16::from_be_bytes([self.raw[5], self.raw[6]])
                            };
                            if ok {
                                return Some(self.header(if crc32 {
                                    Enc::Bin32
                                } else {
                                    Enc::Bin
                                }));
                            }
                            return Some(Frame::BadHdr);
                        }
                        self.st = PS::Bin { n: n + 1, crc32 };
                    }
                    D::None => {}
                    D::Term(_) | D::Err => {
                        self.hunting();
                        return Some(Frame::BadHdr);
                    }
                },
                PS::Data { crc32 } => {
                    // Consume the raw CR/LF/XON trailer that follows a HEX header *before*
                    // unescaping, so a ZDLE-escaped CR/LF at byte 0 of the payload is preserved.
                    if self.hex_tail
                        && self.data.is_empty()
                        && !self.zdle
                        && matches!(b, 0x0d | 0x8d | 0x0a | 0x8a | 0x11 | 0x91)
                    {
                        continue;
                    }
                    self.hex_tail = false;
                    match self.unescape(b) {
                        D::Byte(v) => {
                            if self.data.len() >= MAX_SUB {
                                self.data.clear();
                                self.hunting();
                                return Some(Frame::Sub { term: 0, ok: false });
                            }
                            self.data.push(v);
                        }
                        D::Term(t) => {
                            self.st = PS::DataCrc {
                                crc32,
                                term: t,
                                n: 0,
                            };
                            self.bad_data = false;
                        }
                        D::None => {}
                        D::Err => {
                            self.data.clear();
                            self.hunting();
                            return Some(Frame::Sub { term: 0, ok: false });
                        }
                    }
                }
                PS::DataCrc { crc32, term, n } => match self.unescape(b) {
                    D::Byte(v) => {
                        self.got_crc[n as usize] = v;
                        let need = if crc32 { 4 } else { 2 };
                        if n + 1 == need {
                            let ok16 = !crc32
                                && crc16_update(crc16_update(0, &self.data), &[term])
                                    == u16::from_be_bytes([self.got_crc[0], self.got_crc[1]]);
                            if !crc32 && self.auto_crc && !ok16 {
                                // After a HEX header the sender may use either width: it was not CRC-16, try CRC-32.
                                self.auto_crc = false;
                                self.st = PS::DataCrc {
                                    crc32: true,
                                    term,
                                    n: n + 1,
                                };
                                continue;
                            }
                            self.auto_crc = false;
                            let ok = if crc32 {
                                !crc32_update(crc32_update(0xFFFF_FFFF, &self.data), &[term])
                                    == u32::from_le_bytes(self.got_crc)
                            } else {
                                crc16_update(crc16_update(0, &self.data), &[term])
                                    == u16::from_be_bytes([self.got_crc[0], self.got_crc[1]])
                            };
                            if matches!(term, ZCRCG | ZCRCQ) && ok {
                                // The frame continues: the next subpacket follows at once.
                                self.st = PS::Data { crc32 };
                                return Some(Frame::Sub { term, ok });
                            }
                            self.hunting();
                            return Some(Frame::Sub { term, ok });
                        }
                        self.st = PS::DataCrc {
                            crc32,
                            term,
                            n: n + 1,
                        };
                    }
                    D::None => {}
                    D::Term(_) | D::Err => {
                        self.data.clear();
                        self.hunting();
                        return Some(Frame::Sub { term: 0, ok: false });
                    }
                },
            }
        }
        None
    }

    /// A header was read; start the data state when one follows.
    fn header(&mut self, enc: Enc) -> Frame {
        let h = Hdr {
            typ: self.raw[0],
            p: [self.raw[1], self.raw[2], self.raw[3], self.raw[4]],
            enc,
        };
        if self.rx && matches!(h.typ, ZFILE | ZSINIT | ZDATA | ZCOMMAND) {
            self.data.clear();
            // After a HEX header (ZSINIT when escaping is requested) the data CRC width is not
            // stated: accept either, CRC-16 first.
            self.auto_crc = enc == Enc::Hex;
            self.hex_tail = enc == Enc::Hex;
            self.st = PS::Data {
                crc32: enc == Enc::Bin32,
            };
        }
        Frame::Hdr(h)
    }

    /// Back to hunting for a header (the machine decided to ignore the data that follows).
    pub fn resync(&mut self) {
        self.data.clear();
        self.hunting();
    }
}

// ----- the file information string ---------------------------------------------------------------

struct Info {
    name: Vec<u8>,
    size: Option<u64>,
    mtime: Option<i64>,
    mode: Option<u32>,
}

fn parse_info(d: &[u8]) -> Option<Info> {
    let nul = d.iter().position(|&b| b == 0)?;
    let name = d[..nul].to_vec();
    let rest = &d[nul + 1..];
    let end = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
    let text = String::from_utf8_lossy(&rest[..end]);
    let mut it = text.split_ascii_whitespace();
    let size = it.next().and_then(|s| s.parse::<u64>().ok());
    let mtime = it
        .next()
        .and_then(|s| i64::from_str_radix(s, 8).ok())
        .filter(|&t| t > 0)
        .map(super::common::sane_mtime);
    let mode = it.next().and_then(|s| u32::from_str_radix(s, 8).ok());
    Some(Info {
        name,
        size,
        mtime,
        mode,
    })
}

fn file_info(m: &FileMeta, files_left: usize, bytes_left: u64) -> Vec<u8> {
    let mut v = Vec::with_capacity(m.name.len() + 64);
    v.extend_from_slice(m.name.as_bytes());
    v.push(0);
    let line = format!(
        "{} {:o} {:o} 0 {} {}",
        m.size.unwrap_or(0),
        m.mtime.unwrap_or(0).max(0),
        m.mode.unwrap_or(0o100644),
        files_left,
        bytes_left
    );
    v.extend_from_slice(line.as_bytes());
    v.push(0);
    v
}

fn put_pos(pos: u64) -> [u8; 4] {
    (pos.min(u32::MAX as u64) as u32).to_le_bytes()
}

// ----- the receiver -------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rx {
    /// ZRINIT sent (or about to be); waiting for ZFILE, ZSINIT, ZFIN.
    Init,
    SinitData,
    CommandData,
    /// A ZFILE header arrived; its information subpacket is next.
    FileInfo,
    /// ZRPOS (or nothing yet) sent for the current file; data frames follow.
    File,
    /// ZFIN answered; the sender's `OO` follows.
    Oo {
        seen: u8,
    },
    Over,
}

struct Cur {
    name: String,
    pos: u64,
    /// The size the sender announced (`None`: it did not say).
    size: Option<u64>,
}

/// Receives files sent by a remote `sz` (or any ZMODEM sender).
pub struct Receiver {
    props: PipeProps,
    limits: Limits,
    sink: Box<dyn FileSink>,
    parser: Parser,
    st: Rx,
    batch: Batch,
    dog: Watchdog,
    retry_at: Option<Instant>,
    retries: u32,
    /// Bad headers in a row (a good header ends the run).
    bad_run: u32,
    /// A header that started while waiting for the sender's `OO` is being read.
    oo_hdr: bool,
    /// Leading `*` bytes (0..=2) seen while waiting for `OO`, before confirming `*\x18`/`**\x18`.
    oo_stars: u8,
    cur: Option<Cur>,
    discard: bool,
    skip_next: bool,
    /// The whole raw ZFILE information subpacket (name, size, and lsz's files and bytes left) of
    /// the last file answered with ZSKIP: the sender repeats the ZFILE when
    /// that reply is lost, and the repeat must get ZSKIP again, not a second result or a transfer.
    last_refused: Option<Vec<u8>>,
    spoke: bool,
    phase: Phase,
    rest: Vec<u8>,
    last_oo: Option<Instant>,
    /// The remote aborted: replies produced earlier in the same chunk are dropped (nobody listens).
    remote_abort: bool,
}

impl Receiver {
    pub fn new(
        props: PipeProps,
        limits: Limits,
        sink: Box<dyn FileSink>,
        start: Instant,
    ) -> Receiver {
        let stall = limits.stall_timeout;
        Receiver {
            props,
            limits,
            sink,
            parser: Parser::new(true),
            st: Rx::Init,
            batch: Batch::new(),
            dog: Watchdog::new(start, stall),
            retry_at: None,
            retries: 0,
            bad_run: 0,
            oo_hdr: false,
            oo_stars: 0,
            cur: None,
            discard: false,
            skip_next: false,
            last_refused: None,
            spoke: false,
            phase: Phase::Running,
            rest: Vec::new(),
            last_oo: None,
            remote_abort: false,
        }
    }

    fn zrinit(&mut self, io: &mut Io) {
        let mut f = CANFDX | CANOVIO | CANFC32;
        if self.props.escape_ctl {
            f |= ESCCTL;
        }
        if !self.props.eight_bit {
            f |= ESC8;
        }
        write_hex_header(io.out, ZRINIT, [0, 0, 0, f]);
        self.spoke = true;
        self.arm(io);
    }

    fn arm(&mut self, io: &Io) {
        self.retry_at = Some(io.now + self.limits.retry_timeout);
    }

    fn hdr(&mut self, io: &mut Io, typ: u8, pos: u64) {
        write_hex_header(io.out, typ, put_pos(pos));
        self.spoke = true;
        self.arm(io);
    }

    fn end_file(&mut self, io: &mut Io, complete: bool, result: Option<FileResult>) {
        let Some(c) = self.cur.take() else { return };
        let stored = match self.sink.finish(complete) {
            Ok(n) => n,
            Err(e) => {
                self.batch
                    .end_file(io, FileResult::Failed(FailReason::Io(e.to_string())));
                let _ = c;
                return;
            }
        };
        let res = result.unwrap_or(FileResult::Done {
            bytes: c.pos,
            stored_as: stored,
        });
        self.batch.end_file(io, res);
    }

    fn finish(&mut self, io: &mut Io, ev: TransferEvent, abort: bool, phase: Phase) {
        if self.cur.is_some() {
            let r = match &ev {
                TransferEvent::Failed(f) => FileResult::Failed(f.clone()),
                _ => FileResult::Failed(FailReason::Cancelled),
            };
            self.end_file(io, false, Some(r));
        }
        if abort {
            io.out.extend_from_slice(&ABORT);
        }
        self.sink
            .transfer_over(matches!(ev, TransferEvent::Finished { .. }));
        io.events.push(ev);
        self.phase = phase;
        self.retry_at = None;
    }

    fn fail(&mut self, io: &mut Io, reason: FailReason, abort: bool) {
        self.remote_abort = matches!(reason, FailReason::RemoteCancelled(_));
        self.finish(io, TransferEvent::Failed(reason), abort, Phase::Aborted);
    }

    /// Ask the sender (again) for the current position.
    fn want_pos(&mut self, io: &mut Io) {
        let pos = self.cur.as_ref().map_or(0, |c| c.pos);
        self.discard = true;
        self.hdr(io, ZRPOS, pos);
    }

    fn retry(&mut self, io: &mut Io) {
        self.retries += 1;
        if self.retries > self.limits.max_retries {
            self.fail(io, FailReason::TooManyErrors, true);
            return;
        }
        match self.st {
            Rx::Init | Rx::SinitData | Rx::CommandData | Rx::FileInfo => self.zrinit(io),
            Rx::File => self.want_pos(io),
            Rx::Oo { .. } | Rx::Over => {}
        }
    }

    fn on_file_info(&mut self, io: &mut Io, data: &[u8]) {
        let Some(info) = parse_info(data) else {
            // No NUL: not a file information subpacket.
            self.hdr(io, ZNAK, 0);
            return;
        };
        // Another file with the same name and size is a different file: only a ZFILE whose whole
        // information subpacket is identical is the repeat of one we skipped.
        if self.last_refused.as_deref() == Some(data) {
            // The ZSKIP for this file was lost and the sender repeated its ZFILE: skip it again.
            self.hdr(io, ZSKIP, 0);
            self.st = Rx::Init;
            return;
        }
        self.last_refused = Some(data.to_vec());
        if self.batch.index >= self.limits.max_files {
            self.fail(
                io,
                FailReason::LimitExceeded(format!("more than {} files", self.limits.max_files)),
                true,
            );
            return;
        }
        let name = match sanitize_name(&info.name) {
            Ok(n) => n,
            Err(e) => {
                // Refuse this file, keep the batch going.
                self.batch.start_file(
                    io,
                    &super::names::display_text(&String::from_utf8_lossy(&info.name), 40),
                    info.size,
                    0,
                );
                self.batch
                    .end_file(io, FileResult::Failed(FailReason::BadName(e.to_string())));
                self.hdr(io, ZSKIP, 0);
                self.st = Rx::Init;
                return;
            }
        };
        let meta = FileMeta {
            name: name.clone(),
            name_changed: super::names::name_changed(&info.name, &name),
            size: info.size,
            mtime: info.mtime,
            mode: info.mode,
            ..FileMeta::default()
        };
        if let Some(sz) = info.size {
            let r = if sz > u64::from(u32::MAX) {
                Err(FailReason::LimitExceeded(
                    "ZMODEM positions are 32 bits: files of 4 GiB or more cannot be sent".into(),
                ))
            } else {
                self.batch.within_limits(&self.limits, sz)
            };
            if let Err(r) = r {
                self.batch.start_file(io, &name, info.size, 0);
                self.batch.end_file(io, FileResult::Failed(r));
                self.hdr(io, ZSKIP, 0);
                self.st = Rx::Init;
                return;
            }
        }
        if self.skip_next {
            self.skip_next = false;
            self.batch.start_file(io, &name, info.size, 0);
            self.batch.end_file(io, FileResult::Skipped);
            self.hdr(io, ZSKIP, 0);
            self.st = Rx::Init;
            return;
        }
        match self.sink.open(&meta) {
            Ok(SinkOpen::Skip) => {
                self.batch.start_file(io, &name, info.size, 0);
                self.batch.end_file(io, FileResult::Skipped);
                self.hdr(io, ZSKIP, 0);
                self.st = Rx::Init;
            }
            Ok(SinkOpen::Fresh) => {
                // Every received file starts from zero: no local file's length is ever
                // reported to the remote.
                self.batch.start_file(io, &name, info.size, 0);
                self.last_refused = None;
                self.cur = Some(Cur {
                    name,
                    pos: 0,
                    size: info.size,
                });
                self.st = Rx::File;
                self.discard = false;
                self.retries = 0;
                self.hdr(io, ZRPOS, 0);
            }
            Err(e) => {
                self.batch.start_file(io, &name, info.size, 0);
                self.batch
                    .end_file(io, FileResult::Failed(FailReason::Io(e.to_string())));
                self.hdr(io, ZSKIP, 0);
                self.st = Rx::Init;
            }
        }
    }

    fn on_frame(&mut self, io: &mut Io, f: Frame) {
        match f {
            Frame::Abort => {
                self.fail(io, FailReason::RemoteCancelled(String::new()), false);
            }
            Frame::BadHdr => {
                // Garbage is not progress: it does not refresh the stall timer, and a run of bad
                // headers (any good one ends the run) spends a budget of `max_retries`.
                if matches!(self.st, Rx::Oo { .. } | Rx::Over) {
                    return;
                }
                self.bad_run += 1;
                if self.bad_run > self.limits.max_retries {
                    self.fail(io, FailReason::TooManyErrors, true);
                    return;
                }
                match self.st {
                    Rx::File => self.want_pos(io),
                    _ => self.hdr(io, ZNAK, 0),
                }
            }
            Frame::Hdr(h) => {
                self.dog.touch(io.now);
                self.bad_run = 0;
                self.on_header(io, h);
            }
            Frame::Sub { term, ok } => self.on_sub(io, term, ok),
        }
    }

    fn on_header(&mut self, io: &mut Io, h: Hdr) {
        if matches!(self.st, Rx::Oo { .. }) {
            return;
        }
        // A new header ends any data we were ignoring.
        match h.typ {
            ZRQINIT => {
                self.parser.resync();
                if self.st == Rx::File {
                    // The sender restarted its handshake mid-file: ask for the position again.
                    self.want_pos(io);
                } else {
                    self.st = Rx::Init;
                    self.zrinit(io);
                }
            }
            ZSINIT => self.st = Rx::SinitData,
            ZCOMMAND => self.st = Rx::CommandData,
            ZFILE => {
                if self.st == Rx::File {
                    // A repeated ZFILE for the file in progress (our ZRPOS was lost): answer again.
                    self.parser.resync();
                    self.discard = true;
                    let pos = self.cur.as_ref().map_or(0, |c| c.pos);
                    self.hdr(io, ZRPOS, pos);
                    // Its info subpacket follows: swallow it.
                    self.st = Rx::File;
                    return;
                }
                self.st = Rx::FileInfo;
            }
            ZDATA => {
                if self.st != Rx::File {
                    self.parser.resync();
                    self.hdr(io, ZNAK, 0);
                    return;
                }
                let pos = self.cur.as_ref().map_or(0, |c| c.pos);
                if u64::from(h.pos()) == pos & 0xFFFF_FFFF {
                    self.discard = false;
                } else {
                    self.discard = true;
                    self.parser.resync();
                    self.want_pos(io);
                }
            }
            ZEOF => {
                if self.st == Rx::File {
                    let at = self.cur.as_ref().map_or(0, |c| c.pos);
                    if u64::from(h.pos()) == at & 0xFFFF_FFFF {
                        // A sender that ends the file early has not sent what it announced: the
                        // file is cut short, not done. (More than announced is fine: a file can
                        // grow while it is sent, and `0` means "unknown" for some senders.)
                        let short = self
                            .cur
                            .as_ref()
                            .and_then(|c| c.size.filter(|&s| s > at).map(|s| (at, s)));
                        match short {
                            Some((got, announced)) => self.end_file(
                                io,
                                false,
                                Some(FileResult::Failed(FailReason::Protocol(format!(
                                    "the file ended after {got} of {announced} bytes"
                                )))),
                            ),
                            None => self.end_file(io, true, None),
                        }
                        self.st = Rx::Init;
                        self.retries = 0;
                        self.zrinit(io);
                    } else {
                        self.want_pos(io);
                    }
                }
            }
            ZFIN => {
                if self.cur.is_some() {
                    self.end_file(
                        io,
                        false,
                        Some(FileResult::Failed(FailReason::Protocol(
                            "ZFIN before the end of the file".into(),
                        ))),
                    );
                }
                write_hex_header(io.out, ZFIN, [0; 4]);
                self.st = Rx::Oo { seen: 0 };
                self.retry_at = Some(io.now + Duration::from_millis(500));
                self.spoke = true;
            }
            ZCHALLENGE => self.hdr(io, ZACK, u64::from(h.pos())),
            ZFREECNT => self.hdr(io, ZACK, 0),
            ZABORT | ZCAN | ZFERR => {
                self.fail(io, FailReason::RemoteCancelled(String::new()), false);
            }
            _ => {}
        }
    }

    fn on_sub(&mut self, io: &mut Io, term: u8, ok: bool) {
        match self.st {
            Rx::SinitData => {
                self.parser.take_data();
                self.st = Rx::Init;
                if ok {
                    self.hdr(io, ZACK, 1);
                } else {
                    self.hdr(io, ZNAK, 0);
                }
            }
            Rx::CommandData => {
                // Never run what the remote asks for: report failure.
                self.parser.take_data();
                self.st = Rx::Init;
                self.hdr(io, ZCOMPL, 1);
            }
            Rx::FileInfo => {
                self.dog.touch(io.now);
                let data = self.parser.take_data();
                if ok {
                    self.on_file_info(io, &data);
                } else {
                    self.hdr(io, ZNAK, 0);
                    self.st = Rx::Init;
                }
            }
            Rx::File => {
                if self.discard {
                    self.parser.data.clear();
                    return;
                }
                if !ok {
                    self.parser.data.clear();
                    self.want_pos(io);
                    return;
                }
                let Some(cur) = self.cur.as_mut() else { return };
                let len = self.parser.data.len() as u64;
                let new_pos = cur.pos + len;
                if new_pos > u64::from(u32::MAX)
                    || new_pos > self.limits.max_file_bytes
                    || self.batch.bytes.saturating_add(new_pos) > self.limits.max_batch_bytes
                {
                    let r = FailReason::LimitExceeded("the remote sent more than allowed".into());
                    self.parser.data.clear();
                    self.fail(io, r, true);
                    return;
                }
                if let Err(e) = self.sink.write(&self.parser.data) {
                    self.parser.data.clear();
                    let name = cur.name.clone();
                    let _ = name;
                    self.end_file(
                        io,
                        false,
                        Some(FileResult::Failed(FailReason::Io(e.to_string()))),
                    );
                    self.discard = true;
                    self.parser.resync();
                    self.st = Rx::Init;
                    self.hdr(io, ZSKIP, 0);
                    return;
                }
                self.parser.data.clear();
                cur.pos = new_pos;
                let pos = cur.pos;
                self.dog.touch(io.now);
                self.retries = 0;
                self.batch.progress(io, pos);
                self.arm(io);
                if matches!(term, ZCRCQ | ZCRCW) {
                    self.hdr(io, ZACK, pos);
                }
            }
            _ => {
                self.parser.data.clear();
            }
        }
    }
}

impl Machine for Receiver {
    fn protocol(&self) -> Protocol {
        Protocol::Zmodem
    }

    fn input(&mut self, io: &mut Io, data: &[u8]) {
        let mut i = 0;
        let out_start = io.out.len();
        while i < data.len() && self.phase == Phase::Running {
            if let Rx::Oo { seen } = self.st {
                // The sender's `OO`. A header that begins here (`*\x18` or `**\x18`) is the sender
                // repeating its ZFIN (our answer had not reached it yet): the answer is on its way,
                // so it is read and dropped, and the sender's `OO` is still awaited. Do not commit
                // to `oo_hdr` on bare `*` alone so a shell prompt starting with `*` is not lost.
                if seen == 0 && self.oo_hdr {
                    if self.parser.step(data, &mut i).is_some() {
                        self.oo_hdr = false;
                    }
                    continue;
                }
                let b = data[i];
                if seen == 0 && self.oo_stars > 0 {
                    if b == b'*' && self.oo_stars == 1 {
                        self.oo_stars = 2;
                        i += 1;
                        continue;
                    } else if b == ZDLE {
                        let stars = self.oo_stars;
                        self.oo_stars = 0;
                        self.oo_hdr = true;
                        let prefix = if stars == 2 {
                            b"**\x18".as_slice()
                        } else {
                            b"*\x18".as_slice()
                        };
                        let mut pi = 0;
                        while pi < prefix.len() {
                            if self.parser.step(prefix, &mut pi).is_some() {
                                self.oo_hdr = false;
                            }
                        }
                        i += 1;
                        continue;
                    } else {
                        for _ in 0..self.oo_stars {
                            self.rest.push(b'*');
                        }
                        self.oo_stars = 0;
                        self.finish_ok(io);
                        continue;
                    }
                }
                if seen == 0 && b == b'*' {
                    self.oo_stars = 1;
                    i += 1;
                    continue;
                }
                // Anything else is the terminal's.
                if seen == 0 && matches!(b, b'\r' | b'\n' | 0x8a | 0x11) {
                    // The tail of the sender's ZFIN header.
                    i += 1;
                } else if b == b'O' {
                    i += 1;
                    if seen + 1 >= 2 {
                        self.finish_ok(io);
                    } else {
                        self.st = Rx::Oo { seen: seen + 1 };
                    }
                } else {
                    self.finish_ok(io);
                }
                continue;
            }
            match self.parser.step(data, &mut i) {
                Some(f) => self.on_frame(io, f),
                None => break,
            }
        }
        if self.remote_abort {
            // The remote tool is gone (a CAN run ended the data): answers to the damaged data that
            // came just before it would only reach whatever is at its prompt now.
            io.out.truncate(out_start);
        }
        if self.phase != Phase::Running && i < data.len() {
            self.rest.extend_from_slice(&data[i..]);
        }
    }

    fn tick(&mut self, io: &mut Io) {
        if self.phase != Phase::Running {
            return;
        }
        if self.dog.expired(io.now) && !matches!(self.st, Rx::Oo { .. }) {
            self.fail(io, FailReason::Stalled, true);
            return;
        }
        if let Some(t) = self.retry_at
            && io.now >= t
        {
            if let Rx::Oo { .. } = self.st {
                self.finish_ok(io);
            } else {
                self.retry(io);
            }
        }
    }

    fn pump(&mut self, io: &mut Io) {
        if self.phase == Phase::Running && !self.spoke {
            self.zrinit(io);
        }
    }

    fn control(&mut self, io: &mut Io, c: Control) {
        if self.phase != Phase::Running {
            return;
        }
        match c {
            Control::Cancel => self.finish(
                io,
                TransferEvent::Cancelled { by_user: true },
                true,
                Phase::Aborted,
            ),
            Control::Skip => {
                if self.st == Rx::File && self.cur.is_some() {
                    self.end_file(io, false, Some(FileResult::Skipped));
                    self.discard = true;
                    self.parser.resync();
                    self.st = Rx::Init;
                    self.hdr(io, ZSKIP, 0);
                } else {
                    self.skip_next = true;
                }
            }
            _ => {}
        }
    }

    fn deadline(&self) -> Option<Instant> {
        if self.phase != Phase::Running {
            return None;
        }
        earliest(self.retry_at, Some(self.dog.deadline()))
    }

    fn phase(&self) -> Phase {
        self.phase
    }

    fn take_rest(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.rest)
    }

    fn wants_pump(&self) -> bool {
        self.phase == Phase::Running && !self.spoke
    }
}

impl Receiver {
    fn finish_ok(&mut self, io: &mut Io) {
        if self.oo_stars > 0 {
            for _ in 0..self.oo_stars {
                self.rest.push(b'*');
            }
            self.oo_stars = 0;
        }
        self.sink.transfer_over(true);
        let ev = self.batch.finished();
        io.events.push(ev);
        self.phase = Phase::Done;
        self.st = Rx::Over;
        self.retry_at = None;
        let _ = self.last_oo;
    }
}

// ----- the sender ---------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tx {
    /// Waiting for the receiver's ZRINIT (or sending ZRQINIT when we speak first).
    Init,
    /// ZFILE sent; waiting for ZRPOS / ZSKIP / ZCRC.
    FileSent,
    /// Sending data.
    Data,
    /// Window full (ZCRCW sent): waiting for ZACK.
    WaitAck,
    /// ZEOF sent: waiting for ZRINIT.
    EofSent,
    /// ZFIN sent: waiting for the receiver's ZFIN.
    FinSent,
    Over,
}

struct Out {
    file: OutFile,
    /// Current read position (of the next byte to put in a subpacket).
    pos: u64,
    /// Chunk read ahead (so the last subpacket can be marked ZCRCE).
    ahead: Vec<u8>,
    spare: Vec<u8>,
    ahead_valid: bool,
    eof: bool,
    /// ZCRC requests answered for this file.
    zcrc: u32,
    /// The ZFILE information subpacket as first sent: a repeat must be byte for byte the same
    /// (the receiver tells a repeat from a new file by it).
    info: Vec<u8>,
}

/// A repeated ZRPOS for the position we restarted from within this long is ignored.
const RESTART_GRACE: Duration = Duration::from_millis(400);

/// Most ZCRC requests answered per file, and the most bytes one answer may read.
const ZCRC_MAX_REQUESTS: u32 = 4;
const ZCRC_MAX_BYTES: u64 = 16 << 20;

/// Sends files to a remote `rz` (or any ZMODEM receiver).
pub struct Sender {
    props: PipeProps,
    limits: Limits,
    files: std::collections::VecDeque<OutFile>,
    bytes_total: u64,
    parser: Parser,
    st: Tx,
    batch: Batch,
    dog: Watchdog,
    retry_at: Option<Instant>,
    retries: u32,
    /// Bad headers in a row (a good header ends the run).
    bad_run: u32,
    cur: Option<Out>,
    // negotiated
    got_rinit: bool,
    crc32: bool,
    streaming: bool,
    window: u64,
    tab: [u8; 256],
    // flow
    need_zdata: bool,
    acked: u64,
    wait_since: Option<Instant>,
    skip_cur: bool,
    zfile_sent_at: Option<Instant>,
    spoke: bool,
    phase: Phase,
    rest: Vec<u8>,
    last_rpos: Option<(u64, u32)>,
    /// The position of the last restart and when it was sent: a ZRPOS for the same position
    /// before the restart could have arrived is the receiver's reaction to the data that was in
    /// flight, not a new error.
    restart: Option<(u64, Instant)>,
    /// Set by a restart: the driver drops what it still has queued to write (stale data).
    purge: bool,
    /// Current subpacket size (smaller after errors) and the number of subpackets still to send stop-and-wait.
    sub: usize,
    careful: u32,
    remote_abort: bool,
    /// Bytes sent since the last ZCRCQ.
    since_q: u64,
    /// Current streaming window, its limit, and where the last doubling happened.
    flow_window: u64,
    flow_max: u64,
    grow_mark: u64,
    /// WaitAck after a ZCRCW (the ACK must name the position) rather than a full window.
    ack_exact: bool,
}

impl Sender {
    pub fn new(props: PipeProps, limits: Limits, files: Vec<OutFile>, start: Instant) -> Sender {
        let stall = limits.stall_timeout;
        let esc = Esc {
            ctl: props.escape_ctl,
            hi: !props.eight_bit,
        };
        let bytes_total = files.iter().map(|f| f.meta.size.unwrap_or(0)).sum();
        Sender {
            props,
            limits,
            files: files.into(),
            bytes_total,
            parser: Parser::new(false),
            st: Tx::Init,
            batch: Batch::new(),
            dog: Watchdog::new(start, stall),
            retry_at: None,
            retries: 0,
            bad_run: 0,
            cur: None,
            got_rinit: false,
            crc32: false,
            streaming: false,
            window: 0,
            tab: esc_table(esc),
            need_zdata: true,
            acked: 0,
            wait_since: None,
            skip_cur: false,
            zfile_sent_at: None,
            spoke: false,
            phase: Phase::Running,
            rest: Vec::new(),
            last_rpos: None,
            restart: None,
            purge: false,
            sub: SUBPACKET,
            careful: 0,
            remote_abort: false,
            since_q: 0,
            flow_window: FLOW_START,
            flow_max: if props.eight_bit && !props.escape_ctl {
                FLOW_MAX_CLEAN
            } else {
                FLOW_MAX_CAUTIOUS
            },
            grow_mark: 0,
            ack_exact: true,
        }
    }

    fn arm(&mut self, io: &Io) {
        self.retry_at = Some(io.now + self.limits.retry_timeout);
    }

    fn hex(&mut self, io: &mut Io, typ: u8, pos: u64) {
        write_hex_header(io.out, typ, put_pos(pos));
        self.spoke = true;
        self.arm(io);
    }

    fn end_cur(&mut self, io: &mut Io, result: FileResult) {
        if self.cur.take().is_some() {
            self.batch.end_file(io, result);
        }
    }

    fn finish(&mut self, io: &mut Io, ev: TransferEvent, abort: bool, phase: Phase) {
        if self.cur.is_some() {
            let r = match &ev {
                TransferEvent::Failed(f) => FileResult::Failed(f.clone()),
                _ => FileResult::Failed(FailReason::Cancelled),
            };
            self.end_cur(io, r);
        }
        if abort {
            io.out.extend_from_slice(&ABORT);
        }
        io.events.push(ev);
        self.phase = phase;
        self.retry_at = None;
    }

    fn fail(&mut self, io: &mut Io, reason: FailReason, abort: bool) {
        self.remote_abort = matches!(reason, FailReason::RemoteCancelled(_));
        self.finish(io, TransferEvent::Failed(reason), abort, Phase::Aborted);
    }

    /// Open the next file and send its ZFILE; or, with none left, ZFIN.
    fn next_file(&mut self, io: &mut Io) {
        self.cur = None;
        self.skip_cur = false;
        self.last_rpos = None;
        // The grace period for a repeated ZRPOS belongs to one file: the next file's first ZRPOS(0)
        // is a new request, not an echo of the last file's, however soon it comes.
        self.restart = None;
        let Some(mut f) = self.files.pop_front() else {
            self.hex(io, ZFIN, 0);
            self.st = Tx::FinSent;
            self.retries = 0;
            return;
        };
        if self.batch.index >= self.limits.max_files {
            self.fail(io, FailReason::LimitExceeded("too many files".into()), true);
            return;
        }
        if let Some(sz) = f.meta.size
            && (sz > self.limits.max_file_bytes || sz > u64::from(u32::MAX))
        {
            self.batch.start_file(io, &f.meta.name, f.meta.size, 0);
            self.batch.end_file(
                io,
                FileResult::Failed(FailReason::LimitExceeded(
                    "file larger than the limit (ZMODEM positions are 32 bits)".into(),
                )),
            );
            return self.next_file(io);
        }
        let _ = f.source.seek(0);
        let left = self.files.len() + 1;
        let bytes_left = self.bytes_total;
        self.bytes_total = self.bytes_total.saturating_sub(f.meta.size.unwrap_or(0));
        let info = file_info(&f.meta, left, bytes_left);
        let zf0 = if f.meta.resume { ZCRECOV } else { ZCBIN };
        write_bin_header(io.out, ZFILE, [0, 0, 0, zf0], self.crc32, &self.tab);
        write_subpacket(io.out, &info, ZCRCW, self.crc32, &self.tab);
        self.batch.start_file(io, &f.meta.name, f.meta.size, 0);
        self.cur = Some(Out {
            file: f,
            pos: 0,
            ahead: Vec::new(),
            spare: Vec::new(),
            ahead_valid: false,
            eof: false,
            zcrc: 0,
            info,
        });
        self.st = Tx::FileSent;
        self.need_zdata = true;
        self.acked = 0;
        self.zfile_sent_at = Some(io.now);
        self.spoke = true;
        self.arm(io);
    }

    fn resend_zfile(&mut self, io: &mut Io) {
        if let Some(c) = &self.cur {
            let zf0 = if c.file.meta.resume { ZCRECOV } else { ZCBIN };
            write_bin_header(io.out, ZFILE, [0, 0, 0, zf0], self.crc32, &self.tab);
            write_subpacket(io.out, &c.info, ZCRCW, self.crc32, &self.tab);
            self.zfile_sent_at = Some(io.now);
            self.arm(io);
        }
    }

    fn on_rinit(&mut self, io: &mut Io, h: Hdr) {
        let zf0 = h.zf0();
        if !self.got_rinit {
            self.got_rinit = true;
            self.crc32 = zf0 & CANFC32 != 0;
            let mut esc = Esc {
                ctl: self.props.escape_ctl || zf0 & ESCCTL != 0,
                hi: !self.props.eight_bit || zf0 & ESC8 != 0,
            };
            if !self.props.escape_ctl && zf0 & ESCCTL == 0 {
                esc.ctl = false;
            }
            self.tab = esc_table(esc);
            self.streaming = zf0 & CANFDX != 0 && zf0 & CANOVIO != 0;
            let buf = u64::from(u16::from_le_bytes([h.p[0], h.p[1]]));
            self.window = if buf > 0 {
                buf.max(SUBPACKET as u64)
            } else if self.streaming {
                0
            } else {
                SUBPACKET as u64
            };
        }
        match self.st {
            Tx::Init | Tx::EofSent => {
                if self.st == Tx::EofSent {
                    let r = if self.skip_cur {
                        FileResult::Skipped
                    } else {
                        let b = self.cur.as_ref().map_or(0, |c| c.pos);
                        FileResult::Done {
                            bytes: b,
                            stored_as: None,
                        }
                    };
                    self.end_cur(io, r);
                }
                self.retries = 0;
                self.next_file(io);
            }
            // A repeated ZRINIT (the receiver's timer): resend ZFILE only after a pause.
            Tx::FileSent
                if self.zfile_sent_at.is_some_and(|t| {
                    io.now.saturating_duration_since(t) >= self.limits.retry_timeout
                }) =>
            {
                self.resend_zfile(io);
            }
            _ => {}
        }
    }

    fn on_frame(&mut self, io: &mut Io, f: Frame) {
        match f {
            Frame::Abort => self.fail(io, FailReason::RemoteCancelled(String::new()), false),
            Frame::BadHdr => {
                // Not progress: no stall refresh, and a run of them spends a budget.
                self.bad_run += 1;
                if self.bad_run > self.limits.max_retries {
                    self.fail(io, FailReason::TooManyErrors, true);
                }
            }
            Frame::Sub { .. } => {}
            Frame::Hdr(h) => {
                self.dog.touch(io.now);
                self.bad_run = 0;
                self.on_header(io, h);
            }
        }
    }

    fn on_header(&mut self, io: &mut Io, h: Hdr) {
        match h.typ {
            ZRINIT => self.on_rinit(io, h),
            ZRQINIT | ZNAK if self.st == Tx::FileSent => {
                self.retries += 1;
                if self.retries > self.limits.max_retries {
                    self.fail(io, FailReason::TooManyErrors, true);
                } else {
                    self.resend_zfile(io);
                }
            }
            ZSKIP => {
                if self.cur.is_some()
                    && matches!(self.st, Tx::FileSent | Tx::Data | Tx::WaitAck | Tx::EofSent)
                {
                    self.end_cur(io, FileResult::Skipped);
                    self.retries = 0;
                    self.next_file(io);
                }
            }
            ZRPOS => {
                let Some(c) = self.cur.as_mut() else { return };
                if !matches!(self.st, Tx::FileSent | Tx::Data | Tx::WaitAck | Tx::EofSent) {
                    return;
                }
                let want = u64::from(h.pos());
                if let Some((p, t)) = self.restart
                    && p == want
                    && io.now.saturating_duration_since(t) < RESTART_GRACE
                {
                    // We already restarted from here and the data may still be on its way.
                    return;
                }
                let size_known = c.file.meta.size;
                // A position beyond the file (as far as it is known) is a protocol error.
                if size_known.is_some_and(|s| want > s) {
                    self.fail(
                        io,
                        FailReason::Protocol(
                            "the receiver asked for a position beyond the end".into(),
                        ),
                        true,
                    );
                    return;
                }
                let repeat = match self.last_rpos {
                    Some((p, n)) if p == want => n + 1,
                    _ => 1,
                };
                self.last_rpos = Some((want, repeat));
                if repeat > self.limits.max_retries {
                    self.fail(io, FailReason::TooManyErrors, true);
                    return;
                }
                if c.file.source.seek(want).is_err() {
                    self.fail(
                        io,
                        FailReason::Io("cannot seek in the source file".into()),
                        true,
                    );
                    return;
                }
                c.pos = want;
                c.ahead_valid = false;
                c.ahead.clear();
                c.eof = false;
                // An error: smaller subpackets, stop-and-wait for a few of them, then grow back.
                // (A duplicate that was in flight when we restarted was ignored above and did not
                // get here; one that comes after the restart had time to arrive is a new error.)
                if self.st != Tx::FileSent {
                    self.sub = (self.sub / 2).max(128);
                    self.careful = 4;
                }
                self.restart = Some((want, io.now));
                self.purge = true;
                if self.st == Tx::FileSent && want > 0 {
                    // Resume: the receiver already has `want` bytes.
                    let name = c.file.meta.name.clone();
                    let size = c.file.meta.size;
                    let _ = (name, size);
                }
                self.acked = want;
                self.since_q = 0;
                if self.st != Tx::FileSent {
                    self.flow_window = FLOW_AFTER_ERROR;
                }
                self.grow_mark = want;
                self.need_zdata = true;
                self.st = Tx::Data;
                self.wait_since = None;
                self.retry_at = None;
            }
            ZACK => {
                if self.st == Tx::WaitAck && !self.ack_exact {
                    // A full streaming window: any acknowledgement that frees room goes on.
                    let cur_pos = self.cur.as_ref().map_or(0, |c| c.pos);
                    let pos = u64::from(h.pos());
                    if pos <= cur_pos & 0xFFFF_FFFF {
                        self.acked = self.acked.max(pos | (cur_pos & !0xFFFF_FFFF));
                    }
                    self.grow_flow();
                    if cur_pos.saturating_sub(self.acked) < self.flow_window {
                        self.st = Tx::Data;
                        self.retries = 0;
                        self.retry_at = None;
                    }
                } else if self.st == Tx::WaitAck {
                    let pos = u64::from(h.pos());
                    let cur_pos = self.cur.as_ref().map_or(0, |c| c.pos);
                    if pos == cur_pos & 0xFFFF_FFFF {
                        self.acked = cur_pos;
                        self.st = Tx::Data;
                        self.retries = 0;
                        self.retry_at = None;
                    }
                } else if self.st == Tx::Data {
                    self.acked = self.acked.max(u64::from(h.pos()));
                    self.grow_flow();
                }
            }
            ZCRC => {
                // The receiver wants the CRC of the first n bytes (0 = whole file).
                let n = u64::from(h.pos());
                let Some(c) = self.cur.as_mut() else { return };
                // Bounded: the read below runs on the caller's task, so a receiver cannot make us
                // read a file over and over, or a huge one at all.
                c.zcrc += 1;
                let span = if n == 0 {
                    c.file.meta.size.unwrap_or(u64::MAX)
                } else {
                    n
                };
                if c.zcrc > ZCRC_MAX_REQUESTS || span > ZCRC_MAX_BYTES {
                    self.fail(
                        io,
                        FailReason::Protocol(
                            "the receiver asked for too many or too large checksums".into(),
                        ),
                        true,
                    );
                    return;
                }
                let mut crc = 0xFFFF_FFFFu32;
                let mut left = if n == 0 { ZCRC_MAX_BYTES } else { n };
                let mut buf = [0u8; 8192];
                if c.file.source.seek(0).is_err() {
                    self.fail(
                        io,
                        FailReason::Io("failed to seek file for checksum".into()),
                        true,
                    );
                    return;
                }
                while left > 0 {
                    let want = (left.min(buf.len() as u64)) as usize;
                    match c.file.source.read(&mut buf[..want]) {
                        Ok(0) | Err(_) => break,
                        Ok(k) => {
                            crc = crc32_update(crc, &buf[..k]);
                            left -= k as u64;
                        }
                    }
                }
                if c.file.source.seek(c.pos).is_err() {
                    self.fail(
                        io,
                        FailReason::Io("failed to restore file position after checksum".into()),
                        true,
                    );
                    return;
                }
                let crc = !crc;
                write_hex_header(io.out, ZCRC, crc.to_le_bytes());
                self.spoke = true;
            }
            ZFIN => {
                if self.st == Tx::FinSent {
                    io.out.extend_from_slice(b"OO");
                    let ev = self.batch.finished();
                    io.events.push(ev);
                    self.phase = Phase::Done;
                    self.st = Tx::Over;
                    self.retry_at = None;
                }
            }
            ZABORT | ZCAN | ZFERR => {
                self.fail(io, FailReason::RemoteCancelled(String::new()), false)
            }
            ZCHALLENGE => {
                write_hex_header(io.out, ZACK, h.p);
                self.spoke = true;
            }
            _ => {}
        }
    }

    /// Fill `buf` with up to `sub` bytes from the source (short only at the end of the file).
    fn fill(src: &mut dyn FileSource, buf: &mut Vec<u8>, sub: usize) -> std::io::Result<()> {
        buf.clear();
        buf.resize(sub, 0);
        let mut n = 0;
        while n < sub {
            let k = src.read(&mut buf[n..])?;
            if k == 0 {
                break;
            }
            n += k;
        }
        buf.truncate(n);
        Ok(())
    }

    /// A full window was acknowledged without an error: allow twice as much in flight.
    fn grow_flow(&mut self) {
        if self.acked.saturating_sub(self.grow_mark) >= self.flow_window {
            self.grow_mark = self.acked;
            self.flow_window = (self.flow_window * 2).min(self.flow_max);
        }
    }

    fn send_burst(&mut self, io: &mut Io) {
        let start_len = io.out.len();
        loop {
            if self.st != Tx::Data {
                break;
            }
            let sub = self.sub;
            let Some(c) = self.cur.as_mut() else { break };
            if self.window == 0 && c.pos.saturating_sub(self.acked) >= self.flow_window {
                self.st = Tx::WaitAck;
                self.ack_exact = false;
                self.arm(io);
                break;
            }
            if self.need_zdata {
                write_bin_header(io.out, ZDATA, put_pos(c.pos), self.crc32, &self.tab);
                self.need_zdata = false;
                self.spoke = true;
            }
            if !c.ahead_valid {
                if let Err(e) = Sender::fill(c.file.source.as_mut(), &mut c.ahead, sub) {
                    let msg = e.to_string();
                    self.fail(io, FailReason::Io(msg), true);
                    return;
                }
                c.ahead_valid = true;
                c.eof = c.ahead.len() < sub;
            }
            let chunk_len = c.ahead.len();
            // Read the following chunk to learn whether this one is the last (a short read is the end).
            let mut last = c.eof;
            if !last {
                if let Err(e) = Sender::fill(c.file.source.as_mut(), &mut c.spare, sub) {
                    let msg = e.to_string();
                    self.fail(io, FailReason::Io(msg), true);
                    return;
                }
                last = c.spare.is_empty();
            }
            let window_end = self.window > 0
                && (c.pos + chunk_len as u64).saturating_sub(self.acked) >= self.window;
            let careful = self.careful > 0;
            let term = if last {
                ZCRCE
            } else if window_end || careful {
                ZCRCW
            } else if self.window == 0 && self.since_q >= (self.flow_window / 4).max(8192) {
                ZCRCQ
            } else {
                ZCRCG
            };
            self.since_q = if term == ZCRCQ {
                0
            } else {
                self.since_q + chunk_len as u64
            };
            write_subpacket(io.out, &c.ahead, term, self.crc32, &self.tab);
            c.pos += chunk_len as u64;
            let pos = c.pos;
            self.dog.touch(io.now);
            self.batch.progress(io, pos);
            if last {
                write_hex_header(io.out, ZEOF, put_pos(pos));
                self.st = Tx::EofSent;
                self.arm(io);
                self.retries = 0;
                break;
            }
            // The chunk read ahead becomes the current one.
            std::mem::swap(&mut c.ahead, &mut c.spare);
            c.eof = c.ahead.len() < sub;
            if careful {
                self.careful -= 1;
                if self.careful == 0 {
                    // The rough patch is over: grow the subpackets again, to the next read.
                    self.sub = (self.sub * 2).min(SUBPACKET);
                    c.ahead_valid = false;
                    if c.file.source.seek(c.pos).is_err() {
                        self.fail(
                            io,
                            FailReason::Io("cannot seek in the source file".into()),
                            true,
                        );
                        return;
                    }
                }
            }
            if term == ZCRCW {
                // ZCRCW ends the data frame: the data after the acknowledgement needs a new ZDATA header.
                self.need_zdata = true;
                self.st = Tx::WaitAck;
                self.ack_exact = true;
                self.wait_since = Some(io.now);
                self.arm(io);
                break;
            }
            if io.out.len() - start_len >= BURST {
                break;
            }
        }
    }
}

impl Machine for Sender {
    fn protocol(&self) -> Protocol {
        Protocol::Zmodem
    }

    fn input(&mut self, io: &mut Io, data: &[u8]) {
        let mut i = 0;
        let out_start = io.out.len();
        while i < data.len() && self.phase == Phase::Running {
            match self.parser.step(data, &mut i) {
                Some(f) => self.on_frame(io, f),
                None => break,
            }
        }
        if self.remote_abort {
            // The remote tool is gone (a CAN run ended the data): answers to the damaged data that
            // came just before it would only reach whatever is at its prompt now.
            io.out.truncate(out_start);
        }
        if self.phase != Phase::Running && i < data.len() {
            self.rest.extend_from_slice(&data[i..]);
        }
    }

    fn tick(&mut self, io: &mut Io) {
        if self.phase != Phase::Running {
            return;
        }
        if self.st == Tx::FinSent {
            // Every file is acknowledged; the goodbye may be lost (the receiver has gone). A few
            // tries, then the transfer counts as complete.
            if self.retry_at.is_some_and(|t| io.now >= t) {
                self.retries += 1;
                if self.retries > 3 {
                    let ev = self.batch.finished();
                    io.events.push(ev);
                    self.phase = Phase::Done;
                    self.st = Tx::Over;
                    self.retry_at = None;
                } else {
                    self.hex(io, ZFIN, 0);
                }
            }
            return;
        }
        if self.dog.expired(io.now) {
            self.fail(io, FailReason::Stalled, true);
            return;
        }
        let Some(t) = self.retry_at else { return };
        if io.now < t {
            return;
        }
        self.retries += 1;
        if self.retries > self.limits.max_retries {
            self.fail(io, FailReason::TooManyErrors, true);
            return;
        }
        match self.st {
            Tx::Init => {
                self.hex(io, ZRQINIT, 0);
            }
            Tx::FileSent => self.resend_zfile(io),
            Tx::WaitAck if !self.ack_exact => {
                // A full window and no acknowledgement: an empty ZCRCQ asks for one again.
                write_subpacket(io.out, &[], ZCRCQ, self.crc32, &self.tab);
                self.spoke = true;
                self.arm(io);
            }
            Tx::WaitAck => {
                // The ACK was lost: ask the receiver where it is by repeating the window end.
                self.hex(io, ZRQINIT, 0);
            }
            Tx::EofSent => {
                let pos = self.cur.as_ref().map_or(0, |c| c.pos);
                self.hex(io, ZEOF, pos);
            }
            Tx::FinSent => self.hex(io, ZFIN, 0),
            Tx::Data | Tx::Over => {}
        }
    }

    fn pump(&mut self, io: &mut Io) {
        if self.phase != Phase::Running {
            return;
        }
        match self.st {
            Tx::Init if !self.spoke => {
                // We speak first (no ZRINIT was seen): announce ourselves.
                self.hex(io, ZRQINIT, 0);
            }
            Tx::Data => self.send_burst(io),
            _ => {}
        }
    }

    fn control(&mut self, io: &mut Io, c: Control) {
        if self.phase != Phase::Running {
            return;
        }
        match c {
            Control::Cancel => self.finish(
                io,
                TransferEvent::Cancelled { by_user: true },
                true,
                Phase::Aborted,
            ),
            Control::Skip if self.cur.is_some() && self.st == Tx::Data => {
                // Stop here: end the file at the current position. The receiver keeps what it got.
                self.skip_cur = true;
                let pos = self.cur.as_ref().map_or(0, |c| c.pos);
                if !self.need_zdata {
                    write_subpacket(io.out, &[], ZCRCE, self.crc32, &self.tab);
                }
                write_hex_header(io.out, ZEOF, put_pos(pos));
                self.st = Tx::EofSent;
                self.arm(io);
            }
            _ => {}
        }
    }

    fn deadline(&self) -> Option<Instant> {
        if self.phase != Phase::Running {
            return None;
        }
        earliest(self.retry_at, Some(self.dog.deadline()))
    }

    fn phase(&self) -> Phase {
        self.phase
    }

    fn take_rest(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.rest)
    }

    fn wants_pump(&self) -> bool {
        self.phase == Phase::Running
            && (self.st == Tx::Data || (self.st == Tx::Init && !self.spoke))
    }

    fn take_purge(&mut self) -> bool {
        std::mem::take(&mut self.purge)
    }
}

#[cfg(test)]
#[path = "zmodem_tests.rs"]
mod tests;
