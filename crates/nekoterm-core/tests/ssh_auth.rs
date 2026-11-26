#![cfg(feature = "ssh")]
//! Authentication, host keys, algorithms and ssh_config against the docker fixture.

mod common;
use common::*;
use nekoterm_core::ssh::*;
use std::sync::Arc;
use std::sync::atomic::Ordering::SeqCst;

async fn whoami(c: &SshConnection) -> String {
    let mut sh = shell(c).await;
    let out = sh.run("id -un").await;
    out.trim().to_string()
}

fn pw_opts(fx: &common::Fx, port: u16) -> Opts {
    base_opts(fx, port, &[AuthMethod::Password])
}

#[tokio::test(flavor = "multi_thread")]
async fn password_success() {
    let fx = fx!();
    let o = pw_opts(fx, fx.modern());
    let p = Arc::new(Script::new().with_password("secret-pw").accepting());
    let c = connect(&o.opts, &p).await.expect("connect");
    assert_eq!(whoami(&c).await, "tester");
    assert_eq!(p.password_asked.load(SeqCst), 1);
    let stages = p.stages.lock().unwrap().join(",");
    assert!(
        stages.contains("auth password") && stages.contains("connected"),
        "{stages}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn password_wrong_is_structured_failure() {
    let fx = fx!();
    let o = pw_opts(fx, fx.modern());
    let p = Arc::new(Script::new().with_password("not-the-password").accepting());
    match connect(&o.opts, &p).await {
        Err(SshError::AuthFailed { tried }) => {
            assert!(tried.iter().any(|t| t == "password"), "{tried:?}");
            assert!(!format!("{tried:?}").contains("not-the-password"));
        }
        Err(e) => panic!("wrong error: {e}"),
        Ok(_) => panic!("wrong password accepted"),
    }
    assert_eq!(p.password_asked.load(SeqCst), 3, "three attempts");
}

#[tokio::test(flavor = "multi_thread")]
async fn password_prompt_cancelled() {
    let fx = fx!();
    let o = pw_opts(fx, fx.modern());
    let p = Arc::new(Script::new().accepting()); // no password to give: prompter returns None
    assert_eq!(connect(&o.opts, &p).await.err(), Some(SshError::Cancelled));
}

#[tokio::test(flavor = "multi_thread")]
async fn key_ed25519_rsa_ecdsa() {
    let fx = fx!();
    for key in ["id_ed25519", "id_rsa", "id_ecdsa"] {
        let o = key_opts(fx, fx.modern(), key);
        let p = Arc::new(Script::new().accepting());
        let c = connect(&o.opts, &p)
            .await
            .unwrap_or_else(|e| panic!("{key}: {e}"));
        assert_eq!(whoami(&c).await, "tester", "{key}");
        assert_eq!(p.password_asked.load(SeqCst), 0);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn key_unknown_to_server_fails() {
    let fx = fx!();
    let o = key_opts(fx, fx.modern(), "id_unknown");
    let p = Arc::new(Script::new().accepting());
    assert!(matches!(
        connect(&o.opts, &p).await,
        Err(SshError::AuthFailed { .. })
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn key_encrypted_with_passphrase() {
    let fx = fx!();
    let o = key_opts(fx, fx.modern(), "id_enc");
    let p = Arc::new(Script::new().accepting().with_passphrase("correct horse"));
    let c = connect(&o.opts, &p).await.expect("connect");
    assert_eq!(whoami(&c).await, "tester");
    assert_eq!(p.passphrase_asked.load(SeqCst), 1);

    let o = key_opts(fx, fx.modern(), "id_enc");
    let p = Arc::new(Script::new().accepting().with_passphrase("wrong"));
    match connect(&o.opts, &p).await {
        Err(SshError::AuthFailed { tried }) => assert!(
            tried.iter().any(|t| t.contains("wrong passphrase")),
            "{tried:?}"
        ),
        other => panic!("expected AuthFailed, got {:?}", other.err()),
    }
    assert_eq!(p.passphrase_asked.load(SeqCst), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn certificate_auth() {
    let fx = fx!();
    // The server on this port trusts only the CA; id_cert itself is not in authorized_keys.
    let mut o = key_opts(fx, fx.port("PORT_CERT"), "id_cert");
    let p = Arc::new(Script::new().accepting());
    let c = connect(&o.opts, &p).await.expect("cert login");
    assert_eq!(whoami(&c).await, "tester");
    // Without the certificate the same key must be refused.
    let tmp = tempfile::tempdir().unwrap();
    std::fs::copy(fx.key("id_cert"), tmp.path().join("k")).unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(
        tmp.path().join("k"),
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    )
    .unwrap();
    o.opts.target.identity_files = vec![tmp.path().join("k")];
    let p = Arc::new(Script::new().accepting());
    assert!(matches!(
        connect(&o.opts, &p).await,
        Err(SshError::AuthFailed { .. })
    ));
}

// The agent tests drive `ssh-agent` / `ssh-add` over a Unix socket.
#[cfg(unix)]
struct Agent {
    child: std::process::Child,
    sock: std::path::PathBuf,
    _tmp: tempfile::TempDir,
}
#[cfg(unix)]
impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(unix)]
fn start_agent(fx: &common::Fx, key: &str) -> Agent {
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("agent.sock");
    let child = std::process::Command::new("ssh-agent")
        .args(["-D", "-a"])
        .arg(&sock)
        .spawn()
        .expect("ssh-agent");
    for _ in 0..50 {
        if sock.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let st = std::process::Command::new("ssh-add")
        .arg(fx.key(key))
        .env("SSH_AUTH_SOCK", &sock)
        .output()
        .expect("ssh-add");
    assert!(
        st.status.success(),
        "ssh-add: {}",
        String::from_utf8_lossy(&st.stderr)
    );
    Agent {
        child,
        sock,
        _tmp: tmp,
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn agent_auth() {
    let fx = fx!();
    let agent = start_agent(fx, "id_agent");
    let mut o = base_opts(fx, fx.modern(), &[AuthMethod::Agent]);
    o.opts.target.identities_only = false;
    o.opts.target.agent_socket = Some(agent.sock.clone());
    let p = Arc::new(Script::new().accepting());
    let c = connect(&o.opts, &p).await.expect("agent login");
    assert_eq!(whoami(&c).await, "tester");
    assert_eq!(p.password_asked.load(SeqCst), 0);

    // An agent holding only a key the server does not know must fail, not hang.
    let agent2 = start_agent(fx, "id_unknown");
    o.opts.target.agent_socket = Some(agent2.sock.clone());
    let p = Arc::new(Script::new().accepting());
    assert!(matches!(
        connect(&o.opts, &p).await,
        Err(SshError::AuthFailed { .. })
    ));
    // No agent at all: skipped, then auth fails for lack of methods.
    o.opts.target.agent_socket = Some("/nonexistent/sock".into());
    let p = Arc::new(Script::new().accepting());
    assert!(matches!(
        connect(&o.opts, &p).await,
        Err(SshError::AuthFailed { .. })
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn keyboard_interactive_single_and_multi_round() {
    let fx = fx!();
    let o = base_opts(fx, fx.port("PORT_KBD"), &[AuthMethod::KeyboardInteractive]);
    let p = Arc::new(Script::new().accepting().with_kbd(&["secret-pw"]));
    let c = connect(&o.opts, &p).await.expect("kbd login");
    assert_eq!(whoami(&c).await, "tester");
    assert_eq!(p.kbd_rounds.load(SeqCst), 1);
    {
        let pr = p.kbd_prompts.lock().unwrap();
        assert_eq!(pr.len(), 1);
        assert!(
            pr[0].0.to_lowercase().contains("password") && !pr[0].1,
            "{pr:?}"
        );
    }

    // The second server's PAM stack asks for the password twice.
    let o = base_opts(
        fx,
        fx.port("PORT_KBD_MULTI"),
        &[AuthMethod::KeyboardInteractive],
    );
    let p = Arc::new(
        Script::new()
            .accepting()
            .with_kbd(&["password=secret-pw", "code=424242"]),
    );
    let c = connect(&o.opts, &p).await.expect("multi-round kbd login");
    assert_eq!(whoami(&c).await, "tester");
    assert_eq!(
        p.kbd_rounds.load(SeqCst),
        2,
        "password round, then verification-code round"
    );
    {
        let pr = p.kbd_prompts.lock().unwrap();
        assert!(
            pr[0].0.to_lowercase().contains("password") && !pr[0].1,
            "{pr:?}"
        );
        assert!(
            pr[1].0.to_lowercase().contains("code") && pr[1].1,
            "echo flag must be true for the code: {pr:?}"
        );
    }

    let p = Arc::new(
        Script::new()
            .accepting()
            .with_kbd(&["password=secret-pw", "code=000000"]),
    );
    assert!(matches!(
        connect(&o.opts, &p).await,
        Err(SshError::AuthFailed { .. })
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn publickey_then_keyboard_interactive_partial_success() {
    let fx = fx!();
    let mut o = base_opts(
        fx,
        fx.port("PORT_PK_KBD"),
        &[AuthMethod::PublicKey, AuthMethod::KeyboardInteractive],
    );
    o.opts.target.identity_files = vec![fx.key("id_ed25519")];
    let p = Arc::new(Script::new().accepting().with_kbd(&["secret-pw"]));
    let c = connect(&o.opts, &p).await.expect("two-factor login");
    assert_eq!(whoami(&c).await, "tester");
    assert_eq!(p.kbd_rounds.load(SeqCst), 1);
    // Key alone is not enough for this server.
    o.opts.target.auth = vec![AuthMethod::PublicKey];
    let p = Arc::new(Script::new().accepting());
    assert!(matches!(
        connect(&o.opts, &p).await,
        Err(SshError::AuthFailed { .. })
    ));
}

// ------------------------------------------------------------ host keys

#[tokio::test(flavor = "multi_thread")]
async fn unknown_host_accepted_is_written_then_trusted() {
    let fx = fx!();
    let o = key_opts(fx, fx.modern(), "id_ed25519");
    let p = Arc::new(Script::new().accepting());
    let _c = connect(&o.opts, &p).await.expect("connect");
    assert_eq!(p.unknown_asked.load(SeqCst), 1);
    assert!(p.last_fingerprint.lock().unwrap().starts_with("SHA256:"));
    let kh = std::fs::read_to_string(&o.kh).expect("known_hosts written");
    assert!(
        kh.starts_with(&format!("[127.0.0.1]:{} ssh-", fx.modern())),
        "{kh}"
    );
    // Second connection: no prompt, even with a prompter that refuses everything.
    let p2 = Arc::new(Script::new());
    let _c2 = connect(&o.opts, &p2)
        .await
        .expect("known host connects silently");
    assert_eq!(p2.unknown_asked.load(SeqCst), 0);
    // File mode is private (Unix; on Windows the profile ACL applies, see `platform`).
    #[cfg(unix)]
    {
        let mode = std::os::unix::fs::PermissionsExt::mode(
            &std::fs::metadata(&o.kh).unwrap().permissions(),
        );
        assert_eq!(mode & 0o777, 0o600);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn unknown_host_rejected() {
    let fx = fx!();
    let o = key_opts(fx, fx.modern(), "id_ed25519");
    let p = Arc::new(Script::new()); // refuses
    assert!(matches!(
        connect(&o.opts, &p).await,
        Err(SshError::HostKeyRejected { .. })
    ));
    assert!(!o.kh.exists(), "nothing may be written when refused");
    // Policy Yes refuses without asking.
    let mut o = key_opts(fx, fx.modern(), "id_ed25519");
    o.opts.strict_host_key_checking = StrictHostKeyChecking::Yes;
    let p = Arc::new(Script::new().accepting());
    assert!(matches!(
        connect(&o.opts, &p).await,
        Err(SshError::HostKeyRejected { .. })
    ));
    assert_eq!(p.unknown_asked.load(SeqCst), 0);
    // accept-new records silently.
    o.opts.strict_host_key_checking = StrictHostKeyChecking::AcceptNew;
    connect(&o.opts, &p).await.expect("accept-new");
    assert_eq!(p.unknown_asked.load(SeqCst), 0);
    assert!(o.kh.exists());
}

fn kh_line(fx: &common::Fx, port: u16, pubkey_file: &str) -> String {
    let k = std::fs::read_to_string(pubkey_file).expect("pub");
    let _ = fx;
    format!(
        "[127.0.0.1]:{port} {}\n",
        k.split_whitespace().take(2).collect::<Vec<_>>().join(" ")
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn changed_host_key_refused_then_replaced_on_explicit_accept() {
    let fx = fx!();
    let o = key_opts(fx, fx.modern(), "id_ed25519");
    // Record a different ed25519 key for this host.
    let other = fx.key("other_host_ed25519.pub");
    std::fs::write(&o.kh, kh_line(fx, fx.modern(), other.to_str().unwrap())).unwrap();
    let p = Arc::new(Script::new().accepting()); // accepts unknown, but must still refuse changed
    assert!(matches!(
        connect(&o.opts, &p).await,
        Err(SshError::HostKeyChanged { .. })
    ));
    assert_eq!(p.changed_asked.load(SeqCst), 1);
    assert_eq!(p.unknown_asked.load(SeqCst), 0);
    // Policy Yes / accept-new never ask about changed keys.
    let mut o2 = key_opts(fx, fx.modern(), "id_ed25519");
    std::fs::write(&o2.kh, kh_line(fx, fx.modern(), other.to_str().unwrap())).unwrap();
    o2.opts.strict_host_key_checking = StrictHostKeyChecking::AcceptNew;
    let p = Arc::new(Script::new().accepting().accepting_changed());
    assert!(matches!(
        connect(&o2.opts, &p).await,
        Err(SshError::HostKeyChanged { .. })
    ));
    assert_eq!(p.changed_asked.load(SeqCst), 0);
    // Explicit acceptance replaces the old entry.
    let p = Arc::new(Script::new().accepting_changed());
    connect(&o.opts, &p).await.expect("accepted change");
    let kh = std::fs::read_to_string(&o.kh).unwrap();
    assert_eq!(
        kh.lines().filter(|l| l.contains("ssh-ed25519")).count(),
        1,
        "{kh}"
    );
    let p = Arc::new(Script::new());
    connect(&o.opts, &p).await.expect("now trusted");
}

#[tokio::test(flavor = "multi_thread")]
async fn hashed_known_hosts_entry_matches() {
    let fx = fx!();
    let o = key_opts(fx, fx.modern(), "id_ed25519");
    let pubf = fx.dir.join("bastion/hostkeys/ssh_host_ed25519_key.pub");
    std::fs::write(&o.kh, kh_line(fx, fx.modern(), pubf.to_str().unwrap())).unwrap();
    let st = std::process::Command::new("ssh-keygen")
        .args(["-q", "-H", "-f"])
        .arg(&o.kh)
        .output()
        .expect("ssh-keygen -H");
    assert!(st.status.success());
    let kh = std::fs::read_to_string(&o.kh).unwrap();
    assert!(
        kh.starts_with("|1|") && !kh.contains("127.0.0.1"),
        "not hashed: {kh}"
    );
    let p = Arc::new(Script::new()); // refuses everything: must match silently
    connect(&o.opts, &p).await.expect("hashed entry must match");
    assert_eq!(p.unknown_asked.load(SeqCst), 0);
    // A hashed entry for a different port must not match.
    let o2 = key_opts(fx, fx.port("PORT_KBD"), "id_ed25519");
    std::fs::copy(&o.kh, &o2.kh).unwrap();
    let p = Arc::new(Script::new());
    assert!(matches!(
        connect(&o2.opts, &p).await,
        Err(SshError::HostKeyRejected { .. })
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn known_rsa_key_makes_server_present_rsa() {
    let fx = fx!();
    let o = key_opts(fx, fx.modern(), "id_ed25519");
    let pubf = fx.dir.join("bastion/hostkeys/ssh_host_rsa_key.pub");
    std::fs::write(&o.kh, kh_line(fx, fx.modern(), pubf.to_str().unwrap())).unwrap();
    let p = Arc::new(Script::new());
    connect(&o.opts, &p)
        .await
        .expect("only an RSA key is known: negotiation must pick it, not ask");
    assert_eq!(p.unknown_asked.load(SeqCst), 0);
}

// ------------------------------------------------------------ algorithms

#[tokio::test(flavor = "multi_thread")]
async fn legacy_server_needs_legacy_mode() {
    let fx = fx!();
    let mut o = base_opts(fx, fx.port("PORT_LEGACY"), &[AuthMethod::Password]);
    let p = Arc::new(Script::new().accepting().with_password("secret-pw"));
    match connect(&o.opts, &p).await {
        Err(SshError::NoCommonAlgorithm { theirs, .. }) => assert!(!theirs.is_empty()),
        other => panic!("expected NoCommonAlgorithm, got {:?}", other.err()),
    }
    o.opts.legacy_algorithms = true;
    let c = connect(&o.opts, &p).await.expect("legacy connect");
    assert_eq!(whoami(&c).await, "tester");
    // And with a key (ssh-rsa / SHA-1 signature).
    let mut k = key_opts(fx, fx.port("PORT_LEGACY"), "id_rsa");
    k.opts.legacy_algorithms = true;
    let c = connect(&k.opts, &Arc::new(Script::new().accepting()))
        .await
        .expect("legacy rsa key login");
    assert_eq!(whoami(&c).await, "tester");
}

// -------------------------------------------------------------- ssh_config

#[tokio::test(flavor = "multi_thread")]
async fn ssh_config_alias_resolution_and_connect() {
    let fx = fx!();
    let tmp = tempfile::tempdir().unwrap();
    let kh = tmp.path().join("kh");
    std::fs::create_dir(tmp.path().join("conf.d")).unwrap();
    std::fs::write(
        tmp.path().join("conf.d/lab.conf"),
        format!(
            "Host lab\n  HostName 127.0.0.1\n  Port {}\n  User tester\n  IdentityFile {}\n  IdentitiesOnly yes\n  ServerAliveInterval 7\n",
            fx.modern(),
            fx.key("id_ed25519").display()
        ),
    )
    .unwrap();
    std::fs::write(
        tmp.path().join("config"),
        format!(
            "Include conf.d/*.conf\nHost *\n  UserKnownHostsFile {}\n  IdentityAgent none\n  ConnectTimeout 9\nHost viabastion\n  HostName inner\n  User tester\n  ProxyJump lab\n  IdentityFile {}\n  IdentitiesOnly yes\n",
            kh.display(),
            fx.key("id_ed25519").display()
        ),
    )
    .unwrap();
    let cfg = SshConfig::load(&tmp.path().join("config")).unwrap();
    let hosts: Vec<String> = cfg.list_hosts().into_iter().map(|h| h.alias).collect();
    assert_eq!(hosts, vec!["lab", "viabastion"]);
    let r = cfg.resolve("lab", None, None).unwrap();
    let t = &r.options.target;
    assert_eq!(
        (t.host.as_str(), t.port, t.user.as_str()),
        ("127.0.0.1", fx.modern(), "tester")
    );
    assert_eq!(r.options.keepalive_interval_secs, Some(7));
    assert_eq!(r.options.connect_timeout_secs, 9);
    assert!(!t.auth.contains(&AuthMethod::Agent));
    let p = Arc::new(Script::new().accepting());
    let c = connect(&r.options, &p).await.expect("connect via alias");
    assert_eq!(whoami(&c).await, "tester");
    assert!(
        std::fs::read_to_string(&kh)
            .unwrap()
            .contains(&format!("[127.0.0.1]:{}", fx.modern()))
    );

    // Alias with ProxyJump through another alias.
    let r = cfg.resolve("viabastion", None, None).unwrap();
    assert_eq!(r.options.jumps.len(), 1);
    assert_eq!(r.options.jumps[0].port, fx.modern());
    let p = Arc::new(Script::new().accepting());
    let c = connect(&r.options, &p)
        .await
        .expect("connect via ProxyJump alias");
    let mut sh = shell(&c).await;
    assert!(!sh.run("hostname").await.trim().is_empty());
}
