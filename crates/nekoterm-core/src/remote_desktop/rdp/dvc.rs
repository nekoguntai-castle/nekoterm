//! Pure-Rust Dynamic Virtual Channel (`drdynvc`, MS-RDPEDYC) multiplexer.
//!
//! Safety properties:
//! - At most [`MAX_OPEN_DVCS`] (8) open dynamic virtual channels at once; additional creation
//!   requests are refused with `STATUS_UNSUCCESSFUL` (`0xC000_0001`).
//! - Unknown channel names are refused with `STATUS_UNSUCCESSFUL`.
//! - Each open channel has at most one reassembly buffer capped at `handler.max_message()`.
//! - Aggregate in-flight reassembly across all open channels is capped at
//!   [`MAX_TOTAL_DVC_REASSEMBLY`] (32 MiB).
//! - Closing a channel immediately frees its reassembly buffer, invokes `on_close`, and echoes
//!   `DYNVC_CLOSE` back to the server per MS-RDPEDYC §2.2.4.

use super::cliprdr::{SvcReassembler, chunk_svc_pdu};
use crate::remote_desktop::RemoteDesktopError;
use std::collections::HashMap;

/// Static Virtual Channel name registered in `CS_NET`.
pub const DRDYNVC_CHANNEL_NAME: [u8; 8] = *b"drdynvc\0";
/// `CS_NET` channel options (`INITIALIZED | ENCRYPT_RDP`, uncompressed).
pub const DRDYNVC_CHANNEL_OPTIONS: u32 = 0xC000_0000;

/// Maximum number of simultaneously open Dynamic Virtual Channels.
pub const MAX_OPEN_DVCS: usize = 8;
/// Maximum total reassembly bytes buffered across all open Dynamic Virtual Channels (32 MiB).
pub const MAX_TOTAL_DVC_REASSEMBLY: usize = 32 * 1024 * 1024;
/// Maximum single SVC PDU size accepted on `drdynvc` (16 MiB DVC payload + framing headroom).
const MAX_DRDYNVC_SVC_PDU: usize = 16 * 1024 * 1024 + 64;

// MS-RDPEDYC command IDs (high nibble of header byte).
pub(crate) const DYNVC_CMD_CREATE: u8 = 0x01;
pub(crate) const DYNVC_CMD_DATA_FIRST: u8 = 0x02;
pub(crate) const DYNVC_CMD_DATA: u8 = 0x03;
pub(crate) const DYNVC_CMD_CLOSE: u8 = 0x04;
pub(crate) const DYNVC_CMD_CAPABILITY: u8 = 0x05;
const DYNVC_CMD_DATA_FIRST_COMPRESSED: u8 = 0x06;
const DYNVC_CMD_DATA_COMPRESSED: u8 = 0x07;

/// NTSTATUS success code for `DYNVC_CREATE_RSP`.
pub const STATUS_SUCCESS: u32 = 0x0000_0000;
/// NTSTATUS refusal code for `DYNVC_CREATE_RSP`.
pub const STATUS_UNSUCCESSFUL: u32 = 0xC000_0001;

/// Actions produced by a [`DvcHandler`] when it processes an incoming DVC message.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct DvcActions {
    /// Outbound DVC messages to send back to the server on the same dynamic channel.
    pub send: Vec<Vec<u8>>,
}

/// Output items produced by [`DvcMux::on_svc_pdu`] for the RDP session loop.
#[derive(Debug, PartialEq, Eq)]
pub enum DvcOut {
    /// One SVC-framed chunk (including its 8-byte `CHANNEL_PDU_HEADER`) ready to wrap in an MCS
    /// `SendDataRequest` on the `drdynvc` static channel.
    SvcChunk(Vec<u8>),
}

