//! Authenticated live MCP bridge transport on Linux and macOS: a Unix domain socket.
//!
//! Mirrors `single_instance::unix`:
//! * Socket lives in an owner-only `0700` folder (`<data_dir>/run/mcp-bridge.sock`), or falls back
//!   to an owner-only `0700` folder under `$XDG_RUNTIME_DIR` / temp dir using a hash of the
//!   canonical data folder when the direct socket path would reach or exceed 100 bytes.
//! * Socket file permissions are restricted to `0600`.
//! * Every accepted peer is verified against our effective UID via kernel credentials
//!   (`SO_PEERCRED` on Linux, `getpeereid` on macOS/BSD).
//! * `Drop` only removes the socket file if its `(dev, ino)` still matches the bound socket, so a
//!   stopping server never deletes a newer server's socket.

use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};

pub struct Listener {
    inner: UnixListener,
    path: PathBuf,
    identity: Option<(u64, u64)>,
}

#[derive(Clone, Default)]
pub struct Greeter;

#[derive(Clone)]
pub struct WakeTarget {
    path: PathBuf,
}

pub type Conn = UnixStream;

const MAX_SOCKET_PATH: usize = 100;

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
        Ok(())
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

fn profile_hash(dir: &Path) -> String {
    let canon = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let mut h: u64 = 0xcbf29ce484222325;
    for b in canon.as_os_str().as_encoded_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

fn verify_private_dir(dir: &Path) -> io::Result<PathBuf> {
    // SAFETY: geteuid has no preconditions and cannot fail.
    let uid = unsafe { libc::geteuid() };
    let md = std::fs::symlink_metadata(dir)?;
    if !md.is_dir() || md.uid() != uid || md.mode() & 0o077 != 0 {
        return Err(io::Error::other(format!(
            "{} is not a private folder of this user",
            dir.display()
        )));
    }
    Ok(dir.to_path_buf())
}

fn private_dir(dir: &Path) -> io::Result<PathBuf> {
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    verify_private_dir(dir)
}

/// Resolve the socket path for `data_dir`. When `create` is `false` (read-only client connect /
/// poll), never creates fallback directories on disk.
pub fn socket_path(data_dir: &Path, create: bool) -> io::Result<PathBuf> {
    let canon = std::fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());
    let direct = canon.join("run").join("mcp-bridge.sock");
    if direct.as_os_str().len() < MAX_SOCKET_PATH {
        return Ok(direct);
    }
    // SAFETY: geteuid has no preconditions and cannot fail.
    let uid = unsafe { libc::geteuid() };
    let hash = profile_hash(&canon);
    let long_name = format!("nt-mcp-{hash}.sock");
    let short_name = format!("nt-mcp-{hash}.s");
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
        let checked = if create {
            private_dir(&dir)
        } else {
            verify_private_dir(&dir)
        };
        match checked {
            Ok(_) => return Ok(p),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "no short enough place for MCP bridge socket",
        )
    }))
}

pub fn listen(data_dir: &Path) -> io::Result<Listener> {
    std::fs::create_dir_all(data_dir)?;
    let path = socket_path(data_dir, true)?;
    if let Some(parent) = path.parent() {
        private_dir(parent)?;
    }
    let _ = std::fs::remove_file(&path);
    let inner = UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    inner.set_nonblocking(true)?;
    let identity = std::fs::symlink_metadata(&path)
        .ok()
        .map(|md| (md.dev(), md.ino()));
    Ok(Listener {
        inner,
        path,
        identity,
    })
}

impl Listener {
    pub fn accept(&self) -> io::Result<Conn> {
        let (c, _) = self.inner.accept()?;
        c.set_nonblocking(false)?;
        Ok(c)
    }

    pub fn greeter(&self) -> Greeter {
        Greeter
    }

    pub fn wake_target(&self) -> WakeTarget {
        WakeTarget {
            path: self.path.clone(),
        }
    }
}

