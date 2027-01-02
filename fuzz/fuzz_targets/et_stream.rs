//! What an `etserver`, or anyone in between, sends to the Eternal Terminal client: handshake messages, packets and the
//! catch-up after a reconnect, read in pieces; and the whole client fed with it. Checked: no panic, no hang, bounded
//! memory.

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    nekoterm_core::resilient::et::fuzz_stream(data);
});
