//! The Eternal Terminal client (protocol 6, as `etserver` 6.2 and 7 speak it).
//!
//! The protocol was read from Eternal Terminal's source (Apache-2.0) and seen against a real server; the code is our own.

mod crypto;
mod engine;
mod wire;

use super::{EtOptions, handle};
use crate::stream::{SessionKind, SessionPair, failed};
use std::time::Instant;

pub(super) fn connect(o: EtOptions) -> SessionPair {
    let runtime = match crate::ssh::runtime::runtime() {
        Ok(r) => r,
        Err(e) => return failed(SessionKind::Et, e.to_string()),
    };
    let (pair, port) = handle::pair(SessionKind::Et, o.cols, o.rows);
    let addr = o.addr;
    let machine = engine::Machine::new(o, Instant::now());
    runtime.spawn(engine::run(addr, machine, port));
    pair
}

/// What the fuzz target `et_stream` runs: the readers of the stream, and the client fed by a server that does not have
/// the key. Not part of the API.
#[doc(hidden)]
pub fn fuzz_stream(data: &[u8]) {
    use wire::{CatchupStep, ConnectResponse, Incoming, SequenceHeader};

    let piece = 1 + data.first().map_or(0, |b| usize::from(*b));
    for mode in 0..3 {
        let mut incoming = Incoming::default();
        let mut in_catchup = false;
        'input: for chunk in data.chunks(piece) {
            incoming.push(chunk);
            loop {
                match mode {
                    0 => match incoming.handshake() {
                        Ok(Some(m)) => {
                            let _ = ConnectResponse::parse(&m);
                            let _ = SequenceHeader::parse(&m);
                        }
                        Ok(None) => break,
                        Err(_) => break 'input,
                    },
                    1 => match incoming.packet() {
                        Ok(Some(p)) => {
                            let _ = wire::open_packet(&p);
                        }
                        Ok(None) => break,
                        Err(_) => break 'input,
                    },
                    _ if !in_catchup => match incoming.catchup_start() {
                        Ok(true) => in_catchup = true,
                        Ok(false) => break,
                        Err(_) => break 'input,
                    },
                    _ => match incoming.catchup_next() {
                        Ok(CatchupStep::Packet(_)) => {}
                        Ok(CatchupStep::More) => break,
                        Ok(CatchupStep::Done) => in_catchup = false,
                        Err(_) => break 'input,
                    },
                }
            }
        }
    }
    engine::fuzz(data, piece);
}
