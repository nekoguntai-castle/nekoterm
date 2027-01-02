//! The connector against an in-process SSH server.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicUsize;
use std::time::Duration;

use nekoterm_core::ssh::{
    HostExecOutcome, HostExecStatus, MultiExecCancel, MultiExecOptions, MultiExecTarget,
    SessionHostKeys, known_hosts, run_multi_exec,
};
use nekoterm_store::secrets::{SecretKey, SecretString};
use nekoterm_store::{Bookmark, Store};
use russh::keys::PrivateKey;
use russh::server::{self, Auth, Server as _, Session as ServerSession};
use russh::{Channel, ChannelId};
use tokio::net::TcpListener;

use super::*;
use crate::multi_runner::{CHANGED_REFUSAL, NOW_PROD_REFUSAL, WATCH_ONLY_REFUSAL};

/// What the server saw.
#[derive(Default)]
pub(crate) struct Seen {
    pub(crate) connections: AtomicUsize,
    /// Logins that reached the server, whether or not they were answered yet.
    pub(crate) attempts: AtomicUsize,
    pub(crate) auths: AtomicUsize,
    pub(crate) execs: AtomicUsize,
}

/// How a mock server behaves.
#[derive(Clone, Default)]
pub(crate) struct Behaviour {
    pub(crate) accept_none: bool,
    pub(crate) password: Option<&'static str>,
    /// Logins are answered only once this has a permit.
    pub(crate) hold: Option<Arc<tokio::sync::Semaphore>>,
    /// A command is taken and never finishes.
    pub(crate) hang: bool,
    /// The channel of a command is closed without an exit status.
    pub(crate) no_status: bool,
    /// Serves as a jump host.
    pub(crate) forward: bool,
    /// Any key is a login.
    pub(crate) any_key: bool,
    /// The right password is the first of two steps; the second is a code nobody knows.
    pub(crate) code: bool,
}

#[derive(Clone)]
struct Mock {
    seen: Arc<Seen>,
    b: Behaviour,
}

impl Mock {
    async fn wait(&self) {
        self.seen.attempts.fetch_add(1, Ordering::SeqCst);
        if let Some(hold) = &self.b.hold {
            let _ = hold.acquire().await;
        }
    }
}

impl server::Server for Mock {
    type Handler = Mock;
    fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Mock {
        self.seen.connections.fetch_add(1, Ordering::SeqCst);
        self.clone()
    }
}

impl server::Handler for Mock {
    type Error = russh::Error;

    async fn auth_none(&mut self, _: &str) -> Result<Auth, Self::Error> {
        self.wait().await;
        if !self.b.accept_none {
            return Ok(Auth::reject());
        }
        self.seen.auths.fetch_add(1, Ordering::SeqCst);
        Ok(Auth::Accept)
    }

    async fn auth_password(&mut self, _: &str, password: &str) -> Result<Auth, Self::Error> {
        if self.b.password != Some(password) {
            return Ok(Auth::reject());
        }
        if self.b.code {
            return Ok(Auth::Reject {
                proceed_with_methods: Some(russh::MethodSet::from(
                    &[russh::MethodKind::KeyboardInteractive][..],
                )),
                partial_success: true,
            });
        }
        self.seen.auths.fetch_add(1, Ordering::SeqCst);
        Ok(Auth::Accept)
    }

    async fn auth_publickey(
        &mut self,
        _: &str,
        _: server::VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        if !self.b.any_key {
            return Ok(Auth::reject());
        }
        self.seen.auths.fetch_add(1, Ordering::SeqCst);
        Ok(Auth::Accept)
    }

    async fn auth_keyboard_interactive<'a>(
        &'a mut self,
        _: &str,
        _: &str,
        response: Option<server::Response<'a>>,
    ) -> Result<Auth, Self::Error> {
        if !self.b.code || response.is_some() {
            return Ok(Auth::reject());
        }
        Ok(Auth::Partial {
            name: "".into(),
            instructions: "".into(),
            prompts: vec![("Verification code: ".into(), false)].into(),
        })
    }

    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<server::Msg>,
        host: &str,
        port: u32,
        _: &str,
        _: u32,
        reply: server::ChannelOpenHandle,
        _: &mut ServerSession,
    ) -> Result<(), Self::Error> {
        if !self.b.forward {
            return Ok(());
        }
        let Ok(mut tcp) = tokio::net::TcpStream::connect((host, port as u16)).await else {
            return Ok(());
        };
        reply.accept().await;
        tokio::spawn(async move {
            let mut through = channel.into_stream();
            let _ = tokio::io::copy_bidirectional(&mut through, &mut tcp).await;
        });
        Ok(())
    }

    async fn channel_open_session(
        &mut self,
        _: Channel<server::Msg>,
        reply: server::ChannelOpenHandle,
        _: &mut ServerSession,
    ) -> Result<(), Self::Error> {
        reply.accept().await;
        Ok(())
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        _: &[u8],
        session: &mut ServerSession,
    ) -> Result<(), Self::Error> {
        self.seen.execs.fetch_add(1, Ordering::SeqCst);
        session.channel_success(channel)?;
        if self.b.hang {
            return Ok(());
        }
        let handle = session.handle();
        let status = !self.b.no_status;
        tokio::spawn(async move {
            let _ = handle.data(channel, b"done\n".to_vec()).await;
            if status {
                let _ = handle.exit_status_request(channel, 0).await;
            }
            let _ = handle.eof(channel).await;
            let _ = handle.close(channel).await;
        });
        Ok(())
    }
}

