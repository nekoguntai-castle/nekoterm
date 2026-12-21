//! Structured SFTP errors. Anything the server wrote (status messages, names) is held as
//! [`Untrusted`] text; messages built here never contain secrets.

use super::wire::StatusCode;
use crate::ssh::{SshError, Untrusted};
use std::fmt;

/// Maximum characters of server text kept in an error.
const MAX_ERR_TEXT: usize = 200;

/// Which disk is out of room (see [`SftpError::no_space`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoSpace {
    /// The disk of this computer (a download, or a local temporary file).
    ThisComputer,
    /// The disk of the server, shown to be full by `statvfs` (an upload).
    ServerFull,
    /// The server refused a write with its generic failure; that is often a full disk or a quota,
    /// but nothing showed it (no `statvfs`, or it showed room).
    ServerMaybe,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SftpError {
    /// The server answered an operation with a failure status.
    Status {
        op: &'static str,
        code: StatusCode,
        message: Untrusted,
        path: Option<Untrusted>,
    },
    /// An operation needs a protocol extension the server does not offer.
    Unsupported { what: &'static str },
    /// The server broke the protocol (bad lengths, wrong reply, unsolicited id, ...). The text is ours.
    Protocol(String),
    /// The server stopped answering.
    Timeout { op: &'static str },
    /// The SFTP session or the SSH connection under it is gone.
    ConnectionLost(String),
    /// Opening the SFTP subsystem failed at the SSH layer.
    Ssh(SshError),
    /// A local file system operation failed.
    Local {
        op: &'static str,
        path: String,
        message: String,
        transient: bool,
    },
    /// The local disk has no room left (`ErrorKind::StorageFull`: ENOSPC, or the Windows disk-full
    /// codes) or the account is over its quota (`ErrorKind::QuotaExceeded`) while a file was written.
    /// `path` is the file being written.
    LocalDiskFull { path: String },
    /// The server refused a write and `statvfs@openssh.com` showed that its disk has no room for
    /// the rest of the file. Made only by the engine, after it asked; `path` is the destination.
    ServerFull { path: String },
    /// A name from the server (or a local name for the server) was refused.
    InvalidName {
        name: Untrusted,
        reason: &'static str,
    },
    /// A hard limit was exceeded (entries in a directory, depth, unknown-size file, ...).
    Limit(&'static str),
    /// The target exists and the operation does not replace it.
    Exists { path: Untrusted },
    /// The conflict policy said no, or the user refused.
    Conflict { path: Untrusted },
    /// The server (or the directory) does not let a temporary file be created beside `path`.
    /// Every file is written to a hidden temporary name and renamed into place, never in place, so
    /// the file was not written and nothing at `path` was touched.
    AtomicUnavailable { path: Untrusted },
    /// The server has no `posix-rename@openssh.com`, so it cannot replace the existing file at `path`
    /// atomically; the only ways left are removing it first or moving it aside, and either can lose it when
    /// the connection drops. The file was not written and the existing file is untouched. Skipping it, or
    /// keeping both (`Rename`), works on such a server.
    ReplaceUnavailable { path: Untrusted },
    /// This server's plain rename replaces an existing file (found by a probe with two temporary
    /// files of ours) and it has no `hardlink@openssh.com` either, so a file nobody decided about
    /// could be replaced by publishing. The file was not published; its finished temporary file was
    /// removed. Nothing at `path` was touched.
    NoReplaceUnavailable { path: Untrusted },
    /// The source file changed while it was being read (its size or modification time at the end
    /// differs from the start, after the allowed number of new tries): a mixed copy was not published.
    SourceChanged { path: Untrusted },
    /// The server's idea of a file size differs from what it delivered.
    SizeMismatch {
        path: Untrusted,
        expected: u64,
        actual: u64,
    },
    /// The operation was cancelled.
    Cancelled,
    /// The session was closed on purpose (`SftpClient::close`, or the last clone was dropped)
    /// while a request was outstanding. Not a failure of the server or the network.
    SessionClosed,
    /// A bug or a panic inside a callback (conflict resolver, client provider) or the engine,
    /// caught so that the transfer ends with an error instead of hanging. The text is ours.
    Internal(String),
    /// A tree transfer finished but some items failed.
    Partial {
        failed: usize,
        first: Box<SftpError>,
    },
}

impl SftpError {
    pub(crate) fn status(
        op: &'static str,
        code: StatusCode,
        message: &[u8],
        path: Option<&[u8]>,
    ) -> SftpError {
        SftpError::Status {
            op,
            code,
            message: Untrusted::line(&String::from_utf8_lossy(message), MAX_ERR_TEXT),
            path: path.map(display_bytes),
        }
    }

    pub(crate) fn local(op: &'static str, path: &std::path::Path, e: &std::io::Error) -> SftpError {
        use std::io::ErrorKind as K;
        if matches!(e.kind(), K::StorageFull | K::QuotaExceeded) {
            return SftpError::LocalDiskFull {
                path: path.display().to_string(),
            };
        }
        let transient = matches!(e.kind(), K::Interrupted | K::TimedOut | K::WouldBlock);
        SftpError::Local {
            op,
            path: path.display().to_string(),
            message: e.to_string(),
            transient,
        }
    }

    /// The session is over for everybody (cancelled or closed): per-file bookkeeping is pointless.
    pub fn ends_session(&self) -> bool {
        matches!(self, SftpError::Cancelled | SftpError::SessionClosed)
    }

    /// The connection under the session is gone (or stopped answering): every other request of
    /// the session will fail the same way, so a tree stops instead of listing a failure per file
    /// and the queue can retry it on a new session.
    pub fn lost_session(&self) -> bool {
        match self {
            SftpError::ConnectionLost(_) | SftpError::Timeout { .. } => true,
            SftpError::Ssh(e) => matches!(
                e,
                SshError::ConnectionLost(_)
                    | SshError::Timeout { .. }
                    | SshError::HostUnreachable { .. }
            ),
            _ => false,
        }
    }

    /// The server's status code, when the error is a server refusal.
    pub fn status_code(&self) -> Option<StatusCode> {
        match self {
            SftpError::Status { code, .. } => Some(*code),
            _ => None,
        }
    }

    pub fn is_no_such_file(&self) -> bool {
        self.status_code() == Some(StatusCode::NO_SUCH_FILE)
    }

    /// Whose disk ran out of room, when that may be why the transfer failed. SFTP version 3 has no
    /// "disk full" status: a server that cannot write for want of space (or quota) answers the
    /// generic failure to the write or to the close that flushes it. That is only [`NoSpace::ServerMaybe`]
    /// until the engine has asked `statvfs@openssh.com` and made it a [`SftpError::ServerFull`]; the
    /// local case is certain.
    pub fn no_space(&self) -> Option<NoSpace> {
        match self {
            SftpError::LocalDiskFull { .. } => Some(NoSpace::ThisComputer),
            SftpError::ServerFull { .. } => Some(NoSpace::ServerFull),
            SftpError::Status { op, code, .. }
                if *code == StatusCode::FAILURE && matches!(*op, "write" | "close" | "fsync") =>
            {
                Some(NoSpace::ServerMaybe)
            }
            _ => None,
        }
    }

    /// The server (or the local file system) refused for want of permission. A refused temporary
    /// name ([`SftpError::AtomicUnavailable`]) is one: it only arises from such a refusal.
    pub fn is_permission_denied(&self) -> bool {
        matches!(self, SftpError::AtomicUnavailable { .. })
            || self.status_code() == Some(StatusCode::PERMISSION_DENIED)
    }

    /// Worth retrying later: the connection dropped, the server stalled, or a local call was
    /// interrupted. A refusal by the server (no such file, permission, quota) is not.
    pub fn is_transient(&self) -> bool {
        match self {
            SftpError::ConnectionLost(_) | SftpError::Timeout { .. } => true,
            SftpError::Ssh(e) => matches!(
                e,
                SshError::ConnectionLost(_)
                    | SshError::Timeout { .. }
                    | SshError::HostUnreachable { .. }
            ),
            SftpError::Status { code, .. } => {
                *code == StatusCode::NO_CONNECTION || *code == StatusCode::CONNECTION_LOST
            }
            SftpError::Local { transient, .. } => *transient,
            _ => false,
        }
    }
}

/// Raw bytes from the server as display-safe text.
pub(crate) fn display_bytes(b: &[u8]) -> Untrusted {
    Untrusted::line(&String::from_utf8_lossy(b), MAX_ERR_TEXT)
}

impl fmt::Display for SftpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SftpError::Status {
                op,
                code,
                message,
                path,
            } => {
                write!(f, "{op}")?;
                if let Some(p) = path {
                    write!(f, " (server says path: {p})")?;
                }
                write!(f, ": {} (status {})", code.name(), code.0)?;
                if !message.is_empty() {
                    write!(f, "; server says: {message}")?;
                }
                Ok(())
            }
            SftpError::Unsupported { what } => write!(f, "the server does not support {what}"),
            SftpError::Protocol(m) => write!(f, "SFTP protocol error: {m}"),
            SftpError::Timeout { op } => write!(f, "the server stopped answering ({op})"),
            SftpError::ConnectionLost(m) => write!(f, "SFTP connection lost: {m}"),
            SftpError::Ssh(e) => write!(f, "{e}"),
            SftpError::Local {
                op, path, message, ..
            } => write!(f, "local {op} {path}: {message}"),
            SftpError::LocalDiskFull { path } => write!(f, "the local disk is full: {path}"),
            SftpError::ServerFull { path } => write!(f, "the server has no room left: {path}"),
            SftpError::InvalidName { name, reason } => {
                write!(f, "refused name (server says: {name}): {reason}")
            }
            SftpError::Limit(w) => write!(f, "limit exceeded: {w}"),
            SftpError::Exists { path } => write!(f, "already exists: {path}"),
            SftpError::Conflict { path } => write!(f, "not replaced: {path}"),
            SftpError::AtomicUnavailable { path } => write!(
                f,
                "cannot write {path}: the directory or server does not let a temporary file be created beside it (files are never written in place, so nothing was changed)"
            ),
            SftpError::ReplaceUnavailable { path } => write!(
                f,
                "cannot replace {path}: the server has no atomic replace (posix-rename), and removing the file first could lose it; nothing was changed (skip it or keep both instead)"
            ),
            SftpError::NoReplaceUnavailable { path } => write!(
                f,
                "cannot publish {path}: this server's rename replaces existing files and it has no hard link to publish with, so a file nobody decided about could be lost; nothing was changed"
            ),
            SftpError::SourceChanged { path } => write!(
                f,
                "the source of {path} changed while it was being copied; not published"
            ),
            SftpError::SizeMismatch {
                path,
                expected,
                actual,
            } => {
                write!(
                    f,
                    "size of {path} is not what the server said ({expected} bytes announced, {actual} seen)"
                )
            }
            SftpError::Cancelled => write!(f, "cancelled"),
            SftpError::SessionClosed => write!(f, "the SFTP session was closed"),
            SftpError::Internal(m) => write!(f, "internal error: {m}"),
            SftpError::Partial { failed, first } => {
                write!(f, "{failed} item(s) failed; first: {first}")
            }
        }
    }
}

