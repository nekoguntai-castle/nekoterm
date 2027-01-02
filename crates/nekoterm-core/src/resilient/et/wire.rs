//! The bytes of the protocol (version 6): handshake messages, packets and the catch-up after a reconnect.
//!
//! Handshake messages are `length: i64 little-endian ‖ protobuf`; packets are `length: u32 big-endian ‖
//! encrypted = 1 ‖ type ‖ tag ‖ ciphertext`. Nothing is allocated before a length was checked, and a buffer grows only
//! as bytes arrive.

use crate::resilient::pb::{Malformed, Reader, Writer};
use bytes::{Buf, BytesMut};

pub(super) const VERSION: u64 = 6;
/// Largest handshake message.
const MAX_HANDSHAKE: u64 = 4096;
/// Largest packet.
const MAX_PACKET: u64 = 16 * 1024 * 1024;
/// Largest catch-up. A server keeps 64 MiB of what it sent and holds 64 MiB of what its programs wrote while we were
/// away; the packets are read one at a time, so the limit is on work, not on memory.
const MAX_CATCHUP: u64 = 160 * 1024 * 1024;

pub(super) mod status {
    pub const NEW_CLIENT: u64 = 1;
    pub const RETURNING_CLIENT: u64 = 2;
    pub const INVALID_KEY: u64 = 3;
    pub const MISMATCHED_PROTOCOL: u64 = 4;
    pub const RETRY_LATER: u64 = 5;
}

pub(super) mod kind {
    pub const KEEP_ALIVE: u8 = 0;
    pub const TERMINAL_BUFFER: u8 = 1;
    pub const TERMINAL_INFO: u8 = 2;
    pub const EXIT_STATUS: u8 = 12;
    pub const INITIAL_RESPONSE: u8 = 252;
    pub const INITIAL_PAYLOAD: u8 = 253;
}

/// What the server answers a kill with, in a keep-alive.
pub(super) const KILLED: &[u8] = b"ET_SESSION_KILLED_V1";

/// The server's answer to a connect request, or to our proof.
#[derive(Default, Clone)]
pub(super) struct ConnectResponse {
    pub status: Option<u64>,
    /// Server text: untrusted.
    pub error: String,
    pub challenge: Option<Vec<u8>>,
    pub reset: bool,
    pub proof: Vec<u8>,
    pub salt: Vec<u8>,
}

impl ConnectResponse {
    pub fn parse(message: &[u8]) -> Result<ConnectResponse, Malformed> {
        let mut r = ConnectResponse::default();
        for field in Reader::new(message) {
            match field? {
                (1, v) => r.status = Some(v.uint()?),
                (2, v) => r.error = String::from_utf8_lossy(v.bytes()?).into_owned(),
                (3, v) => r.challenge = Some(v.bytes()?.to_vec()),
                (4, v) => r.reset = v.uint()? != 0,
                (5, v) => r.proof = v.bytes()?.to_vec(),
                (6, v) => r.salt = v.bytes()?.to_vec(),
                _ => {}
            }
        }
        Ok(r)
    }
}

pub(super) struct SequenceHeader {
    pub sequence: u64,
    pub reset: bool,
    pub salt: Vec<u8>,
}

impl SequenceHeader {
    pub fn parse(message: &[u8]) -> Result<SequenceHeader, Malformed> {
        let mut h = SequenceHeader {
            sequence: 0,
            reset: false,
            salt: Vec::new(),
        };
        for field in Reader::new(message) {
            match field? {
                // An int32: a negative one comes out huge and is refused by whoever checks the range.
                (1, v) => h.sequence = v.uint()?,
                (2, v) => h.reset = v.uint()? != 0,
                (3, v) => h.salt = v.bytes()?.to_vec(),
                _ => {}
            }
        }
        Ok(h)
    }
}

/// A handshake message with its length.
pub(super) fn framed(message: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + message.len());
    out.extend_from_slice(&(message.len() as i64).to_le_bytes());
    out.extend_from_slice(message);
    out
}

