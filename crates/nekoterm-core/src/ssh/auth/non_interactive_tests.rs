//! Logins where the prompter cannot ask anybody.

use std::sync::Arc;

use futures_util::future::BoxFuture;
use russh::MethodKind;
use russh::keys::PrivateKey;
use russh::server::{Auth, Server as _};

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

impl russh::server::Server for Server {
    type Handler = Server;
    fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Server {
        Server
    }
}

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
        let mut s = Server;
        if let Ok((stream, addr)) = listener.accept().await {
            let handler = s.new_client(Some(addr));
            if let Ok(session) = russh::server::run_stream(Arc::new(cfg), stream, handler).await {
                let _ = session.await;
            }
        }
    });
    let mut opts = ConnectOptions::new("127.0.0.1", port, "tester");
    opts.target.auth = methods;
    opts.target.identity_files = vec![key];
    opts.target.identities_only = true;
    opts.target.agent_socket = Some("/nonexistent/agent.sock".into());
    opts.known_hosts = Some(dir.path().join("known_hosts"));
    opts.strict_host_key_checking = StrictHostKeyChecking::No;
    opts.connect_timeout_secs = 10;
    SshConnection::connect(&opts, Arc::new(OnlyAPassword { interactive })).await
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
