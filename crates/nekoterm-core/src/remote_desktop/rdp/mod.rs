//! Pure-Rust RDP protocol engine implementing MS-RDPBCGR transport, negotiation (CredSSP/NLA +
//! TLS), MCS/GCC channel setup (including `cliprdr` and `drdynvc` SVCs), Deactivation-Reactivation,
//! Fast-Path / Slow-Path bitmap updates (with RLE decompression), and Fast-Path keyboard/pointer
//! input.

pub mod cliprdr;
pub mod credssp;
pub mod display_control;
pub mod dvc;
pub mod gfx;
pub mod license;
pub mod ntlm;
pub mod rdpsnd;

use super::framebuffer::{DirtyRect, Framebuffer, MAX_FB_PIXELS, validate_dimensions};
use super::{
    CertFault, CertPins, CertVerifyCallback, CertificateInfo, DisconnectReason,
    MAX_DESKTOP_NAME_LEN, PinOutcome, PinStatus, RdpClipboardMode, RdpSecurityMode,
    RemoteDesktopCommand, RemoteDesktopConfig, RemoteDesktopError, RemoteDesktopEvent,
    sanitize_text, send_frame_updated,
};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use cliprdr::{CLIPRDR_CHANNEL_NAME, CLIPRDR_CHANNEL_OPTIONS, CliprdrState};
use display_control::{DISPLAY_CONTROL_DVC_NAME, DisplayControl, DisplayControlDvc};
use dvc::{DRDYNVC_CHANNEL_NAME, DRDYNVC_CHANNEL_OPTIONS, DvcActions, DvcHandler, DvcMux, DvcOut};
use gfx::{GFX_DVC_NAME, GfxError, GfxEvent, GfxPipeline, MAX_GFX_DVC_MESSAGE};
use rdpsnd::{
    RDPDR_CHANNEL_NAME, RDPDR_CHANNEL_OPTIONS, RDPSND_CHANNEL_NAME, RDPSND_CHANNEL_OPTIONS,
    RdpsndState, SilentRdpdrStub,
};
use rustls::DigitallySignedStruct;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{verify_tls12_signature, verify_tls13_signature};
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use zeroize::Zeroizing;

/// Maximum TPKT PDU size (64 KiB minus 1, per RFC 1006).
pub const MAX_TPKT_LEN: usize = 65_535;
/// Maximum Fast-Path Output PDU size (4 MiB).
pub const MAX_FASTPATH_LEN: usize = 4 * 1024 * 1024;
/// Maximum reassembled Fast-Path multifragment update size advertised in `0x001A` (256 KiB).
pub const MAX_FASTPATH_REASSEMBLY_LEN: usize = 262_144;
/// Maximum number of bitmap rectangles in a single update PDU.
const MAX_BITMAP_RECTS: usize = 4096;
/// Maximum PDUs consumed on the IO channel while waiting for Demand Active during handshake or reactivation.
const MAX_HANDSHAKE_PDUS: usize = 64;
/// Maximum non-IO / Fast-Path / SVC PDUs consumed while waiting for Demand Active during reactivation.
const MAX_REACTIVATION_NON_IO_PDUS: usize = 2048;
/// Fast-Path output update header compression flag (`FASTPATH_OUTPUT_COMPRESSION_USED`).
const FASTPATH_OUTPUT_COMPRESSION_USED: u8 = 0x02;
const FASTPATH_FRAGMENT_SINGLE: u8 = 0x00;
const FASTPATH_FRAGMENT_LAST: u8 = 0x01;
const FASTPATH_FRAGMENT_FIRST: u8 = 0x02;
const FASTPATH_FRAGMENT_NEXT: u8 = 0x03;

/// Maximum queued messages on the dedicated RDPGFX decode thread.
const MAX_GFX_QUEUE_MESSAGES: usize = 8;
/// Maximum total queued bytes on the dedicated RDPGFX decode thread (32 MiB).
const MAX_GFX_QUEUE_BYTES: usize = 32 * 1024 * 1024;

// RDP Negotiation constants (MS-RDPBCGR §2.2.1.1 / §2.2.1.2)
pub const PROTOCOL_RDP: u32 = 0x0000_0000;
pub const PROTOCOL_SSL: u32 = 0x0000_0001;
pub const PROTOCOL_HYBRID: u32 = 0x0000_0002;
pub const PROTOCOL_HYBRID_EX: u32 = 0x0000_0008;

const TYPE_RDP_NEG_REQ: u8 = 0x01;
const TYPE_RDP_NEG_RSP: u8 = 0x02;
const TYPE_RDP_NEG_FAILURE: u8 = 0x03;

// Negotiation failure codes (MS-RDPBCGR §2.2.1.2.2)
pub const SSL_REQUIRED_BY_SERVER: u32 = 0x0000_0001;
pub const SSL_NOT_ALLOWED_BY_SERVER: u32 = 0x0000_0002;
pub const SSL_CERT_NOT_ON_SERVER: u32 = 0x0000_0003;
pub const INCONSISTENT_FLAGS: u32 = 0x0000_0004;
pub const HYBRID_REQUIRED_BY_SERVER: u32 = 0x0000_0005;
pub const SSL_WITH_USER_AUTH_REQUIRED_BY_SERVER: u32 = 0x0000_0006;

// GCC / MCS constants
const CS_CORE: u16 = 0xC001;
const CS_SECURITY: u16 = 0xC002;
const CS_NET: u16 = 0xC003;
const CS_CLUSTER: u16 = 0xC004;

const SC_CORE: u16 = 0x0C01;
const SC_SECURITY: u16 = 0x0C02;
const SC_NET: u16 = 0x0C03;

const MCS_CONNECT_INITIAL_TAG: u16 = 0x7F65;
const MCS_CONNECT_RESPONSE_TAG: u16 = 0x7F66;
const MCS_ERECT_DOMAIN: u8 = 0x04;
const MCS_ATTACH_USER_REQ: u8 = 0x28;
const MCS_ATTACH_USER_CFM: u8 = 0x2E;
const MCS_CHANNEL_JOIN_REQ: u8 = 0x38;
const MCS_CHANNEL_JOIN_CFM: u8 = 0x3E;
const MCS_SEND_DATA_REQ: u8 = 0x64;
const MCS_SEND_DATA_IND: u8 = 0x68;

// Security & Share PDU flags
const SEC_INFO_PKT: u16 = 0x0040;

const PDUTYPE_DEMANDACTIVEPDU: u16 = 0x0011;
const PDUTYPE_CONFIRMACTIVEPDU: u16 = 0x0013;
const PDUTYPE_DEACTIVATEALLPDU: u16 = 0x0016;
const PDUTYPE_DATAPDU: u16 = 0x0017;

const PDUTYPE2_UPDATE: u8 = 2;
const PDUTYPE2_CONTROL: u8 = 20;
const PDUTYPE2_SYNCHRONIZE: u8 = 31;
const PDUTYPE2_FONTLIST: u8 = 39;
const PDUTYPE2_REFRESH_RECT: u8 = 33;
const PDUTYPE2_SET_ERROR_INFO_PDU: u8 = 47;

const UPDATETYPE_BITMAP: u16 = 0x0001;
const FASTPATH_UPDATETYPE_BITMAP: u8 = 0x01;
const FASTPATH_UPDATETYPE_SYNCHRONIZE: u8 = 0x03;

const BITMAP_COMPRESSION: u16 = 0x0001;
const NO_BITMAP_COMPRESSION_HDR: u16 = 0x0400;

// Fast-Path Input flags
const FASTPATH_INPUT_EVENT_SCANCODE: u8 = 0x00;
const FASTPATH_INPUT_EVENT_MOUSE: u8 = 0x01;
const FASTPATH_INPUT_EVENT_UNICODE: u8 = 0x04;
const FASTPATH_INPUT_KBDFLAGS_RELEASE: u8 = 0x01;
const FASTPATH_INPUT_KBDFLAGS_EXTENDED: u8 = 0x02;

/// INPUT_FLAG_UNICODE of the Input capability set: Unicode keyboard events are understood.
const INPUT_FLAG_UNICODE: u16 = 0x0010;

const PTRFLAGS_MOVE: u16 = 0x0800;
const PTRFLAGS_DOWN: u16 = 0x8000;
const PTRFLAGS_BUTTON1: u16 = 0x1000;
const PTRFLAGS_BUTTON2: u16 = 0x2000;
const PTRFLAGS_BUTTON3: u16 = 0x4000;
const PTRFLAGS_WHEEL: u16 = 0x0200;
const PTRFLAGS_WHEEL_NEGATIVE: u16 = 0x0100;
/// Horizontal wheel (MS-RDPBCGR 2.2.8.1.1.3.1.1.3); rotation as for the vertical wheel.
const PTRFLAGS_HWHEEL: u16 = 0x0400;
/// One wheel notch is 120 units. The rotation is nine bits, sign-extended under
/// `PTRFLAGS_WHEEL_NEGATIVE`, so up is `0x0078` and down (-120) is `0x0088` with the flag.
const WHEEL_NOTCH_UP: u16 = 0x0078;
const WHEEL_NOTCH_DOWN: u16 = 0x0088;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectedProtocol {
    Rdp,
    Ssl,
    Hybrid,
}

#[derive(Debug, PartialEq, Eq)]
pub enum IncomingPdu {
    Tpkt(Vec<u8>),
    FastPath { header: u8, payload: Vec<u8> },
}

/// Convert a negotiation failure code from `TYPE_RDP_NEG_FAILURE` into plain user-facing text.
pub fn neg_failure_message(code: u32) -> String {
    match code {
        SSL_REQUIRED_BY_SERVER => "Server requires TLS (Enhanced RDP Security)".into(),
        SSL_NOT_ALLOWED_BY_SERVER => "Server does not allow TLS".into(),
        SSL_CERT_NOT_ON_SERVER => "Server has no TLS certificate configured".into(),
        INCONSISTENT_FLAGS => {
            "Server rejected connection flags (inconsistent security flags)".into()
        }
        HYBRID_REQUIRED_BY_SERVER => "Server requires CredSSP/NLA".into(),
        SSL_WITH_USER_AUTH_REQUIRED_BY_SERVER => {
            "Server requires TLS with user authentication (CredSSP/NLA)".into()
        }
        other => format!("Server rejected RDP negotiation (code 0x{other:08x})"),
    }
}

/// Wrap `payload` in a 4-byte TPKT header (`0x03 0x00 len_be`).
pub fn wrap_tpkt(payload: &[u8]) -> Result<Vec<u8>, RemoteDesktopError> {
    let total = payload
        .len()
        .checked_add(4)
        .filter(|&n| n <= MAX_TPKT_LEN)
        .ok_or_else(|| RemoteDesktopError::Protocol("TPKT payload exceeds 65535 bytes".into()))?;
    let mut out = Vec::with_capacity(total);
    out.push(0x03);
    out.push(0x00);
    out.extend_from_slice(&(total as u16).to_be_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

/// Wrap an X.224 Data TPDU (`0x02 0xF0 0x80`) + `payload` inside TPKT.
pub fn wrap_x224_data(payload: &[u8]) -> Result<Vec<u8>, RemoteDesktopError> {
    let mut inner = Zeroizing::new(Vec::with_capacity(3 + payload.len()));
    inner.extend_from_slice(&[0x02, 0xF0, 0x80]);
    inner.extend_from_slice(payload);
    wrap_tpkt(&inner)
}

/// Build an X.224 Connection Request TPDU with `RDP_NEG_REQ`.
pub fn encode_x224_connection_request(requested_protocols: u32, username: Option<&str>) -> Vec<u8> {
    let mut body = Vec::new();
    body.push(0xE0); // CR-TPDU
    body.extend_from_slice(&[0x00, 0x00]); // dst-ref
    body.extend_from_slice(&[0x00, 0x00]); // src-ref
    body.push(0x00); // class 0

    if let Some(u) = username.map(str::trim).filter(|u| !u.is_empty()) {
        // MS-RDPBCGR §2.2.1.1: Cookie: mstshash=<user>\r\n (ASCII only, bounded).
        let clean: String = u
            .chars()
            .filter(|c| c.is_ascii_graphic())
            .take(48)
            .collect();
        if !clean.is_empty() {
            body.extend_from_slice(b"Cookie: mstshash=");
            body.extend_from_slice(clean.as_bytes());
            body.extend_from_slice(b"\r\n");
        }
    }

    // RDP_NEG_REQ
    body.push(TYPE_RDP_NEG_REQ);
    body.push(0x00);
    body.extend_from_slice(&8u16.to_le_bytes());
    body.extend_from_slice(&requested_protocols.to_le_bytes());

    let li = body.len() as u8;
    let mut tpdu = Vec::with_capacity(1 + body.len());
    tpdu.push(li);
    tpdu.extend_from_slice(&body);
    // X.224 CR fits well inside MAX_TPKT_LEN.
    wrap_tpkt(&tpdu).unwrap_or(tpdu)
}

/// Parse an X.224 Connection Confirm TPDU payload (inside TPKT).
pub fn parse_x224_connection_confirm(
    payload: &[u8],
) -> Result<SelectedProtocol, RemoteDesktopError> {
    if payload.len() < 7 {
        return Err(RemoteDesktopError::Protocol(
            "X.224 connection confirm is too short".into(),
        ));
    }
    match payload[1] {
        0x80 => {
            return Err(RemoteDesktopError::NegotiationFailed(
                "Server disconnected during RDP negotiation".into(),
            ));
        }
        0xD0 => {}
        other => {
            return Err(RemoteDesktopError::Protocol(format!(
                "expected X.224 Connection Confirm (0xD0), got 0x{other:02x}"
            )));
        }
    }
    let tail = &payload[7..];
    if tail.is_empty() {
        return Ok(SelectedProtocol::Rdp);
    }
    if tail.len() < 8 {
        return Err(RemoteDesktopError::Protocol(
            "truncated RDP negotiation response".into(),
        ));
    }
    let neg_type = tail[0];
    let _flags = tail[1];
    let len = u16::from_le_bytes([tail[2], tail[3]]);
    if len < 8 {
        return Err(RemoteDesktopError::Protocol(
            "invalid RDP negotiation response length".into(),
        ));
    }
    let val = u32::from_le_bytes([tail[4], tail[5], tail[6], tail[7]]);
    match neg_type {
        TYPE_RDP_NEG_RSP => match val {
            PROTOCOL_RDP => Ok(SelectedProtocol::Rdp),
            PROTOCOL_SSL => Ok(SelectedProtocol::Ssl),
            PROTOCOL_HYBRID => Ok(SelectedProtocol::Hybrid),
            other => Err(RemoteDesktopError::NegotiationFailed(format!(
                "Server selected unsupported RDP security protocol 0x{other:08x}"
            ))),
        },
        TYPE_RDP_NEG_FAILURE => Err(RemoteDesktopError::NegotiationFailed(neg_failure_message(
            val,
        ))),
        other => Err(RemoteDesktopError::Protocol(format!(
            "unexpected RDP negotiation message type 0x{other:02x}"
        ))),
    }
}

/// Cancel-safe incremental reader for TPKT and Fast-Path Output PDUs.
///
/// Safe inside `tokio::select!`: every `.await` is a single `read_buf` call appending into
/// `self.buf`, and bytes are only drained once a full frame is buffered.
#[derive(Default)]
pub struct PduReader {
    buf: Vec<u8>,
}

impl PduReader {
    pub fn new() -> Self {
        Self {
            buf: Vec::with_capacity(8192),
        }
    }

    fn try_parse(&mut self) -> Result<Option<IncomingPdu>, RemoteDesktopError> {
        if self.buf.is_empty() {
            return Ok(None);
        }
        let b0 = self.buf[0];
        if (b0 & 0x03) == 0x03 {
            if b0 != 0x03 {
                return Err(RemoteDesktopError::Protocol(format!(
                    "unsupported TPKT version byte 0x{b0:02x}"
                )));
            }
            if self.buf.len() < 4 {
                return Ok(None);
            }
            let total_len = usize::from(u16::from_be_bytes([self.buf[2], self.buf[3]]));
            if !(4..=MAX_TPKT_LEN).contains(&total_len) {
                return Err(RemoteDesktopError::Protocol(format!(
                    "invalid TPKT length {total_len}"
                )));
            }
            if self.buf.len() < total_len {
                return Ok(None);
            }
            let payload = self.buf[4..total_len].to_vec();
            self.buf.drain(..total_len);
            if self.buf.is_empty() && self.buf.capacity() > 65_536 {
                self.buf.shrink_to(8192);
            }
            Ok(Some(IncomingPdu::Tpkt(payload)))
        } else if (b0 & 0x03) == 0x00 {
            if self.buf.len() < 2 {
                return Ok(None);
            }
            let len1 = self.buf[1];
            let (total_len, hdr_bytes) = if (len1 & 0x80) != 0 {
                if self.buf.len() < 3 {
                    return Ok(None);
                }
                (
                    (usize::from(len1 & 0x7F) << 8) | usize::from(self.buf[2]),
                    3usize,
                )
            } else {
                (usize::from(len1), 2usize)
            };
            if total_len < hdr_bytes || total_len > MAX_FASTPATH_LEN {
                return Err(RemoteDesktopError::Protocol(format!(
                    "invalid Fast-Path PDU length {total_len}"
                )));
            }
            if self.buf.len() < total_len {
                return Ok(None);
            }
            let payload = self.buf[hdr_bytes..total_len].to_vec();
            self.buf.drain(..total_len);
            if self.buf.is_empty() && self.buf.capacity() > 65_536 {
                self.buf.shrink_to(8192);
            }
            Ok(Some(IncomingPdu::FastPath {
                header: b0,
                payload,
            }))
        } else {
            Err(RemoteDesktopError::Protocol(format!(
                "invalid RDP frame header byte 0x{b0:02x}"
            )))
        }
    }

    /// Read the next complete TPKT or Fast-Path PDU in a cancel-safe manner.
    pub async fn next_pdu<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
    ) -> Result<IncomingPdu, RemoteDesktopError> {
        loop {
            if let Some(pdu) = self.try_parse()? {
                return Ok(pdu);
            }
            if self.buf.capacity() - self.buf.len() < 4096 {
                self.buf.reserve(4096);
            }
            let n = reader
                .read_buf(&mut self.buf)
                .await
                .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;
            if n == 0 {
                return Err(RemoteDesktopError::Io("unexpected EOF".into()));
            }
        }
    }
}

/// Read one TPKT or Fast-Path Output PDU, strictly bounded to prevent oversized allocations.
pub async fn read_pdu<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<IncomingPdu, RemoteDesktopError> {
    let b0 = reader
        .read_u8()
        .await
        .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;

    if (b0 & 0x03) == 0x03 {
        if b0 != 0x03 {
            return Err(RemoteDesktopError::Protocol(format!(
                "unsupported TPKT version byte 0x{b0:02x}"
            )));
        }
        let mut hdr = [0u8; 3];
        reader
            .read_exact(&mut hdr)
            .await
            .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;
        let total_len = usize::from(u16::from_be_bytes([hdr[1], hdr[2]]));
        if !(4..=MAX_TPKT_LEN).contains(&total_len) {
            return Err(RemoteDesktopError::Protocol(format!(
                "invalid TPKT length {total_len}"
            )));
        }
        let mut payload = vec![0u8; total_len - 4];
        reader
            .read_exact(&mut payload)
            .await
            .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;
        Ok(IncomingPdu::Tpkt(payload))
    } else if (b0 & 0x03) == 0x00 {
        let len1 = reader
            .read_u8()
            .await
            .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;
        let (total_len, hdr_bytes) = if (len1 & 0x80) != 0 {
            let len2 = reader
                .read_u8()
                .await
                .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;
            ((usize::from(len1 & 0x7F) << 8) | usize::from(len2), 3usize)
        } else {
            (usize::from(len1), 2usize)
        };
        if total_len < hdr_bytes || total_len > MAX_FASTPATH_LEN {
            return Err(RemoteDesktopError::Protocol(format!(
                "invalid Fast-Path PDU length {total_len}"
            )));
        }
        let mut payload = vec![0u8; total_len - hdr_bytes];
        reader
            .read_exact(&mut payload)
            .await
            .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;
        Ok(IncomingPdu::FastPath {
            header: b0,
            payload,
        })
    } else {
        Err(RemoteDesktopError::Protocol(format!(
            "invalid RDP frame header byte 0x{b0:02x}"
        )))
    }
}

// ---------------------------------------------------------------------------
// BER / MCS / GCC helpers
// ---------------------------------------------------------------------------

fn ber_push_len(out: &mut Vec<u8>, len: usize) {
    if len <= 0x7F {
        out.push(len as u8);
    } else if len <= 0xFF {
        out.push(0x81);
        out.push(len as u8);
    } else {
        out.push(0x82);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    }
}

fn ber_read_len(buf: &[u8], pos: &mut usize) -> Result<usize, RemoteDesktopError> {
    if *pos >= buf.len() {
        return Err(RemoteDesktopError::Protocol("truncated BER length".into()));
    }
    let b = buf[*pos];
    *pos += 1;
    if b & 0x80 == 0 {
        Ok(usize::from(b))
    } else {
        let count = usize::from(b & 0x7F);
        if count == 0 || count > 4 || pos.checked_add(count).is_none_or(|end| end > buf.len()) {
            return Err(RemoteDesktopError::Protocol("invalid BER length".into()));
        }
        let mut val = 0usize;
        for _ in 0..count {
            val = (val << 8) | usize::from(buf[*pos]);
            *pos += 1;
        }
        Ok(val)
    }
}

fn ber_integer(val: u32) -> Vec<u8> {
    let bytes = if val <= 0x7F {
        vec![val as u8]
    } else if val <= 0x7FFF {
        vec![(val >> 8) as u8, val as u8]
    } else if val <= 0x7F_FFFF {
        vec![(val >> 16) as u8, (val >> 8) as u8, val as u8]
    } else {
        vec![
            0,
            (val >> 24) as u8,
            (val >> 16) as u8,
            (val >> 8) as u8,
            val as u8,
        ]
    };
    let mut out = Vec::with_capacity(2 + bytes.len());
    out.push(0x02);
    out.push(bytes.len() as u8);
    out.extend_from_slice(&bytes);
    out
}

fn ber_octet_string(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + bytes.len());
    out.push(0x04);
    ber_push_len(&mut out, bytes.len());
    out.extend_from_slice(bytes);
    out
}

fn ber_domain_params(params: [u32; 8]) -> Vec<u8> {
    let mut inner = Vec::new();
    for v in params {
        inner.extend_from_slice(&ber_integer(v));
    }
    let mut out = Vec::with_capacity(4 + inner.len());
    out.push(0x30);
    ber_push_len(&mut out, inner.len());
    out.extend_from_slice(&inner);
    out
}

fn push_utf16le_fixed(out: &mut Vec<u8>, s: &str, byte_len: usize) {
    let start = out.len();
    for u in s.encode_utf16() {
        if out.len() - start + 2 > byte_len.saturating_sub(2) {
            break;
        }
        out.extend_from_slice(&u.to_le_bytes());
    }
    out.resize(start + byte_len, 0);
}

fn push_gcc_block(out: &mut Vec<u8>, tag: u16, body: &[u8]) {
    let total = 4 + body.len();
    out.extend_from_slice(&tag.to_le_bytes());
    out.extend_from_slice(&(total as u16).to_le_bytes());
    out.extend_from_slice(body);
}

fn push_per_len(out: &mut Vec<u8>, len: usize) {
    if len <= 0x7F {
        out.push(len as u8);
    } else {
        out.push(0x80 | ((len >> 8) as u8 & 0x3F));
        out.push((len & 0xFF) as u8);
    }
}

/// Build GCC Conference Create Request + MCS Connect-Initial (T.124 / T.125) with explicit
/// `serverSelectedProtocol` (`CS_CORE[208..212]`) and Static Virtual Channels (`CS_NET`).
pub fn encode_mcs_connect_initial_with_channels(
    width: u16,
    height: u16,
    selected_protocol_bits: u32,
    channels: &[([u8; 8], u32)],
) -> Vec<u8> {
    encode_mcs_connect_initial_with_channels_and_gfx(
        width,
        height,
        selected_protocol_bits,
        channels,
        false,
    )
}

/// Build GCC Conference Create Request + MCS Connect-Initial with optional `MS-RDPEGFX`
/// early capability flags (`SUPPORT_DYNVC_GFX_PROTOCOL | VALID_CONNECTION_TYPE` and LAN type).
pub fn encode_mcs_connect_initial_with_channels_and_gfx(
    width: u16,
    height: u16,
    selected_protocol_bits: u32,
    channels: &[([u8; 8], u32)],
    gfx: bool,
) -> Vec<u8> {
    // Client Core Data (CS_CORE, 212 bytes body -> 216 bytes with header)
    let mut core = Vec::with_capacity(212);
    core.extend_from_slice(&0x0008_0004u32.to_le_bytes()); // [0..4] version RDP 5.0+
    core.extend_from_slice(&width.to_le_bytes()); // [4..6] desktopWidth
    core.extend_from_slice(&height.to_le_bytes()); // [6..8] desktopHeight
    core.extend_from_slice(&0xCA01u16.to_le_bytes()); // [8..10] colorDepth: RNS_UD_COLOR_8BPP
    core.extend_from_slice(&0xAA03u16.to_le_bytes()); // [10..12] SASSequence
    core.extend_from_slice(&0x0409u32.to_le_bytes()); // [12..16] keyboardLayout: US English
    core.extend_from_slice(&2600u32.to_le_bytes()); // [16..20] clientBuild
    push_utf16le_fixed(&mut core, "NekoTerm", 32); // [20..52] clientName
    core.extend_from_slice(&4u32.to_le_bytes()); // [52..56] keyboardType: IBM enhanced 101/102
    core.extend_from_slice(&0u32.to_le_bytes()); // [56..60] keyboardSubType
    core.extend_from_slice(&12u32.to_le_bytes()); // [60..64] keyboardFunctionKey
    core.extend_from_slice(&[0u8; 64]); // [64..128] imeFileName
    core.extend_from_slice(&0xCA01u16.to_le_bytes()); // [128..130] postBeta2ColorDepth
    core.extend_from_slice(&1u16.to_le_bytes()); // [130..132] clientProductId
    core.extend_from_slice(&0u32.to_le_bytes()); // [132..136] serialNumber
    core.extend_from_slice(&24u16.to_le_bytes()); // [136..138] highColorDepth: 24bpp
    // MS-RDPEGFX §1.5 requires 32bpp negotiation (RNS_UD_32BPP_SUPPORT | RNS_UD_CS_WANT_32BPP_SESSION).
    // Outside GFX, keep 24bpp so servers use classic interleaved RLE rather than RDP 6.0 planar.
    let (supported_color_depths, early_caps): (u16, u16) = if gfx {
        // ERRINFO (0x0001) | WANT_32BPP_SESSION (0x0002) | VALID_CONNECTION_TYPE (0x0020) |
        // SUPPORT_DYNVC_GFX_PROTOCOL (0x0100)
        (0x000F, 0x0001 | 0x0002 | 0x0020 | 0x0100)
    } else {
        (0x0007, 0x0001)
    };
    core.extend_from_slice(&supported_color_depths.to_le_bytes()); // [138..140] supportedColorDepths
    core.extend_from_slice(&early_caps.to_le_bytes()); // [140..142] earlyCapabilityFlags
    core.extend_from_slice(&[0u8; 64]); // [142..206] clientDigProductId
    core.push(if gfx { 0x06 } else { 0 }); // [206] connectionType: LAN (0x06) when GFX is on
    core.push(0); // [207] pad1octet
    core.extend_from_slice(&selected_protocol_bits.to_le_bytes()); // [208..212] serverSelectedProtocol

    let mut sec = Vec::with_capacity(8);
    sec.extend_from_slice(&0u32.to_le_bytes()); // encryptionMethods (Enhanced Security = 0)
    sec.extend_from_slice(&0u32.to_le_bytes()); // extEncryptionMethods

    let chan_slice = &channels[..channels.len().min(31)];
    let mut net = Vec::with_capacity(4 + chan_slice.len() * 12);
    net.extend_from_slice(&(chan_slice.len() as u32).to_le_bytes());
    for (name, options) in chan_slice {
        net.extend_from_slice(name);
        net.extend_from_slice(&options.to_le_bytes());
    }

    let mut cluster = Vec::with_capacity(8);
    cluster.extend_from_slice(&0x0000_000Du32.to_le_bytes());
    cluster.extend_from_slice(&0u32.to_le_bytes());

    let mut user_data = Vec::new();
    push_gcc_block(&mut user_data, CS_CORE, &core);
    push_gcc_block(&mut user_data, CS_SECURITY, &sec);
    push_gcc_block(&mut user_data, CS_CLUSTER, &cluster);
    push_gcc_block(&mut user_data, CS_NET, &net);

    // GCC Conference Create Request header (T.124 PER)
    let mut gcc = Vec::with_capacity(32 + user_data.len());
    gcc.extend_from_slice(&[0x00, 0x05, 0x00, 0x14, 0x7C, 0x00, 0x01]);
    let gcc_body_len = 14 + user_data.len();
    push_per_len(&mut gcc, gcc_body_len);
    gcc.extend_from_slice(&[
        0x00, 0x08, 0x00, 0x10, 0x00, 0x01, 0xC0, 0x00, b'D', b'u', b'c', b'a',
    ]);
    push_per_len(&mut gcc, user_data.len());
    gcc.extend_from_slice(&user_data);

    // MCS Connect-Initial
    let mut body = Vec::new();
    body.extend_from_slice(&ber_octet_string(&[1])); // callingDomainSelector
    body.extend_from_slice(&ber_octet_string(&[1])); // calledDomainSelector
    body.extend_from_slice(&[0x01, 0x01, 0xFF]); // upwardFlag = true
    body.extend_from_slice(&ber_domain_params([34, 2, 0, 1, 0, 1, 65535, 2])); // target
    body.extend_from_slice(&ber_domain_params([1, 1, 1, 1, 0, 1, 1056, 2])); // minimum
    body.extend_from_slice(&ber_domain_params([65535, 64535, 65535, 1, 0, 1, 65535, 2])); // maximum
    body.extend_from_slice(&ber_octet_string(&gcc));

    let mut mcs = Vec::with_capacity(6 + body.len());
    mcs.extend_from_slice(&MCS_CONNECT_INITIAL_TAG.to_be_bytes());
    ber_push_len(&mut mcs, body.len());
    mcs.extend_from_slice(&body);
    mcs
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McsConnectInfo {
    pub io_channel: u16,
    pub encryption_method: u32,
    pub encryption_level: u32,
    pub channel_ids: Vec<u16>,
}

fn ber_skip_tlv(buf: &[u8], pos: &mut usize, expected_tag: u8) -> Result<(), RemoteDesktopError> {
    if *pos >= buf.len() || buf[*pos] != expected_tag {
        return Err(RemoteDesktopError::Protocol(format!(
            "unexpected BER tag in MCS Connect-Response (expected 0x{expected_tag:02x})"
        )));
    }
    *pos += 1;
    let len = ber_read_len(buf, pos)?;
    let end = pos
        .checked_add(len)
        .filter(|&e| e <= buf.len())
        .ok_or_else(|| {
            RemoteDesktopError::Protocol("truncated BER TLV in MCS Connect-Response".into())
        })?;
    *pos = end;
    Ok(())
}

/// Decode X.224 Data TPDU + MCS Connect-Response + GCC Server blocks (`SC_CORE`, `SC_SECURITY`, `SC_NET`).
pub fn decode_mcs_connect_response(
    tpkt_payload: &[u8],
) -> Result<McsConnectInfo, RemoteDesktopError> {
    if tpkt_payload.len() < 7 || tpkt_payload[1] != 0xF0 {
        return Err(RemoteDesktopError::Protocol(
            "expected X.224 Data TPDU for MCS Connect-Response".into(),
        ));
    }
    let mcs = &tpkt_payload[3..];
    if mcs.len() < 4 || u16::from_be_bytes([mcs[0], mcs[1]]) != MCS_CONNECT_RESPONSE_TAG {
        return Err(RemoteDesktopError::Protocol(
            "expected MCS Connect-Response".into(),
        ));
    }
    let mut pos = 2;
    let body_len = ber_read_len(mcs, &mut pos)?;
    if pos.checked_add(body_len).is_none_or(|e| e > mcs.len()) {
        return Err(RemoteDesktopError::Protocol(
            "truncated MCS Connect-Response body".into(),
        ));
    }
    // result (ENUMERATED 0x0A)
    if pos.checked_add(3).is_none_or(|e| e > mcs.len()) || mcs[pos] != 0x0A {
        return Err(RemoteDesktopError::Protocol(
            "missing MCS Connect-Response result".into(),
        ));
    }
    pos += 1;
    let res_len = ber_read_len(mcs, &mut pos)?;
    let res_end = pos
        .checked_add(res_len)
        .filter(|&e| res_len > 0 && e <= mcs.len())
        .ok_or_else(|| {
            RemoteDesktopError::Protocol("invalid MCS Connect-Response result".into())
        })?;
    if mcs[pos] != 0 {
        return Err(RemoteDesktopError::NegotiationFailed(format!(
            "MCS Connect-Response rejected connection (result {})",
            mcs[pos]
        )));
    }
    pos = res_end;
    // calledConnectId (INTEGER 0x02) + domainParameters (SEQUENCE 0x30)
    ber_skip_tlv(mcs, &mut pos, 0x02)?;
    ber_skip_tlv(mcs, &mut pos, 0x30)?;
    // userData (OCTET STRING 0x04)
    if pos >= mcs.len() || mcs[pos] != 0x04 {
        return Err(RemoteDesktopError::Protocol(
            "missing MCS Connect-Response userData".into(),
        ));
    }
    pos += 1;
    let ud_len = ber_read_len(mcs, &mut pos)?;
    let ud_end = pos
        .checked_add(ud_len)
        .filter(|&e| e <= mcs.len())
        .ok_or_else(|| {
            RemoteDesktopError::Protocol("truncated MCS Connect-Response userData".into())
        })?;
    let gcc = &mcs[pos..ud_end];

    // Locate "McDn" marker followed by PER length and server GCC blocks.
    let mcdn = gcc
        .windows(4)
        .position(|w| w == b"McDn")
        .ok_or_else(|| RemoteDesktopError::Protocol("missing GCC McDn server block".into()))?;
    let mut gpos = mcdn + 4;
    if gpos >= gcc.len() {
        return Err(RemoteDesktopError::Protocol(
            "truncated GCC McDn length".into(),
        ));
    }
    let blocks_len = if (gcc[gpos] & 0x80) != 0 {
        if gpos.checked_add(1).is_none_or(|p| p >= gcc.len()) {
            return Err(RemoteDesktopError::Protocol(
                "truncated GCC McDn length".into(),
            ));
        }
        let l = (usize::from(gcc[gpos] & 0x3F) << 8) | usize::from(gcc[gpos + 1]);
        gpos += 2;
        l
    } else {
        let l = usize::from(gcc[gpos]);
        gpos += 1;
        l
    };
    let end = gpos.saturating_add(blocks_len).min(gcc.len());
    let mut info = McsConnectInfo {
        io_channel: 1003,
        encryption_method: 0,
        encryption_level: 0,
        channel_ids: Vec::new(),
    };

    while gpos.checked_add(4).is_some_and(|p| p <= end) {
        let btype = u16::from_le_bytes([gcc[gpos], gcc[gpos + 1]]);
        let blen = usize::from(u16::from_le_bytes([gcc[gpos + 2], gcc[gpos + 3]]));
        let block_end = gpos
            .checked_add(blen)
            .filter(|&e| blen >= 4 && e <= end)
            .ok_or_else(|| {
                RemoteDesktopError::Protocol("invalid GCC server data block length".into())
            })?;
        let body = &gcc[gpos + 4..block_end];
        match btype {
            SC_CORE => {
                let _ = body;
            }
            SC_SECURITY if body.len() >= 8 => {
                info.encryption_method = u32::from_le_bytes([body[0], body[1], body[2], body[3]]);
                info.encryption_level = u32::from_le_bytes([body[4], body[5], body[6], body[7]]);
            }
            SC_NET if body.len() >= 4 => {
                info.io_channel = u16::from_le_bytes([body[0], body[1]]);
                let chan_count = usize::from(u16::from_le_bytes([body[2], body[3]])).min(31);
                info.channel_ids.clear();
                let mut cpos = 4usize;
                for _ in 0..chan_count {
                    if cpos + 2 > body.len() {
                        break;
                    }
                    info.channel_ids
                        .push(u16::from_le_bytes([body[cpos], body[cpos + 1]]));
                    cpos += 2;
                }
            }
            _ => {}
        }
        gpos = block_end;
    }

    Ok(info)
}

fn encode_mcs_erect_domain() -> Vec<u8> {
    vec![MCS_ERECT_DOMAIN, 0x01, 0x00, 0x01, 0x00]
}

fn encode_mcs_attach_user() -> Vec<u8> {
    vec![MCS_ATTACH_USER_REQ]
}

fn decode_mcs_attach_user_confirm(tpkt: &[u8]) -> Result<u16, RemoteDesktopError> {
    if tpkt.len() < 7 || tpkt[1] != 0xF0 {
        return Err(RemoteDesktopError::Protocol(
            "expected X.224 Data TPDU for AttachUserConfirm".into(),
        ));
    }
    let mcs = &tpkt[3..];
    if mcs.len() < 4 || mcs[0] != MCS_ATTACH_USER_CFM || mcs[1] != 0 {
        return Err(RemoteDesktopError::Protocol(
            "MCS AttachUserConfirm failed".into(),
        ));
    }
    u16::from_be_bytes([mcs[2], mcs[3]])
        .checked_add(1001)
        .ok_or_else(|| {
            RemoteDesktopError::Protocol("MCS AttachUserConfirm user ID overflow".into())
        })
}

fn encode_mcs_channel_join(user_id: u16, channel_id: u16) -> Vec<u8> {
    let init = user_id.saturating_sub(1001);
    vec![
        MCS_CHANNEL_JOIN_REQ,
        (init >> 8) as u8,
        init as u8,
        (channel_id >> 8) as u8,
        channel_id as u8,
    ]
}

fn decode_mcs_channel_join_confirm(tpkt: &[u8]) -> Result<u16, RemoteDesktopError> {
    if tpkt.len() < 9 || tpkt[1] != 0xF0 {
        return Err(RemoteDesktopError::Protocol(
            "expected X.224 Data TPDU for ChannelJoinConfirm".into(),
        ));
    }
    let mcs = &tpkt[3..];
    if mcs.len() < 6 || mcs[0] != MCS_CHANNEL_JOIN_CFM || mcs[1] != 0 {
        return Err(RemoteDesktopError::Protocol(
            "MCS ChannelJoinConfirm failed".into(),
        ));
    }
    if mcs.len() >= 8 {
        Ok(u16::from_be_bytes([mcs[6], mcs[7]]))
    } else {
        Ok(u16::from_be_bytes([mcs[4], mcs[5]]))
    }
}

fn encode_mcs_send_data_request(user_id: u16, channel_id: u16, payload: &[u8]) -> Vec<u8> {
    let init = user_id.saturating_sub(1001);
    let mut out = Vec::with_capacity(8 + payload.len());
    out.push(MCS_SEND_DATA_REQ);
    out.extend_from_slice(&init.to_be_bytes());
    out.extend_from_slice(&channel_id.to_be_bytes());
    out.push(0x70); // dataPriority = high, segmentation = begin | end
    push_per_len(&mut out, payload.len());
    out.extend_from_slice(payload);
    out
}

fn decode_mcs_send_data_indication(tpkt: &[u8]) -> Result<(u16, &[u8]), RemoteDesktopError> {
    if tpkt.len() < 11 || tpkt[1] != 0xF0 {
        return Err(RemoteDesktopError::Protocol(
            "expected X.224 Data TPDU for SendDataIndication".into(),
        ));
    }
    let mcs = &tpkt[3..];
    if mcs.len() < 7 || mcs[0] != MCS_SEND_DATA_IND {
        return Err(RemoteDesktopError::Protocol(
            "expected MCS SendDataIndication".into(),
        ));
    }
    let channel_id = u16::from_be_bytes([mcs[3], mcs[4]]);
    let mut pos = 6;
    let len = if (mcs[pos] & 0x80) != 0 {
        if pos.checked_add(1).is_none_or(|p| p >= mcs.len()) {
            return Err(RemoteDesktopError::Protocol(
                "truncated MCS SendDataIndication length".into(),
            ));
        }
        let l = (usize::from(mcs[pos] & 0x3F) << 8) | usize::from(mcs[pos + 1]);
        pos += 2;
        l
    } else {
        let l = usize::from(mcs[pos]);
        pos += 1;
        l
    };
    let end = pos
        .checked_add(len)
        .filter(|&e| e <= mcs.len())
        .ok_or_else(|| {
            RemoteDesktopError::Protocol("truncated MCS SendDataIndication payload".into())
        })?;
    Ok((channel_id, &mcs[pos..end]))
}

// ---------------------------------------------------------------------------
// Client Info / Capability Exchange / Fast-Path Input
// ---------------------------------------------------------------------------

fn utf16le_bytes(s: &str, max_chars: usize) -> Zeroizing<Vec<u8>> {
    let mut out = Zeroizing::new(Vec::new());
    let mut buf = Zeroizing::new([0u16; 2]);
    for c in s.chars().take(max_chars) {
        let slice = c.encode_utf16(&mut *buf);
        for u in slice {
            out.extend_from_slice(&u.to_le_bytes());
        }
    }
    out
}

/// Build Client Info PDU (`TS_SECURITY_HEADER` + `TS_INFO_PACKET` + `TS_EXTENDED_INFO_PACKET`),
/// defaulting to audio playback disabled (`INFO_NOAUDIOPLAYBACK`).
pub fn encode_client_info_pdu(
    domain: Option<&str>,
    username: Option<&str>,
    password: Option<&Zeroizing<String>>,
) -> Zeroizing<Vec<u8>> {
    encode_client_info_pdu_with_audio(domain, username, password, false)
}

/// Build Client Info PDU with explicit audio playback flag (`INFO_NOAUDIOPLAYBACK` is set when
/// `play_sound` is `false`).
pub fn encode_client_info_pdu_with_audio(
    domain: Option<&str>,
    username: Option<&str>,
    password: Option<&Zeroizing<String>>,
    play_sound: bool,
) -> Zeroizing<Vec<u8>> {
    let dom = utf16le_bytes(domain.unwrap_or(""), 128);
    let usr = utf16le_bytes(username.unwrap_or(""), 128);
    let pw = utf16le_bytes(password.map(|p| p.as_str()).unwrap_or(""), 128);

    // INFO_MOUSE | INFO_DISABLECTRLALTDEL | INFO_UNICODE | INFO_MAXIMIZESHELL is what xrdp calls
    // RDP_LOGON_NORMAL: it refuses the logon when any of the four is missing.
    let mut flags: u32 = 0x0000_0001 // INFO_MOUSE
        | 0x0000_0002 // INFO_DISABLECTRLALTDEL
        | 0x0000_0010 // INFO_UNICODE
        | 0x0000_0020 // INFO_MAXIMIZESHELL
        | 0x0000_0040 // INFO_LOGONNOTIFY
        | 0x0000_0100; // INFO_ENABLEWINDOWSKEY
    if !play_sound {
        flags |= 0x0008_0000; // INFO_NOAUDIOPLAYBACK
    }
    if !pw.is_empty() {
        flags |= 0x0000_0008; // INFO_AUTOLOGON
    }

    let mut pkt = Zeroizing::new(Vec::with_capacity(256 + dom.len() + usr.len() + pw.len()));
    // TS_SECURITY_HEADER (4 bytes)
    pkt.extend_from_slice(&u32::from(SEC_INFO_PKT).to_le_bytes());
    // TS_INFO_PACKET
    pkt.extend_from_slice(&0u32.to_le_bytes()); // CodePage
    pkt.extend_from_slice(&flags.to_le_bytes());
    pkt.extend_from_slice(&(dom.len() as u16).to_le_bytes());
    pkt.extend_from_slice(&(usr.len() as u16).to_le_bytes());
    pkt.extend_from_slice(&(pw.len() as u16).to_le_bytes());
    pkt.extend_from_slice(&0u16.to_le_bytes()); // cbAlternateShell
    pkt.extend_from_slice(&0u16.to_le_bytes()); // cbWorkingDir

    pkt.extend_from_slice(&dom);
    pkt.extend_from_slice(&[0, 0]);
    pkt.extend_from_slice(&usr);
    pkt.extend_from_slice(&[0, 0]);
    pkt.extend_from_slice(&pw);
    pkt.extend_from_slice(&[0, 0]);
    pkt.extend_from_slice(&[0, 0]); // AlternateShell null
    pkt.extend_from_slice(&[0, 0]); // WorkingDir null

    // TS_EXTENDED_INFO_PACKET (MS-RDPBCGR §2.2.1.11.1.1.1, 192 bytes)
    pkt.extend_from_slice(&2u16.to_le_bytes()); // clientAddressFamily: AF_INET
    pkt.extend_from_slice(&2u16.to_le_bytes()); // cbClientAddress (mandatory null terminator)
    pkt.extend_from_slice(&[0, 0]); // clientAddress
    pkt.extend_from_slice(&2u16.to_le_bytes()); // cbClientDir (mandatory null terminator)
    pkt.extend_from_slice(&[0, 0]); // clientDir
    pkt.extend_from_slice(&[0u8; 172]); // clientTimeZone
    pkt.extend_from_slice(&0u32.to_le_bytes()); // clientSessionId
    pkt.extend_from_slice(&0u32.to_le_bytes()); // performanceFlags
    pkt.extend_from_slice(&0u16.to_le_bytes()); // cbAutoReconnectCookie
    pkt
}

fn push_cap(out: &mut Vec<u8>, cap_type: u16, body: &[u8]) {
    out.extend_from_slice(&cap_type.to_le_bytes());
    out.extend_from_slice(&((4 + body.len()) as u16).to_le_bytes());
    out.extend_from_slice(body);
}

fn encode_confirm_active_pdu(
    share_id: u32,
    user_id: u16,
    width: u16,
    height: u16,
    gfx: bool,
) -> Vec<u8> {
    let mut caps = Vec::new();
    let mut cap_count = 0u16;

    // 1. General (0x0001)
    let mut gen_cap = [0u8; 20];
    gen_cap[0..2].copy_from_slice(&1u16.to_le_bytes()); // osMajorType: Windows
    gen_cap[2..4].copy_from_slice(&3u16.to_le_bytes()); // osMinorType: Windows NT
    gen_cap[4..6].copy_from_slice(&0x0200u16.to_le_bytes()); // protocolVersion
    // extraFlags at body offset 10 (MS-RDPBCGR §2.2.7.1.1):
    // FASTPATH_OUTPUT_SUPPORTED (0x0001) | LONG_CREDENTIALS_SUPPORTED (0x0004) |
    // NO_BITMAP_COMPRESSION_HDR (0x0400). Auto-reconnect (0x0008) stays off.
    gen_cap[10..12].copy_from_slice(&0x0405u16.to_le_bytes());
    push_cap(&mut caps, 0x0001, &gen_cap);
    cap_count += 1;

    // 2. Bitmap (0x0002)
    let mut bmp = [0u8; 24];
    let preferred_bpp: u16 = if gfx { 32 } else { 24 };
    bmp[0..2].copy_from_slice(&preferred_bpp.to_le_bytes()); // preferredBitsPerPixel
    bmp[2..4].copy_from_slice(&1u16.to_le_bytes()); // receive1BitPerPixel
    bmp[4..6].copy_from_slice(&1u16.to_le_bytes()); // receive4BitsPerPixel
    bmp[6..8].copy_from_slice(&1u16.to_le_bytes()); // receive8BitsPerPixel
    bmp[8..10].copy_from_slice(&width.to_le_bytes());
    bmp[10..12].copy_from_slice(&height.to_le_bytes());
    bmp[14..16].copy_from_slice(&1u16.to_le_bytes()); // desktopResizeFlag
    bmp[16..18].copy_from_slice(&1u16.to_le_bytes()); // bitmapCompressionFlag
    bmp[19] = 1; // multipleRectangleSupport
    push_cap(&mut caps, 0x0002, &bmp);
    cap_count += 1;

    // 3. Order (0x0003) - zero orders (bitmap updates only)
    let mut ord = [0u8; 84];
    ord[20..22].copy_from_slice(&1u16.to_le_bytes()); // desktopSaveXGranularity
    ord[22..24].copy_from_slice(&20u16.to_le_bytes()); // desktopSaveYGranularity
    ord[26..28].copy_from_slice(&1u16.to_le_bytes()); // maximumOrderLevel
    ord[30..32].copy_from_slice(&0x002Au16.to_le_bytes()); // orderFlags
    push_cap(&mut caps, 0x0003, &ord);
    cap_count += 1;

    // 4. Input (0x000D)
    let mut inp = [0u8; 84];
    // INPUT_FLAG_SCANCODES | INPUT_FLAG_UNICODE | FASTPATH_INPUT2
    inp[0..2].copy_from_slice(&(0x0021u16 | INPUT_FLAG_UNICODE).to_le_bytes());
    inp[4..8].copy_from_slice(&0x0409u32.to_le_bytes()); // keyboardLayout
    inp[8..12].copy_from_slice(&4u32.to_le_bytes()); // keyboardType
    inp[16..20].copy_from_slice(&12u32.to_le_bytes()); // keyboardFunctionKey
    push_cap(&mut caps, 0x000D, &inp);
    cap_count += 1;

    // 5. Sound (0x000C)
    push_cap(&mut caps, 0x000C, &[0u8; 4]);
    cap_count += 1;

    // 6. Control (0x0005)
    let mut ctl = [0u8; 8];
    ctl[4..6].copy_from_slice(&2u16.to_le_bytes());
    ctl[6..8].copy_from_slice(&2u16.to_le_bytes());
    push_cap(&mut caps, 0x0005, &ctl);
    cap_count += 1;

    // 7. Window Activation (0x0007)
    push_cap(&mut caps, 0x0007, &[0u8; 8]);
    cap_count += 1;

    // 8. Pointer (0x0008)
    let mut ptr = [0u8; 6];
    ptr[0..2].copy_from_slice(&1u16.to_le_bytes()); // colorPointerFlag
    ptr[2..4].copy_from_slice(&20u16.to_le_bytes());
    ptr[4..6].copy_from_slice(&20u16.to_le_bytes());
    push_cap(&mut caps, 0x0008, &ptr);
    cap_count += 1;

    // 9. Share (0x0009)
    push_cap(&mut caps, 0x0009, &[0u8; 4]);
    cap_count += 1;

    // 10. Font (0x000E)
    push_cap(&mut caps, 0x000E, &[1, 0, 0, 0]);
    cap_count += 1;

    // 11. Virtual Channel (0x0014)
    push_cap(&mut caps, 0x0014, &[0u8; 4]);
    cap_count += 1;

    // 12. Multifragment Update (0x001A, MS-RDPBCGR §2.2.7.2.6)
    push_cap(
        &mut caps,
        0x001A,
        &(MAX_FASTPATH_REASSEMBLY_LEN as u32).to_le_bytes(),
    );
    cap_count += 1;

    let src_desc = b"RDP\0";
    let mut pdu = Vec::with_capacity(24 + src_desc.len() + caps.len());
    // Share Control Header (6 bytes)
    // 16 bytes up to the source descriptor, then numberCapabilities and pad2Octets (4).
    let total_len = (20 + src_desc.len() + caps.len()) as u16;
    pdu.extend_from_slice(&total_len.to_le_bytes());
    pdu.extend_from_slice(&(PDUTYPE_CONFIRMACTIVEPDU | 0x0010).to_le_bytes()); // version 1
    pdu.extend_from_slice(&user_id.to_le_bytes());

    pdu.extend_from_slice(&share_id.to_le_bytes());
    pdu.extend_from_slice(&0x03EAu16.to_le_bytes()); // originatorId = 1002
    pdu.extend_from_slice(&(src_desc.len() as u16).to_le_bytes());
    pdu.extend_from_slice(&((4 + caps.len()) as u16).to_le_bytes());
    pdu.extend_from_slice(src_desc);
    pdu.extend_from_slice(&cap_count.to_le_bytes());
    pdu.extend_from_slice(&0u16.to_le_bytes()); // pad2Octets
    pdu.extend_from_slice(&caps);
    pdu
}

fn encode_share_data_pdu(share_id: u32, user_id: u16, pdu_type2: u8, body: &[u8]) -> Vec<u8> {
    let total_len = (18 + body.len()) as u16;
    let mut out = Vec::with_capacity(usize::from(total_len));
    out.extend_from_slice(&total_len.to_le_bytes());
    out.extend_from_slice(&(PDUTYPE_DATAPDU | 0x0010).to_le_bytes());
    out.extend_from_slice(&user_id.to_le_bytes());
    out.extend_from_slice(&share_id.to_le_bytes());
    out.push(0); // pad1
    out.push(1); // streamId = STREAM_LOW
    out.extend_from_slice(&((body.len() + 4) as u16).to_le_bytes()); // uncompressedLength
    out.push(pdu_type2);
    out.push(0); // compressedType
    out.extend_from_slice(&0u16.to_le_bytes()); // compressedLength
    out.extend_from_slice(body);
    out
}

fn encode_synchronize_pdu(share_id: u32, user_id: u16) -> Vec<u8> {
    let mut b = [0u8; 4];
    b[0..2].copy_from_slice(&1u16.to_le_bytes()); // SYNCMSGTYPE_SYNC
    b[2..4].copy_from_slice(&1002u16.to_le_bytes());
    encode_share_data_pdu(share_id, user_id, PDUTYPE2_SYNCHRONIZE, &b)
}

fn encode_control_pdu(share_id: u32, user_id: u16, action: u16) -> Vec<u8> {
    let mut b = [0u8; 8];
    b[0..2].copy_from_slice(&action.to_le_bytes());
    encode_share_data_pdu(share_id, user_id, PDUTYPE2_CONTROL, &b)
}

/// A Refresh Rect PDU (MS-RDPBCGR 2.2.11.2) for the one pixel at (0,0) (the bounds are inclusive).
/// The server answers it with a bitmap update, even on a desktop that never changes: it is the
/// liveness question (`liveness`).
fn encode_refresh_rect_pdu(share_id: u32, user_id: u16) -> Vec<u8> {
    let mut b = [0u8; 12];
    b[0] = 1; // numberOfAreas, then three pad bytes and left, top, right, bottom (all 0)
    encode_share_data_pdu(share_id, user_id, PDUTYPE2_REFRESH_RECT, &b)
}

fn encode_font_list_pdu(share_id: u32, user_id: u16) -> Vec<u8> {
    let mut b = [0u8; 8];
    b[4..6].copy_from_slice(&0x0003u16.to_le_bytes()); // LISTFLAGS_FIRST | LAST
    b[6..8].copy_from_slice(&50u16.to_le_bytes()); // entrySize
    encode_share_data_pdu(share_id, user_id, PDUTYPE2_FONTLIST, &b)
}

/// Encode a Fast-Path Keyboard Scancode Input PDU (MS-RDPBCGR §2.2.8.1.2).
pub fn encode_fastpath_scancode(scancode: u8, extended: bool, down: bool) -> Vec<u8> {
    let mut flags = 0u8;
    if !down {
        flags |= FASTPATH_INPUT_KBDFLAGS_RELEASE;
    }
    if extended {
        flags |= FASTPATH_INPUT_KBDFLAGS_EXTENDED;
    }
    let event_hdr = (FASTPATH_INPUT_EVENT_SCANCODE << 5) | (flags & 0x1F);
    let fp_hdr = 1u8 << 2; // 1 event, action = 0 (FASTPATH_INPUT_ACTION_FASTPATH)
    vec![fp_hdr, 4, event_hdr, scancode]
}

/// Encode a Fast-Path Unicode Keyboard Input PDU (MS-RDPBCGR 2.2.8.1.2.2.2, TS_FP_UNICODE_KEYBOARD_EVENT)
/// for one UTF-16 code unit.
pub fn encode_fastpath_unicode(unit: u16, down: bool) -> Vec<u8> {
    let flags = if down {
        0
    } else {
        FASTPATH_INPUT_KBDFLAGS_RELEASE
    };
    let event_hdr = (FASTPATH_INPUT_EVENT_UNICODE << 5) | (flags & 0x1F);
    let fp_hdr = 1u8 << 2; // 1 event, action = 0 (FASTPATH_INPUT_ACTION_FASTPATH)
    let u = unit.to_le_bytes();
    vec![fp_hdr, 5, event_hdr, u[0], u[1]]
}

/// The character a key command stands for when it has no scancode: the view sends printable ASCII
/// as itself and any other character as `0x0100_0000 | code point` (the X11 Unicode keysym).
pub fn keysym_to_char(keysym: u32) -> Option<char> {
    let ch = match keysym {
        0x20..=0x7E => char::from_u32(keysym)?,
        0x0100_0020..=0x0110_FFFF => char::from_u32(keysym & 0x00FF_FFFF)?,
        _ => return None,
    };
    (!ch.is_control()).then_some(ch)
}

/// One Unicode key event per UTF-16 code unit of `ch` (two for a character outside the BMP).
pub fn encode_unicode_key(ch: char, down: bool) -> Vec<Vec<u8>> {
    let mut buf = [0u16; 2];
    ch.encode_utf16(&mut buf)
        .iter()
        .map(|&u| encode_fastpath_unicode(u, down))
        .collect()
}

/// What to do with one `RemoteDesktopCommand::Key`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyPlan {
    /// A key with a scancode: the server maps it with its own keyboard layout.
    Scancode { code: u8, extended: bool },
    /// A character without a scancode, sent as Unicode.
    Unicode(char),
    /// A character without a scancode and the server takes no Unicode input: it is not sent.
    Unsupported,
    /// Nothing to send.
    Ignore,
}

pub(crate) fn plan_key(scancode: u16, keysym: u32, server_unicode: bool) -> KeyPlan {
    if scancode != 0 {
        return KeyPlan::Scancode {
            code: (scancode & 0x00FF) as u8,
            extended: (scancode & 0xE000) != 0 || (scancode & 0x0100) != 0,
        };
    }
    match keysym_to_char(keysym) {
        Some(ch) if server_unicode => KeyPlan::Unicode(ch),
        Some(_) => KeyPlan::Unsupported,
        None => KeyPlan::Ignore,
    }
}

/// Encode a Fast-Path Mouse Pointer Input PDU (MS-RDPBCGR §2.2.8.1.2.2).
pub fn encode_fastpath_mouse(x: u16, y: u16, buttons: u8, prev_buttons: &mut u8) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let changed = buttons ^ *prev_buttons;

    // Handle left/right/middle button transitions individually or with movement.
    for (mask, flag) in [
        (0x01u8, PTRFLAGS_BUTTON1),
        (0x02u8, PTRFLAGS_BUTTON3), // RFB bit 1 = middle = RDP button 3
        (0x04u8, PTRFLAGS_BUTTON2), // RFB bit 2 = right = RDP button 2
    ] {
        if (changed & mask) != 0 {
            let mut pflags = flag;
            if (buttons & mask) != 0 {
                pflags |= PTRFLAGS_DOWN;
            }
            out.push(encode_fastpath_mouse_raw(pflags, x, y));
        }
    }

    // Wheel up/down (RFB bits 3 and 4).
    if (buttons & 0x08) != 0 {
        out.push(encode_fastpath_mouse_raw(
            PTRFLAGS_WHEEL | WHEEL_NOTCH_UP,
            x,
            y,
        ));
    }
    if (buttons & 0x10) != 0 {
        out.push(encode_fastpath_mouse_raw(
            PTRFLAGS_WHEEL | PTRFLAGS_WHEEL_NEGATIVE | WHEEL_NOTCH_DOWN,
            x,
            y,
        ));
    }

    // Horizontal wheel (RFB buttons 6 and 7): left is a negative notch, right a positive one.
    if (buttons & 0x20) != 0 {
        out.push(encode_fastpath_mouse_raw(
            PTRFLAGS_HWHEEL | PTRFLAGS_WHEEL_NEGATIVE | WHEEL_NOTCH_DOWN,
            x,
            y,
        ));
    }
    if (buttons & 0x40) != 0 {
        out.push(encode_fastpath_mouse_raw(
            PTRFLAGS_HWHEEL | WHEEL_NOTCH_UP,
            x,
            y,
        ));
    }

    if out.is_empty() {
        out.push(encode_fastpath_mouse_raw(PTRFLAGS_MOVE, x, y));
    }

    *prev_buttons = buttons & 0x07;
    out
}

fn encode_fastpath_mouse_raw(pointer_flags: u16, x: u16, y: u16) -> Vec<u8> {
    let fp_hdr = 1u8 << 2; // 1 event
    let ev_hdr = FASTPATH_INPUT_EVENT_MOUSE << 5;
    let mut pkt = Vec::with_capacity(9);
    pkt.push(fp_hdr);
    pkt.push(9);
    pkt.push(ev_hdr);
    pkt.extend_from_slice(&pointer_flags.to_le_bytes());
    pkt.extend_from_slice(&x.to_le_bytes());
    pkt.extend_from_slice(&y.to_le_bytes());
    pkt
}

// ---------------------------------------------------------------------------
// Bitmap Update & RLE Decompression (MS-RDPBCGR §2.2.9.1.1.3.1.2)
// ---------------------------------------------------------------------------

fn rle_read_pixel(
    src: &[u8],
    pos: &mut usize,
    bpp_bytes: usize,
) -> Result<[u8; 4], RemoteDesktopError> {
    let end = pos
        .checked_add(bpp_bytes)
        .filter(|&e| e <= src.len())
        .ok_or_else(|| RemoteDesktopError::Protocol("truncated RDP RLE pixel".into()))?;
    let px = match bpp_bytes {
        2 => {
            let v = u16::from_le_bytes([src[*pos], src[*pos + 1]]);
            let r = (((v >> 11) & 0x1F) * 255 / 31) as u8;
            let g = (((v >> 5) & 0x3F) * 255 / 63) as u8;
            let b = ((v & 0x1F) * 255 / 31) as u8;
            [b, g, r, 0xff]
        }
        3 => [src[*pos], src[*pos + 1], src[*pos + 2], 0xff],
        4 => [src[*pos], src[*pos + 1], src[*pos + 2], 0xff],
        _ => {
            return Err(RemoteDesktopError::Protocol(
                "unsupported RDP RLE color depth".into(),
            ));
        }
    };
    *pos = end;
    Ok(px)
}

fn rle_xor_px(a: [u8; 4], b: [u8; 4]) -> [u8; 4] {
    [a[0] ^ b[0], a[1] ^ b[1], a[2] ^ b[2], 0xff]
}

fn rle_decode_bgra(
    src: &[u8],
    width: usize,
    height: usize,
    bits_per_pixel: u16,
    has_cd_header: bool,
) -> Result<Vec<u8>, RemoteDesktopError> {
    let bpp_bytes = match bits_per_pixel {
        16 => 2usize,
        24 => 3usize,
        32 => {
            return Err(RemoteDesktopError::Protocol(
                "RDP 6.0 planar bitmaps (compressed 32 bpp) are not supported".into(),
            ));
        }
        other => {
            return Err(RemoteDesktopError::Protocol(format!(
                "unsupported RDP compressed bitmap bpp {other}"
            )));
        }
    };
    let mut pos = if has_cd_header {
        if src.len() < 8 {
            return Err(RemoteDesktopError::Protocol(
                "truncated RDP TS_CD_HEADER".into(),
            ));
        }
        8usize
    } else {
        0usize
    };

    let total_pixels = width
        .checked_mul(height)
        .ok_or_else(|| RemoteDesktopError::Protocol("bitmap pixel count overflow".into()))?;
    // Decode bottom-up into temp BGRA buffer of exact bounded size `total_pixels * 4`.
    let mut bottom_up = vec![0u8; total_pixels * 4];
    let mut px_idx = 0usize;
    let mut fg_pel = [0xffu8, 0xff, 0xff, 0xff];
    let mut insert_fg = false;

    let read_u16_count = |buf: &[u8], p: &mut usize| -> Result<usize, RemoteDesktopError> {
        let end = p
            .checked_add(2)
            .filter(|&e| e <= buf.len())
            .ok_or_else(|| RemoteDesktopError::Protocol("truncated MEGA_MEGA run".into()))?;
        let c = usize::from(u16::from_le_bytes([buf[*p], buf[*p + 1]]));
        *p = end;
        Ok(c)
    };
    let read_u8_count = |buf: &[u8], p: &mut usize| -> Result<usize, RemoteDesktopError> {
        if *p >= buf.len() {
            return Err(RemoteDesktopError::Protocol("truncated run length".into()));
        }
        let c = usize::from(buf[*p]);
        *p += 1;
        Ok(c)
    };

    // `first`: the order being decoded started on the first scanline. The reference decides this
    // once per order (MS-RDPBCGR 3.1.9), not per pixel: such an order uses black as the row above
    // for its whole length, even where it runs past the first scanline.
    let prev_row_px = |buf: &[u8], idx: usize, first: bool| -> [u8; 4] {
        if first || idx < width {
            [0, 0, 0, 0xff]
        } else {
            let o = (idx - width) * 4;
            [buf[o], buf[o + 1], buf[o + 2], 0xff]
        }
    };

    let write_px =
        |buf: &mut [u8], idx: &mut usize, px: [u8; 4]| -> Result<(), RemoteDesktopError> {
            if *idx >= total_pixels {
                return Err(RemoteDesktopError::Protocol(
                    "RDP RLE stream exceeded bitmap bounds".into(),
                ));
            }
            let o = *idx * 4;
            buf[o..o + 4].copy_from_slice(&px);
            *idx += 1;
            Ok(())
        };

    // Consume FGBG mask bytes (one bit per pixel, `left` pixels in all): a set bit XORs the pixel
    // above with the foreground, a clear bit copies it.
    let fgbg_image = |src: &[u8],
                      pos: &mut usize,
                      mut left: usize,
                      fg_pel: [u8; 4],
                      first_line: bool,
                      buf: &mut [u8],
                      idx: &mut usize,
                      truncated: &str|
     -> Result<(), RemoteDesktopError> {
        while left > 0 && *idx < total_pixels {
            if *pos >= src.len() {
                return Err(RemoteDesktopError::Protocol(truncated.into()));
            }
            let mask = src[*pos];
            *pos += 1;
            let bits = left.min(8).min(total_pixels - *idx);
            for bit in 0..bits {
                let base = prev_row_px(buf, *idx, first_line);
                let px = if (mask & (1 << bit)) != 0 {
                    rle_xor_px(base, fg_pel)
                } else {
                    base
                };
                write_px(buf, idx, px)?;
            }
            left -= left.min(8);
        }
        Ok(())
    };

    let mut first_line = true;
    while pos < src.len() && px_idx < total_pixels {
        if first_line && px_idx >= width {
            // Leaving the first scanline also drops a pending foreground insert (as the reference).
            first_line = false;
            insert_fg = false;
        }
        let code = src[pos];
        pos += 1;

        let mut next_insert_fg = false;
        match code {
            // MEGA_MEGA orders (0xF0..=0xFE)
            0xF0 => {
                // MEGA_MEGA_BG_RUN
                let count = read_u16_count(src, &mut pos)?;
                for i in 0..count {
                    let base = prev_row_px(&bottom_up, px_idx, first_line);
                    let px = if i == 0 && insert_fg {
                        rle_xor_px(base, fg_pel)
                    } else {
                        base
                    };
                    write_px(&mut bottom_up, &mut px_idx, px)?;
                }
                next_insert_fg = true;
            }
            0xF1 => {
                // MEGA_MEGA_FG_RUN
                let count = read_u16_count(src, &mut pos)?;
                for _ in 0..count {
                    let px = rle_xor_px(prev_row_px(&bottom_up, px_idx, first_line), fg_pel);
                    write_px(&mut bottom_up, &mut px_idx, px)?;
                }
            }
            0xF2 | 0xF7 => {
                // MEGA_MEGA_FGBG_IMAGE (0xF2) / MEGA_MEGA_SET_FGBG_IMAGE (0xF7)
                let count = read_u16_count(src, &mut pos)?;
                if code == 0xF7 {
                    fg_pel = rle_read_pixel(src, &mut pos, bpp_bytes)?;
                }
                let mut left = count;
                while left > 0 {
                    if pos >= src.len() {
                        return Err(RemoteDesktopError::Protocol("truncated FGBG mask".into()));
                    }
                    let mask = src[pos];
                    pos += 1;
                    let bits = left.min(8);
                    for bit in 0..bits {
                        let base = prev_row_px(&bottom_up, px_idx, first_line);
                        let px = if (mask & (1 << bit)) != 0 {
                            rle_xor_px(base, fg_pel)
                        } else {
                            base
                        };
                        write_px(&mut bottom_up, &mut px_idx, px)?;
                    }
                    left -= bits;
                }
            }
            0xF3 => {
                // MEGA_MEGA_COLOR_RUN
                let count = read_u16_count(src, &mut pos)?;
                let px = rle_read_pixel(src, &mut pos, bpp_bytes)?;
                for _ in 0..count {
                    write_px(&mut bottom_up, &mut px_idx, px)?;
                }
            }
            0xF4 => {
                // MEGA_MEGA_COLOR_IMAGE
                let count = read_u16_count(src, &mut pos)?;
                for _ in 0..count {
                    let px = rle_read_pixel(src, &mut pos, bpp_bytes)?;
                    write_px(&mut bottom_up, &mut px_idx, px)?;
                }
            }
            0xF6 => {
                // MEGA_MEGA_SET_FG_RUN
                let count = read_u16_count(src, &mut pos)?;
                fg_pel = rle_read_pixel(src, &mut pos, bpp_bytes)?;
                for _ in 0..count {
                    let px = rle_xor_px(prev_row_px(&bottom_up, px_idx, first_line), fg_pel);
                    write_px(&mut bottom_up, &mut px_idx, px)?;
                }
            }
            0xF8 => {
                // MEGA_MEGA_DITHERED_RUN
                let count = read_u16_count(src, &mut pos)?;
                let a = rle_read_pixel(src, &mut pos, bpp_bytes)?;
                let b = rle_read_pixel(src, &mut pos, bpp_bytes)?;
                for _ in 0..count {
                    write_px(&mut bottom_up, &mut px_idx, a)?;
                    write_px(&mut bottom_up, &mut px_idx, b)?;
                }
            }
            0xF9 => {
                // SPECIAL_FGBG_1
                let mask = 0x03u8;
                for bit in 0..8 {
                    let base = prev_row_px(&bottom_up, px_idx, first_line);
                    let px = if (mask & (1 << bit)) != 0 {
                        rle_xor_px(base, fg_pel)
                    } else {
                        base
                    };
                    write_px(&mut bottom_up, &mut px_idx, px)?;
                }
            }
            0xFA => {
                // SPECIAL_FGBG_2
                let mask = 0x05u8;
                for bit in 0..8 {
                    let base = prev_row_px(&bottom_up, px_idx, first_line);
                    let px = if (mask & (1 << bit)) != 0 {
                        rle_xor_px(base, fg_pel)
                    } else {
                        base
                    };
                    write_px(&mut bottom_up, &mut px_idx, px)?;
                }
            }
            0xFD => {
                // WHITE
                write_px(&mut bottom_up, &mut px_idx, [0xff, 0xff, 0xff, 0xff])?;
            }
            0xFE => {
                // BLACK
                write_px(&mut bottom_up, &mut px_idx, [0x00, 0x00, 0x00, 0xff])?;
            }
            _ => {
                // Regular / Lite orders
                let top3 = code >> 5;
                if top3 <= 4 {
                    let mut count = usize::from(code & 0x1F);
                    if count == 0 {
                        count = read_u8_count(src, &mut pos)? + 32;
                    } else if top3 == 2 {
                        // REGULAR_FGBG_IMAGE encodes length in multiples of 8 (or +1).
                        count *= 8;
                    }
                    match top3 {
                        0 => {
                            // REGULAR_BG_RUN
                            for i in 0..count {
                                let base = prev_row_px(&bottom_up, px_idx, first_line);
                                let px = if i == 0 && insert_fg {
                                    rle_xor_px(base, fg_pel)
                                } else {
                                    base
                                };
                                write_px(&mut bottom_up, &mut px_idx, px)?;
                            }
                            next_insert_fg = true;
                        }
                        1 => {
                            // REGULAR_FG_RUN
                            for _ in 0..count {
                                let px =
                                    rle_xor_px(prev_row_px(&bottom_up, px_idx, first_line), fg_pel);
                                write_px(&mut bottom_up, &mut px_idx, px)?;
                            }
                        }
                        2 => {
                            // REGULAR_FGBG_IMAGE
                            let left = if (code & 0x1F) == 0 {
                                // MEGA_FGBG_IMAGE: 1 byte + 1
                                count - 32 + 1
                            } else {
                                count
                            };
                            fgbg_image(
                                src,
                                &mut pos,
                                left,
                                fg_pel,
                                first_line,
                                &mut bottom_up,
                                &mut px_idx,
                                "truncated FGBG mask",
                            )?;
                        }
                        3 => {
                            // REGULAR_COLOR_RUN
                            let px = rle_read_pixel(src, &mut pos, bpp_bytes)?;
                            for _ in 0..count {
                                write_px(&mut bottom_up, &mut px_idx, px)?;
                            }
                        }
                        4 => {
                            // REGULAR_COLOR_IMAGE
                            for _ in 0..count {
                                let px = rle_read_pixel(src, &mut pos, bpp_bytes)?;
                                write_px(&mut bottom_up, &mut px_idx, px)?;
                            }
                        }
                        _ => unreachable!(),
                    }
                } else {
                    let top4 = code >> 4;
                    let low4 = usize::from(code & 0x0F);
                    match top4 {
                        0xC => {
                            // LITE_SET_FG_FG_RUN
                            let count = if low4 == 0 {
                                read_u8_count(src, &mut pos)? + 16
                            } else {
                                low4
                            };
                            fg_pel = rle_read_pixel(src, &mut pos, bpp_bytes)?;
                            for _ in 0..count {
                                let px =
                                    rle_xor_px(prev_row_px(&bottom_up, px_idx, first_line), fg_pel);
                                write_px(&mut bottom_up, &mut px_idx, px)?;
                            }
                        }
                        0xD => {
                            // LITE_SET_FG_FGBG_IMAGE
                            let left = if low4 == 0 {
                                read_u8_count(src, &mut pos)? + 1
                            } else {
                                low4 * 8
                            };
                            fg_pel = rle_read_pixel(src, &mut pos, bpp_bytes)?;
                            fgbg_image(
                                src,
                                &mut pos,
                                left,
                                fg_pel,
                                first_line,
                                &mut bottom_up,
                                &mut px_idx,
                                "truncated lite FGBG mask",
                            )?;
                        }
                        0xE => {
                            // LITE_DITHERED_RUN
                            let count = if low4 == 0 {
                                read_u8_count(src, &mut pos)? + 16
                            } else {
                                low4
                            };
                            let a = rle_read_pixel(src, &mut pos, bpp_bytes)?;
                            let b = rle_read_pixel(src, &mut pos, bpp_bytes)?;
                            for _ in 0..count {
                                write_px(&mut bottom_up, &mut px_idx, a)?;
                                write_px(&mut bottom_up, &mut px_idx, b)?;
                            }
                        }
                        _ => {
                            return Err(RemoteDesktopError::Protocol(format!(
                                "unsupported RDP RLE order 0x{code:02x}"
                            )));
                        }
                    }
                }
            }
        }
        insert_fg = next_insert_fg;
    }

    // Flip bottom-up rows to top-down BGRA.
    let row_bytes = width * 4;
    let mut top_down = vec![0u8; total_pixels * 4];
    for y in 0..height {
        let src_row = (height - 1 - y) * row_bytes;
        let dst_row = y * row_bytes;
        top_down[dst_row..dst_row + row_bytes]
            .copy_from_slice(&bottom_up[src_row..src_row + row_bytes]);
    }
    Ok(top_down)
}

fn uncompressed_to_bgra(
    src: &[u8],
    width: usize,
    height: usize,
    bits_per_pixel: u16,
) -> Result<Vec<u8>, RemoteDesktopError> {
    let bpp_bytes = match bits_per_pixel {
        16 => 2usize,
        24 => 3usize,
        32 => 4usize,
        other => {
            return Err(RemoteDesktopError::Protocol(format!(
                "unsupported RDP uncompressed bitmap bpp {other}"
            )));
        }
    };
    let expected = width
        .checked_mul(height)
        .and_then(|p| p.checked_mul(bpp_bytes))
        .ok_or_else(|| RemoteDesktopError::Protocol("bitmap byte count overflow".into()))?;
    if src.len() < expected {
        return Err(RemoteDesktopError::Protocol(format!(
            "short RDP bitmap buffer: expected {expected} bytes, got {}",
            src.len()
        )));
    }
    let mut out = vec![0u8; width * height * 4];
    let src_stride = width * bpp_bytes;
    let dst_stride = width * 4;
    for y in 0..height {
        // Uncompressed RDP bitmaps are bottom-up.
        let s_off = (height - 1 - y) * src_stride;
        let d_off = y * dst_stride;
        let s_row = &src[s_off..s_off + src_stride];
        let d_row = &mut out[d_off..d_off + dst_stride];
        match bpp_bytes {
            2 => {
                for x in 0..width {
                    let v = u16::from_le_bytes([s_row[x * 2], s_row[x * 2 + 1]]);
                    let r = (((v >> 11) & 0x1F) * 255 / 31) as u8;
                    let g = (((v >> 5) & 0x3F) * 255 / 63) as u8;
                    let b = ((v & 0x1F) * 255 / 31) as u8;
                    let p = &mut d_row[x * 4..x * 4 + 4];
                    p[0] = b;
                    p[1] = g;
                    p[2] = r;
                    p[3] = 0xff;
                }
            }
            3 => {
                for x in 0..width {
                    let p = &mut d_row[x * 4..x * 4 + 4];
                    p[0] = s_row[x * 3];
                    p[1] = s_row[x * 3 + 1];
                    p[2] = s_row[x * 3 + 2];
                    p[3] = 0xff;
                }
            }
            4 => {
                for x in 0..width {
                    let p = &mut d_row[x * 4..x * 4 + 4];
                    p[0] = s_row[x * 4];
                    p[1] = s_row[x * 4 + 1];
                    p[2] = s_row[x * 4 + 2];
                    p[3] = 0xff;
                }
            }
            _ => unreachable!(),
        }
    }
    Ok(out)
}

/// Decode a `TS_UPDATE_BITMAP_DATA` payload (shared by Fast-Path and Slow-Path) into `fb`.
///
/// Refuses compressed 32bpp (RDP 6.0 planar) bitmaps for classic non-GFX sessions; use
/// [`apply_bitmap_update_with_planar`] with `allow_planar = true` when 32bpp was negotiated.
pub fn apply_bitmap_update(
    data: &[u8],
    fb: &Arc<Mutex<Framebuffer>>,
) -> Result<Option<DirtyRect>, RemoteDesktopError> {
    apply_bitmap_update_with_planar(data, fb, false)
}

/// Decode a `TS_UPDATE_BITMAP_DATA` payload (shared by Fast-Path and Slow-Path) into `fb`,
/// optionally allowing RDP 6.0 planar compressed 32bpp bitmaps (`allow_planar = true`).
pub fn apply_bitmap_update_with_planar(
    data: &[u8],
    fb: &Arc<Mutex<Framebuffer>>,
    allow_planar: bool,
) -> Result<Option<DirtyRect>, RemoteDesktopError> {
    if data.len() < 2 {
        return Err(RemoteDesktopError::Protocol(
            "truncated RDP bitmap update".into(),
        ));
    }
    let count = usize::from(u16::from_le_bytes([data[0], data[1]]));
    if count > MAX_BITMAP_RECTS {
        return Err(RemoteDesktopError::Protocol(format!(
            "RDP bitmap rectangle count {count} exceeds limit"
        )));
    }
    let mut pos = 2usize;
    let mut dirty: Option<DirtyRect> = None;
    let mut total_decoded_pixels = 0usize;

    for _ in 0..count {
        let hdr_end = pos
            .checked_add(18)
            .filter(|&e| e <= data.len())
            .ok_or_else(|| {
                RemoteDesktopError::Protocol("truncated TS_BITMAP_DATA header".into())
            })?;
        let left = u16::from_le_bytes([data[pos], data[pos + 1]]);
        let top = u16::from_le_bytes([data[pos + 2], data[pos + 3]]);
        let right = u16::from_le_bytes([data[pos + 4], data[pos + 5]]);
        let bottom = u16::from_le_bytes([data[pos + 6], data[pos + 7]]);
        let width = u16::from_le_bytes([data[pos + 8], data[pos + 9]]);
        let height = u16::from_le_bytes([data[pos + 10], data[pos + 11]]);
        let bpp = u16::from_le_bytes([data[pos + 12], data[pos + 13]]);
        let flags = u16::from_le_bytes([data[pos + 14], data[pos + 15]]);
        let length = usize::from(u16::from_le_bytes([data[pos + 16], data[pos + 17]]));
        pos = hdr_end;

        let payload_end = pos
            .checked_add(length)
            .filter(|&e| e <= data.len())
            .ok_or_else(|| {
                RemoteDesktopError::Protocol("truncated TS_BITMAP_DATA payload".into())
            })?;
        let pixels_raw = &data[pos..payload_end];
        pos = payload_end;

        let rect_w_u32 = u32::from(right)
            .checked_sub(u32::from(left))
            .and_then(|d| d.checked_add(1))
            .ok_or_else(|| {
                RemoteDesktopError::Protocol("invalid RDP bitmap horizontal bounds".into())
            })?;
        let rect_h_u32 = u32::from(bottom)
            .checked_sub(u32::from(top))
            .and_then(|d| d.checked_add(1))
            .ok_or_else(|| {
                RemoteDesktopError::Protocol("invalid RDP bitmap vertical bounds".into())
            })?;
        let rect_w = u16::try_from(rect_w_u32).map_err(|_| {
            RemoteDesktopError::Protocol("RDP bitmap destination rect width exceeds u16".into())
        })?;
        let rect_h = u16::try_from(rect_h_u32).map_err(|_| {
            RemoteDesktopError::Protocol("RDP bitmap destination rect height exceeds u16".into())
        })?;

        validate_dimensions(width, height)?;
        if rect_w_u32 > u32::from(width)
            || u32::from(width) > rect_w_u32.saturating_add(16)
            || u32::from(height) != rect_h_u32
        {
            return Err(RemoteDesktopError::Protocol(
                "RDP bitmap source dimensions do not match destination rect".into(),
            ));
        }

        let rect = {
            let guard = fb.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.validate_rect(left, top, rect_w, rect_h)?
        };

        let rect_pixels = usize::from(width)
            .checked_mul(usize::from(height))
            .ok_or_else(|| RemoteDesktopError::Protocol("bitmap pixel count overflow".into()))?;
        total_decoded_pixels = total_decoded_pixels
            .checked_add(rect_pixels)
            .filter(|&p| p <= 2 * MAX_FB_PIXELS)
            .ok_or_else(|| {
                RemoteDesktopError::Protocol(
                    "RDP bitmap update exceeds cumulative pixel budget".into(),
                )
            })?;

        let decoded_full = if (flags & BITMAP_COMPRESSION) != 0 {
            if allow_planar && bpp == 32 {
                let payload = if (flags & NO_BITMAP_COMPRESSION_HDR) == 0 {
                    if pixels_raw.len() < 8 {
                        return Err(RemoteDesktopError::Protocol(
                            "truncated RDP 32bpp planar TS_CD_HEADER".into(),
                        ));
                    }
                    &pixels_raw[8..]
                } else {
                    pixels_raw
                };
                gfx::codec::decode_planar_standalone(payload, width, height)
                    .map_err(|e| RemoteDesktopError::Protocol(e.to_string()))?
            } else {
                rle_decode_bgra(
                    pixels_raw,
                    usize::from(width),
                    usize::from(height),
                    bpp,
                    (flags & NO_BITMAP_COMPRESSION_HDR) == 0,
                )?
            }
        } else {
            uncompressed_to_bgra(pixels_raw, usize::from(width), usize::from(height), bpp)?
        };

        // Crop if source bitmap width > rect_w (RDP scanlines can pad width to multiple of 4).
        let cropped = if rect_w == width && rect_h == height {
            decoded_full
        } else {
            let mut c = vec![0u8; usize::from(rect_w) * usize::from(rect_h) * 4];
            let dst_stride = usize::from(rect_w) * 4;
            let src_stride = usize::from(width) * 4;
            for y in 0..usize::from(rect_h) {
                let s = y * src_stride;
                let d = y * dst_stride;
                c[d..d + dst_stride].copy_from_slice(&decoded_full[s..s + dst_stride]);
            }
            c
        };

        {
            let mut guard = fb.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.write_bgra_rect(rect, &cropped)?;
        }
        dirty = Some(match dirty {
            Some(d) => d.union(rect),
            None => rect,
        });
    }

    Ok(dirty)
}

// ---------------------------------------------------------------------------
// TLS Verifier (SHA-256 fingerprint + self-signed / platform verifier)
// ---------------------------------------------------------------------------

struct RdpCertVerifier {
    host: String,
    port: u16,
    accept_self_signed: bool,
    callback: Option<CertVerifyCallback>,
    pins: Option<Arc<dyn CertPins>>,
    /// Set when a pinned certificate did not match: `(pinned, presented)`.
    changed: Arc<Mutex<Option<(String, String)>>>,
    /// Set when nothing was pinned yet: the pin is written after the handshake (`commit_first_use`).
    first_use: Arc<std::sync::atomic::AtomicBool>,
    /// Set when the pinned certificate matched: its fingerprint (PinStatus::Matched).
    matched: Arc<Mutex<Option<String>>>,
    /// Set when the stored pin could not be read: the reason (RemoteDesktopError::PinUnreadable).
    unreadable: Arc<Mutex<Option<String>>>,
    /// Set when the system verifier refused the certificate (`RemoteDesktopError::CertRejected`).
    untrusted: UntrustedSlot,
    platform: Option<Arc<dyn ServerCertVerifier>>,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl std::fmt::Debug for RdpCertVerifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RdpCertVerifier")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("accept_self_signed", &self.accept_self_signed)
            .field("has_callback", &self.callback.is_some())
            .finish()
    }
}

impl ServerCertVerifier for RdpCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let mut hasher = Sha256::new();
        hasher.update(end_entity.as_ref());
        let digest: [u8; 32] = hasher.finalize().into();
        let fingerprint = format!("SHA256:{}", STANDARD_NO_PAD.encode(digest));

        if let Some(cb) = &self.callback {
            let info = CertificateInfo {
                host: self.host.clone(),
                port: self.port,
                sha256: digest,
                fingerprint,
                der_len: end_entity.as_ref().len(),
            };
            cb(&info).map_err(rustls::Error::General)?;
            return Ok(ServerCertVerified::assertion());
        }

        if self.accept_self_signed {
            // Trust on first use. The pin is only READ here (from the snapshot taken before the
            // connection started): a changed certificate is refused inside the handshake, before
            // CredSSP, so no password is sent; a read that fails refuses too (never "nothing
            // pinned"). A first use is noted, and written after the handshake succeeded, when
            // the server has proved it holds the key (`commit_first_use`).
            let Some(pins) = &self.pins else {
                return Err(rustls::Error::General(
                    "accepting a self-signed TLS certificate needs a pin store".into(),
                ));
            };
            match pins.pinned(&self.host, self.port) {
                Err(e) => {
                    if let Ok(mut slot) = self.unreadable.lock() {
                        *slot = Some(e.clone());
                    }
                    return Err(rustls::Error::General(format!(
                        "cannot check the pinned TLS certificate: {e}"
                    )));
                }
                Ok(None) => self
                    .first_use
                    .store(true, std::sync::atomic::Ordering::SeqCst),
                Ok(Some(old)) if old == fingerprint => {
                    if let Ok(mut slot) = self.matched.lock() {
                        *slot = Some(fingerprint);
                    }
                }
                Ok(Some(old)) => {
                    if let Ok(mut slot) = self.changed.lock() {
                        *slot = Some((old, fingerprint));
                    }
                    return Err(rustls::Error::General(
                        "the TLS certificate differs from the pinned one".into(),
                    ));
                }
            }
            return Ok(ServerCertVerified::assertion());
        }

        if let Some(platform) = &self.platform {
            let verdict = platform.verify_server_cert(
                end_entity,
                intermediates,
                server_name,
                ocsp_response,
                now,
            );
            if let Err(e) = &verdict
                && let Ok(mut slot) = self.untrusted.lock()
            {
                *slot = Some((fingerprint, cert_fault_of(e), e.to_string()));
            }
            verdict
        } else {
            Err(rustls::Error::General(
                "the TLS certificate is not trusted by the system; accept self-signed certificates in the bookmark to pin it instead".into(),
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

type ChangedSlot = Arc<Mutex<Option<(String, String)>>>;
/// The certificate the system verifier refused: its fingerprint, why in kind, and the library's text.
type UntrustedSlot = Arc<Mutex<Option<(String, CertFault, String)>>>;

/// What a failed system verification says about the certificate, by the error's type (never its text).
pub(crate) fn cert_fault_of(e: &rustls::Error) -> CertFault {
    use rustls::CertificateError as C;
    match e {
        rustls::Error::InvalidCertificate(c) => match c {
            C::UnknownIssuer => CertFault::NotTrusted,
            // webpki's "a CA certificate used as the server's own" (a self-made one) reaches rustls only
            // as an opaque error; its Debug names it.
            C::Other(o) if format!("{o:?}").contains("CaUsedAsEndEntity") => CertFault::NotTrusted,
            C::Expired
            | C::ExpiredContext { .. }
            | C::NotValidYet
            | C::NotValidYetContext { .. } => CertFault::Expired,
            C::NotValidForName | C::NotValidForNameContext { .. } => CertFault::WrongName,
            C::Revoked => CertFault::Revoked,
            _ => CertFault::Invalid,
        },
        _ => CertFault::Invalid,
    }
}
type NoteSlot = Arc<Mutex<Option<String>>>;

/// What the TLS handshake leaves behind for the pin logic.
pub(super) struct PinState {
    pub(super) changed: ChangedSlot,
    pub(super) first_use: Arc<std::sync::atomic::AtomicBool>,
    pub(super) matched: NoteSlot,
    pub(super) unreadable: NoteSlot,
    pub(super) untrusted: UntrustedSlot,
}

/// `SHA256:<base64-no-pad>` of a certificate's DER bytes.
fn fingerprint_of(der: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(der);
    let digest: [u8; 32] = hasher.finalize().into();
    format!("SHA256:{}", STANDARD_NO_PAD.encode(digest))
}

/// After a successful handshake with nothing pinned before: pin the leaf the server proved it
/// holds, before any credential is sent.
async fn commit_first_use(
    pins: &Arc<dyn CertPins>,
    host: &str,
    port: u16,
    leaf: &[u8],
) -> Result<PinStatus, RemoteDesktopError> {
    let fingerprint = fingerprint_of(leaf);
    let (p, h, fp) = (Arc::clone(pins), host.to_string(), fingerprint.clone());
    // One atomic compare-and-set in the store, on the blocking pool (it is a SQLite write).
    let res = tokio::task::spawn_blocking(move || p.pin_if_absent(&h, port, &fp)).await;
    match res {
        Ok(Ok(PinOutcome::Pinned)) => Ok(PinStatus::FirstUse(fingerprint)),
        // Another connection pinned this very certificate first: it matches.
        Ok(Ok(PinOutcome::Existing(old))) if old == fingerprint => Ok(PinStatus::Matched(old)),
        // Another connection pinned a different certificate first: same as a changed one.
        Ok(Ok(PinOutcome::Existing(old))) => Err(RemoteDesktopError::CertChanged {
            old,
            new: fingerprint,
        }),
        Ok(Err(e)) => Err(RemoteDesktopError::PinUnreadable(format!(
            "cannot pin the TLS certificate: {e}"
        ))),
        Err(_) => Err(RemoteDesktopError::PinUnreadable(
            "cannot pin the TLS certificate".into(),
        )),
    }
}

/// [`settle_pin`], then tell the UI what it found (`RemoteDesktopEvent::CertPin`) at once, so the
/// report does not depend on anything after the handshake succeeding.
pub(super) async fn settle_and_report(
    state: &PinState,
    pins: &Arc<dyn CertPins>,
    host: &str,
    port: u16,
    ev_tx: &mpsc::Sender<RemoteDesktopEvent>,
    leaf: impl FnOnce() -> Option<Vec<u8>>,
) -> Result<(), RemoteDesktopError> {
    if let Some(status) = settle_pin(state, pins, host, port, leaf).await? {
        let _ = ev_tx.send(RemoteDesktopEvent::CertPin(status)).await;
    }
    Ok(())
}

pub(super) fn build_tls_connector(
    config: &RemoteDesktopConfig,
) -> Result<(tokio_rustls::TlsConnector, PinState), RemoteDesktopError> {
    // Accepting a self-signed certificate means "accept the pinned one": without a pin store
    // there is nothing to pin, and that must never turn into "accept any certificate". A
    // verifier callback is the explicit replacement: it alone decides.
    if config.tls_accept_self_signed && config.cert_verifier.is_none() && config.cert_pins.is_none()
    {
        return Err(RemoteDesktopError::InvalidConfig(
            "accepting a self-signed certificate needs the certificate pin store, which is not available"
                .into(),
        ));
    }
    let provider = Arc::new(crate::tls_crypto_provider());
    let platform = if !config.tls_accept_self_signed && config.cert_verifier.is_none() {
        rustls_platform_verifier::Verifier::new(Arc::clone(&provider))
            .ok()
            .map(|v| Arc::new(v) as Arc<dyn ServerCertVerifier>)
    } else {
        None
    };
    let changed: ChangedSlot = Arc::new(Mutex::new(None));
    let first_use = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let matched: NoteSlot = Arc::new(Mutex::new(None));
    let unreadable: NoteSlot = Arc::new(Mutex::new(None));
    let untrusted: UntrustedSlot = Arc::new(Mutex::new(None));
    let verifier = Arc::new(RdpCertVerifier {
        host: config.host.clone(),
        port: config.port,
        accept_self_signed: config.tls_accept_self_signed,
        callback: config.cert_verifier.clone(),
        pins: config.cert_pins.clone(),
        changed: Arc::clone(&changed),
        first_use: Arc::clone(&first_use),
        matched: Arc::clone(&matched),
        unreadable: Arc::clone(&unreadable),
        untrusted: Arc::clone(&untrusted),
        platform,
        provider: Arc::clone(&provider),
    });
    let tls_cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| RemoteDesktopError::Io(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    Ok((
        tokio_rustls::TlsConnector::from(Arc::new(tls_cfg)),
        PinState {
            changed,
            first_use,
            matched,
            unreadable,
            untrusted,
        },
    ))
}

/// The error for a failed TLS handshake: a certificate that no longer matches its pin is named
/// as such (it needs a different answer from the user than any other TLS failure).
pub(super) fn tls_failure(
    err: &std::io::Error,
    changed: &ChangedSlot,
    unreadable: &NoteSlot,
    untrusted: &UntrustedSlot,
) -> RemoteDesktopError {
    let seen = changed.lock().ok().and_then(|g| g.clone());
    if let Some((old, new)) = seen {
        return RemoteDesktopError::CertChanged { old, new };
    }
    match unreadable.lock().ok().and_then(|g| g.clone()) {
        Some(why) => RemoteDesktopError::PinUnreadable(why),
        None => match untrusted.lock().ok().and_then(|g| g.clone()) {
            Some((fingerprint, fault, why)) => RemoteDesktopError::CertRejected {
                fingerprint,
                fault,
                why,
            },
            None => RemoteDesktopError::TlsRejected(err.to_string()),
        },
    }
}

/// What the pin store said about the connection that just completed its TLS handshake, from what
/// the verifier noted. A first use is written now (before any credential is sent) and reports the
/// fingerprint that was pinned; leaf is asked for only then.
async fn settle_pin(
    state: &PinState,
    pins: &Arc<dyn CertPins>,
    host: &str,
    port: u16,
    leaf: impl FnOnce() -> Option<Vec<u8>>,
) -> Result<Option<PinStatus>, RemoteDesktopError> {
    if state.first_use.load(std::sync::atomic::Ordering::SeqCst) {
        let leaf = leaf().ok_or_else(|| {
            RemoteDesktopError::TlsRejected("Server presented no TLS certificate to pin".into())
        })?;
        return commit_first_use(pins, host, port, &leaf).await.map(Some);
    }
    let matched = state.matched.lock().ok().and_then(|g| g.clone());
    Ok(matched.map(PinStatus::Matched))
}

// ---------------------------------------------------------------------------
// Session State Machine
// ---------------------------------------------------------------------------

fn requested_protocols_for_mode(mode: RdpSecurityMode) -> u32 {
    match mode {
        RdpSecurityMode::Auto => PROTOCOL_HYBRID | PROTOCOL_SSL,
        RdpSecurityMode::NlaOnly => PROTOCOL_HYBRID,
        RdpSecurityMode::TlsOnly => PROTOCOL_SSL,
    }
}

pub(crate) async fn run_session(
    mut config: RemoteDesktopConfig,
    fb: Arc<Mutex<Framebuffer>>,
    cmd_rx: mpsc::Receiver<RemoteDesktopCommand>,
    ev_tx: mpsc::Sender<RemoteDesktopEvent>,
) -> Result<(), RemoteDesktopError> {
    let host = config.host.trim().to_string();
    let mut tcp = tokio::time::timeout(
        config.connect_timeout,
        TcpStream::connect((host.as_str(), config.port)),
    )
    .await
    .map_err(|_| RemoteDesktopError::TimedOut)?
    .map_err(|e| RemoteDesktopError::Connect(e.to_string()))?;
    let _ = tcp.set_nodelay(true);
    super::enable_tcp_keepalive(&tcp);

    let req_protocols = requested_protocols_for_mode(config.security_mode);

    // 1. X.224 Connection Request / Confirm + TLS upgrade + optional CredSSP/NLA
    let (tls_stream, selected_bits) = tokio::time::timeout(config.connect_timeout, async {
        let cr = encode_x224_connection_request(req_protocols, config.username.as_deref());
        tcp.write_all(&cr)
            .await
            .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;
        tcp.flush()
            .await
            .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;

        let cc_pdu = read_pdu(&mut tcp).await?;
        let IncomingPdu::Tpkt(cc_payload) = cc_pdu else {
            return Err(RemoteDesktopError::Protocol(
                "expected TPKT X.224 Connection Confirm".into(),
            ));
        };
        let selected = parse_x224_connection_confirm(&cc_payload)?;
        match (selected, config.security_mode) {
            (SelectedProtocol::Rdp, RdpSecurityMode::NlaOnly) => {
                return Err(RemoteDesktopError::NegotiationFailed(
                    "This server does not offer NLA (it chose standard RDP). Use Auto or TLS only."
                        .into(),
                ));
            }
            (SelectedProtocol::Rdp, _) => {
                return Err(RemoteDesktopError::NegotiationFailed(
                    "Server refused TLS encryption; plaintext RDP is not allowed.".into(),
                ));
            }
            (SelectedProtocol::Hybrid, RdpSecurityMode::TlsOnly) => {
                return Err(RemoteDesktopError::NegotiationFailed(
                    "Server requires CredSSP/NLA".into(),
                ));
            }
            (SelectedProtocol::Ssl, RdpSecurityMode::NlaOnly) => {
                return Err(RemoteDesktopError::NegotiationFailed(
                    "Server does not support CredSSP/NLA".into(),
                ));
            }
            _ => {}
        }

        // Validate credentials upfront when Hybrid (CredSSP/NLA) was negotiated.
        if selected == SelectedProtocol::Hybrid {
            let has_user = config
                .username
                .as_deref()
                .map(str::trim)
                .is_some_and(|u| !u.is_empty());
            if !has_user {
                return Err(RemoteDesktopError::AuthFailed(
                    "Username is required for CredSSP/NLA".into(),
                ));
            }
            let has_pw = config.password.as_ref().is_some_and(|p| !p.is_empty());
            if !has_pw {
                return Err(RemoteDesktopError::AuthRequired);
            }
        }

        let (connector, pin_state) = build_tls_connector(&config)?;
        let server_name = ServerName::try_from(config.host.trim().to_string())
            .map_err(|_| RemoteDesktopError::InvalidConfig("invalid TLS server name".into()))?;
        let mut tls_stream = connector.connect(server_name, tcp).await.map_err(|e| {
            tls_failure(
                &e,
                &pin_state.changed,
                &pin_state.unreadable,
                &pin_state.untrusted,
            )
        })?;

        // A first use: pin the leaf now that the handshake proved the server holds its key,
        // before CredSSP sends anything, and report what the pin store said at once: a wrong
        // password on the first try must not lose the news that the certificate was pinned.
        // A failure drops the connection.
        if config.cert_verifier.is_none()
            && let Some(pins) = &config.cert_pins
        {
            settle_and_report(
                &pin_state,
                pins,
                config.host.trim(),
                config.port,
                &ev_tx,
                || {
                    tls_stream
                        .get_ref()
                        .1
                        .peer_certificates()
                        .and_then(|certs| certs.first())
                        .map(|c| c.as_ref().to_vec())
                },
            )
            .await?;
        }
        let selected_bits = if selected == SelectedProtocol::Hybrid {
            let leaf_cert_der = tls_stream
                .get_ref()
                .1
                .peer_certificates()
                .and_then(|certs| certs.first())
                .map(|c| c.as_ref().to_vec())
                .ok_or_else(|| {
                    RemoteDesktopError::TlsRejected(
                        "Server presented no TLS certificate for CredSSP binding".into(),
                    )
                })?;
            let subject_pub_key = credssp::extract_subject_public_key(&leaf_cert_der)?;
            let username = config
                .username
                .as_deref()
                .map(str::trim)
                .filter(|u| !u.is_empty())
                .ok_or_else(|| {
                    RemoteDesktopError::AuthFailed("Username is required for CredSSP/NLA".into())
                })?;
            let pw = config
                .password
                .take()
                .filter(|p| !p.is_empty())
                .ok_or(RemoteDesktopError::AuthRequired)?;
            let res = credssp::run_credssp(
                &mut tls_stream,
                &leaf_cert_der,
                &subject_pub_key,
                config.domain.as_deref(),
                username,
                &pw,
            )
            .await;
            drop(pw);
            res?;
            PROTOCOL_HYBRID
        } else {
            PROTOCOL_SSL
        };

        Ok::<_, RemoteDesktopError>((tls_stream, selected_bits))
    })
    .await
    .map_err(|_| RemoteDesktopError::TimedOut)??;

    let (r, w) = tokio::io::split(tls_stream);
    run_after_transport_with_protocol(
        config,
        selected_bits,
        BufReader::new(r),
        w,
        fb,
        cmd_rx,
        ev_tx,
    )
    .await
}

/// Stateful Fast-Path Output fragment reassembler enforcing the 262,144-byte multifragment limit
/// advertised in capability `0x001A`.
#[derive(Debug, Default)]
pub(crate) struct FastPathReassembler {
    active_code: Option<u8>,
    buf: Vec<u8>,
    allow_planar: bool,
}

impl FastPathReassembler {
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn with_planar(allow_planar: bool) -> Self {
        Self {
            allow_planar,
            ..Self::default()
        }
    }

    pub(crate) fn reset(&mut self) {
        self.active_code = None;
        self.buf.clear();
    }

    pub(crate) fn process_payload(
        &mut self,
        payload: &[u8],
        fb: &Arc<Mutex<Framebuffer>>,
        ev_tx: &mpsc::Sender<RemoteDesktopEvent>,
    ) -> Result<(), RemoteDesktopError> {
        let mut pos = 0usize;
        while pos < payload.len() {
            let hdr = payload[pos];
            pos += 1;
            let update_code = hdr & 0x0F;
            let frag = (hdr >> 4) & 0x03;
            let compression = (hdr >> 6) & 0x03;
            if (compression & FASTPATH_OUTPUT_COMPRESSION_USED) != 0 {
                return Err(RemoteDesktopError::Protocol(
                    "MPPC-compressed Fast-Path RDP updates are not supported".into(),
                ));
            }
            let len_end = pos
                .checked_add(2)
                .filter(|&e| e <= payload.len())
                .ok_or_else(|| {
                    RemoteDesktopError::Protocol("truncated Fast-Path update length".into())
                })?;
            let ulen = usize::from(u16::from_le_bytes([payload[pos], payload[pos + 1]]));
            pos = len_end;
            let ubody_end = pos
                .checked_add(ulen)
                .filter(|&e| e <= payload.len())
                .ok_or_else(|| {
                    RemoteDesktopError::Protocol("truncated Fast-Path update payload".into())
                })?;
            let ubody = &payload[pos..ubody_end];
            pos = ubody_end;

            match frag {
                FASTPATH_FRAGMENT_SINGLE => {
                    if self.active_code.is_some() {
                        self.reset();
                        return Err(RemoteDesktopError::Protocol(
                            "Fast-Path SINGLE update received while fragment reassembly is active"
                                .into(),
                        ));
                    }
                    dispatch_fastpath_update(update_code, ubody, fb, ev_tx, self.allow_planar)?;
                }
                FASTPATH_FRAGMENT_FIRST => {
                    if self.active_code.is_some() {
                        self.reset();
                        return Err(RemoteDesktopError::Protocol(
                            "Fast-Path FIRST fragment received while reassembly is already active"
                                .into(),
                        ));
                    }
                    if ubody.len() > MAX_FASTPATH_REASSEMBLY_LEN {
                        return Err(RemoteDesktopError::Protocol(format!(
                            "Fast-Path fragment exceeds {MAX_FASTPATH_REASSEMBLY_LEN}-byte multifragment limit"
                        )));
                    }
                    self.active_code = Some(update_code);
                    self.buf.clear();
                    self.buf.extend_from_slice(ubody);
                }
                FASTPATH_FRAGMENT_NEXT => {
                    let Some(active) = self.active_code else {
                        return Err(RemoteDesktopError::Protocol(
                            "Fast-Path NEXT fragment without active FIRST fragment".into(),
                        ));
                    };
                    if active != update_code {
                        self.reset();
                        return Err(RemoteDesktopError::Protocol(
                            "Fast-Path NEXT fragment update code mismatch".into(),
                        ));
                    }
                    if self
                        .buf
                        .len()
                        .checked_add(ubody.len())
                        .is_none_or(|n| n > MAX_FASTPATH_REASSEMBLY_LEN)
                    {
                        self.reset();
                        return Err(RemoteDesktopError::Protocol(format!(
                            "Fast-Path reassembled update exceeds {MAX_FASTPATH_REASSEMBLY_LEN}-byte limit"
                        )));
                    }
                    self.buf.extend_from_slice(ubody);
                }
                FASTPATH_FRAGMENT_LAST => {
                    let Some(active) = self.active_code.take() else {
                        return Err(RemoteDesktopError::Protocol(
                            "Fast-Path LAST fragment without active FIRST fragment".into(),
                        ));
                    };
                    if active != update_code {
                        self.buf.clear();
                        return Err(RemoteDesktopError::Protocol(
                            "Fast-Path LAST fragment update code mismatch".into(),
                        ));
                    }
                    if self
                        .buf
                        .len()
                        .checked_add(ubody.len())
                        .is_none_or(|n| n > MAX_FASTPATH_REASSEMBLY_LEN)
                    {
                        self.buf.clear();
                        return Err(RemoteDesktopError::Protocol(format!(
                            "Fast-Path reassembled update exceeds {MAX_FASTPATH_REASSEMBLY_LEN}-byte limit"
                        )));
                    }
                    self.buf.extend_from_slice(ubody);
                    let complete = std::mem::take(&mut self.buf);
                    dispatch_fastpath_update(active, &complete, fb, ev_tx, self.allow_planar)?;
                }
                _ => unreachable!("2-bit fragment field"),
            }
        }
        Ok(())
    }
}

fn dispatch_fastpath_update(
    update_code: u8,
    ubody: &[u8],
    fb: &Arc<Mutex<Framebuffer>>,
    ev_tx: &mpsc::Sender<RemoteDesktopEvent>,
    allow_planar: bool,
) -> Result<(), RemoteDesktopError> {
    if update_code == FASTPATH_UPDATETYPE_BITMAP {
        // MS-RDPBCGR §2.2.9.1.2.1: TS_FP_UPDATE_BITMAP has 2-byte updateType (0x0001) + TS_UPDATE_BITMAP_DATA.
        let bmp_slice =
            if ubody.len() >= 4 && u16::from_le_bytes([ubody[0], ubody[1]]) == UPDATETYPE_BITMAP {
                &ubody[2..]
            } else {
                ubody
            };
        if let Some(dirty) = apply_bitmap_update_with_planar(bmp_slice, fb, allow_planar)? {
            send_frame_updated(ev_tx, dirty);
        }
    } else if update_code == FASTPATH_UPDATETYPE_SYNCHRONIZE {
        // No-op sync
    }
    Ok(())
}

/// What the client needs from the server's `DemandActivePDU`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DemandActive {
    share_id: u32,
    /// The server's desktop size, when its Bitmap capability set gave a valid one.
    dims: Option<(u16, u16)>,
    /// Its Input capability set has `INPUT_FLAG_UNICODE`: Unicode keyboard events are understood.
    unicode_input: bool,
    /// Its General capability set says it answers a Refresh Rect PDU (`refreshRectSupport`).
    refresh_rect: bool,
}

/// Parse a `DemandActivePDU`.
fn parse_demand_active(body: &[u8]) -> Option<DemandActive> {
    if body.len() < 10 {
        return None;
    }
    let total_len = usize::from(u16::from_le_bytes([body[0], body[1]]));
    let pdu_type_raw = u16::from_le_bytes([body[2], body[3]]);
    if total_len != body.len()
        || (pdu_type_raw & 0xFFF0) != 0x0010
        || (pdu_type_raw & 0x000F) != (PDUTYPE_DEMANDACTIVEPDU & 0x000F)
    {
        return None;
    }
    let share_id = u32::from_le_bytes([body[6], body[7], body[8], body[9]]);
    let mut dims = None;
    let mut unicode_input = false;
    let mut refresh_rect = false;

    if body.len() >= 18 {
        let src_desc_len = usize::from(u16::from_le_bytes([body[10], body[11]]));
        let combined_caps_len = usize::from(u16::from_le_bytes([body[12], body[13]]));
        let caps_hdr_start = 14usize.checked_add(src_desc_len);
        if let Some(start) = caps_hdr_start
            && start + 4 <= body.len()
        {
            let num_caps = usize::from(u16::from_le_bytes([body[start], body[start + 1]])).min(64);
            let mut cpos = start + 4;
            let caps_end = start.saturating_add(combined_caps_len).min(body.len());
            for _ in 0..num_caps {
                if cpos + 4 > caps_end {
                    break;
                }
                let cap_type = u16::from_le_bytes([body[cpos], body[cpos + 1]]);
                let cap_len = usize::from(u16::from_le_bytes([body[cpos + 2], body[cpos + 3]]));
                if cap_len < 4 || cpos + cap_len > caps_end {
                    break;
                }
                // TS_BITMAP_CAPABILITYSET (0x0002): desktopWidth at body[8..10], desktopHeight at [10..12]
                if cap_type == 0x0002 && cap_len >= 16 {
                    let cap_body = &body[cpos + 4..cpos + cap_len];
                    let w = u16::from_le_bytes([cap_body[8], cap_body[9]]);
                    let h = u16::from_le_bytes([cap_body[10], cap_body[11]]);
                    if validate_dimensions(w, h).is_ok() {
                        dims = Some((w, h));
                    }
                }
                // TS_GENERAL_CAPABILITYSET (0x0001): refreshRectSupport is the byte at body offset 18
                // (set by servers only; 20-byte body).
                if cap_type == 0x0001 && cap_len >= 4 + 19 {
                    refresh_rect = body[cpos + 4 + 18] != 0;
                }
                // TS_INPUT_CAPABILITYSET (0x000D): inputFlags is the first field of the body.
                if cap_type == 0x000D && cap_len >= 6 {
                    let flags = u16::from_le_bytes([body[cpos + 4], body[cpos + 5]]);
                    unicode_input = (flags & INPUT_FLAG_UNICODE) != 0;
                }
                cpos += cap_len;
            }
        }
    }

    Some(DemandActive {
        share_id,
        dims,
        unicode_input,
        refresh_rect,
    })
}

#[cfg(test)]
fn parse_demand_active_share_id(body: &[u8]) -> Option<u32> {
    parse_demand_active(body).map(|da| da.share_id)
}

struct HandshakeResult {
    user_id: u16,
    io_channel: u16,
    /// Whether the server takes Unicode keyboard events (`DemandActive::unicode_input`).
    unicode_input: bool,
    /// Whether the server answers a Refresh Rect PDU (`DemandActive::refresh_rect`).
    refresh_rect: bool,
    share_id: u32,
    cliprdr_channel: Option<u16>,
    drdynvc_channel: Option<u16>,
    rdpsnd_channel: Option<u16>,
    rdpdr_channel: Option<u16>,
    width: u16,
    height: u16,
}

async fn send_activation_sequence<W: AsyncWrite + Unpin>(
    writer: &mut W,
    user_id: u16,
    io_channel: u16,
    share_id: u32,
    width: u16,
    height: u16,
    gfx: bool,
) -> Result<(), RemoteDesktopError> {
    for pdu_bytes in [
        encode_confirm_active_pdu(share_id, user_id, width, height, gfx),
        encode_synchronize_pdu(share_id, user_id),
        encode_control_pdu(share_id, user_id, 4), // CTRLACTION_COOPERATE
        encode_control_pdu(share_id, user_id, 1), // CTRLACTION_REQUEST_CONTROL
        encode_font_list_pdu(share_id, user_id),
    ] {
        let mcs = encode_mcs_send_data_request(user_id, io_channel, &pdu_bytes);
        let tpkt = wrap_x224_data(&mcs)?;
        writer
            .write_all(&tpkt)
            .await
            .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;
    }
    writer
        .flush()
        .await
        .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;
    Ok(())
}

async fn write_svc_chunks<W: AsyncWrite + Unpin>(
    writer: &mut W,
    user_id: u16,
    channel_id: u16,
    chunks: &[Vec<u8>],
) -> Result<(), RemoteDesktopError> {
    if chunks.is_empty() {
        return Ok(());
    }
    for chunk in chunks {
        let mcs = encode_mcs_send_data_request(user_id, channel_id, chunk);
        let tpkt = wrap_x224_data(&mcs)?;
        writer
            .write_all(&tpkt)
            .await
            .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;
    }
    writer
        .flush()
        .await
        .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;
    Ok(())
}

#[cfg(test)]
fn validate_svc_channel_id(
    channel_id: u16,
    io_channel: u16,
    user_id: u16,
    other_svc: Option<u16>,
) -> Result<u16, RemoteDesktopError> {
    let assigned: &[u16] = match other_svc {
        Some(ref id) => std::slice::from_ref(id),
        None => &[],
    };
    validate_svc_channel_id_against(channel_id, io_channel, user_id, assigned)
}

fn validate_svc_channel_id_against(
    channel_id: u16,
    io_channel: u16,
    user_id: u16,
    assigned: &[u16],
) -> Result<u16, RemoteDesktopError> {
    if channel_id == 0
        || channel_id == io_channel
        || channel_id == user_id
        || assigned.contains(&channel_id)
    {
        return Err(RemoteDesktopError::Protocol(format!(
            "invalid or colliding SVC channel ID {channel_id} in SC_NET"
        )));
    }
    Ok(channel_id)
}

/// The static virtual channels the client asks for in CS_NET, and where each one sits.
#[derive(Debug, PartialEq, Eq)]
struct RequestedChannels {
    svcs: Vec<([u8; 8], u32)>,
    cliprdr_idx: Option<usize>,
    drdynvc_idx: Option<usize>,
    rdpsnd_idx: Option<usize>,
    rdpdr_idx: Option<usize>,
}

fn requested_channels(config: &RemoteDesktopConfig) -> RequestedChannels {
    let mut svcs: Vec<([u8; 8], u32)> = Vec::new();
    let mut cliprdr_idx = None;
    if config.clipboard_mode != RdpClipboardMode::Off {
        cliprdr_idx = Some(svcs.len());
        svcs.push((CLIPRDR_CHANNEL_NAME, CLIPRDR_CHANNEL_OPTIONS));
    }
    // Always asked for: whether the desktop follows the pane is the tab's Auto-resize toggle, decided
    // at run time (`RemoteDesktopCommand::RequestResize`), so a session opened with it off can still
    // turn it on.
    let drdynvc_idx = Some(svcs.len());
    svcs.push((DRDYNVC_CHANNEL_NAME, DRDYNVC_CHANNEL_OPTIONS));

    // Windows stays silent on `rdpsnd` unless `rdpdr` is also announced (MS-RDPEA §6 <1>).
    let (rdpsnd_idx, rdpdr_idx) = if config.audio.is_some() {
        let snd = Some(svcs.len());
        svcs.push((RDPSND_CHANNEL_NAME, RDPSND_CHANNEL_OPTIONS));
        let dr = Some(svcs.len());
        svcs.push((RDPDR_CHANNEL_NAME, RDPDR_CHANNEL_OPTIONS));
        (snd, dr)
    } else {
        (None, None)
    };

    RequestedChannels {
        svcs,
        cliprdr_idx,
        drdynvc_idx,
        rdpsnd_idx,
        rdpdr_idx,
    }
}

#[allow(clippy::too_many_arguments)]
async fn rdp_handshake<R, W>(
    config: &mut RemoteDesktopConfig,
    selected_protocol_bits: u32,
    pdu_reader: &mut PduReader,
    reader: &mut R,
    writer: &mut W,
    fb: &Arc<Mutex<Framebuffer>>,
    req_w: u16,
    req_h: u16,
) -> Result<HandshakeResult, RemoteDesktopError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    // Build requested Static Virtual Channels (CS_NET)
    let RequestedChannels {
        svcs: requested_svcs,
        cliprdr_idx,
        drdynvc_idx,
        rdpsnd_idx,
        rdpdr_idx,
    } = requested_channels(config);

    // 2. MCS Connect-Initial / Connect-Response
    let mcs_init = encode_mcs_connect_initial_with_channels_and_gfx(
        req_w,
        req_h,
        selected_protocol_bits,
        &requested_svcs,
        config.gfx,
    );
    let tpkt_init = wrap_x224_data(&mcs_init)?;
    writer
        .write_all(&tpkt_init)
        .await
        .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;
    writer
        .flush()
        .await
        .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;

    let IncomingPdu::Tpkt(resp_tpkt) = pdu_reader.next_pdu(reader).await? else {
        return Err(RemoteDesktopError::Protocol(
            "expected TPKT MCS Connect-Response".into(),
        ));
    };
    let mcs_info = decode_mcs_connect_response(&resp_tpkt)?;

    // 3. Erect Domain + Attach User + Channel Join (user + IO + every assigned SVC channel)
    let erect = wrap_x224_data(&encode_mcs_erect_domain())?;
    let attach = wrap_x224_data(&encode_mcs_attach_user())?;
    writer
        .write_all(&erect)
        .await
        .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;
    writer
        .write_all(&attach)
        .await
        .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;
    writer
        .flush()
        .await
        .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;

    let IncomingPdu::Tpkt(attach_cfm) = pdu_reader.next_pdu(reader).await? else {
        return Err(RemoteDesktopError::Protocol(
            "expected MCS AttachUserConfirm".into(),
        ));
    };
    let user_id = decode_mcs_attach_user_confirm(&attach_cfm)?;

    // Validate assigned SVC channel IDs against 0, io_channel, user_id, and collisions.
    let mut assigned_svcs = Vec::with_capacity(4);
    let cliprdr_channel = match cliprdr_idx.and_then(|i| mcs_info.channel_ids.get(i).copied()) {
        Some(id) => {
            let valid =
                validate_svc_channel_id_against(id, mcs_info.io_channel, user_id, &assigned_svcs)?;
            assigned_svcs.push(valid);
            Some(valid)
        }
        None => None,
    };
    // `drdynvc`, `rdpsnd`, and `rdpdr` are optional features: an unusable ID from the server
    // simply leaves that channel inactive rather than refusing the connection.
    let drdynvc_channel = drdynvc_idx
        .and_then(|i| mcs_info.channel_ids.get(i).copied())
        .and_then(|id| {
            validate_svc_channel_id_against(id, mcs_info.io_channel, user_id, &assigned_svcs).ok()
        });
    if let Some(id) = drdynvc_channel {
        assigned_svcs.push(id);
    }
    let rdpsnd_channel = rdpsnd_idx
        .and_then(|i| mcs_info.channel_ids.get(i).copied())
        .and_then(|id| {
            validate_svc_channel_id_against(id, mcs_info.io_channel, user_id, &assigned_svcs).ok()
        });
    if let Some(id) = rdpsnd_channel {
        assigned_svcs.push(id);
    }
    let rdpdr_channel = rdpdr_idx
        .and_then(|i| mcs_info.channel_ids.get(i).copied())
        .and_then(|id| {
            validate_svc_channel_id_against(id, mcs_info.io_channel, user_id, &assigned_svcs).ok()
        });

    let mut channels_to_join = Vec::with_capacity(2 + mcs_info.channel_ids.len());
    channels_to_join.push(user_id);
    channels_to_join.push(mcs_info.io_channel);
    for &svc_id in &mcs_info.channel_ids {
        if svc_id != 0 && !channels_to_join.contains(&svc_id) {
            channels_to_join.push(svc_id);
        }
    }

    for chan in channels_to_join {
        let join = wrap_x224_data(&encode_mcs_channel_join(user_id, chan))?;
        writer
            .write_all(&join)
            .await
            .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;
        writer
            .flush()
            .await
            .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;
        let IncomingPdu::Tpkt(join_cfm) = pdu_reader.next_pdu(reader).await? else {
            return Err(RemoteDesktopError::Protocol(
                "expected MCS ChannelJoinConfirm".into(),
            ));
        };
        let _joined = decode_mcs_channel_join_confirm(&join_cfm)?;
    }

    // 4. Client Info PDU (zeroize buffers; omit password / INFO_AUTOLOGON when Hybrid NLA was used)
    {
        let pw = if selected_protocol_bits == PROTOCOL_HYBRID {
            drop(config.password.take());
            None
        } else {
            config.password.take()
        };
        let info_pdu = encode_client_info_pdu_with_audio(
            config.domain.as_deref(),
            config.username.as_deref(),
            pw.as_ref(),
            config.audio.is_some(),
        );
        let mcs_data = Zeroizing::new(encode_mcs_send_data_request(
            user_id,
            mcs_info.io_channel,
            &info_pdu,
        ));
        let tpkt = Zeroizing::new(wrap_x224_data(&mcs_data)?);
        writer
            .write_all(&tpkt)
            .await
            .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;
        writer
            .flush()
            .await
            .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;
    }

    // 5. Wait for Demand Active PDU (handling optional Licensing PDUs along the way, capped)
    let mut license_client =
        license::LicenseClient::new(config.username.as_deref().unwrap_or(""), "NekoTerm")?;
    let demand_active = {
        let mut seen = 0usize;
        loop {
            if seen >= MAX_HANDSHAKE_PDUS {
                return Err(RemoteDesktopError::Protocol(
                    "RDP server did not send Demand Active PDU within handshake limit".into(),
                ));
            }
            seen += 1;
            let pdu = pdu_reader.next_pdu(reader).await?;
            let IncomingPdu::Tpkt(tpkt) = pdu else {
                continue;
            };
            let Ok((chan, body)) = decode_mcs_send_data_indication(&tpkt) else {
                continue;
            };
            if chan != mcs_info.io_channel || body.len() < 4 {
                continue;
            }
            // Distinguish TS_SHARECONTROLHEADER from TS_SECURITY_HEADER (license packet).
            if let Some(parsed) = parse_demand_active(body) {
                break parsed;
            }
            if license::is_license_pdu(body) {
                match license_client.handle(body)? {
                    license::LicenseAction::Send(pdu) => {
                        let mcs_data =
                            encode_mcs_send_data_request(user_id, mcs_info.io_channel, &pdu);
                        let tpkt = wrap_x224_data(&mcs_data)?;
                        writer
                            .write_all(&tpkt)
                            .await
                            .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;
                        writer
                            .flush()
                            .await
                            .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;
                    }
                    license::LicenseAction::Wait | license::LicenseAction::Done => {}
                }
            }
        }
    };

    let share_id = demand_active.share_id;
    let (active_w, active_h) = demand_active.dims.unwrap_or((req_w, req_h));
    if (active_w, active_h) != (req_w, req_h) {
        let mut guard = fb.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.resize(active_w, active_h)?;
    }

    // 6. Confirm Active + Synchronize + Control + Font List
    send_activation_sequence(
        writer,
        user_id,
        mcs_info.io_channel,
        share_id,
        active_w,
        active_h,
        config.gfx,
    )
    .await?;

    Ok(HandshakeResult {
        user_id,
        io_channel: mcs_info.io_channel,
        unicode_input: demand_active.unicode_input,
        refresh_rect: demand_active.refresh_rect,
        share_id,
        cliprdr_channel,
        drdynvc_channel,
        rdpsnd_channel,
        rdpdr_channel,
        width: active_w,
        height: active_h,
    })
}

/// Static Virtual Channel dispatch table entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StaticChannel {
    Cliprdr,
    Drdynvc,
    Rdpsnd,
    Rdpdr,
}

enum GfxWorkItem {
    Message { generation: u64, payload: Vec<u8> },
    Reset,
    ResizeOutput { width: u16, height: u16 },
}

impl GfxWorkItem {
    fn byte_len(&self) -> usize {
        match self {
            GfxWorkItem::Message { payload, .. } => payload.len(),
            GfxWorkItem::Reset | GfxWorkItem::ResizeOutput { .. } => 0,
        }
    }
}

struct GfxQueueInner {
    items: VecDeque<GfxWorkItem>,
    queued_bytes: usize,
    in_flight: bool,
    closed: bool,
}

/// Strictly bounded queue feeding the dedicated `nekoterm-rdp-gfx` decode thread
/// (max [`MAX_GFX_QUEUE_MESSAGES`] messages and [`MAX_GFX_QUEUE_BYTES`] bytes).
struct GfxDecodeQueue {
    state: Mutex<GfxQueueInner>,
    not_empty: Condvar,
    /// Byte length of the single item currently held in `GfxDecodeWorker::pending_overflow`,
    /// included in [`Self::queued_bytes_for_ack`] so `FrameAcknowledge` reflects all buffered bytes.
    overflow_bytes: AtomicUsize,
}

impl GfxDecodeQueue {
    fn new() -> Self {
        Self {
            state: Mutex::new(GfxQueueInner {
                items: VecDeque::new(),
                queued_bytes: 0,
                in_flight: false,
                closed: false,
            }),
            not_empty: Condvar::new(),
            overflow_bytes: AtomicUsize::new(0),
        }
    }

    fn try_push(&self, item: GfxWorkItem) -> Result<(), GfxWorkItem> {
        let mut g = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if g.closed {
            return Err(item);
        }
        let len = item.byte_len();
        if g.items.len() >= MAX_GFX_QUEUE_MESSAGES {
            return Err(item);
        }
        if !g.items.is_empty() && g.queued_bytes.saturating_add(len) > MAX_GFX_QUEUE_BYTES {
            return Err(item);
        }
        g.queued_bytes = g.queued_bytes.saturating_add(len);
        g.items.push_back(item);
        self.not_empty.notify_one();
        Ok(())
    }

    /// Promote the item held in `pending_overflow` into the bounded queue while atomically
    /// clearing `overflow_bytes` under the queue mutex so [`Self::queued_bytes_for_ack`] never
    /// double-counts or transiently under-counts.
    fn try_push_overflow(&self, item: GfxWorkItem) -> Result<(), GfxWorkItem> {
        let mut g = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if g.closed {
            return Err(item);
        }
        let len = item.byte_len();
        if g.items.len() >= MAX_GFX_QUEUE_MESSAGES {
            return Err(item);
        }
        if !g.items.is_empty() && g.queued_bytes.saturating_add(len) > MAX_GFX_QUEUE_BYTES {
            return Err(item);
        }
        g.queued_bytes = g.queued_bytes.saturating_add(len);
        g.items.push_back(item);
        self.overflow_bytes.store(0, Ordering::Release);
        self.not_empty.notify_one();
        Ok(())
    }

    fn set_overflow_bytes(&self, bytes: usize) {
        self.overflow_bytes.store(bytes, Ordering::Release);
    }

    fn is_full(&self) -> bool {
        let g = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        g.items.len() >= MAX_GFX_QUEUE_MESSAGES || g.queued_bytes >= MAX_GFX_QUEUE_BYTES
    }

    fn is_busy(&self) -> bool {
        let g = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        !g.items.is_empty() || g.in_flight
    }

    /// Current unprocessed bytes queued in the decode thread (including any item held in
    /// `pending_overflow`), clamped below `SUSPEND_FRAME_ACKNOWLEDGEMENT` (`0xFFFF_FFFF`).
    fn queued_bytes_for_ack(&self) -> u32 {
        let g = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let total = g
            .queued_bytes
            .saturating_add(self.overflow_bytes.load(Ordering::Acquire));
        total.min(0xFFFF_FFFE) as u32
    }

    fn pop_blocking(&self) -> Option<GfxWorkItem> {
        let mut g = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if g.closed {
                return None;
            }
            if let Some(item) = g.items.pop_front() {
                g.queued_bytes = g.queued_bytes.saturating_sub(item.byte_len());
                g.in_flight = true;
                return Some(item);
            }
            g = self
                .not_empty
                .wait(g)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    fn finish_item(&self) {
        let mut g = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        g.in_flight = false;
    }

    fn close(&self) {
        let mut g = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        g.closed = true;
        g.items.clear();
        g.queued_bytes = 0;
        self.overflow_bytes.store(0, Ordering::Release);
        self.not_empty.notify_all();
    }
}

enum GfxReply {
    SendPdu { generation: u64, payload: Vec<u8> },
    Resized { width: u16, height: u16 },
    FrameUpdated { dirty: DirtyRect },
    Drained,
    UnsupportedCodec(u16),
    Error(RemoteDesktopError),
}

/// DVC handler for `"Microsoft::Windows::RDS::Graphics"` registered with [`DvcMux`].
struct GfxDvcHandler {
    inbox: Arc<Mutex<VecDeque<GfxWorkItem>>>,
    generation: Arc<AtomicU64>,
}

impl DvcHandler for GfxDvcHandler {
    fn name(&self) -> &'static str {
        GFX_DVC_NAME
    }

    fn max_message(&self) -> usize {
        MAX_GFX_DVC_MESSAGE
    }

    fn on_open(&mut self) -> Vec<Vec<u8>> {
        self.generation.fetch_add(1, Ordering::AcqRel);
        let mut g = self
            .inbox
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        g.push_back(GfxWorkItem::Reset);
        vec![GfxPipeline::encode_caps_advertise()]
    }

    fn on_message(&mut self, msg: &[u8]) -> Result<DvcActions, RemoteDesktopError> {
        let generation = self.generation.load(Ordering::Acquire);
        let mut g = self
            .inbox
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        g.push_back(GfxWorkItem::Message {
            generation,
            payload: msg.to_vec(),
        });
        Ok(DvcActions::default())
    }

    fn on_close(&mut self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        let mut g = self
            .inbox
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        g.push_back(GfxWorkItem::Reset);
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GfxGateState {
    Run,
    Pause,
    Exit,
}

#[cfg(test)]
type GfxDecodeGate = Arc<(Mutex<GfxGateState>, Condvar)>;

/// Handle to the dedicated `nekoterm-rdp-gfx` decode thread. Dropping it closes the queue so the
/// worker exits promptly.
struct GfxDecodeWorker {
    queue: Arc<GfxDecodeQueue>,
    inbox: Arc<Mutex<VecDeque<GfxWorkItem>>>,
    generation: Arc<AtomicU64>,
    pending_overflow: Option<GfxWorkItem>,
    reply_rx: mpsc::UnboundedReceiver<GfxReply>,
    #[cfg(test)]
    gate: Option<GfxDecodeGate>,
}

impl GfxDecodeWorker {
    fn spawn(
        initial_w: u16,
        initial_h: u16,
        fb: Arc<Mutex<Framebuffer>>,
        #[cfg(test)] gate: Option<GfxDecodeGate>,
    ) -> Result<(Self, GfxDvcHandler), RemoteDesktopError> {
        let queue = Arc::new(GfxDecodeQueue::new());
        let inbox = Arc::new(Mutex::new(VecDeque::new()));
        let generation = Arc::new(AtomicU64::new(0));
        let (reply_tx, reply_rx) = mpsc::unbounded_channel();

        let worker_queue = Arc::clone(&queue);
        #[cfg(test)]
        let worker_gate = gate.clone();

        std::thread::Builder::new()
            .name("nekoterm-rdp-gfx".into())
            .spawn(move || {
                let mut pipeline = GfxPipeline::new(initial_w, initial_h);
                while let Some(item) = worker_queue.pop_blocking() {
                    #[cfg(test)]
                    if let Some(ref g) = worker_gate {
                        let (lock, cv) = &**g;
                        let mut state = lock
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        while *state == GfxGateState::Pause {
                            state = cv
                                .wait(state)
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                        }
                        if *state == GfxGateState::Exit {
                            worker_queue.finish_item();
                            return;
                        }
                    }

                    match item {
                        GfxWorkItem::Reset => {
                            let (w, h) = {
                                let guard =
                                    fb.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                                (guard.width(), guard.height())
                            };
                            pipeline = GfxPipeline::new(w, h);
                        }
                        GfxWorkItem::ResizeOutput { width, height } => {
                            pipeline.set_output_dimensions(width, height);
                        }
                        GfxWorkItem::Message {
                            generation,
                            payload,
                        } => match pipeline.on_message(&payload, &fb) {
                            Ok(events) => {
                                for ev in events {
                                    match ev {
                                        GfxEvent::Send(pdu) => {
                                            let _ = reply_tx.send(GfxReply::SendPdu {
                                                generation,
                                                payload: pdu,
                                            });
                                        }
                                        GfxEvent::Resized { width, height } => {
                                            let _ =
                                                reply_tx.send(GfxReply::Resized { width, height });
                                        }
                                        GfxEvent::Frame { id, dirty } => {
                                            let depth = worker_queue.queued_bytes_for_ack();
                                            let ack = pipeline.encode_frame_ack(depth, id);
                                            let _ = reply_tx.send(GfxReply::FrameUpdated { dirty });
                                            let _ = reply_tx.send(GfxReply::SendPdu {
                                                generation,
                                                payload: ack,
                                            });
                                        }
                                    }
                                }
                            }
                            Err(GfxError::UnsupportedCodec(codec)) => {
                                worker_queue.finish_item();
                                let _ = reply_tx.send(GfxReply::UnsupportedCodec(codec));
                                return;
                            }
                            Err(GfxError::Protocol(m)) => {
                                worker_queue.finish_item();
                                let _ =
                                    reply_tx.send(GfxReply::Error(RemoteDesktopError::Protocol(m)));
                                return;
                            }
                            Err(GfxError::Limit(m)) => {
                                worker_queue.finish_item();
                                let _ =
                                    reply_tx.send(GfxReply::Error(RemoteDesktopError::Protocol(
                                        format!("RDPGFX limit exceeded: {m}"),
                                    )));
                                return;
                            }
                        },
                    }

                    worker_queue.finish_item();
                    let _ = reply_tx.send(GfxReply::Drained);
                }
            })
            .map_err(|e| RemoteDesktopError::Io(format!("could not spawn RDPGFX thread: {e}")))?;

        let handler = GfxDvcHandler {
            inbox: Arc::clone(&inbox),
            generation: Arc::clone(&generation),
        };
        Ok((
            Self {
                queue,
                inbox,
                generation,
                pending_overflow: None,
                reply_rx,
                #[cfg(test)]
                gate,
            },
            handler,
        ))
    }

    fn current_generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    fn enqueue_resize_output(&mut self, width: u16, height: u16) {
        {
            let mut g = self
                .inbox
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            g.push_back(GfxWorkItem::ResizeOutput { width, height });
        }
        self.flush_pending();
    }

    fn flush_pending(&mut self) {
        if let Some(item) = self.pending_overflow.take()
            && let Err(back) = self.queue.try_push_overflow(item)
        {
            self.queue.set_overflow_bytes(back.byte_len());
            self.pending_overflow = Some(back);
            return;
        }
        loop {
            let next = {
                let mut g = self
                    .inbox
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                g.pop_front()
            };
            let Some(item) = next else {
                break;
            };
            if let Err(back) = self.queue.try_push(item) {
                self.queue.set_overflow_bytes(back.byte_len());
                self.pending_overflow = Some(back);
                break;
            }
        }
    }

    /// True when the decode queue cannot accept another message without exceeding its bounds.
    /// While true, the I/O loop pauses reading from the socket (back-pressure).
    fn is_stalled(&self) -> bool {
        self.pending_overflow.is_some() || self.queue.is_full()
    }

    /// True while any GFX work is queued or actively decoding (treated as "busy" by liveness).
    fn is_busy(&self) -> bool {
        self.pending_overflow.is_some() || self.queue.is_busy()
    }
}

impl Drop for GfxDecodeWorker {
    fn drop(&mut self) {
        self.queue.close();
        #[cfg(test)]
        if let Some(ref g) = self.gate {
            let (lock, cv) = &**g;
            let mut state = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *state = GfxGateState::Run;
            cv.notify_all();
        }
    }
}

/// Forward pending Display Control UI events produced by `DvcMux` callbacks.
async fn flush_display_control_events(
    ev_tx: &mpsc::Sender<RemoteDesktopEvent>,
    display_control: &Arc<Mutex<DisplayControl>>,
) {
    let (support_changed, resize_outcome) = display_control
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take_events();
    if let Some(o) = resize_outcome {
        let _ = ev_tx.send(RemoteDesktopEvent::ResizeOutcome(o)).await;
    }
    if let Some(sup) = support_changed {
        let _ = ev_tx
            .send(RemoteDesktopEvent::DynamicResizeSupported(sup))
            .await;
    }
}

/// Process one incoming `drdynvc` SVC PDU through `DvcMux`, transmit outbound DVC responses,
/// flush Display Control events, and push any arrived GFX messages onto the decode worker.
#[allow(clippy::too_many_arguments)]
async fn handle_drdynvc_pdu<W: AsyncWrite + Unpin>(
    body: &[u8],
    user_id: u16,
    chan: u16,
    dvc_mux: &mut DvcMux,
    display_control: &Arc<Mutex<DisplayControl>>,
    gfx_worker: &mut Option<GfxDecodeWorker>,
    writer: &mut W,
    ev_tx: &mpsc::Sender<RemoteDesktopEvent>,
) -> Result<(), RemoteDesktopError> {
    let outs = dvc_mux.on_svc_pdu(body)?;
    if !outs.is_empty() {
        let chunks: Vec<Vec<u8>> = outs.into_iter().map(|DvcOut::SvcChunk(c)| c).collect();
        write_svc_chunks(writer, user_id, chan, &chunks).await?;
    }
    flush_display_control_events(ev_tx, display_control).await;
    if let Some(worker) = gfx_worker.as_mut() {
        worker.flush_pending();
    }
    Ok(())
}

/// Send a raw Display Control PDU over `drdynvc` if the DisplayControl DVC is open.
async fn send_display_control_pdu<W: AsyncWrite + Unpin>(
    writer: &mut W,
    user_id: u16,
    drdynvc_channel: Option<u16>,
    disp_dvc_id: Option<u32>,
    pdu: Option<Vec<u8>>,
) -> Result<(), RemoteDesktopError> {
    if let (Some(body), Some(svc_chan), Some(dvc_id)) = (pdu, drdynvc_channel, disp_dvc_id) {
        let chunks = DvcMux::encode_send(dvc_id, &body);
        write_svc_chunks(writer, user_id, svc_chan, &chunks).await?;
    }
    Ok(())
}

enum GfxReplyAction {
    Continue,
    Exit,
}

#[allow(clippy::too_many_arguments)]
async fn handle_gfx_reply<W: AsyncWrite + Unpin>(
    reply: GfxReply,
    user_id: u16,
    drdynvc_channel: Option<u16>,
    gfx_dvc_id: Option<u32>,
    disp_dvc_id: Option<u32>,
    display_control: &Arc<Mutex<DisplayControl>>,
    gfx_worker: &mut Option<GfxDecodeWorker>,
    cur_w: &mut u16,
    cur_h: &mut u16,
    last_reported_size: &mut (u16, u16),
    view_only: bool,
    reactivating: bool,
    heard: &super::liveness::HeardClock,
    writer: &mut W,
    ev_tx: &mpsc::Sender<RemoteDesktopEvent>,
) -> Result<GfxReplyAction, RemoteDesktopError> {
    heard.note_activity(tokio::time::Instant::now());
    match reply {
        GfxReply::SendPdu {
            generation,
            payload,
        } => {
            let current_gen = gfx_worker
                .as_ref()
                .map_or(0, GfxDecodeWorker::current_generation);
            if generation == current_gen
                && let (Some(svc_chan), Some(dvc_id)) = (drdynvc_channel, gfx_dvc_id)
            {
                let chunks = DvcMux::encode_send(dvc_id, &payload);
                write_svc_chunks(writer, user_id, svc_chan, &chunks).await?;
            }
        }
        GfxReply::FrameUpdated { dirty } => {
            send_frame_updated(ev_tx, dirty);
        }
        GfxReply::Resized { width, height } => {
            if (width, height) != *last_reported_size {
                *last_reported_size = (width, height);
                *cur_w = width;
                *cur_h = height;
                let _ = ev_tx
                    .send(RemoteDesktopEvent::Resized { width, height })
                    .await;
                if !reactivating {
                    let (follow_pdu, follow) = display_control
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .on_resized(width, height, view_only, std::time::Instant::now());
                    send_display_control_pdu(
                        writer,
                        user_id,
                        drdynvc_channel,
                        disp_dvc_id,
                        follow_pdu,
                    )
                    .await?;
                    if let Some(o) = follow {
                        let _ = ev_tx.send(RemoteDesktopEvent::ResizeOutcome(o)).await;
                    }
                }
            }
        }
        GfxReply::Drained => {
            if let Some(worker) = gfx_worker.as_mut() {
                worker.flush_pending();
            }
        }
        GfxReply::UnsupportedCodec(codec) => {
            let _ = ev_tx
                .send(RemoteDesktopEvent::GraphicsUnsupported { codec })
                .await;
            return Ok(GfxReplyAction::Exit);
        }
        GfxReply::Error(err) => {
            return Err(err);
        }
    }
    Ok(GfxReplyAction::Continue)
}

enum ReactivateOutcome {
    Active {
        width: u16,
        height: u16,
        unicode_input: bool,
        refresh_rect: bool,
        share_id: u32,
    },
    Exit,
}

async fn apply_cliprdr_actions<W: AsyncWrite + Unpin>(
    writer: &mut W,
    user_id: u16,
    cliprdr_channel: Option<u16>,
    act: cliprdr::CliprdrActions,
    ev_tx: &mpsc::Sender<RemoteDesktopEvent>,
) -> Result<(), RemoteDesktopError> {
    if let Some(chan) = cliprdr_channel
        && !act.outbound_chunks.is_empty()
    {
        write_svc_chunks(writer, user_id, chan, &act.outbound_chunks).await?;
    }
    if let Some(text) = act.server_clipboard {
        let _ = ev_tx.send(RemoteDesktopEvent::ServerClipboard(text)).await;
    }
    if act.server_image_failed {
        let _ = ev_tx
            .send(RemoteDesktopEvent::ServerClipboardImageFailed)
            .await;
    }
    if act.server_image_cleared {
        let _ = ev_tx
            .send(RemoteDesktopEvent::ServerClipboardImageCleared)
            .await;
    }
    if act.server_image_offered {
        let _ = ev_tx
            .send(RemoteDesktopEvent::ServerClipboardImageOffered)
            .await;
    }
    if let Some(png) = act.server_clipboard_image {
        let _ = ev_tx
            .send(RemoteDesktopEvent::ServerClipboardImage(png))
            .await;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn handle_deactivation_reactivation<R, W>(
    timeout_dur: std::time::Duration,
    user_id: u16,
    io_channel: u16,
    static_channels: &HashMap<u16, StaticChannel>,
    cliprdr_channel: Option<u16>,
    drdynvc_channel: Option<u16>,
    cur_w: &mut u16,
    cur_h: &mut u16,
    last_reported_size: &mut (u16, u16),
    view_only: &mut bool,
    cliprdr: &mut CliprdrState,
    rdpsnd: &mut Option<RdpsndState>,
    rdpdr_stub: &mut Option<SilentRdpdrStub>,
    dvc_mux: &mut DvcMux,
    display_control: &Arc<Mutex<DisplayControl>>,
    gfx_worker: &mut Option<GfxDecodeWorker>,
    heard: &super::liveness::HeardClock,
    pdu_reader: &mut PduReader,
    reader: &mut R,
    writer: &mut W,
    fb: &Arc<Mutex<Framebuffer>>,
    cmd_rx: &mut mpsc::Receiver<RemoteDesktopCommand>,
    ev_tx: &mpsc::Sender<RemoteDesktopEvent>,
) -> Result<ReactivateOutcome, RemoteDesktopError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    tokio::time::timeout(timeout_dur, async {
        let mut io_seen = 0usize;
        let mut other_seen = 0usize;
        loop {
            if io_seen >= MAX_HANDSHAKE_PDUS || other_seen >= MAX_REACTIVATION_NON_IO_PDUS {
                return Err(RemoteDesktopError::Protocol(
                    "RDP server did not send Demand Active PDU during reactivation".into(),
                ));
            }
            let socket_stalled = gfx_worker.as_ref().is_some_and(|w| w.is_stalled());
            tokio::select! {
                reply_opt = async {
                    match gfx_worker.as_mut() {
                        Some(w) => w.reply_rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    let Some(reply) = reply_opt else {
                        *gfx_worker = None;
                        return Err(RemoteDesktopError::Protocol(
                            "RDPGFX decode worker terminated unexpectedly".into(),
                        ));
                    };
                    if matches!(
                        handle_gfx_reply(
                            reply,
                            user_id,
                            drdynvc_channel,
                            dvc_mux.channel_id(GFX_DVC_NAME),
                            dvc_mux.channel_id(DISPLAY_CONTROL_DVC_NAME),
                            display_control,
                            gfx_worker,
                            cur_w,
                            cur_h,
                            last_reported_size,
                            *view_only,
                            true,
                            heard,
                            writer,
                            ev_tx,
                        )
                        .await?,
                        GfxReplyAction::Exit
                    ) {
                        return Ok(ReactivateOutcome::Exit);
                    }
                }
                cmd_opt = cmd_rx.recv() => {
                    match cmd_opt {
                        None | Some(RemoteDesktopCommand::Disconnect) => {
                            let _ = ev_tx
                                .send(RemoteDesktopEvent::Disconnected(
                                    DisconnectReason::ClientRequested,
                                ))
                                .await;
                            return Ok(ReactivateOutcome::Exit);
                        }
                        Some(RemoteDesktopCommand::RequestResize { width, height, id }) => {
                            let superseded = display_control
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .queue_pending_resize(width, height, id);
                            if let Some(o) = superseded {
                                let _ = ev_tx.send(RemoteDesktopEvent::ResizeOutcome(o)).await;
                            }
                        }
                        Some(RemoteDesktopCommand::CancelResize) => {
                            let cancelled = display_control
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .cancel_resize();
                            if let Some(o) = cancelled {
                                let _ = ev_tx.send(RemoteDesktopEvent::ResizeOutcome(o)).await;
                            }
                        }
                        Some(RemoteDesktopCommand::SetViewOnly(v)) => {
                            *view_only = v;
                        }
                        Some(RemoteDesktopCommand::SetClipboardEnabled(en)) => {
                            let act = cliprdr.set_enabled(en);
                            apply_cliprdr_actions(writer, user_id, cliprdr_channel, act, ev_tx)
                                .await?;
                        }
                        Some(RemoteDesktopCommand::ClientClipboardImage(png)) => {
                            if cliprdr_channel.is_some() {
                                let act = cliprdr.set_local_clipboard_image(png, *view_only);
                                apply_cliprdr_actions(writer, user_id, cliprdr_channel, act, ev_tx)
                                    .await?;
                            }
                        }
                        Some(RemoteDesktopCommand::RequestClipboardImage) => {
                            let act = cliprdr.request_remote_image();
                            apply_cliprdr_actions(writer, user_id, cliprdr_channel, act, ev_tx)
                                .await?;
                        }
                        Some(RemoteDesktopCommand::SetAudioMuted(muted)) => {
                            if let Some(snd) = rdpsnd.as_mut() {
                                snd.set_muted(muted);
                            }
                        }
                        Some(
                            RemoteDesktopCommand::Pointer { .. }
                            | RemoteDesktopCommand::Key { .. }
                            | RemoteDesktopCommand::SendCtrlAltDel
                            | RemoteDesktopCommand::ClientClipboard(_)
                            | RemoteDesktopCommand::StopFolderSharing
                            | RemoteDesktopCommand::SetVncQuality(_),
                        ) => {}
                    }
                }
                pdu_res = pdu_reader.next_pdu(reader), if !socket_stalled => {
                    let pdu = match pdu_res {
                        Ok(p) => p,
                        Err(RemoteDesktopError::Io(_)) => {
                            let _ = ev_tx
                                .send(RemoteDesktopEvent::Disconnected(
                                    DisconnectReason::ServerClosed(
                                        "Server deactivated and closed the RDP session".into(),
                                    ),
                                ))
                                .await;
                            return Ok(ReactivateOutcome::Exit);
                        }
                        Err(e) => return Err(e),
                    };
                    let IncomingPdu::Tpkt(tpkt) = pdu else {
                        other_seen += 1;
                        continue;
                    };
                    let Ok((chan, body)) = decode_mcs_send_data_indication(&tpkt) else {
                        other_seen += 1;
                        continue;
                    };
                    if let Some(&svc) = static_channels.get(&chan) {
                        other_seen += 1;
                        match svc {
                            StaticChannel::Cliprdr => {
                                let act = cliprdr.on_svc_pdu(body, *view_only);
                                apply_cliprdr_actions(writer, user_id, Some(chan), act, ev_tx)
                                    .await?;
                            }
                            StaticChannel::Drdynvc => {
                                handle_drdynvc_pdu(
                                    body,
                                    user_id,
                                    chan,
                                    dvc_mux,
                                    display_control,
                                    gfx_worker,
                                    writer,
                                    ev_tx,
                                )
                                .await?;
                            }
                            StaticChannel::Rdpsnd => {
                                if let Some(snd) = rdpsnd.as_mut() {
                                    let chunks = snd.on_svc_pdu(body);
                                    write_svc_chunks(writer, user_id, chan, &chunks).await?;
                                }
                            }
                            StaticChannel::Rdpdr => {
                                if let Some(stub) = rdpdr_stub.as_mut() {
                                    let chunks = stub.on_svc_pdu(body);
                                    write_svc_chunks(writer, user_id, chan, &chunks).await?;
                                }
                            }
                        }
                        continue;
                    }
                    if chan != io_channel {
                        other_seen += 1;
                        continue;
                    }
                    io_seen += 1;
                    if body.len() >= 22 {
                        let pdu_type_raw = u16::from_le_bytes([body[2], body[3]]);
                        if (pdu_type_raw & 0xFFF0) == 0x0010
                            && (pdu_type_raw & 0x000F) == (PDUTYPE_DATAPDU & 0x000F)
                            && body[14] == PDUTYPE2_SET_ERROR_INFO_PDU
                        {
                            let code =
                                u32::from_le_bytes([body[18], body[19], body[20], body[21]]);
                            if code != 0 {
                                let _ = ev_tx
                                    .send(RemoteDesktopEvent::Disconnected(
                                        DisconnectReason::Other(format!(
                                            "RDP session ended (code 0x{code:08x})"
                                        )),
                                    ))
                                    .await;
                                return Ok(ReactivateOutcome::Exit);
                            }
                        }
                    }
                    if let Some(da) = parse_demand_active(body) {
                        let new_share_id = da.share_id;
                        let (new_w, new_h) = da.dims.unwrap_or((*cur_w, *cur_h));
                        let size_changed = (new_w, new_h) != *last_reported_size;
                        {
                            let mut guard =
                                fb.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                            if (guard.width(), guard.height()) != (new_w, new_h) {
                                guard.resize(new_w, new_h)?;
                            }
                        }
                        if size_changed && let Some(worker) = gfx_worker.as_mut() {
                            worker.enqueue_resize_output(new_w, new_h);
                        }
                        send_activation_sequence(
                            writer,
                            user_id,
                            io_channel,
                            new_share_id,
                            new_w,
                            new_h,
                            gfx_worker.is_some(),
                        )
                        .await?;
                        if size_changed {
                            *last_reported_size = (new_w, new_h);
                            let _ = ev_tx
                                .send(RemoteDesktopEvent::Resized {
                                    width: new_w,
                                    height: new_h,
                                })
                                .await;
                        }
                        let (follow_pdu, follow) = display_control
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .on_resized(new_w, new_h, *view_only, std::time::Instant::now());
                        send_display_control_pdu(
                            writer,
                            user_id,
                            drdynvc_channel,
                            dvc_mux.channel_id(DISPLAY_CONTROL_DVC_NAME),
                            follow_pdu,
                        )
                        .await?;
                        if let Some(o) = follow {
                            let _ = ev_tx.send(RemoteDesktopEvent::ResizeOutcome(o)).await;
                        }
                        return Ok(ReactivateOutcome::Active {
                            width: new_w,
                            height: new_h,
                            unicode_input: da.unicode_input,
                            refresh_rect: da.refresh_rect,
                            share_id: new_share_id,
                        });
                    }
                }
            }
        }
    })
    .await
    .map_err(|_| RemoteDesktopError::TimedOut)?
}

/// Drive RDP session from MCS Connect-Initial onwards over any negotiated TLS stream.
pub async fn run_after_transport<R, W>(
    mut config: RemoteDesktopConfig,
    use_tls: bool,
    reader: R,
    writer: W,
    fb: Arc<Mutex<Framebuffer>>,
    cmd_rx: mpsc::Receiver<RemoteDesktopCommand>,
    ev_tx: mpsc::Sender<RemoteDesktopEvent>,
) -> Result<(), RemoteDesktopError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    if !use_tls {
        drop(config.password.take());
        return Err(RemoteDesktopError::NegotiationFailed(
            "Server refused TLS encryption; plaintext RDP is not allowed.".into(),
        ));
    }
    run_after_transport_with_protocol(config, PROTOCOL_SSL, reader, writer, fb, cmd_rx, ev_tx).await
}

/// Drive RDP session from MCS Connect-Initial onwards with an explicit `serverSelectedProtocol`
/// bitmask (`PROTOCOL_SSL` or `PROTOCOL_HYBRID`).
pub async fn run_after_transport_with_protocol<R, W>(
    config: RemoteDesktopConfig,
    selected_protocol_bits: u32,
    reader: R,
    writer: W,
    fb: Arc<Mutex<Framebuffer>>,
    cmd_rx: mpsc::Receiver<RemoteDesktopCommand>,
    ev_tx: mpsc::Sender<RemoteDesktopEvent>,
) -> Result<(), RemoteDesktopError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    run_after_transport_inner(
        config,
        selected_protocol_bits,
        reader,
        writer,
        fb,
        cmd_rx,
        ev_tx,
        #[cfg(test)]
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn handle_rdp_command<W: AsyncWrite + Unpin>(
    cmd: RemoteDesktopCommand,
    user_id: u16,
    cliprdr_channel: Option<u16>,
    drdynvc_channel: Option<u16>,
    view_only: &mut bool,
    prev_buttons: &mut u8,
    last_x: &mut u16,
    last_y: &mut u16,
    unicode_input: bool,
    unicode_unavailable_told: &mut bool,
    cliprdr: &mut CliprdrState,
    rdpsnd: &mut Option<RdpsndState>,
    display_control_dvc_id: Option<u32>,
    display_control: &Arc<Mutex<DisplayControl>>,
    writer: &mut W,
    ev_tx: &mpsc::Sender<RemoteDesktopEvent>,
) -> Result<bool, RemoteDesktopError> {
    match cmd {
        RemoteDesktopCommand::Disconnect => {
            let _ = ev_tx
                .send(RemoteDesktopEvent::Disconnected(
                    DisconnectReason::ClientRequested,
                ))
                .await;
            return Ok(true);
        }
        RemoteDesktopCommand::SetViewOnly(v) => {
            if v && *prev_buttons != 0 {
                for pkt in encode_fastpath_mouse(*last_x, *last_y, 0, prev_buttons) {
                    writer
                        .write_all(&pkt)
                        .await
                        .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;
                }
                writer
                    .flush()
                    .await
                    .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;
                *prev_buttons = 0;
            }
            *view_only = v;
        }
        RemoteDesktopCommand::Pointer { x, y, buttons } => {
            if !*view_only {
                *last_x = x;
                *last_y = y;
                for pkt in encode_fastpath_mouse(x, y, buttons, prev_buttons) {
                    writer
                        .write_all(&pkt)
                        .await
                        .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;
                }
                writer
                    .flush()
                    .await
                    .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;
            }
        }
        RemoteDesktopCommand::Key {
            keysym,
            scancode,
            down,
        } => {
            if !*view_only {
                let pkts = match plan_key(scancode, keysym, unicode_input) {
                    KeyPlan::Scancode { code, extended } => {
                        vec![encode_fastpath_scancode(code, extended, down)]
                    }
                    KeyPlan::Unicode(ch) => encode_unicode_key(ch, down),
                    KeyPlan::Unsupported => {
                        if down && !*unicode_unavailable_told {
                            *unicode_unavailable_told = true;
                            let _ = ev_tx
                                .send(RemoteDesktopEvent::UnicodeInputUnavailable)
                                .await;
                        }
                        Vec::new()
                    }
                    KeyPlan::Ignore => Vec::new(),
                };
                for pkt in &pkts {
                    writer
                        .write_all(pkt)
                        .await
                        .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;
                }
                if !pkts.is_empty() {
                    writer
                        .flush()
                        .await
                        .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;
                }
            }
        }
        RemoteDesktopCommand::SendCtrlAltDel => {
            if !*view_only {
                for (code, ext, down) in [
                    (0x1Du8, false, true), // Left Ctrl
                    (0x38u8, false, true), // Left Alt
                    (0x53u8, true, true),  // Delete (extended)
                    (0x53u8, true, false),
                    (0x38u8, false, false),
                    (0x1Du8, false, false),
                ] {
                    let pkt = encode_fastpath_scancode(code, ext, down);
                    writer
                        .write_all(&pkt)
                        .await
                        .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;
                }
                writer
                    .flush()
                    .await
                    .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;
            }
        }
        RemoteDesktopCommand::ClientClipboard(text) => {
            if cliprdr_channel.is_some() {
                let act = cliprdr.set_local_clipboard(&text, *view_only);
                apply_cliprdr_actions(writer, user_id, cliprdr_channel, act, ev_tx).await?;
            }
        }
        RemoteDesktopCommand::SetClipboardEnabled(en) => {
            let act = cliprdr.set_enabled(en);
            apply_cliprdr_actions(writer, user_id, cliprdr_channel, act, ev_tx).await?;
        }
        RemoteDesktopCommand::RequestResize { width, height, id } => {
            // Without the channel `display_control` is never supported, so the
            // outcome is `Unsupported`.
            let (pdu, outcome) = display_control
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .build_resize_pdu(width, height, id, *view_only, std::time::Instant::now());
            send_display_control_pdu(
                writer,
                user_id,
                drdynvc_channel,
                display_control_dvc_id,
                pdu,
            )
            .await?;
            let _ = ev_tx.send(RemoteDesktopEvent::ResizeOutcome(outcome)).await;
        }
        RemoteDesktopCommand::CancelResize => {
            let cancelled = display_control
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .cancel_resize();
            if let Some(o) = cancelled {
                let _ = ev_tx.send(RemoteDesktopEvent::ResizeOutcome(o)).await;
            }
        }
        RemoteDesktopCommand::ClientClipboardImage(png) => {
            if cliprdr_channel.is_some() {
                let act = cliprdr.set_local_clipboard_image(png, *view_only);
                apply_cliprdr_actions(writer, user_id, cliprdr_channel, act, ev_tx).await?;
            }
        }
        RemoteDesktopCommand::RequestClipboardImage => {
            let act = cliprdr.request_remote_image();
            apply_cliprdr_actions(writer, user_id, cliprdr_channel, act, ev_tx).await?;
        }
        RemoteDesktopCommand::SetAudioMuted(muted) => {
            if let Some(snd) = rdpsnd.as_mut() {
                snd.set_muted(muted);
            }
        }
        RemoteDesktopCommand::StopFolderSharing | RemoteDesktopCommand::SetVncQuality(_) => {}
    }
    Ok(false)
}

#[allow(clippy::too_many_arguments)]
async fn run_after_transport_inner<R, W>(
    mut config: RemoteDesktopConfig,
    selected_protocol_bits: u32,
    mut reader: R,
    mut writer: W,
    fb: Arc<Mutex<Framebuffer>>,
    mut cmd_rx: mpsc::Receiver<RemoteDesktopCommand>,
    ev_tx: mpsc::Sender<RemoteDesktopEvent>,
    #[cfg(test)] gfx_gate: Option<GfxDecodeGate>,
) -> Result<(), RemoteDesktopError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    if selected_protocol_bits == PROTOCOL_RDP {
        drop(config.password.take());
        return Err(RemoteDesktopError::NegotiationFailed(
            "Server refused TLS encryption; plaintext RDP is not allowed.".into(),
        ));
    }

    let req_w = config.width.clamp(1, super::MAX_FB_WIDTH);
    let req_h = config.height.clamp(1, super::MAX_FB_HEIGHT);
    validate_dimensions(req_w, req_h)?;
    {
        let mut guard = fb.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.resize(req_w, req_h)?;
    }

    let mut pdu_reader = PduReader::new();
    let timeout_dur = config.connect_timeout;
    let handshake_res = tokio::time::timeout(
        timeout_dur,
        rdp_handshake(
            &mut config,
            selected_protocol_bits,
            &mut pdu_reader,
            &mut reader,
            &mut writer,
            &fb,
            req_w,
            req_h,
        ),
    )
    .await;
    drop(config.password.take());
    let hs = handshake_res.map_err(|_| RemoteDesktopError::TimedOut)??;
    // From here on the server must keep sending bytes or answer the one-pixel Refresh Rect
    // below; a minute of nothing ends the session as lost (`liveness`).
    let (mut reader, heard) = super::liveness::LiveReader::new(reader);
    let mut prober = super::liveness::Prober::for_clock(&heard);
    // Only a server that said it answers a Refresh Rect is asked, and only its silence is a loss;
    // for any other an idle desktop looks the same as a dead link (the TCP keep-alive covers it).
    let mut probing = hs.refresh_rect;
    heard.set_limit(probing);
    let mut share_id = hs.share_id;

    let desktop_name = sanitize_text(&config.host, MAX_DESKTOP_NAME_LEN);
    let mut cur_w = hs.width;
    let mut cur_h = hs.height;
    let mut last_reported_size = (cur_w, cur_h);
    let _ = ev_tx
        .send(RemoteDesktopEvent::Connected {
            desktop_name,
            width: cur_w,
            height: cur_h,
            security: Some(if selected_protocol_bits == PROTOCOL_HYBRID {
                super::NegotiatedSecurity::Nla
            } else {
                super::NegotiatedSecurity::Tls
            }),
        })
        .await;

    // Static-channel dispatch table for negotiated SVCs.
    let mut static_channels = HashMap::new();
    if let Some(ch) = hs.cliprdr_channel {
        static_channels.insert(ch, StaticChannel::Cliprdr);
    }
    if let Some(ch) = hs.drdynvc_channel {
        static_channels.insert(ch, StaticChannel::Drdynvc);
    }
    if let Some(ch) = hs.rdpsnd_channel {
        static_channels.insert(ch, StaticChannel::Rdpsnd);
    }
    if let Some(ch) = hs.rdpdr_channel {
        static_channels.insert(ch, StaticChannel::Rdpdr);
    }

    // A failed read that the liveness reader marked as a lost link is reported as such.
    let result: Result<(), RemoteDesktopError> = async {
        let mut view_only = config.view_only;
        let mut prev_buttons = 0u8;
        let mut last_x = 0u16;
        let mut last_y = 0u16;
        let mut cliprdr = CliprdrState::new_with_images(
            config.clipboard_mode != RdpClipboardMode::Off,
            config.clipboard_images,
        );
        let mut rdpsnd = if hs.rdpsnd_channel.is_some() {
            config
                .audio
                .as_ref()
                .map(|sink| RdpsndState::new(Arc::clone(sink)))
        } else {
            None
        };
        let mut rdpdr_stub = hs.rdpdr_channel.map(|_| SilentRdpdrStub::new());
        let display_control = Arc::new(Mutex::new(DisplayControl::new(cur_w, cur_h)));
        let mut dvc_mux = DvcMux::new();
        dvc_mux.register(Box::new(DisplayControlDvc(Arc::clone(&display_control))));
        let mut gfx_worker = if config.gfx && hs.drdynvc_channel.is_some() {
            let (worker, handler) = GfxDecodeWorker::spawn(
                cur_w,
                cur_h,
                Arc::clone(&fb),
                #[cfg(test)]
                gfx_gate,
            )?;
            dvc_mux.register(Box::new(handler));
            Some(worker)
        } else {
            None
        };
        let mut fastpath = FastPathReassembler::with_planar(config.gfx);
        let mut unicode_input = hs.unicode_input;
        // Said once per session when a key could not be sent (`RemoteDesktopEvent::UnicodeInputUnavailable`).
        let mut unicode_unavailable_told = false;

        // Drain commands already queued during connect/handshake (e.g. initial `SetAudioMuted(true)`)
        // so they take effect deterministically in FIFO order before the first post-handshake PDU.
        let mut pending_cmds = VecDeque::new();
        while let Ok(cmd) = cmd_rx.try_recv() {
            pending_cmds.push_back(cmd);
        }

        loop {
            if let Some(cmd) = pending_cmds.pop_front() {
                if handle_rdp_command(
                    cmd,
                    hs.user_id,
                    hs.cliprdr_channel,
                    hs.drdynvc_channel,
                    &mut view_only,
                    &mut prev_buttons,
                    &mut last_x,
                    &mut last_y,
                    unicode_input,
                    &mut unicode_unavailable_told,
                    &mut cliprdr,
                    &mut rdpsnd,
                    dvc_mux.channel_id(DISPLAY_CONTROL_DVC_NAME),
                    &display_control,
                    &mut writer,
                    &ev_tx,
                )
                .await?
                {
                    return Ok(());
                }
                continue;
            }
            // A layout the server has not answered stops being waited for (`ResizeResult::NoAnswer`).
            let answer_deadline = display_control
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .answer_deadline();
            let socket_stalled = gfx_worker.as_ref().is_some_and(|w| w.is_stalled());
            let gfx_busy = gfx_worker.as_ref().is_some_and(|w| w.is_busy());
            tokio::select! {
                () = async {
                    match answer_deadline {
                        Some(d) => tokio::time::sleep_until(tokio::time::Instant::from_std(d)).await,
                        None => std::future::pending().await,
                    }
                } => {
                    let expired = display_control
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .expire_in_flight(std::time::Instant::now());
                    if let Some(o) = expired {
                        let _ = ev_tx.send(RemoteDesktopEvent::ResizeOutcome(o)).await;
                    }
                }
                // A quiet desktop sends nothing at all: ask a question the server must answer, so a
                // dead link shows (`liveness`). Not input, so it is sent in view-only too.
                // While the graphics decode thread is busy or back-pressured, the session is busy,
                // not silent, so never probe or declare connection lost.
                () = async {
                    if probing && !gfx_busy {
                        tokio::time::sleep_until(
                            prober.next_wake(heard.last(), tokio::time::Instant::now()),
                        )
                        .await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    if prober.due(heard.last(), tokio::time::Instant::now()) {
                        let pdu = encode_refresh_rect_pdu(share_id, hs.user_id);
                        write_svc_chunks(&mut writer, hs.user_id, hs.io_channel, &[pdu]).await?;
                    }
                }
                reply_opt = async {
                    match gfx_worker.as_mut() {
                        Some(w) => w.reply_rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    let Some(reply) = reply_opt else {
                        drop(gfx_worker.take());
                        return Err(RemoteDesktopError::Protocol(
                            "RDPGFX decode worker terminated unexpectedly".into(),
                        ));
                    };
                    if matches!(
                        handle_gfx_reply(
                            reply,
                            hs.user_id,
                            hs.drdynvc_channel,
                            dvc_mux.channel_id(GFX_DVC_NAME),
                            dvc_mux.channel_id(DISPLAY_CONTROL_DVC_NAME),
                            &display_control,
                            &mut gfx_worker,
                            &mut cur_w,
                            &mut cur_h,
                            &mut last_reported_size,
                            view_only,
                            false,
                            &heard,
                            &mut writer,
                            &ev_tx,
                        )
                        .await?,
                        GfxReplyAction::Exit
                    ) {
                        return Ok(());
                    }
                }
                cmd_opt = cmd_rx.recv() => {
                    let Some(cmd) = cmd_opt else {
                        break;
                    };
                    if handle_rdp_command(
                        cmd,
                        hs.user_id,
                        hs.cliprdr_channel,
                        hs.drdynvc_channel,
                        &mut view_only,
                        &mut prev_buttons,
                        &mut last_x,
                        &mut last_y,
                        unicode_input,
                        &mut unicode_unavailable_told,
                        &mut cliprdr,
                        &mut rdpsnd,
                        dvc_mux.channel_id(DISPLAY_CONTROL_DVC_NAME),
                        &display_control,
                        &mut writer,
                        &ev_tx,
                    )
                    .await?
                    {
                        return Ok(());
                    }
                }
                pdu_res = pdu_reader.next_pdu(&mut reader), if !socket_stalled => {
                    let pdu = pdu_res?;
                    match pdu {
                        IncomingPdu::FastPath { payload, .. } => {
                            fastpath.process_payload(&payload, &fb, &ev_tx)?;
                        }
                        IncomingPdu::Tpkt(tpkt) => {
                            let Ok((chan, body)) = decode_mcs_send_data_indication(&tpkt) else {
                                continue;
                            };
                            if let Some(&svc) = static_channels.get(&chan) {
                                match svc {
                                    StaticChannel::Cliprdr => {
                                        let act = cliprdr.on_svc_pdu(body, view_only);
                                        apply_cliprdr_actions(
                                            &mut writer,
                                            hs.user_id,
                                            Some(chan),
                                            act,
                                            &ev_tx,
                                        )
                                        .await?;
                                    }
                                    StaticChannel::Drdynvc => {
                                        handle_drdynvc_pdu(
                                            body,
                                            hs.user_id,
                                            chan,
                                            &mut dvc_mux,
                                            &display_control,
                                            &mut gfx_worker,
                                            &mut writer,
                                            &ev_tx,
                                        )
                                        .await?;
                                    }
                                    StaticChannel::Rdpsnd => {
                                        if let Some(snd) = rdpsnd.as_mut() {
                                            let chunks = snd.on_svc_pdu(body);
                                            write_svc_chunks(&mut writer, hs.user_id, chan, &chunks)
                                                .await?;
                                        }
                                    }
                                    StaticChannel::Rdpdr => {
                                        if let Some(stub) = rdpdr_stub.as_mut() {
                                            let chunks = stub.on_svc_pdu(body);
                                            write_svc_chunks(&mut writer, hs.user_id, chan, &chunks)
                                                .await?;
                                        }
                                    }
                                }
                                continue;
                            }
                            if chan != hs.io_channel || body.len() < 6 {
                                continue;
                            }
                            let pdu_type_raw = u16::from_le_bytes([body[2], body[3]]);
                            let pdu_type = pdu_type_raw & 0x000F;
                            if (pdu_type_raw & 0xFFF0) == 0x0010
                                && pdu_type == (PDUTYPE_DEACTIVATEALLPDU & 0x000F)
                            {
                                fastpath.reset();
                                let deact_act = cliprdr.on_deactivated();
                                apply_cliprdr_actions(
                                    &mut writer,
                                    hs.user_id,
                                    hs.cliprdr_channel,
                                    deact_act,
                                    &ev_tx,
                                )
                                .await?;
                                match handle_deactivation_reactivation(
                                    timeout_dur,
                                    hs.user_id,
                                    hs.io_channel,
                                    &static_channels,
                                    hs.cliprdr_channel,
                                    hs.drdynvc_channel,
                                    &mut cur_w,
                                    &mut cur_h,
                                    &mut last_reported_size,
                                    &mut view_only,
                                    &mut cliprdr,
                                    &mut rdpsnd,
                                    &mut rdpdr_stub,
                                    &mut dvc_mux,
                                    &display_control,
                                    &mut gfx_worker,
                                    &heard,
                                    &mut pdu_reader,
                                    &mut reader,
                                    &mut writer,
                                    &fb,
                                    &mut cmd_rx,
                                    &ev_tx,
                                )
                                .await?
                                {
                                    ReactivateOutcome::Active {
                                        width,
                                        height,
                                        unicode_input: uni,
                                        refresh_rect: rr,
                                        share_id: new_share_id,
                                    } => {
                                        cur_w = width;
                                        cur_h = height;
                                        unicode_input = uni;
                                        heard.set_limit(rr);
                                        probing = rr;
                                        share_id = new_share_id;
                                        prev_buttons = 0;
                                    }
                                    ReactivateOutcome::Exit => return Ok(()),
                                }
                                continue;
                            }
                            if pdu_type == (PDUTYPE_DATAPDU & 0x000F) && body.len() >= 18 {
                                let pdu_type2 = body[14];
                                let data_body = &body[18..];
                                match pdu_type2 {
                                    PDUTYPE2_UPDATE if data_body.len() >= 2 => {
                                        let upd_type = u16::from_le_bytes([data_body[0], data_body[1]]);
                                        if upd_type == UPDATETYPE_BITMAP
                                            && let Some(dirty) = apply_bitmap_update_with_planar(
                                                &data_body[2..],
                                                &fb,
                                                config.gfx,
                                            )?
                                        {
                                            send_frame_updated(&ev_tx, dirty);
                                        }
                                    }
                                    PDUTYPE2_SET_ERROR_INFO_PDU if data_body.len() >= 4 => {
                                        let code = u32::from_le_bytes([
                                            data_body[0],
                                            data_body[1],
                                            data_body[2],
                                            data_body[3],
                                        ]);
                                        if code != 0 {
                                            let _ = ev_tx
                                                .send(RemoteDesktopEvent::Disconnected(
                                                    DisconnectReason::Other(format!(
                                                        "RDP session ended (code 0x{code:08x})"
                                                    )),
                                                ))
                                                .await;
                                            return Ok(());
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }
            }
        }

        let _ = ev_tx
            .send(RemoteDesktopEvent::Disconnected(
                DisconnectReason::ServerClosed("Server closed the connection".into()),
            ))
            .await;
        Ok(())
    }
    .await;
    heard.typed(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote_desktop::{
        RemoteDesktopProtocol, RemoteDesktopSession, ResizeOutcome, ResizeResult,
    };
    use std::time::Duration;
    use tokio::net::TcpListener;

    /// On-screen check before v0.2.0: xrdp (0.10, Alpine) closed the connection right after TLS
    /// with "received wrong flags, likely decrypt not working". xrdp refuses a Client Info PDU
    /// whose flags lack any bit of its RDP_LOGON_NORMAL (INFO_MOUSE | INFO_DISABLECTRLALTDEL |
    /// INFO_UNICODE | INFO_MAXIMIZESHELL = 0x33); mstsc and FreeRDP always send all four.
    #[test]
    fn client_info_flags_carry_every_bit_xrdp_requires() {
        for pw in [None, Some(Zeroizing::new("pw".to_string()))] {
            let pdu = encode_client_info_pdu(Some("D"), Some("u"), pw.as_ref());
            assert_eq!(&pdu[0..4], &u32::from(SEC_INFO_PKT).to_le_bytes());
            let flags = u32::from_le_bytes([pdu[8], pdu[9], pdu[10], pdu[11]]);
            assert_eq!(flags & 0x33, 0x33, "flags {flags:#x}");
            assert_ne!(
                flags & 0x0100,
                0,
                "INFO_ENABLEWINDOWSKEY (0x100) must be set"
            );
            assert_eq!(
                flags & 0x0200,
                0,
                "bogus 0x200 compression bit must be clear"
            );
            assert_ne!(
                flags & 0x0008_0000,
                0,
                "INFO_NOAUDIOPLAYBACK must be set when audio is off"
            );
            assert_eq!(
                flags & 0x8 != 0,
                pw.is_some(),
                "INFO_AUTOLOGON only with a password"
            );

            // Verify Extended Info Packet (192 bytes) starts right after WorkingDir NUL.
            let dom_len = usize::from(u16::from_le_bytes([pdu[12], pdu[13]]));
            let usr_len = usize::from(u16::from_le_bytes([pdu[14], pdu[15]]));
            let pw_len = usize::from(u16::from_le_bytes([pdu[16], pdu[17]]));
            let ext_off = 4 + 18 + dom_len + 2 + usr_len + 2 + pw_len + 2 + 2 + 2;
            let ext = &pdu[ext_off..];
            assert_eq!(ext.len(), 192, "TS_EXTENDED_INFO_PACKET must be 192 bytes");
            assert_eq!(u16::from_le_bytes([ext[0], ext[1]]), 2, "AF_INET");
            assert_eq!(u16::from_le_bytes([ext[2], ext[3]]), 2, "cbClientAddress");
            assert_eq!(&ext[4..6], &[0, 0], "empty clientAddress NUL");
            assert_eq!(u16::from_le_bytes([ext[6], ext[7]]), 2, "cbClientDir");
            assert_eq!(&ext[8..10], &[0, 0], "empty clientDir NUL");
            assert!(ext[10..182].iter().all(|&b| b == 0), "172-byte timeZone");
            assert_eq!(&ext[182..186], &[0; 4], "clientSessionId");
            assert_eq!(&ext[186..190], &[0; 4], "performanceFlags");
            assert_eq!(&ext[190..192], &[0; 2], "cbAutoReconnectCookie");
        }

        // With audio enabled, INFO_NOAUDIOPLAYBACK is cleared.
        let pdu_audio = encode_client_info_pdu_with_audio(Some("D"), Some("u"), None, true);
        let flags_audio =
            u32::from_le_bytes([pdu_audio[8], pdu_audio[9], pdu_audio[10], pdu_audio[11]]);
        assert_eq!(flags_audio & 0x0008_0000, 0);
    }

    /// On-screen check before v0.2.0: after the logon, xrdp dropped the connection at the Confirm
    /// Active PDU ("TS_SHARECONTROLHEADER Not enough bytes in the stream: expected 6, remaining
    /// 4"): totalLength left out numberCapabilities and pad2Octets, so xrdp read the last 4 bytes
    /// as the start of another PDU. Every share PDU's totalLength must be its whole length.
    #[test]
    fn share_pdus_total_length_is_the_whole_pdu() {
        let pdus = [
            encode_confirm_active_pdu(0x1234, 1007, 1280, 720, false),
            encode_synchronize_pdu(0x1234, 1007),
            encode_control_pdu(0x1234, 1007, 4),
            encode_font_list_pdu(0x1234, 1007),
        ];
        for pdu in pdus {
            let total = usize::from(u16::from_le_bytes([pdu[0], pdu[1]]));
            assert_eq!(total, pdu.len());
        }
    }

    /// On-screen check before v0.2.0: xrdp then failed on the first bitmap ("truncated FGBG
    /// mask"). The client asked for a 32 bpp session, and compressed 32 bpp bitmaps are RDP 6.0
    /// planar (MS-RDPBCGR 2.2.9.1.1.3.1.2.2), not the interleaved RLE the decoder reads. The
    /// client must not ask for 32 bpp, and a compressed 32 bpp bitmap is refused by name.
    #[test]
    fn the_client_does_not_ask_for_32_bpp_and_refuses_planar_bitmaps() {
        let pdu = encode_mcs_connect_initial_with_channels(1280, 720, 1, &[]);
        let core = pdu
            .windows(4)
            .position(|w| w == [0x01, 0xC0, 0xD8, 0x00])
            .expect("CS_CORE header")
            + 4;
        let supported = u16::from_le_bytes([pdu[core + 138], pdu[core + 139]]);
        let early = u16::from_le_bytes([pdu[core + 140], pdu[core + 141]]);
        assert_eq!(supported & 0x0008, 0, "supportedColorDepths {supported:#x}");
        assert_eq!(early & 0x0002, 0, "earlyCapabilityFlags {early:#x}");
        assert_eq!(u16::from_le_bytes([pdu[core + 136], pdu[core + 137]]), 24);

        let err = rle_decode_bgra(&[0x10, 0x00, 0x00, 0x00], 4, 1, 32, false)
            .expect_err("32 bpp compressed is planar");
        assert!(format!("{err}").contains("planar"), "{err}");
    }

    /// On-screen check before v0.2.0: characters typed into an xterm over xrdp were drawn sheared.
    /// The RLE decoder took "first scanline" per pixel; the reference (MS-RDPBCGR 3.1.9 and the
    /// encoders) decides it once per order, so a run that starts on the first scanline writes
    /// black/foreground for its whole length even past it. Narrow glyph bitmaps hit this often.
    #[test]
    fn an_rle_order_that_starts_on_the_first_scanline_keeps_first_line_rules() {
        // REGULAR_FG_RUN of 8 pixels (0x20 | 8) in a 4x2 bitmap: all foreground (white).
        let out = rle_decode_bgra(&[0x28], 4, 2, 24, false).expect("decode");
        assert!(out.iter().all(|&b| b == 0xff), "{out:?}");
        // A 2-pixel BG run, then a 6-pixel FG run that crosses into the second row, then a BG run
        // starting on the second row: leaving the first line drops the foreground insert.
        let out = rle_decode_bgra(&[0x02, 0x26, 0x08], 4, 4, 24, false).expect("decode");
        // Bottom-up input: rows 0..1 decoded first; the flipped output's last row is row 0.
        let row = |r: usize| &out[(3 - r) * 16..(3 - r) * 16 + 16];
        assert_eq!(row(0)[0..8], [0, 0, 0, 0xff, 0, 0, 0, 0xff]);
        assert!(row(0)[8..].iter().all(|&b| b == 0xff));
        assert!(row(1).iter().all(|&b| b == 0xff));
        // The BG run on rows 2..3 copies the row above with no foreground pixel inserted.
        assert!(row(2).iter().all(|&b| b == 0xff), "{:?}", row(2));
        assert!(row(3).iter().all(|&b| b == 0xff));
    }

    #[derive(Default)]
    struct MemPins {
        map: Mutex<std::collections::HashMap<(String, u16), String>>,
        /// Reading fails (a busy or damaged store).
        unreadable: std::sync::atomic::AtomicBool,
    }

    impl CertPins for MemPins {
        fn pinned(&self, host: &str, port: u16) -> Result<Option<String>, String> {
            if self.unreadable.load(std::sync::atomic::Ordering::SeqCst) {
                return Err("store unreadable".into());
            }
            let m = self.map.lock().map_err(|_| "poisoned".to_string())?;
            Ok(m.get(&(host.to_string(), port)).cloned())
        }
        fn pin_if_absent(
            &self,
            host: &str,
            port: u16,
            fingerprint: &str,
        ) -> Result<PinOutcome, String> {
            let mut m = self.map.lock().map_err(|_| "poisoned".to_string())?;
            match m.get(&(host.to_string(), port)) {
                Some(old) => Ok(PinOutcome::Existing(old.clone())),
                None => {
                    m.insert((host.to_string(), port), fingerprint.to_string());
                    Ok(PinOutcome::Pinned)
                }
            }
        }
    }

    fn pinning_verifier(pins: Arc<MemPins>, port: u16) -> RdpCertVerifier {
        RdpCertVerifier {
            host: "rdp.example".into(),
            port,
            accept_self_signed: true,
            callback: None,
            pins: Some(pins),
            changed: Arc::new(Mutex::new(None)),
            first_use: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            matched: Arc::new(Mutex::new(None)),
            unreadable: Arc::new(Mutex::new(None)),
            untrusted: Arc::new(Mutex::new(None)),
            platform: None,
            provider: Arc::new(crate::tls_crypto_provider()),
        }
    }

    fn verify(v: &RdpCertVerifier, der: &[u8]) -> Result<ServerCertVerified, rustls::Error> {
        let name = ServerName::try_from("rdp.example").expect("name");
        v.verify_server_cert(
            &CertificateDer::from(der.to_vec()),
            &[],
            &name,
            &[],
            UnixTime::now(),
        )
    }

    fn as_dyn(p: &Arc<MemPins>) -> Arc<dyn CertPins> {
        Arc::clone(p) as Arc<dyn CertPins>
    }

    /// F-2: an accepted self-signed certificate is pinned on first use; a different one at the
    /// same host and port is refused (before any credential is sent), a matching one connects.
    #[tokio::test]
    async fn accepted_self_signed_certificate_is_pinned_and_another_one_is_refused() {
        let pins = Arc::new(MemPins::default());
        let v = pinning_verifier(Arc::clone(&pins), 3389);
        assert!(verify(&v, b"certificate A").is_ok(), "first use");
        commit_first_use(&as_dyn(&pins), "rdp.example", 3389, b"certificate A")
            .await
            .expect("pinned after the handshake");
        let v = pinning_verifier(Arc::clone(&pins), 3389);
        assert!(verify(&v, b"certificate A").is_ok(), "same certificate");
        assert!(
            !v.first_use.load(std::sync::atomic::Ordering::SeqCst),
            "a pinned host is not first use again"
        );
        let refused = verify(&v, b"certificate B");
        assert!(refused.is_err(), "certificate B must be refused");
        let seen = v.changed.lock().expect("lock").clone();
        let (old, new) = seen.expect("the change is recorded");
        assert_ne!(old, new);
        // The pin is not replaced by the refused certificate.
        assert_eq!(pins.pinned("rdp.example", 3389), Ok(Some(old)));
        // Another port is another host.
        let other = pinning_verifier(Arc::clone(&pins), 3390);
        assert!(verify(&other, b"certificate B").is_ok());
    }

    /// Review 1: a store that cannot be read is not "nothing pinned": the handshake is refused.
    #[test]
    fn an_unreadable_pin_store_refuses_the_handshake() {
        let pins = Arc::new(MemPins::default());
        pins.unreadable
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let v = pinning_verifier(Arc::clone(&pins), 3389);
        assert!(verify(&v, b"certificate A").is_err());
        assert!(
            pins.map.lock().expect("lock").is_empty(),
            "nothing is pinned by a handshake that could not check"
        );
    }

    /// C3: the session start learns what the pin store said, as a value: a first use reports the
    /// fingerprint that was pinned, a pinned match reports the matching one, and neither is
    /// invented when no pin was involved.
    #[tokio::test]
    async fn first_use_reports_the_pinned_fingerprint() {
        let pins = Arc::new(MemPins::default());
        let first = commit_first_use(&as_dyn(&pins), "rdp.example", 3389, b"certificate A")
            .await
            .expect("first use");
        assert_eq!(first, PinStatus::FirstUse(fingerprint_of(b"certificate A")));
        // Another connection pinned the very same certificate first: it matches.
        let again = commit_first_use(&as_dyn(&pins), "rdp.example", 3389, b"certificate A")
            .await
            .expect("same certificate");
        assert_eq!(again, PinStatus::Matched(fingerprint_of(b"certificate A")));

        // What `settle_pin` makes of what the verifier noted during the handshake.
        let state = |first_use: bool, matched: Option<&str>| PinState {
            changed: Arc::new(Mutex::new(None)),
            first_use: Arc::new(std::sync::atomic::AtomicBool::new(first_use)),
            matched: Arc::new(Mutex::new(matched.map(str::to_string))),
            unreadable: Arc::new(Mutex::new(None)),
            untrusted: Arc::new(Mutex::new(None)),
        };
        let pins2 = Arc::new(MemPins::default());
        let dynpins = as_dyn(&pins2);
        let st = settle_pin(&state(true, None), &dynpins, "h.example", 1, || {
            Some(b"certificate B".to_vec())
        })
        .await;
        assert_eq!(
            st,
            Ok(Some(PinStatus::FirstUse(fingerprint_of(b"certificate B"))))
        );
        assert_eq!(
            pins2.pinned("h.example", 1),
            Ok(Some(fingerprint_of(b"certificate B")))
        );
        let st = settle_pin(
            &state(false, Some("SHA256:x")),
            &dynpins,
            "h.example",
            1,
            || panic!("a matched pin needs no certificate"),
        )
        .await;
        assert_eq!(st, Ok(Some(PinStatus::Matched("SHA256:x".into()))));
        let st = settle_pin(&state(false, None), &dynpins, "h.example", 1, || None).await;
        assert_eq!(st, Ok(None));
        // A first use with no certificate to pin refuses the connection.
        let st = settle_pin(&state(true, None), &dynpins, "h.example", 2, || None).await;
        assert!(matches!(st, Err(RemoteDesktopError::TlsRejected(_))));
    }

    /// C3: checks the contract of `settle_and_report` (the report is sent as soon as the pin store
    /// has answered, and a refused first pin is `PinUnreadable`). It does NOT guard that
    /// `run_session` calls it before CredSSP: there is no TLS server fixture to drive that.
    #[tokio::test]
    async fn settle_and_report_sends_the_report_and_maps_a_refused_first_pin() {
        let (tx, mut rx) = mpsc::channel(4);
        let pins = Arc::new(MemPins::default());
        let state = PinState {
            changed: Arc::new(Mutex::new(None)),
            first_use: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            matched: Arc::new(Mutex::new(None)),
            unreadable: Arc::new(Mutex::new(None)),
            untrusted: Arc::new(Mutex::new(None)),
        };
        settle_and_report(&state, &as_dyn(&pins), "h.example", 1, &tx, || {
            Some(b"certificate C".to_vec())
        })
        .await
        .expect("settled");
        // The step that comes next in `run_session` (CredSSP) can fail; the report is already out.
        assert_eq!(
            rx.try_recv().ok(),
            Some(RemoteDesktopEvent::CertPin(PinStatus::FirstUse(
                fingerprint_of(b"certificate C")
            )))
        );
        // A pin store that refuses the first pin (a full list) is its own error, not a TLS one.
        struct Full;
        impl CertPins for Full {
            fn pinned(&self, _: &str, _: u16) -> Result<Option<String>, String> {
                Ok(None)
            }
            fn pin_if_absent(&self, _: &str, _: u16, _: &str) -> Result<PinOutcome, String> {
                Err("the list is full".into())
            }
        }
        let full: Arc<dyn CertPins> = Arc::new(Full);
        let err = settle_and_report(&state, &full, "h.example", 1, &tx, || {
            Some(b"certificate D".to_vec())
        })
        .await
        .expect_err("refused");
        assert!(
            matches!(err, RemoteDesktopError::PinUnreadable(_)),
            "{err:?}"
        );
        assert!(
            rx.try_recv().is_err(),
            "nothing is reported for a refused pin"
        );
    }

    /// C4: a pin that cannot be read is its own error, not a generic TLS failure.
    #[test]
    fn an_unreadable_pin_surfaces_as_pin_unreadable() {
        let pins = Arc::new(MemPins::default());
        pins.unreadable
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let v = pinning_verifier(Arc::clone(&pins), 3389);
        assert!(verify(&v, b"certificate A").is_err());
        let io = std::io::Error::other("handshake");
        let changed: ChangedSlot = Arc::new(Mutex::new(None));
        let err = tls_failure(&io, &changed, &v.unreadable, &v.untrusted);
        assert_eq!(
            err,
            RemoteDesktopError::PinUnreadable("store unreadable".into())
        );
        assert_eq!(
            DisconnectReason::from(&err),
            DisconnectReason::PinUnreadable("store unreadable".into())
        );
    }

    /// The verifier notes a matched pin for the session to report.
    #[test]
    fn a_matching_pin_is_noted_for_the_session() {
        let pins = Arc::new(MemPins::default());
        pins.map.lock().expect("lock").insert(
            ("rdp.example".into(), 3389),
            fingerprint_of(b"certificate A"),
        );
        let v = pinning_verifier(Arc::clone(&pins), 3389);
        assert!(verify(&v, b"certificate A").is_ok());
        assert_eq!(
            v.matched.lock().expect("lock").clone(),
            Some(fingerprint_of(b"certificate A"))
        );
        assert!(!v.first_use.load(std::sync::atomic::Ordering::SeqCst));
    }
    /// Review 1 (two tabs racing on first use): the second to commit finds the first one's pin; a
    /// different certificate is refused, never written over it.
    #[tokio::test]
    async fn a_racing_first_use_never_replaces_the_other_pin() {
        let pins = Arc::new(MemPins::default());
        commit_first_use(&as_dyn(&pins), "rdp.example", 3389, b"certificate A")
            .await
            .expect("first");
        let err = commit_first_use(&as_dyn(&pins), "rdp.example", 3389, b"certificate B")
            .await
            .expect_err("the second certificate is refused");
        assert!(
            matches!(err, RemoteDesktopError::CertChanged { .. }),
            "{err}"
        );
        assert_eq!(
            pins.pinned("rdp.example", 3389),
            Ok(Some(fingerprint_of(b"certificate A")))
        );
        // The same certificate again is fine.
        commit_first_use(&as_dyn(&pins), "rdp.example", 3389, b"certificate A")
            .await
            .expect("same certificate");
    }

    /// Review 3: the verifier only notes first use; the pin is written after the handshake.
    #[test]
    fn the_verifier_does_not_write_the_pin() {
        let pins = Arc::new(MemPins::default());
        let v = pinning_verifier(Arc::clone(&pins), 3389);
        assert!(verify(&v, b"certificate A").is_ok());
        assert!(v.first_use.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(pins.pinned("rdp.example", 3389), Ok(None));
    }

    /// Review 2: accepting a self-signed certificate without a pin store is refused, never
    /// "accept any certificate".
    #[test]
    fn accept_self_signed_without_pins_refuses_to_connect() {
        let cfg = RemoteDesktopConfig {
            protocol: RemoteDesktopProtocol::Rdp,
            host: "rdp.example".into(),
            tls_accept_self_signed: true,
            cert_pins: None,
            ..Default::default()
        };
        assert!(build_tls_connector(&cfg).is_err());
        // A verifier callback is an explicit replacement for the pins.
        let cb: CertVerifyCallback = Arc::new(|_| Ok(()));
        let cfg = RemoteDesktopConfig {
            cert_verifier: Some(cb),
            ..cfg
        };
        assert!(build_tls_connector(&cfg).is_ok());
    }

    #[test]
    fn a_pin_mismatch_surfaces_as_cert_changed_not_a_generic_tls_error() {
        let slot: ChangedSlot = Arc::new(Mutex::new(Some(("SHA256:a".into(), "SHA256:b".into()))));
        let io = std::io::Error::other("handshake");
        let unread: NoteSlot = Arc::new(Mutex::new(None));
        let no_cert: UntrustedSlot = Arc::new(Mutex::new(None));
        assert!(matches!(
            tls_failure(&io, &slot, &unread, &no_cert),
            RemoteDesktopError::CertChanged { .. }
        ));
        let none: ChangedSlot = Arc::new(Mutex::new(None));
        assert!(matches!(
            tls_failure(&io, &none, &unread, &no_cert),
            RemoteDesktopError::TlsRejected(_)
        ));
        // The system verifier refused a certificate: the error names it and says why (A3-6).
        let refused: UntrustedSlot = Arc::new(Mutex::new(Some((
            "SHA256:x".into(),
            CertFault::NotTrusted,
            "invalid peer certificate: UnknownIssuer".into(),
        ))));
        assert!(matches!(
            tls_failure(&io, &none, &unread, &refused),
            RemoteDesktopError::CertRejected {
                fault: CertFault::NotTrusted,
                ..
            }
        ));
    }

    /// A3-6: the kind of a refused certificate comes from the error's type.
    #[test]
    fn a_refused_certificate_is_sorted_by_the_errors_type() {
        use rustls::CertificateError as C;
        let f = |c: C| cert_fault_of(&rustls::Error::InvalidCertificate(c));
        assert_eq!(f(C::UnknownIssuer), CertFault::NotTrusted);
        assert_eq!(f(C::Expired), CertFault::Expired);
        assert_eq!(f(C::NotValidYet), CertFault::Expired);
        assert_eq!(f(C::NotValidForName), CertFault::WrongName);
        assert_eq!(f(C::Revoked), CertFault::Revoked);
        assert_eq!(f(C::BadSignature), CertFault::Invalid);
        assert_eq!(
            cert_fault_of(&rustls::Error::General("x".into())),
            CertFault::Invalid
        );
    }

    /// The client always asks for `drdynvc`, so whether the desktop follows the pane is decided at
    /// run time by the tab's Auto-resize toggle, never by what the session was opened with.
    #[test]
    fn drdynvc_is_requested_whatever_the_auto_resize_toggle_was() {
        for clipboard_mode in [
            RdpClipboardMode::Off,
            RdpClipboardMode::Manual,
            RdpClipboardMode::Bidirectional,
        ] {
            let cfg = RemoteDesktopConfig {
                protocol: RemoteDesktopProtocol::Rdp,
                clipboard_mode,
                ..Default::default()
            };
            let ch = requested_channels(&cfg);
            let idx = ch.drdynvc_idx.expect("drdynvc requested");
            assert_eq!(ch.svcs[idx].0, DRDYNVC_CHANNEL_NAME);
            assert_eq!(
                ch.cliprdr_idx.is_some(),
                clipboard_mode != RdpClipboardMode::Off
            );
        }
    }

    #[test]
    fn tpkt_and_x224_negotiation_encoding_and_failures() {
        let cr = encode_x224_connection_request(PROTOCOL_HYBRID | PROTOCOL_SSL, Some("alice"));
        assert_eq!(&cr[0..2], &[0x03, 0x00]);
        let total = u16::from_be_bytes([cr[2], cr[3]]) as usize;
        assert_eq!(total, cr.len());
        assert_eq!(cr[5], 0xE0);
        assert!(cr.windows(22).any(|w| w == b"Cookie: mstshash=alice"));

        // SSL Confirm
        let cc_ssl = [
            0x06, 0xD0, 0x00, 0x00, 0x12, 0x34, 0x00, 0x02, 0x00, 0x08, 0x00, 0x01, 0x00, 0x00,
            0x00,
        ];
        assert_eq!(
            parse_x224_connection_confirm(&cc_ssl).unwrap(),
            SelectedProtocol::Ssl
        );

        // Hybrid Confirm
        let cc_hybrid = [
            0x06, 0xD0, 0x00, 0x00, 0x12, 0x34, 0x00, 0x02, 0x00, 0x08, 0x00, 0x02, 0x00, 0x00,
            0x00,
        ];
        assert_eq!(
            parse_x224_connection_confirm(&cc_hybrid).unwrap(),
            SelectedProtocol::Hybrid
        );

        // NLA / CredSSP Failure
        let cc_nla = [
            0x06,
            0xD0,
            0x00,
            0x00,
            0x12,
            0x34,
            0x00,
            TYPE_RDP_NEG_FAILURE,
            0x00,
            0x08,
            0x00,
            0x05,
            0x00,
            0x00,
            0x00,
        ];
        let err = parse_x224_connection_confirm(&cc_nla).unwrap_err();
        assert_eq!(err.to_string(), "Server requires CredSSP/NLA");

        // SSL Required Failure
        let cc_tls = [
            0x06,
            0xD0,
            0x00,
            0x00,
            0x12,
            0x34,
            0x00,
            TYPE_RDP_NEG_FAILURE,
            0x00,
            0x08,
            0x00,
            0x01,
            0x00,
            0x00,
            0x00,
        ];
        assert!(
            parse_x224_connection_confirm(&cc_tls)
                .unwrap_err()
                .to_string()
                .contains("TLS")
        );
    }

    #[test]
    fn mcs_connect_initial_writes_server_selected_protocol_and_svc_channels() {
        let channels = [
            (CLIPRDR_CHANNEL_NAME, CLIPRDR_CHANNEL_OPTIONS),
            (DRDYNVC_CHANNEL_NAME, DRDYNVC_CHANNEL_OPTIONS),
        ];
        let init = encode_mcs_connect_initial_with_channels(1280, 720, PROTOCOL_HYBRID, &channels);
        assert_eq!(&init[0..2], &MCS_CONNECT_INITIAL_TAG.to_be_bytes());

        // Find CS_CORE block header (0xC001, len 216) and verify CS_CORE[208..212] == PROTOCOL_HYBRID
        let cs_core_hdr = [0x01u8, 0xC0, 216, 0x00];
        let core_pos = init
            .windows(4)
            .position(|w| w == cs_core_hdr)
            .expect("CS_CORE block not found");
        let core_body = &init[core_pos + 4..core_pos + 4 + 212];
        let selected_proto = u32::from_le_bytes([
            core_body[208],
            core_body[209],
            core_body[210],
            core_body[211],
        ]);
        assert_eq!(selected_proto, PROTOCOL_HYBRID);

        // Verify CS_NET contains both cliprdr\0 and drdynvc\0
        assert!(init.windows(8).any(|w| w == CLIPRDR_CHANNEL_NAME));
        assert!(init.windows(8).any(|w| w == DRDYNVC_CHANNEL_NAME));

        // Construct MCS Connect-Response containing SC_NET io_channel = 1005 + SVC channels [1006, 1007]
        let mut sc_blocks = Vec::new();
        push_gcc_block(
            &mut sc_blocks,
            SC_CORE,
            &[0x04, 0x00, 0x08, 0x00, 0x02, 0x00, 0x00, 0x00],
        );
        push_gcc_block(&mut sc_blocks, SC_SECURITY, &[0, 0, 0, 0, 0, 0, 0, 0]);
        let mut sc_net = Vec::new();
        sc_net.extend_from_slice(&1005u16.to_le_bytes()); // io_channel
        sc_net.extend_from_slice(&2u16.to_le_bytes()); // channelCount
        sc_net.extend_from_slice(&1006u16.to_le_bytes()); // cliprdr
        sc_net.extend_from_slice(&1007u16.to_le_bytes()); // drdynvc
        push_gcc_block(&mut sc_blocks, SC_NET, &sc_net);

        let mut gcc = Vec::from(
            &b"\x00\x05\x00\x14\x7c\x00\x01\x10\x14\x76\x0a\x01\x01\x00\x01\xc0\x00McDn"[..],
        );
        push_per_len(&mut gcc, sc_blocks.len());
        gcc.extend_from_slice(&sc_blocks);

        let mut body = Vec::new();
        body.extend_from_slice(&[0x0A, 0x01, 0x00]); // rt-successful
        body.extend_from_slice(&ber_integer(0));
        body.extend_from_slice(&ber_domain_params([34, 2, 0, 1, 0, 1, 65535, 2]));
        body.extend_from_slice(&ber_octet_string(&gcc));

        let mut resp = Vec::new();
        resp.extend_from_slice(&MCS_CONNECT_RESPONSE_TAG.to_be_bytes());
        ber_push_len(&mut resp, body.len());
        resp.extend_from_slice(&body);

        let mut x224 = vec![0x02, 0xF0, 0x80];
        x224.extend_from_slice(&resp);

        let info = decode_mcs_connect_response(&x224).unwrap();
        assert_eq!(info.io_channel, 1005);
        assert_eq!(info.channel_ids, vec![1006, 1007]);
    }

    #[test]
    fn rle_and_uncompressed_bitmaps_decode_into_framebuffer() {
        let fb = Arc::new(Mutex::new(Framebuffer::new(8, 8).unwrap()));

        // 1. Uncompressed 24-bpp 2x2 bottom-up at (0, 0)
        let mut upd = Vec::new();
        upd.extend_from_slice(&1u16.to_le_bytes()); // 1 rect
        upd.extend_from_slice(&0u16.to_le_bytes()); // left
        upd.extend_from_slice(&0u16.to_le_bytes()); // top
        upd.extend_from_slice(&1u16.to_le_bytes()); // right
        upd.extend_from_slice(&1u16.to_le_bytes()); // bottom
        upd.extend_from_slice(&2u16.to_le_bytes()); // width
        upd.extend_from_slice(&2u16.to_le_bytes()); // height
        upd.extend_from_slice(&24u16.to_le_bytes()); // bpp
        upd.extend_from_slice(&0u16.to_le_bytes()); // flags = uncompressed
        upd.extend_from_slice(&12u16.to_le_bytes());
        upd.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
        let dirty = apply_bitmap_update(&upd, &fb).unwrap().unwrap();
        assert_eq!(
            dirty,
            DirtyRect {
                x: 0,
                y: 0,
                width: 2,
                height: 2
            }
        );
        {
            let g = fb.lock().unwrap();
            assert_eq!(g.pixel_bgra(0, 0), Some([7, 8, 9, 255]));
            assert_eq!(g.pixel_bgra(1, 0), Some([10, 11, 12, 255]));
            assert_eq!(g.pixel_bgra(0, 1), Some([1, 2, 3, 255]));
            assert_eq!(g.pixel_bgra(1, 1), Some([4, 5, 6, 255]));
        }

        // 2. RLE 24-bpp 2x2 at (2, 2): COLOR_RUN of 4 pixels [0x11, 0x22, 0x33]
        let rle = [
            0x64u8, // REGULAR_COLOR_RUN (top3 = 3 -> 0x60 | 4)
            0x11, 0x22, 0x33,
        ];
        let mut rle_upd = Vec::new();
        rle_upd.extend_from_slice(&1u16.to_le_bytes());
        rle_upd.extend_from_slice(&2u16.to_le_bytes()); // left
        rle_upd.extend_from_slice(&2u16.to_le_bytes()); // top
        rle_upd.extend_from_slice(&3u16.to_le_bytes()); // right
        rle_upd.extend_from_slice(&3u16.to_le_bytes()); // bottom
        rle_upd.extend_from_slice(&2u16.to_le_bytes());
        rle_upd.extend_from_slice(&2u16.to_le_bytes());
        rle_upd.extend_from_slice(&24u16.to_le_bytes());
        rle_upd.extend_from_slice(&(BITMAP_COMPRESSION | NO_BITMAP_COMPRESSION_HDR).to_le_bytes());
        rle_upd.extend_from_slice(&(rle.len() as u16).to_le_bytes());
        rle_upd.extend_from_slice(&rle);
        apply_bitmap_update(&rle_upd, &fb).unwrap();
        let g = fb.lock().unwrap();
        assert_eq!(g.pixel_bgra(2, 2), Some([0x11, 0x22, 0x33, 0xff]));
        assert_eq!(g.pixel_bgra(3, 3), Some([0x11, 0x22, 0x33, 0xff]));
    }

    #[test]
    fn fastpath_scancode_and_mouse_encoding() {
        let down = encode_fastpath_scancode(0x53, true, true);
        assert_eq!(down, vec![0x04, 4, FASTPATH_INPUT_KBDFLAGS_EXTENDED, 0x53]);
        let up = encode_fastpath_scancode(0x53, true, false);
        assert_eq!(
            up,
            vec![
                0x04,
                4,
                FASTPATH_INPUT_KBDFLAGS_EXTENDED | FASTPATH_INPUT_KBDFLAGS_RELEASE,
                0x53
            ]
        );

        let mut prev = 0u8;
        let pkts = encode_fastpath_mouse(100, 200, 0x01, &mut prev);
        assert_eq!(pkts.len(), 1);
        assert_eq!(prev, 0x01);
        assert_eq!(pkts[0][2], FASTPATH_INPUT_EVENT_MOUSE << 5);
    }

    /// MS-RDPBCGR 2.2.8.1.1.3.1.1.3: the wheel rotation is 9 bits, sign-extended when
    /// PTRFLAGS_WHEEL_NEGATIVE is set. One notch is +120 up and -120 down, which is
    /// `0x0078` and `0x0100 | 0x0088` (-120 is 0x188 in nine bits, not 0x178 = -136).
    #[test]
    fn wheel_notch_is_exactly_120_in_both_directions() {
        fn rotation(flags: u16) -> i16 {
            let raw = flags & 0x01FF;
            if raw & 0x0100 != 0 {
                (raw | 0xFE00) as i16
            } else {
                raw as i16
            }
        }
        let mut prev = 0u8;
        let up = encode_fastpath_mouse(5, 6, 0x08, &mut prev);
        let down = encode_fastpath_mouse(5, 6, 0x10, &mut prev);
        let flags = |p: &[u8]| u16::from_le_bytes([p[3], p[4]]);
        assert_eq!(up.len(), 1);
        assert_eq!(down.len(), 1);
        assert_eq!(flags(&up[0]) & PTRFLAGS_WHEEL, PTRFLAGS_WHEEL);
        assert_eq!(rotation(flags(&up[0])), 120);
        assert_eq!(flags(&down[0]) & 0x01FF, 0x188);
        assert_eq!(rotation(flags(&down[0])), -120);
    }

    /// F28: RFB buttons 6 and 7 (bits 0x20 and 0x40) are the horizontal wheel: left is a negative
    /// notch, right a positive one, both with `PTRFLAGS_HWHEEL` (MS-RDPBCGR 2.2.8.1.1.3.1.1.3).
    #[test]
    fn horizontal_wheel_buttons_become_hwheel_events() {
        let flags = |p: &[u8]| u16::from_le_bytes([p[3], p[4]]);
        let mut prev = 0u8;
        let left = encode_fastpath_mouse(5, 6, 0x20, &mut prev);
        let right = encode_fastpath_mouse(5, 6, 0x40, &mut prev);
        assert_eq!(left.len(), 1);
        assert_eq!(right.len(), 1);
        assert_eq!(
            flags(&left[0]),
            PTRFLAGS_HWHEEL | PTRFLAGS_WHEEL_NEGATIVE | WHEEL_NOTCH_DOWN
        );
        assert_eq!(flags(&right[0]), PTRFLAGS_HWHEEL | WHEEL_NOTCH_UP);
        assert_eq!(prev, 0, "a wheel notch is no held button");
    }

    fn build_mcs_connect_response(io_channel: u16, svc_channels: &[u16]) -> Vec<u8> {
        let mut sc_blocks = Vec::new();
        push_gcc_block(
            &mut sc_blocks,
            SC_CORE,
            &[0x04, 0x00, 0x08, 0x00, 0x01, 0x00, 0x00, 0x00],
        );
        push_gcc_block(&mut sc_blocks, SC_SECURITY, &[0, 0, 0, 0, 0, 0, 0, 0]);
        let mut sc_net = Vec::new();
        sc_net.extend_from_slice(&io_channel.to_le_bytes());
        sc_net.extend_from_slice(&(svc_channels.len() as u16).to_le_bytes());
        for &ch in svc_channels {
            sc_net.extend_from_slice(&ch.to_le_bytes());
        }
        push_gcc_block(&mut sc_blocks, SC_NET, &sc_net);
        let mut gcc = Vec::from(
            &b"\x00\x05\x00\x14\x7c\x00\x01\x10\x14\x76\x0a\x01\x01\x00\x01\xc0\x00McDn"[..],
        );
        push_per_len(&mut gcc, sc_blocks.len());
        gcc.extend_from_slice(&sc_blocks);
        let mut mcs_body = Vec::new();
        mcs_body.extend_from_slice(&[0x0A, 0x01, 0x00]);
        mcs_body.extend_from_slice(&ber_integer(0));
        mcs_body.extend_from_slice(&ber_domain_params([34, 2, 0, 1, 0, 1, 65535, 2]));
        mcs_body.extend_from_slice(&ber_octet_string(&gcc));
        let mut mcs_resp = Vec::new();
        mcs_resp.extend_from_slice(&MCS_CONNECT_RESPONSE_TAG.to_be_bytes());
        ber_push_len(&mut mcs_resp, mcs_body.len());
        mcs_resp.extend_from_slice(&mcs_body);
        wrap_x224_data(&mcs_resp).unwrap()
    }

    fn build_demand_active_pdu(total_len: usize, share_id: u32) -> Vec<u8> {
        assert!(total_len >= 26);
        let mut da = Vec::with_capacity(total_len);
        da.extend_from_slice(&(total_len as u16).to_le_bytes());
        da.extend_from_slice(&(PDUTYPE_DEMANDACTIVEPDU | 0x0010).to_le_bytes());
        da.extend_from_slice(&1002u16.to_le_bytes());
        da.extend_from_slice(&share_id.to_le_bytes());
        da.extend_from_slice(&4u16.to_le_bytes()); // sourceDescLen
        let caps_payload_len = total_len - 26;
        da.extend_from_slice(&((4 + caps_payload_len) as u16).to_le_bytes()); // combinedCapsLen
        da.extend_from_slice(b"RDP\0");
        da.extend_from_slice(&0u16.to_le_bytes()); // numCaps
        da.extend_from_slice(&0u16.to_le_bytes()); // pad
        da.resize(total_len - 4, 0);
        da.extend_from_slice(&0u32.to_le_bytes()); // sessionId
        assert_eq!(da.len(), total_len);
        da
    }

    fn build_demand_active_with_bitmap_size(share_id: u32, w: u16, h: u16) -> Vec<u8> {
        let mut bmp_body = [0u8; 24];
        bmp_body[0..2].copy_from_slice(&24u16.to_le_bytes());
        bmp_body[8..10].copy_from_slice(&w.to_le_bytes());
        bmp_body[10..12].copy_from_slice(&h.to_le_bytes());
        let mut caps = Vec::new();
        push_cap(&mut caps, 0x0002, &bmp_body);

        let total_len = 26 + caps.len();
        let mut da = Vec::with_capacity(total_len);
        da.extend_from_slice(&(total_len as u16).to_le_bytes());
        da.extend_from_slice(&(PDUTYPE_DEMANDACTIVEPDU | 0x0010).to_le_bytes());
        da.extend_from_slice(&1002u16.to_le_bytes());
        da.extend_from_slice(&share_id.to_le_bytes());
        da.extend_from_slice(&4u16.to_le_bytes());
        da.extend_from_slice(&((4 + caps.len()) as u16).to_le_bytes());
        da.extend_from_slice(b"RDP\0");
        da.extend_from_slice(&1u16.to_le_bytes()); // numCaps = 1
        da.extend_from_slice(&0u16.to_le_bytes()); // pad
        da.extend_from_slice(&caps);
        da.extend_from_slice(&0u32.to_le_bytes()); // sessionId
        da
    }

    fn wrap_mcs_send_data_ind_on(channel_id: u16, payload: &[u8]) -> Vec<u8> {
        let mut ind = vec![
            MCS_SEND_DATA_IND,
            0x00,
            0x00,
            (channel_id >> 8) as u8,
            channel_id as u8,
            0x70,
        ];
        push_per_len(&mut ind, payload.len());
        ind.extend_from_slice(payload);
        wrap_x224_data(&ind).unwrap()
    }

    fn wrap_mcs_send_data_ind(payload: &[u8]) -> Vec<u8> {
        wrap_mcs_send_data_ind_on(1003, payload)
    }

    type ServeResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

    /// Fake server, after the caller has read the Connect-Initial: sends the MCS connect response
    /// (I/O channel 1003, the SC_NET ids `svc_ids`), reads Erect Domain + Attach User and confirms the
    /// attach as user 1005, then confirms one Channel Join per id in `joins`.
    async fn serve_mcs_setup<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
        r: &mut R,
        w: &mut W,
        svc_ids: &[u16],
        joins: &[u16],
    ) -> ServeResult {
        w.write_all(&build_mcs_connect_response(1003, svc_ids))
            .await?;
        read_pdu(r).await?;
        read_pdu(r).await?;
        w.write_all(&wrap_x224_data(&[MCS_ATTACH_USER_CFM, 0x00, 0x00, 0x05])?)
            .await?;
        for &chan in joins {
            read_pdu(r).await?;
            let mut cfm = vec![MCS_CHANNEL_JOIN_CFM, 0x00, 0x00, 0x05];
            cfm.extend_from_slice(&chan.to_be_bytes());
            cfm.extend_from_slice(&chan.to_be_bytes());
            w.write_all(&wrap_x224_data(&cfm)?).await?;
        }
        Ok(())
    }

    /// Fake server, after the Client Info PDU was read: sends the Demand Active `da` and reads the
    /// client's five answering PDUs.
    async fn serve_activation<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
        r: &mut R,
        w: &mut W,
        da: &[u8],
    ) -> ServeResult {
        w.write_all(&wrap_mcs_send_data_ind(da)).await?;
        for _ in 0..5 {
            read_pdu(r).await?;
        }
        Ok(())
    }

    fn decode_client_mcs_send_data_req(tpkt: &[u8]) -> (u16, Vec<u8>) {
        let mcs = &tpkt[3..];
        assert_eq!(mcs[0], MCS_SEND_DATA_REQ);
        let chan = u16::from_be_bytes([mcs[3], mcs[4]]);
        let (pos, len) = if (mcs[6] & 0x80) != 0 {
            (
                8usize,
                (usize::from(mcs[6] & 0x3F) << 8) | usize::from(mcs[7]),
            )
        } else {
            (7usize, usize::from(mcs[6]))
        };
        (chan, mcs[pos..pos + len].to_vec())
    }

    #[tokio::test]
    async fn oversized_packet_and_run_after_transport_mock_session() {
        let oversized_tpkt = [0x03u8, 0x00, 0x00, 0x02];
        let mut cursor = std::io::Cursor::new(oversized_tpkt);
        assert!(read_pdu(&mut cursor).await.is_err());

        let mut cursor2 = std::io::Cursor::new([0x00u8, 0x01]);
        assert!(read_pdu(&mut cursor2).await.is_err());

        let (srv_stream, cli_stream) = tokio::io::duplex(64 * 1024);
        let (srv_r, mut srv_w) = tokio::io::split(srv_stream);
        let (cli_r, cli_w) = tokio::io::split(cli_stream);

        let srv = tokio::spawn(async move {
            let mut srv_r = BufReader::new(srv_r);
            let _ = read_pdu(&mut srv_r).await.unwrap();
            serve_mcs_setup(&mut srv_r, &mut srv_w, &[], &[1006, 1003])
                .await
                .unwrap();

            let _ = read_pdu(&mut srv_r).await.unwrap();
            serve_activation(
                &mut srv_r,
                &mut srv_w,
                &build_demand_active_pdu(26, 0x0001_0001),
            )
            .await
            .unwrap();

            let mut bmp = Vec::new();
            bmp.extend_from_slice(&UPDATETYPE_BITMAP.to_le_bytes());
            bmp.extend_from_slice(&1u16.to_le_bytes());
            bmp.extend_from_slice(&0u16.to_le_bytes());
            bmp.extend_from_slice(&0u16.to_le_bytes());
            bmp.extend_from_slice(&0u16.to_le_bytes());
            bmp.extend_from_slice(&0u16.to_le_bytes());
            bmp.extend_from_slice(&1u16.to_le_bytes());
            bmp.extend_from_slice(&1u16.to_le_bytes());
            bmp.extend_from_slice(&24u16.to_le_bytes());
            bmp.extend_from_slice(&0u16.to_le_bytes());
            bmp.extend_from_slice(&3u16.to_le_bytes());
            bmp.extend_from_slice(&[0xAA, 0xBB, 0xCC]);

            let mut fp = Vec::new();
            fp.push(0x00);
            let total = 2 + 1 + 2 + bmp.len();
            fp.push(total as u8);
            fp.push(FASTPATH_UPDATETYPE_BITMAP);
            fp.extend_from_slice(&(bmp.len() as u16).to_le_bytes());
            fp.extend_from_slice(&bmp);
            srv_w.write_all(&fp).await.unwrap();

            let mut inp = [0u8; 4];
            srv_r.read_exact(&mut inp).await.unwrap();
            assert_eq!(inp, [0x04, 4, 0x00, 0x1E]);
        });

        let cfg = RemoteDesktopConfig {
            protocol: RemoteDesktopProtocol::Rdp,
            host: "127.0.0.1".into(),
            port: 3389,
            username: Some("tester".into()),
            domain: Some("WORKGROUP".into()),
            password: Some(Zeroizing::new("secret".into())),
            width: 8,
            height: 8,
            ..Default::default()
        };
        let fb = Arc::new(Mutex::new(Framebuffer::new(8, 8).unwrap()));
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let (ev_tx, mut ev_rx) = mpsc::channel(16);
        let fb_cli = Arc::clone(&fb);
        let cli_task = tokio::spawn(async move {
            run_after_transport(
                cfg,
                true,
                BufReader::new(cli_r),
                cli_w,
                fb_cli,
                cmd_rx,
                ev_tx,
            )
            .await
        });

        let mut got_connected = false;
        let mut got_pixel = false;
        while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(3), ev_rx.recv()).await {
            match ev {
                RemoteDesktopEvent::Connected {
                    width,
                    height,
                    security,
                    ..
                } => {
                    assert_eq!((width, height), (8, 8));
                    assert_eq!(
                        security,
                        Some(crate::remote_desktop::NegotiatedSecurity::Tls),
                        "run_after_transport negotiates plain TLS"
                    );
                    got_connected = true;
                }
                RemoteDesktopEvent::FrameUpdated { .. } => {
                    let g = fb.lock().unwrap();
                    assert_eq!(g.pixel_bgra(0, 0), Some([0xAA, 0xBB, 0xCC, 0xff]));
                    got_pixel = true;
                }
                RemoteDesktopEvent::Disconnected(_) => break,
                _ => {}
            }
            if got_connected && got_pixel {
                break;
            }
        }
        assert!(got_connected && got_pixel);
        cmd_tx
            .send(RemoteDesktopCommand::Key {
                keysym: 0,
                scancode: 0x1E,
                down: true,
            })
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), srv)
            .await
            .unwrap()
            .unwrap();
        let _ = cmd_tx.send(RemoteDesktopCommand::Disconnect).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), cli_task).await;
    }

    #[tokio::test]
    async fn run_session_refuses_plaintext_rdp_downgrade_and_honors_security_mode() {
        for (mode, expected_req) in [
            (RdpSecurityMode::Auto, PROTOCOL_HYBRID | PROTOCOL_SSL),
            (RdpSecurityMode::NlaOnly, PROTOCOL_HYBRID),
            (RdpSecurityMode::TlsOnly, PROTOCOL_SSL),
        ] {
            for send_neg_rsp in [true, false] {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let port = listener.local_addr().unwrap().port();
                let srv = tokio::spawn(async move {
                    let (mut sock, _) = listener.accept().await.unwrap();
                    let pdu = read_pdu(&mut sock).await.unwrap();
                    let IncomingPdu::Tpkt(cr) = pdu else {
                        panic!("expected TPKT CR");
                    };
                    let neg_req = &cr[cr.len() - 8..];
                    assert_eq!(neg_req[0], TYPE_RDP_NEG_REQ);
                    let requested =
                        u32::from_le_bytes([neg_req[4], neg_req[5], neg_req[6], neg_req[7]]);
                    assert_eq!(requested, expected_req);

                    let cc = if send_neg_rsp {
                        wrap_tpkt(&[
                            14,
                            0xD0,
                            0x00,
                            0x00,
                            0x12,
                            0x34,
                            0x00,
                            TYPE_RDP_NEG_RSP,
                            0x00,
                            0x08,
                            0x00,
                            0x00,
                            0x00,
                            0x00,
                            0x00,
                        ])
                        .unwrap()
                    } else {
                        wrap_tpkt(&[6, 0xD0, 0x00, 0x00, 0x12, 0x34, 0x00]).unwrap()
                    };
                    sock.write_all(&cc).await.unwrap();
                });

                let cfg = RemoteDesktopConfig {
                    protocol: RemoteDesktopProtocol::Rdp,
                    host: "127.0.0.1".into(),
                    port,
                    password: Some(Zeroizing::new("secret".into())),
                    security_mode: mode,
                    ..Default::default()
                };
                let (_session, mut ev_rx) = RemoteDesktopSession::connect(cfg).unwrap();
                let ev = tokio::time::timeout(Duration::from_secs(2), ev_rx.recv())
                    .await
                    .unwrap()
                    .unwrap();
                let expected_msg = if mode == RdpSecurityMode::NlaOnly {
                    "This server does not offer NLA (it chose standard RDP). Use Auto or TLS only."
                } else {
                    "Server refused TLS encryption; plaintext RDP is not allowed."
                };
                assert_eq!(
                    ev,
                    RemoteDesktopEvent::Disconnected(DisconnectReason::NegotiationFailed(
                        expected_msg.into()
                    ))
                );
                srv.await.unwrap();
            }
        }

        // NlaOnly rejects server choosing SSL-only
        {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let srv = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let _ = read_pdu(&mut sock).await.unwrap();
                let cc = wrap_tpkt(&[
                    14,
                    0xD0,
                    0x00,
                    0x00,
                    0x12,
                    0x34,
                    0x00,
                    TYPE_RDP_NEG_RSP,
                    0x00,
                    0x08,
                    0x00,
                    0x01,
                    0x00,
                    0x00,
                    0x00,
                ])
                .unwrap();
                sock.write_all(&cc).await.unwrap();
            });
            let cfg = RemoteDesktopConfig {
                protocol: RemoteDesktopProtocol::Rdp,
                host: "127.0.0.1".into(),
                port,
                security_mode: RdpSecurityMode::NlaOnly,
                ..Default::default()
            };
            let (_s, mut ev_rx) = RemoteDesktopSession::connect(cfg).unwrap();
            let ev = tokio::time::timeout(Duration::from_secs(2), ev_rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(
                ev,
                RemoteDesktopEvent::Disconnected(DisconnectReason::NegotiationFailed(ref m))
                    if m.contains("CredSSP/NLA")
            ));
            srv.await.unwrap();
        }

        // Direct call to run_after_transport with use_tls = false must also refuse.
        let (_s, cli) = tokio::io::duplex(256);
        let (cli_r, cli_w) = tokio::io::split(cli);
        let fb = Arc::new(Mutex::new(Framebuffer::new(8, 8).unwrap()));
        let (_cmd_tx, cmd_rx) = mpsc::channel(4);
        let (ev_tx, _ev_rx) = mpsc::channel(4);
        let err = run_after_transport(
            RemoteDesktopConfig::default(),
            false,
            BufReader::new(cli_r),
            cli_w,
            fb,
            cmd_rx,
            ev_tx,
        )
        .await
        .unwrap_err();
        assert_eq!(
            err,
            RemoteDesktopError::NegotiationFailed(
                "Server refused TLS encryption; plaintext RDP is not allowed.".into()
            )
        );
    }

    #[test]
    fn apply_bitmap_update_rejects_hostile_20byte_rect_and_enforces_pixel_budget() {
        let fb = Arc::new(Mutex::new(Framebuffer::new(16, 16).unwrap()));

        let mut hostile = Vec::with_capacity(20);
        hostile.extend_from_slice(&1u16.to_le_bytes());
        hostile.extend_from_slice(&0u16.to_le_bytes());
        hostile.extend_from_slice(&0u16.to_le_bytes());
        hostile.extend_from_slice(&65535u16.to_le_bytes());
        hostile.extend_from_slice(&65535u16.to_le_bytes());
        hostile.extend_from_slice(&65535u16.to_le_bytes());
        hostile.extend_from_slice(&65535u16.to_le_bytes());
        hostile.extend_from_slice(&24u16.to_le_bytes());
        hostile.extend_from_slice(&0u16.to_le_bytes());
        hostile.extend_from_slice(&0u16.to_le_bytes());
        assert_eq!(hostile.len(), 20);
        assert!(apply_bitmap_update(&hostile, &fb).is_err());

        let mut hostile2 = Vec::new();
        hostile2.extend_from_slice(&1u16.to_le_bytes());
        hostile2.extend_from_slice(&0u16.to_le_bytes());
        hostile2.extend_from_slice(&0u16.to_le_bytes());
        hostile2.extend_from_slice(&1u16.to_le_bytes());
        hostile2.extend_from_slice(&1u16.to_le_bytes());
        hostile2.extend_from_slice(&65535u16.to_le_bytes());
        hostile2.extend_from_slice(&65535u16.to_le_bytes());
        hostile2.extend_from_slice(&24u16.to_le_bytes());
        hostile2.extend_from_slice(&0u16.to_le_bytes());
        hostile2.extend_from_slice(&0u16.to_le_bytes());
        assert!(apply_bitmap_update(&hostile2, &fb).is_err());

        let big_fb = Arc::new(Mutex::new(Framebuffer::new(4096, 2048).unwrap()));
        let mut multi = Vec::new();
        multi.extend_from_slice(&3u16.to_le_bytes());
        for _ in 0..3 {
            multi.extend_from_slice(&0u16.to_le_bytes());
            multi.extend_from_slice(&0u16.to_le_bytes());
            multi.extend_from_slice(&4095u16.to_le_bytes());
            multi.extend_from_slice(&2047u16.to_le_bytes());
            multi.extend_from_slice(&4096u16.to_le_bytes());
            multi.extend_from_slice(&2048u16.to_le_bytes());
            multi.extend_from_slice(&24u16.to_le_bytes());
            multi
                .extend_from_slice(&(BITMAP_COMPRESSION | NO_BITMAP_COMPRESSION_HDR).to_le_bytes());
            multi.extend_from_slice(&0u16.to_le_bytes());
        }
        let err = apply_bitmap_update(&multi, &big_fb).unwrap_err();
        assert!(err.to_string().contains("pixel budget"), "{err}");
    }

    #[test]
    fn fastpath_rejects_mppc_compression_and_attach_user_rejects_overflow() {
        let fb = Arc::new(Mutex::new(Framebuffer::new(8, 8).unwrap()));
        let (ev_tx, _ev_rx) = mpsc::channel(4);
        let fp_payload = [
            0x80 | FASTPATH_UPDATETYPE_BITMAP,
            0x00,
            0x02,
            0x00,
            0x00,
            0x00,
        ];
        let mut fp = FastPathReassembler::new();
        let err = fp.process_payload(&fp_payload, &fb, &ev_tx).unwrap_err();
        assert!(err.to_string().contains("MPPC"), "{err}");

        let tpkt = [0x02, 0xF0, 0x80, MCS_ATTACH_USER_CFM, 0x00, 0xFF, 0xFF];
        assert!(decode_mcs_attach_user_confirm(&tpkt).is_err());
    }

    #[tokio::test]
    async fn rdp_demand_active_wait_loop_caps_iterations() {
        let (srv_stream, cli_stream) = tokio::io::duplex(64 * 1024);
        let (srv_r, mut srv_w) = tokio::io::split(srv_stream);
        let (cli_r, cli_w) = tokio::io::split(cli_stream);

        let srv = tokio::spawn(async move {
            let mut srv_r = BufReader::new(srv_r);
            let _ = read_pdu(&mut srv_r).await.unwrap();
            serve_mcs_setup(&mut srv_r, &mut srv_w, &[], &[1006, 1003])
                .await
                .unwrap();
            let _ = read_pdu(&mut srv_r).await.unwrap();

            let lic = license::test_support::error_alert(7);
            let pkt = wrap_mcs_send_data_ind(&lic);
            for _ in 0..=MAX_HANDSHAKE_PDUS {
                if srv_w.write_all(&pkt).await.is_err() {
                    break;
                }
            }
        });

        let fb = Arc::new(Mutex::new(Framebuffer::new(8, 8).unwrap()));
        let (_cmd_tx, cmd_rx) = mpsc::channel(4);
        let (ev_tx, _ev_rx) = mpsc::channel(4);
        let err = run_after_transport(
            RemoteDesktopConfig {
                width: 8,
                height: 8,
                ..Default::default()
            },
            true,
            BufReader::new(cli_r),
            cli_w,
            fb,
            cmd_rx,
            ev_tx,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("handshake limit"), "{err}");
        let _ = srv.await;
    }

    #[tokio::test]
    async fn rdp_connects_over_ipv6_loopback_tuple() {
        let Ok(listener) = TcpListener::bind("[::1]:0").await else {
            return;
        };
        let port = listener.local_addr().unwrap().port();
        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let _ = read_pdu(&mut sock).await.unwrap();
            let cc = wrap_tpkt(&[
                14,
                0xD0,
                0x00,
                0x00,
                0x12,
                0x34,
                0x00,
                TYPE_RDP_NEG_RSP,
                0x00,
                0x08,
                0x00,
                0x00,
                0x00,
                0x00,
                0x00,
            ])
            .unwrap();
            sock.write_all(&cc).await.unwrap();
        });

        let cfg = RemoteDesktopConfig {
            protocol: RemoteDesktopProtocol::Rdp,
            host: "::1".into(),
            port,
            ..Default::default()
        };
        let (_session, mut ev_rx) = RemoteDesktopSession::connect(cfg).unwrap();
        let ev = tokio::time::timeout(Duration::from_secs(2), ev_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            ev,
            RemoteDesktopEvent::Disconnected(DisconnectReason::NegotiationFailed(
                "Server refused TLS encryption; plaintext RDP is not allowed.".into()
            ))
        );
        let _ = srv.await;
    }

    /// A3-8: "NLA only" against a server that has no NLA and chose standard RDP says so, instead
    /// of "Server refused TLS encryption".
    #[tokio::test]
    async fn a3_8_nla_only_against_a_server_without_nla_names_the_real_reason() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let _ = read_pdu(&mut sock).await.unwrap();
            // RDP_NEG_RSP with selectedProtocol = 0 (standard RDP): the server has no NLA.
            let cc = wrap_tpkt(&[
                14,
                0xD0,
                0x00,
                0x00,
                0x12,
                0x34,
                0x00,
                TYPE_RDP_NEG_RSP,
                0x00,
                0x08,
                0x00,
                0x00,
                0x00,
                0x00,
                0x00,
            ])
            .unwrap();
            sock.write_all(&cc).await.unwrap();
        });
        let cfg = RemoteDesktopConfig {
            protocol: RemoteDesktopProtocol::Rdp,
            host: "127.0.0.1".into(),
            port,
            security_mode: RdpSecurityMode::NlaOnly,
            ..Default::default()
        };
        let (_session, mut ev_rx) = RemoteDesktopSession::connect(cfg).unwrap();
        let ev = tokio::time::timeout(Duration::from_secs(2), ev_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            ev,
            RemoteDesktopEvent::Disconnected(DisconnectReason::NegotiationFailed(
                "This server does not offer NLA (it chose standard RDP). Use Auto or TLS only."
                    .into()
            ))
        );
        let _ = srv.await;
    }

    #[test]
    fn demand_active_and_license_pdu_helpers_distinguish_bit7_lengths() {
        for len in [128usize, 160, 255, 384, 400, 511] {
            let da = build_demand_active_pdu(len, 0xDEAD_BEEF);
            assert_ne!(
                u16::from_le_bytes([da[0], da[1]]) & license::SEC_LICENSE_PKT,
                0
            );
            assert_eq!(parse_demand_active_share_id(&da), Some(0xDEAD_BEEF));
        }
        let lic = license::test_support::error_alert(7);
        assert_eq!(parse_demand_active_share_id(&lic), None);
        assert!(license::is_license_pdu(&lic));
    }

    #[tokio::test]
    async fn g1_rdp_handshake_accepts_demand_active_with_bit7_lengths_after_license_pdu() {
        tokio::time::timeout(Duration::from_secs(5), async {
            for total_len in [160usize, 400usize] {
                let (srv_stream, cli_stream) = tokio::io::duplex(64 * 1024);
                let (srv_r, mut srv_w) = tokio::io::split(srv_stream);
                let (cli_r, cli_w) = tokio::io::split(cli_stream);

                let srv = tokio::spawn(async move {
                    let mut srv_r = BufReader::new(srv_r);
                    let _ = read_pdu(&mut srv_r).await.unwrap();
                    serve_mcs_setup(&mut srv_r, &mut srv_w, &[], &[1006, 1003])
                        .await
                        .unwrap();
                    let _ = read_pdu(&mut srv_r).await.unwrap();

                    let lic = license::test_support::error_alert(7);
                    srv_w
                        .write_all(&wrap_mcs_send_data_ind(&lic))
                        .await
                        .unwrap();
                    let da = build_demand_active_pdu(total_len, 0x0001_0007);
                    srv_w.write_all(&wrap_mcs_send_data_ind(&da)).await.unwrap();

                    for _ in 0..5 {
                        let _ = read_pdu(&mut srv_r).await.unwrap();
                    }
                });

                let fb = Arc::new(Mutex::new(Framebuffer::new(8, 8).unwrap()));
                let (cmd_tx, cmd_rx) = mpsc::channel(8);
                let (ev_tx, mut ev_rx) = mpsc::channel(8);
                let cli_task = tokio::spawn(async move {
                    run_after_transport(
                        RemoteDesktopConfig {
                            width: 8,
                            height: 8,
                            ..Default::default()
                        },
                        true,
                        BufReader::new(cli_r),
                        cli_w,
                        fb,
                        cmd_rx,
                        ev_tx,
                    )
                    .await
                });

                let ev = tokio::time::timeout(Duration::from_secs(2), ev_rx.recv())
                    .await
                    .unwrap()
                    .unwrap();
                assert!(
                    matches!(ev, RemoteDesktopEvent::Connected { .. }),
                    "expected Connected for DemandActive len {total_len}, got {ev:?}"
                );
                tokio::time::timeout(Duration::from_secs(2), srv)
                    .await
                    .unwrap()
                    .unwrap();
                let _ = cmd_tx.send(RemoteDesktopCommand::Disconnect).await;
                let _ = tokio::time::timeout(Duration::from_secs(2), cli_task).await;
            }
        })
        .await
        .expect("g1_rdp_handshake test timed out");
    }

    /// Run the client against `server` over an in-memory pipe; returns the first event and the
    /// client task's result once the server script is done.
    async fn run_licensing_script<F, Fut>(
        server: F,
    ) -> (Option<RemoteDesktopEvent>, Result<(), RemoteDesktopError>)
    where
        F: FnOnce(
                BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
                tokio::io::WriteHalf<tokio::io::DuplexStream>,
            ) -> Fut
            + Send
            + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let (srv_stream, cli_stream) = tokio::io::duplex(64 * 1024);
        let (srv_r, srv_w) = tokio::io::split(srv_stream);
        let (cli_r, cli_w) = tokio::io::split(cli_stream);
        let srv = tokio::spawn(server(BufReader::new(srv_r), srv_w));
        let fb = Arc::new(Mutex::new(Framebuffer::new(8, 8).unwrap()));
        let (cmd_tx, cmd_rx) = mpsc::channel(8);
        let (ev_tx, mut ev_rx) = mpsc::channel(8);
        let cli = tokio::spawn(async move {
            run_after_transport(
                RemoteDesktopConfig {
                    width: 8,
                    height: 8,
                    username: Some("neko".into()),
                    ..Default::default()
                },
                true,
                BufReader::new(cli_r),
                cli_w,
                fb,
                cmd_rx,
                ev_tx,
            )
            .await
        });
        let first = tokio::time::timeout(Duration::from_secs(3), ev_rx.recv())
            .await
            .ok()
            .flatten();
        let _ = tokio::time::timeout(Duration::from_secs(3), srv).await;
        let _ = cmd_tx.send(RemoteDesktopCommand::Disconnect).await;
        let res = tokio::time::timeout(Duration::from_secs(3), cli)
            .await
            .expect("client task ends")
            .expect("client task does not panic");
        (first, res)
    }

    /// The server side up to and including the Client Info PDU.
    async fn serve_until_client_info<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
        r: &mut R,
        w: &mut W,
    ) {
        let _ = read_pdu(r).await.unwrap();
        serve_mcs_setup(r, w, &[], &[1006, 1003]).await.unwrap();
        let _ = read_pdu(r).await.unwrap();
    }

    /// Reads the client's next PDU within a second; `None` when it never answers.
    async fn read_client_license_answer<R: AsyncRead + Unpin>(r: &mut R) -> Option<Vec<u8>> {
        let pdu = tokio::time::timeout(Duration::from_secs(1), read_pdu(r))
            .await
            .ok()?
            .ok()?;
        let IncomingPdu::Tpkt(t) = pdu else {
            return None;
        };
        Some(decode_client_mcs_send_data_req(&t).1)
    }

    #[tokio::test]
    async fn a3_1_xrdp_license_request_is_answered_and_demand_active_follows() {
        use license::test_support::*;
        let (first, res) = run_licensing_script(|mut r, mut w| async move {
            serve_until_client_info(&mut r, &mut w).await;
            w.write_all(&wrap_mcs_send_data_ind(&license_request(
                &proprietary_certificate(),
            )))
            .await
            .unwrap();
            let answer = read_client_license_answer(&mut r)
                .await
                .expect("the client answers the license request");
            let req = decode_new_license_request(&answer);
            assert_eq!(req.user, b"neko\0");
            // xrdp answers with the "valid client" alert, then Demand Active.
            w.write_all(&wrap_mcs_send_data_ind(&error_alert(7)))
                .await
                .unwrap();
            let _ =
                serve_activation(&mut r, &mut w, &build_demand_active_pdu(26, 0x0001_0007)).await;
        })
        .await;
        assert!(
            matches!(first, Some(RemoteDesktopEvent::Connected { .. })),
            "expected Connected, got {first:?} / {res:?}"
        );
    }

    #[tokio::test]
    async fn a3_1_platform_challenge_is_answered_before_demand_active() {
        use license::test_support::*;
        let (first, res) = run_licensing_script(|mut r, mut w| async move {
            serve_until_client_info(&mut r, &mut w).await;
            w.write_all(&wrap_mcs_send_data_ind(&license_request(
                &proprietary_certificate(),
            )))
            .await
            .unwrap();
            let answer = read_client_license_answer(&mut r).await.expect("answer 1");
            let req = decode_new_license_request(&answer);
            let keys =
                license::LicenseKeys::derive(&req.premaster, &req.client_random, &SERVER_RANDOM);
            w.write_all(&wrap_mcs_send_data_ind(&platform_challenge(
                &keys, b"TEST\0",
            )))
            .await
            .unwrap();
            let resp = read_client_license_answer(&mut r).await.expect("answer 2");
            assert_eq!(
                check_challenge_response(&keys, &resp, &req.machine),
                b"TEST\0"
            );
            w.write_all(&wrap_mcs_send_data_ind(&simple(0x03)))
                .await
                .unwrap();
            let _ =
                serve_activation(&mut r, &mut w, &build_demand_active_pdu(26, 0x0001_0008)).await;
        })
        .await;
        assert!(
            matches!(first, Some(RemoteDesktopEvent::Connected { .. })),
            "expected Connected, got {first:?} / {res:?}"
        );
    }

    /// A Windows server without a license server sends an error code with ST_NO_TRANSITION and
    /// goes on: that must reach Demand Active, not end in the named error.
    #[tokio::test]
    async fn a3_1_an_error_code_with_no_transition_goes_on_to_demand_active() {
        use license::test_support::*;
        let (first, res) = run_licensing_script(|mut r, mut w| async move {
            serve_until_client_info(&mut r, &mut w).await;
            w.write_all(&wrap_mcs_send_data_ind(&license_request(
                &proprietary_certificate(),
            )))
            .await
            .unwrap();
            let _ = read_client_license_answer(&mut r).await.expect("answer");
            // ERR_NO_LICENSE_SERVER (6) with ST_NO_TRANSITION (2).
            w.write_all(&wrap_mcs_send_data_ind(&error_alert_with(6, 2)))
                .await
                .unwrap();
            let _ =
                serve_activation(&mut r, &mut w, &build_demand_active_pdu(26, 0x0001_0009)).await;
        })
        .await;
        assert!(
            matches!(first, Some(RemoteDesktopEvent::Connected { .. })),
            "expected Connected, got {first:?} / {res:?}"
        );
    }

    #[tokio::test]
    async fn a3_1_a_refused_license_names_the_problem_instead_of_timing_out() {
        use license::test_support::*;
        let (_first, res) = run_licensing_script(|mut r, mut w| async move {
            serve_until_client_info(&mut r, &mut w).await;
            w.write_all(&wrap_mcs_send_data_ind(&error_alert_with(2, 1)))
                .await
                .unwrap();
            // Keep the pipe open: the client must give up on its own.
            tokio::time::sleep(Duration::from_millis(500)).await;
            drop(r);
        })
        .await;
        let err = res.expect_err("the handshake fails");
        assert!(
            err.to_string().contains(license::LICENSING_UNSUPPORTED),
            "{err}"
        );
    }

    #[tokio::test]
    async fn g4_rdp_set_view_only_releases_held_buttons_and_resets_prev_buttons() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let (srv_stream, cli_stream) = tokio::io::duplex(64 * 1024);
            let (srv_r, mut srv_w) = tokio::io::split(srv_stream);
            let (cli_r, cli_w) = tokio::io::split(cli_stream);

            let srv = tokio::spawn(async move {
                let mut srv_r = BufReader::new(srv_r);
                let _ = read_pdu(&mut srv_r).await.unwrap();
                serve_mcs_setup(&mut srv_r, &mut srv_w, &[], &[1006, 1003])
                    .await
                    .unwrap();
                let _ = read_pdu(&mut srv_r).await.unwrap();
                serve_activation(
                    &mut srv_r,
                    &mut srv_w,
                    &build_demand_active_pdu(26, 0x0001_0001),
                )
                .await
                .unwrap();

                let mut pkts = Vec::new();
                for _ in 0..3 {
                    let mut buf = [0u8; 9];
                    srv_r.read_exact(&mut buf).await.unwrap();
                    pkts.push(buf);
                }
                pkts
            });

            let fb = Arc::new(Mutex::new(Framebuffer::new(64, 64).unwrap()));
            let (cmd_tx, cmd_rx) = mpsc::channel(16);
            let (ev_tx, mut ev_rx) = mpsc::channel(16);
            let cli_task = tokio::spawn(async move {
                run_after_transport(
                    RemoteDesktopConfig {
                        width: 64,
                        height: 64,
                        ..Default::default()
                    },
                    true,
                    BufReader::new(cli_r),
                    cli_w,
                    fb,
                    cmd_rx,
                    ev_tx,
                )
                .await
            });

            let ev = tokio::time::timeout(Duration::from_secs(2), ev_rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(ev, RemoteDesktopEvent::Connected { .. }));

            cmd_tx
                .send(RemoteDesktopCommand::Pointer {
                    x: 10,
                    y: 20,
                    buttons: 0x01,
                })
                .await
                .unwrap();
            cmd_tx
                .send(RemoteDesktopCommand::SetViewOnly(true))
                .await
                .unwrap();
            cmd_tx
                .send(RemoteDesktopCommand::SetViewOnly(false))
                .await
                .unwrap();
            cmd_tx
                .send(RemoteDesktopCommand::Pointer {
                    x: 10,
                    y: 20,
                    buttons: 0x01,
                })
                .await
                .unwrap();

            let pkts = tokio::time::timeout(Duration::from_secs(2), srv)
                .await
                .unwrap()
                .unwrap();
            let flags0 = u16::from_le_bytes([pkts[0][3], pkts[0][4]]);
            let flags1 = u16::from_le_bytes([pkts[1][3], pkts[1][4]]);
            let flags2 = u16::from_le_bytes([pkts[2][3], pkts[2][4]]);
            assert_eq!(flags0, PTRFLAGS_BUTTON1 | PTRFLAGS_DOWN);
            assert_eq!(flags1, PTRFLAGS_BUTTON1);
            assert_eq!(flags2, PTRFLAGS_BUTTON1 | PTRFLAGS_DOWN);

            let _ = cmd_tx.send(RemoteDesktopCommand::Disconnect).await;
            let _ = tokio::time::timeout(Duration::from_secs(2), cli_task).await;
        })
        .await
        .expect("g4 test timed out");
    }

    #[tokio::test]
    async fn end_to_end_cliprdr_display_control_and_deactivation_reactivation() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let (srv_stream, cli_stream) = tokio::io::duplex(128 * 1024);
            let (srv_r, mut srv_w) = tokio::io::split(srv_stream);
            let (cli_r, cli_w) = tokio::io::split(cli_stream);

            const CLIP_CHAN: u16 = 1004;
            const DVC_CHAN: u16 = 1005;

            let srv = tokio::spawn(async move {
                let mut srv_r = BufReader::new(srv_r);

                // 1. Verify MCS Connect-Initial carries PROTOCOL_HYBRID in CS_CORE[208..212]
                //    and requests cliprdr\0 + drdynvc\0 in CS_NET.
                let IncomingPdu::Tpkt(ci) = read_pdu(&mut srv_r).await.unwrap() else {
                    panic!("expected Connect-Initial");
                };
                let cs_core_hdr = [0x01u8, 0xC0, 216, 0x00];
                let core_pos = ci.windows(4).position(|w| w == cs_core_hdr).unwrap();
                let sel_proto = u32::from_le_bytes([
                    ci[core_pos + 4 + 208],
                    ci[core_pos + 4 + 209],
                    ci[core_pos + 4 + 210],
                    ci[core_pos + 4 + 211],
                ]);
                assert_eq!(sel_proto, PROTOCOL_HYBRID);
                assert!(ci.windows(8).any(|w| w == CLIPRDR_CHANNEL_NAME));
                assert!(ci.windows(8).any(|w| w == DRDYNVC_CHANNEL_NAME));

                serve_mcs_setup(
                    &mut srv_r,
                    &mut srv_w,
                    &[CLIP_CHAN, DVC_CHAN],
                    &[1006, 1003, CLIP_CHAN, DVC_CHAN], // user, io, cliprdr, drdynvc
                )
                .await
                .unwrap();

                // Client Info PDU: verify INFO_AUTOLOGON (0x0008) is NOT set under Hybrid NLA!
                let IncomingPdu::Tpkt(info_tpkt) = read_pdu(&mut srv_r).await.unwrap() else {
                    panic!("expected Client Info");
                };
                let (info_chan, info_body) = decode_client_mcs_send_data_req(&info_tpkt);
                assert_eq!(info_chan, 1003);
                let info_flags =
                    u32::from_le_bytes([info_body[8], info_body[9], info_body[10], info_body[11]]);
                assert_eq!(
                    info_flags & 0x0000_0008,
                    0,
                    "INFO_AUTOLOGON must be clear for Hybrid"
                );

                // Initial Demand Active (800x600)
                let da1 = build_demand_active_with_bitmap_size(0x0001_0001, 800, 600);
                srv_w
                    .write_all(&wrap_mcs_send_data_ind(&da1))
                    .await
                    .unwrap();
                for _ in 0..5 {
                    let _ = read_pdu(&mut srv_r).await.unwrap();
                }

                // 2. CLIPRDR handshake + server -> client text
                let mon_ready = cliprdr::chunk_svc_pdu(&[1, 0, 0, 0, 0, 0, 0, 0], 0)
                    .pop()
                    .unwrap();
                srv_w
                    .write_all(&wrap_mcs_send_data_ind_on(CLIP_CHAN, &mon_ready))
                    .await
                    .unwrap();
                // Client replies CB_CLIP_CAPS + empty CB_FORMAT_LIST
                for _ in 0..2 {
                    let IncomingPdu::Tpkt(t) = read_pdu(&mut srv_r).await.unwrap() else {
                        panic!("expected cliprdr handshake PDU");
                    };
                    let (ch, _) = decode_client_mcs_send_data_req(&t);
                    assert_eq!(ch, CLIP_CHAN);
                }

                // Server announces CF_UNICODETEXT
                let mut fmt_list = vec![2, 0, 0, 0, 36, 0, 0, 0];
                fmt_list.extend_from_slice(&13u32.to_le_bytes());
                fmt_list.extend_from_slice(&[0u8; 32]);
                let svc_fl = cliprdr::chunk_svc_pdu(&fmt_list, 0).pop().unwrap();
                srv_w
                    .write_all(&wrap_mcs_send_data_ind_on(CLIP_CHAN, &svc_fl))
                    .await
                    .unwrap();
                // Client sends CB_FORMAT_LIST_RESPONSE + CB_FORMAT_DATA_REQUEST
                for _ in 0..2 {
                    let _ = read_pdu(&mut srv_r).await.unwrap();
                }
                // Server replies with "hi from rdp" in UTF-16LE
                let mut txt: Vec<u8> = "hi from rdp\0"
                    .encode_utf16()
                    .flat_map(u16::to_le_bytes)
                    .collect();
                let mut resp = Vec::new();
                resp.extend_from_slice(&5u16.to_le_bytes()); // CB_FORMAT_DATA_RESPONSE
                resp.extend_from_slice(&1u16.to_le_bytes()); // CB_RESPONSE_OK
                resp.extend_from_slice(&(txt.len() as u32).to_le_bytes());
                resp.append(&mut txt);
                let svc_resp = cliprdr::chunk_svc_pdu(&resp, 0).pop().unwrap();
                srv_w
                    .write_all(&wrap_mcs_send_data_ind_on(CLIP_CHAN, &svc_resp))
                    .await
                    .unwrap();

                // 3. DisplayControl DVC negotiation
                let dvc_caps = cliprdr::chunk_svc_pdu(&[0x50, 0x00, 0x02, 0x00], 0)
                    .pop()
                    .unwrap();
                srv_w
                    .write_all(&wrap_mcs_send_data_ind_on(DVC_CHAN, &dvc_caps))
                    .await
                    .unwrap();
                let _ = read_pdu(&mut srv_r).await.unwrap(); // client caps rsp

                let mut dvc_create = vec![0x10u8, 1]; // CREATE, chan 1
                dvc_create.extend_from_slice(display_control::DISPLAY_CONTROL_DVC_NAME.as_bytes());
                dvc_create.push(0);
                let svc_create = cliprdr::chunk_svc_pdu(&dvc_create, 0).pop().unwrap();
                srv_w
                    .write_all(&wrap_mcs_send_data_ind_on(DVC_CHAN, &svc_create))
                    .await
                    .unwrap();
                let _ = read_pdu(&mut srv_r).await.unwrap(); // client create rsp

                let mut disp_caps = vec![0x30u8, 1]; // DYNVC_DATA, chan 1
                disp_caps.extend_from_slice(&5u32.to_le_bytes()); // DISPLAYCONTROL_PDU_TYPE_CAPS
                disp_caps.extend_from_slice(&20u32.to_le_bytes());
                disp_caps.extend_from_slice(&1u32.to_le_bytes());
                disp_caps.extend_from_slice(&3840u32.to_le_bytes());
                disp_caps.extend_from_slice(&2160u32.to_le_bytes());
                let svc_dc = cliprdr::chunk_svc_pdu(&disp_caps, 0).pop().unwrap();
                srv_w
                    .write_all(&wrap_mcs_send_data_ind_on(DVC_CHAN, &svc_dc))
                    .await
                    .unwrap();

                // 4. Read client's DISPLAYCONTROL_MONITOR_LAYOUT_PDU for RequestResize(1441, 900)
                let IncomingPdu::Tpkt(layout_tpkt) = read_pdu(&mut srv_r).await.unwrap() else {
                    panic!("expected Monitor Layout PDU");
                };
                let (lchan, lbody) = decode_client_mcs_send_data_req(&layout_tpkt);
                assert_eq!(lchan, DVC_CHAN);
                // 8-byte SVC hdr + 2-byte DVC DATA hdr + 28-byte offset to Width
                let req_w = u32::from_le_bytes([lbody[38], lbody[39], lbody[40], lbody[41]]);
                let req_h = u32::from_le_bytes([lbody[42], lbody[43], lbody[44], lbody[45]]);
                assert_eq!((req_w, req_h), (1440, 900));

                // 5. Server triggers Deactivation-Reactivation to 1440x900
                let mut deact = Vec::new();
                deact.extend_from_slice(&14u16.to_le_bytes());
                deact.extend_from_slice(&(PDUTYPE_DEACTIVATEALLPDU | 0x0010).to_le_bytes());
                deact.extend_from_slice(&1002u16.to_le_bytes());
                deact.extend_from_slice(&0x0001_0001u32.to_le_bytes());
                deact.extend_from_slice(&4u16.to_le_bytes());
                deact.extend_from_slice(&[0u8; 2]);
                srv_w
                    .write_all(&wrap_mcs_send_data_ind(&deact))
                    .await
                    .unwrap();

                let da2 = build_demand_active_with_bitmap_size(0x0001_0002, 1440, 900);
                srv_w
                    .write_all(&wrap_mcs_send_data_ind(&da2))
                    .await
                    .unwrap();
                // Client re-sends 5 activation PDUs
                for _ in 0..5 {
                    let _ = read_pdu(&mut srv_r).await.unwrap();
                }
            });

            let cfg = RemoteDesktopConfig {
                protocol: RemoteDesktopProtocol::Rdp,
                host: "127.0.0.1".into(),
                port: 3389,
                username: Some("alice".into()),
                password: Some(Zeroizing::new("secret".into())),
                width: 800,
                height: 600,
                clipboard_mode: RdpClipboardMode::Bidirectional,
                ..Default::default()
            };
            let fb = Arc::new(Mutex::new(Framebuffer::new(800, 600).unwrap()));
            let (cmd_tx, cmd_rx) = mpsc::channel(16);
            let (ev_tx, mut ev_rx) = mpsc::channel(16);
            let fb_cli = Arc::clone(&fb);
            let cli_task = tokio::spawn(async move {
                run_after_transport_with_protocol(
                    cfg,
                    PROTOCOL_HYBRID,
                    BufReader::new(cli_r),
                    cli_w,
                    fb_cli,
                    cmd_rx,
                    ev_tx,
                )
                .await
            });

            let mut got_connected = false;
            let mut got_clip = false;
            let mut got_dvc_supported = false;
            let mut got_resized = false;
            while let Ok(Some(ev)) =
                tokio::time::timeout(Duration::from_secs(3), ev_rx.recv()).await
            {
                match ev {
                    RemoteDesktopEvent::Connected { security, .. } => {
                        assert_eq!(
                            security,
                            Some(crate::remote_desktop::NegotiatedSecurity::Nla),
                            "PROTOCOL_HYBRID is reported as NLA"
                        );
                        got_connected = true;
                    }
                    RemoteDesktopEvent::ServerClipboard(t) => {
                        assert_eq!(t, "hi from rdp");
                        got_clip = true;
                    }
                    RemoteDesktopEvent::DynamicResizeSupported(true) => {
                        got_dvc_supported = true;
                        cmd_tx
                            .send(RemoteDesktopCommand::RequestResize {
                                width: 1441,
                                height: 900,
                                id: 0,
                            })
                            .await
                            .unwrap();
                    }
                    RemoteDesktopEvent::Resized { width, height } => {
                        assert_eq!((width, height), (1440, 900));
                        let g = fb.lock().unwrap();
                        assert_eq!((g.width(), g.height()), (1440, 900));
                        got_resized = true;
                        break;
                    }
                    RemoteDesktopEvent::Disconnected(r) => panic!("unexpected disconnect: {r:?}"),
                    _ => {}
                }
            }
            assert!(got_connected && got_clip && got_dvc_supported && got_resized);
            tokio::time::timeout(Duration::from_secs(2), srv)
                .await
                .unwrap()
                .unwrap();
            let _ = cmd_tx.send(RemoteDesktopCommand::Disconnect).await;
            let _ = tokio::time::timeout(Duration::from_secs(2), cli_task).await;
        })
        .await
        .expect("end_to_end test timed out");
    }

    #[tokio::test]
    async fn deactivation_followed_by_clean_eof_reports_server_closed() {
        let (srv_stream, cli_stream) = tokio::io::duplex(64 * 1024);
        let (srv_r, mut srv_w) = tokio::io::split(srv_stream);
        let (cli_r, cli_w) = tokio::io::split(cli_stream);

        let srv = tokio::spawn(async move {
            let mut srv_r = BufReader::new(srv_r);
            let _ = read_pdu(&mut srv_r).await.unwrap();
            serve_mcs_setup(&mut srv_r, &mut srv_w, &[], &[1006, 1003])
                .await
                .unwrap();
            let _ = read_pdu(&mut srv_r).await.unwrap();
            serve_activation(
                &mut srv_r,
                &mut srv_w,
                &build_demand_active_pdu(26, 0x0001_0001),
            )
            .await
            .unwrap();
            // Send Deactivate All then immediately drop socket (logoff)
            let mut deact = Vec::new();
            deact.extend_from_slice(&14u16.to_le_bytes());
            deact.extend_from_slice(&(PDUTYPE_DEACTIVATEALLPDU | 0x0010).to_le_bytes());
            deact.extend_from_slice(&1002u16.to_le_bytes());
            deact.extend_from_slice(&0x0001_0001u32.to_le_bytes());
            deact.extend_from_slice(&4u16.to_le_bytes());
            deact.extend_from_slice(&[0u8; 2]);
            srv_w
                .write_all(&wrap_mcs_send_data_ind(&deact))
                .await
                .unwrap();
            drop(srv_w);
        });

        let fb = Arc::new(Mutex::new(Framebuffer::new(64, 64).unwrap()));
        let (_cmd_tx, cmd_rx) = mpsc::channel(8);
        let (ev_tx, mut ev_rx) = mpsc::channel(8);
        let cli_task = tokio::spawn(async move {
            run_after_transport(
                RemoteDesktopConfig {
                    width: 64,
                    height: 64,
                    ..Default::default()
                },
                true,
                BufReader::new(cli_r),
                cli_w,
                fb,
                cmd_rx,
                ev_tx,
            )
            .await
        });

        let _ = ev_rx.recv().await; // Connected
        let ev = tokio::time::timeout(Duration::from_secs(2), ev_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(
                ev,
                RemoteDesktopEvent::Disconnected(DisconnectReason::ServerClosed(_))
            ),
            "expected ServerClosed, got {ev:?}"
        );
        let _ = srv.await;
        let _ = cli_task.await;
    }

    #[test]
    fn parse_x224_rejects_unrequested_protocol_hybrid_ex() {
        let cc_hybrid_ex = [
            0x06,
            0xD0,
            0x00,
            0x00,
            0x12,
            0x34,
            0x00,
            TYPE_RDP_NEG_RSP,
            0x00,
            0x08,
            0x00,
            0x08,
            0x00,
            0x00,
            0x00,
        ];
        let err = parse_x224_connection_confirm(&cc_hybrid_ex).unwrap_err();
        assert!(err.to_string().contains("0x00000008"), "{err}");
    }

    #[test]
    fn validate_svc_channel_id_rejects_zero_io_user_and_duplicates() {
        assert!(validate_svc_channel_id(0, 1003, 1006, None).is_err());
        assert!(validate_svc_channel_id(1003, 1003, 1006, None).is_err());
        assert!(validate_svc_channel_id(1006, 1003, 1006, None).is_err());
        assert!(validate_svc_channel_id(1004, 1003, 1006, Some(1004)).is_err());
        assert_eq!(
            validate_svc_channel_id(1004, 1003, 1006, None).unwrap(),
            1004
        );
        assert_eq!(
            validate_svc_channel_id(1005, 1003, 1006, Some(1004)).unwrap(),
            1005
        );
    }

    #[tokio::test]
    async fn sc_net_colliding_channel_id_is_rejected_during_handshake() {
        let (srv_stream, cli_stream) = tokio::io::duplex(64 * 1024);
        let (srv_r, mut srv_w) = tokio::io::split(srv_stream);
        let (cli_r, cli_w) = tokio::io::split(cli_stream);

        let srv = tokio::spawn(async move {
            let mut srv_r = BufReader::new(srv_r);
            let _ = read_pdu(&mut srv_r).await.unwrap();
            // Assign cliprdr == the I/O channel 1003 (collision!). A bad drdynvc id alone is not
            // fatal (`an_unusable_drdynvc_channel_id_does_not_refuse_the_connection`).
            serve_mcs_setup(&mut srv_r, &mut srv_w, &[1003, 1004], &[])
                .await
                .unwrap();
        });

        let fb = Arc::new(Mutex::new(Framebuffer::new(64, 64).unwrap()));
        let (_cmd_tx, cmd_rx) = mpsc::channel(8);
        let (ev_tx, _ev_rx) = mpsc::channel(8);
        let err = run_after_transport(
            RemoteDesktopConfig {
                width: 64,
                height: 64,
                clipboard_mode: RdpClipboardMode::Manual,
                ..Default::default()
            },
            true,
            BufReader::new(cli_r),
            cli_w,
            fb,
            cmd_rx,
            ev_tx,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("colliding SVC channel"), "{err}");
        let _ = srv.await;
    }

    /// Handshake against a mock server that assigns `svc_ids` in SC_NET. After activation, when
    /// `clip_chan` is given, the server runs the CLIPRDR handshake on it (the client must answer
    /// there), then sends `drdynvc` capabilities and a Display Control channel on that same id;
    /// on id 0 it sends nothing more. Returns every event the client emits in that time, or the
    /// error the connection failed with.
    async fn connect_with_svc_ids(
        svc_ids: &'static [u16],
        clipboard_mode: RdpClipboardMode,
        clip_chan: Option<u16>,
    ) -> Result<Vec<RemoteDesktopEvent>, RemoteDesktopError> {
        let (srv_stream, cli_stream) = tokio::io::duplex(64 * 1024);
        let (srv_r, mut srv_w) = tokio::io::split(srv_stream);
        let (cli_r, cli_w) = tokio::io::split(cli_stream);
        let srv = tokio::spawn(async move {
            let mut srv_r = BufReader::new(srv_r);
            let _ = read_pdu(&mut srv_r).await.ok()?;
            let mut joins = vec![1006u16, 1003u16];
            for &id in svc_ids {
                if id != 0 && !joins.contains(&id) {
                    joins.push(id);
                }
            }
            serve_mcs_setup(&mut srv_r, &mut srv_w, svc_ids, &joins)
                .await
                .ok()?;
            let _ = read_pdu(&mut srv_r).await.ok()?;
            serve_activation(
                &mut srv_r,
                &mut srv_w,
                &build_demand_active_pdu(26, 0x0001_0001),
            )
            .await
            .ok()?;
            let mut clip_answers = 0;
            if let Some(chan) = clip_chan {
                // CB_MONITOR_READY: the client answers CB_CLIP_CAPS + CB_FORMAT_LIST on `chan`.
                let mon_ready = cliprdr::chunk_svc_pdu(&[1, 0, 0, 0, 0, 0, 0, 0], 0)
                    .pop()
                    .unwrap();
                srv_w
                    .write_all(&wrap_mcs_send_data_ind_on(chan, &mon_ready))
                    .await
                    .ok()?;
                for _ in 0..2 {
                    let IncomingPdu::Tpkt(t) = read_pdu(&mut srv_r).await.ok()? else {
                        return None;
                    };
                    if decode_client_mcs_send_data_req(&t).0 == chan {
                        clip_answers += 1;
                    }
                }
                // drdynvc caps, a Display Control channel and its caps, all on `chan`.
                let caps = [0x50u8, 0x00, 0x02, 0x00];
                let mut create = vec![0x10u8, 1]; // DYNVC_CREATE, channel 1
                create.extend_from_slice(b"Microsoft::Windows::RDS::DisplayControl\0");
                let mut disp_caps = vec![0x30u8, 1];
                disp_caps.extend_from_slice(&5u32.to_le_bytes());
                disp_caps.extend_from_slice(&20u32.to_le_bytes());
                disp_caps.extend_from_slice(&1u32.to_le_bytes());
                disp_caps.extend_from_slice(&3840u32.to_le_bytes());
                disp_caps.extend_from_slice(&2160u32.to_le_bytes());
                for pdu in [&caps[..], &create, &disp_caps] {
                    let svc = cliprdr::chunk_svc_pdu(pdu, 0).pop().unwrap();
                    srv_w
                        .write_all(&wrap_mcs_send_data_ind_on(chan, &svc))
                        .await
                        .ok()?;
                }
            }
            // Keep the connection open until the client goes away.
            let _ = read_pdu(&mut srv_r).await;
            Some(clip_answers)
        });
        let fb = Arc::new(Mutex::new(Framebuffer::new(64, 64).unwrap()));
        let (cmd_tx, cmd_rx) = mpsc::channel(8);
        let (ev_tx, mut ev_rx) = mpsc::channel(32);
        let mut cli = tokio::spawn(run_after_transport(
            RemoteDesktopConfig {
                width: 64,
                height: 64,
                clipboard_mode,
                ..Default::default()
            },
            true,
            BufReader::new(cli_r),
            cli_w,
            fb,
            cmd_rx,
            ev_tx,
        ));
        let mut events = Vec::new();
        loop {
            tokio::select! {
                ev = tokio::time::timeout(Duration::from_millis(300), ev_rx.recv()) => match ev {
                    Ok(Some(e)) => events.push(e),
                    _ => break,
                },
                res = &mut cli => {
                    return match res {
                        Ok(Err(e)) => Err(e),
                        _ => Err(RemoteDesktopError::Protocol("session ended".into())),
                    };
                }
            }
        }
        let _ = cmd_tx.send(RemoteDesktopCommand::Disconnect).await;
        let clip_answers = tokio::time::timeout(Duration::from_secs(2), srv).await;
        if clip_chan.is_some() {
            assert!(
                matches!(clip_answers, Ok(Ok(Some(2)))),
                "the clipboard channel answered on its id: {clip_answers:?}"
            );
        }
        Ok(events)
    }

    /// Review item 2: `drdynvc` is always asked for, so a server that gives it an unusable channel
    /// id means "no Display Control", never a refused connection; the clipboard channel still
    /// works on its own id, and Display Control traffic on a colliding id is not taken as support.
    #[tokio::test]
    async fn an_unusable_drdynvc_channel_id_does_not_refuse_the_connection() {
        tokio::time::timeout(Duration::from_secs(10), async {
            for (ids, mode, clip) in [
                // Channel id 0 for drdynvc (no clipboard requested).
                (&[0u16][..], RdpClipboardMode::Off, None),
                // drdynvc colliding with cliprdr.
                (&[1004, 1004][..], RdpClipboardMode::Manual, Some(1004)),
                // drdynvc colliding with the I/O channel.
                (&[1003][..], RdpClipboardMode::Off, None),
            ] {
                let ev = connect_with_svc_ids(ids, mode, clip).await;
                let Ok(events) = ev else {
                    panic!("{ids:?}: {ev:?}");
                };
                assert!(
                    matches!(events.first(), Some(RemoteDesktopEvent::Connected { .. })),
                    "{ids:?}: {events:?}"
                );
                assert!(
                    !events.contains(&RemoteDesktopEvent::DynamicResizeSupported(true)),
                    "{ids:?}: {events:?}"
                );
            }
        })
        .await
        .expect("timed out");
    }

    #[tokio::test]
    async fn cancel_safe_pdu_reader_survives_split_demand_active_with_interleaved_commands() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let (srv_stream, cli_stream) = tokio::io::duplex(64 * 1024);
            let (srv_r, mut srv_w) = tokio::io::split(srv_stream);
            let (cli_r, cli_w) = tokio::io::split(cli_stream);

            const DVC_CHAN: u16 = 1005;

            let srv = tokio::spawn(async move {
                let mut srv_r = BufReader::new(srv_r);
                let _ = read_pdu(&mut srv_r).await.unwrap();
                serve_mcs_setup(&mut srv_r, &mut srv_w, &[DVC_CHAN], &[1006, 1003, DVC_CHAN])
                    .await
                    .unwrap();
                let _ = read_pdu(&mut srv_r).await.unwrap(); // Client Info
                let da1 = build_demand_active_with_bitmap_size(0x0001_0001, 800, 600);
                srv_w
                    .write_all(&wrap_mcs_send_data_ind(&da1))
                    .await
                    .unwrap();
                for _ in 0..5 {
                    let _ = read_pdu(&mut srv_r).await.unwrap();
                }

                // Negotiate DisplayControl DVC
                let dvc_caps = cliprdr::chunk_svc_pdu(&[0x50, 0x00, 0x02, 0x00], 0)
                    .pop()
                    .unwrap();
                srv_w
                    .write_all(&wrap_mcs_send_data_ind_on(DVC_CHAN, &dvc_caps))
                    .await
                    .unwrap();
                let _ = read_pdu(&mut srv_r).await.unwrap();

                let mut dvc_create = vec![0x10u8, 1];
                dvc_create.extend_from_slice(display_control::DISPLAY_CONTROL_DVC_NAME.as_bytes());
                dvc_create.push(0);
                let svc_create = cliprdr::chunk_svc_pdu(&dvc_create, 0).pop().unwrap();
                srv_w
                    .write_all(&wrap_mcs_send_data_ind_on(DVC_CHAN, &svc_create))
                    .await
                    .unwrap();
                let _ = read_pdu(&mut srv_r).await.unwrap();

                let mut disp_caps = vec![0x30u8, 1];
                disp_caps.extend_from_slice(&5u32.to_le_bytes());
                disp_caps.extend_from_slice(&20u32.to_le_bytes());
                disp_caps.extend_from_slice(&1u32.to_le_bytes());
                disp_caps.extend_from_slice(&3840u32.to_le_bytes());
                disp_caps.extend_from_slice(&2160u32.to_le_bytes());
                let svc_dc = cliprdr::chunk_svc_pdu(&disp_caps, 0).pop().unwrap();
                srv_w
                    .write_all(&wrap_mcs_send_data_ind_on(DVC_CHAN, &svc_dc))
                    .await
                    .unwrap();

                // Send Deactivate All
                let mut deact = Vec::new();
                deact.extend_from_slice(&14u16.to_le_bytes());
                deact.extend_from_slice(&(PDUTYPE_DEACTIVATEALLPDU | 0x0010).to_le_bytes());
                deact.extend_from_slice(&1002u16.to_le_bytes());
                deact.extend_from_slice(&0x0001_0001u32.to_le_bytes());
                deact.extend_from_slice(&4u16.to_le_bytes());
                deact.extend_from_slice(&[0u8; 2]);
                srv_w
                    .write_all(&wrap_mcs_send_data_ind(&deact))
                    .await
                    .unwrap();

                // Write FIRST HALF of DemandActivePDU, pause so client select! polls cmd_rx
                // while next_pdu is mid-frame, then write SECOND HALF!
                let da2 = build_demand_active_with_bitmap_size(0x0001_0002, 1280, 720);
                let da2_wire = wrap_mcs_send_data_ind(&da2);
                let split_at = 7; // mid-header/payload
                srv_w.write_all(&da2_wire[..split_at]).await.unwrap();
                srv_w.flush().await.unwrap();
                tokio::time::sleep(Duration::from_millis(60)).await;
                srv_w.write_all(&da2_wire[split_at..]).await.unwrap();
                srv_w.flush().await.unwrap();

                // Expect 5 reactivation PDUs + 1 coalesced MonitorLayout PDU for (1600, 900)!
                for _ in 0..5 {
                    let _ = read_pdu(&mut srv_r).await.unwrap();
                }
                let IncomingPdu::Tpkt(layout_tpkt) = read_pdu(&mut srv_r).await.unwrap() else {
                    panic!("expected coalesced MonitorLayout PDU");
                };
                let (lchan, lbody) = decode_client_mcs_send_data_req(&layout_tpkt);
                assert_eq!(lchan, DVC_CHAN);
                let req_w = u32::from_le_bytes([lbody[38], lbody[39], lbody[40], lbody[41]]);
                let req_h = u32::from_le_bytes([lbody[42], lbody[43], lbody[44], lbody[45]]);
                assert_eq!((req_w, req_h), (1600, 900));
            });

            let fb = Arc::new(Mutex::new(Framebuffer::new(800, 600).unwrap()));
            let (cmd_tx, cmd_rx) = mpsc::channel(16);
            let (ev_tx, mut ev_rx) = mpsc::channel(16);
            let cli_task = tokio::spawn(async move {
                run_after_transport(
                    RemoteDesktopConfig {
                        width: 800,
                        height: 600,
                        ..Default::default()
                    },
                    true,
                    BufReader::new(cli_r),
                    cli_w,
                    fb,
                    cmd_rx,
                    ev_tx,
                )
                .await
            });

            // Wait for DynamicResizeSupported(true), then fire interleaved RequestResize commands
            // right while the server splits DemandActivePDU across two writes!
            let mut outcomes = Vec::new();
            let mut resized = false;
            while let Ok(Some(ev)) =
                tokio::time::timeout(Duration::from_secs(3), ev_rx.recv()).await
            {
                match ev {
                    RemoteDesktopEvent::DynamicResizeSupported(true) => {
                        tokio::time::sleep(Duration::from_millis(15)).await;
                        cmd_tx
                            .send(RemoteDesktopCommand::RequestResize {
                                width: 1360,
                                height: 768,
                                id: 1,
                            })
                            .await
                            .unwrap();
                        tokio::time::sleep(Duration::from_millis(15)).await;
                        cmd_tx
                            .send(RemoteDesktopCommand::RequestResize {
                                width: 1600,
                                height: 900,
                                id: 2,
                            })
                            .await
                            .unwrap();
                    }
                    RemoteDesktopEvent::ResizeOutcome(o) => outcomes.push((resized, o)),
                    RemoteDesktopEvent::Resized { width, height } => {
                        assert_eq!((width, height), (1280, 720));
                        resized = true;
                    }
                    RemoteDesktopEvent::Disconnected(r) => panic!("unexpected disconnect: {r:?}"),
                    _ => {}
                }
                if outcomes.iter().any(|(_, o)| o.id == 2) {
                    break;
                }
            }
            // The outcome wiring through the reactivation loop: the first request was replaced
            // while queued, the second is sent after the reactivation ends.
            assert_eq!(
                outcomes,
                vec![
                    (
                        false,
                        ResizeOutcome {
                            id: 1,
                            asked: (1360, 768),
                            result: ResizeResult::Superseded
                        }
                    ),
                    (
                        true,
                        ResizeOutcome {
                            id: 2,
                            asked: (1600, 900),
                            result: ResizeResult::Sent { size: (1600, 900) }
                        }
                    ),
                ]
            );

            tokio::time::timeout(Duration::from_secs(2), srv)
                .await
                .unwrap()
                .unwrap();
            let _ = cmd_tx.send(RemoteDesktopCommand::Disconnect).await;
            let _ = tokio::time::timeout(Duration::from_secs(2), cli_task).await;
        })
        .await
        .expect("cancel-safe split DemandActive test timed out");
    }

    /// A Demand Active with only an Input capability set carrying `input_flags`.
    fn build_demand_active_with_input_flags(share_id: u32, input_flags: u16) -> Vec<u8> {
        let mut inp = [0u8; 84];
        inp[0..2].copy_from_slice(&input_flags.to_le_bytes());
        let mut caps = Vec::new();
        push_cap(&mut caps, 0x000D, &inp);
        let total_len = 26 + caps.len();
        let mut da = Vec::with_capacity(total_len);
        da.extend_from_slice(&(total_len as u16).to_le_bytes());
        da.extend_from_slice(&(PDUTYPE_DEMANDACTIVEPDU | 0x0010).to_le_bytes());
        da.extend_from_slice(&1002u16.to_le_bytes());
        da.extend_from_slice(&share_id.to_le_bytes());
        da.extend_from_slice(&4u16.to_le_bytes());
        da.extend_from_slice(&((4 + caps.len()) as u16).to_le_bytes());
        da.extend_from_slice(b"RDP\0");
        da.extend_from_slice(&1u16.to_le_bytes());
        da.extend_from_slice(&0u16.to_le_bytes());
        da.extend_from_slice(&caps);
        da.extend_from_slice(&0u32.to_le_bytes());
        da
    }

    /// A1f-1: the Unicode keyboard event is eventCode 4 in the top three bits, the release flag
    /// in the low bits, then the UTF-16 code unit, little endian (MS-RDPBCGR 2.2.8.1.2.2.2).
    #[test]
    fn unicode_key_events_have_the_spec_bytes() {
        assert_eq!(
            encode_fastpath_unicode(0x00E4, true),
            vec![0x04, 5, 0x80, 0xE4, 0x00]
        );
        assert_eq!(
            encode_fastpath_unicode(0x00E4, false),
            vec![0x04, 5, 0x81, 0xE4, 0x00]
        );
        assert_eq!(
            encode_fastpath_unicode(0x20AC, true),
            vec![0x04, 5, 0x80, 0xAC, 0x20]
        );
        // A character outside the BMP is two events, high surrogate first (U+1F600).
        assert_eq!(
            encode_unicode_key('\u{1F600}', true),
            vec![
                vec![0x04, 5, 0x80, 0x3D, 0xD8],
                vec![0x04, 5, 0x80, 0x00, 0xDE]
            ]
        );
        assert_eq!(
            encode_unicode_key('ä', false),
            vec![vec![0x04, 5, 0x81, 0xE4, 0x00]]
        );
    }

    #[test]
    fn keysyms_map_to_printable_characters_only() {
        assert_eq!(keysym_to_char(0x61), Some('a'));
        assert_eq!(keysym_to_char(0x7E), Some('~'));
        assert_eq!(keysym_to_char(0x0100_00E4), Some('ä'));
        assert_eq!(keysym_to_char(0x0101_F600), Some('\u{1F600}'));
        // Control characters, X11 function keys, nothing and surrogates are not characters.
        assert_eq!(keysym_to_char(0x0100_0009), None);
        assert_eq!(keysym_to_char(0x0100_007F), None);
        assert_eq!(keysym_to_char(0xFF0D), None);
        assert_eq!(keysym_to_char(0), None);
        assert_eq!(keysym_to_char(0x0100_D800), None);
        assert_eq!(keysym_to_char(0x0111_0000), None);
    }

    #[test]
    fn a_key_without_a_scancode_goes_as_unicode_when_the_server_takes_it() {
        // US-layout keys keep their scancode, whatever the keysym says.
        assert_eq!(
            plan_key(0x1E, 0x61, true),
            KeyPlan::Scancode {
                code: 0x1E,
                extended: false
            }
        );
        assert_eq!(
            plan_key(0x0153, 0xFFFF, false),
            KeyPlan::Scancode {
                code: 0x53,
                extended: true
            }
        );
        // `ä`: no scancode, a Unicode keysym.
        assert_eq!(plan_key(0, 0x0100_00E4, true), KeyPlan::Unicode('ä'));
        assert_eq!(plan_key(0, 0x0100_00E4, false), KeyPlan::Unsupported);
        // Nothing to send.
        assert_eq!(plan_key(0, 0, true), KeyPlan::Ignore);
        assert_eq!(plan_key(0, 0xFF0D, true), KeyPlan::Ignore);
    }

    #[test]
    fn the_demand_active_says_whether_the_server_takes_unicode_input() {
        let with = build_demand_active_with_input_flags(7, 0x0021 | INPUT_FLAG_UNICODE);
        let without = build_demand_active_with_input_flags(7, 0x0021);
        let none = build_demand_active_pdu(26, 7);
        assert!(parse_demand_active(&with).unwrap().unicode_input);
        assert!(!parse_demand_active(&without).unwrap().unicode_input);
        assert!(!parse_demand_active(&none).unwrap().unicode_input);
        assert_eq!(parse_demand_active(&with).unwrap().share_id, 7);
        // What this client says about itself in its Confirm Active.
        let confirm = encode_confirm_active_pdu(7, 1007, 8, 8, false);
        let pos = confirm
            .windows(4)
            .position(|w| w == [0x0D, 0x00, 88, 0x00])
            .expect("input capability set");
        let flags = u16::from_le_bytes([confirm[pos + 4], confirm[pos + 5]]);
        assert_ne!(flags & INPUT_FLAG_UNICODE, 0);
        assert_ne!(flags & 0x0001, 0, "scancodes stay on");
    }

    /// A mock server that has finished the handshake with `da`, and a client session over it.
    struct MockRdp {
        srv_r: BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
        /// Kept open: dropping it would end the client's read.
        _srv_w: tokio::io::WriteHalf<tokio::io::DuplexStream>,
        cmd_tx: mpsc::Sender<RemoteDesktopCommand>,
        ev_rx: mpsc::Receiver<RemoteDesktopEvent>,
        cli_task: tokio::task::JoinHandle<Result<(), RemoteDesktopError>>,
    }

    async fn start_mock_rdp(da: Vec<u8>) -> MockRdp {
        let (srv_stream, cli_stream) = tokio::io::duplex(64 * 1024);
        let (srv_r, mut srv_w) = tokio::io::split(srv_stream);
        let (cli_r, cli_w) = tokio::io::split(cli_stream);
        let cfg = RemoteDesktopConfig {
            protocol: RemoteDesktopProtocol::Rdp,
            host: "127.0.0.1".into(),
            port: 3389,
            username: Some("tester".into()),
            password: Some(Zeroizing::new("secret".into())),
            width: 8,
            height: 8,
            ..Default::default()
        };
        let fb = Arc::new(Mutex::new(Framebuffer::new(8, 8).unwrap()));
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let (ev_tx, mut ev_rx) = mpsc::channel(16);
        let cli_task = tokio::spawn(async move {
            run_after_transport(cfg, true, BufReader::new(cli_r), cli_w, fb, cmd_rx, ev_tx).await
        });
        let mut srv_r = BufReader::new(srv_r);
        let _ = read_pdu(&mut srv_r).await.unwrap();
        serve_mcs_setup(&mut srv_r, &mut srv_w, &[], &[1006, 1003])
            .await
            .unwrap();
        let _ = read_pdu(&mut srv_r).await.unwrap();
        serve_activation(&mut srv_r, &mut srv_w, &da).await.unwrap();
        loop {
            let ev = tokio::time::timeout(Duration::from_secs(3), ev_rx.recv())
                .await
                .expect("connected in time")
                .expect("events");
            if matches!(ev, RemoteDesktopEvent::Connected { .. }) {
                break;
            }
        }
        MockRdp {
            srv_r,
            _srv_w: srv_w,
            cmd_tx,
            ev_rx,
            cli_task,
        }
    }

    impl MockRdp {
        async fn key(&self, keysym: u32, scancode: u16, down: bool) {
            self.cmd_tx
                .send(RemoteDesktopCommand::Key {
                    keysym,
                    scancode,
                    down,
                })
                .await
                .unwrap();
        }

        async fn read_input(&mut self, len: usize) -> Vec<u8> {
            let mut buf = vec![0u8; len];
            tokio::time::timeout(Duration::from_secs(3), self.srv_r.read_exact(&mut buf))
                .await
                .expect("the server got the input in time")
                .unwrap();
            buf
        }

        async fn finish(self) {
            let _ = self.cmd_tx.send(RemoteDesktopCommand::Disconnect).await;
            let _ = tokio::time::timeout(Duration::from_secs(2), self.cli_task).await;
        }
    }

    /// A1f-1 against a mock server: `ä` has no scancode, so it goes as a Unicode event, press and
    /// release; a key with a scancode still goes as a scancode.
    #[tokio::test]
    async fn a_character_off_the_us_layout_is_sent_as_a_unicode_key_event() {
        let da = build_demand_active_with_input_flags(1, 0x0021 | INPUT_FLAG_UNICODE);
        let mut m = start_mock_rdp(da).await;
        m.key(0x0100_00E4, 0, true).await;
        m.key(0x0100_00E4, 0, false).await;
        m.key(0x61, 0x1E, true).await;
        assert_eq!(m.read_input(5).await, vec![0x04, 5, 0x80, 0xE4, 0x00]);
        assert_eq!(m.read_input(5).await, vec![0x04, 5, 0x81, 0xE4, 0x00]);
        assert_eq!(m.read_input(4).await, vec![0x04, 4, 0x00, 0x1E]);
        m.finish().await;
    }

    /// A1f-1: a server without Unicode input gets nothing for `ä` and the UI is told once, on the
    /// first press only (not on the release, not on the next press).
    #[tokio::test]
    async fn a_server_without_unicode_input_is_told_once_and_gets_no_key() {
        let da = build_demand_active_with_input_flags(1, 0x0021);
        let mut m = start_mock_rdp(da).await;
        m.key(0x0100_00E4, 0, true).await;
        m.key(0x0100_00E4, 0, false).await;
        m.key(0x0100_00F6, 0, true).await;
        m.key(0x61, 0x1E, true).await;
        // Only the scancode key reaches the server.
        assert_eq!(m.read_input(4).await, vec![0x04, 4, 0x00, 0x1E]);
        let mut told = 0;
        while let Ok(Some(ev)) =
            tokio::time::timeout(Duration::from_millis(300), m.ev_rx.recv()).await
        {
            if ev == RemoteDesktopEvent::UnicodeInputUnavailable {
                told += 1;
            }
        }
        assert_eq!(told, 1);
        m.finish().await;
    }

    use crate::remote_desktop::liveness;

    /// A fast-path bitmap update for one pixel at (0,0).
    fn one_pixel_update() -> Vec<u8> {
        let mut bmp = Vec::new();
        bmp.extend_from_slice(&UPDATETYPE_BITMAP.to_le_bytes());
        bmp.extend_from_slice(&1u16.to_le_bytes());
        bmp.extend_from_slice(&0u16.to_le_bytes());
        bmp.extend_from_slice(&0u16.to_le_bytes());
        bmp.extend_from_slice(&0u16.to_le_bytes());
        bmp.extend_from_slice(&0u16.to_le_bytes());
        bmp.extend_from_slice(&1u16.to_le_bytes());
        bmp.extend_from_slice(&1u16.to_le_bytes());
        bmp.extend_from_slice(&24u16.to_le_bytes());
        bmp.extend_from_slice(&0u16.to_le_bytes());
        bmp.extend_from_slice(&3u16.to_le_bytes());
        bmp.extend_from_slice(&[0xAA, 0xBB, 0xCC]);
        let mut fp = vec![
            0x00,
            (2 + 1 + 2 + bmp.len()) as u8,
            FASTPATH_UPDATETYPE_BITMAP,
        ];
        fp.extend_from_slice(&(bmp.len() as u16).to_le_bytes());
        fp.extend_from_slice(&bmp);
        fp
    }

    /// The Refresh Rect PDU the client sent: its area, or a failure to be one.
    async fn read_refresh_rect(m: &mut MockRdp) -> [u16; 4] {
        // A hang would be silent under paused time: bound it (virtual) time.
        let pdu = tokio::time::timeout(Duration::from_secs(300), read_pdu(&mut m.srv_r))
            .await
            .expect("the client sent a Refresh Rect")
            .unwrap();
        let IncomingPdu::Tpkt(tpkt) = pdu else {
            panic!("expected a slow-path PDU");
        };
        let (_chan, body) = decode_client_mcs_send_data_req(&tpkt);
        assert_eq!(body[14], PDUTYPE2_REFRESH_RECT, "a Refresh Rect PDU");
        let data = &body[18..];
        assert_eq!(&data[..4], [1, 0, 0, 0], "one area");
        let r = |i: usize| u16::from_le_bytes([data[4 + 2 * i], data[5 + 2 * i]]);
        [r(0), r(1), r(2), r(3)]
    }

    /// A1f-5: the question is a one-pixel Refresh Rect (the bounds are inclusive).
    #[test]
    fn the_rdp_probe_is_a_one_pixel_refresh_rect() {
        let pdu = encode_refresh_rect_pdu(0x0001_0002, 1007);
        assert_eq!(pdu[14], PDUTYPE2_REFRESH_RECT);
        assert_eq!(
            &pdu[18..],
            &[1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            "numberOfAreas 1, three pad bytes, left top right bottom all 0"
        );
        assert_eq!(usize::from(u16::from_le_bytes([pdu[0], pdu[1]])), pdu.len());
    }

    /// A1f-5: a quiet RDP server gets a one-pixel Refresh Rect after twenty seconds; when nothing
    /// at all comes back the tab ends at sixty with "connection lost".
    #[tokio::test(start_paused = true)]
    async fn a_dead_rdp_link_is_probed_then_reported_as_lost() {
        let mut m = start_mock_rdp(build_demand_active_with_refresh_rect(1, true)).await;
        let start = tokio::time::Instant::now();
        assert_eq!(read_refresh_rect(&mut m).await, [0, 0, 0, 0]);
        assert_eq!(start.elapsed(), liveness::PROBE_AFTER);
        let res = tokio::time::timeout(Duration::from_secs(300), &mut m.cli_task)
            .await
            .expect("the session ends by itself")
            .unwrap();
        let err = res.unwrap_err();
        assert_eq!(start.elapsed(), liveness::DEAD_AFTER);
        assert!(matches!(
            crate::remote_desktop::DisconnectReason::from(&err),
            DisconnectReason::ConnectionLost(_)
        ));
    }

    /// A1f-5: a quiet desktop is not a dead one: each answer restarts the count.
    #[tokio::test(start_paused = true)]
    async fn a_quiet_rdp_server_that_answers_stays_connected() {
        let mut m = start_mock_rdp(build_demand_active_with_refresh_rect(1, true)).await;
        let start = tokio::time::Instant::now();
        for _ in 0..4 {
            assert_eq!(read_refresh_rect(&mut m).await, [0, 0, 0, 0]);
            let update = one_pixel_update();
            m._srv_w.write_all(&update).await.unwrap();
        }
        assert_eq!(start.elapsed(), liveness::PROBE_AFTER * 4);
        assert!(start.elapsed() > liveness::DEAD_AFTER);
        let cmd_tx = m.cmd_tx.clone();
        let _ = cmd_tx.send(RemoteDesktopCommand::Disconnect).await;
        let res = tokio::time::timeout(Duration::from_secs(5), m.cli_task)
            .await
            .expect("the session ends")
            .unwrap();
        assert!(res.is_ok(), "{res:?}");
    }

    /// A Demand Active with a General capability set whose `refreshRectSupport` (body offset 18,
    /// set by servers only) is `refresh_rect`, and an Input set with the Unicode flag.
    fn build_demand_active_with_refresh_rect(share_id: u32, refresh_rect: bool) -> Vec<u8> {
        let mut gen_cap = [0u8; 20];
        gen_cap[18] = u8::from(refresh_rect);
        let mut inp = [0u8; 84];
        inp[0..2].copy_from_slice(&(0x0021u16 | INPUT_FLAG_UNICODE).to_le_bytes());
        let mut caps = Vec::new();
        push_cap(&mut caps, 0x0001, &gen_cap);
        push_cap(&mut caps, 0x000D, &inp);
        let total_len = 26 + caps.len();
        let mut da = Vec::with_capacity(total_len);
        da.extend_from_slice(&(total_len as u16).to_le_bytes());
        da.extend_from_slice(&(PDUTYPE_DEMANDACTIVEPDU | 0x0010).to_le_bytes());
        da.extend_from_slice(&1002u16.to_le_bytes());
        da.extend_from_slice(&share_id.to_le_bytes());
        da.extend_from_slice(&4u16.to_le_bytes());
        da.extend_from_slice(&((4 + caps.len()) as u16).to_le_bytes());
        da.extend_from_slice(b"RDP\0");
        da.extend_from_slice(&2u16.to_le_bytes());
        da.extend_from_slice(&0u16.to_le_bytes());
        da.extend_from_slice(&caps);
        da.extend_from_slice(&0u32.to_le_bytes());
        da
    }

    #[test]
    fn the_demand_active_says_whether_the_server_answers_a_refresh_rect() {
        let with = build_demand_active_with_refresh_rect(3, true);
        let without = build_demand_active_with_refresh_rect(3, false);
        assert!(parse_demand_active(&with).unwrap().refresh_rect);
        assert!(!parse_demand_active(&without).unwrap().refresh_rect);
        assert!(
            !parse_demand_active(&build_demand_active_pdu(26, 3))
                .unwrap()
                .refresh_rect
        );
    }

    /// F1: a server that did not say it handles Refresh Rect is not asked, and silence from it is
    /// not a loss (an idle desktop sends nothing): two minutes idle, the session stays up.
    #[tokio::test(start_paused = true)]
    async fn a_server_without_refresh_rect_support_is_never_probed_or_dropped() {
        let mut m = start_mock_rdp(build_demand_active_with_refresh_rect(1, false)).await;
        tokio::time::sleep(Duration::from_secs(120)).await;
        assert!(!m.cli_task.is_finished(), "an idle session stays connected");
        // Nothing was sent meanwhile: the next thing the server reads is the first key.
        m.key(0x61, 0x1E, true).await;
        assert_eq!(m.read_input(4).await, vec![0x04, 4, 0x00, 0x1E]);
        m.finish().await;
    }

    /// F2: the client's General capability set follows MS-RDPBCGR 2.2.7.1.1:
    /// extraFlags at body offset 10 = 0x0405 (FASTPATH_OUTPUT_SUPPORTED |
    /// LONG_CREDENTIALS_SUPPORTED | NO_BITMAP_COMPRESSION_HDR), and Multifragment Update (0x001A)
    /// announces 262,144 bytes.
    #[test]
    fn the_client_general_capability_set_has_its_fields_at_the_spec_offsets() {
        let confirm = encode_confirm_active_pdu(7, 1007, 8, 8, false);
        let pos = confirm
            .windows(4)
            .position(|w| w == [0x01, 0x00, 24, 0x00])
            .expect("general capability set");
        let body = &confirm[pos + 4..pos + 24];
        let u16_at = |o: usize| u16::from_le_bytes([body[o], body[o + 1]]);
        assert_eq!(u16_at(0), 1, "osMajorType");
        assert_eq!(u16_at(2), 3, "osMinorType");
        assert_eq!(u16_at(4), 0x0200, "protocolVersion");
        assert_eq!(u16_at(8), 0, "generalCompressionTypes");
        assert_eq!(
            u16_at(10),
            0x0405,
            "extraFlags: FASTPATH_OUTPUT | LONG_CREDENTIALS | NO_BITMAP_COMPRESSION_HDR"
        );
        assert_eq!(u16_at(12), 0, "updateCapabilityFlag");
        assert_eq!(u16_at(14), 0, "remoteUnshareFlag");
        assert_eq!(u16_at(16), 0, "generalCompressionLevel");
        assert_eq!(
            &body[18..20],
            [0, 0],
            "refreshRectSupport, suppressOutputSupport"
        );

        // Multifragment Update capability (0x001A, length 8, maxRequestSize = 262,144).
        let mf_pos = confirm
            .windows(4)
            .position(|w| w == [0x1A, 0x00, 8, 0x00])
            .expect("multifragment capability set");
        let max_req = u32::from_le_bytes([
            confirm[mf_pos + 4],
            confirm[mf_pos + 5],
            confirm[mf_pos + 6],
            confirm[mf_pos + 7],
        ]);
        assert_eq!(max_req, MAX_FASTPATH_REASSEMBLY_LEN as u32);
    }

    #[test]
    fn cs_core_sets_gfx_early_caps_and_lan_only_when_gfx_is_enabled() {
        let with_gfx =
            encode_mcs_connect_initial_with_channels_and_gfx(1280, 720, PROTOCOL_SSL, &[], true);
        let core_off = with_gfx
            .windows(4)
            .position(|w| w == [0x01, 0xC0, 0xD8, 0x00])
            .expect("CS_CORE")
            + 4;
        let supported = u16::from_le_bytes([with_gfx[core_off + 138], with_gfx[core_off + 139]]);
        let early = u16::from_le_bytes([with_gfx[core_off + 140], with_gfx[core_off + 141]]);
        assert_eq!(supported, 0x000F, "GFX requires 32bpp support");
        assert_eq!(early, 0x0001 | 0x0002 | 0x0020 | 0x0100);
        assert_eq!(with_gfx[core_off + 206], 0x06, "CONNECTION_TYPE_LAN");

        let without_gfx =
            encode_mcs_connect_initial_with_channels_and_gfx(1280, 720, PROTOCOL_SSL, &[], false);
        let core_off2 = without_gfx
            .windows(4)
            .position(|w| w == [0x01, 0xC0, 0xD8, 0x00])
            .expect("CS_CORE")
            + 4;
        let supported2 =
            u16::from_le_bytes([without_gfx[core_off2 + 138], without_gfx[core_off2 + 139]]);
        let early2 =
            u16::from_le_bytes([without_gfx[core_off2 + 140], without_gfx[core_off2 + 141]]);
        assert_eq!(supported2, 0x0007, "classic stays at 24bpp");
        assert_eq!(early2, 0x0001);
        assert_eq!(without_gfx[core_off2 + 206], 0x00);

        // Confirm Active PDU advertises 32bpp when GFX is enabled and 24bpp otherwise.
        let confirm_gfx = encode_confirm_active_pdu(7, 1007, 1280, 720, true);
        let bmp_pos = confirm_gfx
            .windows(4)
            .position(|w| w == [0x02, 0x00, 0x1C, 0x00])
            .expect("Bitmap capability set");
        assert_eq!(
            u16::from_le_bytes([confirm_gfx[bmp_pos + 4], confirm_gfx[bmp_pos + 5]]),
            32
        );
        let confirm_classic = encode_confirm_active_pdu(7, 1007, 1280, 720, false);
        let bmp_pos2 = confirm_classic
            .windows(4)
            .position(|w| w == [0x02, 0x00, 0x1C, 0x00])
            .expect("Bitmap capability set");
        assert_eq!(
            u16::from_le_bytes([confirm_classic[bmp_pos2 + 4], confirm_classic[bmp_pos2 + 5]]),
            24
        );
    }

    #[test]
    fn fastpath_reassembler_handles_fragments_and_rejects_violations() {
        fn fp_chunk(code: u8, frag: u8, body: &[u8]) -> Vec<u8> {
            let mut out = Vec::with_capacity(3 + body.len());
            out.push((frag << 4) | (code & 0x0F));
            out.extend_from_slice(&(body.len() as u16).to_le_bytes());
            out.extend_from_slice(body);
            out
        }

        // Valid 1x1 uncompressed 24bpp bitmap split across FIRST + NEXT + LAST.
        let mut bmp = Vec::new();
        bmp.extend_from_slice(&UPDATETYPE_BITMAP.to_le_bytes());
        bmp.extend_from_slice(&1u16.to_le_bytes());
        for v in [0u16, 0, 0, 0, 1, 1, 24, 0, 3] {
            bmp.extend_from_slice(&v.to_le_bytes());
        }
        bmp.extend_from_slice(&[0x11, 0x22, 0x33]);

        let fb = Arc::new(Mutex::new(Framebuffer::new(8, 8).unwrap()));
        let (ev_tx, mut ev_rx) = mpsc::channel(8);
        let mut reasm = FastPathReassembler::new();
        reasm
            .process_payload(
                &fp_chunk(
                    FASTPATH_UPDATETYPE_BITMAP,
                    FASTPATH_FRAGMENT_FIRST,
                    &bmp[..8],
                ),
                &fb,
                &ev_tx,
            )
            .unwrap();
        reasm
            .process_payload(
                &fp_chunk(
                    FASTPATH_UPDATETYPE_BITMAP,
                    FASTPATH_FRAGMENT_NEXT,
                    &bmp[8..16],
                ),
                &fb,
                &ev_tx,
            )
            .unwrap();
        reasm
            .process_payload(
                &fp_chunk(
                    FASTPATH_UPDATETYPE_BITMAP,
                    FASTPATH_FRAGMENT_LAST,
                    &bmp[16..],
                ),
                &fb,
                &ev_tx,
            )
            .unwrap();
        assert_eq!(
            fb.lock().unwrap().pixel_bgra(0, 0),
            Some([0x11, 0x22, 0x33, 0xFF])
        );
        assert!(matches!(
            ev_rx.try_recv().ok(),
            Some(RemoteDesktopEvent::FrameUpdated { .. })
        ));

        // NEXT without FIRST -> Protocol error.
        let mut r1 = FastPathReassembler::new();
        assert!(matches!(
            r1.process_payload(
                &fp_chunk(FASTPATH_UPDATETYPE_BITMAP, FASTPATH_FRAGMENT_NEXT, &[1, 2]),
                &fb,
                &ev_tx
            ),
            Err(RemoteDesktopError::Protocol(_))
        ));

        // LAST without FIRST -> Protocol error.
        let mut r2 = FastPathReassembler::new();
        assert!(matches!(
            r2.process_payload(
                &fp_chunk(FASTPATH_UPDATETYPE_BITMAP, FASTPATH_FRAGMENT_LAST, &[1, 2]),
                &fb,
                &ev_tx
            ),
            Err(RemoteDesktopError::Protocol(_))
        ));

        // FIRST while already active -> Protocol error.
        let mut r3 = FastPathReassembler::new();
        r3.process_payload(
            &fp_chunk(FASTPATH_UPDATETYPE_BITMAP, FASTPATH_FRAGMENT_FIRST, &[1]),
            &fb,
            &ev_tx,
        )
        .unwrap();
        assert!(matches!(
            r3.process_payload(
                &fp_chunk(FASTPATH_UPDATETYPE_BITMAP, FASTPATH_FRAGMENT_FIRST, &[2]),
                &fb,
                &ev_tx
            ),
            Err(RemoteDesktopError::Protocol(_))
        ));

        // Mismatched update_code mid-sequence -> Protocol error.
        let mut r4 = FastPathReassembler::new();
        r4.process_payload(
            &fp_chunk(FASTPATH_UPDATETYPE_BITMAP, FASTPATH_FRAGMENT_FIRST, &[1]),
            &fb,
            &ev_tx,
        )
        .unwrap();
        assert!(matches!(
            r4.process_payload(
                &fp_chunk(
                    FASTPATH_UPDATETYPE_SYNCHRONIZE,
                    FASTPATH_FRAGMENT_LAST,
                    &[2]
                ),
                &fb,
                &ev_tx
            ),
            Err(RemoteDesktopError::Protocol(_))
        ));

        // Exceeding 262,144-byte multifragment limit -> Protocol error.
        let mut r5 = FastPathReassembler::new();
        let big = vec![0u8; 65_535];
        r5.process_payload(
            &fp_chunk(FASTPATH_UPDATETYPE_BITMAP, FASTPATH_FRAGMENT_FIRST, &big),
            &fb,
            &ev_tx,
        )
        .unwrap();
        for _ in 0..3 {
            r5.process_payload(
                &fp_chunk(FASTPATH_UPDATETYPE_BITMAP, FASTPATH_FRAGMENT_NEXT, &big),
                &fb,
                &ev_tx,
            )
            .unwrap();
        }
        // 4 * 65535 = 262140; adding 5 bytes = 262145 > 262144 -> error!
        assert!(matches!(
            r5.process_payload(
                &fp_chunk(FASTPATH_UPDATETYPE_BITMAP, FASTPATH_FRAGMENT_LAST, &[0; 5]),
                &fb,
                &ev_tx
            ),
            Err(RemoteDesktopError::Protocol(_))
        ));
    }

    /// Build a raw MS-RDPEGFX PDU with header.
    fn gfx_pdu(cmd_id: u16, body: &[u8]) -> Vec<u8> {
        let len = (8 + body.len()) as u32;
        let mut out = Vec::with_capacity(len as usize);
        out.extend_from_slice(&cmd_id.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(body);
        out
    }

    /// Wrap raw GFX PDUs inside an uncompressed ZGFX SINGLE segment, then DVC DATA + SVC chunks,
    /// and transmit over `drdynvc` MCS channel `dvc_chan`.
    async fn send_gfx_dvc_msg<W: AsyncWrite + Unpin>(
        w: &mut W,
        dvc_svc_chan: u16,
        gfx_dvc_id: u32,
        raw_gfx_pdus: &[u8],
    ) {
        let mut zgfx = Vec::with_capacity(2 + raw_gfx_pdus.len());
        zgfx.push(0xE0); // SINGLE
        zgfx.push(0x04); // RDP8 uncompressed
        zgfx.extend_from_slice(raw_gfx_pdus);
        for chunk in DvcMux::encode_send(gfx_dvc_id, &zgfx) {
            w.write_all(&wrap_mcs_send_data_ind_on(dvc_svc_chan, &chunk))
                .await
                .unwrap();
        }
        w.flush().await.unwrap();
    }

    /// Send `DYNVC_CREATE_REQ` on `dvc_svc_chan` to open a dynamic channel.
    async fn send_dvc_create<W: AsyncWrite + Unpin>(
        w: &mut W,
        dvc_svc_chan: u16,
        dvc_id: u8,
        name: &str,
    ) {
        let mut req = vec![dvc::DYNVC_CMD_CREATE << 4, dvc_id];
        req.extend_from_slice(name.as_bytes());
        req.push(0);
        for chunk in cliprdr::chunk_svc_pdu(&req, 0) {
            w.write_all(&wrap_mcs_send_data_ind_on(dvc_svc_chan, &chunk))
                .await
                .unwrap();
        }
        w.flush().await.unwrap();
    }

    /// Read the next DVC message sent by the client on `dvc_svc_chan` (returns `(cmd, dvc_id, payload)`).
    async fn read_client_dvc<R: AsyncRead + Unpin>(
        r: &mut R,
        expected_svc_chan: u16,
    ) -> (u8, u8, Vec<u8>) {
        let pdu = tokio::time::timeout(Duration::from_secs(3), read_pdu(r))
            .await
            .expect("client DVC PDU in time")
            .unwrap();
        let IncomingPdu::Tpkt(tpkt) = pdu else {
            panic!("expected TPKT DVC PDU");
        };
        let (chan, body) = decode_client_mcs_send_data_req(&tpkt);
        assert_eq!(chan, expected_svc_chan);
        let dvc_bytes = &body[8..]; // skip 8-byte CHANNEL_PDU_HEADER
        let cmd = (dvc_bytes[0] >> 4) & 0x0F;
        let dvc_id = dvc_bytes[1];
        (cmd, dvc_id, dvc_bytes[2..].to_vec())
    }

    fn build_gfx_reset_pdu(w: u32, h: u32) -> Vec<u8> {
        let mut body = Vec::with_capacity(332);
        body.extend_from_slice(&w.to_le_bytes());
        body.extend_from_slice(&h.to_le_bytes());
        body.extend_from_slice(&1u32.to_le_bytes());
        body.extend_from_slice(&0i32.to_le_bytes());
        body.extend_from_slice(&0i32.to_le_bytes());
        body.extend_from_slice(&((w as i32) - 1).to_le_bytes());
        body.extend_from_slice(&((h as i32) - 1).to_le_bytes());
        body.extend_from_slice(&1u32.to_le_bytes());
        body.resize(332, 0);
        gfx_pdu(gfx::wire::CMDID_RESETGRAPHICS, &body)
    }

    fn build_gfx_setup_and_solid_frame(
        frame_id: u32,
        w: u16,
        h: u16,
        bgra: [u8; 4],
        include_setup: bool,
    ) -> Vec<u8> {
        let mut out = Vec::new();
        if include_setup {
            let mut cs = Vec::new();
            cs.extend_from_slice(&1u16.to_le_bytes());
            cs.extend_from_slice(&w.to_le_bytes());
            cs.extend_from_slice(&h.to_le_bytes());
            cs.push(gfx::wire::PIXEL_FORMAT_XRGB_8888);
            out.extend_from_slice(&gfx_pdu(gfx::wire::CMDID_CREATESURFACE, &cs));

            let mut map = Vec::new();
            map.extend_from_slice(&1u16.to_le_bytes());
            map.extend_from_slice(&0u16.to_le_bytes());
            map.extend_from_slice(&0u32.to_le_bytes());
            map.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&gfx_pdu(gfx::wire::CMDID_MAPSURFACETOOUTPUT, &map));
        }

        let mut sf = Vec::new();
        sf.extend_from_slice(&0u32.to_le_bytes());
        sf.extend_from_slice(&frame_id.to_le_bytes());
        out.extend_from_slice(&gfx_pdu(gfx::wire::CMDID_STARTFRAME, &sf));

        let mut fill = Vec::new();
        fill.extend_from_slice(&1u16.to_le_bytes());
        fill.extend_from_slice(&bgra);
        fill.extend_from_slice(&1u16.to_le_bytes());
        for v in [0u16, 0, w, h] {
            fill.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&gfx_pdu(gfx::wire::CMDID_SOLIDFILL, &fill));
        out.extend_from_slice(&gfx_pdu(gfx::wire::CMDID_ENDFRAME, &frame_id.to_le_bytes()));
        out
    }

    #[tokio::test]
    async fn gfx_mock_server_handshake_frame_decode_and_ack() {
        const DVC_SVC: u16 = 1005;
        let (srv_stream, cli_stream) = tokio::io::duplex(128 * 1024);
        let (srv_r, mut srv_w) = tokio::io::split(srv_stream);
        let (cli_r, cli_w) = tokio::io::split(cli_stream);
        let fb = Arc::new(Mutex::new(Framebuffer::new(16, 16).unwrap()));
        let fb_check = Arc::clone(&fb);
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let (ev_tx, mut ev_rx) = mpsc::channel(32);

        let cfg = RemoteDesktopConfig {
            protocol: RemoteDesktopProtocol::Rdp,
            host: "127.0.0.1".into(),
            port: 3389,
            width: 16,
            height: 16,
            gfx: true,
            ..Default::default()
        };
        let cli_task = tokio::spawn(async move {
            run_after_transport(cfg, true, BufReader::new(cli_r), cli_w, fb, cmd_rx, ev_tx).await
        });

        let mut srv_r = BufReader::new(srv_r);
        let _ = read_pdu(&mut srv_r).await.unwrap();
        serve_mcs_setup(&mut srv_r, &mut srv_w, &[DVC_SVC], &[1006, 1003, DVC_SVC])
            .await
            .unwrap();
        let _ = read_pdu(&mut srv_r).await.unwrap();
        serve_activation(&mut srv_r, &mut srv_w, &build_demand_active_pdu(26, 1))
            .await
            .unwrap();

        let ev = tokio::time::timeout(Duration::from_secs(3), ev_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(ev, RemoteDesktopEvent::Connected { .. }));

        // Open Graphics DVC on channel 7 -> client sends CREATE_RSP(SUCCESS) + CapsAdvertise.
        send_dvc_create(&mut srv_w, DVC_SVC, 7, GFX_DVC_NAME).await;
        let (c1, id1, body1) = read_client_dvc(&mut srv_r, DVC_SVC).await;
        assert_eq!((c1, id1), (dvc::DYNVC_CMD_CREATE, 7));
        assert_eq!(
            u32::from_le_bytes(body1[..4].try_into().unwrap()),
            dvc::STATUS_SUCCESS
        );

        let (c2, id2, caps_adv) = read_client_dvc(&mut srv_r, DVC_SVC).await;
        assert_eq!((c2, id2), (dvc::DYNVC_CMD_DATA, 7));
        assert_eq!(
            u16::from_le_bytes([caps_adv[0], caps_adv[1]]),
            gfx::wire::CMDID_CAPSADVERTISE
        );

        // Server sends CapsConfirm + surface + StartFrame + SolidFill + EndFrame.
        let mut msg = Vec::new();
        let mut cc = Vec::new();
        cc.extend_from_slice(&gfx::wire::CAPVERSION_104.to_le_bytes());
        cc.extend_from_slice(&4u32.to_le_bytes());
        cc.extend_from_slice(
            &(gfx::wire::CAPS_FLAG_SMALL_CACHE | gfx::wire::CAPS_FLAG_AVC_DISABLED).to_le_bytes(),
        );
        msg.extend_from_slice(&gfx_pdu(gfx::wire::CMDID_CAPSCONFIRM, &cc));
        msg.extend_from_slice(&build_gfx_setup_and_solid_frame(
            42,
            16,
            16,
            [0xAA, 0xBB, 0xCC, 0xFF],
            true,
        ));
        send_gfx_dvc_msg(&mut srv_w, DVC_SVC, 7, &msg).await;

        // Expect FrameUpdated and FrameAcknowledge(frameId = 42, totalFramesDecoded = 1).
        let ev_frame = tokio::time::timeout(Duration::from_secs(3), ev_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(ev_frame, RemoteDesktopEvent::FrameUpdated { .. }));
        assert_eq!(
            fb_check.lock().unwrap().pixel_bgra(5, 5),
            Some([0xAA, 0xBB, 0xCC, 0xFF])
        );

        let (c3, id3, ack) = read_client_dvc(&mut srv_r, DVC_SVC).await;
        assert_eq!((c3, id3), (dvc::DYNVC_CMD_DATA, 7));
        assert_eq!(
            u16::from_le_bytes([ack[0], ack[1]]),
            gfx::wire::CMDID_FRAMEACKNOWLEDGE
        );
        let ack_frame_id = u32::from_le_bytes(ack[12..16].try_into().unwrap());
        let ack_total = u32::from_le_bytes(ack[16..20].try_into().unwrap());
        assert_eq!((ack_frame_id, ack_total), (42, 1));

        let _ = cmd_tx.send(RemoteDesktopCommand::Disconnect).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), cli_task).await;
    }

    #[tokio::test]
    async fn gfx_reset_graphics_plus_reactivation_produces_one_resized_and_keeps_pipeline() {
        const DVC_SVC: u16 = 1005;
        let (srv_stream, cli_stream) = tokio::io::duplex(128 * 1024);
        let (srv_r, mut srv_w) = tokio::io::split(srv_stream);
        let (cli_r, cli_w) = tokio::io::split(cli_stream);
        let fb = Arc::new(Mutex::new(Framebuffer::new(16, 16).unwrap()));
        let fb_check = Arc::clone(&fb);
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let (ev_tx, mut ev_rx) = mpsc::channel(32);

        let cfg = RemoteDesktopConfig {
            protocol: RemoteDesktopProtocol::Rdp,
            host: "127.0.0.1".into(),
            port: 3389,
            width: 16,
            height: 16,
            gfx: true,
            ..Default::default()
        };
        let cli_task = tokio::spawn(async move {
            run_after_transport(cfg, true, BufReader::new(cli_r), cli_w, fb, cmd_rx, ev_tx).await
        });

        let mut srv_r = BufReader::new(srv_r);
        let _ = read_pdu(&mut srv_r).await.unwrap();
        serve_mcs_setup(&mut srv_r, &mut srv_w, &[DVC_SVC], &[1006, 1003, DVC_SVC])
            .await
            .unwrap();
        let _ = read_pdu(&mut srv_r).await.unwrap();
        serve_activation(&mut srv_r, &mut srv_w, &build_demand_active_pdu(26, 1))
            .await
            .unwrap();
        let _ = ev_rx.recv().await.unwrap(); // Connected

        send_dvc_create(&mut srv_w, DVC_SVC, 7, GFX_DVC_NAME).await;
        let _ = read_client_dvc(&mut srv_r, DVC_SVC).await; // CREATE_RSP
        let _ = read_client_dvc(&mut srv_r, DVC_SVC).await; // CapsAdvertise

        // 1. Server sends ResetGraphics(32, 24) + surface(32x24) + frame 1.
        let mut msg1 = build_gfx_reset_pdu(32, 24);
        msg1.extend_from_slice(&build_gfx_setup_and_solid_frame(
            1,
            32,
            24,
            [0x10, 0x20, 0x30, 0xFF],
            true,
        ));
        send_gfx_dvc_msg(&mut srv_w, DVC_SVC, 7, &msg1).await;

        let mut resizes = Vec::new();
        while resizes.is_empty() {
            if let RemoteDesktopEvent::Resized { width, height } =
                tokio::time::timeout(Duration::from_secs(3), ev_rx.recv())
                    .await
                    .unwrap()
                    .unwrap()
            {
                resizes.push((width, height));
            }
        }
        assert_eq!(resizes, vec![(32, 24)]);
        let _ = read_client_dvc(&mut srv_r, DVC_SVC).await; // FrameAck(1)

        // 2. Server ALSO triggers Deactivate-Reactivate to the SAME 32x24 size (like xrdp).
        let mut deact = Vec::new();
        deact.extend_from_slice(&14u16.to_le_bytes());
        deact.extend_from_slice(&(PDUTYPE_DEACTIVATEALLPDU | 0x0010).to_le_bytes());
        deact.extend_from_slice(&1002u16.to_le_bytes());
        deact.extend_from_slice(&1u32.to_le_bytes());
        deact.extend_from_slice(&4u16.to_le_bytes());
        deact.extend_from_slice(&[0u8; 2]);
        srv_w
            .write_all(&wrap_mcs_send_data_ind(&deact))
            .await
            .unwrap();
        srv_w.flush().await.unwrap();

        // Build DemandActive with Bitmap capability dims = 32x24.
        let mut bmp_cap = [0u8; 24];
        bmp_cap[8..10].copy_from_slice(&32u16.to_le_bytes());
        bmp_cap[10..12].copy_from_slice(&24u16.to_le_bytes());
        let mut caps = Vec::new();
        push_cap(&mut caps, 0x0002, &bmp_cap);
        let da_len = 26 + caps.len();
        let mut da32 = Vec::with_capacity(da_len);
        da32.extend_from_slice(&(da_len as u16).to_le_bytes());
        da32.extend_from_slice(&(PDUTYPE_DEMANDACTIVEPDU | 0x0010).to_le_bytes());
        da32.extend_from_slice(&1002u16.to_le_bytes());
        da32.extend_from_slice(&2u32.to_le_bytes());
        da32.extend_from_slice(&4u16.to_le_bytes());
        da32.extend_from_slice(&((4 + caps.len()) as u16).to_le_bytes());
        da32.extend_from_slice(b"RDP\0");
        da32.extend_from_slice(&1u16.to_le_bytes());
        da32.extend_from_slice(&0u16.to_le_bytes());
        da32.extend_from_slice(&caps);
        da32.extend_from_slice(&0u32.to_le_bytes());
        serve_activation(&mut srv_r, &mut srv_w, &da32)
            .await
            .unwrap();

        // 3. Send frame 2 WITHOUT recreating surface 1 -> proves Deactivate-Reactivate did NOT clear GfxPipeline!
        let msg2 = build_gfx_setup_and_solid_frame(2, 32, 24, [0x44, 0x55, 0x66, 0xFF], false);
        send_gfx_dvc_msg(&mut srv_w, DVC_SVC, 7, &msg2).await;
        let _ = read_client_dvc(&mut srv_r, DVC_SVC).await; // FrameAck(2)

        // Drain events: MUST NOT have a second Resized event!
        while let Ok(Some(ev)) =
            tokio::time::timeout(Duration::from_millis(100), ev_rx.recv()).await
        {
            if let RemoteDesktopEvent::Resized { width, height } = ev {
                resizes.push((width, height));
            }
        }
        assert_eq!(
            resizes,
            vec![(32, 24)],
            "duplicate Resized must be suppressed"
        );
        assert_eq!(
            fb_check.lock().unwrap().pixel_bgra(10, 10),
            Some([0x44, 0x55, 0x66, 0xFF])
        );

        let _ = cmd_tx.send(RemoteDesktopCommand::Disconnect).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), cli_task).await;
    }

    #[tokio::test]
    async fn gfx_unsupported_codec_emits_terminal_event_with_no_separate_disconnected() {
        const DVC_SVC: u16 = 1005;
        let (srv_stream, cli_stream) = tokio::io::duplex(128 * 1024);
        let (srv_r, mut srv_w) = tokio::io::split(srv_stream);
        let (cli_r, cli_w) = tokio::io::split(cli_stream);
        let fb = Arc::new(Mutex::new(Framebuffer::new(16, 16).unwrap()));
        let (_cmd_tx, cmd_rx) = mpsc::channel(16);
        let (ev_tx, mut ev_rx) = mpsc::channel(32);

        let cfg = RemoteDesktopConfig {
            protocol: RemoteDesktopProtocol::Rdp,
            host: "127.0.0.1".into(),
            port: 3389,
            width: 16,
            height: 16,
            gfx: true,
            ..Default::default()
        };
        let cli_task = tokio::spawn(async move {
            run_after_transport(cfg, true, BufReader::new(cli_r), cli_w, fb, cmd_rx, ev_tx).await
        });

        let mut srv_r = BufReader::new(srv_r);
        let _ = read_pdu(&mut srv_r).await.unwrap();
        serve_mcs_setup(&mut srv_r, &mut srv_w, &[DVC_SVC], &[1006, 1003, DVC_SVC])
            .await
            .unwrap();
        let _ = read_pdu(&mut srv_r).await.unwrap();
        serve_activation(&mut srv_r, &mut srv_w, &build_demand_active_pdu(26, 1))
            .await
            .unwrap();
        let _ = ev_rx.recv().await.unwrap(); // Connected

        send_dvc_create(&mut srv_w, DVC_SVC, 7, GFX_DVC_NAME).await;
        let _ = read_client_dvc(&mut srv_r, DVC_SVC).await;
        let _ = read_client_dvc(&mut srv_r, DVC_SVC).await;

        // Send CreateSurface + WireToSurface1 with AVC420 (0x000B).
        let mut bad = Vec::new();
        let mut cs = Vec::new();
        cs.extend_from_slice(&1u16.to_le_bytes());
        cs.extend_from_slice(&16u16.to_le_bytes());
        cs.extend_from_slice(&16u16.to_le_bytes());
        cs.push(gfx::wire::PIXEL_FORMAT_XRGB_8888);
        bad.extend_from_slice(&gfx_pdu(gfx::wire::CMDID_CREATESURFACE, &cs));

        let mut w1 = Vec::new();
        w1.extend_from_slice(&1u16.to_le_bytes());
        w1.extend_from_slice(&gfx::wire::CODEC_AVC420.to_le_bytes());
        w1.push(gfx::wire::PIXEL_FORMAT_XRGB_8888);
        for v in [0u16, 0, 16, 16] {
            w1.extend_from_slice(&v.to_le_bytes());
        }
        w1.extend_from_slice(&4u32.to_le_bytes());
        w1.extend_from_slice(&[0u8; 4]);
        bad.extend_from_slice(&gfx_pdu(gfx::wire::CMDID_WIRETOSURFACE_1, &w1));
        send_gfx_dvc_msg(&mut srv_w, DVC_SVC, 7, &bad).await;

        let ev = tokio::time::timeout(Duration::from_secs(3), ev_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            ev,
            RemoteDesktopEvent::GraphicsUnsupported {
                codec: gfx::wire::CODEC_AVC420
            }
        );

        // Session exits cleanly (`Ok(())`) and closes ev_tx without emitting `Disconnected`.
        let res = tokio::time::timeout(Duration::from_secs(3), cli_task)
            .await
            .unwrap()
            .unwrap();
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(
            ev_rx.recv().await,
            None,
            "no Disconnected event after GraphicsUnsupported"
        );
    }

    #[tokio::test]
    async fn gfx_full_decode_queue_stalls_socket_while_input_flows_and_liveness_stays_alive() {
        const DVC_SVC: u16 = 1005;
        let (srv_stream, cli_stream) = tokio::io::duplex(256 * 1024);
        let (srv_r, mut srv_w) = tokio::io::split(srv_stream);
        let (cli_r, cli_w) = tokio::io::split(cli_stream);
        let fb = Arc::new(Mutex::new(Framebuffer::new(16, 16).unwrap()));
        let (cmd_tx, cmd_rx) = mpsc::channel(32);
        let (ev_tx, mut ev_rx) = mpsc::channel(64);
        let gate: GfxDecodeGate = Arc::new((Mutex::new(GfxGateState::Run), Condvar::new()));
        let gate_ctl = Arc::clone(&gate);

        let cfg = RemoteDesktopConfig {
            protocol: RemoteDesktopProtocol::Rdp,
            host: "127.0.0.1".into(),
            port: 3389,
            width: 16,
            height: 16,
            gfx: true,
            ..Default::default()
        };
        let cli_task = tokio::spawn(async move {
            run_after_transport_inner(
                cfg,
                PROTOCOL_SSL,
                BufReader::new(cli_r),
                cli_w,
                fb,
                cmd_rx,
                ev_tx,
                Some(gate),
            )
            .await
        });

        let mut srv_r = BufReader::new(srv_r);
        let _ = read_pdu(&mut srv_r).await.unwrap();
        serve_mcs_setup(&mut srv_r, &mut srv_w, &[DVC_SVC], &[1006, 1003, DVC_SVC])
            .await
            .unwrap();
        let _ = read_pdu(&mut srv_r).await.unwrap();
        // Server supports Refresh Rect so liveness probing is active.
        serve_activation(
            &mut srv_r,
            &mut srv_w,
            &build_demand_active_with_refresh_rect(1, true),
        )
        .await
        .unwrap();
        let _ = ev_rx.recv().await.unwrap(); // Connected

        send_dvc_create(&mut srv_w, DVC_SVC, 7, GFX_DVC_NAME).await;
        let _ = read_client_dvc(&mut srv_r, DVC_SVC).await; // CREATE_RSP
        let _ = read_client_dvc(&mut srv_r, DVC_SVC).await; // CapsAdvertise

        // Create surface before pausing the decode worker.
        let init_msg = build_gfx_setup_and_solid_frame(1, 16, 16, [1, 2, 3, 255], true);
        send_gfx_dvc_msg(&mut srv_w, DVC_SVC, 7, &init_msg).await;
        let _ = read_client_dvc(&mut srv_r, DVC_SVC).await; // FrameAck(1)

        // Pause the decode worker, then send 10 frames (1 popped into worker + 8 fill queue + 1 stays on socket).
        *gate_ctl.0.lock().unwrap() = GfxGateState::Pause;
        for fid in 2..=11u32 {
            let f = build_gfx_setup_and_solid_frame(fid, 16, 16, [fid as u8, 2, 3, 255], false);
            send_gfx_dvc_msg(&mut srv_w, DVC_SVC, 7, &f).await;
        }
        // Let the I/O task pull until the decode queue is full.
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Even while the socket read is stalled by full decode queue, keyboard & pointer input still flow!
        cmd_tx
            .send(RemoteDesktopCommand::Key {
                keysym: 0x61,
                scancode: 0x1E,
                down: true,
            })
            .await
            .unwrap();
        cmd_tx
            .send(RemoteDesktopCommand::Pointer {
                x: 4,
                y: 5,
                buttons: 0,
            })
            .await
            .unwrap();

        let mut key_buf = [0u8; 4];
        tokio::time::timeout(Duration::from_secs(2), srv_r.read_exact(&mut key_buf))
            .await
            .expect("key arrived while decode queue was full")
            .unwrap();
        assert_eq!(key_buf, [0x04, 4, 0x00, 0x1E]);

        let mut ptr_buf = [0u8; 9];
        tokio::time::timeout(Duration::from_secs(2), srv_r.read_exact(&mut ptr_buf))
            .await
            .expect("pointer arrived while decode queue was full")
            .unwrap();
        assert_eq!(ptr_buf[0], 0x04);
        assert_eq!(ptr_buf[1], 9);

        // Advance virtual time well past DEAD_AFTER (90s > 60s): liveness MUST treat busy queue as busy!
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(90)).await;
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert!(
            !cli_task.is_finished(),
            "busy decode queue must never trigger ConnectionLost"
        );
        tokio::time::resume();

        // Release decode worker gate -> all 10 queued frames drain and get acknowledged with non-zero queue depth first!
        {
            let mut paused = gate_ctl.0.lock().unwrap();
            *paused = GfxGateState::Run;
            gate_ctl.1.notify_all();
        }
        let mut saw_nonzero_depth = false;
        let mut acked_ids = Vec::new();
        for _ in 0..10 {
            let (cmd, id, ack) = read_client_dvc(&mut srv_r, DVC_SVC).await;
            assert_eq!((cmd, id), (dvc::DYNVC_CMD_DATA, 7));
            assert_eq!(
                u16::from_le_bytes([ack[0], ack[1]]),
                gfx::wire::CMDID_FRAMEACKNOWLEDGE
            );
            let qdepth = u32::from_le_bytes(ack[8..12].try_into().unwrap());
            let fid = u32::from_le_bytes(ack[12..16].try_into().unwrap());
            if qdepth > 0 {
                saw_nonzero_depth = true;
            }
            acked_ids.push(fid);
        }
        assert!(
            saw_nonzero_depth,
            "FrameAcknowledge must report real non-zero queue depth while backlog drains"
        );
        assert_eq!(acked_ids, (2..=11u32).collect::<Vec<_>>());

        let _ = cmd_tx.send(RemoteDesktopCommand::Disconnect).await;
        let res = tokio::time::timeout(Duration::from_secs(2), cli_task)
            .await
            .unwrap()
            .unwrap();
        assert!(res.is_ok(), "{res:?}");
    }

    fn build_deactivate_all_pdu(share_id: u32) -> Vec<u8> {
        let mut deact = Vec::new();
        deact.extend_from_slice(&14u16.to_le_bytes());
        deact.extend_from_slice(&(PDUTYPE_DEACTIVATEALLPDU | 0x0010).to_le_bytes());
        deact.extend_from_slice(&1002u16.to_le_bytes());
        deact.extend_from_slice(&share_id.to_le_bytes());
        deact.extend_from_slice(&4u16.to_le_bytes());
        deact.extend_from_slice(&[0u8; 2]);
        deact
    }

    fn build_demand_active_with_dims(share_id: u32, width: u16, height: u16) -> Vec<u8> {
        let mut bmp_cap = [0u8; 24];
        bmp_cap[8..10].copy_from_slice(&width.to_le_bytes());
        bmp_cap[10..12].copy_from_slice(&height.to_le_bytes());
        let mut caps = Vec::new();
        push_cap(&mut caps, 0x0002, &bmp_cap);
        let da_len = 26 + caps.len();
        let mut da = Vec::with_capacity(da_len);
        da.extend_from_slice(&(da_len as u16).to_le_bytes());
        da.extend_from_slice(&(PDUTYPE_DEMANDACTIVEPDU | 0x0010).to_le_bytes());
        da.extend_from_slice(&1002u16.to_le_bytes());
        da.extend_from_slice(&share_id.to_le_bytes());
        da.extend_from_slice(&4u16.to_le_bytes());
        da.extend_from_slice(&((4 + caps.len()) as u16).to_le_bytes());
        da.extend_from_slice(b"RDP\0");
        da.extend_from_slice(&1u16.to_le_bytes());
        da.extend_from_slice(&0u16.to_le_bytes());
        da.extend_from_slice(&caps);
        da.extend_from_slice(&0u32.to_le_bytes());
        da
    }

    #[tokio::test]
    async fn gfx_worker_exit_in_main_loop_returns_protocol_error_promptly() {
        const DVC_SVC: u16 = 1005;
        let (srv_stream, cli_stream) = tokio::io::duplex(128 * 1024);
        let (srv_r, mut srv_w) = tokio::io::split(srv_stream);
        let (cli_r, cli_w) = tokio::io::split(cli_stream);
        let fb = Arc::new(Mutex::new(Framebuffer::new(16, 16).unwrap()));
        let (_cmd_tx, cmd_rx) = mpsc::channel(16);
        let (ev_tx, mut ev_rx) = mpsc::channel(32);
        let gate: GfxDecodeGate = Arc::new((Mutex::new(GfxGateState::Run), Condvar::new()));
        let gate_ctl = Arc::clone(&gate);

        let cfg = RemoteDesktopConfig {
            protocol: RemoteDesktopProtocol::Rdp,
            host: "127.0.0.1".into(),
            port: 3389,
            width: 16,
            height: 16,
            gfx: true,
            ..Default::default()
        };
        let cli_task = tokio::spawn(async move {
            run_after_transport_inner(
                cfg,
                PROTOCOL_SSL,
                BufReader::new(cli_r),
                cli_w,
                fb,
                cmd_rx,
                ev_tx,
                Some(gate),
            )
            .await
        });

        let mut srv_r = BufReader::new(srv_r);
        let _ = read_pdu(&mut srv_r).await.unwrap();
        serve_mcs_setup(&mut srv_r, &mut srv_w, &[DVC_SVC], &[1006, 1003, DVC_SVC])
            .await
            .unwrap();
        let _ = read_pdu(&mut srv_r).await.unwrap();
        serve_activation(&mut srv_r, &mut srv_w, &build_demand_active_pdu(26, 1))
            .await
            .unwrap();
        let _ = ev_rx.recv().await.unwrap(); // Connected

        // Force the worker thread to exit without sending a reply once woken.
        *gate_ctl.0.lock().unwrap() = GfxGateState::Exit;
        send_dvc_create(&mut srv_w, DVC_SVC, 7, GFX_DVC_NAME).await;

        let res = tokio::time::timeout(Duration::from_secs(2), cli_task)
            .await
            .expect("main loop must exit promptly when worker terminates instead of busy-spinning")
            .unwrap();
        match res {
            Err(RemoteDesktopError::Protocol(msg)) => {
                assert!(msg.contains("terminated unexpectedly"), "unexpected: {msg}");
            }
            other => panic!("expected Protocol error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn gfx_worker_exit_during_reactivation_returns_protocol_error_promptly() {
        const DVC_SVC: u16 = 1005;
        let (srv_stream, cli_stream) = tokio::io::duplex(128 * 1024);
        let (srv_r, mut srv_w) = tokio::io::split(srv_stream);
        let (cli_r, cli_w) = tokio::io::split(cli_stream);
        let fb = Arc::new(Mutex::new(Framebuffer::new(16, 16).unwrap()));
        let (_cmd_tx, cmd_rx) = mpsc::channel(16);
        let (ev_tx, mut ev_rx) = mpsc::channel(32);
        let gate: GfxDecodeGate = Arc::new((Mutex::new(GfxGateState::Run), Condvar::new()));
        let gate_ctl = Arc::clone(&gate);

        let cfg = RemoteDesktopConfig {
            protocol: RemoteDesktopProtocol::Rdp,
            host: "127.0.0.1".into(),
            port: 3389,
            width: 16,
            height: 16,
            gfx: true,
            ..Default::default()
        };
        let cli_task = tokio::spawn(async move {
            run_after_transport_inner(
                cfg,
                PROTOCOL_SSL,
                BufReader::new(cli_r),
                cli_w,
                fb,
                cmd_rx,
                ev_tx,
                Some(gate),
            )
            .await
        });

        let mut srv_r = BufReader::new(srv_r);
        let _ = read_pdu(&mut srv_r).await.unwrap();
        serve_mcs_setup(&mut srv_r, &mut srv_w, &[DVC_SVC], &[1006, 1003, DVC_SVC])
            .await
            .unwrap();
        let _ = read_pdu(&mut srv_r).await.unwrap();
        serve_activation(&mut srv_r, &mut srv_w, &build_demand_active_pdu(26, 1))
            .await
            .unwrap();
        let _ = ev_rx.recv().await.unwrap(); // Connected

        send_dvc_create(&mut srv_w, DVC_SVC, 7, GFX_DVC_NAME).await;
        let _ = read_client_dvc(&mut srv_r, DVC_SVC).await; // CREATE_RSP
        let _ = read_client_dvc(&mut srv_r, DVC_SVC).await; // CapsAdvertise

        // Enter Deactivation-Reactivation loop, then trigger unexpected worker termination.
        srv_w
            .write_all(&wrap_mcs_send_data_ind(&build_deactivate_all_pdu(1)))
            .await
            .unwrap();
        srv_w.flush().await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;

        *gate_ctl.0.lock().unwrap() = GfxGateState::Exit;
        let msg = build_gfx_reset_pdu(32, 24);
        send_gfx_dvc_msg(&mut srv_w, DVC_SVC, 7, &msg).await;

        let res = tokio::time::timeout(Duration::from_secs(2), cli_task)
            .await
            .expect(
                "reactivation loop must exit promptly when worker terminates instead of busy-spinning",
            )
            .unwrap();
        match res {
            Err(RemoteDesktopError::Protocol(msg)) => {
                assert!(msg.contains("terminated unexpectedly"), "unexpected: {msg}");
            }
            other => panic!("expected Protocol error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn gfx_resized_during_reactivation_defers_display_control_layout_until_demand_active() {
        const DVC_SVC: u16 = 1005;
        let (srv_stream, cli_stream) = tokio::io::duplex(128 * 1024);
        let (srv_r, mut srv_w) = tokio::io::split(srv_stream);
        let (cli_r, cli_w) = tokio::io::split(cli_stream);
        let fb = Arc::new(Mutex::new(Framebuffer::new(16, 16).unwrap()));
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let (ev_tx, mut ev_rx) = mpsc::channel(32);

        let cfg = RemoteDesktopConfig {
            protocol: RemoteDesktopProtocol::Rdp,
            host: "127.0.0.1".into(),
            port: 3389,
            width: 16,
            height: 16,
            gfx: true,
            ..Default::default()
        };
        let cli_task = tokio::spawn(async move {
            run_after_transport(cfg, true, BufReader::new(cli_r), cli_w, fb, cmd_rx, ev_tx).await
        });

        let mut srv_r = BufReader::new(srv_r);
        let _ = read_pdu(&mut srv_r).await.unwrap();
        serve_mcs_setup(&mut srv_r, &mut srv_w, &[DVC_SVC], &[1006, 1003, DVC_SVC])
            .await
            .unwrap();
        let _ = read_pdu(&mut srv_r).await.unwrap();
        serve_activation(&mut srv_r, &mut srv_w, &build_demand_active_pdu(26, 1))
            .await
            .unwrap();
        let _ = ev_rx.recv().await.unwrap(); // Connected

        // 1. Open DisplayControl DVC (chan 4) and send DISPLAYCONTROL_CAPS_PDU.
        send_dvc_create(&mut srv_w, DVC_SVC, 4, DISPLAY_CONTROL_DVC_NAME).await;
        let (c_dc, id_dc, _) = read_client_dvc(&mut srv_r, DVC_SVC).await;
        assert_eq!((c_dc, id_dc), (dvc::DYNVC_CMD_CREATE, 4));
        let mut caps_pdu = Vec::with_capacity(20);
        caps_pdu.extend_from_slice(&5u32.to_le_bytes()); // DISPLAYCONTROL_PDU_TYPE_CAPS
        caps_pdu.extend_from_slice(&20u32.to_le_bytes());
        caps_pdu.extend_from_slice(&1u32.to_le_bytes()); // maxNumMonitors
        caps_pdu.extend_from_slice(&4096u32.to_le_bytes());
        caps_pdu.extend_from_slice(&4096u32.to_le_bytes());
        for chunk in DvcMux::encode_send(4, &caps_pdu) {
            srv_w
                .write_all(&wrap_mcs_send_data_ind_on(DVC_SVC, &chunk))
                .await
                .unwrap();
        }
        srv_w.flush().await.unwrap();
        let sup_ev = tokio::time::timeout(Duration::from_secs(2), ev_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sup_ev, RemoteDesktopEvent::DynamicResizeSupported(true));

        // 2. Open Graphics DVC (chan 7).
        send_dvc_create(&mut srv_w, DVC_SVC, 7, GFX_DVC_NAME).await;
        let _ = read_client_dvc(&mut srv_r, DVC_SVC).await; // CREATE_RSP
        let _ = read_client_dvc(&mut srv_r, DVC_SVC).await; // CapsAdvertise

        // 3. Server sends DeactivateAll -> client enters handle_deactivation_reactivation.
        srv_w
            .write_all(&wrap_mcs_send_data_ind(&build_deactivate_all_pdu(1)))
            .await
            .unwrap();
        srv_w.flush().await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;

        // 4. User queues a resize request while deactivated.
        cmd_tx
            .send(RemoteDesktopCommand::RequestResize {
                width: 800,
                height: 600,
                id: 99,
            })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;

        // 5. Server sends ResetGraphics(640, 480) over Graphics DVC while still deactivated.
        send_gfx_dvc_msg(&mut srv_w, DVC_SVC, 7, &build_gfx_reset_pdu(640, 480)).await;
        let ev = tokio::time::timeout(Duration::from_secs(2), ev_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            ev,
            RemoteDesktopEvent::Resized {
                width: 640,
                height: 480
            }
        );

        // Must NOT send DISPLAYCONTROL_MONITOR_LAYOUT_PDU while deactivated!
        let mid_pdu = tokio::time::timeout(Duration::from_millis(120), read_pdu(&mut srv_r)).await;
        assert!(
            mid_pdu.is_err(),
            "must not send DISPLAYCONTROL_MONITOR_LAYOUT_PDU mid-reactivation: {mid_pdu:?}"
        );

        // 6. Now complete DemandActive(640, 480) -> queued pending_resize (800x600) must fire NOW!
        serve_activation(
            &mut srv_r,
            &mut srv_w,
            &build_demand_active_with_dims(2, 640, 480),
        )
        .await
        .unwrap();

        let (cmd, dvc_id, body) = read_client_dvc(&mut srv_r, DVC_SVC).await;
        assert_eq!((cmd, dvc_id), (dvc::DYNVC_CMD_DATA, 4));
        assert_eq!(u32::from_le_bytes(body[0..4].try_into().unwrap()), 2); // MONITOR_LAYOUT
        assert_eq!(u32::from_le_bytes(body[28..32].try_into().unwrap()), 800);
        assert_eq!(u32::from_le_bytes(body[32..36].try_into().unwrap()), 600);

        let outcome_ev = tokio::time::timeout(Duration::from_secs(2), ev_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            outcome_ev,
            RemoteDesktopEvent::ResizeOutcome(ResizeOutcome {
                id: 99,
                asked: (800, 600),
                result: ResizeResult::Sent { size: (800, 600) },
            })
        );

        let _ = cmd_tx.send(RemoteDesktopCommand::Disconnect).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), cli_task).await;
    }

    #[tokio::test]
    async fn demand_active_preserves_already_composited_gfx_frame_at_new_size() {
        let (srv_stream, cli_stream) = tokio::io::duplex(64 * 1024);
        let (srv_r, mut srv_w) = tokio::io::split(srv_stream);
        let (cli_r, mut cli_w) = tokio::io::split(cli_stream);

        // Simulate the exact race: GFX worker already resized `fb` to (32, 24) and composited
        // non-black pixels, while `last_reported_size` is still (16, 16) when DemandActive arrives.
        let fb = Arc::new(Mutex::new(Framebuffer::new(32, 24).unwrap()));
        {
            let mut g = fb.lock().unwrap();
            let rect = g.validate_rect(0, 0, 32, 24).unwrap();
            let fill: Vec<u8> = (0..32 * 24)
                .flat_map(|_| [0x11u8, 0x22, 0x33, 0xFF])
                .collect();
            g.write_bgra_rect(rect, &fill).unwrap();
        }
        let fb_check = Arc::clone(&fb);

        let static_channels = HashMap::new();
        let mut cur_w = 16u16;
        let mut cur_h = 16u16;
        let mut last_reported_size = (16u16, 16u16);
        let mut view_only = false;
        let mut cliprdr = CliprdrState::new(false);
        let mut dvc_mux = DvcMux::new();
        let display_control = Arc::new(Mutex::new(DisplayControl::new(16, 16)));
        let mut gfx_worker: Option<GfxDecodeWorker> = None;
        let (mut cli_r, heard) = super::super::liveness::LiveReader::new(BufReader::new(cli_r));
        let mut pdu_reader = PduReader::new();
        let (_cmd_tx, mut cmd_rx) = mpsc::channel(8);
        let (ev_tx, mut ev_rx) = mpsc::channel(8);

        let srv_task = tokio::spawn(async move {
            let mut srv_r = BufReader::new(srv_r);
            serve_activation(
                &mut srv_r,
                &mut srv_w,
                &build_demand_active_with_dims(2, 32, 24),
            )
            .await
            .unwrap();
        });

        let outcome = handle_deactivation_reactivation(
            Duration::from_secs(3),
            1006,
            1003,
            &static_channels,
            None,
            None,
            &mut cur_w,
            &mut cur_h,
            &mut last_reported_size,
            &mut view_only,
            &mut cliprdr,
            &mut None,
            &mut None,
            &mut dvc_mux,
            &display_control,
            &mut gfx_worker,
            &heard,
            &mut pdu_reader,
            &mut cli_r,
            &mut cli_w,
            &fb,
            &mut cmd_rx,
            &ev_tx,
        )
        .await
        .unwrap();
        srv_task.await.unwrap();

        assert!(matches!(
            outcome,
            ReactivateOutcome::Active {
                width: 32,
                height: 24,
                ..
            }
        ));
        assert_eq!(last_reported_size, (32, 24));
        assert_eq!(
            ev_rx.recv().await,
            Some(RemoteDesktopEvent::Resized {
                width: 32,
                height: 24
            })
        );
        // Composited GFX pixels MUST NOT have been wiped to black!
        assert_eq!(
            fb_check.lock().unwrap().pixel_bgra(10, 10),
            Some([0x11, 0x22, 0x33, 0xFF])
        );
    }

    #[test]
    fn classic_compressed_32bpp_planar_bitmap_refused_unless_allow_planar() {
        // Encode a 4x4 solid RGB (R=0xEE, G=0x55, B=0x22) bitmap in RDP 6.0 planar format.
        let mut enc = ironrdp_graphics::rdp6::BitmapStreamEncoder::new(4, 4);
        let src_rgb: Vec<u8> = (0..16).flat_map(|_| [0xEEu8, 0x55, 0x22]).collect();
        let mut planar_stream = vec![0u8; 512];
        let planar_len = enc
            .encode_bitmap::<ironrdp_graphics::rdp6::RgbChannels>(
                &src_rgb,
                &mut planar_stream,
                true,
            )
            .unwrap();
        planar_stream.truncate(planar_len);

        let build_ts_update_bitmap = |left: u16, top: u16, flags: u16, payload: &[u8]| {
            let mut upd = Vec::new();
            upd.extend_from_slice(&1u16.to_le_bytes()); // numberRectangles = 1
            upd.extend_from_slice(&left.to_le_bytes());
            upd.extend_from_slice(&top.to_le_bytes());
            upd.extend_from_slice(&(left + 3).to_le_bytes()); // right (inclusive)
            upd.extend_from_slice(&(top + 3).to_le_bytes()); // bottom (inclusive)
            upd.extend_from_slice(&4u16.to_le_bytes()); // width
            upd.extend_from_slice(&4u16.to_le_bytes()); // height
            upd.extend_from_slice(&32u16.to_le_bytes()); // bitsPerPixel = 32
            upd.extend_from_slice(&flags.to_le_bytes());
            upd.extend_from_slice(&(payload.len() as u16).to_le_bytes());
            upd.extend_from_slice(payload);
            upd
        };

        // Case A: NO_BITMAP_COMPRESSION_HDR set (raw planar payload).
        let upd_no_hdr = build_ts_update_bitmap(
            0,
            0,
            BITMAP_COMPRESSION | NO_BITMAP_COMPRESSION_HDR,
            &planar_stream,
        );
        // Case B: NO_BITMAP_COMPRESSION_HDR clear (8-byte TS_CD_HEADER prefix + planar payload).
        let mut with_cd_hdr = Vec::with_capacity(8 + planar_stream.len());
        with_cd_hdr.extend_from_slice(&0u16.to_le_bytes()); // cbCompFirstRowSize
        with_cd_hdr.extend_from_slice(&(planar_stream.len() as u16).to_le_bytes()); // cbCompMainBodySize
        with_cd_hdr.extend_from_slice(&16u16.to_le_bytes()); // cbScanWidth
        with_cd_hdr.extend_from_slice(&64u16.to_le_bytes()); // cbUncompressedSize
        with_cd_hdr.extend_from_slice(&planar_stream);
        let upd_with_hdr = build_ts_update_bitmap(4, 4, BITMAP_COMPRESSION, &with_cd_hdr);

        // Case C: truncated TS_CD_HEADER (< 8 bytes).
        let upd_short_hdr = build_ts_update_bitmap(0, 0, BITMAP_COMPRESSION, &[0u8; 4]);

        let fb = Arc::new(Mutex::new(Framebuffer::new(16, 16).unwrap()));

        // With allow_planar = false (default `apply_bitmap_update`), compressed 32bpp is refused.
        let err_a = apply_bitmap_update(&upd_no_hdr, &fb).unwrap_err();
        assert!(err_a.to_string().contains("planar"), "{err_a}");
        let err_b = apply_bitmap_update(&upd_with_hdr, &fb).unwrap_err();
        assert!(err_b.to_string().contains("planar"), "{err_b}");

        // With allow_planar = true, both variants decode accurately to BGRA [0x22, 0x55, 0xEE, 0xFF].
        apply_bitmap_update_with_planar(&upd_no_hdr, &fb, true)
            .unwrap()
            .unwrap();
        assert_eq!(
            fb.lock().unwrap().pixel_bgra(1, 1),
            Some([0x22, 0x55, 0xEE, 0xFF])
        );

        apply_bitmap_update_with_planar(&upd_with_hdr, &fb, true)
            .unwrap()
            .unwrap();
        assert_eq!(
            fb.lock().unwrap().pixel_bgra(5, 5),
            Some([0x22, 0x55, 0xEE, 0xFF])
        );

        // Truncated TS_CD_HEADER is rejected cleanly.
        assert!(apply_bitmap_update_with_planar(&upd_short_hdr, &fb, true).is_err());

        // FastPathReassembler respects allow_planar flag too.
        let (ev_tx, _ev_rx) = mpsc::channel(4);
        let mut fp_body = Vec::new();
        fp_body.extend_from_slice(&UPDATETYPE_BITMAP.to_le_bytes());
        fp_body.extend_from_slice(&upd_no_hdr);
        let mut fp_pkt = Vec::new();
        fp_pkt.push(FASTPATH_UPDATETYPE_BITMAP); // SINGLE, uncompressed
        fp_pkt.extend_from_slice(&(fp_body.len() as u16).to_le_bytes());
        fp_pkt.extend_from_slice(&fp_body);

        let fb2 = Arc::new(Mutex::new(Framebuffer::new(16, 16).unwrap()));
        let mut fp_off = FastPathReassembler::new();
        assert!(fp_off.process_payload(&fp_pkt, &fb2, &ev_tx).is_err());
        let mut fp_on = FastPathReassembler::with_planar(true);
        fp_on.process_payload(&fp_pkt, &fb2, &ev_tx).unwrap();
        assert_eq!(
            fb2.lock().unwrap().pixel_bgra(2, 2),
            Some([0x22, 0x55, 0xEE, 0xFF])
        );
    }

    #[tokio::test]
    async fn gfx_stale_generation_send_pdu_is_dropped_after_channel_reopen() {
        const DVC_SVC: u16 = 1005;
        let (srv_stream, cli_stream) = tokio::io::duplex(128 * 1024);
        let (srv_r, mut srv_w) = tokio::io::split(srv_stream);
        let (cli_r, cli_w) = tokio::io::split(cli_stream);
        let fb = Arc::new(Mutex::new(Framebuffer::new(16, 16).unwrap()));
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let (ev_tx, mut ev_rx) = mpsc::channel(32);
        let gate: GfxDecodeGate = Arc::new((Mutex::new(GfxGateState::Run), Condvar::new()));
        let gate_ctl = Arc::clone(&gate);

        let cfg = RemoteDesktopConfig {
            protocol: RemoteDesktopProtocol::Rdp,
            host: "127.0.0.1".into(),
            port: 3389,
            width: 16,
            height: 16,
            gfx: true,
            ..Default::default()
        };
        let cli_task = tokio::spawn(async move {
            run_after_transport_inner(
                cfg,
                PROTOCOL_SSL,
                BufReader::new(cli_r),
                cli_w,
                fb,
                cmd_rx,
                ev_tx,
                Some(gate),
            )
            .await
        });

        let mut srv_r = BufReader::new(srv_r);
        let _ = read_pdu(&mut srv_r).await.unwrap();
        serve_mcs_setup(&mut srv_r, &mut srv_w, &[DVC_SVC], &[1006, 1003, DVC_SVC])
            .await
            .unwrap();
        let _ = read_pdu(&mut srv_r).await.unwrap();
        serve_activation(&mut srv_r, &mut srv_w, &build_demand_active_pdu(26, 1))
            .await
            .unwrap();
        let _ = ev_rx.recv().await.unwrap(); // Connected

        // Open Graphics DVC on channel 7 (generation 1) and process frame 1.
        send_dvc_create(&mut srv_w, DVC_SVC, 7, GFX_DVC_NAME).await;
        let _ = read_client_dvc(&mut srv_r, DVC_SVC).await; // CREATE_RSP
        let _ = read_client_dvc(&mut srv_r, DVC_SVC).await; // CapsAdvertise
        send_gfx_dvc_msg(
            &mut srv_w,
            DVC_SVC,
            7,
            &build_gfx_setup_and_solid_frame(1, 16, 16, [1, 2, 3, 255], true),
        )
        .await;
        let _ = read_client_dvc(&mut srv_r, DVC_SVC).await; // FrameAck(1)

        // Pause worker, send frame 2 on generation 1.
        *gate_ctl.0.lock().unwrap() = GfxGateState::Pause;
        send_gfx_dvc_msg(
            &mut srv_w,
            DVC_SVC,
            7,
            &build_gfx_setup_and_solid_frame(2, 16, 16, [4, 5, 6, 255], false),
        )
        .await;
        tokio::time::sleep(Duration::from_millis(30)).await;

        // Close channel 7 (generation 2) and reopen channel 7 with the SAME id (generation 3).
        let close_req = [dvc::DYNVC_CMD_CLOSE << 4, 7];
        for chunk in cliprdr::chunk_svc_pdu(&close_req, 0) {
            srv_w
                .write_all(&wrap_mcs_send_data_ind_on(DVC_SVC, &chunk))
                .await
                .unwrap();
        }
        srv_w.flush().await.unwrap();
        let (c_close, id_close, _) = read_client_dvc(&mut srv_r, DVC_SVC).await;
        assert_eq!((c_close, id_close), (dvc::DYNVC_CMD_CLOSE, 7));

        send_dvc_create(&mut srv_w, DVC_SVC, 7, GFX_DVC_NAME).await;
        let (c_open, id_open, _) = read_client_dvc(&mut srv_r, DVC_SVC).await;
        assert_eq!((c_open, id_open), (dvc::DYNVC_CMD_CREATE, 7));
        let (c_caps, id_caps, caps_adv) = read_client_dvc(&mut srv_r, DVC_SVC).await;
        assert_eq!((c_caps, id_caps), (dvc::DYNVC_CMD_DATA, 7));
        assert_eq!(
            u16::from_le_bytes([caps_adv[0], caps_adv[1]]),
            gfx::wire::CMDID_CAPSADVERTISE
        );

        // Unpause worker: stale frame 2 (gen 1) finishes decoding, then Reset runs, then frame 3 (gen 3).
        {
            let mut st = gate_ctl.0.lock().unwrap();
            *st = GfxGateState::Run;
            gate_ctl.1.notify_all();
        }
        send_gfx_dvc_msg(
            &mut srv_w,
            DVC_SVC,
            7,
            &build_gfx_setup_and_solid_frame(3, 16, 16, [7, 8, 9, 255], true),
        )
        .await;

        // Next DVC DATA PDU from the client MUST be FrameAck(3) — stale FrameAck(2) was dropped!
        let (c_ack, id_ack, ack) = read_client_dvc(&mut srv_r, DVC_SVC).await;
        assert_eq!((c_ack, id_ack), (dvc::DYNVC_CMD_DATA, 7));
        assert_eq!(
            u16::from_le_bytes([ack[0], ack[1]]),
            gfx::wire::CMDID_FRAMEACKNOWLEDGE
        );
        let ack_fid = u32::from_le_bytes(ack[12..16].try_into().unwrap());
        assert_eq!(
            ack_fid, 3,
            "stale FrameAck from closed generation must be dropped"
        );

        let _ = cmd_tx.send(RemoteDesktopCommand::Disconnect).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), cli_task).await;
    }

    #[test]
    fn gfx_queue_queued_bytes_for_ack_includes_pending_overflow() {
        let fb = Arc::new(Mutex::new(Framebuffer::new(16, 16).unwrap()));
        let gate: GfxDecodeGate = Arc::new((Mutex::new(GfxGateState::Pause), Condvar::new()));
        let (mut worker, mut handler) =
            GfxDecodeWorker::spawn(16, 16, fb, Some(Arc::clone(&gate))).expect("spawn gfx worker");

        // Push first item and wait for worker thread to pop it and pause at gate.
        handler.on_message(&[0u8; 100]).unwrap();
        worker.flush_pending();
        for _ in 0..50 {
            if worker.queue.queued_bytes_for_ack() == 0 && worker.is_busy() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(worker.queue.queued_bytes_for_ack(), 0);

        // Fill the 8 bounded queue slots with 100-byte messages (800 bytes queued).
        for _ in 0..MAX_GFX_QUEUE_MESSAGES {
            handler.on_message(&[0u8; 100]).unwrap();
        }
        // Push one more 500-byte message that spills into `pending_overflow`.
        handler.on_message(&[0u8; 500]).unwrap();
        worker.flush_pending();

        assert!(worker.pending_overflow.is_some());
        assert_eq!(
            worker.queue.queued_bytes_for_ack(),
            (MAX_GFX_QUEUE_MESSAGES * 100 + 500) as u32
        );
    }

    async fn read_client_svc_pdu<R: AsyncRead + Unpin>(r: &mut R, expected_chan: u16) -> Vec<u8> {
        let mut reasm = cliprdr::SvcReassembler::new(cliprdr::MAX_CLIPRDR_IMAGE_PDU);
        loop {
            let IncomingPdu::Tpkt(tpkt) = tokio::time::timeout(Duration::from_secs(2), read_pdu(r))
                .await
                .expect("timeout waiting for client SVC PDU")
                .unwrap()
            else {
                continue;
            };
            // MCS SendDataRequest (0x64): X.224 (3) + tag (1) + initiator (2) + chan (2) + flags (1) + len (1-2)
            assert!(tpkt.len() >= 11 && tpkt[3] == MCS_SEND_DATA_REQ);
            let chan = u16::from_be_bytes([tpkt[6], tpkt[7]]);
            if chan != expected_chan {
                continue;
            }
            let payload_off = if (tpkt[9] & 0x80) != 0 { 11 } else { 10 };
            if let Some(pdu) = reasm.push_chunk(&tpkt[payload_off..]) {
                return pdu;
            }
        }
    }

    #[tokio::test]
    async fn rdpsnd_and_rdpdr_stub_mock_server_session_with_mute_and_close_on_exit() {
        use crate::remote_desktop::{AudioSink, PcmFormat};

        #[derive(Default)]
        struct SessionSinkState {
            opened: Vec<PcmFormat>,
            pushed: Vec<Vec<u8>>,
            closed: usize,
        }
        struct SessionSink(Mutex<SessionSinkState>);
        impl AudioSink for SessionSink {
            fn open(&self, format: PcmFormat) -> Result<(), String> {
                self.0.lock().unwrap().opened.push(format);
                Ok(())
            }
            fn push(&self, pcm: &[u8]) -> usize {
                self.0.lock().unwrap().pushed.push(pcm.to_vec());
                pcm.len()
            }
            fn close(&self) {
                self.0.lock().unwrap().closed += 1;
            }
        }

        const DVC_SVC: u16 = 1005;
        const SND_SVC: u16 = 1007;
        const DR_SVC: u16 = 1008;

        let sink = Arc::new(SessionSink(Mutex::new(SessionSinkState::default())));
        let (srv_stream, cli_stream) = tokio::io::duplex(128 * 1024);
        let (srv_r, mut srv_w) = tokio::io::split(srv_stream);
        let (cli_r, cli_w) = tokio::io::split(cli_stream);
        let fb = Arc::new(Mutex::new(Framebuffer::new(16, 16).unwrap()));
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let (ev_tx, mut ev_rx) = mpsc::channel(32);

        let cfg = RemoteDesktopConfig {
            protocol: RemoteDesktopProtocol::Rdp,
            host: "127.0.0.1".into(),
            port: 3389,
            width: 16,
            height: 16,
            audio: Some(Arc::clone(&sink) as Arc<dyn AudioSink>),
            ..Default::default()
        };
        let cli_task = tokio::spawn(async move {
            run_after_transport(cfg, true, BufReader::new(cli_r), cli_w, fb, cmd_rx, ev_tx).await
        });

        let mut srv_r = BufReader::new(srv_r);
        let IncomingPdu::Tpkt(mcs_init) = read_pdu(&mut srv_r).await.unwrap() else {
            panic!("expected MCS Connect-Initial");
        };
        // Verify client requested drdynvc, rdpsnd, AND rdpdr in CS_NET!
        assert!(mcs_init.windows(8).any(|w| w == DRDYNVC_CHANNEL_NAME));
        assert!(mcs_init.windows(8).any(|w| w == RDPSND_CHANNEL_NAME));
        assert!(mcs_init.windows(8).any(|w| w == RDPDR_CHANNEL_NAME));

        serve_mcs_setup(
            &mut srv_r,
            &mut srv_w,
            &[DVC_SVC, SND_SVC, DR_SVC],
            &[1006, 1003, DVC_SVC, SND_SVC, DR_SVC],
        )
        .await
        .unwrap();
        let IncomingPdu::Tpkt(info_tpkt) = read_pdu(&mut srv_r).await.unwrap() else {
            panic!("expected Client Info PDU");
        };
        // Client Info PDU must have INFO_NOAUDIOPLAYBACK (0x0008_0000) cleared when audio is on.
        let info_off = if (info_tpkt[9] & 0x80) != 0 { 11 } else { 10 };
        let info_flags =
            u32::from_le_bytes(info_tpkt[info_off + 8..info_off + 12].try_into().unwrap());
        assert_eq!(info_flags & 0x0008_0000, 0);

        serve_activation(&mut srv_r, &mut srv_w, &build_demand_active_pdu(26, 1))
            .await
            .unwrap();
        let _ = ev_rx.recv().await.unwrap(); // Connected

        // 1. Exercise SilentRdpdrStub handshake (must announce 0 devices on User Logged On).
        let mut srv_ann = Vec::new();
        srv_ann.extend_from_slice(&0x4472u16.to_le_bytes());
        srv_ann.extend_from_slice(&0x496Eu16.to_le_bytes());
        srv_ann.extend_from_slice(&1u16.to_le_bytes());
        srv_ann.extend_from_slice(&12u16.to_le_bytes());
        srv_ann.extend_from_slice(&0xABCD_1234u32.to_le_bytes());
        for c in cliprdr::chunk_svc_pdu(&srv_ann, 0) {
            srv_w
                .write_all(&wrap_mcs_send_data_ind_on(DR_SVC, &c))
                .await
                .unwrap();
        }
        srv_w.flush().await.unwrap();

        let ann_rsp = read_client_svc_pdu(&mut srv_r, DR_SVC).await;
        assert_eq!(u16::from_le_bytes([ann_rsp[2], ann_rsp[3]]), 0x4343);
        let name_req = read_client_svc_pdu(&mut srv_r, DR_SVC).await;
        assert_eq!(u16::from_le_bytes([name_req[2], name_req[3]]), 0x434E);

        let srv_cap = [0x72, 0x44, 0x50, 0x53, 0, 0, 0, 0];
        for c in cliprdr::chunk_svc_pdu(&srv_cap, 0) {
            srv_w
                .write_all(&wrap_mcs_send_data_ind_on(DR_SVC, &c))
                .await
                .unwrap();
        }
        let logged_on = [0x72, 0x44, 0x4C, 0x55];
        for c in cliprdr::chunk_svc_pdu(&logged_on, 0) {
            srv_w
                .write_all(&wrap_mcs_send_data_ind_on(DR_SVC, &c))
                .await
                .unwrap();
        }
        srv_w.flush().await.unwrap();

        let cap_rsp = read_client_svc_pdu(&mut srv_r, DR_SVC).await;
        assert_eq!(u16::from_le_bytes([cap_rsp[2], cap_rsp[3]]), 0x4350);
        let dev_list = read_client_svc_pdu(&mut srv_r, DR_SVC).await;
        assert_eq!(u16::from_le_bytes([dev_list[2], dev_list[3]]), 0x4441);
        assert_eq!(u32::from_le_bytes(dev_list[4..8].try_into().unwrap()), 0);

        // 2. Exercise RDPSND formats -> quality -> training -> Wave2 -> Mute -> Wave2.
        let mut srv_fmts = vec![0x07, 0, 38, 0]; // 20 + 18 = 38
        srv_fmts.extend_from_slice(&0u32.to_le_bytes()); // dwFlags
        srv_fmts.extend_from_slice(&0u32.to_le_bytes()); // dwVolume
        srv_fmts.extend_from_slice(&0u32.to_le_bytes()); // dwPitch
        srv_fmts.extend_from_slice(&0u16.to_le_bytes()); // wDGramPort
        srv_fmts.extend_from_slice(&1u16.to_le_bytes()); // wNumberOfFormats = 1
        srv_fmts.push(0); // cLastBlockConfirmed
        srv_fmts.extend_from_slice(&6u16.to_le_bytes()); // wVersion = 6
        srv_fmts.push(0); // bPad
        // PCM 44100 Hz, 2ch, 16-bit
        srv_fmts.extend_from_slice(&1u16.to_le_bytes());
        srv_fmts.extend_from_slice(&2u16.to_le_bytes());
        srv_fmts.extend_from_slice(&44_100u32.to_le_bytes());
        srv_fmts.extend_from_slice(&176_400u32.to_le_bytes());
        srv_fmts.extend_from_slice(&4u16.to_le_bytes());
        srv_fmts.extend_from_slice(&16u16.to_le_bytes());
        srv_fmts.extend_from_slice(&0u16.to_le_bytes());
        for c in cliprdr::chunk_svc_pdu(&srv_fmts, 0) {
            srv_w
                .write_all(&wrap_mcs_send_data_ind_on(SND_SVC, &c))
                .await
                .unwrap();
        }
        srv_w.flush().await.unwrap();

        let cli_fmts = read_client_svc_pdu(&mut srv_r, SND_SVC).await;
        assert_eq!(cli_fmts[0], 0x07);
        let cli_qual = read_client_svc_pdu(&mut srv_r, SND_SVC).await;
        assert_eq!(cli_qual[0], 0x0C);

        // Send Wave2 while unmuted
        let mut wave1 = vec![
            0x0D, 0, 16, 0, 0x10, 0x00, 0x00, 0x00, 1, 0, 0, 0, 0, 0, 0, 0,
        ];
        wave1.extend_from_slice(&[1, 2, 3, 4]);
        for c in cliprdr::chunk_svc_pdu(&wave1, 0) {
            srv_w
                .write_all(&wrap_mcs_send_data_ind_on(SND_SVC, &c))
                .await
                .unwrap();
        }
        srv_w.flush().await.unwrap();
        let cfm1 = read_client_svc_pdu(&mut srv_r, SND_SVC).await;
        assert_eq!((cfm1[0], cfm1[6]), (0x05, 1));
        assert_eq!(sink.0.lock().unwrap().pushed.len(), 1);

        // Mute audio, then send Wave2 #2: must still confirm, must NOT push to sink!
        cmd_tx
            .send(RemoteDesktopCommand::SetAudioMuted(true))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        let mut wave2 = vec![
            0x0D, 0, 16, 0, 0x20, 0x00, 0x00, 0x00, 2, 0, 0, 0, 0, 0, 0, 0,
        ];
        wave2.extend_from_slice(&[5, 6, 7, 8]);
        for c in cliprdr::chunk_svc_pdu(&wave2, 0) {
            srv_w
                .write_all(&wrap_mcs_send_data_ind_on(SND_SVC, &c))
                .await
                .unwrap();
        }
        srv_w.flush().await.unwrap();
        let cfm2 = read_client_svc_pdu(&mut srv_r, SND_SVC).await;
        assert_eq!((cfm2[0], cfm2[6]), (0x05, 2));
        assert_eq!(sink.0.lock().unwrap().pushed.len(), 1);

        // Disconnect must close the AudioSink cleanly.
        let _ = cmd_tx.send(RemoteDesktopCommand::Disconnect).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), cli_task).await;
        assert!(sink.0.lock().unwrap().closed >= 1);
    }

    #[tokio::test]
    async fn image_clipboard_mock_server_offer_request_receive_and_send() {
        const CLIP_SVC: u16 = 1004;
        const DVC_SVC: u16 = 1005;

        let (srv_stream, cli_stream) = tokio::io::duplex(128 * 1024);
        let (srv_r, mut srv_w) = tokio::io::split(srv_stream);
        let (cli_r, cli_w) = tokio::io::split(cli_stream);
        let fb = Arc::new(Mutex::new(Framebuffer::new(16, 16).unwrap()));
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let (ev_tx, mut ev_rx) = mpsc::channel(32);

        let cfg = RemoteDesktopConfig {
            protocol: RemoteDesktopProtocol::Rdp,
            host: "127.0.0.1".into(),
            port: 3389,
            width: 16,
            height: 16,
            clipboard_mode: RdpClipboardMode::Bidirectional,
            clipboard_images: true,
            ..Default::default()
        };
        let cli_task = tokio::spawn(async move {
            run_after_transport(cfg, true, BufReader::new(cli_r), cli_w, fb, cmd_rx, ev_tx).await
        });

        let mut srv_r = BufReader::new(srv_r);
        let _ = read_pdu(&mut srv_r).await.unwrap();
        serve_mcs_setup(
            &mut srv_r,
            &mut srv_w,
            &[CLIP_SVC, DVC_SVC],
            &[1006, 1003, CLIP_SVC, DVC_SVC],
        )
        .await
        .unwrap();
        let _ = read_pdu(&mut srv_r).await.unwrap();
        serve_activation(&mut srv_r, &mut srv_w, &build_demand_active_pdu(26, 1))
            .await
            .unwrap();
        let _ = ev_rx.recv().await.unwrap(); // Connected

        let build_clip = |msg_type: u16, msg_flags: u16, data: &[u8]| {
            let mut p = Vec::with_capacity(8 + data.len());
            p.extend_from_slice(&msg_type.to_le_bytes());
            p.extend_from_slice(&msg_flags.to_le_bytes());
            p.extend_from_slice(&(data.len() as u32).to_le_bytes());
            p.extend_from_slice(data);
            p
        };

        // 1. Server sends CB_CLIP_CAPS (long names) + CB_MONITOR_READY.
        let mut caps = Vec::new();
        caps.extend_from_slice(&1u16.to_le_bytes());
        caps.extend_from_slice(&0u16.to_le_bytes());
        caps.extend_from_slice(&1u16.to_le_bytes()); // GENERAL
        caps.extend_from_slice(&12u16.to_le_bytes());
        caps.extend_from_slice(&2u32.to_le_bytes()); // v2
        caps.extend_from_slice(&2u32.to_le_bytes()); // CB_USE_LONG_FORMAT_NAMES
        for pdu in [build_clip(0x0007, 0, &caps), build_clip(0x0001, 0, &[])] {
            for c in cliprdr::chunk_svc_pdu(&pdu, 0) {
                srv_w
                    .write_all(&wrap_mcs_send_data_ind_on(CLIP_SVC, &c))
                    .await
                    .unwrap();
            }
        }
        srv_w.flush().await.unwrap();
        let _ = read_client_svc_pdu(&mut srv_r, CLIP_SVC).await; // Client CAPS
        let _ = read_client_svc_pdu(&mut srv_r, CLIP_SVC).await; // Empty FORMAT_LIST

        // 2. Server announces CF_DIB (8): client must ACK + emit ServerClipboardImageOffered,
        //    and MUST NOT auto-fetch!
        let mut dib_offer = Vec::new();
        dib_offer.extend_from_slice(&cliprdr::CF_DIB.to_le_bytes());
        dib_offer.extend_from_slice(&[0u8; 2]);
        for c in cliprdr::chunk_svc_pdu(&build_clip(0x0002, 0, &dib_offer), 0) {
            srv_w
                .write_all(&wrap_mcs_send_data_ind_on(CLIP_SVC, &c))
                .await
                .unwrap();
        }
        srv_w.flush().await.unwrap();

        let fl_ack = read_client_svc_pdu(&mut srv_r, CLIP_SVC).await;
        assert_eq!(u16::from_le_bytes([fl_ack[0], fl_ack[1]]), 0x0003); // CB_FORMAT_LIST_RESPONSE
        let ev_offer = tokio::time::timeout(Duration::from_secs(2), ev_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ev_offer, RemoteDesktopEvent::ServerClipboardImageOffered);

        // 3. User requests image -> client sends CB_FORMAT_DATA_REQUEST(CF_DIB).
        cmd_tx
            .send(RemoteDesktopCommand::RequestClipboardImage)
            .await
            .unwrap();
        let data_req = read_client_svc_pdu(&mut srv_r, CLIP_SVC).await;
        assert_eq!(u16::from_le_bytes([data_req[0], data_req[1]]), 0x0004);
        assert_eq!(
            u32::from_le_bytes(data_req[8..12].try_into().unwrap()),
            cliprdr::CF_DIB
        );

        // Server responds with valid 2x1 DIB -> client decodes/re-encodes and emits ServerClipboardImage.
        let dib_bytes =
            cliprdr::encode_rgba_to_dib(2, 1, &[10, 20, 30, 255, 40, 50, 60, 255]).unwrap();
        for c in cliprdr::chunk_svc_pdu(&build_clip(0x0005, 0x0001, &dib_bytes), 0) {
            srv_w
                .write_all(&wrap_mcs_send_data_ind_on(CLIP_SVC, &c))
                .await
                .unwrap();
        }
        srv_w.flush().await.unwrap();
        let ev_img = tokio::time::timeout(Duration::from_secs(2), ev_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let RemoteDesktopEvent::ServerClipboardImage(received_png) = ev_img else {
            panic!("expected ServerClipboardImage, got {ev_img:?}");
        };
        assert!(received_png.starts_with(b"\x89PNG\r\n\x1a\n"));

        // 4. Client sends ClientClipboardImage -> server ACKs format list and requests CF_DIB.
        cmd_tx
            .send(RemoteDesktopCommand::ClientClipboardImage(received_png))
            .await
            .unwrap();
        let cli_fl = read_client_svc_pdu(&mut srv_r, CLIP_SVC).await;
        assert_eq!(u16::from_le_bytes([cli_fl[0], cli_fl[1]]), 0x0002);
        // Send CB_FORMAT_LIST_RESPONSE(OK) + CB_FORMAT_DATA_REQUEST(CF_DIB)
        for pdu in [
            build_clip(0x0003, 0x0001, &[]),
            build_clip(0x0004, 0, &cliprdr::CF_DIB.to_le_bytes()),
        ] {
            for c in cliprdr::chunk_svc_pdu(&pdu, 0) {
                srv_w
                    .write_all(&wrap_mcs_send_data_ind_on(CLIP_SVC, &c))
                    .await
                    .unwrap();
            }
        }
        srv_w.flush().await.unwrap();

        let cli_dib_rsp = read_client_svc_pdu(&mut srv_r, CLIP_SVC).await;
        assert_eq!(u16::from_le_bytes([cli_dib_rsp[0], cli_dib_rsp[1]]), 0x0005);
        assert_eq!(u16::from_le_bytes([cli_dib_rsp[2], cli_dib_rsp[3]]), 0x0001);
        let dlen = u32::from_le_bytes(cli_dib_rsp[4..8].try_into().unwrap()) as usize;
        assert!(cliprdr::decode_dib_to_png(&cli_dib_rsp[8..8 + dlen]).is_ok());

        let _ = cmd_tx.send(RemoteDesktopCommand::Disconnect).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), cli_task).await;
    }

    #[tokio::test]
    async fn prequeued_initial_mute_prevents_audio_sink_open_and_push() {
        use crate::remote_desktop::{AudioSink, PcmFormat};

        #[derive(Default)]
        struct CountingSinkState {
            opened: usize,
            pushed: usize,
        }
        struct CountingSink(Mutex<CountingSinkState>);
        impl AudioSink for CountingSink {
            fn open(&self, _format: PcmFormat) -> Result<(), String> {
                self.0.lock().unwrap().opened += 1;
                Ok(())
            }
            fn push(&self, pcm: &[u8]) -> usize {
                self.0.lock().unwrap().pushed += 1;
                pcm.len()
            }
            fn close(&self) {}
        }

        const DVC_SVC: u16 = 1005;
        const SND_SVC: u16 = 1007;
        const DR_SVC: u16 = 1008;

        let sink = Arc::new(CountingSink(Mutex::new(CountingSinkState::default())));
        let (srv_stream, cli_stream) = tokio::io::duplex(128 * 1024);
        let (srv_r, mut srv_w) = tokio::io::split(srv_stream);
        let (cli_r, cli_w) = tokio::io::split(cli_stream);
        let fb = Arc::new(Mutex::new(Framebuffer::new(16, 16).unwrap()));
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let (ev_tx, mut ev_rx) = mpsc::channel(32);

        // Queue SetAudioMuted(true) BEFORE the session even starts (same as RemoteDesktopView::start
        // on connect/reconnect).
        cmd_tx
            .send(RemoteDesktopCommand::SetAudioMuted(true))
            .await
            .unwrap();

        let cfg = RemoteDesktopConfig {
            protocol: RemoteDesktopProtocol::Rdp,
            host: "127.0.0.1".into(),
            port: 3389,
            width: 16,
            height: 16,
            audio: Some(Arc::clone(&sink) as Arc<dyn AudioSink>),
            ..Default::default()
        };
        let cli_task = tokio::spawn(async move {
            run_after_transport(cfg, true, BufReader::new(cli_r), cli_w, fb, cmd_rx, ev_tx).await
        });

        let mut srv_r = BufReader::new(srv_r);
        let _ = read_pdu(&mut srv_r).await.unwrap();
        serve_mcs_setup(
            &mut srv_r,
            &mut srv_w,
            &[DVC_SVC, SND_SVC, DR_SVC],
            &[1006, 1003, DVC_SVC, SND_SVC, DR_SVC],
        )
        .await
        .unwrap();
        let _ = read_pdu(&mut srv_r).await.unwrap();
        serve_activation(&mut srv_r, &mut srv_w, &build_demand_active_pdu(26, 1))
            .await
            .unwrap();

        // Immediately push SNDC_FORMATS + SNDC_WAVE2 back-to-back into the socket right after
        // activation so both cmd_rx and pdu_reader are ready simultaneously!
        let mut srv_fmts = vec![0x07, 0, 38, 0];
        srv_fmts.extend_from_slice(&0u32.to_le_bytes());
        srv_fmts.extend_from_slice(&0u32.to_le_bytes());
        srv_fmts.extend_from_slice(&0u32.to_le_bytes());
        srv_fmts.extend_from_slice(&0u16.to_le_bytes());
        srv_fmts.extend_from_slice(&1u16.to_le_bytes());
        srv_fmts.push(0);
        srv_fmts.extend_from_slice(&6u16.to_le_bytes());
        srv_fmts.push(0);
        srv_fmts.extend_from_slice(&1u16.to_le_bytes());
        srv_fmts.extend_from_slice(&2u16.to_le_bytes());
        srv_fmts.extend_from_slice(&44_100u32.to_le_bytes());
        srv_fmts.extend_from_slice(&176_400u32.to_le_bytes());
        srv_fmts.extend_from_slice(&4u16.to_le_bytes());
        srv_fmts.extend_from_slice(&16u16.to_le_bytes());
        srv_fmts.extend_from_slice(&0u16.to_le_bytes());
        let mut wave1 = vec![
            0x0D, 0, 16, 0, 0x10, 0x00, 0x00, 0x00, 1, 0, 0, 0, 0, 0, 0, 0,
        ];
        wave1.extend_from_slice(&[1, 2, 3, 4]);
        for pdu in [&srv_fmts, &wave1] {
            for c in cliprdr::chunk_svc_pdu(pdu, 0) {
                srv_w
                    .write_all(&wrap_mcs_send_data_ind_on(SND_SVC, &c))
                    .await
                    .unwrap();
            }
        }
        srv_w.flush().await.unwrap();

        let _ = ev_rx.recv().await.unwrap(); // Connected
        let cli_fmts = read_client_svc_pdu(&mut srv_r, SND_SVC).await;
        assert_eq!(cli_fmts[0], 0x07);
        let cli_qual = read_client_svc_pdu(&mut srv_r, SND_SVC).await;
        assert_eq!(cli_qual[0], 0x0C);
        let cfm1 = read_client_svc_pdu(&mut srv_r, SND_SVC).await;
        assert_eq!((cfm1[0], cfm1[6]), (0x05, 1));

        // AudioSink::open and AudioSink::push must NEVER have been called!
        {
            let guard = sink.0.lock().unwrap();
            assert_eq!(guard.opened, 0);
            assert_eq!(guard.pushed, 0);
        }

        let _ = cmd_tx.send(RemoteDesktopCommand::Disconnect).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), cli_task).await;
    }
}
