//! Pure-Rust VNC / RFB 3.3, 3.7, and 3.8 client (RFC 6143) with Tight, ZRLE, Zlib, CopyRect,
//! Raw, LastRect, DesktopSize, and ExtendedDesktopSize/SetDesktopSize support.

pub mod desktop_size;
pub mod tight;
pub mod zrle;

pub use tight::decode_tight;
pub use zrle::decode_zrle;

use self::desktop_size::VncDesktopSizeState;
use super::framebuffer::{
    DirtyRect, Framebuffer, MAX_FB_BYTES, MAX_ZLIB_COMPRESSED_BYTES, PixelFormat, ZlibDecoder,
    validate_dimensions,
};
use super::liveness;
use super::{
    DisconnectReason, MAX_CLIPBOARD_BYTES, MAX_DESKTOP_NAME_LEN, NegotiatedSecurity,
    RemoteDesktopCommand, RemoteDesktopConfig, RemoteDesktopError, RemoteDesktopEvent, VncQuality,
    sanitize_clipboard, sanitize_text, send_frame_updated,
};
use des::Des;
use des::cipher::{BlockCipherEncrypt, KeyInit, array::Array};
use rustls_pki_types::ServerName;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use zeroize::Zeroizing;

const MAX_REASON_LEN: usize = 4096;
const MAX_SERVER_NAME_WIRE_LEN: usize = 65_536;
const MAX_VNC_RECTS: u16 = 4096;
const SCRATCH_SHRINK_THRESHOLD: usize = 64 * 1024;

// Security types (RFC 6143 §7.1.2)
const SEC_NONE: u8 = 1;
const SEC_VNC_AUTH: u8 = 2;
const SEC_VENCRYPT: u8 = 19;

// VeNCrypt sub-types (VeNCrypt specification, version 0.2)
const VC_PLAIN: u32 = 256;
const VC_TLS_NONE: u32 = 257;
const VC_TLS_VNC: u32 = 258;
const VC_TLS_PLAIN: u32 = 259;
const VC_X509_NONE: u32 = 260;
const VC_X509_VNC: u32 = 261;
const VC_X509_PLAIN: u32 = 262;

// Client-to-server messages (RFC 6143 §7.5)
const MSG_SET_PIXEL_FORMAT: u8 = 0;
const MSG_SET_ENCODINGS: u8 = 2;
const MSG_FB_UPDATE_REQUEST: u8 = 3;
const MSG_KEY_EVENT: u8 = 4;
const MSG_POINTER_EVENT: u8 = 5;
const MSG_CLIENT_CUT_TEXT: u8 = 6;

// Server-to-client messages (RFC 6143 §7.6)
const SRV_FB_UPDATE: u8 = 0;
const SRV_SET_COLOUR_MAP: u8 = 1;
const SRV_BELL: u8 = 2;
const SRV_CUT_TEXT: u8 = 3;

// Encodings (RFC 6143 §7.7 + community extensions)
const ENC_RAW: i32 = 0;
const ENC_COPY_RECT: i32 = 1;
const ENC_ZLIB: i32 = 6;
const ENC_TIGHT: i32 = 7;
const ENC_ZRLE: i32 = 16;
const ENC_DESKTOP_SIZE: i32 = -223;
const ENC_LAST_RECT: i32 = -224;
const ENC_EXTENDED_DESKTOP_SIZE: i32 = -308;

// Compression level pseudo-encodings (-256 + level, 0..=9)
const ENC_COMPRESS_LEVEL_2: i32 = -254;
const ENC_COMPRESS_LEVEL_6: i32 = -250;
const ENC_COMPRESS_LEVEL_9: i32 = -247;

// JPEG quality level pseudo-encodings (-32 + quality, 0..=9)
const ENC_JPEG_QUALITY_2: i32 = -30;
const ENC_JPEG_QUALITY_6: i32 = -26;
const ENC_JPEG_QUALITY_8: i32 = -24;

// Keysyms for Ctrl+Alt+Del
const KEYSYM_CTRL_L: u32 = 0xFFE3;
const KEYSYM_ALT_L: u32 = 0xFFE9;
const KEYSYM_DELETE: u32 = 0xFFFF;

impl VncQuality {
    /// Whether this preset offers Tight JPEG quality pseudo-encodings.
    pub fn jpeg_offered(self) -> bool {
        !matches!(self, VncQuality::Lossless)
    }

    /// Ordered RFB `SetEncodings` list for this quality preset.
    pub fn encodings(self) -> Vec<i32> {
        let mut encs = vec![
            ENC_TIGHT,
            ENC_ZRLE,
            ENC_ZLIB,
            ENC_COPY_RECT,
            ENC_RAW,
            ENC_DESKTOP_SIZE,
            ENC_LAST_RECT,
            ENC_EXTENDED_DESKTOP_SIZE,
        ];
        match self {
            VncQuality::Lossless => {
                encs.push(ENC_COMPRESS_LEVEL_6);
            }
            VncQuality::High => {
                encs.push(ENC_JPEG_QUALITY_8);
                encs.push(ENC_COMPRESS_LEVEL_2);
            }
            VncQuality::Medium => {
                encs.push(ENC_JPEG_QUALITY_6);
                encs.push(ENC_COMPRESS_LEVEL_6);
            }
            VncQuality::Low => {
                encs.push(ENC_JPEG_QUALITY_2);
                encs.push(ENC_COMPRESS_LEVEL_9);
            }
        }
        encs
    }
}

/// Persistent zlib streams for one VNC connection: Zlib (6), ZRLE (16), and the 4 Tight (7)
/// streams. Lives for the whole connection and is NEVER reset by resize or `SetEncodings`
/// (Tight streams are reset only by the low 4 bits of a Tight compression-control byte).
#[derive(Debug, Default)]
pub struct VncDecoders {
    pub zlib: ZlibDecoder,
    pub zrle: ZlibDecoder,
    pub tight: [ZlibDecoder; 4],
}

impl VncDecoders {
    pub fn new() -> Self {
        Self::default()
    }
}

/// Tracks cumulative decoded bytes within a single `FramebufferUpdate`, capped at `2 * MAX_FB_BYTES`.
#[derive(Clone, Copy, Debug)]
pub struct DecodeBudget {
    used: usize,
    limit: usize,
}

impl Default for DecodeBudget {
    fn default() -> Self {
        Self::new()
    }
}

impl DecodeBudget {
    pub const DEFAULT_LIMIT: usize = 2 * MAX_FB_BYTES;

    pub fn new() -> Self {
        Self {
            used: 0,
            limit: Self::DEFAULT_LIMIT,
        }
    }

    pub fn charge(&mut self, bytes: usize) -> Result<(), RemoteDesktopError> {
        let next = self
            .used
            .checked_add(bytes)
            .filter(|&b| b <= self.limit)
            .ok_or_else(|| {
                RemoteDesktopError::Protocol(
                    "VNC FramebufferUpdate exceeds cumulative byte budget".into(),
                )
            })?;
        self.used = next;
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RfbVersion {
    V33,
    V37,
    V38,
}

impl RfbVersion {
    fn wire_bytes(self) -> &'static [u8; 12] {
        match self {
            RfbVersion::V33 => b"RFB 003.003\n",
            RfbVersion::V37 => b"RFB 003.007\n",
            RfbVersion::V38 => b"RFB 003.008\n",
        }
    }
}

fn parse_rfb_version(buf: &[u8; 12]) -> Result<RfbVersion, RemoteDesktopError> {
    if !buf.starts_with(b"RFB ") || buf[7] != b'.' || buf[11] != b'\n' {
        return Err(RemoteDesktopError::Protocol(
            "server did not send a valid RFB version banner".into(),
        ));
    }
    let major_s = std::str::from_utf8(&buf[4..7])
        .map_err(|_| RemoteDesktopError::Protocol("invalid RFB major version".into()))?;
    let minor_s = std::str::from_utf8(&buf[8..11])
        .map_err(|_| RemoteDesktopError::Protocol("invalid RFB minor version".into()))?;
    let major: u16 = major_s
        .parse()
        .map_err(|_| RemoteDesktopError::Protocol("invalid RFB major version".into()))?;
    let minor: u16 = minor_s
        .parse()
        .map_err(|_| RemoteDesktopError::Protocol("invalid RFB minor version".into()))?;
    if major < 3 || (major == 3 && minor < 3) {
        return Err(RemoteDesktopError::Protocol(format!(
            "unsupported RFB protocol version {major}.{minor}"
        )));
    }
    if major == 3 && minor < 7 {
        Ok(RfbVersion::V33)
    } else if major == 3 && minor == 7 {
        Ok(RfbVersion::V37)
    } else {
        Ok(RfbVersion::V38)
    }
}

/// Classic RFB VNCAuth DES response: password padded/truncated to 8 bytes with each byte's bits
/// reversed, used as ECB key over the 16-byte server challenge.
pub fn vnc_des_response(password: &str, challenge: &[u8; 16]) -> Zeroizing<[u8; 16]> {
    let mut key = Zeroizing::new([0u8; 8]);
    for (dst, src) in key.iter_mut().zip(password.as_bytes().iter()) {
        *dst = src.reverse_bits();
    }
    let cipher = Des::new(&(*key).into());
    let mut out = Zeroizing::new(*challenge);
    let mut b0 = Array::from([0u8; 8]);
    b0.copy_from_slice(&out[0..8]);
    cipher.encrypt_block(&mut b0);
    out[0..8].copy_from_slice(&b0);
    b0.copy_from_slice(&out[8..16]);
    cipher.encrypt_block(&mut b0);
    out[8..16].copy_from_slice(&b0);
    out
}

pub(crate) async fn read_u8<R: AsyncRead + Unpin>(r: &mut R) -> Result<u8, RemoteDesktopError> {
    r.read_u8()
        .await
        .map_err(|e| RemoteDesktopError::Io(e.to_string()))
}

async fn read_u16_be<R: AsyncRead + Unpin>(r: &mut R) -> Result<u16, RemoteDesktopError> {
    r.read_u16()
        .await
        .map_err(|e| RemoteDesktopError::Io(e.to_string()))
}

async fn read_u32_be<R: AsyncRead + Unpin>(r: &mut R) -> Result<u32, RemoteDesktopError> {
    r.read_u32()
        .await
        .map_err(|e| RemoteDesktopError::Io(e.to_string()))
}

async fn read_i32_be<R: AsyncRead + Unpin>(r: &mut R) -> Result<i32, RemoteDesktopError> {
    r.read_i32()
        .await
        .map_err(|e| RemoteDesktopError::Io(e.to_string()))
}

pub(crate) async fn read_exact<R: AsyncRead + Unpin>(
    r: &mut R,
    buf: &mut [u8],
) -> Result<(), RemoteDesktopError> {
    r.read_exact(buf)
        .await
        .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;
    Ok(())
}

async fn read_reason<R: AsyncRead + Unpin>(r: &mut R) -> Result<String, RemoteDesktopError> {
    let len = read_u32_be(r).await? as usize;
    let capped = len.min(MAX_REASON_LEN);
    let mut buf = vec![0u8; capped];
    if capped > 0 {
        read_exact(r, &mut buf).await?;
    }
    Ok(sanitize_text(&String::from_utf8_lossy(&buf), 200))
}

fn decode_pixel_format(buf: &[u8; 16]) -> PixelFormat {
    PixelFormat {
        bits_per_pixel: buf[0],
        depth: buf[1],
        big_endian: buf[2] != 0,
        true_color: buf[3] != 0,
        red_max: u16::from_be_bytes([buf[4], buf[5]]),
        green_max: u16::from_be_bytes([buf[6], buf[7]]),
        blue_max: u16::from_be_bytes([buf[8], buf[9]]),
        red_shift: buf[10],
        green_shift: buf[11],
        blue_shift: buf[12],
    }
}

fn encode_set_pixel_format(fmt: &PixelFormat) -> [u8; 20] {
    let mut out = [0u8; 20];
    out[0] = MSG_SET_PIXEL_FORMAT;
    out[4] = fmt.bits_per_pixel;
    out[5] = fmt.depth;
    out[6] = u8::from(fmt.big_endian);
    out[7] = u8::from(fmt.true_color);
    out[8..10].copy_from_slice(&fmt.red_max.to_be_bytes());
    out[10..12].copy_from_slice(&fmt.green_max.to_be_bytes());
    out[12..14].copy_from_slice(&fmt.blue_max.to_be_bytes());
    out[14] = fmt.red_shift;
    out[15] = fmt.green_shift;
    out[16] = fmt.blue_shift;
    out
}

fn encode_set_encodings(encodings: &[i32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + encodings.len() * 4);
    out.push(MSG_SET_ENCODINGS);
    out.push(0);
    out.extend_from_slice(&(encodings.len() as u16).to_be_bytes());
    for enc in encodings {
        out.extend_from_slice(&enc.to_be_bytes());
    }
    out
}

fn encode_fb_update_request(incremental: bool, x: u16, y: u16, w: u16, h: u16) -> [u8; 10] {
    let mut out = [0u8; 10];
    out[0] = MSG_FB_UPDATE_REQUEST;
    out[1] = u8::from(incremental);
    out[2..4].copy_from_slice(&x.to_be_bytes());
    out[4..6].copy_from_slice(&y.to_be_bytes());
    out[6..8].copy_from_slice(&w.to_be_bytes());
    out[8..10].copy_from_slice(&h.to_be_bytes());
    out
}

fn encode_key_event(keysym: u32, down: bool) -> [u8; 8] {
    let mut out = [0u8; 8];
    out[0] = MSG_KEY_EVENT;
    out[1] = u8::from(down);
    out[4..8].copy_from_slice(&keysym.to_be_bytes());
    out
}

fn encode_pointer_event(x: u16, y: u16, buttons: u8) -> [u8; 6] {
    let mut out = [0u8; 6];
    out[0] = MSG_POINTER_EVENT;
    out[1] = buttons;
    out[2..4].copy_from_slice(&x.to_be_bytes());
    out[4..6].copy_from_slice(&y.to_be_bytes());
    out
}

fn encode_client_cut_text(text: &str) -> Vec<u8> {
    // Cap at MAX_CLIPBOARD_BYTES.
    let mut bytes = Vec::with_capacity(text.len().min(MAX_CLIPBOARD_BYTES));
    for ch in text.chars() {
        let byte = if (ch as u32) <= 0xFF { ch as u8 } else { b'?' };
        if bytes.len() >= MAX_CLIPBOARD_BYTES {
            break;
        }
        bytes.push(byte);
    }
    let mut out = Vec::with_capacity(8 + bytes.len());
    out.push(MSG_CLIENT_CUT_TEXT);
    out.extend_from_slice(&[0u8; 3]);
    out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(&bytes);
    out
}

fn decode_rfb_text(raw: &[u8]) -> String {
    match std::str::from_utf8(raw) {
        Ok(s) => sanitize_clipboard(s),
        Err(_) => {
            // RFC 6143 §7.6.4 specifies ISO 8859-1 (Latin-1).
            let s: String = raw.iter().map(|&b| char::from(b)).collect();
            sanitize_clipboard(&s)
        }
    }
}

pub(crate) async fn run_session(
    config: RemoteDesktopConfig,
    fb: Arc<Mutex<Framebuffer>>,
    cmd_rx: mpsc::Receiver<RemoteDesktopCommand>,
    ev_tx: mpsc::Sender<RemoteDesktopEvent>,
) -> Result<(), RemoteDesktopError> {
    let host = config.host.trim().to_string();
    let deadline = tokio::time::Instant::now() + config.connect_timeout;
    let mut tcp =
        tokio::time::timeout_at(deadline, TcpStream::connect((host.as_str(), config.port)))
            .await
            .map_err(|_| RemoteDesktopError::TimedOut)?
            .map_err(|e| RemoteDesktopError::Connect(e.to_string()))?;
    let _ = tcp.set_nodelay(true);
    super::enable_tcp_keepalive(&tcp);
    let negotiated = {
        let (mut r, mut w) = tcp.split();
        tokio::time::timeout_at(deadline, negotiate_security(&config, &mut r, &mut w))
            .await
            .map_err(|_| RemoteDesktopError::TimedOut)??
    };
    if !negotiated.tls {
        let (read_half, write_half) = tcp.into_split();
        return serve_session(
            config,
            negotiated,
            BufReader::new(read_half),
            write_half,
            fb,
            cmd_rx,
            ev_tx,
            deadline,
        )
        .await;
    }
    // VeNCrypt: the same certificate rules as RDP (system trust, or the pinned certificate of a
    // bookmark that accepts self-signed ones; a changed one is refused before any login).
    let (connector, pin_state) = super::rdp::build_tls_connector(&config)?;
    let server_name = ServerName::try_from(host.clone())
        .map_err(|_| RemoteDesktopError::InvalidConfig("invalid TLS server name".into()))?;
    let tls = tokio::time::timeout_at(deadline, connector.connect(server_name, tcp))
        .await
        .map_err(|_| RemoteDesktopError::TimedOut)?
        .map_err(|e| {
            super::rdp::tls_failure(
                &e,
                &pin_state.changed,
                &pin_state.unreadable,
                &pin_state.untrusted,
            )
        })?;
    if config.cert_verifier.is_none()
        && let Some(pins) = &config.cert_pins
    {
        super::rdp::settle_and_report(&pin_state, pins, &host, config.port, &ev_tx, || {
            tls.get_ref()
                .1
                .peer_certificates()
                .and_then(|certs| certs.first())
                .map(|c| c.as_ref().to_vec())
        })
        .await?;
    }
    let (read_half, write_half) = tokio::io::split(tls);
    serve_session(
        config,
        negotiated,
        BufReader::new(read_half),
        write_half,
        fb,
        cmd_rx,
        ev_tx,
        deadline,
    )
    .await
}

async fn write_all<W: AsyncWrite + Unpin>(
    w: &mut W,
    data: &[u8],
) -> Result<(), RemoteDesktopError> {
    w.write_all(data)
        .await
        .map_err(|e| RemoteDesktopError::Io(e.to_string()))
}

/// How the server proves who the client is, once the security type (and for VeNCrypt, the TLS
/// layer) is settled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SubAuth {
    None,
    VncAuth,
    /// User name and password, sent in the clear: only ever chosen inside TLS.
    Plain,
}

