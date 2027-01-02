//! "Test connection": run the whole connect + authenticate sequence without opening a tab
//! and report what happened. Unknown or changed host keys are never accepted (and
//! known_hosts is never written); the fingerprint is reported instead.

use super::mapping::describe_spec;
use super::prompter::{SavedSecrets, SavedSecretsPrompter, SharedCapture};
use futures::channel::oneshot;
use futures::future::BoxFuture;
use nekoterm_core::ssh::{
    ChangedHostKey, ConnectOptions, ForwardState, KbdIntRequest, PassphraseRequest,
    PasswordRequest, Progress, Prompter, Secret, SessionHostKeys, SshConnection, UnknownHost,
    runtime,
};
use nekoterm_store::Store;
use nekoterm_store::lease::{LockToken, LockWatch};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TestReport {
    pub ok: bool,
    pub elapsed_ms: u64,
    /// Progress lines, in order.
    pub steps: Vec<String>,
    /// `SshError` text; never contains secrets.
    pub error: Option<String>,
    /// The fingerprint of an unknown or changed host key that was refused.
    pub host_key: Option<String>,
    /// What the test could not supply, for example "a password for u@h (none saved)".
    pub needs: Vec<String>,
    /// Startup forwards: (description, outcome text).
    pub forwards: Vec<(String, String)>,
}

#[derive(Default)]
struct Notes {
    steps: Vec<String>,
    host_key: Option<String>,
    needs: Vec<String>,
}

/// Refuses everything that needs the user, and records why.
struct TestPrompter {
    notes: Arc<Mutex<Notes>>,
}

impl TestPrompter {
    fn note<R>(&self, f: impl FnOnce(&mut Notes) -> R) -> R {
        f(&mut self
            .notes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner))
    }
}

impl Prompter for TestPrompter {
    fn password(&self, req: PasswordRequest) -> BoxFuture<'_, Option<Secret>> {
        let what = if req.attempt > 1 {
            format!(
                "a different password for {}@{} (the saved one was refused)",
                req.hop.user,
                req.hop.describe()
            )
        } else {
            format!(
                "a password for {}@{} (none saved)",
                req.hop.user,
                req.hop.describe()
            )
        };
        self.note(|n| n.needs.push(what));
        Box::pin(async { None })
    }

    fn key_passphrase(&self, req: PassphraseRequest) -> BoxFuture<'_, Option<Secret>> {
        let what = format!("the passphrase of {} (none saved)", req.key_path.display());
        self.note(|n| n.needs.push(what));
        Box::pin(async { None })
    }

    fn keyboard_interactive(&self, req: KbdIntRequest) -> BoxFuture<'_, Option<Vec<Secret>>> {
        let what = format!("keyboard-interactive answers from {}", req.hop.describe());
        self.note(|n| n.needs.push(what));
        Box::pin(async { None })
    }

    fn confirm_unknown_host(&self, info: UnknownHost) -> BoxFuture<'_, bool> {
        let line = format!(
            "{} {} (unknown host {})",
            info.key_type,
            info.fingerprint,
            info.hop.describe()
        );
        self.note(|n| {
            n.host_key = Some(line);
            n.steps.push(
                "The host key is not in known_hosts. Connect once from a tab to trust it.".into(),
            );
        });
        Box::pin(async { false })
    }

    fn confirm_changed_host_key(&self, info: ChangedHostKey) -> BoxFuture<'_, bool> {
        let line = format!(
            "{} {} (CHANGED host key for {})",
            info.key_type,
            info.new_fingerprint,
            info.hop.describe()
        );
        self.note(|n| {
            n.host_key = Some(line);
            n.steps.push(
                "The host key differs from known_hosts. Connect from a tab to review it.".into(),
            );
        });
        Box::pin(async { false })
    }

    fn progress(&self, p: Progress) {
        let line = match p {
            Progress::Connecting {
                host,
                port,
                hop,
                hops,
            } if hops > 1 => format!("Connecting to {host}:{port} (hop {} of {hops})", hop + 1),
            Progress::Connecting { host, port, .. } => format!("Connecting to {host}:{port}"),
            Progress::Handshake { host } => format!("Negotiating encryption with {host}"),
            Progress::Authenticating { user, method } => {
                format!("Authenticating as {user} ({method})")
            }
            Progress::PartialSuccess { .. } => {
                "Accepted; the server wants another login method too".to_string()
            }
            Progress::Banner { hop, .. } => {
                format!("{} sent a login banner (not shown)", hop.describe())
            }
            Progress::Warning(w) | Progress::HostKeyAdded(w) => format!("Warning: {w}"),
            Progress::SecurityKeyTouch {
                hop,
                key_type,
                fingerprint,
                ..
            } => format!(
                "Waiting for security key touch on {} ({key_type}, {fingerprint})",
                hop.describe()
            ),
            Progress::SecurityKeyDone { .. } => "Security key touch finished".to_string(),
            Progress::SecurityKeyQueued { hop } => format!(
                "Waiting for another connection's security-key touch ({})",
                hop.describe()
            ),
            Progress::Connected => "Authenticated".to_string(),
        };
        self.note(|n| n.steps.push(line));
    }
}

