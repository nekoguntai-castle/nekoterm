//! What is inside a datagram: the two timestamps, one fragment, and, once the fragments of an instruction are joined and
//! inflated, the instruction itself. Also the client's half of the `diff` field. The server's half is read by the screen.

use super::crypto::OVERHEAD;
use crate::resilient::pb::{Malformed, Reader, Writer};
use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use std::collections::BTreeMap;
use std::io::{Read, Write};

/// The largest datagram we send. It also fits IPv6.
pub(super) const MAX_DATAGRAM: usize = 1200;
const TIMESTAMPS: usize = 4;
const FRAGMENT_HEADER: usize = 10;
/// The most bytes of the zlib stream one of our datagrams carries.
pub(super) const FRAGMENT_PAYLOAD: usize = MAX_DATAGRAM - OVERHEAD - TIMESTAMPS - FRAGMENT_HEADER;
const FINAL: u16 = 0x8000;
/// Limits on what the server may make us hold.
pub(super) const MAX_FRAGMENTS: u16 = 4096;
pub(super) const MAX_ASSEMBLY: usize = 4 * 1024 * 1024;
pub(super) const MAX_INFLATED: usize = 8 * 1024 * 1024;
/// `timestamp_reply` when there is nothing to answer.
pub(super) const NO_TIMESTAMP: u16 = 0xffff;
/// The state number that means "closing".
pub(super) const SHUTDOWN: u64 = u64::MAX;
const PROTOCOL_VERSION: u64 = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Fragment {
    pub id: u64,
    pub index: u16,
    pub last: bool,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Packet {
    pub timestamp: u16,
    pub reply: u16,
    pub fragment: Fragment,
}

impl Packet {
    pub fn encode(&self) -> Vec<u8> {
        let f = &self.fragment;
        let mut out = Vec::with_capacity(TIMESTAMPS + FRAGMENT_HEADER + f.bytes.len());
        out.extend_from_slice(&self.timestamp.to_be_bytes());
        out.extend_from_slice(&self.reply.to_be_bytes());
        out.extend_from_slice(&f.id.to_be_bytes());
        let last = if f.last { FINAL } else { 0 };
        out.extend_from_slice(&(f.index & !FINAL | last).to_be_bytes());
        out.extend_from_slice(&f.bytes);
        out
    }

    pub fn decode(plaintext: &[u8]) -> Option<Packet> {
        let (timestamp, rest) = plaintext.split_first_chunk::<2>()?;
        let (reply, rest) = rest.split_first_chunk::<2>()?;
        let (id, rest) = rest.split_first_chunk::<8>()?;
        let (index, rest) = rest.split_first_chunk::<2>()?;
        let index = u16::from_be_bytes(*index);
        Some(Packet {
            timestamp: u16::from_be_bytes(*timestamp),
            reply: u16::from_be_bytes(*reply),
            fragment: Fragment {
                id: u64::from_be_bytes(*id),
                index: index & !FINAL,
                last: index & FINAL != 0,
                bytes: rest.to_vec(),
            },
        })
    }
}

/// A zlib stream cut into fragments that each fit one datagram.
pub(super) fn fragments(id: u64, stream: &[u8]) -> Vec<Fragment> {
    let pieces: Vec<&[u8]> = stream.chunks(FRAGMENT_PAYLOAD).collect();
    let n = pieces.len();
    pieces
        .into_iter()
        .enumerate()
        .map(|(i, bytes)| Fragment {
            id,
            index: i as u16,
            last: i + 1 == n,
            bytes: bytes.to_vec(),
        })
        .collect()
}

/// The fragments of one instruction, the newest that has more than one.
#[derive(Default)]
pub(super) struct Assembly {
    id: u64,
    pieces: BTreeMap<u16, Vec<u8>>,
    last: Option<u16>,
    size: usize,
}

impl Assembly {
    fn clear(&mut self) {
        self.pieces.clear();
        self.last = None;
        self.size = 0;
    }

    /// The zlib stream, once every fragment of it is here. A fragment that is a whole instruction passes straight
    /// through and does not disturb one that is being assembled.
    pub fn add(&mut self, f: Fragment) -> Option<Vec<u8>> {
        if f.last && f.index == 0 {
            return Some(f.bytes);
        }
        if f.index >= MAX_FRAGMENTS || f.id < self.id {
            return None;
        }
        if f.id > self.id {
            self.clear();
            self.id = f.id;
        }
        // Two different ends, or a piece beyond the end: drop what there is.
        let beyond = self
            .last
            .is_some_and(|l| f.index > l || (f.last && f.index != l));
        let end_too_early = f.last && self.pieces.keys().next_back().is_some_and(|&i| i > f.index);
        if beyond || end_too_early {
            self.clear();
            return None;
        }
        if f.last {
            self.last = Some(f.index);
        }
        let len = f.bytes.len();
        if let std::collections::btree_map::Entry::Vacant(slot) = self.pieces.entry(f.index) {
            slot.insert(f.bytes);
            self.size += len;
        }
        if self.size > MAX_ASSEMBLY {
            self.clear();
            return None;
        }
        if self.pieces.len() != usize::from(self.last?) + 1 {
            return None;
        }
        let mut stream = Vec::with_capacity(self.size);
        for piece in std::mem::take(&mut self.pieces).into_values() {
            stream.extend(piece);
        }
        self.clear();
        Some(stream)
    }

    #[cfg(test)]
    pub fn held(&self) -> usize {
        self.size
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Instruction {
    pub version: u64,
    pub old_num: u64,
    pub new_num: u64,
    pub ack_num: u64,
    pub throwaway_num: u64,
    pub diff: Vec<u8>,
}

impl Instruction {
    pub fn new(
        old_num: u64,
        new_num: u64,
        ack_num: u64,
        throwaway_num: u64,
        diff: Vec<u8>,
    ) -> Self {
        Instruction {
            version: PROTOCOL_VERSION,
            old_num,
            new_num,
            ack_num,
            throwaway_num,
            diff,
        }
    }

    /// The zlib stream that holds it.
    pub fn encode(&self) -> std::io::Result<Vec<u8>> {
        let message = Writer::new()
            .uint(1, self.version)
            .uint(2, self.old_num)
            .uint(3, self.new_num)
            .uint(4, self.ack_num)
            .uint(5, self.throwaway_num)
            .bytes(6, &self.diff)
            .finish();
        let mut z = ZlibEncoder::new(Vec::new(), Compression::default());
        z.write_all(&message)?;
        z.finish()
    }

    /// None for a stream that does not inflate, inflates to more than [`MAX_INFLATED`], or does not hold a message.
    pub fn decode(stream: &[u8]) -> Option<Instruction> {
        let mut message = Vec::new();
        ZlibDecoder::new(stream)
            .take(MAX_INFLATED as u64 + 1)
            .read_to_end(&mut message)
            .ok()?;
        if message.len() > MAX_INFLATED {
            return None;
        }
        Self::parse(&message).ok()
    }

    fn parse(message: &[u8]) -> Result<Instruction, Malformed> {
        let mut i = Instruction::default();
        for field in Reader::new(message) {
            let (number, value) = field?;
            match number {
                1 => i.version = value.uint()?,
                2 => i.old_num = value.uint()?,
                3 => i.new_num = value.uint()?,
                4 => i.ack_num = value.uint()?,
                5 => i.throwaway_num = value.uint()?,
                6 => i.diff = value.bytes()?.to_vec(),
                // 7 is chaff.
                _ => {}
            }
        }
        Ok(i)
    }
}

/// One thing the user did, as the client's `diff` lists them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum UserEvent<'a> {
    Keys(&'a [u8]),
    Resize(u16, u16),
}

pub(super) fn user_diff<'a>(events: impl IntoIterator<Item = UserEvent<'a>>) -> Vec<u8> {
    let mut out = Writer::new();
    for event in events {
        let inner = match event {
            UserEvent::Keys(keys) => {
                let keystroke = Writer::new().bytes(4, keys).finish();
                Writer::new().bytes(2, &keystroke).finish()
            }
            UserEvent::Resize(cols, rows) => {
                let size = Writer::new()
                    .uint(5, cols.into())
                    .uint(6, rows.into())
                    .finish();
                Writer::new().bytes(3, &size).finish()
            }
        };
        out.bytes(1, &inner);
    }
    out.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resilient::SessionKey;
    use crate::resilient::mosh::crypto::{Cipher, Side};

    const VECTORS: &str = include_str!("testdata/vectors.txt");

    fn vectors(word: &str) -> impl Iterator<Item = &'static str> {
        VECTORS
            .lines()
            .filter_map(move |l| l.strip_prefix(word)?.strip_prefix(' '))
    }

    fn vector_key() -> SessionKey {
        use base64::Engine;
        let text = vectors("key").next().unwrap();
        let bytes = base64::engine::general_purpose::STANDARD_NO_PAD
            .decode(text)
            .unwrap();
        SessionKey::new(bytes.try_into().unwrap())
    }

    #[test]
    fn what_a_real_server_sent_is_read() {
        let client = Cipher::new(&vector_key(), Side::Client);
        let mut seen = Vec::new();
        let mut assembly = Assembly::default();
        for (n, hex) in vectors("datagram").enumerate() {
            let datagram: Vec<u8> = (0..hex.len() / 2)
                .map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap())
                .collect();
            let (seq, plain) = client.open(&datagram).unwrap();
            assert_eq!(seq, n as u64);
            let packet = Packet::decode(&plain).unwrap();
            let stream = assembly.add(packet.fragment).unwrap();
            let i = Instruction::decode(&stream).unwrap();
            assert_eq!(i.version, PROTOCOL_VERSION);
            assert!(i.new_num > i.old_num);
            seen.extend(i.diff);
        }
        assert!(seen.windows(6).any(|w| w == b"VECTOR"));
    }

    #[test]
    fn a_packet_and_an_instruction_come_back_as_written() {
        let p = Packet {
            timestamp: 7,
            reply: NO_TIMESTAMP,
            fragment: Fragment {
                id: 3,
                index: 2,
                last: true,
                bytes: b"z".to_vec(),
            },
        };
        assert_eq!(
            p.encode(),
            [0, 7, 0xff, 0xff, 0, 0, 0, 0, 0, 0, 0, 3, 0x80, 2, b'z']
        );
        assert_eq!(Packet::decode(&p.encode()), Some(p));
        assert_eq!(Packet::decode(&[0; 13]), None);

        let i = Instruction::new(1, SHUTDOWN, 5, 1, b"diff".to_vec());
        assert_eq!(Instruction::decode(&i.encode().unwrap()), Some(i));
        assert_eq!(Instruction::decode(b"not zlib"), None);
    }

    #[test]
    fn the_client_diff_has_the_servers_field_numbers() {
        let got = user_diff([UserEvent::Keys(b"a"), UserEvent::Resize(100, 30)]);
        assert_eq!(
            got,
            [
                0x0a, 5, 0x12, 3, 0x22, 1, b'a', // keys
                0x0a, 6, 0x1a, 4, 0x28, 100, 0x30, 30 // resize
            ]
        );
    }

    fn deflate(data: &[u8]) -> Vec<u8> {
        let mut z = ZlibEncoder::new(Vec::new(), Compression::best());
        z.write_all(data).unwrap();
        z.finish().unwrap()
    }

    #[test]
    fn an_instruction_that_inflates_too_far_is_dropped() {
        // Field 6 of exactly the limit, and one byte more than fits.
        for (len, fits) in [(MAX_INFLATED - 5, true), (MAX_INFLATED - 4, false)] {
            let message = Writer::new().bytes(6, &vec![0; len]).finish();
            let stream = deflate(&message);
            assert!(stream.len() < 64 * 1024);
            assert_eq!(Instruction::decode(&stream).is_some(), fits, "{len}");
        }
    }

    fn piece(id: u64, index: u16, last: bool, len: usize) -> Fragment {
        Fragment {
            id,
            index,
            last,
            bytes: vec![index as u8; len],
        }
    }

    #[test]
    fn fragments_join_in_any_order_and_once() {
        let stream: Vec<u8> = (0..3 * FRAGMENT_PAYLOAD + 5).map(|i| i as u8).collect();
        let all = fragments(4, &stream);
        assert_eq!(all.len(), 4);
        assert!(all.iter().all(|f| f.bytes.len() <= FRAGMENT_PAYLOAD));
        for order in [[0, 1, 2, 3], [3, 1, 0, 2], [2, 2, 3, 0]] {
            let mut a = Assembly::default();
            let mut got = None;
            for (n, i) in order.into_iter().enumerate() {
                got = a.add(all[i].clone());
                assert!(n == 3 || got.is_none());
            }
            if order == [2, 2, 3, 0] {
                assert_eq!(got, None, "one is missing");
                got = a.add(all[1].clone());
            }
            assert_eq!(got.as_ref(), Some(&stream));
        }
    }

    #[test]
    fn one_assembly_and_it_is_bounded() {
        let mut a = Assembly::default();
        assert_eq!(a.add(piece(5, 0, false, 10)), None);
        // A whole instruction passes and leaves the assembly alone.
        assert_eq!(a.add(piece(9, 0, true, 1)).map(|v| v.len()), Some(1));
        assert_eq!(a.held(), 10);
        // An older one is ignored, a newer one takes over.
        assert_eq!(a.add(piece(4, 1, true, 10)), None);
        assert_eq!(a.held(), 10);
        assert_eq!(a.add(piece(6, 1, false, 20)), None);
        assert_eq!(a.held(), 20);
        // An end before a piece that is already here.
        assert_eq!(a.add(piece(6, 0, false, 1)), None);
        let mut b = Assembly::default();
        b.add(piece(1, 3, false, 1));
        assert_eq!(b.add(piece(1, 2, true, 1)), None);
        assert_eq!(b.held(), 0);
        // A piece beyond the end, and a second end.
        for bad in [piece(2, 5, false, 1), piece(2, 1, true, 1)] {
            let mut c = Assembly::default();
            c.add(piece(2, 2, true, 1));
            assert_eq!(c.add(bad), None);
            assert_eq!(c.held(), 0);
        }
        // Too many pieces, too many bytes.
        let mut d = Assembly::default();
        assert_eq!(d.add(piece(1, MAX_FRAGMENTS, false, 1)), None);
        assert_eq!(d.held(), 0);
        for i in 0..4 {
            d.add(piece(1, i, false, MAX_ASSEMBLY / 4));
        }
        assert_eq!(d.held(), MAX_ASSEMBLY);
        d.add(piece(1, 4, false, 1));
        assert_eq!(d.held(), 0);
    }
}