pub(super) fn connect_request(id: &str) -> Vec<u8> {
    framed(
        &Writer::new()
            .bytes(1, id.as_bytes())
            .uint(2, VERSION)
            .uint(3, 0)
            .uint(4, 1)
            .finish(),
    )
}

pub(super) fn connect_auth(proof: &[u8]) -> Vec<u8> {
    framed(&Writer::new().bytes(1, proof).finish())
}

pub(super) fn sequence_header(sequence: u64, reset_salt: Option<&[u8]>) -> Vec<u8> {
    let mut w = Writer::new();
    w.uint(1, sequence);
    if let Some(salt) = reset_salt {
        w.uint(2, 1).bytes(3, salt);
    }
    framed(&w.finish())
}

/// A whole catch-up message from packets as they were first sent (without their lengths).
pub(super) fn catchup<'a>(packets: impl Iterator<Item = &'a [u8]>) -> Vec<u8> {
    let mut w = Writer::new();
    for p in packets {
        w.bytes(1, p);
    }
    framed(&w.finish())
}

/// `encrypted ‖ type ‖ box`.
pub(super) fn packet(kind: u8, boxed: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + boxed.len());
    out.extend_from_slice(&[1, kind]);
    out.extend_from_slice(boxed);
    out
}

/// A packet with its length.
pub(super) fn packet_frame(packet: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + packet.len());
    out.extend_from_slice(&(packet.len() as u32).to_be_bytes());
    out.extend_from_slice(packet);
    out
}

/// The type and box of a packet. Every packet of a session is encrypted.
pub(super) fn open_packet(packet: &[u8]) -> Result<(u8, &[u8]), Malformed> {
    match packet {
        [1, kind, boxed @ ..] => Ok((*kind, boxed)),
        _ => Err(Malformed),
    }
}

/// The bytes of a connection, taken apart as they arrive.
#[derive(Default)]
pub(super) struct Incoming {
    buf: BytesMut,
    /// Bytes of the catch-up being read that are still to come, and of all of it.
    catchup: Option<u64>,
}

impl Incoming {
    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// What has arrived and not been taken.
    #[cfg(test)]
    pub fn buffered(&self) -> &[u8] {
        &self.buf
    }

    /// The next `n`-byte length at the front.
    fn length<const N: usize>(&self) -> Option<[u8; N]> {
        self.buf.get(..N)?.try_into().ok()
    }

    fn body(&mut self, header: usize, len: u64) -> Option<BytesMut> {
        let len = usize::try_from(len).ok()?;
        if self.buf.len() - header < len {
            return None;
        }
        self.buf.advance(header);
        Some(self.buf.split_to(len))
    }

    /// `Ok(None)`: not all of it is here yet.
    pub fn handshake(&mut self) -> Result<Option<BytesMut>, Malformed> {
        let Some(len) = self.length::<8>() else {
            return Ok(None);
        };
        let len = u64::from_le_bytes(len);
        if len > MAX_HANDSHAKE {
            return Err(Malformed);
        }
        Ok(self.body(8, len))
    }

    pub fn packet(&mut self) -> Result<Option<BytesMut>, Malformed> {
        let Some(len) = self.length::<4>() else {
            return Ok(None);
        };
        let len = u64::from(u32::from_be_bytes(len));
        if !(2..=MAX_PACKET).contains(&len) {
            return Err(Malformed);
        }
        Ok(self.body(4, len))
    }

    /// The length of a catch-up. `false`: not here yet.
    pub fn catchup_start(&mut self) -> Result<bool, Malformed> {
        let Some(len) = self.length::<8>() else {
            return Ok(false);
        };
        let len = u64::from_le_bytes(len);
        if len > MAX_CATCHUP {
            return Err(Malformed);
        }
        self.buf.advance(8);
        self.catchup = Some(len);
        Ok(true)
    }

