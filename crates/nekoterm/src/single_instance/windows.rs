//! Hand-over channel on Windows: a loopback TCP port.
//!
//! The standard library has no named pipes, and a Unix socket is not what Windows programs use,
//! so the running instance listens on `127.0.0.1` on a port the system picks and writes
//! `<port> <token>` to `nekoterm.handoff` in the data folder (a folder under the user's profile,
//! which other users cannot read).
//!
//! Any program can open a port, so the file alone is not enough to trust whatever answers on it:
//! a later launch first sends a random nonce and expects `HMAC(token, nonce)` back (proof that
//! the listener read the file's token), and only then sends the request carrying the token. The
//! token itself is never sent to an unverified listener. The file is written to a temporary name
//! and renamed over `nekoterm.handoff` (a reader never sees half of it) and removed when the
//! listener is dropped. This file is compiled for Windows and has not been run there (see
//! `docs/windows-arm64.md`).

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub struct Listener {
    inner: TcpListener,
    token: String,
    file: PathBuf,
}

pub type Conn = TcpStream;

const FILE: &str = "nekoterm.handoff";
const CHALLENGE_TIMEOUT: Duration = Duration::from_secs(2);

/// 128 random bits as hex, from the operating system's seed of the hasher.
fn random_token() -> String {
    let mut s = String::new();
    for _ in 0..2 {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(std::process::id().into());
        s.push_str(&format!("{:016x}", h.finish()));
    }
    s
}

pub fn listen(data_dir: &Path) -> io::Result<(Listener, String)> {
    let inner = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))?;
    let port = inner.local_addr()?.port();
    let token = random_token();
    let file = data_dir.join(FILE);
    let tmp = data_dir.join(format!("{FILE}.tmp"));
    std::fs::write(&tmp, format!("{port} {token}\n"))?;
    // Replaces an older file in one step.
    std::fs::rename(&tmp, &file)?;
    Ok((
        Listener {
            inner,
            token: token.clone(),
            file,
        },
        token,
    ))
}

impl Listener {
    /// Accept a connection and answer its challenge. A client that does not send a nonce, or
    /// stalls, is dropped (an error; the caller goes on listening).
    pub fn accept(&self) -> io::Result<Conn> {
        let (mut c, _) = self.inner.accept()?;
        c.set_read_timeout(Some(CHALLENGE_TIMEOUT))?;
        c.set_write_timeout(Some(CHALLENGE_TIMEOUT))?;
        let mut line = String::new();
        BufReader::new((&c).take(256)).read_line(&mut line)?;
        let nonce = line.trim();
        if nonce.is_empty() {
            return Err(io::Error::other("no challenge"));
        }
        writeln!(c, "{}", super::challenge_response(&self.token, nonce))?;
        Ok(c)
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.file);
    }
}

fn address(data_dir: &Path) -> io::Result<(u16, String)> {
    let text = std::fs::read_to_string(data_dir.join(FILE))?;
    let mut it = text.split_whitespace();
    let port: u16 = it
        .next()
        .and_then(|p| p.parse().ok())
        .ok_or_else(|| io::Error::other("bad hand-over file"))?;
    let token = it
        .next()
        .ok_or_else(|| io::Error::other("bad hand-over file"))?
        .to_string();
    Ok((port, token))
}

pub fn connect(data_dir: &Path) -> io::Result<(Conn, String)> {
    let (port, token) = address(data_dir)?;
    let mut c = TcpStream::connect_timeout(
        &SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
        Duration::from_secs(1),
    )?;
    c.set_read_timeout(Some(CHALLENGE_TIMEOUT))?;
    c.set_write_timeout(Some(CHALLENGE_TIMEOUT))?;
    let nonce = random_token();
    writeln!(c, "{nonce}")?;
    let mut line = String::new();
    BufReader::new((&c).take(256)).read_line(&mut line)?;
    if line.trim() != super::challenge_response(&token, &nonce) {
        // Not the instance that wrote the file: the token is not sent to it.
        return Err(io::Error::other(
            "whatever listens there did not prove it is NekoTerm",
        ));
    }
    Ok((c, token))
}

/// Make a connection to our own port so a blocked `accept` returns (the listener is being shut down).
pub fn wake(data_dir: &Path) -> io::Result<()> {
    let (port, _) = address(data_dir)?;
    TcpStream::connect_timeout(
        &SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
        Duration::from_secs(1),
    )
    .map(drop)
}

pub fn set_timeouts(c: &Conn, t: Duration) -> io::Result<()> {
    c.set_read_timeout(Some(t))?;
    c.set_write_timeout(Some(t))
}