const PLAIN_KEY: &str = "-----BEGIN OPENSSH PRIVATE KEY-----
b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW
QyNTUxOQAAACAhpRvOObRv8tPCotBlhMd3JS17QsB6pLmeTXCnWNFdugAAAJgV8A77FfAO
+wAAAAtzc2gtZWQyNTUxOQAAACAhpRvOObRv8tPCotBlhMd3JS17QsB6pLmeTXCnWNFdug
AAAEDOHu5L0+UWR0iDjQOFuLJSa7JndXqvoaVF8WZjpQMDYyGlG845tG/y08Ki0GWEx3cl
LXtCwHqkuZ5NcKdY0V26AAAAEWhvc3RpbGUtdGVzdC1vbmx5AQIDBA==
-----END OPENSSH PRIVATE KEY-----
";

pub(crate) fn host_key() -> PrivateKey {
    PrivateKey::from_openssh(PLAIN_KEY).expect("test key")
}

async fn server(accept_none: bool) -> (u16, Arc<Seen>) {
    serve(Behaviour {
        accept_none,
        ..Behaviour::default()
    })
    .await
}

pub(crate) async fn serve(b: Behaviour) -> (u16, Arc<Seen>) {
    let mut cfg = server::Config::default();
    cfg.keys.push(host_key());
    cfg.auth_rejection_time = Duration::from_millis(1);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let seen = Arc::new(Seen::default());
    let mut mock = Mock {
        seen: seen.clone(),
        b,
    };
    tokio::spawn(async move {
        let _ = mock.run_on_socket(Arc::new(cfg), &listener).await;
    });
    (port, seen)
}

struct Fixture {
    services: Services,
    store: Store,
    known_hosts: PathBuf,
    _dir: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Fixture {
        let store = Store::open_in_memory().expect("store");
        store
            .update_settings(|s| {
                s.secret_backend = nekoterm_store::settings::SecretBackendChoice::Vault
            })
            .expect("settings");
        let dir = tempfile::tempdir().expect("dir");
        Fixture {
            services: Services::new(store.clone()),
            known_hosts: dir.path().join("known_hosts"),
            store,
            _dir: dir,
        }
    }

    fn know(&self, port: u16) {
        known_hosts::append(
            &self.known_hosts,
            "127.0.0.1",
            port,
            host_key().public_key(),
            false,
        )
        .expect("known_hosts");
    }

    fn bookmark(&self, port: u16) -> Bookmark {
        let mut b = Bookmark::ssh("box", "127.0.0.1", "tester");
        if let Session::Ssh(s) = &mut b.session {
            s.port = port;
            s.use_agent = false;
        }
        self.store.create_bookmark(b).expect("bookmark")
    }

    /// Defaults that would accept any key, to show that a run overrides them.
    fn defaults(&self, strict: StrictHostKeyChecking) -> Defaults {
        let path: &Path = &self.known_hosts;
        let path = path.to_path_buf();
        Arc::new(move |_| PlanDefaults {
            known_hosts: Some(path.clone()),
            strict,
            ..PlanDefaults::default()
        })
    }

    fn confirm(&self, id: &str, defaults: &Defaults) -> PlannedHost {
        target(&self.services, id, "uptime", defaults, false)
            .expect("plan")
            .0
    }
}

type Answer = Arc<dyn Fn(Option<u64>) -> Result<(), &'static str> + Send + Sync>;

fn yes() -> Answer {
    Arc::new(|_| Ok(()))
}

/// Run one confirmed host through the engine and the connector.
async fn run(
    f: &Fixture,
    defaults: Defaults,
    host: PlannedHost,
    answer: Option<Answer>,
) -> HostExecOutcome {
    run_within(f, defaults, host, answer, Duration::from_secs(20)).await
}

async fn run_within(
    f: &Fixture,
    defaults: Defaults,
    host: PlannedHost,
    answer: Option<Answer>,
    timeout: Duration,
) -> HostExecOutcome {
    let (asks, mut rx) = mpsc::unbounded_channel::<GateAsk>();
    match answer {
        Some(answer) => {
            tokio::spawn(async move {
                while let Some(ask) = rx.recv().await {
                    let _ = ask.reply.send(answer(ask.conn_id));
                }
            });
        }
        None => drop(rx),
    }
    let notes: Arc<Mutex<HashMap<String, String>>> = Arc::default();
    let id = host.id.clone();
    let ctx = Arc::new(RunContext {
        services: f.services.clone(),
        defaults,
        command: "uptime".into(),
        hosts: HashMap::from([(id.clone(), host)]),
        asks,
        share: true,
        notes: notes.clone(),
        touches: mpsc::unbounded_channel().0,
    });
    let t = MultiExecTarget {
        host_id: id.clone(),
        label: "box".into(),
        destination: "box".into(),
        env_badge: None,
    };
    let mut out = run_multi_exec(
        vec![t],
        "uptime".into(),
        MultiExecOptions {
            timeout,
            ..MultiExecOptions::default()
        },
        MultiExecCancel::new(1),
        None,
        move |t, cancel, clock| connect(ctx.clone(), t.host_id, cancel, clock),
    )
    .await
    .expect("run")
    .remove(0);
    if let Some(note) = notes
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&id)
    {
        out.error = Some(note.clone());
    }
    out
}