/// A single Dynamic Virtual Channel protocol handler registered with [`DvcMux`].
pub trait DvcHandler: Send {
    /// Exact ASCII channel name advertised in `DYNVC_CREATE_REQ` (without trailing NUL).
    fn name(&self) -> &'static str;
    /// Maximum reassembled message size accepted on this dynamic channel, in bytes.
    fn max_message(&self) -> usize;
    /// Called immediately after the channel is opened; returns any initial messages to transmit
    /// (sent after `DYNVC_CREATE_RSP`).
    fn on_open(&mut self) -> Vec<Vec<u8>>;
    /// Process one complete reassembled DVC message from the server.
    fn on_message(&mut self, msg: &[u8]) -> Result<DvcActions, RemoteDesktopError>;
    /// Called when the server closes (or recreates) this dynamic channel.
    fn on_close(&mut self);
}

struct OpenChannel {
    handler_idx: usize,
    max_message: usize,
    reassembly: Vec<u8>,
    expected_len: usize,
    reassembling: bool,
    discard_remaining: usize,
}

/// `MS-RDPEDYC` Dynamic Virtual Channel multiplexer.
pub struct DvcMux {
    svc_reassembler: SvcReassembler,
    handlers: Vec<Box<dyn DvcHandler>>,
    by_name: HashMap<&'static str, usize>,
    open_channels: HashMap<u32, OpenChannel>,
    total_reassembly_bytes: usize,
}

impl std::fmt::Debug for DvcMux {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DvcMux")
            .field(
                "registered_handlers",
                &self.by_name.keys().collect::<Vec<_>>(),
            )
            .field("open_channels", &self.open_channels.len())
            .field("total_reassembly_bytes", &self.total_reassembly_bytes)
            .finish()
    }
}

impl Default for DvcMux {
    fn default() -> Self {
        Self::new()
    }
}

impl DvcMux {
    pub fn new() -> Self {
        Self {
            svc_reassembler: SvcReassembler::new(MAX_DRDYNVC_SVC_PDU),
            handlers: Vec::new(),
            by_name: HashMap::new(),
            open_channels: HashMap::new(),
            total_reassembly_bytes: 0,
        }
    }

    /// Register a handler for its `handler.name()`. Replacing a name drops any previous handler
    /// with that name.
    pub fn register(&mut self, handler: Box<dyn DvcHandler>) {
        let name = handler.name();
        if let Some(&idx) = self.by_name.get(name) {
            self.close_handler_channel(idx);
            self.handlers[idx] = handler;
        } else {
            let idx = self.handlers.len();
            self.handlers.push(handler);
            self.by_name.insert(name, idx);
        }
    }

    /// Currently open channel ID for `name`, if any.
    pub fn channel_id(&self, name: &str) -> Option<u32> {
        let &idx = self.by_name.get(name)?;
        self.open_channels
            .iter()
            .find_map(|(&chan_id, ch)| (ch.handler_idx == idx).then_some(chan_id))
    }

    /// Number of currently open dynamic channels.
    pub fn open_count(&self) -> usize {
        self.open_channels.len()
    }

    /// Total bytes currently buffered across all open channel reassemblers.
    pub fn total_reassembly_bytes(&self) -> usize {
        self.total_reassembly_bytes
    }

    /// Encode an outbound DVC message on `chan_id` into 1600-byte `drdynvc` SVC chunks.
    pub fn encode_send(chan_id: u32, payload: &[u8]) -> Vec<Vec<u8>> {
        let dvc = encode_dvc_data(chan_id, payload);
        chunk_svc_pdu(&dvc, 0)
    }

    fn close_handler_channel(&mut self, handler_idx: usize) {
        let existing_id = self
            .open_channels
            .iter()
            .find_map(|(&cid, ch)| (ch.handler_idx == handler_idx).then_some(cid));
        if let Some(cid) = existing_id {
            self.remove_open_channel(cid);
        }
    }

    fn remove_open_channel(&mut self, chan_id: u32) -> bool {
        let Some(ch) = self.open_channels.remove(&chan_id) else {
            return false;
        };
        self.total_reassembly_bytes = self
            .total_reassembly_bytes
            .saturating_sub(ch.reassembly.len());
        drop(ch.reassembly);
        self.handlers[ch.handler_idx].on_close();
        true
    }

