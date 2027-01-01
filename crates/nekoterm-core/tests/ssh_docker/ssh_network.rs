//! Jump hosts, proxies and port forwarding against the docker fixture.

use super::common;
use common::*;
use nekoterm_core::ssh::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

fn inner_ep(fx: &Fx) -> Endpoint {
    let mut e = Endpoint::new("inner", 22, "tester");
    e.identity_files = vec![fx.key("id_ed25519")];
    e.identities_only = true;
    e.auth = vec![AuthMethod::PublicKey];
    e
}

fn bastion_ep(fx: &Fx) -> Endpoint {
    let mut e = Endpoint::new("127.0.0.1", fx.modern(), "tester");
    e.identity_files = vec![fx.key("id_ed25519")];
    e.identities_only = true;
    e.auth = vec![AuthMethod::PublicKey];
    e
}

/// What the bastion sees of the inner host right now. A refused onward channel (`ConnectFailed`) is the
/// bastion failing to reach `inner:22`; this says whether the name resolves and the port answers, so a
/// failure under load shows which of the two it was.
fn inner_probe(fx: &Fx) -> String {
    fx.exec(
        &fx.bastion,
        "getent hosts inner; nc -z -w 2 inner 22 2>&1; echo nc-rc=$?",
    )
}

async fn hostname(c: &SshConnection) -> String {
    let mut sh = shell(c).await;
    sh.run("hostname").await.trim().to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn jump_host_chain() {
    let fx = fx!();
    let inner_name = fx.exec(&fx.inner, "hostname").trim().to_string();
    let bastion_name = fx.exec(&fx.bastion, "hostname").trim().to_string();
    assert!(!inner_name.is_empty());

    // The inner host is not reachable from here directly.
    let mut o = base_opts(fx, 22, &[AuthMethod::PublicKey]);
    o.opts.target = inner_ep(fx);
    let p = Arc::new(Script::new().accepting());
    assert!(
        matches!(
            connect(&o.opts, &p).await,
            Err(SshError::HostUnreachable { .. })
        ),
        "inner must not be reachable directly"
    );

    // One jump.
    o.opts.jumps = vec![bastion_ep(fx)];
    let p = Arc::new(Script::new().accepting());
    let c = connect(&o.opts, &p)
        .await
        .unwrap_or_else(|e| panic!("via one jump: {e:?}\nbastion -> inner: {}", inner_probe(fx)));
    assert_eq!(hostname(&c).await, inner_name);
    assert_eq!(
        p.unknown_asked.load(SeqCst),
        2,
        "both hops verify their host key"
    );
    let kh = std::fs::read_to_string(&o.kh).unwrap();
    assert!(
        kh.contains(&format!("[127.0.0.1]:{}", fx.modern()))
            && kh.lines().any(|l| l.starts_with("inner ")),
        "{kh}"
    );

    // Three hops: bastion -> inner -> bastion (reachable from inner through the internal network).
    let mut o = base_opts(fx, 22, &[AuthMethod::PublicKey]);
    let mut last = Endpoint::new("bastion", 2201, "tester");
    last.identity_files = vec![fx.key("id_ed25519")];
    last.identities_only = true;
    last.auth = vec![AuthMethod::PublicKey];
    o.opts.target = last;
    o.opts.jumps = vec![bastion_ep(fx), inner_ep(fx)];
    let p = Arc::new(Script::new().accepting());
    let c = connect(&o.opts, &p).await.expect("three hops");
    assert_eq!(hostname(&c).await, bastion_name);
    assert_eq!(p.unknown_asked.load(SeqCst), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn jump_failure_names_the_hop() {
    let fx = fx!();
    let mut o = base_opts(fx, 22, &[AuthMethod::PublicKey]);
    o.opts.target = inner_ep(fx);
    let mut bad = bastion_ep(fx);
    bad.identity_files = vec![fx.key("id_unknown")];
    o.opts.jumps = vec![bad];
    let p = Arc::new(Script::new().accepting());
    match connect(&o.opts, &p).await {
        Err(SshError::Jump { hop: 0, source, .. }) => {
            assert!(matches!(*source, SshError::AuthFailed { .. }), "{source}")
        }
        other => panic!("expected Jump error, got {:?}", other.err()),
    }
    // A jump host that refuses the onward connection.
    let mut o = base_opts(fx, 22, &[AuthMethod::PublicKey]);
    o.opts.target = Endpoint::new("no-such-host.invalid", 22, "tester");
    o.opts.jumps = vec![bastion_ep(fx)];
    let p = Arc::new(Script::new().accepting());
    assert!(connect(&o.opts, &p).await.is_err());
}

/// bastion -> inner -> bastion again: the inner host is a *middle* hop. Its credentials would be
/// the password / keyboard-interactive prompts below; neither may ever be asked.
fn three_hops_with_password_inner(fx: &Fx) -> Opts {
    let mut o = base_opts(fx, 22, &[AuthMethod::PublicKey]);
    let mut last = Endpoint::new("bastion", 2201, "tester");
    last.identity_files = vec![fx.key("id_ed25519")];
    last.identities_only = true;
    last.auth = vec![AuthMethod::PublicKey];
    let mut inner = inner_ep(fx);
    inner.auth = vec![AuthMethod::KeyboardInteractive, AuthMethod::Password];
    o.opts.target = last;
    o.opts.jumps = vec![bastion_ep(fx), inner];
    // The first hop is already trusted.
    let key = fx.host_pub("ed25519");
    let key: Vec<&str> = key.split_whitespace().take(2).collect();
    std::fs::write(
        &o.kh,
        format!("[127.0.0.1]:{} {}\n", fx.modern(), key.join(" ")),
    )
    .unwrap();
    o
}

fn auth_stages(p: &Script) -> Vec<String> {
    p.stages
        .lock()
        .unwrap()
        .iter()
        .filter(|s| s.starts_with("auth "))
        .cloned()
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn unknown_host_key_on_an_inner_hop_gets_no_credentials() {
    let fx = fx!();
    let o = three_hops_with_password_inner(fx);
    let p = Arc::new(
        Script::new()
            .with_password("secret-pw")
            .with_kbd(&["secret-pw"]),
    ); // does not accept unknown hosts
    match connect(&o.opts, &p).await {
        Err(SshError::Jump { hop: 1, source, .. }) => assert!(
            matches!(*source, SshError::HostKeyRejected { .. }),
            "{source}"
        ),
        other => panic!(
            "expected a refusal on hop 1, got {:?}\nbastion -> inner: {}",
            other.err(),
            inner_probe(fx)
        ),
    }
    assert_eq!(p.unknown_asked.load(SeqCst), 1);
    assert_eq!(
        (
            p.password_asked.load(SeqCst),
            p.kbd_rounds.load(SeqCst),
            p.passphrase_asked.load(SeqCst)
        ),
        (0, 0, 0),
        "no credential prompt for an unverified host"
    );
    assert_eq!(
        auth_stages(&p),
        vec!["auth publickey"],
        "only the trusted first hop was authenticated: {:?}",
        p.stages.lock().unwrap()
    );
    let kh = std::fs::read_to_string(&o.kh).unwrap();
    assert!(!kh.contains("inner"), "a refused key must not be recorded");
}

#[tokio::test(flavor = "multi_thread")]
async fn changed_host_key_on_an_inner_hop_gets_no_credentials() {
    let fx = fx!();
    let o = three_hops_with_password_inner(fx);
    let other = std::fs::read_to_string(fx.key("other_host_ed25519.pub")).unwrap();
    let other: Vec<&str> = other.split_whitespace().take(2).collect();
    let mut kh = std::fs::read_to_string(&o.kh).unwrap();
    kh.push_str(&format!("inner {}\n", other.join(" ")));
    std::fs::write(&o.kh, kh).unwrap();
    let p = Arc::new(
        Script::new()
            .accepting()
            .with_password("secret-pw")
            .with_kbd(&["secret-pw"]),
    ); // accepts unknown, refuses changed
    match connect(&o.opts, &p).await {
        Err(SshError::Jump { hop: 1, source, .. }) => assert!(
            matches!(*source, SshError::HostKeyChanged { .. }),
            "{source}"
        ),
        other => panic!(
            "expected a refusal on hop 1, got {:?}\nbastion -> inner: {}",
            other.err(),
            inner_probe(fx)
        ),
    }
    assert_eq!(p.changed_asked.load(SeqCst), 1);
    assert_eq!(
        (p.password_asked.load(SeqCst), p.kbd_rounds.load(SeqCst)),
        (0, 0)
    );
    assert_eq!(auth_stages(&p), vec!["auth publickey"]);
    let info = p.changed_infos.lock().unwrap();
    assert_eq!(
        (
            info[0].hop.host.as_str(),
            info[0].hop.index,
            info[0].hop.total
        ),
        ("inner", 1, 3),
        "the prompt names the hop"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn each_jump_hop_can_use_its_own_known_hosts_file_and_policy() {
    let fx = fx!();
    let mut o = base_opts(fx, 22, &[AuthMethod::PublicKey]);
    let tmp = tempfile::tempdir().unwrap();
    let inner_kh = tmp.path().join("inner_known_hosts");
    let mut inner = inner_ep(fx);
    inner.known_hosts = Some(inner_kh.clone());
    o.opts.target = inner;
    o.opts.jumps = vec![bastion_ep(fx)];
    let p = Arc::new(Script::new().accepting());
    let _c = connect(&o.opts, &p).await.expect("via jump");
    assert!(
        std::fs::read_to_string(&inner_kh)
            .unwrap()
            .starts_with("inner "),
        "the inner key goes to the inner hop's file"
    );
    let main = std::fs::read_to_string(&o.kh).unwrap();
    assert!(
        main.contains(&format!("[127.0.0.1]:{}", fx.modern())) && !main.contains("inner"),
        "{main}"
    );
    // A per-hop policy: the jump host refuses unknown keys even though the connection default would ask.
    let mut o = base_opts(fx, 22, &[AuthMethod::PublicKey]);
    let mut b = bastion_ep(fx);
    b.strict_host_key_checking = Some(StrictHostKeyChecking::Yes);
    o.opts.target = inner_ep(fx);
    o.opts.jumps = vec![b];
    let p = Arc::new(Script::new().accepting());
    assert!(matches!(
        connect(&o.opts, &p).await,
        Err(SshError::Jump { hop: 0, .. })
    ));
    assert_eq!(p.unknown_asked.load(SeqCst), 0, "policy yes never asks");
}

// ------------------------------------------------------------- proxies

struct ProxyStats {
    conns: AtomicUsize,
    seen: std::sync::Mutex<Vec<String>>,
}

/// SOCKS5 proxy for the tests. `creds`: require username/password.
async fn socks5_proxy(creds: Option<(&'static str, &'static str)>) -> (u16, Arc<ProxyStats>) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let stats = Arc::new(ProxyStats {
        conns: AtomicUsize::new(0),
        seen: Default::default(),
    });
    let st = stats.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut c, _)) = l.accept().await else {
                return;
            };
            let st = st.clone();
            tokio::spawn(async move {
                let mut h = [0u8; 2];
                if c.read_exact(&mut h).await.is_err() {
                    return;
                }
                let mut m = vec![0u8; h[1] as usize];
                if c.read_exact(&mut m).await.is_err() {
                    return;
                }
                if let Some((u, p)) = creds {
                    if !m.contains(&2) {
                        let _ = c.write_all(&[5, 0xff]).await;
                        return;
                    }
                    let _ = c.write_all(&[5, 2]).await;
                    let mut v = [0u8; 2];
                    if c.read_exact(&mut v).await.is_err() {
                        return;
                    }
                    let mut user = vec![0u8; v[1] as usize];
                    let _ = c.read_exact(&mut user).await;
                    let mut pl = [0u8; 1];
                    let _ = c.read_exact(&mut pl).await;
                    let mut pass = vec![0u8; pl[0] as usize];
                    let _ = c.read_exact(&mut pass).await;
                    if user != u.as_bytes() || pass != p.as_bytes() {
                        let _ = c.write_all(&[1, 1]).await;
                        return;
                    }
                    let _ = c.write_all(&[1, 0]).await;
                } else {
                    let _ = c.write_all(&[5, 0]).await;
                }
                let mut r = [0u8; 4];
                if c.read_exact(&mut r).await.is_err() {
                    return;
                }
                let host = match r[3] {
                    1 => {
                        let mut a = [0u8; 4];
                        let _ = c.read_exact(&mut a).await;
                        std::net::Ipv4Addr::from(a).to_string()
                    }
                    3 => {
                        let mut l = [0u8; 1];
                        let _ = c.read_exact(&mut l).await;
                        let mut n = vec![0u8; l[0] as usize];
                        let _ = c.read_exact(&mut n).await;
                        String::from_utf8_lossy(&n).to_string()
                    }
                    _ => return,
                };
                let mut pb = [0u8; 2];
                let _ = c.read_exact(&mut pb).await;
                let port = u16::from_be_bytes(pb);
                st.seen.lock().unwrap().push(format!("{host}:{port}"));
                let Ok(mut up) = TcpStream::connect((host.as_str(), port)).await else {
                    let _ = c.write_all(&[5, 5, 0, 1, 0, 0, 0, 0, 0, 0]).await;
                    return;
                };
                st.conns.fetch_add(1, SeqCst);
                let _ = c.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await;
                let _ = tokio::io::copy_bidirectional(&mut c, &mut up).await;
            });
        }
    });
    (port, stats)
}