/// The connector uses the shared SSH runtime for its blocking work, so tests run on it too.
fn on_runtime<T>(f: impl std::future::Future<Output = T>) -> T {
    nekoterm_core::ssh::runtime::handle()
        .expect("runtime")
        .block_on(f)
}

#[test]
fn a_known_host_runs_and_an_unknown_key_is_refused_whatever_the_config_says() {
    on_runtime(async {
        for loose in [StrictHostKeyChecking::No, StrictHostKeyChecking::AcceptNew] {
            let f = Fixture::new();
            let (port, seen) = server(true).await;
            let b = f.bookmark(port);
            let d = f.defaults(loose);
            let host = f.confirm(&b.id, &d);
            let out = run(&f, d.clone(), host.clone(), Some(yes())).await;
            assert_eq!(out.error.as_deref(), Some(UNKNOWN_KEY), "{out:?}");
            assert_eq!(
                seen.auths.load(Ordering::SeqCst),
                0,
                "no credential offered"
            );
            assert_eq!(seen.execs.load(Ordering::SeqCst), 0);
            assert!(!f.known_hosts.exists(), "nothing was accepted or recorded");

            f.know(port);
            let out = run(&f, d, host, Some(yes())).await;
            assert_eq!(out.status, HostExecStatus::Succeeded, "{out:?}");
            assert_eq!(out.stdout, "done\n");
        }
    });
}

#[test]
fn a_changed_key_is_refused_even_under_no() {
    on_runtime(async {
        let f = Fixture::new();
        let (port, seen) = server(true).await;
        // Another key's public half, recorded for this address.
        std::fs::write(
            &f.known_hosts,
            format!("[127.0.0.1]:{port} ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIEJsefDYgoil9VuxTRB+9wIObx1nOLtGTaQQQNkQMMQ9\n"),
        )
        .expect("known_hosts");
        let b = f.bookmark(port);
        let d = f.defaults(StrictHostKeyChecking::No);
        let host = f.confirm(&b.id, &d);
        let out = run(&f, d, host, Some(yes())).await;
        assert_eq!(out.error.as_deref(), Some(CHANGED_KEY), "{out:?}");
        assert_eq!(seen.execs.load(Ordering::SeqCst), 0);
    });
}

/// Every hop's own policy goes too, and nothing besides the command's channel is asked for.
#[test]
fn hardening_covers_jump_hosts_forwards_and_private_trust() {
    let mut o = ConnectOptions::new("a", 22, "u");
    o.jumps.push(o.target.clone());
    o.jumps[0].strict_host_key_checking = Some(StrictHostKeyChecking::No);
    o.target.strict_host_key_checking = Some(StrictHostKeyChecking::AcceptNew);
    o.forward_agent = true;
    o.forward_x11 = true;
    o.forwards.push(nekoterm_core::ssh::ForwardSpec::Dynamic {
        bind_host: None,
        bind_port: 1080,
    });
    o.session_trust = Some(Arc::new(SessionHostKeys::default()));
    assert!(
        SshShareKey::from_options(&o, &AuthMaterial::default()).is_none(),
        "a Private tab connection has no pool identity"
    );
    harden(&mut o);
    assert_eq!(o.strict_host_key_checking, StrictHostKeyChecking::Yes);
    assert!(
        o.jumps
            .iter()
            .chain(std::iter::once(&o.target))
            .all(|e| e.strict_host_key_checking.is_none())
    );
    assert!(!o.forward_agent && !o.forward_x11 && o.forwards.is_empty());
    assert!(o.session_trust.is_none());
}

/// A connection somebody else pooled under a loose policy is not borrowed; a strict one is.
#[test]
fn the_pool_is_shared_only_with_connections_that_checked_the_key() {
    on_runtime(async {
        let f = Fixture::new();
        let (port, seen) = server(true).await;
        let b = f.bookmark(port);
        let d = f.defaults(StrictHostKeyChecking::No);
        let host = f.confirm(&b.id, &d);
        // As a tab does under StrictHostKeyChecking no: accept, then pool under its own key.
        let (_, mut plan) = target(&f.services, &b.id, "uptime", &d, false).expect("plan");
        plan.options.strict_host_key_checking = StrictHostKeyChecking::No;
        let material = SavedSecrets::none().auth_material_for_bookmark(Some(&b.id));
        let loose = SshShareKey::from_options(&plan.options, &material).expect("key");
        let conn = SshConnection::connect(&plan.options, Arc::new(DenyPrompter))
            .await
            .expect("loose connect");
        let _tab = f.services.ssh_pool().register(loose, Arc::new(conn));
        std::fs::remove_file(&f.known_hosts).expect("forget the key");

        let out = run(&f, d.clone(), host.clone(), Some(yes())).await;
        assert_eq!(out.error.as_deref(), Some(UNKNOWN_KEY), "{out:?}");
        assert_eq!(seen.execs.load(Ordering::SeqCst), 0);

        // A tab that connected strictly is shared: no second sign-in.
        f.know(port);
        let (_, strict) = target(&f.services, &b.id, "uptime", &d, false).expect("plan");
        let key = SshShareKey::from_options(&strict.options, &material).expect("key");
        let conn = SshConnection::connect(&strict.options, Arc::new(DenyPrompter))
            .await
            .expect("strict connect");
        let _tab2 = f.services.ssh_pool().register(key, Arc::new(conn));
        let before = seen.connections.load(Ordering::SeqCst);
        let out = run(&f, d, host, Some(yes())).await;
        assert_eq!(out.status, HostExecStatus::Succeeded, "{out:?}");
        assert_eq!(seen.connections.load(Ordering::SeqCst), before);
    });
}

