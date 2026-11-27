//! The platform seam for "is the system keychain's service alive?", decided by a call that never
//! prompts the user.
//!
//! The real keychain operations can legitimately wait a long time (a locked keyring shows its own
//! unlock dialog and the call blocks until the user is done), so a deadline on them cannot tell a
//! slow human from a wedged service. This call can: it is answered at once by a live service and
//! by nobody else.
//!
//! * Linux: `ReadAlias("default")` and a read of that collection's `Locked` property on
//!   `org.freedesktop.secrets`, on a **fresh** session bus connection (never the connection the
//!   `keyring` crate holds behind its process-wide mutex, so a stuck operation cannot block it).
//!   The call carries the bus's no-auto-start flag, so NekoTerm never starts a keyring daemon just
//!   to look: a service that is not running is [`Error::KeychainNotRunning`] at once (the caller then asks
//!   [`name_activatable`] and, if the bus can start it, asks again allowing the start), no session
//!   bus is [`Error::KeychainUnavailable`], and one that is there but does not answer makes the
//!   caller's deadline expire. The explicit "Try again" uses the starting variant.
//! * Windows and macOS: no call of that kind exists in the crates in use. [`liveness`] returns
//!   `None` and the caller keeps the earlier behaviour: the probe (write, read back, delete a
//!   throw-away entry) under the short deadline, and operations under the long cancellable one.

#[cfg(target_os = "linux")]
mod imp {
    use crate::error::{Error, Result};

    const SERVICE: &str = "org.freedesktop.secrets";
    const PATH: &str = "/org/freedesktop/secrets";

    /// The check that never starts a keyring daemon: a service that is not running is
    /// [`Error::KeychainNotRunning`] at once.
    pub fn liveness() -> Option<fn() -> Result<()>> {
        Some(check_quiet)
    }

    /// The same check, but the bus may start the service if it is installed and not running
    /// (what "Try again" asks for explicitly); it can take a few seconds.
    pub fn liveness_starting() -> Option<fn() -> Result<()>> {
        Some(check_starting)
    }

    /// Could the bus start the secret service on demand (is `org.freedesktop.secrets` among the
    /// names it can activate)? `ListActivatableNames` starts nothing. Any failure to ask is "no".
    pub fn name_activatable() -> bool {
        let Ok(conn) = zbus::blocking::Connection::session() else {
            return false;
        };
        let Ok(proxy) = zbus::blocking::fdo::DBusProxy::new(&conn) else {
            return false;
        };
        proxy
            .list_activatable_names()
            .map(|v| v.iter().any(|n| n.as_str() == SERVICE))
            .unwrap_or(false)
    }

    fn check_quiet() -> Result<()> {
        check(false)
    }

    fn check_starting() -> Result<()> {
        check(true)
    }

    /// `Service.ReadAlias("default")` and the `Locked` property of what it names: answered by the
    /// daemon's own main loop (a bare `Peer.Ping` is answered by the bus library even when the
    /// daemon's main loop is wedged, which is the failure being detected) and never opens a
    /// prompt. Any reply, even an error one, proves the service is alive; only silence does not.
    /// Without `start` the call carries the no-auto-start flag, so the bus does not start a
    /// keyring daemon for it.
    fn check(start: bool) -> Result<()> {
        let conn = zbus::blocking::Connection::session()
            .map_err(|_| Error::KeychainUnavailable("no desktop session bus".into()))?;
        let svc =
            zbus::blocking::Proxy::new(&conn, SERVICE, PATH, "org.freedesktop.Secret.Service")
                .map_err(|_| {
                    Error::KeychainUnavailable("the secret service is not reachable".into())
                })?;
        let flags = if start {
            Default::default()
        } else {
            zbus::proxy::MethodFlags::NoAutoStart.into()
        };
        let path: zbus::zvariant::OwnedObjectPath =
            match svc.call_with_flags("ReadAlias", flags, &("default",)) {
                Ok(Some(p)) => p,
                Ok(None) => return Ok(()),
                Err(e) => return alive_or_missing(e, start),
            };
        if path.as_str() == "/" {
            return Ok(());
        }
        let props = zbus::blocking::Proxy::new(
            &conn,
            SERVICE,
            path.as_ref(),
            "org.freedesktop.DBus.Properties",
        )
        .map_err(|_| Error::KeychainUnavailable("the secret service is not reachable".into()))?;
        match props.call_method("Get", &("org.freedesktop.Secret.Collection", "Locked")) {
            Ok(_) => Ok(()),
            Err(e) => alive_or_missing(e, start),
        }
    }

    fn alive_or_missing(e: zbus::Error, started: bool) -> Result<()> {
        match e {
            zbus::Error::MethodError(name, ..) => {
                let n = name.as_str();
                if n.ends_with("ServiceUnknown") || n.ends_with("NameHasNoOwner") {
                    Err(if started {
                        Error::KeychainUnavailable("no secret service is installed".into())
                    } else {
                        Error::KeychainNotRunning
                    })
                } else {
                    Ok(())
                }
            }
            _ => Err(Error::KeychainUnavailable(
                "the secret service could not be reached".into(),
            )),
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    use crate::error::Result;

    pub fn liveness() -> Option<fn() -> Result<()>> {
        None
    }

    pub fn liveness_starting() -> Option<fn() -> Result<()>> {
        None
    }

    pub fn name_activatable() -> bool {
        false
    }
}

/// The non-prompting liveness calls of this platform, if there are any: the quiet one (never
/// starts a service) and the one "Try again" uses (may start it).
pub(crate) use imp::{liveness, liveness_starting, name_activatable};