impl Greeter {
    pub fn greet(&self, c: Conn) -> io::Result<Conn> {
        verify_peer_uid(&c)?;
        c.set_write_timeout(Some(super::SERVER_WRITE_TIMEOUT))?;
        Ok(c)
    }
}

impl WakeTarget {
    pub fn wake(&self) -> io::Result<()> {
        UnixStream::connect(&self.path).map(drop)
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        let matches = match (self.identity, std::fs::symlink_metadata(&self.path)) {
            (Some((dev, ino)), Ok(md)) => md.dev() == dev && md.ino() == ino,
            (None, _) => true,
            (Some(_), Err(_)) => false,
        };
        if matches {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

pub fn connect(data_dir: &Path) -> io::Result<Conn> {
    let path = socket_path(data_dir, false)?;
    let conn = UnixStream::connect(&path)?;
    verify_peer_uid(&conn)?;
    Ok(conn)
}

/// Non-blocking check for whether the peer has closed its end of the connection.
pub fn peer_closed(c: &Conn) -> bool {
    use std::os::unix::io::AsRawFd;
    let fd = c.as_raw_fd();
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: `pfd` points to valid memory for 1 `pollfd` entry.
    let rc = unsafe { libc::poll(&raw mut pfd, 1, 0) };
    if rc < 0 {
        let err = io::Error::last_os_error();
        return err.kind() != io::ErrorKind::Interrupted;
    }
    if rc == 0 {
        return false;
    }
    if pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
        return true;
    }
    if pfd.revents & libc::POLLIN != 0 {
        let mut buf = [0u8; 1];
        // SAFETY: `buf` is a valid 1-byte buffer.
        let n = unsafe {
            libc::recv(
                fd,
                buf.as_mut_ptr().cast(),
                1,
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        if n == 0 {
            return true;
        }
        if n < 0 {
            let err = io::Error::last_os_error();
            return !matches!(
                err.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            );
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deep_data_folder_uses_short_fallback_socket_path() {
        let deep = PathBuf::from(format!("/tmp/{}/data", "x".repeat(150)));
        let p = socket_path(&deep, true).expect("socket path");
        assert!(p.as_os_str().len() < MAX_SOCKET_PATH, "{}", p.display());
        assert!(
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("nt-mcp-"))
        );
    }

    #[test]
    fn connect_does_not_create_missing_run_dir() {
        let dir = tempfile::tempdir().expect("dir");
        let data = dir.path().join("fresh");
        std::fs::create_dir(&data).expect("mk");
        assert!(connect(&data).is_err());
        assert!(
            !data.join("run").exists(),
            "read-only connect must not create directories"
        );
    }

    #[test]
    fn listener_sets_private_permissions_and_cleans_up_on_drop() {
        let dir = tempfile::tempdir().expect("dir");
        let data = dir.path().join("data");
        std::fs::create_dir(&data).expect("mk");
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o755))
            .expect("open perms");
        let l = listen(&data).expect("listen");
        let folder = std::fs::metadata(data.join("run")).expect("run folder");
        assert_eq!(folder.mode() & 0o777, 0o700);
        let sock = std::fs::metadata(&l.path).expect("socket");
        assert_eq!(sock.mode() & 0o077, 0);
        let path = l.path.clone();
        drop(l);
        assert!(!path.exists(), "socket removed on drop");
    }

    #[test]
    fn dropping_old_listener_does_not_remove_newer_socket() {
        let dir = tempfile::tempdir().expect("dir");
        let data = dir.path().join("data");
        std::fs::create_dir(&data).expect("mk");
        let old = listen(&data).expect("old");
        let newer = listen(&data).expect("newer");
        let path = newer.path.clone();
        drop(old);
        assert!(path.exists(), "old listener must not unlink newer socket");
        drop(newer);
        assert!(!path.exists(), "newer listener removes its own socket");
    }
}
