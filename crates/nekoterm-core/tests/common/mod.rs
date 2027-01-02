//! Shared fixture and helpers for the SSH integration tests.
#![allow(dead_code)]

use bytes::Bytes;
use futures_util::future::BoxFuture;
use nekoterm_core::ssh::*;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::mpsc;

pub mod hostile;
pub mod scripted_sftp;

pub struct Fx {
    pub dir: PathBuf,
    pub rt: String,
    pub bastion: String,
    pub inner: String,
    pub env: HashMap<String, String>,
}

impl Fx {
    pub fn port(&self, name: &str) -> u16 {
        self.env.get(name).and_then(|p| p.parse().ok()).unwrap_or(0)
    }
    pub fn key(&self, name: &str) -> PathBuf {
        self.dir.join("keys").join(name)
    }
    pub fn modern(&self) -> u16 {
        self.port("PORT_MODERN")
    }
    /// Run a command inside a fixture container.
    pub fn exec(&self, container: &str, cmd: &str) -> String {
        let out = Command::new(&self.rt)
            .args(["exec", container, "sh", "-c", cmd])
            .output();
        out.map(|o| String::from_utf8_lossy(&o.stdout).to_string())
            .unwrap_or_default()
    }
    pub fn host_pub(&self, ty: &str) -> String {
        std::fs::read_to_string(
            self.dir
                .join(format!("bastion/hostkeys/ssh_host_{ty}_key.pub")),
        )
        .unwrap_or_default()
    }
}

/// True when `NEKOTERM_SSH_TESTS=skip`: the docker-based tests are allowed to be skipped.
/// Anything else (including unset) means a missing fixture is a test failure, so a CI runner
/// without docker cannot pass the suite vacuously.
pub fn skip_allowed() -> bool {
    std::env::var("NEKOTERM_SSH_TESTS").is_ok_and(|v| v.eq_ignore_ascii_case("skip"))
}

/// Start (or reuse) the fixture. Without docker this panics (the test fails) unless
/// `NEKOTERM_SSH_TESTS=skip` is set, in which case it returns `None`.
pub fn fixture() -> Option<&'static Fx> {
    static FX: OnceLock<Option<Fx>> = OnceLock::new();
    FX.get_or_init(|| {
        let unavailable = |why: String| -> Option<Fx> {
            if skip_allowed() {
                eprintln!("SKIP (NEKOTERM_SSH_TESTS=skip): {why}");
                None
            } else {
                panic!("the SSH test fixture is unavailable: {why}\n(needs docker or podman, see tests/fixture/fixture.sh; set NEKOTERM_SSH_TESTS=skip to skip these tests on purpose)");
            }
        };
        // Skip means skip: do not start or probe a fixture at all. A fixture that starts
        // but is not reachable from this process (a CI job in a container) must not run.
        if skip_allowed() {
            return unavailable("skipped on request".into());
        }
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixture/fixture.sh");
        let out = match Command::new("bash").arg(&script).arg("start").output() {
            Ok(o) => o,
            Err(e) => return unavailable(format!("cannot run fixture.sh: {e}")),
        };
        if !out.status.success() {
            return unavailable(format!("fixture did not start: {}", String::from_utf8_lossy(&out.stderr)));
        }
        let env: HashMap<String, String> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| l.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())))
            .collect();
        let get = |k: &str| env.get(k).cloned();
        let (Some(dir), Some(rt), Some(bastion), Some(inner)) =
            (get("FIXTURE_DIR"), get("FIXTURE_RUNTIME"), get("BASTION_CONTAINER"), get("INNER_CONTAINER"))
        else {
            return unavailable("fixture.sh printed an incomplete environment".into());
        };
        Some(Fx { dir: PathBuf::from(dir), rt, bastion, inner, env })
    })
    .as_ref()
}

#[macro_export]
macro_rules! fx {
    () => {
        match common::fixture() {
            Some(f) => f,
            None => {
                eprintln!("SKIPPED (NEKOTERM_SSH_TESTS=skip): SSH fixture not used");
                return;
            }
        }
    };
}

/// Scripted answers; counts what was asked. Never prints secrets.
#[derive(Default)]
pub struct Script {
    pub passwords: Mutex<Vec<String>>,
    pub passphrase: Mutex<Option<String>>,
    pub kbd_answers: Mutex<Vec<String>>,
    pub accept_unknown: bool,
    pub accept_changed: bool,
    pub password_asked: AtomicU32,
    pub passphrase_asked: AtomicU32,
    pub kbd_rounds: AtomicU32,
    pub kbd_prompts: Mutex<Vec<(String, bool)>>,
    pub unknown_asked: AtomicUsize,
    pub unknown_session_only: std::sync::atomic::AtomicBool,
    pub changed_asked: AtomicUsize,
    pub last_fingerprint: Mutex<String>,
    pub stages: Mutex<Vec<String>>,
    pub kbd_requests: Mutex<Vec<KbdIntRequest>>,
    pub banners: Mutex<Vec<(Hop, Untrusted)>>,
    pub warnings: Mutex<Vec<String>>,
    pub changed_infos: Mutex<Vec<ChangedHostKey>>,
}

