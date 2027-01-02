//! The manual Windows `CF_DIB` parser (`decode_dib_to_png`) and PNG sanitizer (`reencode_png`)
//! fed arbitrary bytes. Checked: no panic, no hang, strictly bounded dimensions and memory.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nekoterm_core::remote_desktop::rdp::cliprdr::{decode_dib_to_png, reencode_png};

fuzz_target!(|data: &[u8]| {
    let _ = decode_dib_to_png(data);
    let _ = reencode_png(data);
});
