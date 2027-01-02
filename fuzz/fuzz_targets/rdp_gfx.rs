//! The `MS-RDPEGFX` graphics pipeline fed arbitrary bytes as a ZGFX-segmented message against a
//! small 64x48 framebuffer. Checked: no panic, no hang, strictly bounded memory and work.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nekoterm_core::remote_desktop::Framebuffer;
use nekoterm_core::remote_desktop::rdp::gfx::GfxPipeline;
use std::sync::Mutex;

fuzz_target!(|data: &[u8]| {
    let fb = Mutex::new(Framebuffer::new(64, 48).unwrap());
    let mut pipe = GfxPipeline::new(64, 48);
    let _ = pipe.on_message(data, &fb);
});