    fn clear_channel_reassembly(&mut self, chan_id: u32) {
        if let Some(ch) = self.open_channels.get_mut(&chan_id) {
            self.total_reassembly_bytes = self
                .total_reassembly_bytes
                .saturating_sub(ch.reassembly.len());
            ch.reassembly.clear();
            ch.reassembly.shrink_to(0);
            ch.expected_len = 0;
            ch.reassembling = false;
        }
    }

    /// Process one incoming MCS payload on the `drdynvc` Static Virtual Channel.
    pub fn on_svc_pdu(&mut self, svc_pdu: &[u8]) -> Result<Vec<DvcOut>, RemoteDesktopError> {
        let mut out = Vec::new();
        let Some(dvc) = self.svc_reassembler.push_chunk(svc_pdu) else {
            return Ok(out);
        };
        if dvc.is_empty() {
            return Ok(out);
        }
        let hdr = dvc[0];
        let cmd = (hdr >> 4) & 0x0F;
        let sp = (hdr >> 2) & 0x03;
        let cb_id = hdr & 0x03;

        match cmd {
            DYNVC_CMD_CAPABILITY => {
                // Reply with v2 (or v1 if server only advertised v1) Capabilities Response.
                // v2 does not negotiate DVC-level bulk compression (v3 does).
                let srv_ver = if dvc.len() >= 4 {
                    u16::from_le_bytes([dvc[2], dvc[3]])
                } else {
                    2
                };
                let ver = srv_ver.clamp(1, 2);
                let mut rsp = Vec::with_capacity(4);
                rsp.push(DYNVC_CMD_CAPABILITY << 4);
                rsp.push(0x00);
                rsp.extend_from_slice(&ver.to_le_bytes());
                push_svc_chunks(&mut out, &rsp);
            }
            DYNVC_CMD_CREATE => {
                let mut pos = 1usize;
                let Some(chan_id) = read_var_u32(&dvc, &mut pos, cb_id) else {
                    return Ok(out);
                };
                let name_slice = &dvc[pos..];
                let nul = name_slice
                    .iter()
                    .position(|&b| b == 0)
                    .unwrap_or(name_slice.len());
                let name = std::str::from_utf8(&name_slice[..nul]).unwrap_or("");

                let Some(&handler_idx) = self.by_name.get(name) else {
                    let rsp = encode_dvc_create_rsp(chan_id, STATUS_UNSUCCESSFUL);
                    push_svc_chunks(&mut out, &rsp);
                    return Ok(out);
                };

                // Re-creating a registered channel replaces its previous open instance cleanly.
                self.close_handler_channel(handler_idx);
                if self.open_channels.contains_key(&chan_id) {
                    self.remove_open_channel(chan_id);
                }

                if self.open_channels.len() >= MAX_OPEN_DVCS {
                    let rsp = encode_dvc_create_rsp(chan_id, STATUS_UNSUCCESSFUL);
                    push_svc_chunks(&mut out, &rsp);
                    return Ok(out);
                }

                let max_message = self.handlers[handler_idx]
                    .max_message()
                    .min(MAX_TOTAL_DVC_REASSEMBLY);
                self.open_channels.insert(
                    chan_id,
                    OpenChannel {
                        handler_idx,
                        max_message,
                        reassembly: Vec::new(),
                        expected_len: 0,
                        reassembling: false,
                        discard_remaining: 0,
                    },
                );

                // Send DYNVC_CREATE_RSP before any initial handler messages (e.g. CapsAdvertise).
                let rsp = encode_dvc_create_rsp(chan_id, STATUS_SUCCESS);
                push_svc_chunks(&mut out, &rsp);

                let initial = self.handlers[handler_idx].on_open();
                for msg in initial {
                    for chunk in Self::encode_send(chan_id, &msg) {
                        out.push(DvcOut::SvcChunk(chunk));
                    }
                }
            }
            DYNVC_CMD_DATA_FIRST => {
                let mut pos = 1usize;
                let Some(chan_id) = read_var_u32(&dvc, &mut pos, cb_id) else {
                    return Ok(out);
                };
                if !self.open_channels.contains_key(&chan_id) {
                    return Ok(out);
                }
                let Some(total_len_u32) = read_var_u32(&dvc, &mut pos, sp) else {
                    return Ok(out);
                };
                let total_len = total_len_u32 as usize;
                let chunk = &dvc[pos..];

                self.clear_channel_reassembly(chan_id);
                let (handler_idx, max_message) = {
                    let Some(ch) = self.open_channels.get_mut(&chan_id) else {
                        return Ok(out);
                    };
                    ch.discard_remaining = 0;
                    (ch.handler_idx, ch.max_message)
                };

                if total_len > max_message || chunk.len() > max_message || chunk.len() > total_len {
                    if let Some(ch) = self.open_channels.get_mut(&chan_id) {
                        ch.discard_remaining = total_len.saturating_sub(chunk.len());
                    }
                    return Ok(out);
                }

                if chunk.len() == total_len {
                    let actions = self.handlers[handler_idx].on_message(chunk)?;
                    push_actions(&mut out, chan_id, actions);
                    return Ok(out);
                }

                let next_global = self
                    .total_reassembly_bytes
                    .checked_add(chunk.len())
                    .filter(|&n| n <= MAX_TOTAL_DVC_REASSEMBLY);
                let Some(next_global) = next_global else {
                    return Err(RemoteDesktopError::Protocol(
                        "DVC total reassembly buffer exceeded 32 MiB limit".into(),
                    ));
                };

                if let Some(ch) = self.open_channels.get_mut(&chan_id) {
                    ch.reassembly.extend_from_slice(chunk);
                    ch.expected_len = total_len;
                    ch.reassembling = true;
                    self.total_reassembly_bytes = next_global;
                }
            }
            DYNVC_CMD_DATA => {
                let mut pos = 1usize;
                let Some(chan_id) = read_var_u32(&dvc, &mut pos, cb_id) else {
                    return Ok(out);
                };
                if !self.open_channels.contains_key(&chan_id) {
                    return Ok(out);
                }
                let chunk = &dvc[pos..];

                let (handler_idx, max_message, reassembling, discarding) = {
                    let Some(ch) = self.open_channels.get_mut(&chan_id) else {
                        return Ok(out);
                    };
                    if ch.discard_remaining > 0 {
                        ch.discard_remaining = ch.discard_remaining.saturating_sub(chunk.len());
                        (ch.handler_idx, ch.max_message, false, true)
                    } else {
                        (ch.handler_idx, ch.max_message, ch.reassembling, false)
                    }
                };
                if discarding {
                    return Ok(out);
                }

                if !reassembling {
                    if chunk.len() > max_message {
                        return Ok(out);
                    }
                    let actions = self.handlers[handler_idx].on_message(chunk)?;
                    push_actions(&mut out, chan_id, actions);
                    return Ok(out);
                }

                let Some((expected_len, cur_len)) = self
                    .open_channels
                    .get(&chan_id)
                    .map(|ch| (ch.expected_len, ch.reassembly.len()))
                else {
                    return Ok(out);
                };
                let next_chan_len = cur_len.checked_add(chunk.len());
                if next_chan_len.is_none_or(|n| n > max_message || n > expected_len) {
                    self.clear_channel_reassembly(chan_id);
                    if let Some(ch) = self.open_channels.get_mut(&chan_id) {
                        ch.discard_remaining =
                            expected_len.saturating_sub(cur_len.saturating_add(chunk.len()));
                    }
                    return Ok(out);
                }

                let next_global = self
                    .total_reassembly_bytes
                    .checked_add(chunk.len())
                    .filter(|&n| n <= MAX_TOTAL_DVC_REASSEMBLY);
                let Some(next_global) = next_global else {
                    self.clear_channel_reassembly(chan_id);
                    return Err(RemoteDesktopError::Protocol(
                        "DVC total reassembly buffer exceeded 32 MiB limit".into(),
                    ));
                };

                let completed = {
                    let Some(ch) = self.open_channels.get_mut(&chan_id) else {
                        return Ok(out);
                    };
                    ch.reassembly.extend_from_slice(chunk);
                    self.total_reassembly_bytes = next_global;
                    if ch.reassembly.len() >= ch.expected_len {
                        let msg = std::mem::take(&mut ch.reassembly);
                        self.total_reassembly_bytes =
                            self.total_reassembly_bytes.saturating_sub(msg.len());
                        ch.expected_len = 0;
                        ch.reassembling = false;
                        Some(msg)
                    } else {
                        None
                    }
                };

                if let Some(msg) = completed {
                    let actions = self.handlers[handler_idx].on_message(&msg)?;
                    push_actions(&mut out, chan_id, actions);
                }
            }
            DYNVC_CMD_CLOSE => {
                let mut pos = 1usize;
                let Some(chan_id) = read_var_u32(&dvc, &mut pos, cb_id) else {
                    return Ok(out);
                };
                if self.remove_open_channel(chan_id) {
                    // Echo DYNVC_CLOSE back per MS-RDPEDYC §2.2.4.
                    let close_rsp = encode_dvc_close(chan_id);
                    push_svc_chunks(&mut out, &close_rsp);
                }
            }
            DYNVC_CMD_DATA_FIRST_COMPRESSED | DYNVC_CMD_DATA_COMPRESSED => {
                return Err(RemoteDesktopError::Protocol(
                    "DVC-level compressed PDUs are not supported".into(),
                ));
            }
            _ => {}
        }

        Ok(out)
    }
}

