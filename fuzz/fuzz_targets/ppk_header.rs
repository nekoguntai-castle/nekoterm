//! PuTTY `.ppk` key file headers (formats 2 and 3), as read when a key is picked or listed.
//! Checked: no panic or hang; an accepted header's Argon2 parameters can be judged by `problem()`
//! without allocating anything large.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nekoterm_core::ssh::key_info::parse_ppk_header;

fuzz_target!(|data: &[u8]| {
    let text = String::from_utf8_lossy(data);
    if let Some(h) = parse_ppk_header(&text) {
        let _ = h.cipher_supported();
        let _ = h.problem();
    }
});