/// What the security negotiation decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Negotiated {
    ver: RfbVersion,
    auth: SubAuth,
    /// The connection must be wrapped in TLS before `auth` runs (VeNCrypt X509 sub-types).
    tls: bool,
    /// The server sends a SecurityResult after `auth`.
    result_expected: bool,
}

impl Negotiated {
    /// What the user is told about this connection's protection.
    fn security(&self) -> NegotiatedSecurity {
        if self.tls {
            NegotiatedSecurity::VeNCrypt
        } else if self.auth == SubAuth::VncAuth {
            NegotiatedSecurity::VncPassword
        } else {
            NegotiatedSecurity::VncNone
        }
    }
}

/// The security type to select from a RFB 3.7 or 3.8 server's list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SecChoice {
    Basic(u8),
    VeNCrypt,
}

/// The names of the security types a server offered, for the error text.
fn describe_security_types(types: &[u8]) -> String {
    let names: Vec<String> = types
        .iter()
        .map(|t| match *t {
            SEC_NONE => "None".to_string(),
            SEC_VNC_AUTH => "VNC password".to_string(),
            SEC_VENCRYPT => "VeNCrypt".to_string(),
            5 => "RA2".to_string(),
            6 => "RA2ne".to_string(),
            16 => "Tight".to_string(),
            18 => "TLS".to_string(),
            30 => "Apple Remote Desktop".to_string(),
            113 => "MS-Logon".to_string(),
            129 => "UltraVNC".to_string(),
            other => format!("type {other}"),
        })
        .collect();
    names.join(", ")
}

/// The bookmark asks for TLS (it accepts self-signed certificates, which only matters inside TLS),
/// so a server without it is refused instead of quietly connecting without encryption.
fn tls_not_offered() -> RemoteDesktopError {
    RemoteDesktopError::NegotiationFailed(format!(
        "the server does not offer TLS (VeNCrypt), but this bookmark asks for it. Turn off \"{}\" in the bookmark to connect without encryption.",
        super::VNC_TLS_LABEL
    ))
}

/// Pick the security type from the server's list. The two basic types behave as they always did.
/// VeNCrypt (TLS around the login) is chosen when the user asked for TLS to be checked (the
/// bookmark accepts self-signed certificates, so a pin is kept), or when the server offers
/// nothing else we can use. A server that offers both VeNCrypt and a plain VNC password is
/// otherwise left on the password, as before: a certificate the system does not trust would
/// refuse a connection that worked.
fn choose_security(
    types: &[u8],
    has_password: bool,
    prefer_tls: bool,
) -> Result<SecChoice, RemoteDesktopError> {
    let basic = if has_password {
        if types.contains(&SEC_VNC_AUTH) {
            Some(SEC_VNC_AUTH)
        } else if types.contains(&SEC_NONE) {
            Some(SEC_NONE)
        } else {
            None
        }
    } else if types.contains(&SEC_NONE) {
        Some(SEC_NONE)
    } else {
        None
    };
    let vencrypt = types.contains(&SEC_VENCRYPT);
    if prefer_tls && !vencrypt {
        return Err(tls_not_offered());
    }
    match basic {
        _ if vencrypt && (prefer_tls || basic.is_none()) => Ok(SecChoice::VeNCrypt),
        Some(b) => Ok(SecChoice::Basic(b)),
        None if types.contains(&SEC_VNC_AUTH) => Err(RemoteDesktopError::AuthRequired),
        None => Err(RemoteDesktopError::NegotiationFailed(format!(
            "the server offers the VNC security types {}; NekoTerm supports None, VNC password and VeNCrypt with a certificate (TLS). Turn on \"VNC password\" or TLS with a certificate in the server's settings.",
            describe_security_types(types)
        ))),
    }
}

/// The VeNCrypt sub-type to select, and how the login then goes. Only the certificate (X509)
/// sub-types are used: the TLS ones without a certificate use anonymous key exchange, which
/// anyone in the middle can answer and which the TLS library here does not offer; the plain
/// sub-type (256) has no TLS at all, so it would send the password in the clear. Plain login
/// (user name and password) is taken only when a user name is set.
fn choose_vencrypt_subtype(
    offered: &[u32],
    has_password: bool,
    has_username: bool,
) -> Result<(u32, SubAuth), RemoteDesktopError> {
    let has = |t: u32| offered.contains(&t);
    let pick = if has_password {
        if has_username && has(VC_X509_PLAIN) {
            Some((VC_X509_PLAIN, SubAuth::Plain))
        } else if has(VC_X509_VNC) {
            Some((VC_X509_VNC, SubAuth::VncAuth))
        } else if has(VC_X509_NONE) {
            Some((VC_X509_NONE, SubAuth::None))
        } else {
            None
        }
    } else if has(VC_X509_NONE) {
        Some((VC_X509_NONE, SubAuth::None))
    } else {
        None
    };
    if let Some(p) = pick {
        return Ok(p);
    }
    if has_password && !has_username && has(VC_X509_PLAIN) {
        return Err(RemoteDesktopError::NegotiationFailed(
            "the server needs a user name; set it in the bookmark".into(),
        ));
    }
    if has(VC_X509_VNC) || has(VC_X509_PLAIN) {
        return Err(RemoteDesktopError::AuthRequired);
    }
    let names: Vec<String> = offered
        .iter()
        .map(|t| match *t {
            VC_PLAIN => "Plain (no TLS)".to_string(),
            VC_TLS_NONE => "TLSNone (anonymous TLS)".to_string(),
            VC_TLS_VNC => "TLSVnc (anonymous TLS)".to_string(),
            VC_TLS_PLAIN => "TLSPlain (anonymous TLS)".to_string(),
            other => format!("sub-type {other}"),
        })
        .collect();
    Err(RemoteDesktopError::NegotiationFailed(format!(
        "the server's VeNCrypt offers {} but NekoTerm needs one with a certificate (X509None, X509Vnc or X509Plain). Anonymous TLS and unencrypted logins are not used.",
        names.join(", ")
    )))
}

/// VeNCrypt version 0.2 and sub-type selection (after the security type 19 was written).
/// Returns the login that follows the TLS handshake.
async fn vencrypt_negotiate<R, W>(
    reader: &mut R,
    writer: &mut W,
    has_password: bool,
    has_username: bool,
) -> Result<SubAuth, RemoteDesktopError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let major = read_u8(reader).await?;
    let minor = read_u8(reader).await?;
    if major != 0 || minor < 2 {
        return Err(RemoteDesktopError::NegotiationFailed(format!(
            "the server speaks VeNCrypt {major}.{minor}; NekoTerm needs 0.2"
        )));
    }
    write_all(writer, &[0, 2]).await?;
    flush(writer).await?;
    if read_u8(reader).await? != 0 {
        return Err(RemoteDesktopError::NegotiationFailed(
            "the server refused VeNCrypt version 0.2".into(),
        ));
    }
    let count = read_u8(reader).await?;
    if count == 0 {
        return Err(RemoteDesktopError::NegotiationFailed(
            "the server offered no VeNCrypt sub-types".into(),
        ));
    }
    let mut offered = Vec::with_capacity(usize::from(count));
    for _ in 0..count {
        offered.push(read_u32_be(reader).await?);
    }
    let (subtype, auth) = choose_vencrypt_subtype(&offered, has_password, has_username)?;
    write_all(writer, &subtype.to_be_bytes()).await?;
    flush(writer).await?;
    if read_u8(reader).await? == 0 {
        return Err(RemoteDesktopError::NegotiationFailed(
            "the server refused the VeNCrypt sub-type".into(),
        ));
    }
    Ok(auth)
}

async fn flush<W: AsyncWrite + Unpin>(w: &mut W) -> Result<(), RemoteDesktopError> {
    w.flush()
        .await
        .map_err(|e| RemoteDesktopError::Io(e.to_string()))
}

/// Protocol version and security type (and for VeNCrypt, its sub-type). Nothing secret is sent.
/// When the result says `tls`, the caller wraps the stream in TLS before `finish_handshake`.
async fn negotiate_security<R, W>(
    config: &RemoteDesktopConfig,
    reader: &mut R,
    writer: &mut W,
) -> Result<Negotiated, RemoteDesktopError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    // 1. ProtocolVersion handshake
    let mut ver_buf = [0u8; 12];
    read_exact(reader, &mut ver_buf).await?;
    let ver = parse_rfb_version(&ver_buf)?;
    write_all(writer, ver.wire_bytes()).await?;
    flush(writer).await?;

    // 2. Security negotiation
    let has_password = config.password.as_ref().is_some_and(|p| !p.is_empty());
    let has_username = config
        .username
        .as_deref()
        .is_some_and(|u| !u.trim().is_empty());
    let prefer_tls = config.tls_accept_self_signed || config.cert_verifier.is_some();
    match ver {
        RfbVersion::V33 => {
            let sec = read_u32_be(reader).await?;
            let auth = match sec {
                0 => {
                    let why = read_reason(reader).await?;
                    return Err(RemoteDesktopError::AuthFailed(if why.is_empty() {
                        "server rejected connection".into()
                    } else {
                        why
                    }));
                }
                1 => SubAuth::None,
                2 => SubAuth::VncAuth,
                other => {
                    return Err(RemoteDesktopError::NegotiationFailed(format!(
                        "unsupported VNC security type {other}"
                    )));
                }
            };
            if prefer_tls {
                // RFB 3.3 cannot do VeNCrypt.
                return Err(tls_not_offered());
            }
            Ok(Negotiated {
                ver,
                auth,
                tls: false,
                result_expected: auth == SubAuth::VncAuth,
            })
        }
        RfbVersion::V37 | RfbVersion::V38 => {
            let count = read_u8(reader).await?;
            if count == 0 {
                let why = read_reason(reader).await?;
                return Err(RemoteDesktopError::NegotiationFailed(if why.is_empty() {
                    "server offered no VNC security types".into()
                } else {
                    why
                }));
            }
            let mut types = vec![0u8; usize::from(count)];
            read_exact(reader, &mut types).await?;
            let choice = choose_security(&types, has_password, prefer_tls)?;
            match choice {
                SecChoice::Basic(sec) => {
                    write_all(writer, &[sec]).await?;
                    flush(writer).await?;
                    let auth = if sec == SEC_VNC_AUTH {
                        SubAuth::VncAuth
                    } else {
                        SubAuth::None
                    };
                    Ok(Negotiated {
                        ver,
                        auth,
                        tls: false,
                        result_expected: auth == SubAuth::VncAuth || ver == RfbVersion::V38,
                    })
                }
                SecChoice::VeNCrypt => {
                    write_all(writer, &[SEC_VENCRYPT]).await?;
                    flush(writer).await?;
                    let auth =
                        vencrypt_negotiate(reader, writer, has_password, has_username).await?;
                    // VeNCrypt always ends its login with a SecurityResult.
                    Ok(Negotiated {
                        ver,
                        auth,
                        tls: true,
                        result_expected: true,
                    })
                }
            }
        }
    }
}

/// Login, SecurityResult, ClientInit and ServerInit, then the pixel format and encodings. On a
/// VeNCrypt connection `reader` and `writer` are the TLS stream.
async fn finish_handshake<R, W>(
    config: &mut RemoteDesktopConfig,
    negotiated: Negotiated,
    reader: &mut R,
    writer: &mut W,
    fb: &Arc<Mutex<Framebuffer>>,
    active_pf: &PixelFormat,
) -> Result<(String, u16, u16), RemoteDesktopError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let ver = negotiated.ver;
    // 3. Authentication
    match negotiated.auth {
        SubAuth::None => {}
        SubAuth::VncAuth => {
            let password = config
                .password
                .as_ref()
                .filter(|p| !p.is_empty())
                .ok_or(RemoteDesktopError::AuthRequired)?;
            let mut challenge = [0u8; 16];
            read_exact(reader, &mut challenge).await?;
            let response = vnc_des_response(password.as_str(), &challenge);
            write_all(writer, &*response).await?;
            flush(writer).await?;
        }
        SubAuth::Plain => {
            // Only reached inside TLS (`negotiated.tls`): `choose_vencrypt_subtype` never picks
            // the sub-type without it.
            if !negotiated.tls {
                return Err(RemoteDesktopError::NegotiationFailed(
                    "a user name and password are not sent without TLS".into(),
                ));
            }
            let username = config
                .username
                .as_deref()
                .map(str::trim)
                .filter(|u| !u.is_empty())
                .ok_or(RemoteDesktopError::AuthRequired)?;
            let password = config
                .password
                .as_ref()
                .filter(|p| !p.is_empty())
                .ok_or(RemoteDesktopError::AuthRequired)?;
            let mut msg = Zeroizing::new(Vec::with_capacity(
                8 + username.len() + password.as_str().len(),
            ));
            msg.extend_from_slice(&(username.len() as u32).to_be_bytes());
            msg.extend_from_slice(&(password.as_str().len() as u32).to_be_bytes());
            msg.extend_from_slice(username.as_bytes());
            msg.extend_from_slice(password.as_str().as_bytes());
            write_all(writer, &msg).await?;
            flush(writer).await?;
        }
    }
    // Drop and zeroize the password immediately after authentication completes.
    drop(config.password.take());

    // SecurityResult: required for VncAuth (all versions) and for None in RFB 3.8.
    if negotiated.result_expected {
        let status = read_u32_be(reader).await?;
        if status != 0 {
            let reason = if ver == RfbVersion::V38 {
                read_reason(reader).await.unwrap_or_default()
            } else {
                String::new()
            };
            let msg = if reason.is_empty() {
                if status == 2 {
                    "too many failed authentication attempts".into()
                } else if negotiated.auth == SubAuth::Plain {
                    "wrong user name or password".into()
                } else {
                    "wrong VNC password".into()
                }
            } else {
                reason
            };
            return Err(RemoteDesktopError::AuthFailed(msg));
        }
    }

    // 4. ClientInit (shared = 1)
    write_all(writer, &[1u8]).await?;
    flush(writer).await?;

    // 5. ServerInit
    let init_w = read_u16_be(reader).await?;
    let init_h = read_u16_be(reader).await?;
    validate_dimensions(init_w, init_h)?;

    let mut pf_buf = [0u8; 16];
    read_exact(reader, &mut pf_buf).await?;
    let _server_pf = decode_pixel_format(&pf_buf);

    let name_len = read_u32_be(reader).await? as usize;
    if name_len > MAX_SERVER_NAME_WIRE_LEN {
        return Err(RemoteDesktopError::Protocol(format!(
            "desktop name length {name_len} exceeds limit"
        )));
    }
    let mut name_buf = vec![0u8; name_len];
    if name_len > 0 {
        read_exact(reader, &mut name_buf).await?;
    }
    let desktop_name = sanitize_text(&String::from_utf8_lossy(&name_buf), MAX_DESKTOP_NAME_LEN);

    {
        let mut guard = fb.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.resize(init_w, init_h)?;
    }

    // 6. SetPixelFormat (32-bit little-endian BGRA) & SetEncodings
    let set_pf = encode_set_pixel_format(active_pf);
    write_all(writer, &set_pf).await?;

    let set_enc = encode_set_encodings(&config.vnc_quality.encodings());
    write_all(writer, &set_enc).await?;

    let req = encode_fb_update_request(false, 0, 0, init_w, init_h);
    write_all(writer, &req).await?;
    flush(writer).await?;

    Ok((desktop_name, init_w, init_h))
}

