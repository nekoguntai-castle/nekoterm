//! Seeds a throwaway data directory for `scripts/e2e-telnet.sh`, `e2e-serial.sh` and `e2e-logging.sh`.
//! Ignored tests: they write to `$NEKOTERM_DATA_DIR`.

use nekoterm_store::model::{LogKind, LogSettings, SerialSession, TelnetLogin, TelnetSession};
use nekoterm_store::{Bookmark, SecretKey, SecretString, Session, Store};

fn env(k: &str) -> Option<String> {
    std::env::var(k).ok().filter(|v| !v.is_empty())
}

/// `NEKOTERM_DATA_DIR`, `NEKOTERM_SEED_TELNET_PORT` and `NEKOTERM_SEED_TELNET_PASSWORD` (the fixture's
/// `tester`), optionally `NEKOTERM_SEED_SERIAL_PORT` (a device node, usually a symlink to a pty),
/// `NEKOTERM_SEED_LOG_DIR`, `NEKOTERM_SEED_LOG_MODE` (off|text|raw), `NEKOTERM_SEED_LOG_INPUT=1`,
/// `NEKOTERM_SEED_LOG_ROTATE_MIB`.
///
/// Master password of the vault: `correct horse battery staple`. Bookmarks, in this order (the sidebar
/// lists them so): `TelnetSaved` (login `tester`, saved password), `TelnetTyped` (login `tester`, no
/// saved password), `TelnetPlain` (no login), `TelnetWrong` (login with a saved wrong password),
/// `SerialPty` (reconnecting, local echo off), `SerialEcho` (local echo on, no reconnect).
#[test]
#[ignore = "writes a vault and bookmarks to $NEKOTERM_DATA_DIR"]
fn seed_stream_bookmarks() {
    let dir = std::path::PathBuf::from(env("NEKOTERM_DATA_DIR").expect("set NEKOTERM_DATA_DIR"));
    let port: u16 = env("NEKOTERM_SEED_TELNET_PORT")
        .map(|p| p.parse().expect("port"))
        .unwrap_or(23);
    let password = env("NEKOTERM_SEED_TELNET_PASSWORD").unwrap_or_default();
    let store = Store::open_in_dir(&dir).expect("open");
    store
        .update_settings(|s| {
            s.secret_backend = nekoterm_store::settings::SecretBackendChoice::Vault
        })
        .expect("backend");
    store
        .vault()
        .init("correct horse battery staple")
        .expect("init vault");
    let telnet = |title: &str, login: bool| {
        Bookmark::new(
            title,
            Session::Telnet(TelnetSession {
                host: "127.0.0.1".into(),
                port,
                login: login.then(|| TelnetLogin {
                    username: "tester".into(),
                    require_remote_echo: true,
                    extra: Default::default(),
                }),
                ..Default::default()
            }),
        )
    };
    for (title, login, saved) in [
        ("TelnetSaved", true, Some(password.clone())),
        ("TelnetTyped", true, None),
        ("TelnetPlain", false, None),
        ("TelnetWrong", true, Some("not-the-password".to_string())),
    ] {
        let b = store
            .create_bookmark(telnet(title, login))
            .expect("bookmark");
        if let Some(pw) = saved {
            store
                .save_secret(
                    &store.vault(),
                    &SecretKey::password(&b.id),
                    &SecretString::new(pw),
                    None,
                )
                .expect("save password");
        }
    }
    if let Some(dev) = env("NEKOTERM_SEED_SERIAL_PORT") {
        for (title, reconnect, echo) in [("SerialPty", true, false), ("SerialEcho", false, true)] {
            let b = Bookmark::new(
                title,
                Session::Serial(SerialSession {
                    port: dev.clone(),
                    baud: 9600,
                    reconnect,
                    local_echo: echo,
                    ..Default::default()
                }),
            );
            store.create_bookmark(b).expect("serial bookmark");
        }
    }
    // `NEKOTERM_SEED_SSH_PORT`: an SSH bookmark "SshFixture" to 127.0.0.1 as `tester`, no saved password
    // (`scripts/e2e-deep-links.sh`: the link that matches it, and `--bookmark`).
    if let Some(p) = env("NEKOTERM_SEED_SSH_PORT") {
        let mut b = Bookmark::ssh("SshFixture", "127.0.0.1", "tester");
        if let Session::Ssh(s) = &mut b.session {
            s.port = p.parse().expect("ssh port");
        }
        store.create_bookmark(b).expect("ssh bookmark");
    }
    let mode = match env("NEKOTERM_SEED_LOG_MODE").as_deref() {
        Some("text") => LogKind::Text,
        Some("raw") => LogKind::Raw,
        _ => LogKind::Off,
    };
    let log = LogSettings {
        mode,
        directory: env("NEKOTERM_SEED_LOG_DIR").unwrap_or_default(),
        pattern: "{kind}_{title}".into(),
        timestamps: env("NEKOTERM_SEED_LOG_TIMESTAMPS").is_some(),
        log_input: env("NEKOTERM_SEED_LOG_INPUT").is_some(),
        rotate_mib: env("NEKOTERM_SEED_LOG_ROTATE_MIB")
            .and_then(|k| k.parse().ok())
            .unwrap_or(0),
        keep: 2,
    };
    store
        .update_settings(|s| s.session_log = log.clone())
        .expect("log settings");
    store.vault().lock();
}
