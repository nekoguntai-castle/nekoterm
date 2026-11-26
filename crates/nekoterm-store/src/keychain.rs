//! OS keychain backend (macOS Keychain, Windows Credential Manager, Linux
//! Secret Service via D-Bus) through the `keyring` crate.
//!
//! Entries are stored under service `nekoterm`, user `<owner>/<slot>`.
//! Keychains cannot be enumerated here, so cleanup iterates the known slots.

use keyring::Entry;

use crate::error::{Error, Result};
use crate::secrets::{BackendKind, BackendState, SecretKey, SecretStore, SecretString};
use crate::util::new_id;

const SERVICE: &str = "nekoterm";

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

    fn entry(&self, key: &SecretKey) -> Result<Entry> {
        let service = if self.service.is_empty() {
            SERVICE
        } else {
            &self.service
        };
        Entry::new(service, &format!("{}/{}", key.owner, key.slot)).map_err(map_err)
    }

    /// Check that the keychain really works here by writing, reading back and
    /// deleting a throw-away entry. Errors mean "use the vault instead".
    pub fn probe() -> Result<()> {
        let kc = Keychain::with_service("nekoterm-probe");
        let key = SecretKey::new(format!("probe-{}", new_id()), "probe");
        let value = SecretString::new("probe-value");
        kc.set(&key, &value)?;
        let back = kc.get(&key);
        let _ = kc.delete(&key);
        match back? {
            Some(v) if v == value => Ok(()),
            _ => Err(Error::KeychainUnavailable(
                "probe entry did not read back".into(),
            )),
        }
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
        self.entry(key)?
            .set_password(value.expose())
            .map_err(map_err)
    }

    fn get(&self, key: &SecretKey) -> Result<Option<SecretString>> {
        match self.entry(key)?.get_password() {
            Ok(p) => Ok(Some(SecretString::new(p))),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(map_err(e)),
        }
    }

    fn delete(&self, key: &SecretKey) -> Result<bool> {
        match self.entry(key)?.delete_credential() {
            Ok(()) => Ok(true),
            Err(keyring::Error::NoEntry) => Ok(false),
            Err(e) => Err(map_err(e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs the real keychain round trip only if a working keychain exists on
    /// this machine; otherwise it reports that it skipped.
    #[test]
    fn real_keychain_round_trip_if_available() {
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
    fn error_mapping_hides_secret_bytes() {
        let e = map_err(keyring::Error::BadEncoding(b"leaky-secret".to_vec()));
        assert!(!format!("{e} {e:?}").contains("leaky"));
    }
}