/// The options a test connects with: a private connection, so a host key accepted under
/// `StrictHostKeyChecking accept-new` or `no` stays in memory and the test never writes
/// `known_hosts` (a test of an unsaved host must not trust it for later). A set that was already
/// there stays. Pure.
fn private_for_test(mut options: ConnectOptions) -> ConnectOptions {
    options
        .session_trust
        .get_or_insert_with(|| Arc::new(SessionHostKeys::new()));
    options
}

/// Connect, authenticate, report startup forwards, disconnect. Must run on the SSH runtime
/// (use [`start_test`] from UI code). Saved secrets answer the prompts; nothing else does.
pub async fn test_connection(options: ConnectOptions, saved: SavedSecrets) -> TestReport {
    let options = private_for_test(options);
    let started = Instant::now();
    let notes = Arc::new(Mutex::new(Notes::default()));
    let capture: SharedCapture = Arc::default();
    let inner = Arc::new(TestPrompter {
        notes: notes.clone(),
    });
    let prompter = Arc::new(SavedSecretsPrompter::new(
        inner,
        saved,
        capture,
        super::prompter::password_hops(&options),
    ));
    let mut report = TestReport::default();
    match SshConnection::connect(&options, prompter).await {
        Ok(conn) => {
            report.ok = true;
            for f in conn.forwards() {
                let outcome = match f.state {
                    ForwardState::Failed => format!(
                        "failed: {}",
                        f.last_error.unwrap_or_else(|| "unknown error".into())
                    ),
                    ForwardState::Active => format!("ok (port {})", f.bound_port),
                    ForwardState::Stopped => "stopped".to_string(),
                };
                report.forwards.push((describe_spec(&f.spec), outcome));
            }
            conn.disconnect().await;
        }
        Err(e) => report.error = Some(e.to_string()),
    }
    let mut n = notes
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    report.steps = std::mem::take(&mut n.steps);
    report.host_key = n.host_key.take();
    report.needs = std::mem::take(&mut n.needs);
    report.elapsed_ms = started.elapsed().as_millis() as u64;
    report
}

/// A running test. Dropping it aborts the connection attempt (closing the editor cancels the test),
/// and so does the vault locking while it runs (invariant 1, `nekoterm_store::lease`).
pub struct TestRun {
    pub rx: oneshot::Receiver<TestReport>,
    /// Set when the test was stopped because the vault locked.
    pub stopped_by_lock: Arc<AtomicBool>,
    _guard: TestGuard,
}

impl TestRun {
    /// Split into the receiver and the guard that keeps the test alive.
    pub fn into_parts(self) -> (oneshot::Receiver<TestReport>, TestGuard) {
        (self.rx, self._guard)
    }
}

pub struct TestGuard {
    abort: Option<tokio::task::AbortHandle>,
    _watch: Option<Arc<LockWatch>>,
}

impl Drop for TestGuard {
    fn drop(&mut self) {
        if let Some(a) = &self.abort {
            a.abort();
        }
    }
}