impl Script {
    pub fn new() -> Script {
        Script::default()
    }
    pub fn with_password(self, p: &str) -> Script {
        *self.passwords.lock().unwrap() = vec![p.to_string()];
        self
    }
    pub fn with_passphrase(self, p: &str) -> Script {
        *self.passphrase.lock().unwrap() = Some(p.to_string());
        self
    }
    pub fn with_kbd(self, a: &[&str]) -> Script {
        *self.kbd_answers.lock().unwrap() = a.iter().map(|s| s.to_string()).collect();
        self
    }
    pub fn accepting(mut self) -> Script {
        self.accept_unknown = true;
        self
    }
    pub fn accepting_changed(mut self) -> Script {
        self.accept_changed = true;
        self
    }
}

impl Prompter for Script {
    fn password(&self, _req: PasswordRequest) -> BoxFuture<'_, Option<Secret>> {
        self.password_asked.fetch_add(1, Ordering::SeqCst);
        let p = self.passwords.lock().unwrap().first().cloned();
        Box::pin(async move { p.map(Secret::new) })
    }
    fn key_passphrase(&self, _req: PassphraseRequest) -> BoxFuture<'_, Option<Secret>> {
        self.passphrase_asked.fetch_add(1, Ordering::SeqCst);
        let p = self.passphrase.lock().unwrap().clone();
        Box::pin(async move { p.map(Secret::new) })
    }
    fn keyboard_interactive(&self, req: KbdIntRequest) -> BoxFuture<'_, Option<Vec<Secret>>> {
        self.kbd_rounds.fetch_add(1, Ordering::SeqCst);
        self.kbd_requests.lock().unwrap().push(req.clone());
        for p in &req.prompts {
            self.kbd_prompts
                .lock()
                .unwrap()
                .push((p.text.as_str().to_string(), p.echo));
        }
        let a: Vec<String> = self.kbd_answers.lock().unwrap().clone();
        let texts: Vec<String> = req
            .prompts
            .iter()
            .map(|p| p.text.as_str().to_lowercase())
            .collect();
        Box::pin(async move {
            if a.is_empty() {
                return None;
            }
            // "needle=answer" entries answer prompts containing the needle; a bare entry answers everything.
            Some(
                texts
                    .iter()
                    .map(|t| {
                        let hit = a.iter().find_map(|e| {
                            e.split_once('=')
                                .filter(|(n, _)| t.contains(n))
                                .map(|(_, v)| v.to_string())
                        });
                        Secret::new(hit.unwrap_or_else(|| {
                            a.iter()
                                .find(|e| !e.contains('='))
                                .cloned()
                                .unwrap_or_default()
                        }))
                    })
                    .collect(),
            )
        })
    }
    fn confirm_unknown_host(&self, info: UnknownHost) -> BoxFuture<'_, bool> {
        self.unknown_asked.fetch_add(1, Ordering::SeqCst);
        self.unknown_session_only
            .store(info.session_only, Ordering::SeqCst);
        *self.last_fingerprint.lock().unwrap() = info.fingerprint;
        let a = self.accept_unknown;
        Box::pin(async move { a })
    }
    fn confirm_changed_host_key(&self, info: ChangedHostKey) -> BoxFuture<'_, bool> {
        self.changed_infos.lock().unwrap().push(info);
        self.changed_asked.fetch_add(1, Ordering::SeqCst);
        let a = self.accept_changed;
        Box::pin(async move { a })
    }
    fn progress(&self, p: Progress) {
        let s = match p {
            Progress::Connecting {
                host, hop, hops, ..
            } => format!("connecting {host} {}/{hops}", hop + 1),
            Progress::Handshake { .. } => "handshake".into(),
            Progress::Authenticating { method, .. } => format!("auth {method}"),
            Progress::PartialSuccess { .. } => "partial".into(),
            Progress::Banner { hop, text } => {
                self.banners.lock().unwrap().push((hop, text));
                "banner".into()
            }
            Progress::Warning(w) | Progress::HostKeyAdded(w) => {
                self.warnings.lock().unwrap().push(w.clone());
                format!("warning {w}")
            }
            Progress::SecurityKeyTouch { key_type, .. } => format!("sk-touch {key_type}"),
            Progress::SecurityKeyDone { .. } => "sk-done".into(),
            Progress::SecurityKeyQueued { .. } => "sk-queued".into(),
            Progress::Connected => "connected".into(),
        };
        self.stages.lock().unwrap().push(s);
    }
}

