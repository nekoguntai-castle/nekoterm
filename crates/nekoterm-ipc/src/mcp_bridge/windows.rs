//! Authenticated live MCP bridge transport on Windows: a loopback TCP port with an owner-only
//! DACL handoff file (`nekoterm.mcp-bridge`) and mutual HMAC-SHA256 challenge-response handshake.
//!
//! Security properties:
//! * The listener binds strictly to `127.0.0.1:0` and writes `<port> <token>\n` to a unique temp
//!   file whose DACL is restricted via `nekoterm_core::platform::restrict_file` BEFORE any bytes
//!   are written, then atomically renames it to `nekoterm.mcp-bridge`.
//! * Mutual HMAC-SHA256 handshake:
//!   1. Client -> Server: `<client_nonce>\n`
//!   2. Server -> Client: `<HMAC(token, "server" || client_nonce)> <server_nonce>\n`
//!   3. Client verifies server proof in constant time before responding (never authenticates to
//!      an unverified listener), then sends `<HMAC(token, "client" || server_nonce || client_nonce)>\n`.
//!   4. Server verifies client proof in constant time and sends `ok\n`.
//!
//! The raw token never traverses the socket.
//! `Drop` only removes `nekoterm.mcp-bridge` when its contents still match this listener's
//! `<port> <token>\n`, so a stopping listener never deletes a newer listener's handoff file.

use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub struct Listener {
    inner: TcpListener,
    token: String,
    file: PathBuf,
    expected_content: String,
    port: u16,
}

#[derive(Clone)]
pub struct Greeter {
    token: String,
}

#[derive(Clone)]
pub struct WakeTarget {
    port: u16,
}

pub type Conn = TcpStream;

const FILE: &str = "nekoterm.mcp-bridge";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(1);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_HANDSHAKE_LINE: usize = 256;
const RENAME_RETRIES: usize = 5;
const RENAME_BACKOFF: Duration = Duration::from_millis(15);

/// 128 random bits as lowercase hex from the OS CSPRNG.
fn random_token() -> io::Result<String> {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).map_err(|e| io::Error::other(format!("random source: {e}")))?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

fn is_valid_nonce(s: &str) -> bool {
    !s.is_empty() && s.len() <= 128 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Read one `\n`-terminated handshake line byte-by-byte (bounded to `max_bytes`), guaranteeing
/// zero over-read into an internal buffer before the persistent framing reader takes over.
fn read_handshake_line(r: &mut impl Read, max_bytes: usize) -> io::Result<String> {
    let mut buf = Vec::with_capacity(64);
    let mut byte = [0u8; 1];
    loop {
        match r.read(&mut byte) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "handshake closed early",
                ));
            }
            Ok(_) => {
                if byte[0] == b'\n' {
                    break;
                }
                if buf.len() >= max_bytes {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "handshake line too long",
                    ));
                }
                buf.push(byte[0]);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    String::from_utf8(buf)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "handshake line not UTF-8"))
}

fn write_private(path: &Path, text: &str) -> io::Result<()> {
    let _ = std::fs::remove_file(path);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    let done =
        nekoterm_core::platform::restrict_file(path).and_then(|()| f.write_all(text.as_bytes()));
    drop(f);
    if done.is_err() {
        let _ = std::fs::remove_file(path);
    }
    done
}

fn rename_with_retry(src: &Path, dst: &Path) -> io::Result<()> {
    for attempt in 0..RENAME_RETRIES {
        match std::fs::rename(src, dst) {
            Ok(()) => return Ok(()),
            Err(e)
                if e.kind() == io::ErrorKind::PermissionDenied && attempt + 1 < RENAME_RETRIES =>
            {
                std::thread::sleep(RENAME_BACKOFF);
            }
            Err(e) => return Err(e),
        }
    }
    std::fs::rename(src, dst)
}

