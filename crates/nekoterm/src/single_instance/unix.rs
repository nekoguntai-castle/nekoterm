//! Hand-over channel on Linux and macOS: a Unix domain socket.
//!
//! The socket lives in a folder of its own, `<data folder>/run` (mode 0700, created before the
//! socket, owner and mode checked), so there is no moment when the socket exists where another
//! user can reach it, whatever the umask. A socket path is limited to about 100 bytes, which a
//! deep data folder can exceed; then it goes to `$XDG_RUNTIME_DIR` (or a private `nekoterm-<uid>`
//! folder in the temp dir) under a name made from a hash of the **canonical** data folder (two
//! spellings of one folder, a symlink or `..`, are one profile). The socket file is also set to
//! mode 0600. No token is needed (the file system is the access control).

use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub struct Listener {
    inner: UnixListener,
    path: PathBuf,
}

pub type Conn = UnixStream;

const MAX_SOCKET_PATH: usize = 100;

/// FNV-1a over the data folder's text, as 16 hex digits: a stable short name for the profile.
fn profile_hash(dir: &Path) -> String {
    // Spelled differently, the same folder is the same profile.
    let dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let mut h: u64 = 0xcbf29ce484222325;
    for b in dir.as_os_str().as_encoded_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

fn private_dir(dir: &Path) -> io::Result<PathBuf> {
    // SAFETY: geteuid has no preconditions and cannot fail.
    let uid = unsafe { libc::geteuid() };
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let md = std::fs::symlink_metadata(dir)?;
    if !md.is_dir() || md.uid() != uid || md.mode() & 0o077 != 0 {
        return Err(io::Error::other(format!(
            "{} is not a private folder of this user",
            dir.display()
        )));
    }
    Ok(dir.to_path_buf())
}

/// Where the socket of the profile in `data_dir` is.
pub fn socket_path(data_dir: &Path) -> io::Result<PathBuf> {
    let direct = data_dir.join("run").join("nekoterm.sock");
    if direct.as_os_str().len() < MAX_SOCKET_PATH {
        return Ok(direct);
    }
    let name = format!("nekoterm-{}.sock", profile_hash(data_dir));
    let base = match std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        Some(d) => PathBuf::from(d),
        // SAFETY: as above.
        None => private_dir(
            &std::env::temp_dir().join(format!("nekoterm-{}", unsafe { libc::geteuid() })),
        )?,
    };
    let p = base.join(name);
    if p.as_os_str().len() >= MAX_SOCKET_PATH {
        return Err(io::Error::other(
            "no short enough place for the hand-over socket",
        ));
    }
    Ok(p)
}

/// Bind the socket (the caller holds the profile lock, so a file already there is a leftover).
pub fn listen(data_dir: &Path) -> io::Result<(Listener, String)> {
    let path = socket_path(data_dir)?;
    // The folder that holds the socket must be private before the socket exists in it.
    if path == data_dir.join("run").join("nekoterm.sock") {
        private_dir(&data_dir.join("run"))?;
    }
    let _ = std::fs::remove_file(&path);
    let inner = UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    Ok((Listener { inner, path }, String::new()))
}

impl Listener {
    pub fn accept(&self) -> io::Result<Conn> {
        self.inner.accept().map(|(c, _)| c)
    }

    /// Nothing to answer on a Unix socket (the file's mode is the protection).
    pub fn greet(&self, c: Conn) -> io::Result<Conn> {
        Ok(c)
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

pub fn connect(data_dir: &Path) -> io::Result<(Conn, String)> {
    UnixStream::connect(socket_path(data_dir)?).map(|c| (c, String::new()))
}

/// A connection that sends nothing (tests).
#[cfg(test)]
pub fn silent(data_dir: &Path) -> io::Result<Conn> {
    UnixStream::connect(socket_path(data_dir)?)
}

/// Make a connection to our own socket so a blocked `accept` returns (the listener is being shut down).
pub fn wake(data_dir: &Path) -> io::Result<()> {
    UnixStream::connect(socket_path(data_dir)?).map(drop)
}

pub fn set_timeouts(c: &Conn, t: Duration) -> io::Result<()> {
    c.set_read_timeout(Some(t))?;
    c.set_write_timeout(Some(t))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_deep_data_folder_gets_a_short_socket_path() {
        let deep = PathBuf::from(format!("/tmp/{}/data", "x".repeat(150)));
        let p = socket_path(&deep).expect("a path");
        assert!(p.as_os_str().len() < MAX_SOCKET_PATH, "{}", p.display());
        assert!(
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("nekoterm-"))
        );
        // Different profiles do not share a socket.
        let other = PathBuf::from(format!("/tmp/{}/other", "x".repeat(150)));
        assert_ne!(socket_path(&other).expect("path"), p);
        // A short one stays in the data folder.
        assert_eq!(
            socket_path(Path::new("/tmp/d")).expect("path"),
            PathBuf::from("/tmp/d/run/nekoterm.sock")
        );
    }

    #[test]
    fn two_spellings_of_one_data_folder_name_one_socket() {
        let dir = tempfile::tempdir().expect("dir");
        let real = dir.path().join("r".repeat(120));
        std::fs::create_dir(&real).expect("mk");
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");
        let dotted = real.join("..").join(real.file_name().expect("name"));
        let a = socket_path(&real).expect("a");
        assert_eq!(
            a,
            socket_path(&dotted).expect("b"),
            "a path with .. is the same profile"
        );
        // The symlink's own path is short enough to stay in the folder, so compare the hashes.
        assert_eq!(
            profile_hash(&real),
            profile_hash(&link),
            "a symlink is the same profile"
        );
    }

    #[test]
    fn the_socket_is_never_reachable_by_others_not_even_before_the_chmod() {
        let dir = tempfile::tempdir().expect("dir");
        let data = dir.path().join("data");
        std::fs::create_dir(&data).expect("mk");
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o755))
            .expect("open perms");
        let (l, _) = listen(&data).expect("listen");
        let folder = std::fs::metadata(data.join("run")).expect("run folder");
        assert_eq!(
            folder.mode() & 0o777,
            0o700,
            "the folder holding the socket is private from the start"
        );
        let sock = std::fs::metadata(&l.path).expect("socket");
        assert_eq!(sock.mode() & 0o077, 0);
        drop(l);
        assert!(
            !data.join("run/nekoterm.sock").exists(),
            "removed with the listener"
        );
    }
}