#[test]
fn a_refusal_from_the_panes_stops_the_host_before_and_after_connecting() {
    on_runtime(async {
        let f = Fixture::new();
        let (port, seen) = server(true).await;
        f.know(port);
        let b = f.bookmark(port);
        let d = f.defaults(StrictHostKeyChecking::Ask);
        let host = f.confirm(&b.id, &d);

        let deny: Answer = Arc::new(|_| Err(WATCH_ONLY_REFUSAL));
        let out = run(&f, d.clone(), host.clone(), Some(deny)).await;
        assert_eq!(out.error.as_deref(), Some(WATCH_ONLY_REFUSAL));
        assert_eq!(seen.connections.load(Ordering::SeqCst), 0);

        // Turned on while connecting: the connection is made, the command is not sent.
        let late: Answer = Arc::new(|conn| match conn {
            None => Ok(()),
            Some(_) => Err(WATCH_ONLY_REFUSAL),
        });
        let out = run(&f, d.clone(), host.clone(), Some(late)).await;
        assert_eq!(out.error.as_deref(), Some(WATCH_ONLY_REFUSAL));
        assert_eq!(seen.execs.load(Ordering::SeqCst), 0);

        // The dialog is gone: nothing starts.
        let out = run(&f, d, host, None).await;
        assert_eq!(out.error.as_deref(), Some(CLOSED_REFUSAL));
        assert_eq!(seen.execs.load(Ordering::SeqCst), 0);
    });
}

#[test]
fn a_bookmark_changed_or_marked_prod_after_the_question_does_not_run() {
    on_runtime(async {
        let f = Fixture::new();
        let (port, seen) = server(true).await;
        f.know(port);
        let mut b = f.bookmark(port);
        let d = f.defaults(StrictHostKeyChecking::Ask);
        let host = f.confirm(&b.id, &d);

        b.set_env_label(Some(env_label::PRODUCTION));
        let mut b = f.store.update_bookmark(&b).expect("label");
        let out = run(&f, d.clone(), host.clone(), Some(yes())).await;
        // The label is part of the bookmark: either reason stops it.
        assert!(
            [Some(NOW_PROD_REFUSAL), Some(CHANGED_REFUSAL)].contains(&out.error.as_deref()),
            "{out:?}"
        );

        b.set_env_label(None);
        if let Session::Ssh(s) = &mut b.session {
            s.username = "root".into();
        }
        f.store.update_bookmark(&b).expect("retarget");
        let out = run(&f, d, host, Some(yes())).await;
        assert_eq!(out.error.as_deref(), Some(CHANGED_REFUSAL), "{out:?}");
        assert_eq!(seen.connections.load(Ordering::SeqCst), 0);
    });
}

#[test]
fn a_locked_vault_and_a_password_prompt_fail_the_host_without_asking() {
    on_runtime(async {
        let f = Fixture::new();
        // The server wants a password.
        let (port, seen) = server(false).await;
        f.know(port);
        let b = f.bookmark(port);
        let d = f.defaults(StrictHostKeyChecking::Ask);
        let host = f.confirm(&b.id, &d);
        let out = run(&f, d.clone(), host.clone(), Some(yes())).await;
        assert_eq!(out.error.as_deref(), Some(NEEDS_INPUT), "{out:?}");

        let vault = f
            .store
            .vault()
            .with_params(nekoterm_store::crypto::KdfParams::weak_for_tests());
        vault.init("correct horse battery").expect("init");
        f.store
            .save_secret(
                &vault,
                &SecretKey::password(&b.id),
                &SecretString::new("hunter2-secret"),
                None,
            )
            .expect("save");
        vault.lock();
        f.store.vault().lock();
        assert!(matches!(
            preflight(&f.services, &b.id, "uptime", &d),
            Preflight::Locked
        ));
        let before = seen.connections.load(Ordering::SeqCst);
        let out = run(&f, d, host, Some(yes())).await;
        assert_eq!(out.error.as_deref(), Some(LOCKED_REFUSAL), "{out:?}");
        assert_eq!(seen.connections.load(Ordering::SeqCst), before);
        assert!(!format!("{out:?}").contains("hunter2-secret"));
    });
}

/// A throwaway key made for this test; its passphrase is not saved anywhere.
const ENCRYPTED_KEY: &str = "-----BEGIN OPENSSH PRIVATE KEY-----
b3BlbnNzaC1rZXktdjEAAAAACmFlczI1Ni1jdHIAAAAGYmNyeXB0AAAAGAAAABCTpnl/83
f8l1arpa7HV75fAAAAAQAAAAEAAAAzAAAAC3NzaC1lZDI1NTE5AAAAIC+gZc8w1zSioeXN
boI2exzT5aKLQ3WzUTlB8SNM2kRiAAAAoBXM5NUCgqJIRHZVmJJ5yZjuci3iuDJ0FWjxjG
QmBQow+6QJUM6uLPmuqe1Acil9IQ184KsXzQlvkflbWH2RREpZlUhdbGu86TnpswNfsxZ6
ckm8pUmRt70bJrdX71HA5klr0YP8lOTwZNv6Zk74O0/XA0aehex6CNvnqLoSIe4px0NrNt
2FHqVOWyCAUdoDvvLyGdE4UC7pccnXsRgtNYY=
-----END OPENSSH PRIVATE KEY-----
";

