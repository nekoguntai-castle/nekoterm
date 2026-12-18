#![cfg(feature = "ssh")]
//! A remote forward the dialog stopped waiting for must not stay bound on the server.

mod common;
use common::hostile::{Behavior, Hostile};
use common::*;
use nekoterm_core::ssh::*;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn opts(port: u16) -> ConnectOptions {
    let tmp = std::env::temp_dir().join(format!("nekoterm-rfwd-{}-{port}", std::process::id()));
    let mut o = ConnectOptions::new("127.0.0.1", port, "tester");
    o.target.auth = vec![AuthMethod::KeyboardInteractive, AuthMethod::Password];
    o.target.identities_only = true;
    o.target.agent_socket = Some("/nonexistent/agent.sock".into());
    o.known_hosts = Some(tmp.join("known_hosts"));
    o.strict_host_key_checking = StrictHostKeyChecking::AcceptNew;
    o.connect_timeout_secs = 10;
    o
}

fn remote(port: u16) -> ForwardSpec {
    ForwardSpec::Remote {
        bind_host: None,
        bind_port: port,
        dest_host: "127.0.0.1".into(),
        dest_port: 22,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_remote_forward_that_was_given_up_on_is_cancelled_when_the_server_grants_it_late() {
    let h = Hostile::start(Behavior {
        tcpip_forward_delay_ms: 800,
        ..Behavior::default()
    })
    .await;
    let c = connect(&opts(h.port), &Arc::new(Script::new()))
        .await
        .expect("connect");
    // The caller (the forwards dialog) stops waiting long before the server answers.
    let waited =
        tokio::time::timeout(Duration::from_millis(200), c.add_forward(remote(18022))).await;
    assert!(waited.is_err(), "the wait is given up on");
    let t = Instant::now();
    while !h.cancel_requests().iter().any(|(_, p)| *p == 18022) {
        assert!(
            t.elapsed() < Duration::from_secs(5),
            "the late grant was never cancelled: {:?}",
            h.cancel_requests()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(c.forwards().is_empty(), "no entry is kept for it");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_remote_forward_that_is_waited_for_is_not_cancelled() {
    let h = Hostile::start(Behavior {
        tcpip_forward_delay_ms: 100,
        ..Behavior::default()
    })
    .await;
    let c = connect(&opts(h.port), &Arc::new(Script::new()))
        .await
        .expect("connect");
    c.add_forward(remote(18023)).await.expect("granted");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(h.cancel_requests().is_empty(), "{:?}", h.cancel_requests());
    assert_eq!(c.forwards().len(), 1);
}