impl std::error::Error for SftpError {}

impl From<SshError> for SftpError {
    fn from(e: SshError) -> Self {
        SftpError::Ssh(e)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_text_is_sanitised_in_display() {
        let e = SftpError::status(
            "open",
            StatusCode::FAILURE,
            b"Password:\n\x1b[31m\xe2\x80\xaeevil",
            Some(b"/a\x07b"),
        );
        let s = e.to_string();
        assert!(
            !s.contains('\n')
                && !s.contains('\x1b')
                && !s.contains('\u{202e}')
                && !s.contains('\x07'),
            "{s}"
        );
        assert!(s.contains("server says"));
    }

    #[test]
    fn transient_classification() {
        assert!(SftpError::Timeout { op: "read" }.is_transient());
        assert!(SftpError::ConnectionLost("x".into()).is_transient());
        assert!(
            !SftpError::status("open", StatusCode::PERMISSION_DENIED, b"", None).is_transient()
        );
        assert!(!SftpError::status("write", StatusCode::FAILURE, b"quota", None).is_transient());
        assert!(SftpError::status("read", StatusCode::CONNECTION_LOST, b"", None).is_transient());
        assert!(!SftpError::Cancelled.is_transient());
    }

    #[test]
    fn a_full_disk_is_told_apart_from_other_failures() {
        let full = std::io::Error::from(std::io::ErrorKind::StorageFull);
        let e = SftpError::local("write", std::path::Path::new("/tmp/a.nekopart"), &full);
        assert!(matches!(e, SftpError::LocalDiskFull { .. }), "{e:?}");
        assert_eq!(e.no_space(), Some(NoSpace::ThisComputer));
        assert!(!e.is_transient());
        let other = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        let e = SftpError::local("write", std::path::Path::new("/tmp/a"), &other);
        assert_eq!(e.no_space(), None);
        // A server answers the generic failure to the write (or the close) that ran out of room.
        for op in ["write", "close"] {
            let e = SftpError::status(op, StatusCode::FAILURE, b"Failure", None);
            assert_eq!(e.no_space(), Some(NoSpace::ServerMaybe), "{op}");
        }
        let e = SftpError::status("open", StatusCode::FAILURE, b"Failure", None);
        assert_eq!(e.no_space(), None);
        let e = SftpError::ServerFull {
            path: "/srv/a".into(),
        };
        assert_eq!(e.no_space(), Some(NoSpace::ServerFull));
        let quota = std::io::Error::from(std::io::ErrorKind::QuotaExceeded);
        let e = SftpError::local("write", std::path::Path::new("/tmp/a"), &quota);
        assert_eq!(
            e.no_space(),
            Some(NoSpace::ThisComputer),
            "a quota is a full disk"
        );
        let e = SftpError::status("write", StatusCode::PERMISSION_DENIED, b"", None);
        assert_eq!(e.no_space(), None);
    }

    #[test]
    fn a_refused_temporary_name_is_a_permission_refusal() {
        let e = SftpError::AtomicUnavailable {
            path: Untrusted::line("/srv/x", 100),
        };
        assert!(e.is_permission_denied() && !e.is_transient());
        assert!(!SftpError::Cancelled.is_permission_denied());
    }
}
