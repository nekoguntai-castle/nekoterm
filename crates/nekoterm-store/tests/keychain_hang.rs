//! Regression test for a desktop secret service that is running but never answers (seen with a
//! wedged gnome-keyring): every keychain call used to block for ever. This test starts its own
//! private session bus and a fake service on it (`tests/support/silent_secret_service.py`), so the
//! real keyring is never touched. It is skipped, with a message, where `dbus-daemon` or the
//! Python D-Bus bindings are missing, and on non-Linux systems.

#![cfg(target_os = "linux")]

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use nekoterm_store::keychain::{self, Keychain, PROBE_TIMEOUT};
use nekoterm_store::secrets::{BackendKind, SecretKey, SecretStore};
use nekoterm_store::settings::SecretBackendChoice;
use nekoterm_store::{Error, Store};

struct Children(Vec<Child>);
impl Drop for Children {
    fn drop(&mut self) {
        for c in &mut self.0 {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn first_line(child: &mut Child) -> Option<String> {
    let out = child.stdout.take()?;
    let mut line = String::new();
    BufReader::new(out).read_line(&mut line).ok()?;
    Some(line.trim().to_string())
}

#[test]
fn a_silent_secret_service_ends_within_the_timeout_with_a_distinct_error() {
    let mut kids = Children(Vec::new());
    let Ok(mut bus) = Command::new("dbus-daemon")
        .args(["--session", "--nofork", "--print-address"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        eprintln!("SKIPPED: dbus-daemon not found");
        return;
    };
    let address = first_line(&mut bus).unwrap_or_default();
    kids.0.push(bus);
    if address.is_empty() {
        eprintln!("SKIPPED: the private bus did not start");
        return;
    }
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/support/silent_secret_service.py");
    let Ok(mut svc) = Command::new("python3")
        .arg(&script)
        .env("DBUS_SESSION_BUS_ADDRESS", &address)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        eprintln!("SKIPPED: python3 not found");
        return;
    };
    let ready = first_line(&mut svc).unwrap_or_default();
    kids.0.push(svc);
    if ready != "ready" {
        eprintln!("SKIPPED: the fake secret service needs python3-dbus and python3-gi");
        return;
    }
    // This test file holds only this test, so setting the process environment is safe.
    std::env::set_var("DBUS_SESSION_BUS_ADDRESS", &address);

    // The probe ends at its deadline with the distinct error.
    let t = Instant::now();
    let r = Keychain::probe();
    let took = t.elapsed();
    assert!(matches!(r, Err(Error::KeychainNotAnswering)), "{r:?}");
    assert!(
        took >= PROBE_TIMEOUT - Duration::from_millis(200) && took < PROBE_TIMEOUT * 3,
        "probe took {took:?}"
    );
    assert!(keychain::not_answering());

    // Circuit breaker: every later call fails at once, with no new waiting thread.
    let kc = Keychain::new();
    let key = SecretKey::new("owner", "password");
    let t = Instant::now();
    assert!(matches!(kc.get(&key), Err(Error::KeychainNotAnswering)));
    assert!(matches!(
        kc.set(&key, &"x".into()),
        Err(Error::KeychainNotAnswering)
    ));
    assert!(matches!(kc.delete(&key), Err(Error::KeychainNotAnswering)));
    assert!(t.elapsed() < Duration::from_millis(500));

    // A store with the keychain chosen reports it instead of handing out a handle.
    let store = Store::open_in_memory().unwrap();
    store
        .update_settings(|s| s.secret_backend = SecretBackendChoice::Keychain)
        .unwrap();
    assert!(matches!(
        store.secret_store(),
        Err(Error::KeychainNotAnswering)
    ));
    // Automatic uses the vault meanwhile, but persists that only once a vault exists.
    store
        .update_settings(|s| s.secret_backend = SecretBackendChoice::Auto)
        .unwrap();
    assert_eq!(store.secret_store().unwrap().kind(), BackendKind::Vault);
    assert_eq!(store.settings().unwrap().secret_backend_resolved, None);
    store.vault().init("master").unwrap();
    assert_eq!(store.secret_store().unwrap().kind(), BackendKind::Vault);
    assert_eq!(
        store.settings().unwrap().secret_backend_resolved,
        Some(BackendKind::Vault)
    );
    // The vault is not affected.
    store
        .update_settings(|s| s.secret_backend = SecretBackendChoice::Vault)
        .unwrap();
    assert!(store.secret_store().is_ok());

    // The explicit retry closes the breaker, probes again, and (the service still silent) trips it
    // again within the deadline.
    let t = Instant::now();
    let r = Keychain::retry_probe();
    assert!(matches!(r, Err(Error::KeychainNotAnswering)), "{r:?}");
    assert!(t.elapsed() < PROBE_TIMEOUT * 3);
    assert!(keychain::not_answering());
}
