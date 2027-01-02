//! The `MS-RDPEA` (`rdpsnd`) and silent `MS-RDPEFS` (`rdpdr`) SVC state machines fed arbitrary
//! length-prefixed SVC chunks. Checked: no panic, no hang, strictly bounded memory.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nekoterm_core::remote_desktop::rdp::rdpsnd::{RdpsndState, SilentRdpdrStub};
use nekoterm_core::remote_desktop::{AudioSink, PcmFormat};
use std::sync::Arc;

struct NoopAudioSink;

impl AudioSink for NoopAudioSink {
    fn open(&self, _format: PcmFormat) -> Result<(), String> {
        Ok(())
    }

    fn push(&self, pcm: &[u8]) -> usize {
        pcm.len()
    }

    fn close(&self) {}
}

fuzz_target!(|data: &[u8]| {
    let Some((&mode, mut rest)) = data.split_first() else {
        return;
    };
    if (mode & 1) == 0 {
        let mut st = RdpsndState::new(Arc::new(NoopAudioSink));
        if (mode & 2) != 0 {
            st.set_muted(true);
        }
        let mut steps = 0usize;
        while rest.len() >= 2 && steps < 64 {
            steps += 1;
            let len = usize::from(u16::from_le_bytes([rest[0], rest[1]]));
            rest = &rest[2..];
            let take = len.min(rest.len());
            let (chunk, next) = rest.split_at(take);
            let _ = st.on_svc_pdu(chunk);
            if steps % 7 == 0 {
                st.set_muted(!st.is_muted());
            }
            rest = next;
        }
        if !rest.is_empty() {
            let _ = st.on_svc_pdu(rest);
        }
    } else {
        let mut stub = SilentRdpdrStub::new();
        let mut steps = 0usize;
        while rest.len() >= 2 && steps < 64 {
            steps += 1;
            let len = usize::from(u16::from_le_bytes([rest[0], rest[1]]));
            rest = &rest[2..];
            let take = len.min(rest.len());
            let (chunk, next) = rest.split_at(take);
            let _ = stub.on_svc_pdu(chunk);
            rest = next;
        }
        if !rest.is_empty() {
            let _ = stub.on_svc_pdu(rest);
        }
    }
});