/// HTTP CONNECT proxy. `auth`: required `Proxy-Authorization` header value.
async fn http_proxy(auth: Option<String>) -> (u16, Arc<ProxyStats>) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let stats = Arc::new(ProxyStats {
        conns: AtomicUsize::new(0),
        seen: Default::default(),
    });
    let st = stats.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut c, _)) = l.accept().await else {
                return;
            };
            let (st, auth) = (st.clone(), auth.clone());
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut b = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    if c.read_exact(&mut b).await.is_err() {
                        return;
                    }
                    head.push(b[0]);
                }
                let text = String::from_utf8_lossy(&head).to_string();
                let first = text.lines().next().unwrap_or("").to_string();
                let target = first.split_whitespace().nth(1).unwrap_or("").to_string();
                if let Some(a) = &auth
                    && !text
                        .lines()
                        .any(|l| l.eq_ignore_ascii_case(&format!("Proxy-Authorization: {a}")))
                {
                    let _ = c
                        .write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n")
                        .await;
                    return;
                }
                st.seen.lock().unwrap().push(target.clone());
                let Ok(mut up) = TcpStream::connect(target.as_str()).await else {
                    let _ = c.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n").await;
                    return;
                };
                st.conns.fetch_add(1, SeqCst);
                let _ = c
                    .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                    .await;
                let _ = tokio::io::copy_bidirectional(&mut c, &mut up).await;
            });
        }
    });
    (port, stats)
}