/// A vault that holds `password` for the bookmark, unlocked.
fn save_password(f: &Fixture, id: &str, password: &str) -> nekoterm_store::vault::Vault {
    let vault = f
        .store
        .vault()
        .with_params(nekoterm_store::crypto::KdfParams::weak_for_tests());
    vault.init("correct horse battery").expect("init");
    f.store
        .save_secret(
            &vault,
            &SecretKey::password(id),
            &SecretString::new(password),
            None,
        )
        .expect("save");
    vault
}

async fn until(done: impl Fn() -> bool) {
    for _ in 0..500 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("did not happen");
}

#[test]
fn a_key_with_no_saved_passphrase_gives_way_to_the_saved_password() {
    on_runtime(async {
        let f = Fixture::new();
        let (port, seen) = serve(Behaviour {
            password: Some("saved-password"),
            ..Behaviour::default()
        })
        .await;
        f.know(port);
        let key = f.known_hosts.with_file_name("id_ed25519");
        std::fs::write(&key, ENCRYPTED_KEY).expect("key");
        let mut b = f.bookmark(port);
        if let Session::Ssh(s) = &mut b.session {
            s.key_path = Some(key.to_string_lossy().into_owned());
            s.auth_order = vec![
                nekoterm_store::model::AuthMethod::PublicKey,
                nekoterm_store::model::AuthMethod::Password,
            ];
        }
        let b = f.store.update_bookmark(&b).expect("update");
        save_password(&f, &b.id, "saved-password");
        let d = f.defaults(StrictHostKeyChecking::Ask);
        let host = f.confirm(&b.id, &d);
        let out = run(&f, d, host, Some(yes())).await;
        assert_eq!(out.status, HostExecStatus::Succeeded, "{out:?}");
        assert_eq!(seen.execs.load(Ordering::SeqCst), 1);
    });
}

#[test]
fn a_vault_locked_during_the_login_says_so() {
    on_runtime(async {
        let f = Fixture::new();
        let hold = Arc::new(tokio::sync::Semaphore::new(0));
        let (port, seen) = serve(Behaviour {
            password: Some("saved-password"),
            hold: Some(hold.clone()),
            ..Behaviour::default()
        })
        .await;
        f.know(port);
        let b = f.bookmark(port);
        let vault = save_password(&f, &b.id, "saved-password");
        let d = f.defaults(StrictHostKeyChecking::Ask);
        let host = f.confirm(&b.id, &d);
        let (out, ()) = tokio::join!(run(&f, d, host, Some(yes())), async {
            until(|| seen.attempts.load(Ordering::SeqCst) > 0).await;
            vault.lock();
            f.store.vault().lock();
            hold.add_permits(100);
        });
        assert_eq!(out.error.as_deref(), Some(LOCKED_REFUSAL), "{out:?}");
        assert_eq!(seen.execs.load(Ordering::SeqCst), 0);
    });
}

#[test]
fn a_live_private_connection_to_the_host_is_not_used() {
    on_runtime(async {
        let f = Fixture::new();
        let (port, seen) = server(true).await;
        f.know(port);
        let b = f.bookmark(port);
        let d = f.defaults(StrictHostKeyChecking::Ask);
        let host = f.confirm(&b.id, &d);
        // As a Private tab connects: its own trust, which gives it no pool identity.
        let (_, mut plan) = target(&f.services, &b.id, "uptime", &d, false).expect("plan");
        plan.options.session_trust = Some(Arc::default());
        assert!(SshShareKey::from_options(&plan.options, &AuthMaterial::default()).is_none());
        let _tab = SshConnection::connect(&plan.options, Arc::new(DenyPrompter))
            .await
            .expect("private connect");
        assert_eq!(seen.connections.load(Ordering::SeqCst), 1);
        let out = run(&f, d, host, Some(yes())).await;
        assert_eq!(out.status, HostExecStatus::Succeeded, "{out:?}");
        assert_eq!(seen.connections.load(Ordering::SeqCst), 2, "a new one");
    });
}

#[test]
fn a_jump_host_and_the_host_behind_it_are_both_checked() {
    on_runtime(async {
        let f = Fixture::new();
        let (via, jump) = serve(Behaviour {
            accept_none: true,
            forward: true,
            ..Behaviour::default()
        })
        .await;
        let (port, end) = server(true).await;
        let through = f.bookmark(via);
        let mut b = f.bookmark(port);
        if let Session::Ssh(s) = &mut b.session {
            s.jump_chain = vec![nekoterm_store::model::JumpHost::Bookmark {
                bookmark_id: through.id.clone(),
            }];
        }
        let b = f.store.update_bookmark(&b).expect("update");
        let d = f.defaults(StrictHostKeyChecking::No);
        let host = f.confirm(&b.id, &d);

        // Neither key known: the jump host is refused before it is logged in to.
        let out = run(&f, d.clone(), host.clone(), Some(yes())).await;
        assert!(
            out.error
                .as_deref()
                .is_some_and(|e| e.ends_with(UNKNOWN_KEY)),
            "{out:?}"
        );
        assert_eq!(jump.attempts.load(Ordering::SeqCst), 0);

        // The jump host known, the target not: refused behind it.
        f.know(via);
        let out = run(&f, d.clone(), host.clone(), Some(yes())).await;
        assert!(
            out.error
                .as_deref()
                .is_some_and(|e| e.ends_with(UNKNOWN_KEY)),
            "{out:?}"
        );
        assert_eq!(end.attempts.load(Ordering::SeqCst), 0);

        f.know(port);
        let out = run(&f, d, host, Some(yes())).await;
        assert_eq!(out.status, HostExecStatus::Succeeded, "{out:?}");
        assert_eq!(end.execs.load(Ordering::SeqCst), 1);
        assert!(jump.auths.load(Ordering::SeqCst) > 0);
    });
}

