//! What went wrong with a connection or a device, as a kind the UI can explain in plain words.
//!
//! The kind comes from the error type (`io::ErrorKind`, a marker the resolver step attaches, the OS
//! error code), never from the text of the message. The message stays alongside for the detail
//! line; it may quote the peer or the system and is untrusted.

use std::io;

/// A failed name lookup, carried inside an [`io::Error`] so [`Fault::of`] can tell it from a
/// refused or unreachable host (the standard library reports both as one uncategorised kind).
#[derive(Debug)]
pub struct NameNotResolved(pub String);

impl std::fmt::Display for NameNotResolved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "name not resolved: {}", self.0)
    }
}

impl std::error::Error for NameNotResolved {}

/// An error from resolving a host name, tagged as such.
pub fn name_not_resolved(e: io::Error) -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, NameNotResolved(e.to_string()))
}

/// The kind of a connection or device failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// The host name did not resolve.
    NameNotResolved,
    /// Something answered and refused the connection.
    Refused,
    /// Nothing answered in time.
    TimedOut,
    /// No route to the host or the network is down.
    NetworkUnreachable,
    /// An established connection or device stream broke (reset, aborted, closed under us).
    Dropped,
    /// The operating system denied access (a serial port that another program holds on Windows,
    /// or one the user may not open).
    AccessDenied,
    /// The device or path does not exist (a serial port that is not there).
    NotFound,
    /// The device is in use.
    Busy,
    /// Anything else.
    Other,
}

impl Fault {
    /// The kind of an I/O error. Windows resolver codes (WSAHOST_NOT_FOUND 11001, WSANO_DATA 11004)
    /// count as a failed lookup even without the marker.
    pub fn of(e: &io::Error) -> Fault {
        if e.get_ref().is_some_and(|i| i.is::<NameNotResolved>()) {
            return Fault::NameNotResolved;
        }
        if cfg!(windows) && matches!(e.raw_os_error(), Some(11001 | 11004)) {
            return Fault::NameNotResolved;
        }
        use io::ErrorKind as K;
        match e.kind() {
            K::ConnectionRefused => Fault::Refused,
            K::TimedOut => Fault::TimedOut,
            K::HostUnreachable | K::NetworkUnreachable | K::NetworkDown => {
                Fault::NetworkUnreachable
            }
            K::ConnectionReset
            | K::ConnectionAborted
            | K::BrokenPipe
            | K::UnexpectedEof
            | K::NotConnected => Fault::Dropped,
            K::PermissionDenied => Fault::AccessDenied,
            K::NotFound => Fault::NotFound,
            K::ResourceBusy => Fault::Busy,
            _ => Fault::Other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use io::ErrorKind as K;

    fn of(k: K) -> Fault {
        Fault::of(&io::Error::new(k, "x"))
    }

    #[test]
    fn io_kinds_map_to_faults() {
        assert_eq!(of(K::ConnectionRefused), Fault::Refused);
        assert_eq!(of(K::TimedOut), Fault::TimedOut);
        assert_eq!(of(K::HostUnreachable), Fault::NetworkUnreachable);
        assert_eq!(of(K::NetworkUnreachable), Fault::NetworkUnreachable);
        assert_eq!(of(K::ConnectionReset), Fault::Dropped);
        assert_eq!(of(K::BrokenPipe), Fault::Dropped);
        assert_eq!(of(K::PermissionDenied), Fault::AccessDenied);
        assert_eq!(of(K::NotFound), Fault::NotFound);
        assert_eq!(of(K::ResourceBusy), Fault::Busy);
        assert_eq!(of(K::InvalidData), Fault::Other);
    }

    #[test]
    fn a_failed_lookup_is_told_apart_by_its_marker_not_its_text() {
        let e = name_not_resolved(io::Error::other("anything at all"));
        assert_eq!(Fault::of(&e), Fault::NameNotResolved);
        // A plain NotFound (a missing serial device) is not a lookup failure.
        assert_eq!(of(K::NotFound), Fault::NotFound);
        // Text that sounds like a lookup failure is not one without the marker.
        let e = io::Error::other("failed to lookup address information");
        assert_eq!(Fault::of(&e), Fault::Other);
    }
}