    /// The next packet of the catch-up that [`Incoming::catchup_start`] began.
    pub fn catchup_next(&mut self) -> Result<CatchupStep, Malformed> {
        let Some(left) = self.catchup else {
            return Err(Malformed);
        };
        if left == 0 {
            self.catchup = None;
            return Ok(CatchupStep::Done);
        }
        // Field 1, length-delimited, then a varint length.
        let head: &[u8] = &self.buf[..self.buf.len().min(11)];
        let Some((&tag, rest)) = head.split_first() else {
            return Ok(CatchupStep::More);
        };
        if tag != 0x0a {
            return Err(Malformed);
        }
        let mut len = 0u64;
        let mut used = None;
        for (i, &b) in rest.iter().enumerate().take(5) {
            len |= u64::from(b & 0x7f) << (7 * i);
            if b & 0x80 == 0 {
                used = Some(i + 2);
                break;
            }
        }
        let Some(header) = used else {
            return if rest.len() >= 5 {
                Err(Malformed)
            } else {
                Ok(CatchupStep::More)
            };
        };
        let whole = header as u64 + len;
        if len > MAX_PACKET || whole > left {
            return Err(Malformed);
        }
        match self.body(header, len) {
            Some(packet) => {
                self.catchup = Some(left - whole);
                Ok(CatchupStep::Packet(packet))
            }
            None => Ok(CatchupStep::More),
        }
    }
}

pub(super) enum CatchupStep {
    Packet(BytesMut),
    More,
    Done,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catchup_of(bytes: &[u8], piece: usize) -> Result<Vec<Vec<u8>>, Malformed> {
        let mut inc = Incoming::default();
        let mut started = false;
        let mut got = Vec::new();
        for chunk in bytes.chunks(piece) {
            inc.push(chunk);
            if !started {
                started = inc.catchup_start()?;
            }
            if started {
                loop {
                    match inc.catchup_next()? {
                        CatchupStep::Packet(p) => got.push(p.to_vec()),
                        CatchupStep::More => break,
                        CatchupStep::Done => return Ok(got),
                    }
                }
            }
        }
        Err(Malformed)
    }

    #[test]
    fn a_catchup_is_read_as_a_stream() {
        let packets: Vec<Vec<u8>> = [2usize, 127, 128, 70_000]
            .iter()
            .map(|n| vec![*n as u8; *n])
            .collect();
        let bytes = catchup(packets.iter().map(Vec::as_slice));
        for piece in [1, 7, 4096, bytes.len()] {
            assert_eq!(catchup_of(&bytes, piece).unwrap(), packets, "{piece}");
        }
        assert_eq!(
            catchup_of(&catchup(std::iter::empty()), 3).unwrap(),
            Vec::<Vec<u8>>::new()
        );
    }

    #[test]
    fn lengths_are_checked_before_anything_is_held() {
        let mut inc = Incoming::default();
        inc.push(&u32::MAX.to_be_bytes());
        assert!(inc.packet().is_err());
        let mut inc = Incoming::default();
        inc.push(&1u32.to_be_bytes());
        assert!(inc.packet().is_err());
        for bad in [u64::MAX, MAX_HANDSHAKE + 1] {
            let mut inc = Incoming::default();
            inc.push(&bad.to_le_bytes());
            assert!(inc.handshake().is_err());
        }
        let mut inc = Incoming::default();
        inc.push(&(MAX_CATCHUP + 1).to_le_bytes());
        assert!(inc.catchup_start().is_err());
        // An entry that says it is longer than what is left of the catch-up.
        for entry in [
            &[0x0a, 9, 0][..],
            &[0x12, 0, 0],
            &[0x0a, 0xff, 0xff, 0xff, 0xff, 0xff, 1],
        ] {
            let mut bytes = (entry.len() as u64).to_le_bytes().to_vec();
            bytes.extend_from_slice(entry);
            assert!(catchup_of(&bytes, bytes.len()).is_err(), "{entry:?}");
        }
    }
}
