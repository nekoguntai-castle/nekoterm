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
//!   A service that is not installed or not running is
//!   [`Error::KeychainUnavailable`]; one that is there but does not answer makes the caller's
//!   deadline expire.
//! * Windows and macOS: no call of that kind exists in the crates in use. [`liveness`] returns
//!   `None` and the caller keeps the earlier behaviour: the probe (write, read back, delete a
//!   throw-away entry) under the short deadline, and operations under the long cancellable one.

#[cfg(target_os = "linux")]
mod imp {
    use crate::error::{Error, Result};

    const SERVICE: &str = "org.freedesktop.secrets";
    const PATH: &str = "/org/freedesktop/secrets";

    pub fn liveness() -> Option<fn() -> Result<()>> {
        Some(check)
    }

    /// `Service.ReadAlias("default")` and the `Locked` property of what it names: answered by the
    /// daemon's own main loop (a bare `Peer.Ping` is answered by the bus library even when the
    /// daemon's main loop is wedged, which is the failure being detected) and never opens a
    /// prompt. Any reply, even an error one, proves the service is alive; only silence does not.
    fn check() -> Result<()> {
        let conn = zbus::blocking::Connection::session()
            .map_err(|_| Error::KeychainUnavailable("no desktop session bus".into()))?;
        let svc =
            zbus::blocking::Proxy::new(&conn, SERVICE, PATH, "org.freedesktop.Secret.Service")
                .map_err(|_| {
                    Error::KeychainUnavailable("the secret service is not reachable".into())
                })?;
        let path: zbus::zvariant::OwnedObjectPath = match svc.call("ReadAlias", &("default",)) {
            Ok(p) => p,
            Err(e) => return alive_or_missing(e),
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
            Err(e) => alive_or_missing(e),
        }
    }

    fn alive_or_missing(e: zbus::Error) -> Result<()> {
        match e {
            zbus::Error::MethodError(name, ..) => {
                let n = name.as_str();
                if n.ends_with("ServiceUnknown") || n.ends_with("NameHasNoOwner") {
                    Err(Error::KeychainUnavailable(
                        "no secret service is running".into(),
                    ))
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
}

/// The non-prompting liveness call of this platform, if there is one.
pub(crate) use imp::liveness;