pub fn listen(data_dir: &Path) -> io::Result<Listener> {
    std::fs::create_dir_all(data_dir)?;
    let inner = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))?;
    inner.set_nonblocking(true)?;
    let port = inner.local_addr()?.port();
    let token = random_token()?;
    let suffix = random_token()?;
    let file = data_dir.join(FILE);
    let tmp = data_dir.join(format!("{FILE}.{}.{suffix}.tmp", std::process::id()));
    let expected_content = format!("{port} {token}\n");
    write_private(&tmp, &expected_content)?;
    if let Err(e) = rename_with_retry(&tmp, &file) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(Listener {
        inner,
        token,
        file,
        expected_content,
        port,
    })
}

impl Listener {
    pub fn accept(&self) -> io::Result<Conn> {
        let (c, _) = self.inner.accept()?;
        c.set_nonblocking(false)?;
        Ok(c)
    }

    pub fn greeter(&self) -> Greeter {
        Greeter {
            token: self.token.clone(),
        }
    }

    pub fn wake_target(&self) -> WakeTarget {
        WakeTarget { port: self.port }
    }
}

impl Greeter {
    pub fn greet(&self, mut c: Conn) -> io::Result<Conn> {
        c.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
        c.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
        let client_nonce = read_handshake_line(&mut c, MAX_HANDSHAKE_LINE)?;
        let client_nonce = client_nonce.trim();
        if !is_valid_nonce(client_nonce) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "invalid client challenge nonce",
            ));
        }
        let server_nonce = random_token()?;
        let server_proof = super::server_challenge_response(&self.token, client_nonce);
        writeln!(c, "{server_proof} {server_nonce}")?;
        c.flush()?;

        let client_proof = read_handshake_line(&mut c, MAX_HANDSHAKE_LINE)?;
        let expected_client =
            super::client_challenge_response(&self.token, &server_nonce, client_nonce);
        if !super::constant_time_eq(client_proof.trim(), &expected_client) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "client challenge verification failed",
            ));
        }
        writeln!(c, "ok")?;
        c.flush()?;
        c.set_read_timeout(None)?;
        // Keep a bounded server-side write timeout so a client that stops reading can never
        // stall broadcasts or teardown.
        c.set_write_timeout(Some(super::SERVER_WRITE_TIMEOUT))?;
        Ok(c)
    }
}

impl WakeTarget {
    pub fn wake(&self) -> io::Result<()> {
        TcpStream::connect_timeout(
            &SocketAddr::from((Ipv4Addr::LOCALHOST, self.port)),
            CONNECT_TIMEOUT,
        )
        .map(drop)
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        if let Ok(cur) = std::fs::read_to_string(&self.file)
            && cur == self.expected_content
        {
            let _ = std::fs::remove_file(&self.file);
        }
    }
}

fn address(data_dir: &Path) -> io::Result<(u16, String)> {
    let text = std::fs::read_to_string(data_dir.join(FILE))?;
    let mut it = text.split_whitespace();
    let port: u16 = it
        .next()
        .and_then(|p| p.parse().ok())
        .ok_or_else(|| io::Error::other("bad MCP bridge handoff file"))?;
    let token = it
        .next()
        .ok_or_else(|| io::Error::other("bad MCP bridge handoff file"))?
        .to_string();
    Ok((port, token))
}

pub fn connect(data_dir: &Path) -> io::Result<Conn> {
    let (port, token) = address(data_dir)?;
    let mut c = TcpStream::connect_timeout(
        &SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
        CONNECT_TIMEOUT,
    )?;
    c.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    c.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;

    let client_nonce = random_token()?;
    writeln!(c, "{client_nonce}")?;
    c.flush()?;

    let line = read_handshake_line(&mut c, MAX_HANDSHAKE_LINE)?;
    let mut parts = line.split_whitespace();
    let Some(server_proof) = parts.next() else {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "missing server challenge proof",
        ));
    };
    let Some(server_nonce) = parts.next() else {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "missing server challenge nonce",
        ));
    };
    if parts.next().is_some() || !is_valid_nonce(server_nonce) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "malformed server challenge response",
        ));
    }
    let expected_server = super::server_challenge_response(&token, &client_nonce);
    if !super::constant_time_eq(server_proof, &expected_server) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "listener failed server challenge verification",
        ));
    }

    let client_proof = super::client_challenge_response(&token, server_nonce, &client_nonce);
    writeln!(c, "{client_proof}")?;
    c.flush()?;

    let ack = read_handshake_line(&mut c, 64)?;
    if ack.trim() != "ok" {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "listener rejected client authentication",
        ));
    }

    c.set_read_timeout(None)?;
    c.set_write_timeout(None)?;
    Ok(c)
}

