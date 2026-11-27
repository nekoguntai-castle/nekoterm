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
}

impl Drop for Fake {
    fn drop(&mut self) {
        if let Some(s) = &mut self.svc {
            let _ = s.kill();
            let _ = s.wait();
        }
        let _ = self.bus.kill();
        let _ = self.bus.wait();
    }
}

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
    /// Start a private bus and the fake service in `mode` (`"silent"` or `"unlock-delay"` with
    /// the delay in seconds as `arg`). `None` (after a message) when the tools are missing and
    /// `CI` is not set.
    pub fn start(mode: &str, arg: Option<&str>) -> Option<Fake> {
        let Ok(mut bus) = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        else {
            return unavailable("dbus-daemon not found");
        };
        let address = first_line(&mut bus).unwrap_or_default();
        let mut fake = Fake {
            address,
            bus,
            svc: None,
        };
        if fake.address.is_empty() {
            return unavailable("the private bus did not start");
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

    /// Ask the fake service to lock its collection again (SIGUSR1).
    pub fn relock(&self) {
        if let Some(s) = &self.svc {
            let _ = Command::new("kill")
                .args(["-USR1", &s.id().to_string()])
                .status();
        }
    }
}