#[test]
fn a_firewall_rule_added_after_the_question_stops_a_host_that_is_prod_by_its_pane() {
    on_runtime(async {
        let f = Fixture::new();
        let (port, seen) = server(true).await;
        f.know(port);
        // The bookmark itself is not Production.
        let b = f.bookmark(port);
        let d = f.defaults(StrictHostKeyChecking::Ask);
        let mut host = f.confirm(&b.id, &d);
        host.is_prod = true;
        f.store
            .update_settings(|s| {
                s.extra.insert(
                    crate::prod_shield::CUSTOM_RULES_KEY.into(),
                    serde_json::json!(["uptime"]),
                );
            })
            .expect("settings");
        let out = run(&f, d, host, Some(yes())).await;
        assert_eq!(
            out.error.as_deref(),
            Some(crate::multi_runner::RULE_REFUSAL),
            "{out:?}"
        );
        assert_eq!(seen.execs.load(Ordering::SeqCst), 0);
    });
}

#[test]
fn a_security_key_wait_is_passed_on() {
    let (touches, mut rx) = mpsc::unbounded_channel();
    let prompter = BatchPrompter {
        id: "h".into(),
        touches,
    };
    assert!(!prompter.is_interactive());
    let hop = nekoterm_core::ssh::Hop {
        index: 0,
        total: 1,
        host: "h".into(),
        port: 22,
        user: "u".into(),
    };
    prompter.progress(Progress::SecurityKeyQueued { hop: hop.clone() });
    prompter.progress(Progress::SecurityKeyDone { hop });
    assert_eq!(rx.try_recv().ok(), Some(("h".to_string(), true)));
    assert_eq!(rx.try_recv().ok(), Some(("h".to_string(), false)));
}

/// A tab's prompter with a user behind it, who types the password.
struct Types(&'static str);

impl nekoterm_core::ssh::Prompter for Types {
    fn password(
        &self,
        _: nekoterm_core::ssh::PasswordRequest,
    ) -> futures::future::BoxFuture<'_, Option<nekoterm_core::ssh::Secret>> {
        Box::pin(async move { Some(nekoterm_core::ssh::Secret::new(self.0)) })
    }
    fn key_passphrase(
        &self,
        _: nekoterm_core::ssh::PassphraseRequest,
    ) -> futures::future::BoxFuture<'_, Option<nekoterm_core::ssh::Secret>> {
        Box::pin(async { None })
    }
    fn keyboard_interactive(
        &self,
        _: nekoterm_core::ssh::KbdIntRequest,
    ) -> futures::future::BoxFuture<'_, Option<Vec<nekoterm_core::ssh::Secret>>> {
        Box::pin(async { None })
    }
    fn confirm_unknown_host(
        &self,
        _: nekoterm_core::ssh::UnknownHost,
    ) -> futures::future::BoxFuture<'_, bool> {
        Box::pin(async { false })
    }
    fn confirm_changed_host_key(
        &self,
        _: nekoterm_core::ssh::ChangedHostKey,
    ) -> futures::future::BoxFuture<'_, bool> {
        Box::pin(async { false })
    }
}

#[test]
fn a_tab_waiting_behind_a_run_that_cannot_sign_in_is_still_asked() {
    on_runtime(async {
        let f = Fixture::new();
        let hold = Arc::new(tokio::sync::Semaphore::new(0));
        let (port, seen) = serve(Behaviour {
            password: Some("typed"),
            hold: Some(hold.clone()),
            ..Behaviour::default()
        })
        .await;
        f.know(port);
        let b = f.bookmark(port);
        let d = f.defaults(StrictHostKeyChecking::Yes);
        let host = f.confirm(&b.id, &d);
        let (_, plan) = target(&f.services, &b.id, "uptime", &d, false).expect("plan");
        let material = SavedSecrets::none().auth_material_for_bookmark(Some(&b.id));
        let key = SshShareKey::from_options(&plan.options, &material).expect("key");
        let (waiting_tx, waiting) = tokio::sync::oneshot::channel();
        let mut waiting_tx = Some(waiting_tx);
        let tab = async {
            until(|| seen.attempts.load(Ordering::SeqCst) > 0).await;
            let options = plan.options.clone();
            f.services
                .ssh_pool()
                .acquire_or_connect_with_wait(
                    key,
                    move || async move {
                        SshConnection::connect(&options, Arc::new(Types("typed"))).await
                    },
                    move || {
                        if let Some(tx) = waiting_tx.take() {
                            let _ = tx.send(());
                        }
                    },
                )
                .await
        };
        let release = async {
            waiting.await.expect("the tab waits behind the run");
            hold.add_permits(100);
        };
        let (out, tab, ()) = tokio::join!(run(&f, d.clone(), host, Some(yes())), tab, release);
        assert_eq!(out.error.as_deref(), Some(NEEDS_INPUT), "{out:?}");
        assert!(tab.is_ok(), "{:?}", tab.err());
    });
}