/// Non-blocking check for whether the peer has closed or reset its end of the loopback connection
/// without consuming any buffered unread bytes.
///
/// Briefly switches the socket to non-blocking mode for a 1-byte `MSG_PEEK` and immediately
/// restores blocking mode. Concurrent writes on a cloned handle retry transient `WouldBlock` in
/// [`super::ClientSlot::write_msg`].
pub fn peer_closed(c: &Conn) -> bool {
    if c.set_nonblocking(true).is_err() {
        return true;
    }
    let mut b = [0u8; 1];
    let closed = match c.peek(&mut b) {
        Ok(0) => true,
        Ok(_) => false,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) =>
        {
            false
        }
        Err(_) => true,
    };
    if c.set_nonblocking(false).is_err() {
        return true;
    }
    closed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn accept_blocking(l: &Listener) -> io::Result<Conn> {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            match l.accept() {
                Ok(c) => return Ok(c),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if std::time::Instant::now() >= deadline {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "accept timeout"));
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => return Err(e),
            }
        }
    }

    #[test]
    fn handoff_file_has_owner_only_dacl_and_is_removed_on_drop() {
        let dir = tempfile::tempdir().expect("dir");
        let l = listen(dir.path()).expect("listen");
        let file_path = dir.path().join(FILE);
        assert!(file_path.exists());
        let out = std::process::Command::new("icacls")
            .arg(&file_path)
            .output()
            .expect("icacls");
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        let aces = text.matches(":(").count();
        assert!((2..=3).contains(&aces), "{text}");
        assert!(!text.contains("(I)"), "{text}");
        assert!(
            !text.contains("Everyone") && !text.contains("Users:"),
            "{text}"
        );
        drop(l);
        assert!(!file_path.exists(), "handoff file removed on drop");
    }

    #[test]
    fn dropping_old_listener_does_not_remove_newer_handoff_file() {
        let dir = tempfile::tempdir().expect("dir");
        let old = listen(dir.path()).expect("old");
        let newer = listen(dir.path()).expect("newer");
        let file_path = dir.path().join(FILE);
        drop(old);
        assert!(
            file_path.exists(),
            "old listener must not remove newer listener's handoff file"
        );
        drop(newer);
        assert!(!file_path.exists(), "newer listener removes its own file");
    }

    #[test]
    fn rejects_mismatched_server_token_without_authenticating() {
        let dir = tempfile::tempdir().expect("dir");
        let l = listen(dir.path()).expect("listen");
        let (port, _) = address(dir.path()).expect("addr");
        std::fs::write(
            dir.path().join(FILE),
            format!("{port} {}\n", "0".repeat(32)),
        )
        .expect("overwrite");
        let acceptor =
            std::thread::spawn(move || accept_blocking(&l).and_then(|c| l.greeter().greet(c)));
        let err = connect(dir.path()).expect_err("must reject wrong server token");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert!(acceptor.join().expect("join").is_err());
    }

    #[test]
    fn rejects_bad_client_proof_on_server() {
        let dir = tempfile::tempdir().expect("dir");
        let l = listen(dir.path()).expect("listen");
        let (port, _token) = address(dir.path()).expect("addr");
        let acceptor =
            std::thread::spawn(move || accept_blocking(&l).and_then(|c| l.greeter().greet(c)));

        let mut c = TcpStream::connect(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).expect("tcp");
        writeln!(c, "deadbeef0123456789abcdef01234567").expect("nonce");
        c.flush().expect("flush");
        let _server_line = read_handshake_line(&mut c, MAX_HANDSHAKE_LINE).expect("server line");
        writeln!(c, "{}", "f".repeat(64)).expect("bad client proof");
        c.flush().expect("flush");

        let server_res = acceptor.join().expect("join");
        assert!(server_res.is_err(), "server must reject bad client proof");
        assert_eq!(
            server_res.unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }
}