/// Start a test on the shared SSH runtime; the receiver yields the report when it is done
/// (it yields a failed report if the runtime cannot start, and is cancelled if the test is
/// aborted). `lock`: the store and the lock token the secrets in `saved` were decrypted under.
pub fn start_test(
    options: ConnectOptions,
    saved: SavedSecrets,
    lock: Option<(&Store, LockToken)>,
) -> TestRun {
    let (tx, rx) = oneshot::channel();
    let stopped_by_lock = Arc::new(AtomicBool::new(false));
    let spawned = runtime::spawn(async move {
        let r = test_connection(options, saved).await;
        let _ = tx.send(r);
    });
    let (abort, watch) = match spawned {
        Ok(h) => {
            let abort = h.abort_handle();
            let watch = lock.map(|(store, token)| {
                let (a, flag) = (abort.clone(), stopped_by_lock.clone());
                store.watch_lock(&token, move || {
                    flag.store(true, Ordering::SeqCst);
                    a.abort();
                })
            });
            (Some(abort), watch)
        }
        // The sender was dropped with the future: the receiver reports a cancelled test.
        Err(_) => (None, None),
    };
    TestRun {
        rx,
        stopped_by_lock,
        _guard: TestGuard {
            abort,
            _watch: watch,
        },
    }
}