struct SessionState {
    view_only: bool,
    fb_w: u16,
    fb_h: u16,
    current_quality: VncQuality,
    /// True once JPEG has been offered in this connection. In-flight updates sent before the
    /// server processes a switch to `Lossless` may still carry Tight JPEG, whereas a connection
    /// that started in `Lossless` and never offered JPEG strictly rejects Tight JPEG.
    jpeg_ever_offered: bool,
    desktop_size: VncDesktopSizeState,
}

async fn handle_vnc_command<W: AsyncWrite + Unpin>(
    cmd: RemoteDesktopCommand,
    st: &mut SessionState,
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
            return Ok(false);
        }
        RemoteDesktopCommand::SetViewOnly(v) => {
            st.view_only = v;
            if v {
                st.desktop_size.cancel_resize();
            }
        }
        RemoteDesktopCommand::Pointer { x, y, buttons } => {
            if !st.view_only {
                let pkt = encode_pointer_event(x, y, buttons);
                write_all(writer, &pkt).await?;
                flush(writer).await?;
            }
        }
        RemoteDesktopCommand::Key { keysym, down, .. } => {
            if !st.view_only && keysym != 0 {
                let pkt = encode_key_event(keysym, down);
                write_all(writer, &pkt).await?;
                flush(writer).await?;
            }
        }
        RemoteDesktopCommand::SendCtrlAltDel => {
            if !st.view_only {
                for (ks, down) in [
                    (KEYSYM_CTRL_L, true),
                    (KEYSYM_ALT_L, true),
                    (KEYSYM_DELETE, true),
                    (KEYSYM_DELETE, false),
                    (KEYSYM_ALT_L, false),
                    (KEYSYM_CTRL_L, false),
                ] {
                    let pkt = encode_key_event(ks, down);
                    write_all(writer, &pkt).await?;
                }
                flush(writer).await?;
            }
        }
        RemoteDesktopCommand::ClientClipboard(text) => {
            if !st.view_only {
                let pkt = encode_client_cut_text(&text);
                write_all(writer, &pkt).await?;
                flush(writer).await?;
            }
        }
        RemoteDesktopCommand::SetVncQuality(q) => {
            if q != st.current_quality {
                st.current_quality = q;
                st.jpeg_ever_offered |= q.jpeg_offered();
                let set_enc = encode_set_encodings(&q.encodings());
                write_all(writer, &set_enc).await?;
                let req = encode_fb_update_request(false, 0, 0, st.fb_w, st.fb_h);
                write_all(writer, &req).await?;
                flush(writer).await?;
            }
        }
        RemoteDesktopCommand::RequestResize { width, height, id } => {
            let (pkt, outcome) = st.desktop_size.request_resize(
                width,
                height,
                id,
                st.view_only,
                tokio::time::Instant::now(),
            );
            if let Some(bytes) = pkt {
                write_all(writer, &bytes).await?;
                flush(writer).await?;
            }
            let _ = ev_tx.send(RemoteDesktopEvent::ResizeOutcome(outcome)).await;
        }
        RemoteDesktopCommand::CancelResize => {
            st.desktop_size.cancel_resize();
        }
        RemoteDesktopCommand::SetClipboardEnabled(_)
        | RemoteDesktopCommand::ClientClipboardImage(_)
        | RemoteDesktopCommand::RequestClipboardImage
        | RemoteDesktopCommand::SetAudioMuted(_)
        | RemoteDesktopCommand::StopFolderSharing => {}
    }
    Ok(true)
}

/// Core RFB 3.3/3.7/3.8 session driver over arbitrary async read/write halves (used by tests
/// too). These halves cannot be wrapped in TLS: a server that insists on VeNCrypt is refused
/// here; `run_session` handles it on a real connection.
pub async fn run_on_stream<R, W>(
    config: RemoteDesktopConfig,
    mut reader: R,
    mut writer: W,
    fb: Arc<Mutex<Framebuffer>>,
    cmd_rx: mpsc::Receiver<RemoteDesktopCommand>,
    ev_tx: mpsc::Sender<RemoteDesktopEvent>,
) -> Result<(), RemoteDesktopError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let deadline = tokio::time::Instant::now() + config.connect_timeout;
    let negotiated = tokio::time::timeout_at(
        deadline,
        negotiate_security(&config, &mut reader, &mut writer),
    )
    .await
    .map_err(|_| RemoteDesktopError::TimedOut)??;
    if negotiated.tls {
        return Err(RemoteDesktopError::NegotiationFailed(
            "this connection cannot be wrapped in TLS".into(),
        ));
    }
    serve_session(
        config, negotiated, reader, writer, fb, cmd_rx, ev_tx, deadline,
    )
    .await
}

