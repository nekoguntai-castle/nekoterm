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

#[derive(Clone, Default)]
pub struct Greeter;

pub type Conn = UnixStream;

const MAX_SOCKET_PATH: usize = 100;

/// Verify that the connecting peer on a Unix domain socket has the same effective UID as this
/// process (`SO_PEERCRED` on Linux, `getpeereid` on macOS/BSD).
fn verify_peer_uid(c: &Conn) -> io::Result<()> {
    use std::os::unix::io::AsRawFd;
    // SAFETY: geteuid has no preconditions and cannot fail.
    let my_uid = unsafe { libc::geteuid() };
    let fd = c.as_raw_fd();
    #[cfg(target_os = "linux")]
    {
        let mut cred = libc::ucred {
            pid: 0,
            uid: u32::MAX,
            gid: u32::MAX,
        };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: `cred` and `len` point to valid storage of size `sizeof(ucred)`.
        let r = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&raw mut cred).cast(),
                &mut len,
            )
        };
        if r != 0 {
            return Err(io::Error::last_os_error());
        }
        if cred.uid != my_uid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "peer uid mismatch",
            ));
        }
        return Ok(());
    }
    #[cfg(not(target_os = "linux"))]
    {
        let mut euid: libc::uid_t = u32::MAX;
        let mut egid: libc::gid_t = u32::MAX;
        // SAFETY: `euid` and `egid` are valid out-pointers for `getpeereid`.
        if unsafe { libc::getpeereid(fd, &mut euid, &mut egid) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if euid != my_uid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "peer uid mismatch",
            ));
        }
        Ok(())
    }
}

/// FNV-1a over the canonical data folder's text, as 16 hex digits: a stable short name for the profile.
fn profile_hash(dir: &Path) -> String {
    // Spelled differently, the same folder is the same profile.
    let canon = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let mut h: u64 = 0xcbf29ce484222325;
    for b in canon.as_os_str().as_encoded_bytes() {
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
    // Canonicalize first so two spellings of one profile (symlink, relative path, `..`) always
    // make the same direct-vs-fallback choice.
    let canon = std::fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());
    let direct = canon.join("run").join("nekoterm.sock");
    if direct.as_os_str().len() < MAX_SOCKET_PATH {
        return Ok(direct);
    }
    // SAFETY: geteuid has no preconditions and cannot fail.
    let uid = unsafe { libc::geteuid() };
    let hash = profile_hash(&canon);
    let long_name = format!("nekoterm-{hash}.sock");
    let short_name = format!("nekoterm-{hash}.s");
    let sub = format!("nt-{uid}");
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(d) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        candidates.push(PathBuf::from(d).join(&sub));
    }
    candidates.push(std::env::temp_dir().join(&sub));
    let tmp = PathBuf::from("/tmp").join(&sub);
    if !candidates.contains(&tmp) {
        candidates.push(tmp);
    }
    let mut last_err = None;
    for dir in candidates {
        let p = [long_name.as_str(), short_name.as_str()]
            .into_iter()
            .map(|n| dir.join(n))
            .find(|p| p.as_os_str().len() < MAX_SOCKET_PATH);
        let Some(p) = p else {
            continue;
        };
        match private_dir(&dir) {
            Ok(_) => return Ok(p),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err
        .unwrap_or_else(|| io::Error::other("no short enough place for the hand-over socket")))
}

/// Bind the socket (the caller holds the profile lock, so a file already there is a leftover).
pub fn listen(data_dir: &Path) -> io::Result<(Listener, String)> {
    let path = socket_path(data_dir)?;
    // The folder that holds the socket must always be private (0700, owned by us) before bind.
    if let Some(parent) = path.parent() {
        private_dir(parent)?;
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

    pub fn greeter(&self) -> Greeter {
        Greeter
    }
}

impl Greeter {
    /// Verify the peer's UID via kernel credentials before accepting any hand-over request.
    pub fn greet(&self, c: Conn) -> io::Result<Conn> {
        verify_peer_uid(&c)?;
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