fn push_svc_chunks(out: &mut Vec<DvcOut>, dvc_pdu: &[u8]) {
    for chunk in chunk_svc_pdu(dvc_pdu, 0) {
        out.push(DvcOut::SvcChunk(chunk));
    }
}

fn push_actions(out: &mut Vec<DvcOut>, chan_id: u32, actions: DvcActions) {
    for payload in actions.send {
        for chunk in DvcMux::encode_send(chan_id, &payload) {
            out.push(DvcOut::SvcChunk(chunk));
        }
    }
}

pub(crate) fn read_var_u32(buf: &[u8], pos: &mut usize, width_code: u8) -> Option<u32> {
    match width_code {
        0 => {
            if *pos >= buf.len() {
                return None;
            }
            let v = u32::from(buf[*pos]);
            *pos += 1;
            Some(v)
        }
        1 => {
            if *pos + 2 > buf.len() {
                return None;
            }
            let v = u32::from(u16::from_le_bytes([buf[*pos], buf[*pos + 1]]));
            *pos += 2;
            Some(v)
        }
        2 => {
            if *pos + 4 > buf.len() {
                return None;
            }
            let v = u32::from_le_bytes([buf[*pos], buf[*pos + 1], buf[*pos + 2], buf[*pos + 3]]);
            *pos += 4;
            Some(v)
        }
        _ => None,
    }
}