fn via(fx: &Fx, proxy: Proxy) -> Opts {
    let mut o = key_opts(fx, fx.modern(), "id_ed25519");
    o.opts.proxy = Some(proxy);
    o
}

/// A prompter that answers the proxy's password question and counts it, otherwise `Script`.
struct ProxyPw {
    inner: Script,
    answer: &'static str,
    asked: AtomicUsize,
}

type Fut<'a, T> = futures_util::future::BoxFuture<'a, T>;

impl Prompter for ProxyPw {
    fn password(&self, r: PasswordRequest) -> Fut<'_, Option<Secret>> {
        self.inner.password(r)
    }
    fn key_passphrase(&self, r: PassphraseRequest) -> Fut<'_, Option<Secret>> {
        self.inner.key_passphrase(r)
    }
    fn proxy_password(&self, r: ProxyPasswordRequest) -> Fut<'_, Result<Option<Secret>, String>> {
        assert_eq!(r.username, "pu");
        self.asked.fetch_add(1, SeqCst);
        let a = self.answer;
        Box::pin(async move { Ok(Some(Secret::new(a))) })
    }
    fn keyboard_interactive(&self, r: KbdIntRequest) -> Fut<'_, Option<Vec<Secret>>> {
        self.inner.keyboard_interactive(r)
    }
    fn confirm_unknown_host(&self, r: UnknownHost) -> Fut<'_, bool> {
        self.inner.confirm_unknown_host(r)
    }
    fn confirm_changed_host_key(&self, r: ChangedHostKey) -> Fut<'_, bool> {
        self.inner.confirm_changed_host_key(r)
    }
}

