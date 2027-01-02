//! The Mosh client's reading of datagrams: the tag, the fragments, the zlib stream, the instruction, the machine that
//! acts on it and the screen it changes. The input format is in `resilient/mosh/fuzz.rs`. Checked: no panic, no hang,
//! and no wake-up time that stays in the past.

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| nekoterm_core::resilient::mosh::fuzz::packet(data));
