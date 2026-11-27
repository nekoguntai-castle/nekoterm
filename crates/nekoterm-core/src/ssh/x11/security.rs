//! A restricted ("untrusted") authorization from the local X server, with the X SECURITY
//! extension spoken directly: the same request `xauth generate :N . untrusted timeout T` makes,
//! without `xauth` and without an X library.
//!
//! What the server enforces for a client that connects with the generated cookie: it cannot read
//! or change windows it did not create, cannot capture the screen or the keyboard and cannot
//! inject input through XTEST or `SendEvent`-style requests. The cookie stops working after the
//! timeout.
//!
//! The exchange (all little endian): connection setup with the user's real cookie;
//! `QueryExtension("SECURITY")`; `SecurityGenerateAuthorization` (minor opcode 1) with
//! `MIT-MAGIC-COOKIE-1`, no data, value mask `Timeout | TrustLevel`; the reply carries the new
//! cookie. The server revokes the authorization when the connection that made it closes (the
//! caller therefore keeps `s` open for as long as the cookie is to be used).

use super::setup;
use std::fmt;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use zeroize::Zeroizing;

const OP_QUERY_EXTENSION: u8 = 98;
const MINOR_GENERATE: u8 = 1;
const MASK_TIMEOUT: u32 = 1 << 0;
const MASK_TRUST_LEVEL: u32 = 1 << 1;
const TRUST_UNTRUSTED: u32 = 1;
/// Replies and setup data from the local server are read up to this size.
const MAX_REPLY: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SecurityError {
    /// The server turned the connection down (the reason is its text, sanitised).
    Refused(String),
    /// The server has no SECURITY extension (Xwayland, XQuartz and some X servers for Windows
    /// do not).
    NoExtension,
    /// The server answered the request with an X error (code number).
    Rejected(u8),
    Protocol(&'static str),
    Io(String),
}

impl fmt::Display for SecurityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SecurityError::Refused(r) => write!(f, "the X server refused the connection: {r}"),
            SecurityError::NoExtension => f.write_str("the X server has no SECURITY extension"),
            SecurityError::Rejected(c) => write!(
                f,
                "the X server rejected the authorization request (error {c})"
            ),
            SecurityError::Protocol(m) => write!(f, "unexpected X server reply: {m}"),
            SecurityError::Io(m) => write!(f, "I/O error talking to the X server: {m}"),
        }
    }
}

impl From<std::io::Error> for SecurityError {
    fn from(e: std::io::Error) -> Self {
        SecurityError::Io(e.to_string())
    }
}

fn pad4(n: usize) -> usize {
    (n + 3) & !3
}

/// The setup reply: `Ok(())` on success, the server's reason otherwise.
async fn read_setup_reply<S: AsyncRead + Unpin>(s: &mut S) -> Result<(), SecurityError> {
    let mut head = [0u8; 8];
    s.read_exact(&mut head).await?;
    let extra = usize::from(u16::from_le_bytes([head[6], head[7]])) * 4;
    if extra > MAX_REPLY {
        return Err(SecurityError::Protocol("setup reply too large"));
    }
    let mut body = vec![0u8; extra];
    s.read_exact(&mut body).await?;
    match head[0] {
        1 => Ok(()),
        0 => {
            let n = usize::from(head[1]).min(body.len());
            let text = String::from_utf8_lossy(&body[..n]);
            Err(SecurityError::Refused(
                crate::ssh::Untrusted::line(&text, 200).as_str().to_string(),
            ))
        }
        // 2 asks for further authentication steps, which no cookie-based server does.
        _ => Err(SecurityError::Protocol(
            "server wants further authentication",
        )),
    }
}

