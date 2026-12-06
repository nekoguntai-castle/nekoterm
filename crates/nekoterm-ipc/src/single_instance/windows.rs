//! Hand-over channel on Windows: a loopback TCP port.
//!
//! The standard library has no named pipes, and a Unix socket is not what Windows programs use,
//! so the running instance listens on `127.0.0.1` on a port the system picks and writes
//! `<port> <token>` to `nekoterm.handoff` in the data folder.
//!
//! Any program can open a port, so the file alone is not enough to trust whatever answers on it:
//! a later launch first sends a random nonce and expects `HMAC(token, nonce)` back (proof that
//! the listener read the file's token), and only then sends the request carrying the token. The
//! token itself is never sent to an unverified listener. The file is written to a temporary name
//! and renamed over `nekoterm.handoff` (a reader never sees half of it) and removed when the
//! listener is dropped. The temporary file gets the owner-only DACL (`platform::restrict_file`)
//! before the token is written into it. Run on Windows 11 ARM64: see `docs/windows-arm64.md`.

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

/// 128 random bits as hex, from the operating system's random source.
fn random_token() -> io::Result<String> {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).map_err(|e| io::Error::other(format!("random source: {e}")))?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

pub fn listen(data_dir: &Path) -> io::Result<(Listener, String)> {
    let inner = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))?;
    let port = inner.local_addr()?.port();
    let token = random_token()?;
    let file = data_dir.join(FILE);
    let tmp = data_dir.join(format!("{FILE}.tmp"));
    write_private(&tmp, &format!("{port} {token}\n"))?;
    // Replaces an older file in one step (the protected DACL travels with the file).
    if let Err(e) = std::fs::rename(&tmp, &file) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok((
        Listener {
            inner,
            token: token.clone(),
            file,
        },
        token,
    ))
}

/// Create `path` empty, give it the owner-only DACL, and only then put `text` in it, so the token
/// is never in a file other accounts can read (the data folder may inherit access for others
/// from its parent). A file that cannot be protected is removed and the error returned. Any older
/// file or link at path is removed first, so a pre-planted one is not written through. (A data
/// folder that other accounts can write to is outside what this can defend: they could replace the
/// file itself.)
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

#[derive(Clone)]
pub struct Greeter {
    token: String,
}

impl Listener {
    /// Accept a connection (nothing is read or written yet: a client that stalls must not hold
    /// up the next one).
    pub fn accept(&self) -> io::Result<Conn> {
        self.inner.accept().map(|(c, _)| c)
    }

    pub fn greeter(&self) -> Greeter {
        Greeter {
            token: self.token.clone(),
        }
    }
}

impl Greeter {
    /// Answer the connection's challenge. A client that does not send a nonce, or stalls, is
    /// dropped (an error). Called on the connection's own thread.
    pub fn greet(&self, mut c: Conn) -> io::Result<Conn> {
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
    let nonce = random_token()?;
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

/// A connection that sends nothing (tests).
#[cfg(test)]
pub fn silent(data_dir: &Path) -> io::Result<Conn> {
    let (port, _) = address(data_dir)?;
    TcpStream::connect_timeout(
        &SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
        Duration::from_secs(1),
    )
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The hand-over file carries the token, so only the owner (plus SYSTEM and Administrators)
    /// may be able to read it, even when the folder it is in grants others access.
    #[test]
    fn the_handoff_file_has_the_owner_only_dacl() {
        let dir = tempfile::tempdir().expect("dir");
        let (_l, _token) = listen(dir.path()).expect("listen");
        let out = std::process::Command::new("icacls")
            .arg(dir.path().join(FILE))
            .output()
            .expect("icacls");
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        // The user, SYSTEM and Administrators (two when the user is SYSTEM), none inherited ("(I)").
        let aces = text.matches(":(").count();
        assert!((2..=3).contains(&aces), "{text}");
        assert!(!text.contains("(I)"), "{text}");
        assert!(
            !text.contains("Everyone") && !text.contains("Users:"),
            "{text}"
        );
    }

    #[test]
    fn the_listener_is_on_loopback_and_tokens_differ() {
        let dir = tempfile::tempdir().expect("dir");
        let (l, token) = listen(dir.path()).expect("listen");
        assert!(l.inner.local_addr().expect("addr").ip().is_loopback());
        assert_eq!(token.len(), 32);
        assert_ne!(random_token().expect("t"), random_token().expect("t"));
    }

    #[test]
    fn a_wrong_nonce_answer_is_not_accepted_as_the_instance() {
        let dir = tempfile::tempdir().expect("dir");
        let (_l, _t) = listen(dir.path()).expect("listen");
        // A file whose token the listener does not hold: the client refuses to send the request.
        let (port, _) = address(dir.path()).expect("file");
        std::fs::write(
            dir.path().join(FILE),
            format!("{port} {}\n", "0".repeat(32)),
        )
        .expect("w");
        let acceptor = std::thread::spawn({
            let l = _l;
            move || l.accept().and_then(|c| l.greeter().greet(c)).map(drop)
        });
        assert!(connect(dir.path()).is_err());
        let _ = acceptor.join();
    }
}