/// What to tell the user about a failed test, in plain words (the connection error text is
/// "cancelled" when the test refused to answer a question it cannot ask).
pub fn describe_failure(r: &TestReport) -> String {
    if r.ok {
        return String::new();
    }
    if r.host_key.is_some() {
        return "The server's host key is not trusted yet, so the test stopped before logging in. Connect once from a tab to review and accept it.".to_string();
    }
    if !r.needs.is_empty() {
        return "The test stopped because the login needs something that is not saved (listed below). Type it into the form, or connect from a tab.".to_string();
    }
    match r.error.as_deref() {
        Some("cancelled") | None => "The connection was stopped before it finished.".to_string(),
        Some(e) => e.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_core::ssh::Hop;

    /// `test_connection` must build its options through `private_for_test` before it connects:
    /// a source scan, because the connect itself needs a server.
    #[test]
    fn test_connection_connects_only_with_private_options() {
        let src = include_str!("test_conn.rs");
        let body = src
            .split("pub async fn test_connection(")
            .nth(1)
            .and_then(|rest| rest.split("\n}\n").next())
            .expect("test_connection body");
        let private = body
            .find("private_for_test(options)")
            .expect("made private");
        let connect = body.find("SshConnection::connect(").expect("connects");
        assert!(
            private < connect,
            "the options are made private before the connect"
        );
        assert!(
            body.contains("SshConnection::connect(&options,"),
            "connects with the private options, not the argument"
        );
    }
    /// The editor's test must never write known_hosts, whatever ssh_config says (owner decision
    /// 6: session trust only; audit 4, F2).
    #[test]
    fn test_connection_never_writes_known_hosts() {
        let o = ConnectOptions::default();
        assert!(o.session_trust.is_none(), "a plain connection records keys");
        let t = private_for_test(o);
        assert!(t.session_trust.is_some());
        // An existing record is kept, not replaced.
        let shared = Arc::new(SessionHostKeys::new());
        let o = ConnectOptions {
            session_trust: Some(shared.clone()),
            ..ConnectOptions::default()
        };
        let t = private_for_test(o);
        assert!(Arc::ptr_eq(
            &shared,
            t.session_trust.as_ref().expect("kept")
        ));
    }

    fn hop() -> Hop {
        Hop {
            host: "h".into(),
            port: 22,
            user: "u".into(),
            index: 0,
            total: 1,
        }
    }

    #[test]
    fn the_test_prompter_refuses_and_records_what_was_missing() {
        let notes = Arc::new(Mutex::new(Notes::default()));
        let p = TestPrompter {
            notes: notes.clone(),
        };
        assert!(
            futures::executor::block_on(p.password(PasswordRequest {
                hop: hop(),
                attempt: 1,
                refused_before: None
            }))
            .is_none()
        );
        assert!(
            futures::executor::block_on(p.password(PasswordRequest {
                hop: hop(),
                attempt: 2,
                refused_before: None
            }))
            .is_none()
        );
        let unknown = UnknownHost {
            hop: hop(),
            key_type: "ssh-ed25519".into(),
            fingerprint: "SHA256:abc".into(),
            other_known_types: vec![],
            session_only: false,
        };
        assert!(!futures::executor::block_on(
            p.confirm_unknown_host(unknown)
        ));
        p.progress(Progress::SecurityKeyTouch {
            hop: hop(),
            key_type: "sk-ssh-ed25519@openssh.com".into(),
            fingerprint: "SHA256:testkey".into(),
            comment: nekoterm_core::ssh::Untrusted::line("token", 80),
        });
        p.progress(Progress::SecurityKeyDone { hop: hop() });
        p.progress(Progress::Connected);
        let n = notes.lock().expect("lock");
        assert_eq!(n.needs.len(), 2);
        assert!(n.needs[0].contains("none saved") && n.needs[1].contains("was refused"));
        assert!(
            n.host_key
                .as_deref()
                .is_some_and(|h| h.contains("SHA256:abc"))
        );
        assert!(
            n.steps
                .iter()
                .any(|s| s.contains("Connect once from a tab"))
        );
        assert!(
            n.steps
                .iter()
                .any(|s| s.contains("Waiting for security key touch")
                    && s.contains("sk-ssh-ed25519@openssh.com"))
        );
        assert!(n.steps.iter().any(|s| s == "Security key touch finished"));
        assert_eq!(n.steps.last().map(String::as_str), Some("Authenticated"));
    }

    #[test]
    fn unreachable_host_gives_a_failed_report_without_secrets() {
        // Port 1 on loopback is refused quickly; no server needed.
        let mut o = ConnectOptions::new("127.0.0.1", 1, "u");
        o.connect_timeout_secs = 3;
        let mut saved = SavedSecrets::none();
        saved
            .typed_mut()
            .passwords
            .insert(0, Secret::new("sup3r-secret"));
        let run = start_test(o, saved, None);
        let r = futures::executor::block_on(run.rx).expect("report");
        assert!(!r.ok);
        let e = r.error.expect("error");
        assert!(!e.contains("sup3r-secret"));
        assert!(
            r.steps
                .iter()
                .any(|s| s.starts_with("Connecting to 127.0.0.1:1")),
            "{:?}",
            r.steps
        );
    }

    #[test]
    fn failures_are_described_in_plain_words() {
        let base = TestReport {
            elapsed_ms: 18,
            error: Some("cancelled".into()),
            ..TestReport::default()
        };
        let host = TestReport {
            host_key: Some("ssh-ed25519 SHA256:x".into()),
            ..base.clone()
        };
        assert!(describe_failure(&host).contains("host key is not trusted yet"));
        let needs = TestReport {
            needs: vec!["a password for u@h (none saved)".into()],
            ..base.clone()
        };
        assert!(describe_failure(&needs).contains("needs something that is not saved"));
        assert!(describe_failure(&base).contains("stopped before it finished"));
        let other = TestReport {
            error: Some("connection refused".into()),
            ..base.clone()
        };
        assert_eq!(describe_failure(&other), "connection refused");
        assert_eq!(describe_failure(&TestReport { ok: true, ..base }), "");
    }

    #[test]
    fn locking_the_vault_cancels_a_running_test_and_dropping_it_aborts_it() {
        use std::net::TcpListener;
        let store = Store::open_in_memory().expect("store");
        store
            .vault()
            .with_params(nekoterm_store::crypto::KdfParams::weak_for_tests())
            .init("pw")
            .expect("init");
        // A server that accepts and never says anything: the handshake would wait for the timeout.
        let l = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = l.local_addr().expect("addr").port();
        let mut o = ConnectOptions::new("127.0.0.1", port, "u");
        o.connect_timeout_secs = 60;
        let run = start_test(
            o.clone(),
            SavedSecrets::none(),
            Some((&store, store.lock_token())),
        );
        let _accepted = l.accept().expect("accept");
        let t0 = Instant::now();
        store.vault().lock();
        let r = futures::executor::block_on(run.rx);
        assert!(r.is_err(), "the test was cancelled, not completed");
        assert!(run.stopped_by_lock.load(Ordering::SeqCst));
        assert!(
            t0.elapsed().as_secs() < 5,
            "stopped at the lock, not at the 60 s timeout"
        );
        // Dropping the run (the editor closed) aborts the attempt too.
        store
            .vault()
            .with_params(nekoterm_store::crypto::KdfParams::weak_for_tests())
            .unlock("pw")
            .expect("unlock");
        let run2 = start_test(o, SavedSecrets::none(), Some((&store, store.lock_token())));
        let guard_flag = run2.stopped_by_lock.clone();
        let (rx2, guard) = run2.into_parts();
        drop(guard);
        assert!(futures::executor::block_on(rx2).is_err());
        assert!(!guard_flag.load(Ordering::SeqCst), "closed, not locked");
        drop(l);
    }
}