/// Read until the reply (or error) for request number `seq`; events are skipped. Returns the
/// 32 byte header and the extra data that follows it.
async fn read_reply<S: AsyncRead + Unpin>(
    s: &mut S,
    seq: u16,
) -> Result<([u8; 32], Zeroizing<Vec<u8>>), SecurityError> {
    loop {
        let mut head = [0u8; 32];
        s.read_exact(&mut head).await?;
        match head[0] {
            0 => {
                if u16::from_le_bytes([head[2], head[3]]) == seq {
                    return Err(SecurityError::Rejected(head[1]));
                }
            }
            1 => {
                let words = u32::from_le_bytes([head[4], head[5], head[6], head[7]]) as usize;
                let len = words
                    .checked_mul(4)
                    .filter(|l| *l <= MAX_REPLY)
                    .ok_or(SecurityError::Protocol("reply too large"))?;
                let mut extra = Zeroizing::new(vec![0u8; len]);
                s.read_exact(&mut extra).await?;
                if u16::from_le_bytes([head[2], head[3]]) == seq {
                    return Ok((head, extra));
                }
            }
            // An event (32 bytes, nothing more to read, except GenericEvent which we never select).
            _ => {}
        }
    }
}

/// Generate an untrusted authorization valid for `timeout_secs` (0: no expiry) over `s`, a
/// fresh connection to the local server. `real` is the user's own cookie, when the server wants
/// one. Returns the new cookie.
pub(crate) async fn generate_untrusted<S>(
    s: &mut S,
    real: Option<&[u8]>,
    timeout_secs: u32,
) -> Result<Zeroizing<Vec<u8>>, SecurityError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let hello = match real {
        Some(c) => setup::build_new(setup::COOKIE_PROTOCOL, c),
        None => setup::build_new(b"", b""),
    };
    s.write_all(&hello).await?;
    drop(hello);
    read_setup_reply(s).await?;

    // QueryExtension (request 1).
    const NAME: &[u8] = b"SECURITY";
    let mut q = vec![OP_QUERY_EXTENSION, 0];
    q.extend_from_slice(&((2 + pad4(NAME.len()) / 4) as u16).to_le_bytes());
    q.extend_from_slice(&(NAME.len() as u16).to_le_bytes());
    q.extend_from_slice(&[0, 0]);
    q.extend_from_slice(NAME);
    q.resize(8 + pad4(NAME.len()), 0);
    s.write_all(&q).await?;
    let (reply, _) = read_reply(s, 1).await?;
    if reply[8] == 0 {
        return Err(SecurityError::NoExtension);
    }
    let major = reply[9];

    // SecurityGenerateAuthorization (request 2).
    let proto = setup::COOKIE_PROTOCOL;
    let body_len = 12 + pad4(proto.len()) + 8;
    let mut g = vec![major, MINOR_GENERATE];
    g.extend_from_slice(&((body_len / 4) as u16).to_le_bytes());
    g.extend_from_slice(&(proto.len() as u16).to_le_bytes());
    g.extend_from_slice(&0u16.to_le_bytes());
    g.extend_from_slice(&(MASK_TIMEOUT | MASK_TRUST_LEVEL).to_le_bytes());
    g.extend_from_slice(proto);
    g.resize(12 + pad4(proto.len()), 0);
    // Values, in mask-bit order: timeout, trust level (each a 4 byte slot).
    g.extend_from_slice(&timeout_secs.to_le_bytes());
    g.extend_from_slice(&TRUST_UNTRUSTED.to_le_bytes());
    s.write_all(&g).await?;
    let (reply, extra) = read_reply(s, 2).await?;
    let n = usize::from(u16::from_le_bytes([reply[12], reply[13]]));
    if n == 0 || n > extra.len() {
        return Err(SecurityError::Protocol("authorization data missing"));
    }
    Ok(Zeroizing::new(extra[..n].to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::duplex;

    /// A scripted server: accepts the setup, answers QueryExtension and Generate.
    async fn server(mut s: tokio::io::DuplexStream, present: bool, error: bool) {
        let mut hdr = [0u8; 12];
        s.read_exact(&mut hdr).await.expect("setup");
        let n = usize::from(u16::from_le_bytes([hdr[6], hdr[7]]));
        let d = usize::from(u16::from_le_bytes([hdr[8], hdr[9]]));
        let mut rest = vec![0u8; pad4(n) + pad4(d)];
        s.read_exact(&mut rest).await.expect("auth");
        // Success, 1 word of additional data.
        s.write_all(&[1, 0, 11, 0, 0, 0, 1, 0, 0, 0, 0, 0])
            .await
            .expect("w");
        // Request 1.
        let mut q = [0u8; 16];
        s.read_exact(&mut q).await.expect("q");
        assert_eq!(q[0], OP_QUERY_EXTENSION);
        assert_eq!(&q[8..16], b"SECURITY");
        let mut r = [0u8; 32];
        r[0] = 1;
        r[2] = 1;
        r[8] = u8::from(present);
        r[9] = 140;
        // An event ahead of the reply must be skipped.
        let mut ev = [0u8; 32];
        ev[0] = 12;
        s.write_all(&ev).await.expect("w");
        s.write_all(&r).await.expect("w");
        if !present {
            return;
        }
        let mut g = vec![0u8; 4];
        s.read_exact(&mut g).await.expect("g");
        assert_eq!((g[0], g[1]), (140, MINOR_GENERATE));
        let words = usize::from(u16::from_le_bytes([g[2], g[3]]));
        let mut rest = vec![0u8; words * 4 - 4];
        s.read_exact(&mut rest).await.expect("g2");
        // mask, then name, then values.
        assert_eq!(
            u32::from_le_bytes([rest[4], rest[5], rest[6], rest[7]]),
            MASK_TIMEOUT | MASK_TRUST_LEVEL
        );
        let vals = &rest[rest.len() - 8..];
        assert_eq!(
            u32::from_le_bytes([vals[0], vals[1], vals[2], vals[3]]),
            1200
        );
        assert_eq!(u32::from_le_bytes([vals[4], vals[5], vals[6], vals[7]]), 1);
        let mut rep = [0u8; 32];
        if error {
            rep[0] = 0;
            rep[1] = 2; // BadValue
            rep[2] = 2;
            s.write_all(&rep).await.expect("w");
        } else {
            rep[0] = 1;
            rep[2] = 2;
            rep[4] = 1; // one word of extra data
            rep[8..12].copy_from_slice(&77u32.to_le_bytes());
            rep[12] = 4; // 4 bytes of cookie
            s.write_all(&rep).await.expect("w");
            s.write_all(&[9, 8, 7, 6]).await.expect("w");
        }
    }

    #[tokio::test]
    async fn generates_a_cookie() {
        let (mut c, s) = duplex(4096);
        let t = tokio::spawn(server(s, true, false));
        let got = generate_untrusted(&mut c, Some(&[5; 16]), 1200)
            .await
            .expect("cookie");
        assert_eq!(&got[..], &[9, 8, 7, 6]);
        t.await.expect("server");
    }

    #[tokio::test]
    async fn missing_extension_and_server_errors_are_distinct() {
        let (mut c, s) = duplex(4096);
        let t = tokio::spawn(server(s, false, false));
        assert_eq!(
            generate_untrusted(&mut c, None, 1200).await.err(),
            Some(SecurityError::NoExtension)
        );
        t.await.expect("server");
        let (mut c, s) = duplex(4096);
        let t = tokio::spawn(server(s, true, true));
        assert_eq!(
            generate_untrusted(&mut c, None, 1200).await.err(),
            Some(SecurityError::Rejected(2))
        );
        t.await.expect("server");
    }

    #[tokio::test]
    async fn refusal_text_is_sanitised_and_truncation_is_an_error() {
        let (mut c, mut s) = duplex(4096);
        let t = tokio::spawn(async move {
            let mut buf = [0u8; 12];
            s.read_exact(&mut buf).await.expect("r");
            // Failed, reason "no\x1b[31m" (6 bytes), padded to 8 = 2 words.
            let mut m = vec![0, 6, 11, 0, 0, 0, 2, 0];
            m.extend_from_slice(b"no\x1b[31m\0\0");
            s.write_all(&m).await.expect("w");
        });
        match generate_untrusted(&mut c, None, 1).await {
            Err(SecurityError::Refused(r)) => assert!(!r.contains('\u{1b}'), "{r:?}"),
            other => panic!("{other:?}"),
        }
        t.await.expect("t");
        let (mut c, s) = duplex(64);
        drop(s);
        assert!(matches!(
            generate_untrusted(&mut c, None, 1).await,
            Err(SecurityError::Io(_))
        ));
    }
}
