//! OS keychain backend (macOS Keychain, Windows Credential Manager, Linux
//! Secret Service via D-Bus) through the `keyring` crate.
//!
//! Entries are stored under service `nekoterm`, user `<owner>/<slot>`.
//! Keychains cannot be enumerated here, so cleanup iterates the known slots.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use keyring::Entry;

use crate::error::{Error, Result};
use crate::secrets::{BackendKind, BackendState, SecretKey, SecretStore, SecretString};
use crate::util::new_id;

const SERVICE: &str = "nekoterm";

/// How long the availability probe (write, read back, delete) may take before the keychain is
/// declared not answering. Short: it runs when a connection or the settings first need a backend.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// How long one keychain operation (get, set, delete) may take. Longer than the probe because a
/// real operation can legitimately wait for the user to unlock the keyring.
pub const OP_TIMEOUT: Duration = Duration::from_secs(10);

/// Runs blocking OS keychain calls on a helper thread and stops waiting at a deadline, because
/// the underlying call (a D-Bus round trip to the secret service on Linux) cannot be cancelled:
/// a service that is running but never answers blocks the caller for ever.
///
/// After one timeout the guard is *tripped* (a circuit breaker): every later call fails at once
/// with [`Error::KeychainNotAnswering`] instead of spawning another stuck thread. The one way
/// back is [`Guard::reset`] (the "try again" button), which the next call then tests.
#[derive(Debug, Default)]
pub struct Guard {
    tripped: AtomicBool,
}

impl Guard {
    pub const fn new() -> Guard {
        Guard {
            tripped: AtomicBool::new(false),
        }
    }

    pub fn is_tripped(&self) -> bool {
        self.tripped.load(Ordering::SeqCst)
    }

    pub fn reset(&self) {
        self.tripped.store(false, Ordering::SeqCst);
    }

    /// Run `f` on a helper thread and wait at most `timeout`. The helper thread is left behind
    /// if it never returns (it holds no lock of this crate: `f` must not take any).
    pub fn run<T: Send + 'static>(
        &self,
        timeout: Duration,
        f: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> Result<T> {
        if self.is_tripped() {
            return Err(Error::KeychainNotAnswering);
        }
        let (tx, rx) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("nekoterm-keychain".into())
            .spawn(move || {
                let _ = tx.send(f());
            });
        if spawned.is_err() {
            return Err(Error::Keychain("could not start a keychain thread".into()));
        }
        match rx.recv_timeout(timeout) {
            Ok(r) => r,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.tripped.store(true, Ordering::SeqCst);
                Err(Error::KeychainNotAnswering)
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(Error::Keychain("keychain call failed".into()))
            }
        }
    }
}

/// Tests that talk to the real OS keychain (which can prompt, unlock or write to a developer's
/// keyring) run only when this environment variable is set to `1`. Every other test uses the
/// vault or an in-memory external store.
pub const REAL_KEYCHAIN_TESTS_ENV: &str = "NEKOTERM_REAL_KEYCHAIN_TESTS";

pub fn real_keychain_tests_enabled() -> bool {
    std::env::var(REAL_KEYCHAIN_TESTS_ENV).is_ok_and(|v| v == "1")
}

/// The process-wide breaker for the real OS keychain.
static BREAKER: Guard = Guard::new();

/// Has the OS keychain stopped answering in this process (until [`Keychain::reset_breaker`])?
pub fn not_answering() -> bool {
    BREAKER.is_tripped()
}

#[derive(Debug, Default, Clone)]
pub struct Keychain {
    service: String,
}

/// Map keyring errors without ever formatting variants that carry secret bytes
/// (`BadEncoding`, `BadDataFormat`).
fn map_err(e: keyring::Error) -> Error {
    use keyring::Error as K;
    match e {
        K::NoDefaultStore => {
            Error::KeychainUnavailable("no credential store on this platform".into())
        }
        K::NoStorageAccess(p) => Error::KeychainUnavailable(format!("storage not accessible: {p}")),
        K::PlatformFailure(p) => Error::Keychain(format!("platform failure: {p}")),
        K::NoEntry => Error::Keychain("no such entry".into()),
        K::BadEncoding(_) | K::BadDataFormat(..) => {
            Error::Keychain("stored value is not valid text".into())
        }
        K::TooLong(what, n) => Error::Keychain(format!("{what} longer than {n}")),
        K::Ambiguous(_) => Error::Keychain("ambiguous entry".into()),
        _ => Error::Keychain("keychain operation failed".into()),
    }
}

impl Keychain {
    pub fn new() -> Keychain {
        Keychain {
            service: SERVICE.into(),
        }
    }

    /// Use another service name (so tests never touch real entries).
    pub fn with_service(service: impl Into<String>) -> Keychain {
        Keychain {
            service: service.into(),
        }
    }

    /// Check that the keychain really works here by writing, reading back and
    /// deleting a throw-away entry, bounded by [`PROBE_TIMEOUT`]. Errors mean "use the
    /// vault instead"; [`Error::KeychainNotAnswering`] means the service hangs.
    pub fn probe() -> Result<()> {
        Self::probe_with(&BREAKER, PROBE_TIMEOUT)
    }

    fn probe_with(guard: &Guard, timeout: Duration) -> Result<()> {
        guard.run(timeout, || {
            let service = "nekoterm-probe";
            let key = SecretKey::new(format!("probe-{}", new_id()), "probe");
            let value = SecretString::new("probe-value");
            raw_set(service, &key, &value)?;
            let back = raw_get(service, &key);
            let _ = raw_delete(service, &key);
            match back? {
                Some(v) if v == value => Ok(()),
                _ => Err(Error::KeychainUnavailable(
                    "probe entry did not read back".into(),
                )),
            }
        })
    }

