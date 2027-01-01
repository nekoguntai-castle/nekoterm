//! Logins where the prompter cannot ask anybody.

use std::sync::Arc;

use futures_util::future::BoxFuture;
use russh::MethodKind;
use russh::keys::PrivateKey;
use russh::server::Auth;

use super::super::prompter::{
    ChangedHostKey, KbdIntRequest, PassphraseRequest, PasswordRequest, Prompter, Secret,
    UnknownHost,
};
use super::super::{AuthMethod, ConnectOptions, SshConnection, SshError, StrictHostKeyChecking};

/// A throwaway key made for this test; its passphrase is never supplied.
const ENCRYPTED_KEY: &str = "-----BEGIN OPENSSH PRIVATE KEY-----
b3BlbnNzaC1rZXktdjEAAAAACmFlczI1Ni1jdHIAAAAGYmNyeXB0AAAAGAAAABCTpnl/83
f8l1arpa7HV75fAAAAAQAAAAEAAAAzAAAAC3NzaC1lZDI1NTE5AAAAIC+gZc8w1zSioeXN
boI2exzT5aKLQ3WzUTlB8SNM2kRiAAAAoBXM5NUCgqJIRHZVmJJ5yZjuci3iuDJ0FWjxjG
QmBQow+6QJUM6uLPmuqe1Acil9IQ184KsXzQlvkflbWH2RREpZlUhdbGu86TnpswNfsxZ6
ckm8pUmRt70bJrdX71HA5klr0YP8lOTwZNv6Zk74O0/XA0aehex6CNvnqLoSIe4px0NrNt
2FHqVOWyCAUdoDvvLyGdE4UC7pccnXsRgtNYY=
-----END OPENSSH PRIVATE KEY-----
";

/// Knows one password and no passphrase or keyboard-interactive answer.
struct OnlyAPassword {
    interactive: bool,
}

impl Prompter for OnlyAPassword {
    fn password(&self, _: PasswordRequest) -> BoxFuture<'_, Option<Secret>> {
        Box::pin(async { Some(Secret::new("saved")) })
    }
    fn key_passphrase(&self, _: PassphraseRequest) -> BoxFuture<'_, Option<Secret>> {
        Box::pin(async { None })
    }
    fn keyboard_interactive(&self, _: KbdIntRequest) -> BoxFuture<'_, Option<Vec<Secret>>> {
        Box::pin(async { None })
    }
    fn confirm_unknown_host(&self, _: UnknownHost) -> BoxFuture<'_, bool> {
        Box::pin(async { false })
    }
    fn confirm_changed_host_key(&self, _: ChangedHostKey) -> BoxFuture<'_, bool> {
        Box::pin(async { false })
    }
    fn is_interactive(&self) -> bool {
        self.interactive
    }
}

struct Server;

impl russh::server::Handler for Server {
    type Error = russh::Error;

    async fn auth_none(&mut self, _: &str) -> Result<Auth, Self::Error> {
        Ok(Auth::reject())
    }

    async fn auth_keyboard_interactive<'a>(
        &'a mut self,
        _: &str,
        _: &str,
        _: Option<russh::server::Response<'a>>,
    ) -> Result<Auth, Self::Error> {
        Ok(Auth::Partial {
            name: "".into(),
            instructions: "".into(),
            prompts: vec![("Code: ".into(), false)].into(),
        })
    }

    async fn auth_password(&mut self, _: &str, password: &str) -> Result<Auth, Self::Error> {
        Ok(if password == "saved" {
            Auth::Accept
        } else {
            Auth::reject()
        })
    }
}

async fn login(methods: Vec<AuthMethod>, interactive: bool) -> Result<SshConnection, SshError> {
    let dir = tempfile::tempdir().expect("dir");
    let key = dir.path().join("id_ed25519");
    std::fs::write(&key, ENCRYPTED_KEY).expect("key file");
    let port = listen(Server).await;
    connect(
        dir.path(),
        key,
        port,
        methods,
        Arc::new(OnlyAPassword { interactive }),
    )
    .await
}