fn referenced(f: &Fixture, port: u16) -> Bookmark {
    crate::ext_connect::fakes::enable_pass(&f.store);
    let mut b = f.bookmark(port);
    b.external_refs
        .insert("password".into(), "pass://box".into());
    if let Session::Ssh(s) = &mut b.session {
        s.auth_order = vec![nekoterm_store::model::AuthMethod::Password];
    }
    f.store.update_bookmark(&b).expect("update")
}

fn allow(f: &Fixture, id: &str) {
    let settings = f.store.settings().expect("settings");
    let defaults = f.defaults(StrictHostKeyChecking::Ask)(&settings);
    let Prepared::Ssh { external, .. } = prepare(&f.services, id, &defaults, None) else {
        panic!("not prepared");
    };
    crate::ext_connect::approve(&f.services, &external.approval).expect("approve");
}

#[test]
fn preflight_refuses_an_unapproved_reference_and_looks_nothing_up() {
    let mut f = Fixture::new();
    let fake = crate::ext_connect::fakes::Fake::giving("from-the-manager");
    f.services = f.services.clone().with_ext_lookup(fake.clone());
    f.know(2222);
    let b = referenced(&f, 2222);
    let d = f.defaults(StrictHostKeyChecking::Ask);
    match preflight(&f.services, &b.id, "uptime", &d) {
        Preflight::Failed(why) => assert!(why.contains("pass"), "{why}"),
        _ => panic!("an unapproved reference must be refused"),
    }
    allow(&f, &b.id);
    assert!(matches!(
        preflight(&f.services, &b.id, "uptime", &d),
        Preflight::Ready { .. }
    ));
    assert_eq!(fake.count(), 0);
}

#[test]
fn a_run_uses_the_looked_up_password_once_and_a_reused_connection_looks_nothing_up() {
    on_runtime(async {
        let mut f = Fixture::new();
        let fake = crate::ext_connect::fakes::Fake::giving("from-the-manager");
        f.services = f.services.clone().with_ext_lookup(fake.clone());
        let (port, seen) = serve(Behaviour {
            password: Some("from-the-manager"),
            ..Behaviour::default()
        })
        .await;
        f.know(port);
        let b = referenced(&f, port);
        save_password(&f, &b.id, "saved-password");
        allow(&f, &b.id);
        let d = f.defaults(StrictHostKeyChecking::Ask);
        let host = f.confirm(&b.id, &d);
        let (asks, mut rx) = mpsc::unbounded_channel::<GateAsk>();
        tokio::spawn(async move {
            while let Some(ask) = rx.recv().await {
                let _ = ask.reply.send(Ok(()));
            }
        });
        let ctx = Arc::new(RunContext {
            services: f.services.clone(),
            defaults: d,
            command: "uptime".into(),
            hosts: HashMap::from([(b.id.clone(), host)]),
            asks,
            share: true,
            notes: Arc::default(),
            touches: mpsc::unbounded_channel().0,
        });
        let cancel = AtomicBool::new(false);
        let first = open(&ctx, &b.id, &cancel, |_| {}).await.expect("signs in");
        let second = open(&ctx, &b.id, &cancel, |_| {}).await.expect("reuses");
        assert_eq!(first.conn().id(), second.conn().id());
        assert_eq!(seen.connections.load(Ordering::SeqCst), 1);
        assert_eq!(seen.auths.load(Ordering::SeqCst), 1);
        assert_eq!(fake.count(), 1);
    });
}

#[test]
fn a_failed_or_refused_lookup_gives_the_reason_and_never_the_saved_password() {
    on_runtime(async {
        for (answer, reason) in [
            (None, "could not give the password"),
            (Some("wrong-from-manager"), "was refused by the server"),
        ] {
            let mut f = Fixture::new();
            let fake = Arc::new(crate::ext_connect::fakes::Fake {
                answer,
                ..Default::default()
            });
            f.services = f.services.clone().with_ext_lookup(fake.clone());
            let (port, seen) = serve(Behaviour {
                password: Some("saved-password"),
                ..Behaviour::default()
            })
            .await;
            f.know(port);
            let b = referenced(&f, port);
            save_password(&f, &b.id, "saved-password");
            allow(&f, &b.id);
            let d = f.defaults(StrictHostKeyChecking::Ask);
            let host = f.confirm(&b.id, &d);
            let out = run(&f, d, host, Some(yes())).await;
            let why = out.error.clone().unwrap_or_default();
            assert!(why.contains(reason), "{why}");
            assert!(!why.contains("wrong-from-manager"), "{why}");
            assert_eq!(seen.auths.load(Ordering::SeqCst), 0, "{out:?}");
            assert_eq!(fake.count(), 1);
        }
    });
}

#[test]
fn waiting_for_a_turn_at_the_manager_does_not_use_up_the_hosts_time() {
    on_runtime(async {
        let mut f = Fixture::new();
        let fake = crate::ext_connect::fakes::Fake::giving("from-the-manager");
        f.services = f.services.clone().with_ext_lookup(fake.clone());
        let (port, _seen) = serve(Behaviour {
            password: Some("from-the-manager"),
            ..Behaviour::default()
        })
        .await;
        f.know(port);
        let b = referenced(&f, port);
        allow(&f, &b.id);
        let d = f.defaults(StrictHostKeyChecking::Ask);
        let host = f.confirm(&b.id, &d);
        // Other hosts have every turn for longer than this host's time limit.
        let mut turns = Vec::new();
        for _ in 0..4 {
            let (pass, go) = (
                nekoterm_core::ext_secrets::Manager::Pass,
                nekoterm_core::ext_secrets::Cancel::new(),
            );
            turns.extend(f.services.ext_turns().take(pass, &go, || {}).await);
        }
        assert_eq!(turns.len(), 4);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            drop(turns);
        });
        let out = run_within(&f, d, host, Some(yes()), Duration::from_secs(3)).await;
        assert!(out.command_sent, "{out:?}");
        assert!(!out.timed_out, "{out:?}");
        assert_eq!(fake.count(), 1);
    });
}