pub(crate) fn push_var_u32(out: &mut Vec<u8>, val: u32) -> u8 {
    if val <= 0xFF {
        out.push(val as u8);
        0
    } else if val <= 0xFFFF {
        out.extend_from_slice(&(val as u16).to_le_bytes());
        1
    } else {
        out.extend_from_slice(&val.to_le_bytes());
        2
    }
}

pub(crate) fn encode_dvc_create_rsp(chan_id: u32, status: u32) -> Vec<u8> {
    let mut id_bytes = Vec::with_capacity(4);
    let cb_id = push_var_u32(&mut id_bytes, chan_id);
    let mut out = Vec::with_capacity(1 + id_bytes.len() + 4);
    out.push((DYNVC_CMD_CREATE << 4) | cb_id);
    out.extend_from_slice(&id_bytes);
    out.extend_from_slice(&status.to_le_bytes());
    out
}

pub(crate) fn encode_dvc_data(chan_id: u32, payload: &[u8]) -> Vec<u8> {
    let mut id_bytes = Vec::with_capacity(4);
    let cb_id = push_var_u32(&mut id_bytes, chan_id);
    let mut out = Vec::with_capacity(1 + id_bytes.len() + payload.len());
    out.push((DYNVC_CMD_DATA << 4) | cb_id);
    out.extend_from_slice(&id_bytes);
    out.extend_from_slice(payload);
    out
}

