//! Pure-Rust VNC / RFB 3.3, 3.7, and 3.8 client (RFC 6143).

use super::framebuffer::{
    DirtyRect, Framebuffer, MAX_FB_BYTES, MAX_ZLIB_COMPRESSED_BYTES, PixelFormat, ZlibDecoder,
    validate_dimensions,
};
use super::{
    DisconnectReason, MAX_CLIPBOARD_BYTES, MAX_DESKTOP_NAME_LEN, RemoteDesktopCommand,
    RemoteDesktopConfig, RemoteDesktopError, RemoteDesktopEvent, ResizeOutcome, ResizeResult,
    sanitize_clipboard, sanitize_text, send_frame_updated,
};
use des::Des;
use des::cipher::{BlockCipherEncrypt, KeyInit, array::Array};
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
const SEC_INVALID: u8 = 0;
const SEC_NONE: u8 = 1;
const SEC_VNC_AUTH: u8 = 2;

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

// Encodings (RFC 6143 §7.7)
const ENC_RAW: i32 = 0;
const ENC_COPY_RECT: i32 = 1;
const ENC_ZLIB: i32 = 6;
const ENC_DESKTOP_SIZE: i32 = -223;

// Keysyms for Ctrl+Alt+Del
const KEYSYM_CTRL_L: u32 = 0xFFE3;
const KEYSYM_ALT_L: u32 = 0xFFE9;
const KEYSYM_DELETE: u32 = 0xFFFF;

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