/// Options for the fixture host with a private known_hosts and no ambient keys or agent.
pub struct Opts {
    pub opts: ConnectOptions,
    pub kh: PathBuf,
    _tmp: tempfile::TempDir,
}

pub fn base_opts(fx: &Fx, port: u16, auth: &[AuthMethod]) -> Opts {
    let tmp = tempfile::tempdir().unwrap();
    let kh = tmp.path().join("known_hosts");
    let mut o = ConnectOptions::new("127.0.0.1", port, "tester");
    o.target.auth = auth.to_vec();
    o.target.identities_only = true;
    o.target.agent_socket = Some(PathBuf::from("/nonexistent/agent.sock"));
    o.known_hosts = Some(kh.clone());
    o.connect_timeout_secs = 10;
    o.keepalive_interval_secs = Some(5);
    let _ = fx;
    Opts {
        opts: o,
        kh,
        _tmp: tmp,
    }
}

pub fn key_opts(fx: &Fx, port: u16, key: &str) -> Opts {
    let mut o = base_opts(fx, port, &[AuthMethod::PublicKey]);
    o.opts.target.identity_files = vec![fx.key(key)];
    o
}

pub async fn connect(o: &ConnectOptions, p: &Arc<Script>) -> Result<SshConnection, SshError> {
    SshConnection::connect(o, p.clone() as Arc<dyn Prompter>).await
}

pub struct Sh {
    pub s: ShellSession,
    pub rx: mpsc::Receiver<ShellEvent>,
    pub buf: String,
    pub end: Option<ShellEnd>,
}

pub async fn shell(c: &SshConnection) -> Sh {
    let (s, rx) = c.open_shell(&c.shell_defaults()).await.expect("open shell");
    Sh {
        s,
        rx,
        buf: String::new(),
        end: None,
    }
}

impl Sh {
    pub async fn send(&self, text: &str) {
        assert!(self.s.write(Bytes::from(text.to_string())).await);
    }
    /// Read until `marker` appears in the accumulated output (or the shell ends / times out).
    pub async fn expect(&mut self, marker: &str, secs: u64) -> bool {
        self.expect_from(marker, 0, secs).await
    }
    /// Like `expect`, but only looks at output after byte offset `from`.
    pub async fn expect_from(&mut self, marker: &str, from: usize, secs: u64) -> bool {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
        while !self.buf[from..].contains(marker) {
            match tokio::time::timeout_at(deadline, self.rx.recv()).await {
                Ok(Some(ShellEvent::Data(d))) => self.buf.push_str(&String::from_utf8_lossy(&d)),
                Ok(Some(ShellEvent::EnvRefused(_))) => {}
                Ok(Some(ShellEvent::End(e))) => {
                    self.end = Some(e);
                    return self.buf[from..].contains(marker);
                }
                _ => return false,
            }
        }
        true
    }
    /// Wait for the terminal event.
    pub async fn end(&mut self, secs: u64) -> Option<ShellEnd> {
        if self.end.is_some() {
            return self.end.clone();
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
        loop {
            match tokio::time::timeout_at(deadline, self.rx.recv()).await {
                Ok(Some(ShellEvent::Data(d))) => self.buf.push_str(&String::from_utf8_lossy(&d)),
                Ok(Some(ShellEvent::EnvRefused(_))) => {}
                Ok(Some(ShellEvent::End(e))) => {
                    self.end = Some(e.clone());
                    return Some(e);
                }
                _ => return None,
            }
        }
    }
    /// Run a command and return what it printed (without the echoed command line).
    pub async fn run(&mut self, cmd: &str) -> String {
        let id = self.buf.len();
        self.send(&format!("{cmd}; echo __DO\"NE__\"\r")).await;
        assert!(
            self.expect_from("__DONE__", id, 15).await,
            "no output for `{cmd}`: {:?}",
            self.buf
        );
        let out = &self.buf[id..];
        let end = out.rfind("__DONE__").unwrap_or(out.len());
        let body = &out[..end];
        let after_echo = body.rfind("NE__\"").map_or(0, |i| i + 5);
        body[after_echo..]
            .trim_start_matches(['\r', '\n'])
            .replace('\r', "")
    }
}

pub fn rss_kb() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmRSS:"))
                .and_then(|l| l.split_whitespace().nth(1).and_then(|n| n.parse().ok()))
        })
        .unwrap_or(0)
}