#[test]
fn a_lookup_may_take_longer_than_the_host_has() {
    /// Answers after `.0`.
    struct Slow(Duration);
    impl crate::ext_connect::ExtLookup for Slow {
        fn lookup(
            &self,
            _: &Services,
            _: &str,
            _: &nekoterm_core::ext_secrets::Cancel,
        ) -> Result<zeroize::Zeroizing<String>, crate::ext_secrets_bridge::BridgeError> {
            std::thread::sleep(self.0);
            Ok(zeroize::Zeroizing::new("from-the-manager".into()))
        }
    }
    on_runtime(async {
        let mut f = Fixture::new();
        let slow = Arc::new(Slow(Duration::from_secs(5)));
        f.services = f.services.clone().with_ext_lookup(slow);
        let (port, _seen) = serve(Behaviour {
            password: Some("from-the-manager"),
            ..Behaviour::default()
        })
        .await;
        f.know(port);
        let b = referenced(&f, port);
        allow(&f, &b.id);
        let d = f.defaults(StrictHostKeyChecking::Ask);
        let host = f.confirm(&b.id, &d);
        let out = run_within(&f, d, host, Some(yes()), Duration::from_secs(3)).await;
        assert!(out.command_sent && !out.timed_out, "{out:?}");
    });
}

/// The server took the manager's password and wants a code too, which nobody is there to give.
#[test]
fn a_code_nobody_can_give_is_not_blamed_on_the_accepted_password() {
    on_runtime(async {
        for (answer, blamed) in [("right", false), ("wrong", true)] {
            let mut f = Fixture::new();
            let fake = crate::ext_connect::fakes::Fake::giving(answer);
            f.services = f.services.clone().with_ext_lookup(fake.clone());
            let (port, _seen) = serve(Behaviour {
                password: Some("right"),
                code: true,
                ..Behaviour::default()
            })
            .await;
            f.know(port);
            let mut b = referenced(&f, port);
            if let Session::Ssh(s) = &mut b.session {
                s.auth_order
                    .push(nekoterm_store::model::AuthMethod::KeyboardInteractive);
            }
            let b = f.store.update_bookmark(&b).expect("update");
            allow(&f, &b.id);
            let d = f.defaults(StrictHostKeyChecking::Ask);
            let host = f.confirm(&b.id, &d);
            let why = run(&f, d, host, Some(yes())).await.error;
            let why = why.unwrap_or_default();
            assert_eq!(fake.count(), 1);
            assert_eq!(why.contains("was refused by the server"), blamed, "{why}");
            assert!(blamed || why == NEEDS_INPUT, "{why}");
        }
    });
}

/// The jump host's password could not be looked up, its key was enough, and then the host behind
/// it has another key than the recorded one. Only that is the reason.
#[test]
fn an_old_lookup_failure_does_not_hide_a_changed_host_key() {
    on_runtime(async {
        let mut f = Fixture::new();
        let fake = Arc::new(crate::ext_connect::fakes::Fake::default());
        f.services = f.services.clone().with_ext_lookup(fake.clone());
        let (via, jump) = serve(Behaviour {
            password: Some("unknown"),
            any_key: true,
            forward: true,
            ..Behaviour::default()
        })
        .await;
        let (port, _end) = server(true).await;
        let key = f.known_hosts.with_file_name("id_ed25519");
        std::fs::write(&key, PLAIN_KEY).expect("key");
        let mut through = referenced(&f, via);
        if let Session::Ssh(s) = &mut through.session {
            s.key_path = Some(key.to_string_lossy().into_owned());
            s.auth_order
                .push(nekoterm_store::model::AuthMethod::PublicKey);
        }
        let through = f.store.update_bookmark(&through).expect("update");
        let mut b = f.bookmark(port);
        if let Session::Ssh(s) = &mut b.session {
            s.jump_chain = vec![nekoterm_store::model::JumpHost::Bookmark {
                bookmark_id: through.id.clone(),
            }];
        }
        let b = f.store.update_bookmark(&b).expect("update");
        f.know(via);
        let mut known = std::fs::read_to_string(&f.known_hosts).expect("known_hosts");
        known.push_str(&format!("[127.0.0.1]:{port} ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIEJsefDYgoil9VuxTRB+9wIObx1nOLtGTaQQQNkQMMQ9\n"));
        std::fs::write(&f.known_hosts, known).expect("known_hosts");
        allow(&f, &b.id);
        let d = f.defaults(StrictHostKeyChecking::Ask);
        let host = f.confirm(&b.id, &d);
        let out = run(&f, d, host, Some(yes())).await;
        assert_eq!(fake.count(), 1, "{out:?}");
        assert!(jump.auths.load(Ordering::SeqCst) > 0);
        let why = out.error.unwrap_or_default();
        assert!(why.ends_with(CHANGED_KEY), "{why}");
    });
}