pub(crate) fn encode_dvc_close(chan_id: u32) -> Vec<u8> {
    let mut id_bytes = Vec::with_capacity(4);
    let cb_id = push_var_u32(&mut id_bytes, chan_id);
    let mut out = Vec::with_capacity(1 + id_bytes.len());
    out.push((DYNVC_CMD_CLOSE << 4) | cb_id);
    out.extend_from_slice(&id_bytes);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    struct TestHandler {
        name: &'static str,
        max_msg: usize,
        open_reply: Option<Vec<u8>>,
        received: Arc<Mutex<Vec<Vec<u8>>>>,
        closed: Arc<Mutex<usize>>,
    }

    impl DvcHandler for TestHandler {
        fn name(&self) -> &'static str {
            self.name
        }
        fn max_message(&self) -> usize {
            self.max_msg
        }
        fn on_open(&mut self) -> Vec<Vec<u8>> {
            self.open_reply.clone().into_iter().collect()
        }
        fn on_message(&mut self, msg: &[u8]) -> Result<DvcActions, RemoteDesktopError> {
            self.received.lock().unwrap().push(msg.to_vec());
            Ok(DvcActions::default())
        }
        fn on_close(&mut self) {
            *self.closed.lock().unwrap() += 1;
        }
    }

    fn wrap_svc_all(payload: &[u8]) -> Vec<Vec<u8>> {
        chunk_svc_pdu(payload, 0)
    }

    fn create_req(chan_id: u8, name: &str) -> Vec<u8> {
        let mut p = vec![DYNVC_CMD_CREATE << 4, chan_id];
        p.extend_from_slice(name.as_bytes());
        p.push(0);
        p
    }

    fn data_first(chan_id: u8, total_len: u32, payload: &[u8]) -> Vec<u8> {
        let mut p = vec![(DYNVC_CMD_DATA_FIRST << 4) | (2 << 2), chan_id];
        p.extend_from_slice(&total_len.to_le_bytes());
        p.extend_from_slice(payload);
        p
    }

    fn feed(mux: &mut DvcMux, dvc: &[u8]) -> Result<Vec<DvcOut>, RemoteDesktopError> {
        let mut all = Vec::new();
        for c in wrap_svc_all(dvc) {
            all.extend(mux.on_svc_pdu(&c)?);
        }
        Ok(all)
    }

    fn create_rsp_status(outs: &[DvcOut]) -> u32 {
        let DvcOut::SvcChunk(chunk) = &outs[0];
        u32::from_le_bytes([chunk[10], chunk[11], chunk[12], chunk[13]])
    }

    #[test]
    fn enforces_eight_channel_cap_and_unknown_channel_refusal() {
        const NAMES: [&str; 9] = [
            "ch0", "ch1", "ch2", "ch3", "ch4", "ch5", "ch6", "ch7", "ch8",
        ];
        let mut mux = DvcMux::new();
        for &name in &NAMES {
            mux.register(Box::new(TestHandler {
                name,
                max_msg: 4096,
                open_reply: None,
                received: Arc::new(Mutex::new(Vec::new())),
                closed: Arc::new(Mutex::new(0)),
            }));
        }

        // Unknown channel refused with STATUS_UNSUCCESSFUL.
        let unk = feed(&mut mux, &create_req(99, "UnknownChannel")).unwrap();
        assert_eq!(create_rsp_status(&unk), STATUS_UNSUCCESSFUL);
        assert_eq!(mux.open_count(), 0);

        // First 8 channels succeed.
        for (i, &name) in NAMES[..8].iter().enumerate() {
            let rsp = feed(&mut mux, &create_req(i as u8 + 1, name)).unwrap();
            assert_eq!(create_rsp_status(&rsp), STATUS_SUCCESS);
        }
        assert_eq!(mux.open_count(), 8);

        // 9th channel refused with STATUS_UNSUCCESSFUL.
        let ninth = feed(&mut mux, &create_req(9, NAMES[8])).unwrap();
        assert_eq!(create_rsp_status(&ninth), STATUS_UNSUCCESSFUL);
        assert_eq!(mux.open_count(), 8);

        // Closing one frees a slot so the 9th can now open.
        let close_rsp = feed(&mut mux, &[DYNVC_CMD_CLOSE << 4, 1]).unwrap();
        assert_eq!(close_rsp.len(), 1);
        assert_eq!(mux.open_count(), 7);
        let ninth_ok = feed(&mut mux, &create_req(9, NAMES[8])).unwrap();
        assert_eq!(create_rsp_status(&ninth_ok), STATUS_SUCCESS);
        assert_eq!(mux.open_count(), 8);
    }

    #[test]
    fn enforces_per_channel_and_32mib_global_reassembly_caps_and_close_frees_memory() {
        let mut mux = DvcMux::new();
        let rec_a = Arc::new(Mutex::new(Vec::new()));
        let closed_a = Arc::new(Mutex::new(0));
        mux.register(Box::new(TestHandler {
            name: "chanA",
            max_msg: 16 * 1024 * 1024,
            open_reply: None,
            received: Arc::clone(&rec_a),
            closed: Arc::clone(&closed_a),
        }));
        mux.register(Box::new(TestHandler {
            name: "chanB",
            max_msg: 16 * 1024 * 1024,
            open_reply: None,
            received: Arc::new(Mutex::new(Vec::new())),
            closed: Arc::new(Mutex::new(0)),
        }));
        mux.register(Box::new(TestHandler {
            name: "chanC",
            max_msg: 16 * 1024 * 1024,
            open_reply: None,
            received: Arc::new(Mutex::new(Vec::new())),
            closed: Arc::new(Mutex::new(0)),
        }));
        mux.register(Box::new(TestHandler {
            name: "small",
            max_msg: 64,
            open_reply: None,
            received: Arc::new(Mutex::new(Vec::new())),
            closed: Arc::new(Mutex::new(0)),
        }));

        feed(&mut mux, &create_req(1, "chanA")).unwrap();
        feed(&mut mux, &create_req(2, "chanB")).unwrap();
        feed(&mut mux, &create_req(3, "chanC")).unwrap();
        feed(&mut mux, &create_req(4, "small")).unwrap();

        // Per-channel limit on "small" (max 64): declaring 100 bytes allocates nothing.
        feed(&mut mux, &data_first(4, 100, &[0xAA; 10])).unwrap();
        assert_eq!(mux.total_reassembly_bytes(), 0);

        // Buffer 15 MiB on chanA and 15 MiB on chanB (30 MiB total <= 32 MiB).
        let big15 = vec![0x11u8; 15 * 1024 * 1024];
        feed(&mut mux, &data_first(1, 16 * 1024 * 1024, &big15)).unwrap();
        assert_eq!(mux.total_reassembly_bytes(), 15 * 1024 * 1024);
        feed(&mut mux, &data_first(2, 16 * 1024 * 1024, &big15)).unwrap();
        assert_eq!(mux.total_reassembly_bytes(), 30 * 1024 * 1024);

        // Trying to buffer 3 MiB more on chanC exceeds 32 MiB -> Protocol error, nothing kept.
        let big3 = vec![0x22u8; 3 * 1024 * 1024];
        let err = feed(&mut mux, &data_first(3, 4 * 1024 * 1024, &big3)).unwrap_err();
        assert!(matches!(err, RemoteDesktopError::Protocol(_)), "{err}");
        assert_eq!(mux.total_reassembly_bytes(), 30 * 1024 * 1024);

        // Closing chanA frees its 15 MiB immediately and invokes on_close.
        feed(&mut mux, &[DYNVC_CMD_CLOSE << 4, 1]).unwrap();
        assert_eq!(mux.total_reassembly_bytes(), 15 * 1024 * 1024);
        assert_eq!(*closed_a.lock().unwrap(), 1);

        // Now chanC can buffer 3 MiB cleanly.
        feed(&mut mux, &data_first(3, 4 * 1024 * 1024, &big3)).unwrap();
        assert_eq!(mux.total_reassembly_bytes(), 18 * 1024 * 1024);
    }

    #[test]
    fn multiplexes_display_control_and_gfx_handlers_simultaneously() {
        let mut mux = DvcMux::new();
        let disp_msgs = Arc::new(Mutex::new(Vec::new()));
        let gfx_msgs = Arc::new(Mutex::new(Vec::new()));
        mux.register(Box::new(TestHandler {
            name: "Microsoft::Windows::RDS::DisplayControl",
            max_msg: 65_536,
            open_reply: None,
            received: Arc::clone(&disp_msgs),
            closed: Arc::new(Mutex::new(0)),
        }));
        mux.register(Box::new(TestHandler {
            name: "Microsoft::Windows::RDS::Graphics",
            max_msg: 16 * 1024 * 1024,
            open_reply: Some(vec![0x12, 0x00, 0x00, 0x00]),
            received: Arc::clone(&gfx_msgs),
            closed: Arc::new(Mutex::new(0)),
        }));

        // Capability handshake replies v2.
        let cap_out = feed(&mut mux, &[0x50, 0x00, 0x03, 0x00, 0, 0, 0, 0]).unwrap();
        assert_eq!(cap_out.len(), 1);
        let DvcOut::SvcChunk(c) = &cap_out[0];
        assert_eq!(&c[8..], &[0x50, 0x00, 0x02, 0x00]);

        // Open DisplayControl (chan 2) and Graphics (chan 5).
        let r1 = feed(
            &mut mux,
            &create_req(2, "Microsoft::Windows::RDS::DisplayControl"),
        )
        .unwrap();
        assert_eq!(create_rsp_status(&r1), STATUS_SUCCESS);
        assert_eq!(r1.len(), 1);

        let r2 = feed(
            &mut mux,
            &create_req(5, "Microsoft::Windows::RDS::Graphics"),
        )
        .unwrap();
        assert_eq!(create_rsp_status(&r2), STATUS_SUCCESS);
        // CREATE_RSP followed by initial on_open message (CapsAdvertise).
        assert_eq!(r2.len(), 2);
        let DvcOut::SvcChunk(open_chunk) = &r2[1];
        assert_eq!(
            &open_chunk[8..],
            &[DYNVC_CMD_DATA << 4, 5, 0x12, 0x00, 0x00, 0x00]
        );

        // Interleave fragmented DATA_FIRST/DATA across both channels.
        feed(&mut mux, &data_first(5, 6, b"gfx")).unwrap();
        feed(&mut mux, &encode_dvc_data(2, b"disp1")).unwrap();
        feed(&mut mux, &encode_dvc_data(5, b"123")).unwrap();

        assert_eq!(*disp_msgs.lock().unwrap(), vec![b"disp1".to_vec()]);
        assert_eq!(*gfx_msgs.lock().unwrap(), vec![b"gfx123".to_vec()]);
        assert_eq!(mux.total_reassembly_bytes(), 0);
    }
}
