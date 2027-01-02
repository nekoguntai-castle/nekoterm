//! Starting `mosh-server` and an Eternal Terminal session over SSH, against real servers in Docker
//! (tests/fixture/resilient-fixture.sh). A missing fixture fails the tests unless `NEKOTERM_RESILIENT_TESTS=skip`.
#![cfg(feature = "resilient")]

mod common;

use common::{Script, connect};
use nekoterm_core::resilient::bootstrap::{
    Bind, StartError, StartRequest, Started, Transport, start,
};
use nekoterm_core::ssh::{AuthMethod, ConnectOptions, SshConnection};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

struct Fixture {
    env: HashMap<String, String>,
}

impl Fixture {
    fn get(&self, name: &str) -> &str {
        self.env.get(name).map_or("", |v| v)
    }

    fn port(&self, name: &str) -> u16 {
        self.get(name).parse().expect("a port")
    }

    /// Run a script in the container as root and return what it printed.
    fn sh(&self, script: &str) -> String {
        let out = Command::new(self.get("FIXTURE_RUNTIME"))
            .args(["exec", self.get("RESILIENT_CONTAINER"), "sh", "-c", script])
            .output()
            .expect("the container runtime");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// Run a script as the tester, who may read its own processes.
    fn as_tester(&self, script: &str) -> String {
        let out = Command::new(self.get("FIXTURE_RUNTIME"))
            .args([
                "exec",
                "-u",
                "tester",
                self.get("RESILIENT_CONTAINER"),
                "sh",
                "-c",
                script,
            ])
            .output()
            .expect("the container runtime");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// An executable script for the tester, at `/tmp/<name>`.
    fn script(&self, name: &str, body: &str) -> String {
        let path = format!("/tmp/{name}");
        self.sh(&format!(
            "cat > '{path}' <<'SCRIPT'\n#!/bin/sh\n{body}\nSCRIPT\nchmod 755 '{path}'"
        ));
        path
    }

    async fn connect(&self) -> SshConnection {
        let dir = PathBuf::from(self.get("FIXTURE_DIR"));
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut o = ConnectOptions::new("127.0.0.1", self.port("PORT_SSH"), "tester");
        o.target.auth = vec![AuthMethod::PublicKey];
        o.target.identities_only = true;
        o.target.identity_files = vec![dir.join("keys/id_ed25519")];
        o.target.agent_socket = Some(PathBuf::from("/nonexistent/agent.sock"));
        o.known_hosts = Some(tmp.path().join("known_hosts"));
        o.connect_timeout_secs = 10;
        connect(&o, &Arc::new(Script::new().accepting()))
            .await
            .expect("connect")
    }
}

fn fixture() -> Option<&'static Fixture> {
    static FIXTURE: OnceLock<Option<Fixture>> = OnceLock::new();
    FIXTURE
        .get_or_init(|| {
            if std::env::var("NEKOTERM_RESILIENT_TESTS").is_ok_and(|v| v == "skip") {
                eprintln!("SKIP (NEKOTERM_RESILIENT_TESTS=skip)");
                return None;
            }
            let script =
                Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixture/resilient-fixture.sh");
            let out = Command::new("bash")
                .arg(script)
                .arg("start")
                .output()
                .expect("bash");
            assert!(
                out.status.success(),
                "the fixture did not start (NEKOTERM_RESILIENT_TESTS=skip skips these tests): {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let env = String::from_utf8_lossy(&out.stdout)
                .lines()
                .filter_map(|l| l.split_once('=').map(|(k, v)| (k.into(), v.into())))
                .collect();
            Some(Fixture { env })
        })
        .as_ref()
}

macro_rules! fx {
    () => {
        match fixture() {
            Some(f) => f,
            None => return,
        }
    };
}

fn request(f: &Fixture, transport: Transport) -> StartRequest<'_> {
    StartRequest {
        transport,
        server_path: None,
        udp_ports: (f.port("UDP_LOW"), f.port("UDP_HIGH")),
        bind: Bind::SshAddress,
        term: "xterm-256color",
        env: &[],
        command: None,
    }
}

async fn go(conn: &SshConnection, r: &StartRequest<'_>) -> Result<Started, StartError> {
    start(conn, r, Arc::new(AtomicBool::new(false))).await
}

/// Wait until a script in the container prints something.
async fn wait_output(f: &Fixture, script: &str) -> String {
    for _ in 0..100 {
        let out = f.sh(script);
        if !out.trim().is_empty() {
            return out;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    String::new()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mosh_server_outlives_the_ssh_connection() {
    let f = fx!();
    let conn = f.connect().await;
    let env = [("NK_TEST".to_string(), "it's a $HOME \\ value".to_string())];
    let mut r = request(f, Transport::Mosh);
    r.env = &env;
    r.command = Some("printf '%s' \"$NK_TEST\" > /tmp/nk-env; sleep 60");
    let started = go(&conn, &r).await.expect("start");
    let Started::Mosh { port, .. } = started else {
        panic!("{started:?}");
    };
    assert!((f.port("UDP_LOW")..=f.port("UDP_HIGH")).contains(&port));
    drop(conn);
    // Seen on mosh 1.4.0: the command waits for the first client, so it is the server's own command line and
    // environment that show what arrived.
    let mut seen = String::new();
    for _ in 0..50 {
        seen = f.as_tester(
            "for p in $(pgrep -n -f '[m]osh-server.*NK_TEST'); do tr '\\0' '\\n' </proc/$p/environ | grep ^NK_TEST=; tr '\\0' '\\n' </proc/$p/cmdline; done",
        );
        if seen.contains("NK_TEST=") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(seen.contains("NK_TEST=it's a $HOME \\ value\n"), "{seen}");
    assert!(
        seen.contains("\nsh\n-c\nprintf '%s' \"$NK_TEST\" > /tmp/nk-env; sleep 60\n"),
        "{seen}"
    );
    // Still listening, and on the address SSH came in on, not on every address.
    let listening = f.sh(&format!(
        "awk '{{print $2}}' /proc/net/udp | grep -i ':{port:04X}$'"
    ));
    assert!(!listening.trim().is_empty(), "nothing listens on {port}");
    assert!(!listening.contains("00000000:"), "{listening}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_path_with_spaces_and_quotes_is_run() {
    let f = fx!();
    f.sh("mkdir -p '/tmp/nk dir' && ln -sf /usr/bin/mosh-server \"/tmp/nk dir/mosh server's\"");
    let conn = f.connect().await;
    let mut r = request(f, Transport::Mosh);
    r.server_path = Some("/tmp/nk dir/mosh server's");
    r.command = Some("sleep 30");
    assert!(matches!(go(&conn, &r).await, Ok(Started::Mosh { .. })));
}

#[tokio::test(flavor = "multi_thread")]
async fn noise_before_the_line_does_not_matter_and_the_locale_is_retried() {
    let f = fx!();
    let conn = f.connect().await;
    // Refuses the first locale the way mosh-server does, and starts for the second one with noise before it.
    let picky = f.script(
        "nk-picky",
        "case \"$*\" in *LANG=C.UTF-8*) echo 'mosh-server needs a UTF-8 native locale to run.' >&2; exit 1;; esac\n\
         echo 'Welcome to the fixture'; printf 'MOSH CONNECT 12\\n'; echo 'MOSH CONNECT 60001 MDEyMzQ1Njc4OWFiY2RlZg'",
    );
    let mut r = request(f, Transport::Mosh);
    r.server_path = Some(&picky);
    assert!(matches!(
        go(&conn, &r).await,
        Ok(Started::Mosh { port: 60001, .. })
    ));
    let never = f.script(
        "nk-no-locale",
        "echo 'mosh-server needs a UTF-8 native locale to run.' >&2; exit 1",
    );
    r.server_path = Some(&never);
    assert!(matches!(go(&conn, &r).await, Err(StartError::NoUtf8Locale)));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_server_and_a_busy_port_are_told_apart() {
    let f = fx!();
    let conn = f.connect().await;
    let mut r = request(f, Transport::Mosh);
    r.server_path = Some("/nonexistent/mosh-server");
    assert!(matches!(
        go(&conn, &r).await,
        Err(StartError::NotFound {
            program: "mosh-server"
        })
    ));
    // One port for two servers: the second one says why it cannot have it.
    let port = f.port("UDP_HIGH");
    let mut r = request(f, Transport::Mosh);
    r.udp_ports = (port, port);
    r.command = Some("sleep 20");
    // A run before this one may have left its server on the port.
    f.sh(&format!("pkill -f -- '[-]p {port} --'; sleep 0.5"));
    assert!(matches!(go(&conn, &r).await, Ok(Started::Mosh { .. })));
    let busy = go(&conn, &r).await;
    let Err(StartError::Exit { stderr, .. }) = &busy else {
        panic!("{busy:?}");
    };
    assert!(!stderr.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn eternal_terminal_starts_and_says_when_its_service_is_down() {
    let f = fx!();
    let conn = f.connect().await;
    let r = request(f, Transport::Et);
    let started = go(&conn, &r).await.expect("start");
    let Started::Et { creds } = &started else {
        panic!("{started:?}");
    };
    assert_eq!(creds.id.len(), 16);
    // The server made its own key: ours, visible in its process list, is not it.
    assert!(!creds.id.starts_with("XXX"));
    assert!(!format!("{started:?}").contains(&creds.id));

    let mut missing = request(f, Transport::Et);
    missing.server_path = Some("/nonexistent/etterminal");
    assert!(matches!(
        go(&conn, &missing).await,
        Err(StartError::NotFound {
            program: "etterminal"
        })
    ));

    f.sh("pkill -x etserver; sleep 0.5");
    let down = go(&conn, &r).await;
    f.sh("setsid etserver --cfgfile=/etc/et.cfg >/tmp/etserver.out 2>&1 &");
    assert!(matches!(down, Err(StartError::DaemonDown)), "{down:?}");
    wait_output(f, "pgrep -x etserver").await;
}
