//! Shared by the keychain integration tests: a private D-Bus session bus and the fake secret
//! service (`fake_secret_service.py`) on it, so the real keyring is never touched.
//!
//! Where `dbus-dev` tools are missing the test is skipped with a message, **except** when the
//! `CI` environment variable is set: there a missing tool is a failure, so the test cannot go
//! quietly unrun (`scripts/ci/apt-deps.sh` installs `dbus`, `python3-dbus`, `python3-gi`).

#![allow(dead_code)]
#![cfg(target_os = "linux")]

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};

pub struct Fake {
    pub address: String,
    bus: Child,
    svc: Option<Child>,
    /// Private `XDG_RUNTIME_DIR` / `HOME` / `XDG_DATA_HOME` of the bus and the service.
    dir: std::path::PathBuf,
}

impl Drop for Fake {
    fn drop(&mut self) {
        if let Some(s) = &mut self.svc {
            let _ = s.kill();
            let _ = s.wait();
        }
        let _ = self.bus.kill();
        let _ = self.bus.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

static COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn first_line(child: &mut Child) -> Option<String> {
    let out = child.stdout.take()?;
    let mut line = String::new();
    BufReader::new(out).read_line(&mut line).ok()?;
    Some(line.trim().to_string())
}

fn unavailable(why: &str) -> Option<Fake> {
    if std::env::var_os("CI").is_some() {
        panic!(
            "{why}; this test must not be skipped in CI (install dbus, python3-dbus, python3-gi)"
        );
    }
    eprintln!("SKIPPED: {why}");
    None
}

impl Fake {
    /// Start a private bus and the fake service in `mode` (`"silent"`, `"dismiss"`,
    /// `"unlock-delay"` with the delay in seconds as `arg`, or `"none"`: the bus alone). `None` (after a message) when the tools are missing and
    /// `CI` is not set.
    pub fn start(mode: &str, arg: Option<&str>) -> Option<Fake> {
        // A private runtime directory, home and data directory: nothing the bus or the fake
        // service starts can see the developer's keyring files or runtime directory.
        let dir = std::env::temp_dir().join(format!(
            "nekoterm-kc-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        if std::fs::create_dir_all(dir.join("run")).is_err()
            || std::fs::create_dir_all(dir.join("home")).is_err()
            || std::fs::create_dir_all(dir.join("data")).is_err()
        {
            return unavailable("could not create a private runtime directory");
        }
        {
            use std::os::unix::fs::PermissionsExt;
            let _ =
                std::fs::set_permissions(dir.join("run"), std::fs::Permissions::from_mode(0o700));
        }
        // The private bus configuration has no service directories at all (see the file), so
        // the bus can never activate a real keyring.
        let conf =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/private-bus.conf");
        let Ok(mut bus) = Command::new("dbus-daemon")
            .arg(format!("--config-file={}", conf.display()))
            .args(["--nofork", "--print-address"])
            .env("XDG_RUNTIME_DIR", dir.join("run"))
            .env("HOME", dir.join("home"))
            .env("XDG_DATA_HOME", dir.join("data"))
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        else {
            let _ = std::fs::remove_dir_all(&dir);
            return unavailable("dbus-daemon not found");
        };
        let address = first_line(&mut bus).unwrap_or_default();
        let mut fake = Fake {
            address,
            bus,
            svc: None,
            dir,
        };
        if fake.address.is_empty() {
            return unavailable("the private bus did not start");
        }
        // Prove the bus cannot start anything: no activatable org.freedesktop.secrets.
        assert!(
            !fake
                .activatable_names()
                .iter()
                .any(|n| n.contains("secrets")),
            "the private test bus must have no activatable secret service"
        );
        if mode == "none" {
            // A bus with no secret service on it at all (and none that could be started).
            return Some(fake);
        }
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/support/fake_secret_service.py");
        let mut cmd = Command::new("python3");
        cmd.arg(&script).arg(mode);
        if let Some(a) = arg {
            cmd.arg(a);
        }
        let Ok(mut svc) = cmd
            .env("DBUS_SESSION_BUS_ADDRESS", &fake.address)
            .env("XDG_RUNTIME_DIR", fake.dir.join("run"))
            .env("HOME", fake.dir.join("home"))
            .env("XDG_DATA_HOME", fake.dir.join("data"))
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        else {
            return unavailable("python3 not found");
        };
        let ready = first_line(&mut svc).unwrap_or_default();
        fake.svc = Some(svc);
        if ready != "ready" {
            return unavailable(
                "the fake secret service needs python3-dbus, python3-gi and openssl",
            );
        }
        Some(fake)
    }

    /// The names this bus could start on demand (must be empty of any secret service).
    pub fn activatable_names(&self) -> Vec<String> {
        let Ok(addr) = self.address.parse::<zbus::Address>() else {
            return Vec::new();
        };
        let Ok(conn) = zbus::blocking::connection::Builder::address(addr).and_then(|b| b.build())
        else {
            return Vec::new();
        };
        let Ok(proxy) = zbus::blocking::fdo::DBusProxy::new(&conn) else {
            return Vec::new();
        };
        proxy
            .list_activatable_names()
            .map(|v| v.into_iter().map(|n| n.to_string()).collect())
            .unwrap_or_default()
    }

    /// Ask the fake service to lock its collection again (SIGUSR1).
    pub fn relock(&self) {
        if let Some(s) = &self.svc {
            let _ = Command::new("kill")
                .args(["-USR1", &s.id().to_string()])
                .status();
        }
    }
}
