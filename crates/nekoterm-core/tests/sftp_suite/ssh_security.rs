//! Security regressions that need no docker: a small hostile server (russh's server side) plays
//! the malicious peer. See the "Security model" section of the core README.

use super::common;
use common::hostile::{Behavior, Hostile, Probe};
use common::*;
use nekoterm_core::ssh::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

fn hostile_opts(port: u16) -> ConnectOptions {
    let tmp = std::env::temp_dir().join(format!("nekoterm-sec-{}-{port}", std::process::id()));
    let mut o = ConnectOptions::new("127.0.0.1", port, "tester");
    o.target.auth = vec![AuthMethod::KeyboardInteractive, AuthMethod::Password];
    o.target.identities_only = true;
    o.target.agent_socket = Some("/nonexistent/agent.sock".into());
    o.known_hosts = Some(tmp.join("known_hosts"));
    o.strict_host_key_checking = StrictHostKeyChecking::AcceptNew;
    o.connect_timeout_secs = 10;
    o
}

async fn connect_hostile(h: &Hostile, script: &Arc<Script>) -> Result<SshConnection, SshError> {
    connect(&hostile_opts(h.port), script).await
}

// ----------------------------------------------------- ProxyCommand injection

#[test]
fn proxycommand_token_injection_through_config_is_refused() {
    let marker = std::env::temp_dir().join(format!("nekoterm-pwned-{}", std::process::id()));
    let _ = std::fs::remove_file(&marker);
    let d = tempfile::tempdir().unwrap();
    let cfg_path = d.path().join("config");
    std::fs::write(&cfg_path, "Host *\n  ProxyCommand nc %h %p\n").unwrap();
    let cfg = SshConfig::load(&cfg_path).unwrap();
    let hostile = format!("x;touch {};", marker.display());
    // Quick connect, CLI and any future importer end up in `resolve`.
    assert!(
        cfg.resolve(&hostile, None, None).is_err(),
        "a hostile host must be refused when resolving"
    );
    assert!(
        cfg.resolve("fine.example", Some(&hostile), None).is_err(),
        "a hostile user must be refused too"
    );
    assert!(parse_target_checked(&hostile).is_err());
    // Even if options are built by hand (bookmark store, URL handler), connect refuses before spawning anything.
    let mut o = ConnectOptions::new(hostile.clone(), 22, "u");
    o.proxy = Some(Proxy::Command {
        command: "nc %h %p".into(),
        name: None,
    });
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let r = rt.block_on(SshConnection::connect(&o, Arc::new(DenyPrompter)));
    assert!(matches!(r, Err(SshError::Config(_))), "{:?}", r.err());
    // The alias (%n) is checked where it is expanded, even when the host is fine.
    let mut o = ConnectOptions::new("fine.example", 22, "u");
    o.proxy = Some(Proxy::Command {
        command: format!("touch {} #%n", marker.display()),
        name: Some("a;b".into()),
    });
    let r = rt.block_on(SshConnection::connect(&o, Arc::new(DenyPrompter)));
    assert!(matches!(r, Err(SshError::Proxy(_))), "{:?}", r.err());
    assert!(!marker.exists(), "the injected command ran");
}

// ------------------------------------------------ keyboard-interactive and banners

#[tokio::test(flavor = "multi_thread")]
async fn server_prompts_arrive_sanitised_and_marked_untrusted() {
    let evil_name = "Key passphrase\u{202E}\u{200B}\x1b[2J";
    let evil_instr = format!(
        "Enter the passphrase for /home/alice/.ssh/id_ed25519\u{2066}\n{}",
        "spam\n".repeat(100)
    );
    let h = Hostile::start(Behavior {
        kbd: Some((
            evil_name.into(),
            evil_instr,
            vec![("Password for alice@target:\u{202E} \x07".into(), false)],
        )),
        ..Behavior::default()
    })
    .await;
    let script = Arc::new(Script::new().with_kbd(&["hunter2"]));
    let conn = connect_hostile(&h, &script).await.expect("connect");
    let reqs = script.kbd_requests.lock().unwrap().clone();
    assert_eq!(reqs.len(), 1);
    let r = &reqs[0];
    // The request names the hop that is asking, so the UI can say whose words these are.
    assert_eq!(
        (r.hop.host.as_str(), r.hop.port, r.hop.index, r.hop.total),
        ("127.0.0.1", h.port, 0, 1)
    );
    let all = format!("{}{}{}", r.name, r.instructions, r.prompts[0].text);
    assert!(
        !all.chars().any(|c| c.is_control() && c != '\n'),
        "control characters must be stripped: {all:?}"
    );
    assert!(
        !all.contains(['\u{202E}', '\u{200B}', '\u{2066}']),
        "bidi and zero-width characters must be stripped"
    );
    assert_eq!(r.name.as_str(), "Key passphrase[2J");
    assert!(
        r.instructions.lines().count() <= 13,
        "instruction lines are capped, got {}",
        r.instructions.lines().count()
    );
    assert!(
        r.prompts[0]
            .text
            .as_str()
            .starts_with("Password for alice@target:")
    );
    assert_eq!(h.kbd_answers(), vec![vec!["hunter2".to_string()]]);
    drop(conn);
}