/// Serve one connection with `handler`; the port.
async fn listen<H>(handler: H) -> u16
where
    H: russh::server::Handler<Error = russh::Error> + Send + 'static,
{
    let mut cfg = russh::server::Config {
        auth_rejection_time: std::time::Duration::from_millis(1),
        auth_rejection_time_initial: Some(std::time::Duration::ZERO),
        methods: [
            MethodKind::PublicKey,
            MethodKind::KeyboardInteractive,
            MethodKind::Password,
        ]
        .as_slice()
        .into(),
        ..Default::default()
    };
    cfg.keys.push(
        PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519).expect("host key"),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let port = listener.local_addr().expect("addr").port();
    tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await
            && let Ok(session) = russh::server::run_stream(Arc::new(cfg), stream, handler).await
        {
            let _ = session.await;
        }
    });
    port
}

async fn connect(
    dir: &std::path::Path,
    key: std::path::PathBuf,
    port: u16,
    methods: Vec<AuthMethod>,
    prompter: Arc<dyn Prompter>,
) -> Result<SshConnection, SshError> {
    let mut opts = ConnectOptions::new("127.0.0.1", port, "tester");
    opts.target.auth = methods;
    opts.target.identity_files = vec![key];
    opts.target.identities_only = true;
    opts.target.agent_socket = Some("/nonexistent/agent.sock".into());
    opts.known_hosts = Some(dir.join("known_hosts"));
    opts.strict_host_key_checking = StrictHostKeyChecking::No;
    opts.connect_timeout_secs = 10;
    SshConnection::connect(&opts, prompter).await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_passphrase_skips_the_key_and_the_password_is_tried() {
    let r = login(vec![AuthMethod::PublicKey, AuthMethod::Password], false).await;
    assert!(r.is_ok(), "{:?}", r.err());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unanswerable_keyboard_round_fails_that_method_only() {
    let r = login(
        vec![AuthMethod::KeyboardInteractive, AuthMethod::Password],
        false,
    )
    .await;
    assert!(r.is_ok(), "{:?}", r.err());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_question_nobody_can_answer_alone_is_a_failed_login_not_a_cancel() {
    let r = login(vec![AuthMethod::KeyboardInteractive], false).await;
    assert!(
        matches!(r, Err(SshError::AuthFailed { .. })),
        "{:?}",
        r.err()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_still_ends_an_interactive_login() {
    for first in [AuthMethod::PublicKey, AuthMethod::KeyboardInteractive] {
        let r = login(vec![first, AuthMethod::Password], true).await;
        assert!(matches!(r, Err(SshError::Cancelled)), "{first:?}");
    }
}

/// A server that takes the login in stages: each stage is the method it wants next.
#[derive(Clone)]
struct Staged {
    stages: &'static [MethodKind],
    done: usize,
}

impl Staged {
    fn step(&mut self, method: MethodKind) -> Auth {
        if self.stages.get(self.done) != Some(&method) {
            return Auth::reject();
        }
        self.done += 1;
        match self.stages.get(self.done) {
            None => Auth::Accept,
            Some(next) => Auth::Reject {
                // Keyboard-interactive is offered at every stage, as many servers do.
                proceed_with_methods: Some(
                    [*next, MethodKind::KeyboardInteractive].as_slice().into(),
                ),
                partial_success: true,
            },
        }
    }
}

impl russh::server::Handler for Staged {
    type Error = russh::Error;

    async fn auth_none(&mut self, _: &str) -> Result<Auth, Self::Error> {
        Ok(Auth::Reject {
            proceed_with_methods: Some(self.stages[..1].into()),
            partial_success: false,
        })
    }

    async fn auth_publickey(
        &mut self,
        _: &str,
        _: russh::server::VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        Ok(self.step(MethodKind::PublicKey))
    }

    async fn auth_password(&mut self, _: &str, _: &str) -> Result<Auth, Self::Error> {
        Ok(self.step(MethodKind::Password))
    }

    async fn auth_keyboard_interactive<'a>(
        &'a mut self,
        _: &str,
        _: &str,
        response: Option<russh::server::Response<'a>>,
    ) -> Result<Auth, Self::Error> {
        if response.is_none() {
            return Ok(Auth::Partial {
                name: "".into(),
                instructions: "".into(),
                prompts: vec![("Password: ".into(), false)].into(),
            });
        }
        Ok(self.step(MethodKind::KeyboardInteractive))
    }
}

/// Has a password, and answers keyboard-interactive with it only if `answers`.
struct Unattended {
    answers: bool,
}

impl Prompter for Unattended {
    fn password(&self, _: PasswordRequest) -> BoxFuture<'_, Option<Secret>> {
        Box::pin(async { Some(Secret::new("saved")) })
    }
    fn key_passphrase(&self, _: PassphraseRequest) -> BoxFuture<'_, Option<Secret>> {
        Box::pin(async { None })
    }
    fn keyboard_interactive(&self, _: KbdIntRequest) -> BoxFuture<'_, Option<Vec<Secret>>> {
        let answer = self.answers.then(|| vec![Secret::new("saved")]);
        Box::pin(async move { answer })
    }
    fn confirm_unknown_host(&self, _: UnknownHost) -> BoxFuture<'_, bool> {
        Box::pin(async { false })
    }
    fn confirm_changed_host_key(&self, _: ChangedHostKey) -> BoxFuture<'_, bool> {
        Box::pin(async { false })
    }
    fn is_interactive(&self) -> bool {
        false
    }
}

