//! The pure RDP decoders fed arbitrary bytes: X.224 connection confirm, MCS connect response
//! (GCC server blocks), bitmap updates (RLE and raw, into a framebuffer), the clipboard and
//! display-control virtual channels (reassembly and PDU handling), the licensing PDUs, and the server certificate key
//! extraction. The first byte picks the decoder. Checked: no panic, no hang, bounded memory.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nekoterm_core::remote_desktop::Framebuffer;
use nekoterm_core::remote_desktop::rdp::cliprdr::{CliprdrState, SvcReassembler};
use nekoterm_core::remote_desktop::rdp::credssp::extract_subject_public_key;
use nekoterm_core::remote_desktop::rdp::display_control::DisplayControlState;
use nekoterm_core::remote_desktop::rdp::license::fuzz_license_pdu;
use nekoterm_core::remote_desktop::rdp::{
    apply_bitmap_update, decode_mcs_connect_response, parse_x224_connection_confirm,
};
use std::sync::{Arc, Mutex};

fuzz_target!(|data: &[u8]| {
    let Some((&mode, rest)) = data.split_first() else {
        return;
    };
    match mode % 8 {
        0 => {
            let _ = parse_x224_connection_confirm(rest);
        }
        1 => {
            let _ = decode_mcs_connect_response(rest);
        }
        2 => {
            let fb = Arc::new(Mutex::new(Framebuffer::new(64, 48).unwrap()));
            let _ = apply_bitmap_update(rest, &fb);
        }
        3 => {
            let mut st = CliprdrState::new(true);
            for part in rest.chunks(1 + usize::from(mode >> 3) * 5) {
                let _ = st.on_svc_pdu(part, false);
                let _ = st.on_svc_pdu(part, true);
            }
        }
        4 => {
            let mut st = DisplayControlState::new(800, 600);
            for part in rest.chunks(1 + usize::from(mode >> 3) * 5) {
                let _ = st.on_svc_pdu(part);
            }
        }
        5 => {
            let mut r = SvcReassembler::new(1 << 20);
            for part in rest.chunks(1 + usize::from(mode >> 3) * 5) {
                let _ = r.push_chunk(part);
            }
        }
        6 => fuzz_license_pdu(rest),
        _ => {
            let _ = extract_subject_public_key(rest);
        }
    }
});
