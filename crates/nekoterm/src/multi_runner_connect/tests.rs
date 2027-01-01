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
struct Seen {
    connections: AtomicUsize,
    auths: AtomicUsize,
    execs: AtomicUsize,
}

#[derive(Clone)]
struct Mock {
    seen: Arc<Seen>,
    accept_none: bool,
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
        if !self.accept_none {
            return Ok(Auth::reject());
        }
        self.seen.auths.fetch_add(1, Ordering::SeqCst);
        Ok(Auth::Accept)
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
        let handle = session.handle();
        tokio::spawn(async move {
            let _ = handle.data(channel, b"done\n".to_vec()).await;
            let _ = handle.exit_status_request(channel, 0).await;
            let _ = handle.eof(channel).await;
            let _ = handle.close(channel).await;
        });
        Ok(())
    }
}

fn host_key() -> PrivateKey {
    PrivateKey::from_openssh(
        "-----BEGIN OPENSSH PRIVATE KEY-----
b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW
QyNTUxOQAAACAhpRvOObRv8tPCotBlhMd3JS17QsB6pLmeTXCnWNFdugAAAJgV8A77FfAO
+wAAAAtzc2gtZWQyNTUxOQAAACAhpRvOObRv8tPCotBlhMd3JS17QsB6pLmeTXCnWNFdug
AAAEDOHu5L0+UWR0iDjQOFuLJSa7JndXqvoaVF8WZjpQMDYyGlG845tG/y08Ki0GWEx3cl
LXtCwHqkuZ5NcKdY0V26AAAAEWhvc3RpbGUtdGVzdC1vbmx5AQIDBA==
-----END OPENSSH PRIVATE KEY-----
",
    )
    .expect("test key")
}

async fn server(accept_none: bool) -> (u16, Arc<Seen>) {
    let mut cfg = server::Config::default();
    cfg.keys.push(host_key());
    cfg.auth_rejection_time = Duration::from_millis(1);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let seen = Arc::new(Seen::default());
    let mut mock = Mock {
        seen: seen.clone(),
        accept_none,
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
        target(&self.services, id, "uptime", defaults)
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
            timeout: Duration::from_secs(20),
            ..MultiExecOptions::default()
        },
        MultiExecCancel::new(1),
        None,
        move |t, cancel| connect(ctx.clone(), t.host_id, cancel),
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
        let (_, mut plan) = target(&f.services, &b.id, "uptime", &d).expect("plan");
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
        let (_, strict) = target(&f.services, &b.id, "uptime", &d).expect("plan");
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
