//! The entry point of the `mosh_packet` fuzz target (`fuzz/`): what a server that holds the key can send, and what
//! anyone can, fed to the machine and the screen.
//!
//! The input is a list of records, each a kind, a length (16 bits, big-endian) and that many bytes:
//!
//! | kind | the bytes are |
//! | --- | --- |
//! | 0 | a datagram as it arrives, without the key |
//! | 1 | the plaintext of a datagram: timestamps and fragment |
//! | 2 | an instruction (protobuf), to be compressed and sent as one fragment |
//! | 3 | typed input |
//! | 4 | a new size (four bytes); then the time moves by the first byte, in tens of milliseconds |
//! | 5 | nothing: the session is closed |

use super::crypto::{Cipher, Side};
use super::frame::Screen;
use super::sync::{Action, Event, Machine, Now};
use super::wire::{self, NO_TIMESTAMP, Packet};
use crate::resilient::SessionKey;
use bytes::Bytes;
use flate2::Compression;
use flate2::write::ZlibEncoder;
use std::io::Write;
use std::time::{Duration, Instant, SystemTime};

fn records(mut data: &[u8]) -> impl Iterator<Item = (u8, &[u8])> {
    std::iter::from_fn(move || {
        let (head, rest) = data.split_first_chunk::<3>()?;
        let len = usize::from(u16::from_be_bytes([head[1], head[2]])).min(rest.len());
        data = &rest[len..];
        Some((head[0] % 6, &rest[..len]))
    })
}

fn one_fragment(id: u64, message: &[u8]) -> Option<Vec<u8>> {
    let mut z = ZlibEncoder::new(Vec::new(), Compression::fast());
    z.write_all(message).ok()?;
    let fragment = wire::fragments(id, &z.finish().ok()?).into_iter().next()?;
    Some(
        Packet {
            timestamp: 0,
            reply: NO_TIMESTAMP,
            fragment,
        }
        .encode(),
    )
}

pub fn packet(data: &[u8]) {
    let key = SessionKey::new([1; 16]);
    let mut server = Cipher::new(&key, Side::Server);
    let start = Instant::now();
    let mut ms = 0;
    let at = |ms: u64| Now {
        mono: start + Duration::from_millis(ms),
        wall: SystemTime::UNIX_EPOCH + Duration::from_millis(ms),
    };
    let mut machine: Machine<Screen, Bytes> =
        Machine::new(&key, Screen::new(80, 24), 80, 24, at(0));
    machine.step(at(0), Event::Tick);
    for (n, (kind, bytes)) in records(data).take(256).enumerate() {
        ms += 1;
        let event = match kind {
            0 => Event::Datagram(bytes.to_vec()),
            1 | 2 => {
                let plain = match kind {
                    1 => Some(bytes.to_vec()),
                    _ => one_fragment(n as u64, bytes),
                };
                match plain.and_then(|p| server.seal(&p).ok()) {
                    Some(d) => Event::Datagram(d),
                    None => continue,
                }
            }
            3 => Event::Input(Bytes::copy_from_slice(bytes)),
            4 => match *bytes {
                [a, b, c, d, ..] => {
                    ms += u64::from(a) * 10;
                    Event::Resize(u16::from_be_bytes([a, b]), u16::from_be_bytes([c, d]))
                }
                _ => Event::Tick,
            },
            _ => Event::Close,
        };
        let ended = machine
            .step(at(ms), event)
            .iter()
            .any(|a| matches!(a, Action::End(_)));
        if machine.has_output() {
            machine.take_output();
        }
        // Whatever arrived, the next wake is not in the past for ever.
        let next = machine.next_deadline();
        if !ended && next <= at(ms).mono {
            machine.step(at(ms), Event::Tick);
            assert!(machine.next_deadline() > at(ms).mono || kind == 5, "spins");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// The committed seeds run through, and the recorded ones reach the screen.
    #[test]
    fn the_seeds_run() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fuzz/seeds/mosh_packet");
        let mut count = 0;
        for entry in std::fs::read_dir(dir).unwrap() {
            packet(&std::fs::read(entry.unwrap().path()).unwrap());
            count += 1;
        }
        assert!(count >= 3);
        packet(&[]);
        packet(&[2, 0, 0, 5, 0, 0, 1, 0, 9]);
    }

    /// Not a test: writes the seeds again from the recorded vectors. Run with `--ignored` after changing them.
    #[test]
    #[ignore = "writes into fuzz/seeds"]
    fn write_seeds() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fuzz/seeds/mosh_packet");
        std::fs::create_dir_all(&dir).unwrap();
        let vectors = include_str!("testdata/vectors.txt");
        use base64::Engine;
        let key = vectors
            .lines()
            .find_map(|l| l.strip_prefix("key "))
            .unwrap();
        let key = base64::engine::general_purpose::STANDARD_NO_PAD
            .decode(key)
            .unwrap();
        let client = Cipher::new(&SessionKey::new(key.try_into().unwrap()), Side::Client);
        let record = |out: &mut Vec<u8>, kind: u8, bytes: &[u8]| {
            out.push(kind);
            out.extend((bytes.len() as u16).to_be_bytes());
            out.extend(bytes);
        };
        let mut recorded = Vec::new();
        for hex in vectors.lines().filter_map(|l| l.strip_prefix("datagram ")) {
            let d: Vec<u8> = (0..hex.len() / 2)
                .map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap())
                .collect();
            record(&mut recorded, 1, &client.open(&d).unwrap().1);
        }
        std::fs::write(dir.join("recorded"), recorded).unwrap();

        let mut session = Vec::new();
        record(&mut session, 3, b"ls\r");
        record(&mut session, 4, &[0, 100, 0, 30]);
        let instruction = wire::Instruction::new(0, 1, 2, 0, Vec::new());
        let stream = instruction.encode().unwrap();
        let mut message = Vec::new();
        std::io::Read::read_to_end(
            &mut flate2::read::ZlibDecoder::new(&stream[..]),
            &mut message,
        )
        .unwrap();
        record(&mut session, 2, &message);
        record(&mut session, 5, &[]);
        std::fs::write(dir.join("session"), session).unwrap();

        let mut end = Vec::new();
        let last = wire::Instruction::new(0, wire::SHUTDOWN, 1, 0, Vec::new());
        let mut message = Vec::new();
        std::io::Read::read_to_end(
            &mut flate2::read::ZlibDecoder::new(&last.encode().unwrap()[..]),
            &mut message,
        )
        .unwrap();
        record(&mut end, 2, &message);
        record(&mut end, 0, &[0x80; 40]);
        std::fs::write(dir.join("end"), end).unwrap();
    }
}