    /// The explicit "try again": close the circuit breaker and probe once more.
    pub fn retry_probe() -> Result<()> {
        BREAKER.reset();
        Self::probe()
    }

    /// Close the breaker without probing (tests).
    pub fn reset_breaker() {
        BREAKER.reset();
    }

    fn service_name(&self) -> String {
        if self.service.is_empty() {
            SERVICE.to_string()
        } else {
            self.service.clone()
        }
    }
}

fn entry(service: &str, key: &SecretKey) -> Result<Entry> {
    Entry::new(service, &format!("{}/{}", key.owner, key.slot)).map_err(map_err)
}

fn raw_set(service: &str, key: &SecretKey, value: &SecretString) -> Result<()> {
    entry(service, key)?
        .set_password(value.expose())
        .map_err(map_err)
}

fn raw_get(service: &str, key: &SecretKey) -> Result<Option<SecretString>> {
    match entry(service, key)?.get_password() {
        Ok(p) => Ok(Some(SecretString::new(p))),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(map_err(e)),
    }
}

fn raw_delete(service: &str, key: &SecretKey) -> Result<bool> {
    match entry(service, key)?.delete_credential() {
        Ok(()) => Ok(true),
        Err(keyring::Error::NoEntry) => Ok(false),
        Err(e) => Err(map_err(e)),
    }
}

impl SecretStore for Keychain {
    fn kind(&self) -> BackendKind {
        BackendKind::Keychain
    }

    fn state(&self) -> Result<BackendState> {
        Ok(BackendState::Ready)
    }

    fn set(&self, key: &SecretKey, value: &SecretString) -> Result<()> {
        let (service, key, value) = (self.service_name(), key.clone(), value.clone());
        BREAKER.run(OP_TIMEOUT, move || raw_set(&service, &key, &value))
    }

    fn get(&self, key: &SecretKey) -> Result<Option<SecretString>> {
        let (service, key) = (self.service_name(), key.clone());
        BREAKER.run(OP_TIMEOUT, move || raw_get(&service, &key))
    }

    fn delete(&self, key: &SecretKey) -> Result<bool> {
        let (service, key) = (self.service_name(), key.clone());
        BREAKER.run(OP_TIMEOUT, move || raw_delete(&service, &key))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs the real keychain round trip only if a working keychain exists on
    /// this machine; otherwise it reports that it skipped.
    #[test]
    fn real_keychain_round_trip_if_available() {
        if !real_keychain_tests_enabled() {
            eprintln!("SKIPPED real keychain test: set {REAL_KEYCHAIN_TESTS_ENV}=1 to run it");
            return;
        }
        if let Err(e) = Keychain::probe() {
            eprintln!("SKIPPED keychain test: not available here ({e})");
            return;
        }
        eprintln!("RAN keychain test against the real OS keychain");
        let kc = Keychain::with_service("nekoterm-test");
        let key = SecretKey::new(format!("test-{}", new_id()), "password");
        assert!(kc.get(&key).unwrap().is_none());
        kc.set(&key, &"s3cret \u{1F511}".into()).unwrap();
        assert_eq!(kc.get(&key).unwrap().unwrap().expose(), "s3cret \u{1F511}");
        kc.set(&key, &"changed".into()).unwrap();
        assert_eq!(kc.get(&key).unwrap().unwrap().expose(), "changed");
        assert!(kc.delete(&key).unwrap());
        assert!(!kc.delete(&key).unwrap());
        assert!(kc.get(&key).unwrap().is_none());
        kc.delete_keys(std::slice::from_ref(&key)).unwrap();
    }

    #[test]
    fn a_call_that_never_returns_ends_at_the_deadline_and_trips_the_breaker() {
        let g = Guard::new();
        let t = std::time::Instant::now();
        let r: Result<()> = g.run(Duration::from_millis(150), || {
            std::thread::sleep(Duration::from_secs(30));
            Ok(())
        });
        assert!(matches!(r, Err(Error::KeychainNotAnswering)), "{r:?}");
        assert!(t.elapsed() < Duration::from_secs(5));
        assert!(g.is_tripped());
        // Open breaker: fails at once and never runs the closure.
        let t = std::time::Instant::now();
        let ran = std::sync::Arc::new(AtomicBool::new(false));
        let ran2 = ran.clone();
        let r: Result<()> = g.run(Duration::from_secs(5), move || {
            ran2.store(true, Ordering::SeqCst);
            Ok(())
        });
        assert!(matches!(r, Err(Error::KeychainNotAnswering)));
        assert!(t.elapsed() < Duration::from_millis(100));
        assert!(!ran.load(Ordering::SeqCst));
        // The explicit retry path closes it again.
        g.reset();
        assert_eq!(g.run(Duration::from_secs(5), || Ok(7)).unwrap(), 7);
        assert!(!g.is_tripped());
    }

    #[test]
    fn a_slow_but_answering_call_does_not_trip_and_errors_pass_through() {
        let g = Guard::new();
        let r = g.run(Duration::from_secs(5), || {
            std::thread::sleep(Duration::from_millis(50));
            Ok(1)
        });
        assert_eq!(r.unwrap(), 1);
        let r: Result<()> = g.run(Duration::from_secs(5), || {
            Err(Error::Keychain("denied".into()))
        });
        assert!(matches!(r, Err(Error::Keychain(_))));
        assert!(!g.is_tripped());
        let r: Result<()> = g.run(Duration::from_secs(5), || panic!("boom"));
        assert!(matches!(r, Err(Error::Keychain(_))));
        assert!(!g.is_tripped());
    }

    #[test]
    fn error_mapping_hides_secret_bytes() {
        let e = map_err(keyring::Error::BadEncoding(b"leaky-secret".to_vec()));
        assert!(!format!("{e} {e:?}").contains("leaky"));
    }
}