/// Everything after the security negotiation (and the TLS layer when there is one): login,
/// initialisation, then the message loop.
#[allow(clippy::too_many_arguments)]
async fn serve_session<R, W>(
    mut config: RemoteDesktopConfig,
    negotiated: Negotiated,
    mut reader: R,
    mut writer: W,
    fb: Arc<Mutex<Framebuffer>>,
    mut cmd_rx: mpsc::Receiver<RemoteDesktopCommand>,
    ev_tx: mpsc::Sender<RemoteDesktopEvent>,
    deadline: tokio::time::Instant,
) -> Result<(), RemoteDesktopError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let active_pf = PixelFormat::bgra32();
    let handshake_res = tokio::time::timeout_at(
        deadline,
        finish_handshake(
            &mut config,
            negotiated,
            &mut reader,
            &mut writer,
            &fb,
            &active_pf,
        ),
    )
    .await;
    // Ensure password is always cleared even if handshake timed out or failed before auth.
    drop(config.password.take());
    let (desktop_name, init_w, init_h) =
        handshake_res.map_err(|_| RemoteDesktopError::TimedOut)??;

    let _ = ev_tx
        .send(RemoteDesktopEvent::Connected {
            desktop_name,
            width: init_w,
            height: init_h,
            security: Some(negotiated.security()),
        })
        .await;

    // From here on the server must keep sending bytes or answer the one-pixel request below; a
    // minute of nothing ends the session as lost (`liveness`).
    let (mut reader, heard) = liveness::LiveReader::new(reader);
    let mut prober = liveness::Prober::for_clock(&heard);

    // A failed read that the liveness reader marked as a lost link is reported as such.
    let result: Result<(), RemoteDesktopError> = async {
        let mut st = SessionState {
            view_only: config.view_only,
            fb_w: init_w,
            fb_h: init_h,
            current_quality: config.vnc_quality,
            jpeg_ever_offered: config.vnc_quality.jpeg_offered(),
            desktop_size: VncDesktopSizeState::new(init_w, init_h),
        };
        let mut decoders = VncDecoders::new();
        let mut scratch = Vec::<u8>::new();
        let bpp = active_pf.bytes_per_pixel()?;

        loop {
            let answer_deadline = st.desktop_size.answer_deadline();
            tokio::select! {
                // Expire an unanswered SetDesktopSize after RESIZE_ANSWER_WAIT.
                () = async {
                    match answer_deadline {
                        Some(d) => tokio::time::sleep_until(d).await,
                        None => std::future::pending().await,
                    }
                } => {
                    if let Some(o) = st.desktop_size.expire_in_flight(tokio::time::Instant::now()) {
                        let _ = ev_tx.send(RemoteDesktopEvent::ResizeOutcome(o)).await;
                    }
                }
                // A quiet desktop sends nothing at all: ask for one pixel (not incremental, so the
                // server must answer) and a dead link shows. Not input, so also in view-only.
                () = tokio::time::sleep_until(
                    prober.next_wake(heard.last(), tokio::time::Instant::now()),
                ) => {
                    if prober.due(heard.last(), tokio::time::Instant::now()) {
                        let req = encode_fb_update_request(false, 0, 0, 1, 1);
                        write_all(&mut writer, &req).await?;
                        flush(&mut writer).await?;
                    }
                }
                cmd_opt = cmd_rx.recv() => {
                    let Some(cmd) = cmd_opt else {
                        break;
                    };
                    if !handle_vnc_command(cmd, &mut st, &mut writer, &ev_tx).await? {
                        return Ok(());
                    }
                }
                msg_res = read_u8(&mut reader) => {
                    let msg_type = msg_res?;
                    match msg_type {
                        SRV_FB_UPDATE => {
                            let _pad = read_u8(&mut reader).await?;
                            let num_rects = read_u16_be(&mut reader).await?;
                            let expect_last_rect = num_rects == u16::MAX;
                            if !expect_last_rect && num_rects > MAX_VNC_RECTS {
                                return Err(RemoteDesktopError::Protocol(format!(
                                    "VNC FramebufferUpdate rectangle count {num_rects} exceeds limit {MAX_VNC_RECTS}"
                                )));
                            }
                            let max_iters: usize = if expect_last_rect {
                                usize::from(MAX_VNC_RECTS) + 1
                            } else {
                                usize::from(num_rects)
                            };
                            let mut dirty: Option<DirtyRect> = None;
                            let mut needs_non_incremental = false;
                            let mut budget = DecodeBudget::new();
                            let mut saw_last_rect = false;

                            for iter in 0..max_iters {
                                match cmd_rx.try_recv() {
                                    Ok(cmd) => {
                                        if !handle_vnc_command(cmd, &mut st, &mut writer, &ev_tx).await? {
                                            return Ok(());
                                        }
                                    }
                                    Err(mpsc::error::TryRecvError::Disconnected) => {
                                        let _ = ev_tx
                                            .send(RemoteDesktopEvent::Disconnected(
                                                DisconnectReason::ClientRequested,
                                            ))
                                            .await;
                                        return Ok(());
                                    }
                                    Err(mpsc::error::TryRecvError::Empty) => {}
                                }

                                let x = read_u16_be(&mut reader).await?;
                                let y = read_u16_be(&mut reader).await?;
                                let w = read_u16_be(&mut reader).await?;
                                let h = read_u16_be(&mut reader).await?;
                                let enc = read_i32_be(&mut reader).await?;

                                if enc == ENC_LAST_RECT {
                                    saw_last_rect = true;
                                    break;
                                }
                                if expect_last_rect && iter == usize::from(MAX_VNC_RECTS) {
                                    return Err(RemoteDesktopError::Protocol(format!(
                                        "VNC FramebufferUpdate with LastRect marker exceeded {MAX_VNC_RECTS} rectangles without LastRect"
                                    )));
                                }

                                match enc {
                                    ENC_DESKTOP_SIZE => {
                                        {
                                            let mut guard = fb
                                                .lock()
                                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                                            guard.resize(w, h)?;
                                        }
                                        st.fb_w = w;
                                        st.fb_h = h;
                                        st.desktop_size.on_legacy_resize(w, h);
                                        needs_non_incremental = true;
                                        let _ = ev_tx
                                            .send(RemoteDesktopEvent::Resized {
                                                width: w,
                                                height: h,
                                            })
                                            .await;
                                        dirty = Some(DirtyRect { x: 0, y: 0, width: w, height: h });
                                    }
                                    ENC_EXTENDED_DESKTOP_SIZE => {
                                        let mut hdr = [0u8; 4];
                                        read_exact(&mut reader, &mut hdr).await?;
                                        let num_screens = usize::from(hdr[0]);
                                        let mut payload = Vec::with_capacity(4 + num_screens * 16);
                                        payload.extend_from_slice(&hdr);
                                        if num_screens > 0 {
                                            payload.resize(4 + num_screens * 16, 0);
                                            read_exact(&mut reader, &mut payload[4..]).await?;
                                        }
                                        let action = st.desktop_size.on_extended_desktop_size(
                                            x,
                                            y,
                                            w,
                                            h,
                                            &payload,
                                        )?;
                                        if let Some(supported) = action.support_changed {
                                            let _ = ev_tx
                                                .send(RemoteDesktopEvent::DynamicResizeSupported(supported))
                                                .await;
                                        }
                                        if let Some(outcome) = action.resize_outcome {
                                            let _ = ev_tx
                                                .send(RemoteDesktopEvent::ResizeOutcome(outcome))
                                                .await;
                                        }
                                        if let Some((nw, nh)) = action.resize_fb {
                                            {
                                                let mut guard = fb
                                                    .lock()
                                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                                guard.resize(nw, nh)?;
                                            }
                                            st.fb_w = nw;
                                            st.fb_h = nh;
                                            dirty = None;
                                            let _ = ev_tx
                                                .send(RemoteDesktopEvent::Resized {
                                                    width: nw,
                                                    height: nh,
                                                })
                                                .await;
                                        }
                                        // Never set needs_non_incremental = true here: RFB spec
                                        // forbids answering ExtendedDesktopSize with a
                                        // non-incremental request (would cause an infinite loop).
                                    }
                                    ENC_RAW => {
                                        let rect = {
                                            let guard = fb
                                                .lock()
                                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                                            guard.validate_rect(x, y, w, h)?
                                        };
                                        let raw_len = (w as usize) * (h as usize) * bpp;
                                        budget.charge(raw_len)?;
                                        if raw_len > 0 {
                                            scratch.resize(raw_len, 0);
                                            read_exact(&mut reader, &mut scratch[..raw_len]).await?;
                                            let mut guard = fb
                                                .lock()
                                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                                            guard.write_raw_pixels(rect, &scratch[..raw_len], &active_pf)?;
                                        }
                                        dirty = Some(match dirty {
                                            Some(d) => d.union(rect),
                                            None => rect,
                                        });
                                    }
                                    ENC_COPY_RECT => {
                                        let src_x = read_u16_be(&mut reader).await?;
                                        let src_y = read_u16_be(&mut reader).await?;
                                        let rect = {
                                            let guard = fb
                                                .lock()
                                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                                            guard.validate_rect(x, y, w, h)?
                                        };
                                        let rect_bytes = usize::from(w)
                                            .checked_mul(usize::from(h))
                                            .and_then(|p| p.checked_mul(bpp))
                                            .ok_or_else(|| {
                                                RemoteDesktopError::Protocol(
                                                    "VNC CopyRect byte size overflow".into(),
                                                )
                                            })?;
                                        budget.charge(rect_bytes)?;
                                        {
                                            let mut guard = fb
                                                .lock()
                                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                                            guard.copy_rect(x, y, w, h, src_x, src_y)?;
                                        }
                                        dirty = Some(match dirty {
                                            Some(d) => d.union(rect),
                                            None => rect,
                                        });
                                    }
                                    ENC_ZLIB => {
                                        let rect = {
                                            let guard = fb
                                                .lock()
                                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                                            guard.validate_rect(x, y, w, h)?
                                        };
                                        let expected = (w as usize) * (h as usize) * bpp;
                                        budget.charge(expected)?;
                                        let comp_len = read_u32_be(&mut reader).await? as usize;
                                        if comp_len > MAX_ZLIB_COMPRESSED_BYTES {
                                            return Err(RemoteDesktopError::Protocol(format!(
                                                "zlib rectangle length {comp_len} exceeds limit"
                                            )));
                                        }
                                        scratch.resize(comp_len, 0);
                                        if comp_len > 0 {
                                            read_exact(&mut reader, &mut scratch[..comp_len]).await?;
                                        }
                                        let decoded = decoders.zlib.decompress_exact(&scratch[..comp_len], expected)?;
                                        if !rect.is_empty() {
                                            let mut guard = fb
                                                .lock()
                                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                                            guard.write_raw_pixels(rect, &decoded, &active_pf)?;
                                        }
                                        dirty = Some(match dirty {
                                            Some(d) => d.union(rect),
                                            None => rect,
                                        });
                                    }
                                    ENC_ZRLE => {
                                        let rect = {
                                            let guard = fb
                                                .lock()
                                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                                            guard.validate_rect(x, y, w, h)?
                                        };
                                        let expected_bgra = usize::from(w)
                                            .checked_mul(usize::from(h))
                                            .and_then(|p| p.checked_mul(4))
                                            .ok_or_else(|| {
                                                RemoteDesktopError::Protocol(
                                                    "ZRLE rectangle size overflow".into(),
                                                )
                                            })?;
                                        budget.charge(expected_bgra)?;
                                        let comp_len = read_u32_be(&mut reader).await? as usize;
                                        if comp_len > MAX_ZLIB_COMPRESSED_BYTES {
                                            return Err(RemoteDesktopError::Protocol(format!(
                                                "ZRLE rectangle length {comp_len} exceeds limit"
                                            )));
                                        }
                                        scratch.resize(comp_len, 0);
                                        if comp_len > 0 {
                                            read_exact(&mut reader, &mut scratch[..comp_len]).await?;
                                        }
                                        let mut bgra = vec![0u8; expected_bgra];
                                        decode_zrle(&scratch[..comp_len], &mut decoders, rect, &mut bgra)?;
                                        if !rect.is_empty() {
                                            let mut guard = fb
                                                .lock()
                                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                                            guard.write_bgra_rect(rect, &bgra)?;
                                        }
                                        dirty = Some(match dirty {
                                            Some(d) => d.union(rect),
                                            None => rect,
                                        });
                                    }
                                    ENC_TIGHT => {
                                        let rect = DirtyRect { x, y, width: w, height: h };
                                        decode_tight(
                                            &mut reader,
                                            &mut decoders,
                                            rect,
                                            st.jpeg_ever_offered,
                                            &fb,
                                            &mut budget,
                                        )
                                        .await?;
                                        if !rect.is_empty() {
                                            dirty = Some(match dirty {
                                                Some(d) => d.union(rect),
                                                None => rect,
                                            });
                                        }
                                    }
                                    other => {
                                        return Err(RemoteDesktopError::Protocol(format!(
                                            "unsupported VNC encoding {other}"
                                        )));
                                    }
                                }
                            }

                            if expect_last_rect && !saw_last_rect {
                                return Err(RemoteDesktopError::Protocol(format!(
                                    "VNC FramebufferUpdate with LastRect marker exceeded {MAX_VNC_RECTS} rectangles without LastRect"
                                )));
                            }

                            if scratch.capacity() > SCRATCH_SHRINK_THRESHOLD {
                                scratch = Vec::with_capacity(SCRATCH_SHRINK_THRESHOLD);
                            }

                            if let Some(d) = dirty {
                                send_frame_updated(&ev_tx, d);
                            }
                            let req = encode_fb_update_request(
                                !needs_non_incremental,
                                0,
                                0,
                                st.fb_w,
                                st.fb_h,
                            );
                            write_all(&mut writer, &req).await?;
                            flush(&mut writer).await?;
                        }
                        SRV_SET_COLOUR_MAP => {
                            let _pad = read_u8(&mut reader).await?;
                            let first = read_u16_be(&mut reader).await?;
                            let count = read_u16_be(&mut reader).await?;
                            let mut entries = Vec::with_capacity(usize::from(count));
                            for _ in 0..count {
                                let r = read_u16_be(&mut reader).await?;
                                let g = read_u16_be(&mut reader).await?;
                                let b = read_u16_be(&mut reader).await?;
                                entries.push((r, g, b));
                            }
                            let mut guard = fb
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            guard.set_color_map_entries(first, &entries);
                        }
                        SRV_BELL => {
                            let _ = ev_tx.try_send(RemoteDesktopEvent::Bell);
                        }
                        SRV_CUT_TEXT => {
                            let mut pad = [0u8; 3];
                            read_exact(&mut reader, &mut pad).await?;
                            let len = read_u32_be(&mut reader).await? as usize;
                            if len > MAX_CLIPBOARD_BYTES {
                                return Err(RemoteDesktopError::Protocol(format!(
                                    "server clipboard text length {len} exceeds 1 MiB limit"
                                )));
                            }
                            let mut buf = vec![0u8; len];
                            if len > 0 {
                                read_exact(&mut reader, &mut buf).await?;
                            }
                            let clean = decode_rfb_text(&buf);
                            if !clean.is_empty() {
                                let _ = ev_tx.try_send(RemoteDesktopEvent::ServerClipboard(clean));
                            }
                        }
                        other => {
                            return Err(RemoteDesktopError::Protocol(format!(
                                "unknown VNC server message {other}"
                            )));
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
    use flate2::{Compress, Compression, FlushCompress};
    use std::time::Duration;
    use tokio::net::TcpListener;

    /// Read client's initial SetPixelFormat (20), SetEncodings (4 + N*4), and
    /// FramebufferUpdateRequest (10), returning the list of advertised encoding ids.
    async fn read_vnc_setup<R: AsyncRead + Unpin>(r: &mut R) -> Vec<i32> {
        let mut set_pf = [0u8; 20];
        r.read_exact(&mut set_pf).await.unwrap();
        assert_eq!(set_pf[0], MSG_SET_PIXEL_FORMAT);
        let encs = read_set_encodings_msg(r).await;
        let mut req = [0u8; 10];
        r.read_exact(&mut req).await.unwrap();
        assert_eq!(req[0], MSG_FB_UPDATE_REQUEST);
        encs
    }

    async fn read_set_encodings_msg<R: AsyncRead + Unpin>(r: &mut R) -> Vec<i32> {
        let mut hdr = [0u8; 4];
        r.read_exact(&mut hdr).await.unwrap();
        assert_eq!(hdr[0], MSG_SET_ENCODINGS);
        let count = u16::from_be_bytes([hdr[2], hdr[3]]) as usize;
        let mut encs = Vec::with_capacity(count);
        for _ in 0..count {
            encs.push(r.read_i32().await.unwrap());
        }
        encs
    }

    #[test]
    fn quality_presets_emit_expected_encodings_and_jpeg_flag() {
        assert!(!VncQuality::Lossless.jpeg_offered());
        assert!(VncQuality::High.jpeg_offered());
        assert!(VncQuality::Medium.jpeg_offered());
        assert!(VncQuality::Low.jpeg_offered());

        assert_eq!(
            VncQuality::Lossless.encodings(),
            vec![7, 16, 6, 1, 0, -223, -224, -308, -250]
        );
        assert_eq!(
            VncQuality::High.encodings(),
            vec![7, 16, 6, 1, 0, -223, -224, -308, -24, -254]
        );
        assert_eq!(
            VncQuality::Medium.encodings(),
            vec![7, 16, 6, 1, 0, -223, -224, -308, -26, -250]
        );
        assert_eq!(
            VncQuality::Low.encodings(),
            vec![7, 16, 6, 1, 0, -223, -224, -308, -30, -247]
        );
    }

    #[test]
    fn vnc_des_matches_known_rfb_vector() {
        // Known RFB VNCAuth vector: password "secret" -> bit-reversed DES key cea6c64ea62e0000
        // over 16-byte challenge 0123456789abcdeffedcba9876543210.
        let challenge = [
            0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0xfe, 0xdc, 0xba, 0x98, 0x76, 0x54,
            0x32, 0x10,
        ];
        let expected = [
            0x2d, 0x2a, 0x0d, 0xd3, 0x83, 0x42, 0x6c, 0x2e, 0xbf, 0x11, 0x86, 0x80, 0x9b, 0xba,
            0x0f, 0x9c,
        ];
        let resp1 = vnc_des_response("secret", &challenge);
        assert_eq!(&*resp1, &expected);
        assert_ne!(&*vnc_des_response("wrong", &challenge), &expected);
    }

    #[derive(Clone, Copy)]
    enum MockAuth {
        None,
        VncAuth(&'static str),
        OversizedInit,
    }

    async fn spawn_mock_vnc(
        auth: MockAuth,
    ) -> (
        u16,
        tokio::sync::oneshot::Receiver<Vec<(u8, Vec<u8>)>>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (input_tx, input_rx) = tokio::sync::oneshot::channel();

        let handle = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            sock.write_all(b"RFB 003.008\n").await.unwrap();
            let mut ver = [0u8; 12];
            sock.read_exact(&mut ver).await.unwrap();
            assert_eq!(&ver, b"RFB 003.008\n");

            match auth {
                MockAuth::None | MockAuth::OversizedInit => {
                    sock.write_all(&[1, SEC_NONE]).await.unwrap();
                    let choice = sock.read_u8().await.unwrap();
                    assert_eq!(choice, SEC_NONE);
                    sock.write_all(&0u32.to_be_bytes()).await.unwrap();
                }
                MockAuth::VncAuth(expected_pw) => {
                    sock.write_all(&[1, SEC_VNC_AUTH]).await.unwrap();
                    let choice = sock.read_u8().await.unwrap();
                    assert_eq!(choice, SEC_VNC_AUTH);
                    let challenge = [7u8; 16];
                    sock.write_all(&challenge).await.unwrap();
                    let mut resp = [0u8; 16];
                    sock.read_exact(&mut resp).await.unwrap();
                    let expected = vnc_des_response(expected_pw, &challenge);
                    if resp == *expected {
                        sock.write_all(&0u32.to_be_bytes()).await.unwrap();
                    } else {
                        sock.write_all(&1u32.to_be_bytes()).await.unwrap();
                        let msg = b"Authentication failed";
                        sock.write_all(&(msg.len() as u32).to_be_bytes())
                            .await
                            .unwrap();
                        sock.write_all(msg).await.unwrap();
                        return;
                    }
                }
            }

            let shared = sock.read_u8().await.unwrap();
            assert_eq!(shared, 1);

            if matches!(auth, MockAuth::OversizedInit) {
                // Send 4096x4096 (> 8M pixels DoS attempt).
                sock.write_all(&4096u16.to_be_bytes()).await.unwrap();
                sock.write_all(&4096u16.to_be_bytes()).await.unwrap();
                sock.write_all(&[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0])
                    .await
                    .unwrap();
                sock.write_all(&4u32.to_be_bytes()).await.unwrap();
                sock.write_all(b"evil").await.unwrap();
                return;
            }

            // 8x8 ServerInit
            sock.write_all(&8u16.to_be_bytes()).await.unwrap();
            sock.write_all(&8u16.to_be_bytes()).await.unwrap();
            sock.write_all(&[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0])
                .await
                .unwrap();
            let title = "Mock\x07\u{202e}VNC".as_bytes();
            sock.write_all(&(title.len() as u32).to_be_bytes())
                .await
                .unwrap();
            sock.write_all(title).await.unwrap();

            let encs = read_vnc_setup(&mut sock).await;
            assert_eq!(encs, VncQuality::High.encodings());

            // Send FramebufferUpdate with Raw (2x2 at 0,0) + CopyRect (to 2,0 from 0,0) + Zlib (2x2 at 4,0)
            let mut update = Vec::new();
            update.push(SRV_FB_UPDATE);
            update.push(0);
            update.extend_from_slice(&3u16.to_be_bytes());
            // Rect 1: Raw 2x2 at (0,0) -> BGRA [10, 20, 30, 255]
            update.extend_from_slice(&0u16.to_be_bytes());
            update.extend_from_slice(&0u16.to_be_bytes());
            update.extend_from_slice(&2u16.to_be_bytes());
            update.extend_from_slice(&2u16.to_be_bytes());
            update.extend_from_slice(&ENC_RAW.to_be_bytes());
            for _ in 0..4 {
                update.extend_from_slice(&[10, 20, 30, 255]);
            }
            // Rect 2: CopyRect 2x2 to (2,0) from (0,0)
            update.extend_from_slice(&2u16.to_be_bytes());
            update.extend_from_slice(&0u16.to_be_bytes());
            update.extend_from_slice(&2u16.to_be_bytes());
            update.extend_from_slice(&2u16.to_be_bytes());
            update.extend_from_slice(&ENC_COPY_RECT.to_be_bytes());
            update.extend_from_slice(&0u16.to_be_bytes());
            update.extend_from_slice(&0u16.to_be_bytes());
            // Rect 3: Zlib 2x2 at (4,0) -> BGRA [40, 50, 60, 255]
            let mut raw_z = Vec::new();
            for _ in 0..4 {
                raw_z.extend_from_slice(&[40, 50, 60, 255]);
            }
            let mut comp = Compress::new(Compression::default(), true);
            let mut zbuf = vec![0u8; 256];
            comp.compress(&raw_z, &mut zbuf, FlushCompress::Sync)
                .unwrap();
            zbuf.truncate(comp.total_out() as usize);
            update.extend_from_slice(&4u16.to_be_bytes());
            update.extend_from_slice(&0u16.to_be_bytes());
            update.extend_from_slice(&2u16.to_be_bytes());
            update.extend_from_slice(&2u16.to_be_bytes());
            update.extend_from_slice(&ENC_ZLIB.to_be_bytes());
            update.extend_from_slice(&(zbuf.len() as u32).to_be_bytes());
            update.extend_from_slice(&zbuf);
            sock.write_all(&update).await.unwrap();

            // Send Bell and ServerCutText
            sock.write_all(&[SRV_BELL]).await.unwrap();
            let clip = b"clip\x00\nline2";
            let mut cut = vec![SRV_CUT_TEXT, 0, 0, 0];
            cut.extend_from_slice(&(clip.len() as u32).to_be_bytes());
            cut.extend_from_slice(clip);
            sock.write_all(&cut).await.unwrap();

            // Collect client messages; once the test sends its Pointer event (meaning it has verified
            // the 8x8 pixels), send DesktopSize resize to 16x12, then collect the Key event.
            let mut received = Vec::new();
            let mut sent_resize = false;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
            while tokio::time::Instant::now() < deadline {
                let Ok(Ok(t)) =
                    tokio::time::timeout(Duration::from_millis(200), sock.read_u8()).await
                else {
                    if received.iter().any(|(m, _)| *m == MSG_KEY_EVENT) {
                        break;
                    }
                    continue;
                };
                let len = match t {
                    MSG_FB_UPDATE_REQUEST => 9,
                    MSG_KEY_EVENT => 7,
                    MSG_POINTER_EVENT => 5,
                    _ => break,
                };
                let mut rest = vec![0u8; len];
                sock.read_exact(&mut rest).await.unwrap();
                received.push((t, rest));
                if t == MSG_POINTER_EVENT && !sent_resize {
                    sent_resize = true;
                    let mut ds = vec![SRV_FB_UPDATE, 0];
                    ds.extend_from_slice(&1u16.to_be_bytes());
                    ds.extend_from_slice(&0u16.to_be_bytes());
                    ds.extend_from_slice(&0u16.to_be_bytes());
                    ds.extend_from_slice(&16u16.to_be_bytes());
                    ds.extend_from_slice(&12u16.to_be_bytes());
                    ds.extend_from_slice(&ENC_DESKTOP_SIZE.to_be_bytes());
                    sock.write_all(&ds).await.unwrap();
                }
            }
            let _ = input_tx.send(received);
        });

        (port, input_rx, handle)
    }

    #[tokio::test]
    async fn mock_rfb38_none_auth_updates_and_input() {
        let (port, input_rx, srv) = spawn_mock_vnc(MockAuth::None).await;
        let cfg = RemoteDesktopConfig {
            protocol: RemoteDesktopProtocol::Vnc,
            host: "127.0.0.1".into(),
            port,
            width: 8,
            height: 8,
            ..Default::default()
        };
        let (session, mut ev_rx) = RemoteDesktopSession::connect(cfg).unwrap();

        let mut got_connected = false;
        let mut got_bell = false;
        let mut got_clip = None;
        let mut saw_8x8 = false;
        let mut saw_16x12 = false;
        let mut sent_pointer = false;

        while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(3), ev_rx.recv()).await {
            match ev {
                RemoteDesktopEvent::Connected {
                    desktop_name,
                    width,
                    height,
                    security,
                } => {
                    assert_eq!(security, Some(NegotiatedSecurity::VncNone));
                    assert_eq!(desktop_name, "MockVNC");
                    assert_eq!((width, height), (8, 8));
                    got_connected = true;
                }
                RemoteDesktopEvent::FrameUpdated { dirty } => {
                    let guard = session.framebuffer().lock().unwrap();
                    if guard.width() == 8 && dirty.width == 6 {
                        assert_eq!(guard.pixel_bgra(0, 0), Some([10, 20, 30, 255]));
                        assert_eq!(guard.pixel_bgra(2, 0), Some([10, 20, 30, 255]));
                        assert_eq!(guard.pixel_bgra(4, 0), Some([40, 50, 60, 255]));
                        saw_8x8 = true;
                    } else if guard.width() == 16 && guard.height() == 12 {
                        saw_16x12 = true;
                    }
                }
                RemoteDesktopEvent::Bell => got_bell = true,
                RemoteDesktopEvent::ServerClipboard(s) => got_clip = Some(s),
                RemoteDesktopEvent::Resized { .. }
                | RemoteDesktopEvent::DynamicResizeSupported(_)
                | RemoteDesktopEvent::ResizeOutcome(_)
                | RemoteDesktopEvent::UnicodeInputUnavailable
                | RemoteDesktopEvent::ServerClipboardImageOffered
                | RemoteDesktopEvent::ServerClipboardImageCleared
                | RemoteDesktopEvent::ServerClipboardImage(_)
                | RemoteDesktopEvent::ServerClipboardImageFailed
                | RemoteDesktopEvent::GraphicsUnsupported { .. }
                | RemoteDesktopEvent::FolderActivity { .. }
                | RemoteDesktopEvent::FolderSharingStopped
                | RemoteDesktopEvent::CertPin(_) => {}
                RemoteDesktopEvent::Disconnected(_) => break,
            }
            if got_connected && saw_8x8 && got_bell && got_clip.is_some() && !sent_pointer {
                sent_pointer = true;
                session
                    .send(RemoteDesktopCommand::Pointer {
                        x: 5,
                        y: 6,
                        buttons: 1,
                    })
                    .await;
            }
            if sent_pointer && saw_16x12 {
                break;
            }
        }
        assert!(got_connected && saw_8x8 && saw_16x12 && got_bell);
        assert_eq!(got_clip.as_deref(), Some("clip\nline2"));

        session
            .send(RemoteDesktopCommand::Key {
                keysym: 0x0061,
                scancode: 0,
                down: true,
            })
            .await;

        let cmds = tokio::time::timeout(Duration::from_secs(2), input_rx)
            .await
            .unwrap()
            .unwrap();
        assert!(
            cmds.iter().any(|(t, b)| *t == MSG_POINTER_EVENT
                && b[0] == 1
                && b[1..3] == 5u16.to_be_bytes())
        );
        assert!(
            cmds.iter().any(|(t, b)| *t == MSG_KEY_EVENT
                && b[0] == 1
                && b[3..7] == 0x0061u32.to_be_bytes())
        );

        session.disconnect();
        let _ = srv.await;
    }

    #[tokio::test]
    async fn mock_rfb38_vnc_auth_success_and_wrong_password_rejection() {
        // Success
        let (port, _rx, srv) = spawn_mock_vnc(MockAuth::VncAuth("letmein")).await;
        let cfg = RemoteDesktopConfig {
            protocol: RemoteDesktopProtocol::Vnc,
            host: "127.0.0.1".into(),
            port,
            password: Some(Zeroizing::new("letmein".into())),
            ..Default::default()
        };
        let (session, mut ev_rx) = RemoteDesktopSession::connect(cfg).unwrap();
        let ev = tokio::time::timeout(Duration::from_secs(2), ev_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(ev, RemoteDesktopEvent::Connected { .. }), "{ev:?}");
        session.disconnect();
        let _ = srv.await;

        // Wrong password
        let (port, _rx, srv) = spawn_mock_vnc(MockAuth::VncAuth("letmein")).await;
        let cfg = RemoteDesktopConfig {
            protocol: RemoteDesktopProtocol::Vnc,
            host: "127.0.0.1".into(),
            port,
            password: Some(Zeroizing::new("wrongpw".into())),
            ..Default::default()
        };
        let (_session, mut ev_rx) = RemoteDesktopSession::connect(cfg).unwrap();
        let ev = tokio::time::timeout(Duration::from_secs(2), ev_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(
                ev,
                RemoteDesktopEvent::Disconnected(DisconnectReason::AuthFailed(ref m))
                    if m.contains("Authentication failed")
            ),
            "{ev:?}"
        );
        let _ = tokio::time::timeout(Duration::from_secs(2), srv).await;

        // Missing password emits structured AuthRequired
        let (port, _rx, srv) = spawn_mock_vnc(MockAuth::VncAuth("letmein")).await;
        let cfg = RemoteDesktopConfig {
            protocol: RemoteDesktopProtocol::Vnc,
            host: "127.0.0.1".into(),
            port,
            password: None,
            ..Default::default()
        };
        let (_session, mut ev_rx) = RemoteDesktopSession::connect(cfg).unwrap();
        let ev = tokio::time::timeout(Duration::from_secs(2), ev_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            ev,
            RemoteDesktopEvent::Disconnected(DisconnectReason::AuthRequired)
        );
        let _ = tokio::time::timeout(Duration::from_secs(2), srv).await;
    }

    #[tokio::test]
    async fn mock_rfb38_rejects_oversized_server_dimensions() {
        let (port, _rx, srv) = spawn_mock_vnc(MockAuth::OversizedInit).await;
        let cfg = RemoteDesktopConfig {
            protocol: RemoteDesktopProtocol::Vnc,
            host: "127.0.0.1".into(),
            port,
            ..Default::default()
        };
        let (_session, mut ev_rx) = RemoteDesktopSession::connect(cfg).unwrap();
        let ev = tokio::time::timeout(Duration::from_secs(2), ev_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(
                ev,
                RemoteDesktopEvent::Disconnected(DisconnectReason::Other(ref m))
                    if m.contains("invalid remote desktop dimensions")
            ),
            "{ev:?}"
        );
        let _ = tokio::time::timeout(Duration::from_secs(2), srv).await;
    }

    #[tokio::test]
    async fn read_reason_stops_after_cap_without_draining_gigabytes() {
        let (mut srv, mut cli) = tokio::io::duplex(16 * 1024);
        tokio::spawn(async move {
            srv.write_all(&u32::MAX.to_be_bytes()).await.unwrap();
            let chunk = vec![b'A'; MAX_REASON_LEN + 64];
            srv.write_all(&chunk).await.unwrap();
            // Keep socket open without sending 4 GiB.
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let reason = tokio::time::timeout(Duration::from_secs(1), read_reason(&mut cli))
            .await
            .expect("read_reason must not drain 4 GiB")
            .unwrap();
        assert_eq!(reason.len(), 200);
        assert!(reason.chars().all(|c| c == 'A'));
    }

    #[tokio::test]
    async fn rejects_oversized_rect_count_and_cumulative_byte_budget() {
        // Case 1: num_rects > MAX_VNC_RECTS (4097, not 65535)
        let (srv, cli) = tokio::io::duplex(4096);
        let (srv_r, mut srv_w) = tokio::io::split(srv);
        let (cli_r, cli_w) = tokio::io::split(cli);
        let srv_task = tokio::spawn(async move {
            let mut srv_r = BufReader::new(srv_r);
            srv_w.write_all(b"RFB 003.008\n").await.unwrap();
            let mut ver = [0u8; 12];
            srv_r.read_exact(&mut ver).await.unwrap();
            srv_w.write_all(&[1, SEC_NONE]).await.unwrap();
            let _ = srv_r.read_u8().await.unwrap();
            srv_w.write_all(&0u32.to_be_bytes()).await.unwrap();
            let _ = srv_r.read_u8().await.unwrap();
            // 8x8 ServerInit
            srv_w.write_all(&8u16.to_be_bytes()).await.unwrap();
            srv_w.write_all(&8u16.to_be_bytes()).await.unwrap();
            srv_w
                .write_all(&[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0])
                .await
                .unwrap();
            srv_w.write_all(&0u32.to_be_bytes()).await.unwrap();
            let _ = read_vnc_setup(&mut srv_r).await;
            // Send SRV_FB_UPDATE with num_rects = 4097
            srv_w
                .write_all(&[SRV_FB_UPDATE, 0, 0x10, 0x01])
                .await
                .unwrap();
        });

        let fb = Arc::new(Mutex::new(Framebuffer::new(8, 8).unwrap()));
        let (_cmd_tx, cmd_rx) = mpsc::channel(16);
        let (ev_tx, _ev_rx) = mpsc::channel(16);
        let err = run_on_stream(
            RemoteDesktopConfig::default(),
            BufReader::new(cli_r),
            cli_w,
            fb,
            cmd_rx,
            ev_tx,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("exceeds limit"), "{err}");
        let _ = srv_task.await;

        // Case 2: cumulative decoded byte budget (> 2 * MAX_FB_BYTES)
        let (srv2, cli2) = tokio::io::duplex(4096);
        let (srv2_r, mut srv2_w) = tokio::io::split(srv2);
        let (cli2_r, cli2_w) = tokio::io::split(cli2);
        let srv2_task = tokio::spawn(async move {
            let mut srv_r = BufReader::new(srv2_r);
            srv2_w.write_all(b"RFB 003.008\n").await.unwrap();
            let mut ver = [0u8; 12];
            srv_r.read_exact(&mut ver).await.unwrap();
            srv2_w.write_all(&[1, SEC_NONE]).await.unwrap();
            let _ = srv_r.read_u8().await.unwrap();
            srv2_w.write_all(&0u32.to_be_bytes()).await.unwrap();
            let _ = srv_r.read_u8().await.unwrap();
            // 4096x2048 ServerInit (= MAX_FB_BYTES per full frame)
            srv2_w.write_all(&4096u16.to_be_bytes()).await.unwrap();
            srv2_w.write_all(&2048u16.to_be_bytes()).await.unwrap();
            srv2_w
                .write_all(&[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0])
                .await
                .unwrap();
            srv2_w.write_all(&0u32.to_be_bytes()).await.unwrap();
            let _ = read_vnc_setup(&mut srv_r).await;
            // 3 CopyRects of 4096x2048 => 3 * MAX_FB_BYTES > 2 * MAX_FB_BYTES
            let mut upd = vec![SRV_FB_UPDATE, 0];
            upd.extend_from_slice(&3u16.to_be_bytes());
            for _ in 0..3 {
                upd.extend_from_slice(&0u16.to_be_bytes());
                upd.extend_from_slice(&0u16.to_be_bytes());
                upd.extend_from_slice(&4096u16.to_be_bytes());
                upd.extend_from_slice(&2048u16.to_be_bytes());
                upd.extend_from_slice(&ENC_COPY_RECT.to_be_bytes());
                upd.extend_from_slice(&0u16.to_be_bytes());
                upd.extend_from_slice(&0u16.to_be_bytes());
            }
            srv2_w.write_all(&upd).await.unwrap();
        });

        let fb2 = Arc::new(Mutex::new(Framebuffer::new(4096, 2048).unwrap()));
        let (_cmd_tx2, cmd_rx2) = mpsc::channel(16);
        let (ev_tx2, _ev_rx2) = mpsc::channel(16);
        let err2 = run_on_stream(
            RemoteDesktopConfig {
                width: 4096,
                height: 2048,
                ..Default::default()
            },
            BufReader::new(cli2_r),
            cli2_w,
            fb2,
            cmd_rx2,
            ev_tx2,
        )
        .await
        .unwrap_err();
        assert!(err2.to_string().contains("byte budget"), "{err2}");
        let _ = srv2_task.await;
    }

    #[tokio::test]
    async fn set_view_only_toggles_input_live() {
        let (srv, cli) = tokio::io::duplex(4096);
        let (srv_r, mut srv_w) = tokio::io::split(srv);
        let (cli_r, cli_w) = tokio::io::split(cli);

        let srv_task = tokio::spawn(async move {
            let mut srv_r = BufReader::new(srv_r);
            srv_w.write_all(b"RFB 003.008\n").await.unwrap();
            let mut ver = [0u8; 12];
            srv_r.read_exact(&mut ver).await.unwrap();
            srv_w.write_all(&[1, SEC_NONE]).await.unwrap();
            let _ = srv_r.read_u8().await.unwrap();
            srv_w.write_all(&0u32.to_be_bytes()).await.unwrap();
            let _ = srv_r.read_u8().await.unwrap();
            srv_w.write_all(&8u16.to_be_bytes()).await.unwrap();
            srv_w.write_all(&8u16.to_be_bytes()).await.unwrap();
            srv_w
                .write_all(&[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0])
                .await
                .unwrap();
            srv_w.write_all(&0u32.to_be_bytes()).await.unwrap();
            let _ = read_vnc_setup(&mut srv_r).await;

            // Only the 2nd key (0x0062) should arrive; the 1st key (0x0061) and 3rd pointer must be blocked.
            let mut key_pkt = [0u8; 8];
            srv_r.read_exact(&mut key_pkt).await.unwrap();
            assert_eq!(key_pkt[0], MSG_KEY_EVENT);
            assert_eq!(&key_pkt[4..8], &0x0062u32.to_be_bytes());
            let mut extra = Vec::new();
            let _ = tokio::io::AsyncReadExt::read_to_end(&mut srv_r, &mut extra).await;
            assert!(
                extra.is_empty(),
                "unexpected input while view_only: {extra:?}"
            );
        });

        let fb = Arc::new(Mutex::new(Framebuffer::new(8, 8).unwrap()));
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let (ev_tx, mut ev_rx) = mpsc::channel(16);
        let cfg = RemoteDesktopConfig {
            view_only: true,
            ..Default::default()
        };
        let cli_task = tokio::spawn(async move {
            run_on_stream(cfg, BufReader::new(cli_r), cli_w, fb, cmd_rx, ev_tx)
                .await
                .unwrap();
        });

        let ev = tokio::time::timeout(Duration::from_secs(2), ev_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(ev, RemoteDesktopEvent::Connected { .. }));

        // Blocked while view_only = true
        cmd_tx
            .send(RemoteDesktopCommand::Key {
                keysym: 0x0061,
                scancode: 0,
                down: true,
            })
            .await
            .unwrap();
        // Enable input live
        cmd_tx
            .send(RemoteDesktopCommand::SetViewOnly(false))
            .await
            .unwrap();
        cmd_tx
            .send(RemoteDesktopCommand::Key {
                keysym: 0x0062,
                scancode: 0,
                down: true,
            })
            .await
            .unwrap();
        // Re-enable view_only
        cmd_tx
            .send(RemoteDesktopCommand::SetViewOnly(true))
            .await
            .unwrap();
        cmd_tx
            .send(RemoteDesktopCommand::Pointer {
                x: 1,
                y: 1,
                buttons: 1,
            })
            .await
            .unwrap();
        cmd_tx.send(RemoteDesktopCommand::Disconnect).await.unwrap();

        tokio::time::timeout(Duration::from_secs(2), cli_task)
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), srv_task)
            .await
            .unwrap()
            .unwrap();
    }

    /// The server side of the VeNCrypt exchange up to the point where TLS would start: the
    /// client picks type 19, answers version 0.2 and picks `expect_subtype`.
    async fn vencrypt_server_until_tls<S: AsyncRead + AsyncWrite + Unpin>(
        sock: &mut S,
        offered: &[u32],
        expect_subtype: u32,
    ) {
        sock.write_all(b"RFB 003.008\n").await.unwrap();
        let mut ver = [0u8; 12];
        sock.read_exact(&mut ver).await.unwrap();
        assert_eq!(&ver, b"RFB 003.008\n");
        sock.write_all(&[1, SEC_VENCRYPT]).await.unwrap();
        assert_eq!(sock.read_u8().await.unwrap(), SEC_VENCRYPT);
        sock.write_all(&[0, 2]).await.unwrap();
        let mut ours = [0u8; 2];
        sock.read_exact(&mut ours).await.unwrap();
        assert_eq!(ours, [0, 2], "the client answers with version 0.2");
        sock.write_all(&[0]).await.unwrap();
        let mut list = vec![offered.len() as u8];
        for t in offered {
            list.extend_from_slice(&t.to_be_bytes());
        }
        sock.write_all(&list).await.unwrap();
        assert_eq!(sock.read_u32().await.unwrap(), expect_subtype);
        sock.write_all(&[1]).await.unwrap();
    }

    #[tokio::test]
    async fn vencrypt_is_negotiated_up_to_the_tls_start() {
        let (srv, cli) = tokio::io::duplex(4096);
        let (cli_r, cli_w) = tokio::io::split(cli);
        let mut srv = srv;
        let srv_task = tokio::spawn(async move {
            vencrypt_server_until_tls(&mut srv, &[256, 261, 262], 261).await;
        });
        let fb = Arc::new(Mutex::new(Framebuffer::new(8, 8).unwrap()));
        let (_cmd_tx, cmd_rx) = mpsc::channel(16);
        let (ev_tx, _ev_rx) = mpsc::channel(16);
        let cfg = RemoteDesktopConfig {
            password: Some(Zeroizing::new("pw".to_string())),
            tls_accept_self_signed: true,
            ..Default::default()
        };
        let err = run_on_stream(cfg, BufReader::new(cli_r), cli_w, fb, cmd_rx, ev_tx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("TLS"), "{err}");
        srv_task.await.unwrap();
    }

    #[test]
    fn security_choice_keeps_the_old_behaviour_and_adds_vencrypt() {
        // Unchanged: a password picks VNC password, then None; no password picks None.
        assert_eq!(
            choose_security(&[SEC_NONE, SEC_VNC_AUTH], true, false).unwrap(),
            SecChoice::Basic(SEC_VNC_AUTH)
        );
        assert_eq!(
            choose_security(&[SEC_NONE], true, false).unwrap(),
            SecChoice::Basic(SEC_NONE)
        );
        assert!(matches!(
            choose_security(&[SEC_VNC_AUTH], false, false),
            Err(RemoteDesktopError::AuthRequired)
        ));
        // A server with VeNCrypt and a VNC password stays on the password unless TLS is asked for.
        let both = [SEC_VNC_AUTH, SEC_VENCRYPT];
        assert_eq!(
            choose_security(&both, true, false).unwrap(),
            SecChoice::Basic(SEC_VNC_AUTH)
        );
        assert_eq!(
            choose_security(&both, true, true).unwrap(),
            SecChoice::VeNCrypt
        );
        // VeNCrypt alone is taken whatever the setting (nothing else works).
        assert_eq!(
            choose_security(&[SEC_VENCRYPT], true, false).unwrap(),
            SecChoice::VeNCrypt
        );
        assert_eq!(
            choose_security(&[SEC_VENCRYPT], false, false).unwrap(),
            SecChoice::VeNCrypt
        );
        // Types we do not speak: the error names them and a workaround.
        let err = choose_security(&[30, 113], true, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("Apple Remote Desktop"), "{err}");
        assert!(err.contains("MS-Logon"), "{err}");
        assert!(err.contains("VNC password"), "{err}");
    }

    #[test]
    fn vencrypt_subtype_choice_uses_certificates_only_and_plain_only_inside_tls() {
        let all = [
            VC_PLAIN,
            VC_TLS_NONE,
            VC_TLS_VNC,
            VC_TLS_PLAIN,
            VC_X509_NONE,
            VC_X509_VNC,
            VC_X509_PLAIN,
        ];
        assert_eq!(
            choose_vencrypt_subtype(&all, true, true).unwrap(),
            (VC_X509_PLAIN, SubAuth::Plain)
        );
        assert_eq!(
            choose_vencrypt_subtype(&all, true, false).unwrap(),
            (VC_X509_VNC, SubAuth::VncAuth)
        );
        assert_eq!(
            choose_vencrypt_subtype(&[VC_X509_VNC, VC_X509_PLAIN], false, false)
                .unwrap_err()
                .to_string(),
            RemoteDesktopError::AuthRequired.to_string()
        );
        assert_eq!(
            choose_vencrypt_subtype(&[VC_X509_NONE, VC_X509_VNC], false, false).unwrap(),
            (VC_X509_NONE, SubAuth::None)
        );
        assert_eq!(
            choose_vencrypt_subtype(&[VC_X509_NONE], true, true).unwrap(),
            (VC_X509_NONE, SubAuth::None)
        );
        // Never the unencrypted plain type or the anonymous TLS types, even as the only offer.
        for only in [[VC_PLAIN], [VC_TLS_NONE], [VC_TLS_VNC], [VC_TLS_PLAIN]] {
            let err = choose_vencrypt_subtype(&only, true, true).unwrap_err();
            assert!(
                matches!(err, RemoteDesktopError::NegotiationFailed(_)),
                "{only:?}: {err}"
            );
        }
    }

    #[tokio::test]
    async fn vencrypt_version_0_1_and_a_server_without_certificate_types_are_refused() {
        // Version 0.1.
        let (srv, cli) = tokio::io::duplex(4096);
        let (cli_r, cli_w) = tokio::io::split(cli);
        let mut srv = srv;
        let t = tokio::spawn(async move {
            srv.write_all(b"RFB 003.008\n").await.unwrap();
            let mut v = [0u8; 12];
            srv.read_exact(&mut v).await.unwrap();
            srv.write_all(&[1, SEC_VENCRYPT]).await.unwrap();
            assert_eq!(srv.read_u8().await.unwrap(), SEC_VENCRYPT);
            srv.write_all(&[0, 1]).await.unwrap();
            // The client writes nothing more.
            let mut rest = Vec::new();
            let _ = srv.read_to_end(&mut rest).await;
            assert!(rest.is_empty(), "{rest:?}");
        });
        let fb = Arc::new(Mutex::new(Framebuffer::new(8, 8).unwrap()));
        let (_c, cmd_rx) = mpsc::channel(1);
        let (ev_tx, _e) = mpsc::channel(1);
        let err = run_on_stream(
            RemoteDesktopConfig::default(),
            BufReader::new(cli_r),
            cli_w,
            fb,
            cmd_rx,
            ev_tx,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("0.1"), "{err}");
        t.await.unwrap();

        // Only the unencrypted sub-type: the client selects nothing and sends no credentials.
        let (srv, cli) = tokio::io::duplex(4096);
        let (cli_r, cli_w) = tokio::io::split(cli);
        let mut srv = srv;
        let t = tokio::spawn(async move {
            srv.write_all(b"RFB 003.008\n").await.unwrap();
            let mut v = [0u8; 12];
            srv.read_exact(&mut v).await.unwrap();
            srv.write_all(&[1, SEC_VENCRYPT]).await.unwrap();
            assert_eq!(srv.read_u8().await.unwrap(), SEC_VENCRYPT);
            srv.write_all(&[0, 2]).await.unwrap();
            let mut ours = [0u8; 2];
            srv.read_exact(&mut ours).await.unwrap();
            srv.write_all(&[0, 2]).await.unwrap();
            srv.write_all(&VC_PLAIN.to_be_bytes()).await.unwrap();
            srv.write_all(&VC_TLS_PLAIN.to_be_bytes()).await.unwrap();
            let mut rest = Vec::new();
            let _ = srv.read_to_end(&mut rest).await;
            assert!(rest.is_empty(), "the client answered: {rest:?}");
        });
        let fb = Arc::new(Mutex::new(Framebuffer::new(8, 8).unwrap()));
        let (_c, cmd_rx) = mpsc::channel(1);
        let (ev_tx, _e) = mpsc::channel(1);
        let cfg = RemoteDesktopConfig {
            username: Some("u".into()),
            password: Some(Zeroizing::new("pw".to_string())),
            ..Default::default()
        };
        let err = run_on_stream(cfg, BufReader::new(cli_r), cli_w, fb, cmd_rx, ev_tx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("certificate"), "{err}");
        t.await.unwrap();
    }

    // ---- end to end through a real TLS server -------------------------------------------

    const CERT_A: &[u8] = include_bytes!("../testdata/vnc-a.cert.der");
    const KEY_A: &[u8] = include_bytes!("../testdata/vnc-a.key.der");
    const CERT_B: &[u8] = include_bytes!("../testdata/vnc-b.cert.der");
    const KEY_B: &[u8] = include_bytes!("../testdata/vnc-b.key.der");

    fn fingerprint(der: &[u8]) -> String {
        use base64::Engine as _;
        use sha2::{Digest, Sha256};
        format!(
            "SHA256:{}",
            base64::engine::general_purpose::STANDARD_NO_PAD.encode(Sha256::digest(der))
        )
    }

    #[derive(Default)]
    struct MemPins(Mutex<std::collections::HashMap<(String, u16), String>>);

    impl crate::remote_desktop::CertPins for MemPins {
        fn pinned(&self, host: &str, port: u16) -> Result<Option<String>, String> {
            let m = self.0.lock().map_err(|_| "poisoned".to_string())?;
            Ok(m.get(&(host.to_string(), port)).cloned())
        }
        fn pin_if_absent(
            &self,
            host: &str,
            port: u16,
            fingerprint: &str,
        ) -> Result<crate::remote_desktop::PinOutcome, String> {
            use crate::remote_desktop::PinOutcome;
            let mut m = self.0.lock().map_err(|_| "poisoned".to_string())?;
            match m.get(&(host.to_string(), port)) {
                Some(old) => Ok(PinOutcome::Existing(old.clone())),
                None => {
                    m.insert((host.to_string(), port), fingerprint.to_string());
                    Ok(PinOutcome::Pinned)
                }
            }
        }
    }

    #[derive(Clone, Copy)]
    enum Login {
        Vnc(&'static str),
        Plain(&'static str, &'static str),
    }

    /// A VeNCrypt server: the 0.2 exchange, TLS with the given certificate, the login, then an
    /// 8x8 ServerInit. Resolves to whether the client got through the login.
    async fn spawn_vencrypt_server(
        cert: &'static [u8],
        key: &'static [u8],
        login: Login,
    ) -> (u16, tokio::task::JoinHandle<bool>) {
        let cfg =
            rustls::ServerConfig::builder_with_provider(Arc::new(crate::tls_crypto_provider()))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(
                    vec![rustls_pki_types::CertificateDer::from(cert.to_vec())],
                    rustls_pki_types::PrivatePkcs8KeyDer::from(key.to_vec()).into(),
                )
                .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(cfg));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let sub = match login {
                Login::Vnc(_) => VC_X509_VNC,
                Login::Plain(..) => VC_X509_PLAIN,
            };
            vencrypt_server_until_tls(&mut sock, &[VC_PLAIN, VC_TLS_NONE, VC_X509_NONE, sub], sub)
                .await;
            let Ok(mut tls) = acceptor.accept(sock).await else {
                return false;
            };
            match login {
                Login::Vnc(pw) => {
                    let challenge = [9u8; 16];
                    tls.write_all(&challenge).await.unwrap();
                    let mut resp = [0u8; 16];
                    if tls.read_exact(&mut resp).await.is_err() {
                        return false;
                    }
                    if resp != *vnc_des_response(pw, &challenge) {
                        return false;
                    }
                }
                Login::Plain(user, pw) => {
                    let ulen = tls.read_u32().await.unwrap() as usize;
                    let plen = tls.read_u32().await.unwrap() as usize;
                    let mut u = vec![0u8; ulen];
                    let mut p = vec![0u8; plen];
                    tls.read_exact(&mut u).await.unwrap();
                    tls.read_exact(&mut p).await.unwrap();
                    if u != user.as_bytes() || p != pw.as_bytes() {
                        return false;
                    }
                }
            }
            tls.write_all(&0u32.to_be_bytes()).await.unwrap();
            let _ = tls.read_u8().await.unwrap();
            tls.write_all(&8u16.to_be_bytes()).await.unwrap();
            tls.write_all(&8u16.to_be_bytes()).await.unwrap();
            tls.write_all(&[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0])
                .await
                .unwrap();
            tls.write_all(&0u32.to_be_bytes()).await.unwrap();
            let _ = read_vnc_setup(&mut tls).await;
            true
        });
        (port, task)
    }

    async fn run_vencrypt(
        port: u16,
        username: Option<&str>,
        password: &str,
        pins: Option<Arc<MemPins>>,
        accept_self_signed: bool,
    ) -> (Result<(), RemoteDesktopError>, Vec<RemoteDesktopEvent>) {
        let cfg = RemoteDesktopConfig {
            host: "127.0.0.1".into(),
            port,
            username: username.map(str::to_string),
            password: Some(Zeroizing::new(password.to_string())),
            tls_accept_self_signed: accept_self_signed,
            cert_pins: pins.map(|p| p as Arc<dyn crate::remote_desktop::CertPins>),
            connect_timeout: Duration::from_secs(10),
            ..Default::default()
        };
        let fb = Arc::new(Mutex::new(Framebuffer::new(8, 8).unwrap()));
        let (cmd_tx, cmd_rx) = mpsc::channel(4);
        let (ev_tx, mut ev_rx) = mpsc::channel(16);
        let run = tokio::spawn(run_session(cfg, fb, cmd_rx, ev_tx));
        let mut events = Vec::new();
        // Until Connected, or the session ended.
        while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(10), ev_rx.recv()).await {
            let connected = matches!(ev, RemoteDesktopEvent::Connected { .. });
            events.push(ev);
            if connected {
                let _ = cmd_tx.send(RemoteDesktopCommand::Disconnect).await;
                break;
            }
        }
        let res = tokio::time::timeout(Duration::from_secs(10), run)
            .await
            .unwrap()
            .unwrap();
        (res, events)
    }

    #[tokio::test]
    async fn vencrypt_x509_vnc_connects_and_pins_the_certificate_on_first_use() {
        let (port, srv) = spawn_vencrypt_server(CERT_A, KEY_A, Login::Vnc("secret")).await;
        let pins = Arc::new(MemPins::default());
        let (res, events) = run_vencrypt(port, None, "secret", Some(Arc::clone(&pins)), true).await;
        res.unwrap();
        assert!(srv.await.unwrap(), "the login did not complete");
        let want = fingerprint(CERT_A);
        assert_eq!(
            crate::remote_desktop::CertPins::pinned(&*pins, "127.0.0.1", port).unwrap(),
            Some(want.clone())
        );
        assert!(
            events.iter().any(|e| matches!(
                e,
                RemoteDesktopEvent::CertPin(crate::remote_desktop::PinStatus::FirstUse(f)) if *f == want
            )),
            "{events:?}"
        );
        assert!(matches!(
            events.last(),
            Some(RemoteDesktopEvent::Connected {
                security: Some(NegotiatedSecurity::VeNCrypt),
                ..
            })
        ));
    }

    #[tokio::test]
    async fn vencrypt_x509_plain_sends_the_user_name_and_password_inside_tls() {
        let (port, srv) = spawn_vencrypt_server(CERT_A, KEY_A, Login::Plain("alice", "pw1")).await;
        let pins = Arc::new(MemPins::default());
        let (res, _) = run_vencrypt(port, Some("alice"), "pw1", Some(pins), true).await;
        res.unwrap();
        assert!(srv.await.unwrap(), "the server did not get the login");
    }

    #[tokio::test]
    async fn vencrypt_refuses_a_changed_certificate_before_any_login() {
        let (port, srv) = spawn_vencrypt_server(CERT_B, KEY_B, Login::Vnc("secret")).await;
        let pins = Arc::new(MemPins::default());
        let old = fingerprint(CERT_A);
        pins.0
            .lock()
            .unwrap()
            .insert(("127.0.0.1".into(), port), old.clone());
        let (res, events) = run_vencrypt(port, None, "secret", Some(Arc::clone(&pins)), true).await;
        match res {
            Err(RemoteDesktopError::CertChanged { old: o, new }) => {
                assert_eq!(o, old);
                assert_eq!(new, fingerprint(CERT_B));
            }
            other => panic!("expected CertChanged, got {other:?}"),
        }
        assert!(!srv.await.unwrap(), "the server saw a login");
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, RemoteDesktopEvent::Connected { .. }))
        );
        // The stored pin is untouched.
        assert_eq!(
            crate::remote_desktop::CertPins::pinned(&*pins, "127.0.0.1", port).unwrap(),
            Some(old)
        );
    }

    #[tokio::test]
    async fn vencrypt_matching_pin_connects_and_an_unpinned_self_signed_certificate_is_refused() {
        // The pinned certificate is shown again: connects, reported as a match.
        let (port, srv) = spawn_vencrypt_server(CERT_A, KEY_A, Login::Vnc("secret")).await;
        let pins = Arc::new(MemPins::default());
        pins.0
            .lock()
            .unwrap()
            .insert(("127.0.0.1".into(), port), fingerprint(CERT_A));
        let (res, events) = run_vencrypt(port, None, "secret", Some(pins), true).await;
        res.unwrap();
        assert!(srv.await.unwrap());
        assert!(events.iter().any(|e| matches!(
            e,
            RemoteDesktopEvent::CertPin(crate::remote_desktop::PinStatus::Matched(_))
        )));

        // The bookmark does not accept self-signed certificates: the system verifier refuses
        // this one and no login is sent.
        let (port, srv) = spawn_vencrypt_server(CERT_A, KEY_A, Login::Vnc("secret")).await;
        let (res, _) = run_vencrypt(port, None, "secret", None, false).await;
        assert!(
            matches!(
                res,
                Err(RemoteDesktopError::CertRejected {
                    fault: crate::remote_desktop::CertFault::NotTrusted,
                    ..
                })
            ),
            "{res:?}"
        );
        assert!(!srv.await.unwrap());
    }

    #[test]
    fn a_bookmark_that_asks_for_tls_refuses_a_server_without_it() {
        let err = choose_security(&[SEC_NONE, SEC_VNC_AUTH], true, true).unwrap_err();
        assert!(
            matches!(&err, RemoteDesktopError::NegotiationFailed(m) if m.contains("does not offer TLS")),
            "{err}"
        );
        // Without the setting the same server is used as before.
        assert_eq!(
            choose_security(&[SEC_NONE, SEC_VNC_AUTH], true, false).unwrap(),
            SecChoice::Basic(SEC_VNC_AUTH)
        );
    }

    #[test]
    fn a_server_that_needs_a_user_name_says_so_instead_of_asking_for_a_password_again() {
        let err = choose_vencrypt_subtype(&[VC_X509_PLAIN], true, false).unwrap_err();
        assert!(
            matches!(&err, RemoteDesktopError::NegotiationFailed(m) if m.contains("needs a user name")),
            "{err}"
        );
        // Not yet asked for a password: the password prompt comes first.
        assert!(matches!(
            choose_vencrypt_subtype(&[VC_X509_PLAIN], false, false),
            Err(RemoteDesktopError::AuthRequired)
        ));
        assert_eq!(
            choose_vencrypt_subtype(&[VC_X509_PLAIN], true, true).unwrap(),
            (VC_X509_PLAIN, SubAuth::Plain)
        );
    }

    #[test]
    fn the_negotiated_security_is_reported_for_every_login() {
        let n = |auth, tls| Negotiated {
            ver: RfbVersion::V38,
            auth,
            tls,
            result_expected: true,
        };
        assert_eq!(
            n(SubAuth::VncAuth, true).security(),
            NegotiatedSecurity::VeNCrypt
        );
        assert_eq!(
            n(SubAuth::None, true).security(),
            NegotiatedSecurity::VeNCrypt
        );
        assert_eq!(
            n(SubAuth::VncAuth, false).security(),
            NegotiatedSecurity::VncPassword
        );
        assert_eq!(
            n(SubAuth::None, false).security(),
            NegotiatedSecurity::VncNone
        );
    }

    #[tokio::test]
    async fn tls_requested_but_not_offered_connects_nowhere_and_sends_no_login() {
        let (srv, cli) = tokio::io::duplex(4096);
        let (cli_r, cli_w) = tokio::io::split(cli);
        let mut srv = srv;
        let t = tokio::spawn(async move {
            srv.write_all(b"RFB 003.008\n").await.unwrap();
            let mut v = [0u8; 12];
            srv.read_exact(&mut v).await.unwrap();
            srv.write_all(&[1, SEC_VNC_AUTH]).await.unwrap();
            let mut rest = Vec::new();
            let _ = srv.read_to_end(&mut rest).await;
            assert!(rest.is_empty(), "the client answered: {rest:?}");
        });
        let fb = Arc::new(Mutex::new(Framebuffer::new(8, 8).unwrap()));
        let (_c, cmd_rx) = mpsc::channel(1);
        let (ev_tx, _e) = mpsc::channel(1);
        let cfg = RemoteDesktopConfig {
            password: Some(Zeroizing::new("pw".to_string())),
            tls_accept_self_signed: true,
            ..Default::default()
        };
        let err = run_on_stream(cfg, BufReader::new(cli_r), cli_w, fb, cmd_rx, ev_tx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("does not offer TLS"), "{err}");
        t.await.unwrap();
    }

    #[tokio::test]
    async fn vencrypt_refused_version_ack_and_early_close_are_errors() {
        // The server refuses version 0.2.
        let (srv, cli) = tokio::io::duplex(4096);
        let (cli_r, cli_w) = tokio::io::split(cli);
        let mut srv = srv;
        let t = tokio::spawn(async move {
            srv.write_all(b"RFB 003.008\n").await.unwrap();
            let mut v = [0u8; 12];
            srv.read_exact(&mut v).await.unwrap();
            srv.write_all(&[1, SEC_VENCRYPT]).await.unwrap();
            assert_eq!(srv.read_u8().await.unwrap(), SEC_VENCRYPT);
            srv.write_all(&[0, 2]).await.unwrap();
            let mut ours = [0u8; 2];
            srv.read_exact(&mut ours).await.unwrap();
            srv.write_all(&[1]).await.unwrap();
            let mut rest = Vec::new();
            let _ = srv.read_to_end(&mut rest).await;
            assert!(rest.is_empty(), "{rest:?}");
        });
        let fb = Arc::new(Mutex::new(Framebuffer::new(8, 8).unwrap()));
        let (_c, cmd_rx) = mpsc::channel(1);
        let (ev_tx, _e) = mpsc::channel(1);
        let err = run_on_stream(
            RemoteDesktopConfig::default(),
            BufReader::new(cli_r),
            cli_w,
            fb,
            cmd_rx,
            ev_tx,
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("refused VeNCrypt version"),
            "{err}"
        );
        t.await.unwrap();

        // The server hangs up right after the version answer.
        let (srv, cli) = tokio::io::duplex(4096);
        let (cli_r, cli_w) = tokio::io::split(cli);
        let mut srv = srv;
        let t = tokio::spawn(async move {
            srv.write_all(b"RFB 003.008\n").await.unwrap();
            let mut v = [0u8; 12];
            srv.read_exact(&mut v).await.unwrap();
            srv.write_all(&[1, SEC_VENCRYPT]).await.unwrap();
            assert_eq!(srv.read_u8().await.unwrap(), SEC_VENCRYPT);
            srv.write_all(&[0, 2]).await.unwrap();
            let mut ours = [0u8; 2];
            srv.read_exact(&mut ours).await.unwrap();
            drop(srv);
        });
        let fb = Arc::new(Mutex::new(Framebuffer::new(8, 8).unwrap()));
        let (_c, cmd_rx) = mpsc::channel(1);
        let (ev_tx, _e) = mpsc::channel(1);
        let err = run_on_stream(
            RemoteDesktopConfig::default(),
            BufReader::new(cli_r),
            cli_w,
            fb,
            cmd_rx,
            ev_tx,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, RemoteDesktopError::Io(_)), "{err}");
        t.await.unwrap();
    }

    #[tokio::test]
    async fn connects_over_ipv6_loopback() {
        let Ok(listener) = TcpListener::bind("[::1]:0").await else {
            return;
        };
        let port = listener.local_addr().unwrap().port();
        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            sock.write_all(b"RFB 003.008\n").await.unwrap();
            let mut ver = [0u8; 12];
            sock.read_exact(&mut ver).await.unwrap();
            sock.write_all(&[1, SEC_NONE]).await.unwrap();
            let _ = sock.read_u8().await.unwrap();
            sock.write_all(&0u32.to_be_bytes()).await.unwrap();
            let _ = sock.read_u8().await.unwrap();
            sock.write_all(&8u16.to_be_bytes()).await.unwrap();
            sock.write_all(&8u16.to_be_bytes()).await.unwrap();
            sock.write_all(&[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0])
                .await
                .unwrap();
            sock.write_all(&0u32.to_be_bytes()).await.unwrap();
            let _ = read_vnc_setup(&mut sock).await;
        });

        let cfg = RemoteDesktopConfig {
            protocol: RemoteDesktopProtocol::Vnc,
            host: "::1".into(),
            port,
            ..Default::default()
        };
        let (session, mut ev_rx) = RemoteDesktopSession::connect(cfg).unwrap();
        let ev = tokio::time::timeout(Duration::from_secs(2), ev_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(ev, RemoteDesktopEvent::Connected { .. }), "{ev:?}");
        session.disconnect();
        let _ = tokio::time::timeout(Duration::from_secs(2), srv).await;
    }

    use crate::remote_desktop::liveness;

    /// A mock RFB 3.8 server (no login, configurable size/quality) over an in-memory stream,
    /// handshake done.
    struct MockVnc {
        srv_r: tokio::io::ReadHalf<tokio::io::DuplexStream>,
        srv_w: tokio::io::WriteHalf<tokio::io::DuplexStream>,
        fb: Arc<Mutex<Framebuffer>>,
        cmd_tx: mpsc::Sender<RemoteDesktopCommand>,
        ev_rx: mpsc::Receiver<RemoteDesktopEvent>,
        cli: tokio::task::JoinHandle<Result<(), RemoteDesktopError>>,
    }

    async fn start_mock_vnc_with(init_w: u16, init_h: u16, quality: VncQuality) -> MockVnc {
        let (srv, cli_stream) = tokio::io::duplex(256 * 1024);
        let (mut srv_r, mut srv_w) = tokio::io::split(srv);
        let (cli_r, cli_w) = tokio::io::split(cli_stream);
        let cfg = RemoteDesktopConfig {
            protocol: RemoteDesktopProtocol::Vnc,
            host: "127.0.0.1".into(),
            width: init_w,
            height: init_h,
            vnc_quality: quality,
            ..Default::default()
        };
        let fb = Arc::new(Mutex::new(Framebuffer::new(init_w, init_h).unwrap()));
        let fb_cli = Arc::clone(&fb);
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let (ev_tx, mut ev_rx) = mpsc::channel(64);
        let cli =
            tokio::spawn(
                async move { run_on_stream(cfg, cli_r, cli_w, fb_cli, cmd_rx, ev_tx).await },
            );
        srv_w.write_all(b"RFB 003.008\n").await.unwrap();
        let mut ver = [0u8; 12];
        srv_r.read_exact(&mut ver).await.unwrap();
        srv_w.write_all(&[1, SEC_NONE]).await.unwrap();
        assert_eq!(srv_r.read_u8().await.unwrap(), SEC_NONE);
        srv_w.write_all(&0u32.to_be_bytes()).await.unwrap();
        assert_eq!(srv_r.read_u8().await.unwrap(), 1, "shared flag");
        srv_w.write_all(&init_w.to_be_bytes()).await.unwrap();
        srv_w.write_all(&init_h.to_be_bytes()).await.unwrap();
        srv_w
            .write_all(&[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0])
            .await
            .unwrap();
        srv_w.write_all(&4u32.to_be_bytes()).await.unwrap();
        srv_w.write_all(b"Mock").await.unwrap();
        let encs = read_vnc_setup(&mut srv_r).await;
        assert_eq!(encs, quality.encodings());
        loop {
            let ev = ev_rx.recv().await.expect("events");
            if matches!(ev, RemoteDesktopEvent::Connected { .. }) {
                break;
            }
        }
        MockVnc {
            srv_r,
            srv_w,
            fb,
            cmd_tx,
            ev_rx,
            cli,
        }
    }

    async fn start_mock_vnc() -> MockVnc {
        start_mock_vnc_with(8, 8, VncQuality::High).await
    }

    impl MockVnc {
        async fn read_request(&mut self) -> [u8; 10] {
            let mut msg = [0u8; 10];
            // A hang would be silent under paused time: bound it (virtual) time. If the session
            // ends instead, say how.
            tokio::select! {
                read = tokio::time::timeout(
                    Duration::from_secs(300),
                    self.srv_r.read_exact(&mut msg),
                ) => {
                    read.expect("the client sent the expected request").unwrap();
                }
                ended = &mut self.cli => panic!("the session ended: {ended:?}"),
            }
            msg
        }
        /// A FramebufferUpdate with one raw 1x1 rectangle at (0,0).
        async fn send_one_pixel_update(&mut self) {
            let mut u = vec![SRV_FB_UPDATE, 0, 0, 1];
            u.extend_from_slice(&[0, 0, 0, 0, 0, 1, 0, 1]);
            u.extend_from_slice(&ENC_RAW.to_be_bytes());
            u.extend_from_slice(&[1, 2, 3, 255]);
            self.srv_w.write_all(&u).await.unwrap();
        }

        async fn disconnect(self) -> Result<(), RemoteDesktopError> {
            let _ = self.cmd_tx.send(RemoteDesktopCommand::Disconnect).await;
            tokio::time::timeout(Duration::from_secs(5), self.cli)
                .await
                .expect("the session ends")
                .unwrap()
        }
    }

    const FULL_REQUEST: [u8; 10] = [MSG_FB_UPDATE_REQUEST, 1, 0, 0, 0, 0, 0, 8, 0, 8];
    const PROBE_REQUEST: [u8; 10] = [MSG_FB_UPDATE_REQUEST, 0, 0, 0, 0, 0, 0, 1, 0, 1];

    /// A1f-5: a server that goes quiet gets one one-pixel question after twenty seconds and, when
    /// nothing at all comes back, the tab ends after sixty with "connection lost".
    #[tokio::test(start_paused = true)]
    async fn a_dead_vnc_link_is_probed_then_reported_as_lost() {
        let mut m = start_mock_vnc().await;
        let start = tokio::time::Instant::now();
        assert_eq!(m.read_request().await, PROBE_REQUEST);
        assert_eq!(start.elapsed(), liveness::PROBE_AFTER);
        let res = tokio::time::timeout(Duration::from_secs(300), &mut m.cli)
            .await
            .expect("the session ends by itself")
            .unwrap();
        let err = res.unwrap_err();
        assert_eq!(start.elapsed(), liveness::DEAD_AFTER);
        assert!(matches!(
            DisconnectReason::from(&err),
            DisconnectReason::ConnectionLost(_)
        ));
    }

    /// A1f-5: a quiet desktop is not a dead one. Each answer to the probe restarts the count, so
    /// the session lives for as long as the server answers.
    #[tokio::test(start_paused = true)]
    async fn a_quiet_vnc_server_that_answers_stays_connected() {
        let mut m = start_mock_vnc().await;
        let start = tokio::time::Instant::now();
        for round in 1..=6u32 {
            assert_eq!(m.read_request().await, PROBE_REQUEST, "round {round}");
            m.send_one_pixel_update().await;
            // The normal request for the next change follows each update.
            assert_eq!(m.read_request().await, FULL_REQUEST, "round {round}");
        }
        assert_eq!(start.elapsed(), liveness::PROBE_AFTER * 6);
        assert!(start.elapsed() >= liveness::DEAD_AFTER * 2);
        assert!(m.disconnect().await.is_ok());
    }

    /// A1f-5: any byte counts, so a link that is slow but alive is not dropped: one message that
    /// arrives in pieces forty seconds apart (more than a minute in all) is read whole.
    #[tokio::test(start_paused = true)]
    async fn a_slow_vnc_update_is_not_dropped() {
        let mut m = start_mock_vnc().await;
        let mut update = vec![SRV_FB_UPDATE, 0, 0, 1];
        update.extend_from_slice(&[0, 0, 0, 0, 0, 2, 0, 2]);
        update.extend_from_slice(&ENC_RAW.to_be_bytes());
        update.extend_from_slice(&[9; 16]);
        let start = tokio::time::Instant::now();
        for piece in update.chunks(10) {
            tokio::time::sleep(Duration::from_secs(40)).await;
            m.srv_w.write_all(piece).await.unwrap();
        }
        assert!(start.elapsed() > liveness::DEAD_AFTER * 2);
        tokio::time::sleep(Duration::from_secs(1)).await; // let the session finish the update
        let mut got_frame = false;
        while let Ok(ev) = m.ev_rx.try_recv() {
            got_frame |= matches!(ev, RemoteDesktopEvent::FrameUpdated { .. });
        }
        assert!(got_frame, "the whole update was applied");
        assert!(m.disconnect().await.is_ok(), "and the session is still up");
    }

    /// A1b-1: the box that makes a VNC bookmark demand TLS says so in its name, and the refusal
    /// text names the box by that same label.
    #[test]
    fn the_vnc_tls_box_says_it_requires_tls_and_the_refusal_names_it() {
        assert!(super::super::VNC_TLS_LABEL.contains("Require TLS"));
        assert!(super::super::VNC_TLS_LABEL.contains("self-signed"));
        let msg = tls_not_offered().to_string();
        assert!(msg.contains(super::super::VNC_TLS_LABEL), "{msg}");
    }

    #[tokio::test]
    async fn last_rect_marker_stops_update_and_rejects_unbounded_65535() {
        // 1. num_rects = 65535 with 1 Tight Fill rect + LastRect succeeds
        let mut m = start_mock_vnc().await;
        let mut upd = vec![SRV_FB_UPDATE, 0];
        upd.extend_from_slice(&u16::MAX.to_be_bytes());
        // Tight Fill 4x4 at (0,0), RGB(10, 20, 30)
        upd.extend_from_slice(&0u16.to_be_bytes());
        upd.extend_from_slice(&0u16.to_be_bytes());
        upd.extend_from_slice(&4u16.to_be_bytes());
        upd.extend_from_slice(&4u16.to_be_bytes());
        upd.extend_from_slice(&ENC_TIGHT.to_be_bytes());
        upd.extend_from_slice(&[0x80, 10, 20, 30]);
        // LastRect pseudo-rectangle
        upd.extend_from_slice(&[0; 8]);
        upd.extend_from_slice(&ENC_LAST_RECT.to_be_bytes());
        m.srv_w.write_all(&upd).await.unwrap();

        let ev = tokio::time::timeout(Duration::from_secs(2), m.ev_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(ev, RemoteDesktopEvent::FrameUpdated { .. }),
            "{ev:?}"
        );
        assert_eq!(
            m.fb.lock().unwrap().pixel_bgra(2, 2),
            Some([30, 20, 10, 255])
        );
        assert_eq!(m.read_request().await, FULL_REQUEST);
        assert!(m.disconnect().await.is_ok());

        // 2. num_rects = 65535 with MAX_VNC_RECTS + 1 data rects and NO LastRect -> Protocol error
        let m2 = start_mock_vnc().await;
        let mut bad = vec![SRV_FB_UPDATE, 0];
        bad.extend_from_slice(&u16::MAX.to_be_bytes());
        for _ in 0..=MAX_VNC_RECTS {
            // Tiny 1x1 Tight Fill so byte budget is not exceeded first
            bad.extend_from_slice(&0u16.to_be_bytes());
            bad.extend_from_slice(&0u16.to_be_bytes());
            bad.extend_from_slice(&1u16.to_be_bytes());
            bad.extend_from_slice(&1u16.to_be_bytes());
            bad.extend_from_slice(&ENC_TIGHT.to_be_bytes());
            bad.extend_from_slice(&[0x80, 1, 2, 3]);
        }
        // Write in a spawned task so duplex buffer doesn't back-pressure deadlock.
        let mut srv_w = m2.srv_w;
        tokio::spawn(async move {
            let _ = srv_w.write_all(&bad).await;
        });
        let err = tokio::time::timeout(Duration::from_secs(5), m2.cli)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert!(err.to_string().contains("without LastRect"), "{err}");
    }

    #[tokio::test]
    async fn extended_desktop_size_resize_liveness_echo_and_prohibited() {
        let mut m = start_mock_vnc_with(640, 480, VncQuality::High).await;

        let make_eds = |reason: u16, status: u16, w: u16, h: u16, screen_id: u32, flags: u32| {
            let mut u = vec![SRV_FB_UPDATE, 0, 0, 1];
            u.extend_from_slice(&reason.to_be_bytes());
            u.extend_from_slice(&status.to_be_bytes());
            u.extend_from_slice(&w.to_be_bytes());
            u.extend_from_slice(&h.to_be_bytes());
            u.extend_from_slice(&ENC_EXTENDED_DESKTOP_SIZE.to_be_bytes());
            u.extend_from_slice(&[1, 0, 0, 0]);
            u.extend_from_slice(&screen_id.to_be_bytes());
            u.extend_from_slice(&0u16.to_be_bytes());
            u.extend_from_slice(&0u16.to_be_bytes());
            u.extend_from_slice(&w.to_be_bytes());
            u.extend_from_slice(&h.to_be_bytes());
            u.extend_from_slice(&flags.to_be_bytes());
            u
        };

        // 1. Initial ExtendedDesktopSize at 640x480: enables dynamic resize, NO Resized event,
        // and the follow-up FramebufferUpdateRequest MUST be incremental (1), never 0!
        m.srv_w
            .write_all(&make_eds(0, 0, 640, 480, 42, 0xABCD))
            .await
            .unwrap();
        let ev = tokio::time::timeout(Duration::from_secs(2), m.ev_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ev, RemoteDesktopEvent::DynamicResizeSupported(true));
        let req = m.read_request().await;
        assert_eq!(req[0], MSG_FB_UPDATE_REQUEST);
        assert_eq!(
            req[1], 1,
            "must NOT answer ExtendedDesktopSize with incremental=0"
        );

        // Paint a pixel so we can prove an unchanged-size echo does NOT clear the framebuffer.
        {
            let mut fill = vec![SRV_FB_UPDATE, 0, 0, 1];
            fill.extend_from_slice(&0u16.to_be_bytes());
            fill.extend_from_slice(&0u16.to_be_bytes());
            fill.extend_from_slice(&2u16.to_be_bytes());
            fill.extend_from_slice(&2u16.to_be_bytes());
            fill.extend_from_slice(&ENC_TIGHT.to_be_bytes());
            fill.extend_from_slice(&[0x80, 11, 22, 33]);
            m.srv_w.write_all(&fill).await.unwrap();
            let _ = m.ev_rx.recv().await.unwrap();
            let _ = m.read_request().await;
            assert_eq!(
                m.fb.lock().unwrap().pixel_bgra(0, 0),
                Some([33, 22, 11, 255])
            );
        }

        // 2. Echo at 640x480 (like after a liveness probe): must NOT clear fb or emit Resized.
        m.srv_w
            .write_all(&make_eds(0, 0, 640, 480, 42, 0xABCD))
            .await
            .unwrap();
        let req = m.read_request().await;
        assert_eq!(req[1], 1);
        assert_eq!(
            m.fb.lock().unwrap().pixel_bgra(0, 0),
            Some([33, 22, 11, 255])
        );
        assert!(
            m.ev_rx.try_recv().is_err(),
            "no Resized event on unchanged size"
        );

        // 3. RequestResize(1024, 600, id=7) -> SetDesktopSize preserving id=42, flags=0xABCD
        m.cmd_tx
            .send(RemoteDesktopCommand::RequestResize {
                width: 1024,
                height: 600,
                id: 7,
            })
            .await
            .unwrap();
        let mut sds = [0u8; 24];
        m.srv_r.read_exact(&mut sds).await.unwrap();
        assert_eq!(sds[0], desktop_size::MSG_SET_DESKTOP_SIZE);
        assert_eq!(&sds[2..4], &1024u16.to_be_bytes());
        assert_eq!(&sds[4..6], &600u16.to_be_bytes());
        assert_eq!(&sds[8..12], &42u32.to_be_bytes());
        assert_eq!(&sds[20..24], &0xABCDu32.to_be_bytes());
        assert_eq!(
            m.ev_rx.recv().await.unwrap(),
            RemoteDesktopEvent::ResizeOutcome(ResizeOutcome {
                id: 7,
                asked: (1024, 600),
                result: ResizeResult::Sent { size: (1024, 600) },
            })
        );

        // Server accepts resize
        m.srv_w
            .write_all(&make_eds(1, 0, 1024, 600, 42, 0xABCD))
            .await
            .unwrap();
        assert_eq!(
            m.ev_rx.recv().await.unwrap(),
            RemoteDesktopEvent::Resized {
                width: 1024,
                height: 600,
            }
        );
        let req = m.read_request().await;
        assert_eq!(req[1], 1, "incremental request after ExtendedDesktopSize");
        assert_eq!(&req[6..8], &1024u16.to_be_bytes());
        assert_eq!(&req[8..10], &600u16.to_be_bytes());

        // 4. RequestResize(800, 600, id=8) -> server replies status 1 (prohibited)
        m.cmd_tx
            .send(RemoteDesktopCommand::RequestResize {
                width: 800,
                height: 600,
                id: 8,
            })
            .await
            .unwrap();
        m.srv_r.read_exact(&mut sds).await.unwrap();
        let _ = m.ev_rx.recv().await.unwrap(); // Sent
        // Prohibited reply with bogus 0x0 dims and 0 screens
        let mut prohib = vec![SRV_FB_UPDATE, 0, 0, 1];
        prohib.extend_from_slice(&1u16.to_be_bytes()); // reason 1
        prohib.extend_from_slice(&1u16.to_be_bytes()); // status 1 prohibited
        prohib.extend_from_slice(&0u16.to_be_bytes()); // undefined w
        prohib.extend_from_slice(&0u16.to_be_bytes()); // undefined h
        prohib.extend_from_slice(&ENC_EXTENDED_DESKTOP_SIZE.to_be_bytes());
        prohib.extend_from_slice(&[0, 0, 0, 0]);
        m.srv_w.write_all(&prohib).await.unwrap();

        assert_eq!(
            m.ev_rx.recv().await.unwrap(),
            RemoteDesktopEvent::DynamicResizeSupported(false)
        );
        assert_eq!(
            m.ev_rx.recv().await.unwrap(),
            RemoteDesktopEvent::ResizeOutcome(ResizeOutcome {
                id: 8,
                asked: (800, 600),
                result: ResizeResult::Unsupported,
            })
        );
        assert!(m.disconnect().await.is_ok());
    }

    #[tokio::test]
    async fn mid_session_set_vnc_quality_sends_encodings_and_preserves_zrle_stream() {
        let mut m = start_mock_vnc_with(16, 16, VncQuality::High).await;
        let mut zrle_comp = Compress::new(Compression::default(), true);
        let mut send_zrle_solid = |b: u8, g: u8, r: u8| {
            let before = zrle_comp.total_out() as usize;
            let mut z = vec![0u8; 64];
            zrle_comp
                .compress(&[1, b, g, r], &mut z, FlushCompress::Sync)
                .unwrap();
            z.truncate(zrle_comp.total_out() as usize - before);
            let mut upd = vec![SRV_FB_UPDATE, 0, 0, 1];
            upd.extend_from_slice(&0u16.to_be_bytes());
            upd.extend_from_slice(&0u16.to_be_bytes());
            upd.extend_from_slice(&16u16.to_be_bytes());
            upd.extend_from_slice(&16u16.to_be_bytes());
            upd.extend_from_slice(&ENC_ZRLE.to_be_bytes());
            upd.extend_from_slice(&(z.len() as u32).to_be_bytes());
            upd.extend_from_slice(&z);
            upd
        };

        // First ZRLE update before quality switch
        m.srv_w.write_all(&send_zrle_solid(1, 2, 3)).await.unwrap();
        let _ = m.ev_rx.recv().await.unwrap();
        let _ = m.read_request().await;
        assert_eq!(m.fb.lock().unwrap().pixel_bgra(5, 5), Some([1, 2, 3, 255]));

        // Switch quality mid-session to Lossless -> sends SetEncodings + non-incremental update request
        m.cmd_tx
            .send(RemoteDesktopCommand::SetVncQuality(VncQuality::Lossless))
            .await
            .unwrap();
        let encs = read_set_encodings_msg(&mut m.srv_r).await;
        assert_eq!(encs, VncQuality::Lossless.encodings());
        let req = m.read_request().await;
        assert_eq!(req[0], MSG_FB_UPDATE_REQUEST);
        assert_eq!(req[1], 0, "non-incremental full refresh on quality switch");
        assert_eq!(&req[6..8], &16u16.to_be_bytes());
        assert_eq!(&req[8..10], &16u16.to_be_bytes());

        // Second ZRLE update on the SAME persistent zlib stream must succeed (NOT reset by SetEncodings)!
        m.srv_w
            .write_all(&send_zrle_solid(40, 50, 60))
            .await
            .unwrap();
        let _ = m.ev_rx.recv().await.unwrap();
        let _ = m.read_request().await;
        assert_eq!(
            m.fb.lock().unwrap().pixel_bgra(5, 5),
            Some([40, 50, 60, 255])
        );
        assert!(m.disconnect().await.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn unanswered_set_desktop_size_expires_after_answer_wait() {
        let mut m = start_mock_vnc_with(640, 480, VncQuality::High).await;
        let mut eds = vec![SRV_FB_UPDATE, 0, 0, 1];
        eds.extend_from_slice(&0u16.to_be_bytes());
        eds.extend_from_slice(&0u16.to_be_bytes());
        eds.extend_from_slice(&640u16.to_be_bytes());
        eds.extend_from_slice(&480u16.to_be_bytes());
        eds.extend_from_slice(&ENC_EXTENDED_DESKTOP_SIZE.to_be_bytes());
        eds.extend_from_slice(&[1, 0, 0, 0]);
        eds.extend_from_slice(&1u32.to_be_bytes());
        eds.extend_from_slice(&0u16.to_be_bytes());
        eds.extend_from_slice(&0u16.to_be_bytes());
        eds.extend_from_slice(&640u16.to_be_bytes());
        eds.extend_from_slice(&480u16.to_be_bytes());
        eds.extend_from_slice(&0u32.to_be_bytes());
        m.srv_w.write_all(&eds).await.unwrap();
        assert_eq!(
            m.ev_rx.recv().await.unwrap(),
            RemoteDesktopEvent::DynamicResizeSupported(true)
        );
        let _ = m.read_request().await;

        m.cmd_tx
            .send(RemoteDesktopCommand::RequestResize {
                width: 800,
                height: 600,
                id: 99,
            })
            .await
            .unwrap();
        let mut sds = [0u8; 24];
        m.srv_r.read_exact(&mut sds).await.unwrap();
        assert_eq!(
            m.ev_rx.recv().await.unwrap(),
            RemoteDesktopEvent::ResizeOutcome(ResizeOutcome {
                id: 99,
                asked: (800, 600),
                result: ResizeResult::Sent { size: (800, 600) },
            })
        );

        // Server never answers: expires after RESIZE_ANSWER_WAIT (10 s)
        let ev = tokio::time::timeout(Duration::from_secs(15), m.ev_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            ev,
            RemoteDesktopEvent::ResizeOutcome(ResizeOutcome {
                id: 99,
                asked: (800, 600),
                result: ResizeResult::NoAnswer { size: (800, 600) },
            })
        );
        assert!(m.disconnect().await.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn shrinking_extended_desktop_size_clears_earlier_dirty_rect() {
        let mut m = start_mock_vnc_with(16, 16, VncQuality::Lossless).await;
        // Single update: Raw rect at (10, 10, 4, 4) followed by ExtendedDesktopSize shrinking to 8x8.
        let mut upd = vec![SRV_FB_UPDATE, 0, 0, 2];
        // Rect 1: Raw 4x4 at (10, 10)
        upd.extend_from_slice(&10u16.to_be_bytes());
        upd.extend_from_slice(&10u16.to_be_bytes());
        upd.extend_from_slice(&4u16.to_be_bytes());
        upd.extend_from_slice(&4u16.to_be_bytes());
        upd.extend_from_slice(&ENC_RAW.to_be_bytes());
        upd.extend_from_slice(&[0xAA; 4 * 4 * 4]);
        // Rect 2: ExtendedDesktopSize shrinking to 8x8 (1 screen)
        upd.extend_from_slice(&0u16.to_be_bytes());
        upd.extend_from_slice(&0u16.to_be_bytes());
        upd.extend_from_slice(&8u16.to_be_bytes());
        upd.extend_from_slice(&8u16.to_be_bytes());
        upd.extend_from_slice(&ENC_EXTENDED_DESKTOP_SIZE.to_be_bytes());
        upd.extend_from_slice(&[1, 0, 0, 0]);
        upd.extend_from_slice(&1u32.to_be_bytes());
        upd.extend_from_slice(&0u16.to_be_bytes());
        upd.extend_from_slice(&0u16.to_be_bytes());
        upd.extend_from_slice(&8u16.to_be_bytes());
        upd.extend_from_slice(&8u16.to_be_bytes());
        upd.extend_from_slice(&0u32.to_be_bytes());
        m.srv_w.write_all(&upd).await.unwrap();

        assert_eq!(
            m.ev_rx.recv().await.unwrap(),
            RemoteDesktopEvent::DynamicResizeSupported(true)
        );
        assert_eq!(
            m.ev_rx.recv().await.unwrap(),
            RemoteDesktopEvent::Resized {
                width: 8,
                height: 8
            }
        );
        let req = m.read_request().await;
        assert_eq!(req[1], 1, "ExtendedDesktopSize must keep incremental=1");
        // No out-of-bounds FrameUpdated should follow Resized.
        assert!(
            m.ev_rx.try_recv().is_err(),
            "stale dirty rect must be cleared on shrinking ExtendedDesktopSize"
        );
        assert!(m.disconnect().await.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn set_view_only_cancels_in_flight_resize_timer() {
        let mut m = start_mock_vnc_with(640, 480, VncQuality::High).await;
        let mut eds = vec![SRV_FB_UPDATE, 0, 0, 1];
        eds.extend_from_slice(&0u16.to_be_bytes());
        eds.extend_from_slice(&0u16.to_be_bytes());
        eds.extend_from_slice(&640u16.to_be_bytes());
        eds.extend_from_slice(&480u16.to_be_bytes());
        eds.extend_from_slice(&ENC_EXTENDED_DESKTOP_SIZE.to_be_bytes());
        eds.extend_from_slice(&[1, 0, 0, 0]);
        eds.extend_from_slice(&1u32.to_be_bytes());
        eds.extend_from_slice(&0u16.to_be_bytes());
        eds.extend_from_slice(&0u16.to_be_bytes());
        eds.extend_from_slice(&640u16.to_be_bytes());
        eds.extend_from_slice(&480u16.to_be_bytes());
        eds.extend_from_slice(&0u32.to_be_bytes());
        m.srv_w.write_all(&eds).await.unwrap();
        assert_eq!(
            m.ev_rx.recv().await.unwrap(),
            RemoteDesktopEvent::DynamicResizeSupported(true)
        );
        let _ = m.read_request().await;

        m.cmd_tx
            .send(RemoteDesktopCommand::RequestResize {
                width: 800,
                height: 600,
                id: 7,
            })
            .await
            .unwrap();
        let mut sds = [0u8; 24];
        m.srv_r.read_exact(&mut sds).await.unwrap();
        assert_eq!(
            m.ev_rx.recv().await.unwrap(),
            RemoteDesktopEvent::ResizeOutcome(ResizeOutcome {
                id: 7,
                asked: (800, 600),
                result: ResizeResult::Sent { size: (800, 600) },
            })
        );

        // Turn view-only on directly without CancelResize; 12 s later no NoAnswer fires.
        m.cmd_tx
            .send(RemoteDesktopCommand::SetViewOnly(true))
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(12), m.ev_rx.recv())
                .await
                .is_err(),
            "SetViewOnly(true) must clear in_flight resize timer"
        );
        assert!(m.disconnect().await.is_ok());
    }
}