async fn read_u8<R: AsyncRead + Unpin>(r: &mut R) -> Result<u8, RemoteDesktopError> {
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

async fn read_exact<R: AsyncRead + Unpin>(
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
    let host = config.host.trim();
    let stream = tokio::time::timeout(
        config.connect_timeout,
        TcpStream::connect((host, config.port)),
    )
    .await
    .map_err(|_| RemoteDesktopError::TimedOut)?
    .map_err(|e| RemoteDesktopError::Connect(e.to_string()))?;
    let _ = stream.set_nodelay(true);
    let (read_half, write_half) = stream.into_split();
    run_on_stream(
        config,
        BufReader::new(read_half),
        write_half,
        fb,
        cmd_rx,
        ev_tx,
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

async fn handshake<R, W>(
    config: &mut RemoteDesktopConfig,
    reader: &mut R,
    writer: &mut W,
    fb: &Arc<Mutex<Framebuffer>>,
    active_pf: &PixelFormat,
) -> Result<(String, u16, u16), RemoteDesktopError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    // 1. ProtocolVersion handshake
    let mut ver_buf = [0u8; 12];
    read_exact(reader, &mut ver_buf).await?;
    let ver = parse_rfb_version(&ver_buf)?;
    write_all(writer, ver.wire_bytes()).await?;
    writer
        .flush()
        .await
        .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;

    // 2. Security negotiation
    let chosen_sec = match ver {
        RfbVersion::V33 => {
            let sec = read_u32_be(reader).await?;
            match sec {
                0 => {
                    let why = read_reason(reader).await?;
                    return Err(RemoteDesktopError::AuthFailed(if why.is_empty() {
                        "server rejected connection".into()
                    } else {
                        why
                    }));
                }
                1 => SEC_NONE,
                2 => SEC_VNC_AUTH,
                other => {
                    return Err(RemoteDesktopError::NegotiationFailed(format!(
                        "unsupported VNC security type {other}"
                    )));
                }
            }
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
            let has_pw = config.password.as_ref().is_some_and(|p| !p.is_empty());
            let chosen = if has_pw {
                if types.contains(&SEC_VNC_AUTH) {
                    SEC_VNC_AUTH
                } else if types.contains(&SEC_NONE) {
                    SEC_NONE
                } else {
                    SEC_INVALID
                }
            } else if types.contains(&SEC_NONE) {
                SEC_NONE
            } else if types.contains(&SEC_VNC_AUTH) {
                return Err(RemoteDesktopError::AuthRequired);
            } else {
                SEC_INVALID
            };
            if chosen == SEC_INVALID {
                return Err(RemoteDesktopError::NegotiationFailed(
                    "server requires an unsupported VNC security type".into(),
                ));
            }
            write_all(writer, &[chosen]).await?;
            writer
                .flush()
                .await
                .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;
            chosen
        }
    };

    // 3. Authentication
    if chosen_sec == SEC_VNC_AUTH {
        let password = config
            .password
            .as_ref()
            .filter(|p| !p.is_empty())
            .ok_or(RemoteDesktopError::AuthRequired)?;
        let mut challenge = [0u8; 16];
        read_exact(reader, &mut challenge).await?;
        let response = vnc_des_response(password.as_str(), &challenge);
        write_all(writer, &*response).await?;
        writer
            .flush()
            .await
            .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;
    }
    // Drop and zeroize the password immediately after authentication completes.
    drop(config.password.take());

    // SecurityResult: required for VncAuth (all versions) and for None in RFB 3.8.
    if chosen_sec == SEC_VNC_AUTH || ver == RfbVersion::V38 {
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
    writer
        .flush()
        .await
        .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;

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

    let set_enc = encode_set_encodings(&[ENC_ZLIB, ENC_COPY_RECT, ENC_RAW, ENC_DESKTOP_SIZE]);
    write_all(writer, &set_enc).await?;

    let req = encode_fb_update_request(false, 0, 0, init_w, init_h);
    write_all(writer, &req).await?;
    writer
        .flush()
        .await
        .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;

    Ok((desktop_name, init_w, init_h))
}

async fn handle_vnc_command<W: AsyncWrite + Unpin>(
    cmd: RemoteDesktopCommand,
    view_only: &mut bool,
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
            *view_only = v;
        }
        RemoteDesktopCommand::Pointer { x, y, buttons } => {
            if !*view_only {
                let pkt = encode_pointer_event(x, y, buttons);
                write_all(writer, &pkt).await?;
                writer
                    .flush()
                    .await
                    .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;
            }
        }
        RemoteDesktopCommand::Key { keysym, down, .. } => {
            if !*view_only && keysym != 0 {
                let pkt = encode_key_event(keysym, down);
                write_all(writer, &pkt).await?;
                writer
                    .flush()
                    .await
                    .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;
            }
        }
        RemoteDesktopCommand::SendCtrlAltDel => {
            if !*view_only {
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
                writer
                    .flush()
                    .await
                    .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;
            }
        }
        RemoteDesktopCommand::ClientClipboard(text) => {
            if !*view_only {
                let pkt = encode_client_cut_text(&text);
                write_all(writer, &pkt).await?;
                writer
                    .flush()
                    .await
                    .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;
            }
        }
        // VNC has no desktop resize; every request still gets its outcome.
        RemoteDesktopCommand::RequestResize { width, height, id } => {
            let _ = ev_tx
                .send(RemoteDesktopEvent::ResizeOutcome(ResizeOutcome {
                    id,
                    asked: (width, height),
                    result: ResizeResult::Unsupported,
                }))
                .await;
        }
        RemoteDesktopCommand::CancelResize | RemoteDesktopCommand::SetClipboardEnabled(_) => {}
    }
    Ok(true)
}

/// Core RFB 3.3/3.7/3.8 session driver over arbitrary async read/write halves (used by tests too).
pub async fn run_on_stream<R, W>(
    mut config: RemoteDesktopConfig,
    mut reader: R,
    mut writer: W,
    fb: Arc<Mutex<Framebuffer>>,
    mut cmd_rx: mpsc::Receiver<RemoteDesktopCommand>,
    ev_tx: mpsc::Sender<RemoteDesktopEvent>,
) -> Result<(), RemoteDesktopError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let active_pf = PixelFormat::bgra32();
    let timeout_dur = config.connect_timeout;
    let handshake_res = tokio::time::timeout(
        timeout_dur,
        handshake(&mut config, &mut reader, &mut writer, &fb, &active_pf),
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
        })
        .await;

    let mut view_only = config.view_only;
    let mut fb_w = init_w;
    let mut fb_h = init_h;
    let mut zlib = ZlibDecoder::new();
    let mut scratch = Vec::<u8>::new();
    let bpp = active_pf.bytes_per_pixel()?;

    loop {
        tokio::select! {
            cmd_opt = cmd_rx.recv() => {
                let Some(cmd) = cmd_opt else {
                    break;
                };
                if !handle_vnc_command(cmd, &mut view_only, &mut writer, &ev_tx).await? {
                    return Ok(());
                }
            }
            msg_res = read_u8(&mut reader) => {
                let msg_type = match msg_res {
                    Ok(t) => t,
                    Err(e) => return Err(e),
                };
                match msg_type {
                    SRV_FB_UPDATE => {
                        let _pad = read_u8(&mut reader).await?;
                        let num_rects = read_u16_be(&mut reader).await?;
                        if num_rects > MAX_VNC_RECTS {
                            return Err(RemoteDesktopError::Protocol(format!(
                                "VNC FramebufferUpdate rectangle count {num_rects} exceeds limit {MAX_VNC_RECTS}"
                            )));
                        }
                        let mut dirty: Option<DirtyRect> = None;
                        let mut resized = false;
                        let mut total_decoded_bytes = 0usize;

                        for _ in 0..num_rects {
                            match cmd_rx.try_recv() {
                                Ok(cmd) => {
                                    if !handle_vnc_command(cmd, &mut view_only, &mut writer, &ev_tx).await? {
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

                            match enc {
                                ENC_DESKTOP_SIZE => {
                                    {
                                        let mut guard = fb
                                            .lock()
                                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                                        guard.resize(w, h)?;
                                    }
                                    fb_w = w;
                                    fb_h = h;
                                    resized = true;
                                    dirty = Some(DirtyRect { x: 0, y: 0, width: w, height: h });
                                }
                                ENC_RAW => {
                                    let rect = {
                                        let guard = fb
                                            .lock()
                                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                                        guard.validate_rect(x, y, w, h)?
                                    };
                                    let raw_len = (w as usize) * (h as usize) * bpp;
                                    total_decoded_bytes = total_decoded_bytes
                                        .checked_add(raw_len)
                                        .filter(|&b| b <= 2 * MAX_FB_BYTES)
                                        .ok_or_else(|| {
                                            RemoteDesktopError::Protocol(
                                                "VNC FramebufferUpdate exceeds cumulative byte budget".into(),
                                            )
                                        })?;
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
                                    let rect = DirtyRect { x, y, width: w, height: h };
                                    let rect_bytes = (w as usize) * (h as usize) * bpp;
                                    total_decoded_bytes = total_decoded_bytes
                                        .checked_add(rect_bytes)
                                        .filter(|&b| b <= 2 * MAX_FB_BYTES)
                                        .ok_or_else(|| {
                                            RemoteDesktopError::Protocol(
                                                "VNC FramebufferUpdate exceeds cumulative byte budget".into(),
                                            )
                                        })?;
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
                                    total_decoded_bytes = total_decoded_bytes
                                        .checked_add(expected)
                                        .filter(|&b| b <= 2 * MAX_FB_BYTES)
                                        .ok_or_else(|| {
                                            RemoteDesktopError::Protocol(
                                                "VNC FramebufferUpdate exceeds cumulative byte budget".into(),
                                            )
                                        })?;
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
                                    let decoded = zlib.decompress_exact(&scratch[..comp_len], expected)?;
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
                                other => {
                                    return Err(RemoteDesktopError::Protocol(format!(
                                        "unsupported VNC encoding {other}"
                                    )));
                                }
                            }
                        }

                        if scratch.capacity() > SCRATCH_SHRINK_THRESHOLD {
                            scratch = Vec::with_capacity(SCRATCH_SHRINK_THRESHOLD);
                        }

                        if let Some(d) = dirty {
                            send_frame_updated(&ev_tx, d);
                        }
                        let req = encode_fb_update_request(!resized, 0, 0, fb_w, fb_h);
                        write_all(&mut writer, &req).await?;
                        writer.flush().await.map_err(|e| RemoteDesktopError::Io(e.to_string()))?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote_desktop::{RemoteDesktopProtocol, RemoteDesktopSession};
    use flate2::{Compress, Compression, FlushCompress};
    use std::time::Duration;
    use tokio::net::TcpListener;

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

            // Read SetPixelFormat (20), SetEncodings (4 + 4*4 = 20), FramebufferUpdateRequest (10)
            let mut setup = [0u8; 50];
            sock.read_exact(&mut setup).await.unwrap();
            assert_eq!(setup[0], MSG_SET_PIXEL_FORMAT);
            assert_eq!(setup[20], MSG_SET_ENCODINGS);
            assert_eq!(setup[40], MSG_FB_UPDATE_REQUEST);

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
                } => {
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
                | RemoteDesktopEvent::ResizeOutcome(_) => {}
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
        // Case 1: num_rects > MAX_VNC_RECTS (4097)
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
            let mut setup = [0u8; 50];
            srv_r.read_exact(&mut setup).await.unwrap();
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
            let mut setup = [0u8; 50];
            srv_r.read_exact(&mut setup).await.unwrap();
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
            let mut setup = [0u8; 50];
            srv_r.read_exact(&mut setup).await.unwrap();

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
            let mut setup = [0u8; 50];
            sock.read_exact(&mut setup).await.unwrap();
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
}