/// The proxy password need not be in the options: the engine asks the prompter when it dials the proxy.
#[tokio::test(flavor = "multi_thread")]
async fn the_proxy_password_is_asked_from_the_prompter_when_the_options_carry_none() {
    let fx = fx!();
    let (pp, stats) = socks5_proxy(Some(("pu", "pp"))).await;
    let o = via(
        fx,
        Proxy::Socks5 {
            host: "127.0.0.1".into(),
            port: pp,
            username: Some("pu".into()),
            password: None,
        },
    );
    let good = Arc::new(ProxyPw {
        inner: Script::new().accepting(),
        answer: "pp",
        asked: AtomicUsize::new(0),
    });
    SshConnection::connect(&o.opts, good.clone() as Arc<dyn Prompter>)
        .await
        .expect("socks5 with the password from the prompter");
    assert_eq!(good.asked.load(SeqCst), 1);
    assert_eq!(stats.conns.load(SeqCst), 1);
    // A wrong answer is a proxy refusal, and the options never held a password to put it in.
    let bad = Arc::new(ProxyPw {
        inner: Script::new().accepting(),
        answer: "wrong",
        asked: AtomicUsize::new(0),
    });
    match SshConnection::connect(&o.opts, bad.clone() as Arc<dyn Prompter>).await {
        Err(SshError::Proxy(m)) => assert!(m.contains("rejected") && !m.contains("wrong"), "{m}"),
        other => panic!("expected Proxy error: {:?}", other.err()),
    }
    // With a password already in the options the prompter is not asked at all.
    let o2 = via(
        fx,
        Proxy::Socks5 {
            host: "127.0.0.1".into(),
            port: pp,
            username: Some("pu".into()),
            password: Some(Secret::new("pp")),
        },
    );
    let never = Arc::new(ProxyPw {
        inner: Script::new().accepting(),
        answer: "x",
        asked: AtomicUsize::new(0),
    });
    SshConnection::connect(&o2.opts, never.clone() as Arc<dyn Prompter>)
        .await
        .expect("socks5 with the password in the options");
    assert_eq!(never.asked.load(SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn socks5_proxy_with_and_without_auth() {
    let fx = fx!();
    let (pp, stats) = socks5_proxy(None).await;
    let o = via(
        fx,
        Proxy::Socks5 {
            host: "127.0.0.1".into(),
            port: pp,
            username: None,
            password: None,
        },
    );
    let c = connect(&o.opts, &Arc::new(Script::new().accepting()))
        .await
        .expect("via socks5");
    assert!(!hostname(&c).await.is_empty());
    assert_eq!(stats.conns.load(SeqCst), 1);
    assert_eq!(
        stats.seen.lock().unwrap()[0],
        format!("127.0.0.1:{}", fx.modern())
    );

    let (pp, stats) = socks5_proxy(Some(("pu", "pp"))).await;
    let good = via(
        fx,
        Proxy::Socks5 {
            host: "127.0.0.1".into(),
            port: pp,
            username: Some("pu".into()),
            password: Some(Secret::new("pp")),
        },
    );
    connect(&good.opts, &Arc::new(Script::new().accepting()))
        .await
        .expect("socks5 with credentials");
    assert_eq!(stats.conns.load(SeqCst), 1);
    let bad = via(
        fx,
        Proxy::Socks5 {
            host: "127.0.0.1".into(),
            port: pp,
            username: Some("pu".into()),
            password: Some(Secret::new("nope")),
        },
    );
    match connect(&bad.opts, &Arc::new(Script::new().accepting())).await {
        Err(SshError::Proxy(m)) => assert!(m.contains("rejected") && !m.contains("nope"), "{m}"),
        other => panic!("expected Proxy error: {:?}", other.err()),
    }
    // Proxy that refuses the destination.
    let (pp, _) = socks5_proxy(None).await;
    let mut o = via(
        fx,
        Proxy::Socks5 {
            host: "127.0.0.1".into(),
            port: pp,
            username: None,
            password: None,
        },
    );
    o.opts.target.port = 1;
    assert!(matches!(
        connect(&o.opts, &Arc::new(Script::new().accepting())).await,
        Err(SshError::Proxy(_))
    ));
    // Proxy itself down.
    let o = via(
        fx,
        Proxy::Socks5 {
            host: "127.0.0.1".into(),
            port: 1,
            username: None,
            password: None,
        },
    );
    assert!(matches!(
        connect(&o.opts, &Arc::new(Script::new().accepting())).await,
        Err(SshError::Proxy(_))
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn http_connect_proxy_with_and_without_auth() {
    let fx = fx!();
    let (pp, stats) = http_proxy(None).await;
    let o = via(
        fx,
        Proxy::HttpConnect {
            host: "127.0.0.1".into(),
            port: pp,
            username: None,
            password: None,
        },
    );
    connect(&o.opts, &Arc::new(Script::new().accepting()))
        .await
        .expect("via http connect");
    assert_eq!(
        stats.seen.lock().unwrap()[0],
        format!("127.0.0.1:{}", fx.modern())
    );

    use base64::Engine as _;
    let tok = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode("alice:wonder")
    );
    let (pp, stats) = http_proxy(Some(tok)).await;
    let good = via(
        fx,
        Proxy::HttpConnect {
            host: "127.0.0.1".into(),
            port: pp,
            username: Some("alice".into()),
            password: Some(Secret::new("wonder")),
        },
    );
    connect(&good.opts, &Arc::new(Script::new().accepting()))
        .await
        .expect("http connect with credentials");
    assert_eq!(stats.conns.load(SeqCst), 1);
    let none = via(
        fx,
        Proxy::HttpConnect {
            host: "127.0.0.1".into(),
            port: pp,
            username: None,
            password: None,
        },
    );
    match connect(&none.opts, &Arc::new(Script::new().accepting())).await {
        Err(SshError::Proxy(m)) => assert!(m.contains("407"), "{m}"),
        other => panic!("expected 407: {:?}", other.err()),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn proxy_command_and_proxy_plus_jump() {
    let fx = fx!();
    let o = via(
        fx,
        Proxy::Command {
            command: "nc %h %p".into(),
            name: None,
        },
    );
    let c = connect(&o.opts, &Arc::new(Script::new().accepting()))
        .await
        .expect("via ProxyCommand nc");
    assert!(!hostname(&c).await.is_empty());

    // The command's stderr shows up in the error when it dies.
    let o = via(
        fx,
        Proxy::Command {
            command: "echo boom-from-proxy >&2; exit 3".into(),
            name: None,
        },
    );
    match connect(&o.opts, &Arc::new(Script::new().accepting())).await {
        Err(SshError::Proxy(m)) => assert!(m.contains("boom-from-proxy"), "{m}"),
        other => panic!("expected Proxy error with stderr: {:?}", other.err()),
    }
    // Shell metacharacters in the host are refused (before anything is spawned), not executed.
    let mut o = via(
        fx,
        Proxy::Command {
            command: "nc %h %p".into(),
            name: None,
        },
    );
    o.opts.target.host = "127.0.0.1;touch /tmp/pwned".into();
    assert!(matches!(
        connect(&o.opts, &Arc::new(Script::new().accepting())).await,
        Err(SshError::Config(_))
    ));
    assert!(!std::path::Path::new("/tmp/pwned").exists());

    // SOCKS5 proxy for the first hop, then a jump to the unreachable inner host.
    let (pp, stats) = socks5_proxy(None).await;
    let mut o = base_opts(fx, 22, &[AuthMethod::PublicKey]);
    o.opts.target = inner_ep(fx);
    o.opts.jumps = vec![bastion_ep(fx)];
    o.opts.proxy = Some(Proxy::Socks5 {
        host: "127.0.0.1".into(),
        port: pp,
        username: None,
        password: None,
    });
    let c = connect(&o.opts, &Arc::new(Script::new().accepting()))
        .await
        .expect("proxy + jump");
    assert!(!hostname(&c).await.is_empty());
    assert_eq!(
        stats.conns.load(SeqCst),
        1,
        "only the first hop goes through the proxy"
    );
}

// ------------------------------------------------------------ forwarding

async fn http_get(port: u16) -> String {
    let mut s = TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect forward");
    s.write_all(b"GET / HTTP/1.0\r\nHost: x\r\n\r\n")
        .await
        .unwrap();
    let mut out = String::new();
    let _ = tokio::time::timeout(Duration::from_secs(5), s.read_to_string(&mut out)).await;
    out
}

async fn key_conn(fx: &Fx) -> SshConnection {
    let o = key_opts(fx, fx.modern(), "id_ed25519");
    connect(&o.opts, &Arc::new(Script::new().accepting()))
        .await
        .expect("connect")
}

#[tokio::test(flavor = "multi_thread")]
async fn local_forward_carries_traffic_and_can_be_removed() {
    let fx = fx!();
    let c = key_conn(fx).await;
    let id = c
        .add_forward(ForwardSpec::Local {
            bind_host: Some("127.0.0.1".into()),
            bind_port: 0,
            dest_host: "127.0.0.1".into(),
            dest_port: 8080,
        })
        .await
        .expect("add -L");
    let info = c.forwards().into_iter().find(|f| f.id == id).unwrap();
    assert!(info.bound_port != 0 && info.state == ForwardState::Active);
    let body = http_get(info.bound_port).await;
    assert!(
        body.contains("hello from the fixture web server"),
        "{body} {:?}",
        c.forwards()
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    let info = c.forwards().into_iter().find(|f| f.id == id).unwrap();
    assert_eq!(info.total_connections, 1);
    assert!(info.bytes_down > 0 && info.bytes_up > 0, "{info:?}");

    // 2 MB through the echo service, byte-exact.
    let eid = c
        .add_forward(ForwardSpec::Local {
            bind_host: Some("127.0.0.1".into()),
            bind_port: 0,
            dest_host: "127.0.0.1".into(),
            dest_port: 9000,
        })
        .await
        .unwrap();
    let ep = c
        .forwards()
        .into_iter()
        .find(|f| f.id == eid)
        .unwrap()
        .bound_port;
    let data: Vec<u8> = (0..2_000_000u32)
        .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8)
        .collect();
    let mut s = TcpStream::connect(("127.0.0.1", ep)).await.unwrap();
    let (mut r, mut w) = s.split();
    let d2 = data.clone();
    let writer = async move {
        w.write_all(&d2).await.unwrap();
        w.shutdown().await.ok();
    };
    let reader = async {
        let mut got = Vec::new();
        r.read_to_end(&mut got).await.unwrap();
        got
    };
    let (_, got) = tokio::join!(writer, reader);
    assert!(
        got == data,
        "echo through -L corrupted ({} bytes back)",
        got.len()
    );

    assert_eq!(c.forwards().len(), 2);
    c.remove_forward(id).await.expect("remove");
    assert_eq!(c.forwards().len(), 1);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        TcpStream::connect(("127.0.0.1", info.bound_port))
            .await
            .is_err(),
        "listener must be closed after removal"
    );
    assert!(c.remove_forward(id).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn forward_errors_are_reported_per_forward() {
    let fx = fx!();
    let c = key_conn(fx).await;
    // Port already taken locally.
    let taken = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tp = taken.local_addr().unwrap().port();
    let e = c
        .add_forward(ForwardSpec::Local {
            bind_host: Some("127.0.0.1".into()),
            bind_port: tp,
            dest_host: "127.0.0.1".into(),
            dest_port: 8080,
        })
        .await
        .unwrap_err();
    assert!(matches!(e, SshError::Forward(_)), "{e}");
    // Server cannot listen: 8080 is taken by the fixture's web server.
    let e = c
        .add_forward(ForwardSpec::Remote {
            bind_host: Some("127.0.0.1".into()),
            bind_port: 8080,
            dest_host: "127.0.0.1".into(),
            dest_port: 1,
        })
        .await
        .unwrap_err();
    assert!(matches!(e, SshError::Forward(_)), "{e}");
    // Destination nobody listens on: the forward is up, the connection fails, the error is recorded.
    let id = c
        .add_forward(ForwardSpec::Local {
            bind_host: Some("127.0.0.1".into()),
            bind_port: 0,
            dest_host: "127.0.0.1".into(),
            dest_port: 1,
        })
        .await
        .unwrap();
    let port = c
        .forwards()
        .into_iter()
        .find(|f| f.id == id)
        .unwrap()
        .bound_port;
    let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let mut buf = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(5), s.read_to_end(&mut buf)).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let info = c.forwards().into_iter().find(|f| f.id == id).unwrap();
    assert!(
        info.last_error
            .as_deref()
            .is_some_and(|m| m.contains("refused")),
        "{info:?}"
    );
    assert_eq!(info.state, ForwardState::Active);
}

#[tokio::test(flavor = "multi_thread")]
async fn startup_forwards_report_failures_without_failing_the_connection() {
    let fx = fx!();
    let mut o = key_opts(fx, fx.modern(), "id_ed25519");
    let taken = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tp = taken.local_addr().unwrap().port();
    o.opts.forwards = vec![
        ForwardSpec::Dynamic {
            bind_host: Some("127.0.0.1".into()),
            bind_port: 0,
        },
        ForwardSpec::Local {
            bind_host: Some("127.0.0.1".into()),
            bind_port: tp,
            dest_host: "127.0.0.1".into(),
            dest_port: 8080,
        },
    ];
    let c = connect(&o.opts, &Arc::new(Script::new().accepting()))
        .await
        .expect("connect");
    let f = c.forwards();
    assert_eq!(f.len(), 2);
    assert_eq!(
        f.iter().filter(|x| x.state == ForwardState::Active).count(),
        1
    );
    let failed = f.iter().find(|x| x.state == ForwardState::Failed).unwrap();
    assert!(failed.last_error.is_some());
}

async fn socks_connect(proxy_port: u16, host: &str, port: u16) -> Result<TcpStream, u8> {
    let mut s = TcpStream::connect(("127.0.0.1", proxy_port)).await.unwrap();
    s.write_all(&[5, 1, 0]).await.unwrap();
    let mut r = [0u8; 2];
    s.read_exact(&mut r).await.unwrap();
    assert_eq!(r, [5, 0]);
    let mut req = vec![5, 1, 0];
    match host.parse::<std::net::Ipv4Addr>() {
        Ok(ip) => {
            req.push(1);
            req.extend(ip.octets());
        }
        Err(_) => {
            req.push(3);
            req.push(host.len() as u8);
            req.extend(host.as_bytes());
        }
    }
    req.extend(port.to_be_bytes());
    s.write_all(&req).await.unwrap();
    let mut rep = [0u8; 10];
    s.read_exact(&mut rep).await.unwrap();
    if rep[1] == 0 { Ok(s) } else { Err(rep[1]) }
}

#[tokio::test(flavor = "multi_thread")]
async fn dynamic_forward_is_a_socks5_proxy_leaving_from_the_server() {
    let fx = fx!();
    let c = key_conn(fx).await;
    let id = c
        .add_forward(ForwardSpec::Dynamic {
            bind_host: Some("127.0.0.1".into()),
            bind_port: 0,
        })
        .await
        .unwrap();
    let port = c
        .forwards()
        .into_iter()
        .find(|f| f.id == id)
        .unwrap()
        .bound_port;
    // 127.0.0.1:8080 only exists inside the server's container.
    for host in ["127.0.0.1", "localhost"] {
        let mut s = socks_connect(port, host, 8080)
            .await
            .unwrap_or_else(|c| panic!("socks reply {c} for {host}"));
        s.write_all(b"GET / HTTP/1.0\r\n\r\n").await.unwrap();
        let mut out = String::new();
        let _ = tokio::time::timeout(Duration::from_secs(5), s.read_to_string(&mut out)).await;
        assert!(
            out.contains("hello from the fixture web server"),
            "{host}: {out}"
        );
    }
    // Nothing listens on 1: the client gets a SOCKS error, not a hang.
    assert!(socks_connect(port, "127.0.0.1", 1).await.is_err());
    tokio::time::sleep(Duration::from_millis(200)).await;
    let info = c.forwards().into_iter().find(|f| f.id == id).unwrap();
    assert_eq!(info.total_connections, 3);
    assert!(info.last_error.is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn remote_forward_brings_a_server_port_back_to_a_local_service() {
    let fx = fx!();
    let c = key_conn(fx).await;
    // A local echo service.
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let lp = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = l.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut b = [0u8; 4096];
                while let Ok(n) = s.read(&mut b).await {
                    if n == 0 || s.write_all(&b[..n]).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    let id = c
        .add_forward(ForwardSpec::Remote {
            bind_host: Some("127.0.0.1".into()),
            bind_port: 0,
            dest_host: "127.0.0.1".into(),
            dest_port: lp,
        })
        .await
        .expect("add -R");
    let info = c.forwards().into_iter().find(|f| f.id == id).unwrap();
    assert!(info.bound_port != 0, "server assigned a port: {info:?}");
    let cmd = format!(
        "echo ping-from-the-server | nc -w 2 127.0.0.1 {}",
        info.bound_port
    );
    let out = fx.exec(&fx.bastion, &cmd);
    assert!(
        out.contains("ping-from-the-server"),
        "server-side client got {out:?}"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    let info = c.forwards().into_iter().find(|f| f.id == id).unwrap();
    assert_eq!(info.total_connections, 1);
    c.remove_forward(id).await.expect("cancel");
    let out = fx.exec(
        &fx.bastion,
        &format!(
            "echo again | nc -w 2 127.0.0.1 {} 2>&1; echo rc=$?",
            info.bound_port
        ),
    );
    assert!(!out.contains("again"), "listener should be gone: {out:?}");
}

#[test]
fn one_shared_runtime_serves_all_connections() {
    let fx = fx!();
    let a = runtime::runtime().unwrap() as *const _;
    let b = runtime::runtime().unwrap() as *const _;
    assert_eq!(a, b);
    let o = key_opts(fx, fx.modern(), "id_ed25519");
    let opts = o.opts.clone();
    let jobs: Vec<_> = (0..4)
        .map(|_| {
            let opts = opts.clone();
            runtime::spawn(async move {
                let c = SshConnection::connect(&opts, Arc::new(Script::new().accepting())).await?;
                let mut sh = shell(&c).await;
                Ok::<_, SshError>(sh.run("echo shared").await.trim().to_string())
            })
            .unwrap()
        })
        .collect();
    for j in jobs {
        let r = runtime::runtime().unwrap().block_on(j).unwrap();
        assert_eq!(r.unwrap(), "shared");
    }
    drop(o);
}
