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
