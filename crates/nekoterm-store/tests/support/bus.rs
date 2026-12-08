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
    /// Where the activation wrapper wrote the pid of the fake service the bus started.
    activated_pid_file: Option<std::path::PathBuf>,
}

impl Drop for Fake {
    fn drop(&mut self) {
        if let Some(s) = &mut self.svc {
            let _ = s.kill();
            let _ = s.wait();
        }
        // The fake service the bus started by activation (its pid file is in our temp dir, and
        // only the wrapper this test wrote could have made it).
        if let Some(pid) = self
            .activated_pid_file
            .as_ref()
            .and_then(|f| std::fs::read_to_string(f).ok())
            .and_then(|t| t.trim().parse::<u32>().ok())
        {
            let _ = Command::new("kill").arg(pid.to_string()).status();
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
    eprintln!("SKIPPED: {why} (this test did not run; with CI set it would fail instead)");
    None
}

impl Fake {
    /// Start a private bus and the fake service in `mode` (`"silent"`, `"dismiss"`,
    /// `"unlock-delay"` with the delay in seconds as `arg`, or `"none"`: the bus alone). `None` (after a message) when the tools are missing and
    /// `CI` is not set.
    pub fn start(mode: &str, arg: Option<&str>) -> Option<Fake> {
        Self::start_inner(mode, arg, None)
    }

    /// A private bus whose private service directory (inside the test's temp dir) has an
    /// activation file for `org.freedesktop.secrets` that runs the FAKE service in `unlock-delay`
    /// mode with no unlock delay, after sleeping `start_delay_secs` before it takes the name. The
    /// fake service is not started here: the bus starts it when something calls the name
    /// allowing auto-start. The real keyring cannot be activated (the Exec path is asserted to be
    /// inside the temp dir).
    pub fn start_activatable(start_delay_secs: f64) -> Option<Fake> {
        Self::start_inner("none", None, Some(start_delay_secs))
    }

    fn start_inner(mode: &str, arg: Option<&str>, activation: Option<f64>) -> Option<Fake> {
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
        let base_conf =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/private-bus.conf");
        let mut conf = base_conf.clone();
        let mut pid_file = None;
        if let Some(delay) = activation {
            pid_file = Some(Self::write_activation(&dir, delay));
            // The same configuration plus ONE service directory, private to this test.
            let services = dir.join("services");
            let text = std::fs::read_to_string(&base_conf).unwrap();
            let text = text.replace(
                "<auth>EXTERNAL</auth>",
                &format!(
                    "<auth>EXTERNAL</auth>\n  <servicedir>{}</servicedir>",
                    services.display()
                ),
            );
            assert!(text.contains("<servicedir>"));
            std::fs::create_dir_all(&services).unwrap();
            conf = dir.join("bus.conf");
            std::fs::write(&conf, text).unwrap();
        }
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
            activated_pid_file: None,
        };
        if fake.address.is_empty() {
            return unavailable("the private bus did not start");
        }
        if activation.is_some() {
            std::fs::write(fake.dir.join("address"), &fake.address).unwrap();
            fake.activated_pid_file = pid_file.clone();
            assert!(fake
                .activatable_names()
                .iter()
                .any(|n| n == "org.freedesktop.secrets"));
            return Some(fake);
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

    /// Write the activation file and its wrapper (both inside the temp dir) and check that the only
    /// thing the bus could start for the secret service is that wrapper.
    /// Called before the bus starts (it reads its service directory once); the wrapper learns the
    /// bus address from a file written once the bus is up.
    fn write_activation(dir: &std::path::Path, start_delay_secs: f64) -> std::path::PathBuf {
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/support/fake_secret_service.py");
        std::fs::create_dir_all(dir.join("services")).unwrap();
        let wrapper = dir.join("activate-secrets.sh");
        let pid_file = dir.join("activated.pid");
        let body = format!(
            "#!/bin/sh\necho $$ > '{pid}'\nDBUS_SESSION_BUS_ADDRESS=$(cat '{addr}')\n\
             export DBUS_SESSION_BUS_ADDRESS\n\
             export XDG_RUNTIME_DIR='{run}' HOME='{home}' XDG_DATA_HOME='{data}'\n\
             export FAKE_START_DELAY={delay}\nexec python3 '{script}' unlock-delay 0 >/dev/null 2>'{log}'\n",
            pid = pid_file.display(),
            log = dir.join("svc.log").display(),
            addr = dir.join("address").display(),
            run = dir.join("run").display(),
            home = dir.join("home").display(),
            data = dir.join("data").display(),
            delay = start_delay_secs,
            script = script.display(),
        );
        std::fs::write(&wrapper, body).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let file = format!(
            "[D-BUS Service]\nName=org.freedesktop.secrets\nExec={}\n",
            wrapper.display()
        );
        std::fs::write(dir.join("services/org.freedesktop.secrets.service"), &file).unwrap();
        // The only activation file on this bus, and what it runs lives inside the temp dir: the
        // real keyring (or anything outside) can never be what gets started.
        let exec = file
            .lines()
            .find_map(|l| l.strip_prefix("Exec="))
            .unwrap()
            .to_string();
        assert!(
            std::path::Path::new(&exec).starts_with(dir),
            "Exec path {exec} must be inside the test's temp dir {}",
            dir.display()
        );
        pid_file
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

    /// Does anything own `name` on this bus right now? (`None` when the bus cannot be asked.)
    pub fn name_has_owner(&self, name: &str) -> Option<bool> {
        let addr = self.address.parse::<zbus::Address>().ok()?;
        let conn = zbus::blocking::connection::Builder::address(addr)
            .and_then(|b| b.build())
            .ok()?;
        let proxy = zbus::blocking::fdo::DBusProxy::new(&conn).ok()?;
        let name = zbus::names::BusName::try_from(name).ok()?;
        proxy.name_has_owner(name).ok()
    }

    /// Ask the fake service to unlock its collection without a prompt (SIGUSR2).
    pub fn unlock_now(&self) {
        if let Some(s) = &self.svc {
            let _ = Command::new("kill")
                .args(["-USR2", &s.id().to_string()])
                .status();
        }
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

/// Set in the child process [`in_own_process`] starts; holds the private bus's address.
const OWN_PROCESS_BUS: &str = "NEKOTERM_TEST_PRIVATE_BUS";

/// Run the calling test, `test` (its exact name), alone in a child process of this test binary
/// whose session bus is the private one `start` makes, given at spawn. A test file with several
/// cases uses this instead of setting `DBUS_SESSION_BUS_ADDRESS` in its own process: there other
/// test threads read the environment while it changes, the `keyring` crate keeps the first
/// case's bus connection for the whole process, and the keychain's process-wide state (breaker,
/// probe outcome, activation timeout) would carry from one case to the next.
///
/// `true` in the child: the caller goes on with the test body. `false` in the parent, after the
/// child passed (or when the bus cannot be started, after the skip message): the caller returns.
pub fn in_own_process(test: &str, start: impl FnOnce() -> Option<Fake>) -> bool {
    if let Ok(address) = std::env::var(OWN_PROCESS_BUS) {
        assert_eq!(
            std::env::var("DBUS_SESSION_BUS_ADDRESS").ok().as_deref(),
            Some(address.as_str()),
            "the child must be on the private bus"
        );
        return true;
    }
    let Some(fake) = start() else {
        return false;
    };
    let out = Command::new(std::env::current_exe().expect("test binary"))
        .args([test, "--exact", "--nocapture", "--test-threads=1"])
        .env("DBUS_SESSION_BUS_ADDRESS", &fake.address)
        .env(OWN_PROCESS_BUS, &fake.address)
        .output()
        .expect("start the test in its own process");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.status.success(),
        "{test} failed in its own process:\n{text}"
    );
    assert!(
        text.contains("1 passed"),
        "{test} did not run in its own process:\n{text}"
    );
    drop(fake);
    false
}