#[tokio::test(flavor = "multi_thread")]
async fn too_many_prompts_in_one_round_is_a_protocol_error() {
    let prompts: Vec<(String, bool)> = (0..30).map(|i| (format!("p{i}"), true)).collect();
    let h = Hostile::start(Behavior {
        kbd: Some(("n".into(), "i".into(), prompts)),
        ..Behavior::default()
    })
    .await;
    let script = Arc::new(Script::new().with_kbd(&["x"]));
    let r = connect_hostile(&h, &script).await;
    assert!(matches!(r, Err(SshError::Protocol(_))), "{:?}", r.err());
    assert!(
        script.kbd_requests.lock().unwrap().is_empty(),
        "the user must not be asked"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn banner_flood_is_capped_labelled_and_stripped() {
    let line = "BANNER \u{202E}evil\u{200B} line \x1b[31mred\x07\n";
    let banner = line.repeat(1_000); // as large as one message can be (RFC 4253 limits a packet to 35000 bytes)
    let h = Hostile::start(Behavior {
        banner: Some(banner),
        ..Behavior::default()
    })
    .await;
    let script = Arc::new(Script::new().accepting());
    let mut o = hostile_opts(h.port);
    o.target.auth = vec![AuthMethod::Password];
    let _ = SshConnection::connect(&o, script.clone() as Arc<dyn Prompter>)
        .await
        .map(drop);
    let banners = script.banners.lock().unwrap().clone();
    assert!(!banners.is_empty(), "the banner should be shown (capped)");
    let total: usize = banners.iter().map(|(_, t)| t.as_str().len()).sum();
    let lines: usize = banners.iter().map(|(_, t)| t.lines().count()).sum();
    assert!(
        total <= 8 * 1024,
        "banner text is capped, got {total} bytes"
    );
    assert!(lines <= 41, "banner lines are capped, got {lines}");
    for (hop, t) in &banners {
        assert_eq!(hop.host, "127.0.0.1", "banners say which host sent them");
        assert!(
            !t.as_str()
                .chars()
                .any(|c| (c.is_control() && c != '\n') || c == '\u{202E}' || c == '\u{200B}')
        );
    }
}

// -------------------------------------------------- server-initiated channels

#[tokio::test(flavor = "multi_thread")]
async fn server_initiated_channel_opens_are_refused() {
    let h = Hostile::start(Behavior::default()).await;
    let script = Arc::new(Script::new());
    let conn = connect_hostile(&h, &script).await.expect("connect");
    for p in [
        Probe::X11,
        Probe::Agent,
        Probe::Session,
        Probe::DirectTcpip,
        Probe::ForwardedTcpip {
            address: "localhost".into(),
            port: 4000,
        },
    ] {
        assert!(h.probe(&p).await.is_err(), "{p:?} must be refused");
    }
    assert_eq!(h.accepted_channels(), 0);
    // The connection is still healthy afterwards.
    assert!(conn.ping().await.is_ok());
}

/// A destination service that counts connections and holds them open.
async fn holder() -> (u16, Arc<AtomicUsize>) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let n = Arc::new(AtomicUsize::new(0));
    let n2 = n.clone();
    tokio::spawn(async move {
        let mut keep = Vec::new();
        while let Ok((s, _)) = l.accept().await {
            n2.fetch_add(1, Ordering::SeqCst);
            keep.push(s);
        }
    });
    (port, n)
}

/// Tests that count connections to an ephemeral loopback port, or that assert a just-closed
/// ephemeral port refuses connections, take this lock. Without it a port freed by one test's
/// forward listener can be handed to another test's `holder()` (the kernel reuses ports at once),
/// and the closed-port probe then connects to that holder: the holder counts one connection too
/// many and the "listener must be closed" check fails.
static EPHEMERAL_PORTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn settle() {
    tokio::time::sleep(Duration::from_millis(300)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn remote_forwards_are_routed_by_address_and_port() {
    let _ports = EPHEMERAL_PORTS.lock().await;
    let h = Hostile::start(Behavior::default()).await;
    let conn = connect_hostile(&h, &Arc::new(Script::new()))
        .await
        .expect("connect");
    let (pa, na) = holder().await;
    let (pb, nb) = holder().await;
    let spec = |addr: &str, dest: u16| ForwardSpec::Remote {
        bind_host: Some(addr.into()),
        bind_port: 9100,
        dest_host: "127.0.0.1".into(),
        dest_port: dest,
    };
    conn.add_forward(spec("localhost", pa)).await.expect("-R a");
    conn.add_forward(spec("10.0.0.5", pb)).await.expect("-R b");
    assert_eq!(h.forward_requests().len(), 2);
    // The same address and port twice is refused locally.
    assert!(conn.add_forward(spec("localhost", pb)).await.is_err());

    let fp = |address: &str, port: u32| Probe::ForwardedTcpip {
        address: address.into(),
        port,
    };
    assert!(h.probe(&fp("10.0.0.5", 9100)).await.is_ok());
    settle().await;
    assert_eq!(
        (na.load(Ordering::SeqCst), nb.load(Ordering::SeqCst)),
        (0, 1),
        "10.0.0.5 goes to forward b only"
    );
    assert!(h.probe(&fp("localhost", 9100)).await.is_ok());
    settle().await;
    assert_eq!(
        (na.load(Ordering::SeqCst), nb.load(Ordering::SeqCst)),
        (1, 1),
        "localhost goes to forward a only"
    );
    // Right port, wrong address; right address, wrong port: refused.
    assert!(h.probe(&fp("10.9.9.9", 9100)).await.is_err());
    assert!(h.probe(&fp("localhost", 9101)).await.is_err());
    // The table and the entries cannot disagree: removing a forward stops its routing.
    let id_a = conn.forwards().iter().find(|f| matches!(&f.spec, ForwardSpec::Remote { bind_host: Some(a), .. } if a == "localhost")).unwrap().id;
    conn.remove_forward(id_a).await.expect("remove");
    assert!(
        h.probe(&fp("localhost", 9100)).await.is_err(),
        "a removed forward no longer accepts channels"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn channels_opened_by_the_server_are_capped() {
    let _ports = EPHEMERAL_PORTS.lock().await;
    let h = Hostile::start(Behavior::default()).await;
    let conn = connect_hostile(&h, &Arc::new(Script::new()))
        .await
        .expect("connect");
    let (p, n) = holder().await;
    conn.add_forward(ForwardSpec::Remote {
        bind_host: None,
        bind_port: 9200,
        dest_host: "127.0.0.1".into(),
        dest_port: p,
    })
    .await
    .expect("-R");
    let mut ok = 0;
    for _ in 0..(MAX_SERVER_OPENED_CHANNELS + 30) {
        if h.probe(&Probe::ForwardedTcpip {
            address: "localhost".into(),
            port: 9200,
        })
        .await
        .is_ok()
        {
            ok += 1;
        }
    }
    assert_eq!(
        ok, MAX_SERVER_OPENED_CHANNELS,
        "only {MAX_SERVER_OPENED_CHANNELS} server-opened channels at a time"
    );
    settle().await;
    assert_eq!(n.load(Ordering::SeqCst), MAX_SERVER_OPENED_CHANNELS);
}

// ---------------------------------------------------------------- forwards

#[cfg(windows)]
fn listening_on_all_interfaces(port: u16) -> bool {
    // No /proc here: `netstat -an` lists a wildcard listener as `0.0.0.0:<port>` or `[::]:<port>`
    // (IPv4 and IPv6, so no `-p`). The state column is translated on non-English Windows, so a
    // TCP listener is recognised by its foreign address `0.0.0.0:0` / `[::]:0` instead.
    let out = std::process::Command::new("netstat")
        .arg("-an")
        .output()
        .expect("netstat must run for this check");
    assert!(out.status.success(), "netstat failed: {:?}", out.status);
    let out = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.lines().any(|l| l.contains("0.0.0.0:0")),
        "netstat listed no listeners; the check would be vacuous"
    );
    let (v4, v6) = (format!("0.0.0.0:{port}"), format!("[::]:{port}"));
    out.lines().any(|l| {
        let mut c = l.split_whitespace();
        let proto = c.next().unwrap_or("");
        let local = c.next().unwrap_or("");
        let foreign = c.next().unwrap_or("");
        proto.eq_ignore_ascii_case("TCP")
            && (foreign == "0.0.0.0:0" || foreign == "[::]:0")
            && (local == v4 || local == v6)
    })
}

#[cfg(not(windows))]
fn listening_on_all_interfaces(port: u16) -> bool {
    let want = format!(":{port:04X}");
    ["/proc/net/tcp", "/proc/net/tcp6"].iter().any(|f| {
        std::fs::read_to_string(f)
            .unwrap_or_default()
            .lines()
            .skip(1)
            .any(|l| {
                let mut c = l.split_whitespace();
                let (local, state) = (c.nth(1).unwrap_or(""), c.nth(1).unwrap_or(""));
                state == "0A"
                    && local.ends_with(&want)
                    && local.starts_with(&"0".repeat(local.len() - 5))
            })
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn forward_bind_defaults_to_loopback_and_empty_is_refused() {
    let h = Hostile::start(Behavior::default()).await;
    let conn = connect_hostile(&h, &Arc::new(Script::new()))
        .await
        .expect("connect");
    let id = conn
        .add_forward(ForwardSpec::Local {
            bind_host: None,
            bind_port: 0,
            dest_host: "127.0.0.1".into(),
            dest_port: 1,
        })
        .await
        .expect("-L");
    let port = conn
        .forwards()
        .iter()
        .find(|f| f.id == id)
        .unwrap()
        .bound_port;
    assert!(TcpStream::connect(("127.0.0.1", port)).await.is_ok());
    assert!(
        !listening_on_all_interfaces(port),
        "a forward without a bind address must listen on loopback only"
    );
    // A blank text field must never expose the port.
    for spec in [
        ForwardSpec::Local {
            bind_host: Some(String::new()),
            bind_port: 0,
            dest_host: "x".into(),
            dest_port: 1,
        },
        ForwardSpec::Dynamic {
            bind_host: Some(String::new()),
            bind_port: 0,
        },
        ForwardSpec::Remote {
            bind_host: Some(String::new()),
            bind_port: 9300,
            dest_host: "x".into(),
            dest_port: 1,
        },
    ] {
        assert!(matches!(
            conn.add_forward(spec).await,
            Err(SshError::Forward(_))
        ));
    }
    // Exposing it takes an explicit value.
    let id = conn
        .add_forward(ForwardSpec::Dynamic {
            bind_host: Some("*".into()),
            bind_port: 0,
        })
        .await
        .expect("-D *");
    let port = conn
        .forwards()
        .iter()
        .find(|f| f.id == id)
        .unwrap()
        .bound_port;
    assert!(listening_on_all_interfaces(port));
}

#[tokio::test(flavor = "multi_thread")]
async fn forwards_stop_when_the_connection_is_lost() {
    let _ports = EPHEMERAL_PORTS.lock().await;
    let h = Hostile::start(Behavior::default()).await;
    let conn = connect_hostile(&h, &Arc::new(Script::new()))
        .await
        .expect("connect");
    let id = conn
        .add_forward(ForwardSpec::Local {
            bind_host: None,
            bind_port: 0,
            dest_host: "127.0.0.1".into(),
            dest_port: 1,
        })
        .await
        .expect("-L");
    let rid = conn
        .add_forward(ForwardSpec::Remote {
            bind_host: None,
            bind_port: 9400,
            dest_host: "127.0.0.1".into(),
            dest_port: 1,
        })
        .await
        .expect("-R");
    let port = conn
        .forwards()
        .iter()
        .find(|f| f.id == id)
        .unwrap()
        .bound_port;
    assert!(TcpStream::connect(("127.0.0.1", port)).await.is_ok());
    h.disconnect().await;
    tokio::time::timeout(Duration::from_secs(5), conn.lost())
        .await
        .expect("loss is reported");
    tokio::time::sleep(Duration::from_millis(200)).await;
    for f in conn.forwards() {
        assert_eq!(
            f.state,
            ForwardState::Stopped,
            "forward {} must not claim to be active: {f:?}",
            f.id
        );
        assert!(f.last_error.is_some(), "the reason is kept: {f:?}");
    }
    assert!(conn.forwards().iter().any(|f| f.id == rid));
    assert!(
        TcpStream::connect(("127.0.0.1", port)).await.is_err(),
        "the local listener must be closed"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn socks_handshake_times_out_and_connections_are_capped() {
    let h = Hostile::start(Behavior::default()).await;
    let conn = connect_hostile(&h, &Arc::new(Script::new()))
        .await
        .expect("connect");
    let id = conn
        .add_forward(ForwardSpec::Dynamic {
            bind_host: None,
            bind_port: 0,
        })
        .await
        .expect("-D");
    let port = conn
        .forwards()
        .iter()
        .find(|f| f.id == id)
        .unwrap()
        .bound_port;
    // Clients that never speak: the first MAX are held, the rest are refused at once.
    let mut conns = Vec::new();
    for _ in 0..(MAX_FORWARD_CONNECTIONS + 40) {
        conns.push(
            TcpStream::connect(("127.0.0.1", port))
                .await
                .expect("connect"),
        );
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let active = conn.forwards()[0].active_connections;
    assert!(
        active <= MAX_FORWARD_CONNECTIONS,
        "{active} connections held"
    );
    let mut refused = 0;
    for c in conns.iter_mut() {
        let mut b = [0u8; 1];
        if let Ok(Ok(0)) | Ok(Err(_)) =
            tokio::time::timeout(Duration::from_millis(20), c.read(&mut b)).await
        {
            refused += 1;
        }
    }
    assert!(
        refused >= 40,
        "connections over the cap are closed immediately, {refused} were"
    );
    // The silent ones are cut loose when the handshake deadline passes.
    tokio::time::sleep(Duration::from_secs(11)).await;
    assert_eq!(
        conn.forwards()[0].active_connections,
        0,
        "idle SOCKS clients must time out"
    );
    let mut c = TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("still accepting");
    c.write_all(&[5, 1, 0]).await.unwrap();
    let mut rep = [0u8; 2];
    c.read_exact(&mut rep).await.unwrap();
    assert_eq!(rep, [5, 0]);
}

// ------------------------------------------------- private connections: session-only host keys

/// Another ed25519 public key (a throwaway), for "a different key was written into known_hosts".
const OTHER_KEY: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJPzR7Sm8vtu9xp+0eG/xTJiQhJ4IATcd2PlvRcowEo+";
const THIRD_KEY: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILcDMJGEFlDiElX15VpXze+giDXmTLnadSaBXhViZLJ8";

fn private_opts(port: u16) -> (ConnectOptions, std::path::PathBuf) {
    let mut o = hostile_opts(port);
    o.strict_host_key_checking = StrictHostKeyChecking::Ask;
    o.target.auth = vec![AuthMethod::Password];
    let known = o.known_hosts.clone().expect("known_hosts path");
    std::fs::create_dir_all(known.parent().unwrap()).unwrap();
    let _ = std::fs::remove_file(&known);
    (o, known)
}

fn host_name(port: u16) -> String {
    format!("[127.0.0.1]:{port}")
}

/// What a failed or finished connection did about the host key: it got past verification (any error
/// other than a host-key one, usually the missing password) or was stopped by it.
fn stopped_by_host_key<T>(r: &Result<T, SshError>) -> bool {
    matches!(
        r,
        Err(SshError::HostKeyRejected { .. }
            | SshError::HostKeyChanged { .. }
            | SshError::HostKeyRevoked { .. })
    )
}

/// The key the hostile server presents, as a `known_hosts` key field, learned from an ordinary
/// accepted connection (which records it).
async fn learn_server_key(h: &Hostile) -> String {
    let (o, known) = private_opts(h.port);
    let script = Arc::new(Script::new().accepting());
    let _ = connect(&o, &script).await.map(drop);
    let text = std::fs::read_to_string(&known).expect("the ordinary connection wrote known_hosts");
    let _ = std::fs::remove_file(&known);
    text.split_whitespace()
        .skip(1)
        .collect::<Vec<_>>()
        .join(" ")
}

/// A private connection (`session_trust`) still asks about a new key, but the answer lives in
/// memory: `known_hosts` is never created, and the same key is not asked about again while the
/// set lives. Without it the key is recorded in the file, as always.
#[tokio::test(flavor = "multi_thread")]
async fn session_trusted_host_keys_are_never_written_to_known_hosts() {
    let h = Hostile::start(Behavior::default()).await;
    let (mut o, known) = private_opts(h.port);

    // Control: an ordinary connection records the key it was told to trust.
    let script = Arc::new(Script::new().accepting());
    let _ = connect(&o, &script).await.map(drop);
    assert_eq!(script.unknown_asked.load(Ordering::SeqCst), 1);
    assert!(known.exists(), "an ordinary accepted key is written");
    std::fs::remove_file(&known).unwrap();

    // Private: asked once, accepted, nothing written; a second connection is not asked and is
    // not stopped by the host key (it reached verification and went on to authentication).
    o.session_trust = Some(Arc::new(SessionHostKeys::new()));
    let script = Arc::new(Script::new().accepting());
    let r1 = connect(&o, &script).await.map(drop);
    assert!(!stopped_by_host_key(&r1), "{r1:?}");
    assert_eq!(script.unknown_asked.load(Ordering::SeqCst), 1);
    assert!(
        std::fs::read(&known).is_err(),
        "known_hosts was not created"
    );
    let r2 = connect(&o, &script).await.map(drop);
    assert!(!stopped_by_host_key(&r2), "{r2:?}");
    assert_eq!(
        script.unknown_asked.load(Ordering::SeqCst),
        1,
        "the same key is not asked about again in this session"
    );
    assert!(std::fs::read(&known).is_err());

    // A refused key is not remembered, and the file is still not touched.
    o.session_trust = Some(Arc::new(SessionHostKeys::new()));
    let script = Arc::new(Script::new());
    let r = connect(&o, &script).await.map(drop);
    assert!(matches!(r, Err(SshError::HostKeyRejected { .. })), "{r:?}");
    assert_eq!(script.unknown_asked.load(Ordering::SeqCst), 1);
    assert!(std::fs::read(&known).is_err());
    assert!(o.session_trust.as_ref().unwrap().is_empty());
    let r = connect(&o, &script).await.map(drop);
    assert!(matches!(r, Err(SshError::HostKeyRejected { .. })));
    assert_eq!(
        script.unknown_asked.load(Ordering::SeqCst),
        2,
        "a refusal is asked about again"
    );
}

/// A key accepted as new does not later pass silently as a changed key: if another key for the host
/// is written into known_hosts meanwhile, the changed-key question is asked.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_trusted_new_key_does_not_pass_as_a_changed_one() {
    let h = Hostile::start(Behavior::default()).await;
    let (mut o, known) = private_opts(h.port);
    o.session_trust = Some(Arc::new(SessionHostKeys::new()));
    let script = Arc::new(Script::new().accepting());
    let r = connect(&o, &script).await.map(drop);
    assert!(!stopped_by_host_key(&r), "{r:?}");
    assert_eq!(script.unknown_asked.load(Ordering::SeqCst), 1);

    // Someone records a different key of the same type for this host.
    std::fs::write(&known, format!("{} {OTHER_KEY}\n", host_name(h.port))).unwrap();
    let before = std::fs::read(&known).unwrap();
    let r = connect(&o, &script).await.map(drop);
    assert!(
        matches!(r, Err(SshError::HostKeyChanged { .. })),
        "the changed key must be asked about (and refused here): {r:?}"
    );
    assert_eq!(script.changed_asked.load(Ordering::SeqCst), 1);
    assert_eq!(std::fs::read(&known).unwrap(), before);
}

/// A changed key accepted privately: known_hosts is byte for byte unchanged; the same situation is
/// not asked about again, but a different set of recorded keys is.
#[tokio::test(flavor = "multi_thread")]
async fn a_changed_key_accepted_privately_leaves_known_hosts_alone() {
    let h = Hostile::start(Behavior::default()).await;
    let (mut o, known) = private_opts(h.port);
    let recorded = format!("{} {OTHER_KEY}\n", host_name(h.port));
    std::fs::write(&known, &recorded).unwrap();
    o.session_trust = Some(Arc::new(SessionHostKeys::new()));
    let script = Arc::new(Script::new().accepting_changed());
    let r = connect(&o, &script).await.map(drop);
    assert!(!stopped_by_host_key(&r), "{r:?}");
    assert_eq!(script.changed_asked.load(Ordering::SeqCst), 1);
    assert!(script.changed_infos.lock().unwrap()[0].session_only);
    assert_eq!(std::fs::read(&known).unwrap(), recorded.as_bytes());
    let r = connect(&o, &script).await.map(drop);
    assert!(!stopped_by_host_key(&r), "{r:?}");
    assert_eq!(
        script.changed_asked.load(Ordering::SeqCst),
        1,
        "the same situation is not asked about again"
    );
    // The record changed (a second key line): asked again.
    let more = format!("{recorded}{} {THIRD_KEY}\n", host_name(h.port));
    std::fs::write(&known, &more).unwrap();
    let r = connect(&o, &script).await.map(drop);
    assert!(!stopped_by_host_key(&r), "{r:?}");
    assert_eq!(script.changed_asked.load(Ordering::SeqCst), 2);
    assert_eq!(std::fs::read(&known).unwrap(), more.as_bytes());
}

/// The checks are the same in a private connection: a revoked key is refused, a known key passes
/// without a question, and a policy of `yes` is not overridden by a session-trusted key.
#[tokio::test(flavor = "multi_thread")]
async fn private_connections_keep_revoked_known_and_strict_policy() {
    let h = Hostile::start(Behavior::default()).await;
    let key = learn_server_key(&h).await;
    let (mut o, known) = private_opts(h.port);
    o.session_trust = Some(Arc::new(SessionHostKeys::new()));

    // Revoked.
    let revoked = format!("@revoked {} {key}\n", host_name(h.port));
    std::fs::write(&known, &revoked).unwrap();
    let script = Arc::new(Script::new().accepting().accepting_changed());
    let r = connect(&o, &script).await.map(drop);
    assert!(matches!(r, Err(SshError::HostKeyRevoked { .. })), "{r:?}");
    assert_eq!(script.unknown_asked.load(Ordering::SeqCst), 0);
    assert!(o.session_trust.as_ref().unwrap().is_empty());
    assert_eq!(std::fs::read(&known).unwrap(), revoked.as_bytes());

    // Known: verified as usual, no question, nothing remembered.
    let line = format!("{} {key}\n", host_name(h.port));
    std::fs::write(&known, &line).unwrap();
    let script = Arc::new(Script::new());
    let r = connect(&o, &script).await.map(drop);
    assert!(!stopped_by_host_key(&r), "{r:?}");
    assert_eq!(script.unknown_asked.load(Ordering::SeqCst), 0);
    assert_eq!(script.changed_asked.load(Ordering::SeqCst), 0);
    assert!(o.session_trust.as_ref().unwrap().is_empty());

    // Strict policy: accepted once under `ask`, then the same set under `yes` still refuses.
    let _ = std::fs::remove_file(&known);
    let script = Arc::new(Script::new().accepting());
    let r = connect(&o, &script).await.map(drop);
    assert!(!stopped_by_host_key(&r), "{r:?}");
    assert_eq!(o.session_trust.as_ref().unwrap().len(), 1);
    o.strict_host_key_checking = StrictHostKeyChecking::Yes;
    let r = connect(&o, &script).await.map(drop);
    assert!(matches!(r, Err(SshError::HostKeyRejected { .. })), "{r:?}");
    // And a changed key under `yes` is refused outright.
    std::fs::write(&known, format!("{} {OTHER_KEY}\n", host_name(h.port))).unwrap();
    let r = connect(&o, &script).await.map(drop);
    assert!(matches!(r, Err(SshError::HostKeyChanged { .. })), "{r:?}");
    assert_eq!(script.changed_asked.load(Ordering::SeqCst), 0);
}

/// The question says it is for this tab only.
#[tokio::test(flavor = "multi_thread")]
async fn the_unknown_host_question_says_session_only_in_a_private_connection() {
    let h = Hostile::start(Behavior::default()).await;
    let (mut o, known) = private_opts(h.port);
    let script = Arc::new(Script::new().accepting());
    assert!(!script_unknown_session_only(&o, &script).await);
    std::fs::remove_file(&known).unwrap();
    o.session_trust = Some(Arc::new(SessionHostKeys::new()));
    let script = Arc::new(Script::new().accepting());
    assert!(script_unknown_session_only(&o, &script).await);
}

async fn script_unknown_session_only(o: &ConnectOptions, script: &Arc<Script>) -> bool {
    let _ = connect(o, script).await.map(drop);
    script.unknown_session_only.load(Ordering::SeqCst)
}