/// Log in to a server wanting `stages`, with a key that needs no passphrase.
async fn staged(
    stages: &'static [MethodKind],
    methods: &[AuthMethod],
    answers: bool,
) -> Result<SshConnection, SshError> {
    let dir = tempfile::tempdir().expect("dir");
    let key = dir.path().join("id_ed25519");
    let fresh =
        PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519).expect("client key");
    let text = fresh
        .to_openssh(russh::keys::ssh_key::LineEnding::LF)
        .expect("encode");
    std::fs::write(&key, text.as_bytes()).expect("key file");
    let port = listen(Staged { stages, done: 0 }).await;
    connect(
        dir.path(),
        key,
        port,
        methods.to_vec(),
        Arc::new(Unattended { answers }),
    )
    .await
}

const ALL: [AuthMethod; 3] = [
    AuthMethod::Password,
    AuthMethod::PublicKey,
    AuthMethod::KeyboardInteractive,
];

#[tokio::test(flavor = "multi_thread")]
async fn publickey_then_password_asks_no_question_in_between() {
    let r = staged(&[MethodKind::PublicKey, MethodKind::Password], &ALL, false).await;
    assert!(r.is_ok(), "{:?}", r.err());
}

#[tokio::test(flavor = "multi_thread")]
async fn publickey_then_keyboard_interactive_is_answered_by_the_saved_password() {
    let r = staged(
        &[MethodKind::PublicKey, MethodKind::KeyboardInteractive],
        &ALL,
        true,
    )
    .await;
    assert!(r.is_ok(), "{:?}", r.err());
}

#[tokio::test(flavor = "multi_thread")]
async fn keyboard_interactive_then_password() {
    let r = staged(
        &[MethodKind::KeyboardInteractive, MethodKind::Password],
        &ALL,
        true,
    )
    .await;
    assert!(r.is_ok(), "{:?}", r.err());
}

/// The question is left open and the login ends at once, instead of sending the next method
/// into it and waiting for the time limit.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_left_open_after_a_partial_success_ends_the_login() {
    let started = std::time::Instant::now();
    let r = staged(
        &[MethodKind::PublicKey, MethodKind::KeyboardInteractive],
        &[
            AuthMethod::PublicKey,
            AuthMethod::KeyboardInteractive,
            AuthMethod::Password,
        ],
        false,
    )
    .await;
    assert!(
        matches!(r, Err(SshError::AuthFailed { .. })),
        "{:?}",
        r.err()
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(8));
}
