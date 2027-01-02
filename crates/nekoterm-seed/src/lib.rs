//! UI-free test data seed helpers for NekoTerm end-to-end scripts.
//!
//! Ignored tests in this crate write throwaway databases, vaults, settings, and
//! export fixtures to `$NEKOTERM_DATA_DIR` / `$NEKOTERM_IMPORT_FILE`.

#[cfg(test)]
mod tests {
    use nekoterm_store::model::{LogKind, LogSettings, SerialSession, TelnetLogin, TelnetSession};
    use nekoterm_store::{Bookmark, SecretKey, SecretString, Session, Store};

    /// The version the app under test reports (`nekoterm --version`): the `version` of
    /// `crates/nekoterm/Cargo.toml`, read when this crate is compiled, so there is no second number
    /// to keep in step at a release.
    fn app_version() -> &'static str {
        const APP_MANIFEST: &str = include_str!("../../nekoterm/Cargo.toml");
        APP_MANIFEST
            .lines()
            .find_map(|l| l.strip_prefix("version = \""))
            .and_then(|v| v.trim_end().strip_suffix('"'))
            .expect("version in crates/nekoterm/Cargo.toml")
    }

    /// Open the throwaway profile in `dir` the way every seed does. A seeded profile stands for one
    /// that has been used before, so it is stamped as last run by the app under test: the app then
    /// opens no "What's new" tab at its first start, which would shift the tabs and the focus the
    /// scripts count on. (`scripts/e2e-update.sh` starts without the stamp on purpose and checks
    /// that the tab opens.)
    fn open_store(dir: &std::path::Path) -> Store {
        let store = Store::open_in_dir(dir).expect("open");
        if store
            .settings()
            .expect("settings")
            .last_run_version
            .is_none()
        {
            store
                .update_settings(|s| s.last_run_version = Some(app_version().to_string()))
                .expect("stamp last_run_version");
        }
        store
    }

    #[test]
    fn the_stamp_is_the_version_of_the_app() {
        let v = app_version();
        assert!(
            nekoterm_core::update::Version::parse(v).is_some(),
            "not a version: {v}"
        );
    }

    fn env(k: &str) -> Option<String> {
        std::env::var(k).ok().filter(|v| !v.is_empty())
    }

    fn resolved_destination(host: &str, port: u16, user: &str) -> (String, u16, String) {
        let raw = (host.to_string(), port, user.to_string());
        let cfg = if nekoterm_store::secrets::store_lock_held() {
            nekoterm_core::ssh::SshConfig::cached_snapshot().map(|c| c.config().clone())
        } else {
            nekoterm_core::ssh::SshConfig::load_default_cached().ok()
        };
        let Some(cfg) = cfg else { return raw };
        let user = user.trim();
        match cfg.resolve(
            host.trim(),
            (!user.is_empty()).then_some(user),
            (port != 22).then_some(port),
        ) {
            Ok(r) => (
                r.options.target.host,
                r.options.target.port,
                r.options.target.user,
            ),
            Err(_) => raw,
        }
    }

    /// `NEKOTERM_SEED_JSON='{"cursor_blink":true,"ui.sidebar_visible":false}'` writes those
    /// settings into the database in `NEKOTERM_DATA_DIR` (creating it): for the performance runs.
    #[test]
    #[ignore = "writes settings to $NEKOTERM_DATA_DIR"]
    fn seed_settings_json() {
        let dir = std::env::var_os("NEKOTERM_DATA_DIR")
            .map(std::path::PathBuf::from)
            .expect("set NEKOTERM_DATA_DIR");
        let json = std::env::var("NEKOTERM_SEED_JSON").expect("set NEKOTERM_SEED_JSON");
        let map: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(&json).expect("json object");
        let store = open_store(&dir);
        for (k, v) in map {
            store.set_setting_raw(&k, v).expect("set");
        }
    }

    /// `NEKOTERM_SEED_PORT=<port> NEKOTERM_SEED_PASSWORD=<pw> NEKOTERM_DATA_DIR=<dir> cargo test -p nekoterm-seed
    /// seed_vault_bookmarks -- --ignored` for `scripts/e2e-secrets.sh`: the encrypted vault with master
    /// password `correct horse battery staple`, bookmarks "Alpha" and "Bravo" (the SSH fixture, saved
    /// password in the vault) and "Typed" (no saved password).
    #[test]
    #[ignore = "writes a vault and bookmarks to $NEKOTERM_DATA_DIR"]
    fn seed_vault_bookmarks() {
        let dir = std::env::var_os("NEKOTERM_DATA_DIR")
            .map(std::path::PathBuf::from)
            .expect("set NEKOTERM_DATA_DIR");
        let port: u16 = std::env::var("NEKOTERM_SEED_PORT")
            .expect("port")
            .parse()
            .expect("port number");
        let password = std::env::var("NEKOTERM_SEED_PASSWORD").expect("password");
        let store = open_store(&dir);
        store
            .update_settings(|s| {
                s.secret_backend = nekoterm_store::settings::SecretBackendChoice::Vault
            })
            .expect("backend");
        store
            .vault()
            .init("correct horse battery staple")
            .expect("init vault");
        for (title, saved) in [("Alpha", true), ("Bravo", true), ("Typed", false)] {
            let mut b = Bookmark::ssh(title, "127.0.0.1", "tester");
            if let nekoterm_store::Session::Ssh(s) = &mut b.session {
                s.port = port;
                s.auth_order = vec![nekoterm_store::model::AuthMethod::Password];
            }
            let b = store.create_bookmark(b).expect("bookmark");
            if saved {
                store
                    .save_secret(
                        &store.vault(),
                        &nekoterm_store::SecretKey::password(&b.id),
                        &nekoterm_store::SecretString::new(password.clone()),
                        None,
                    )
                    .expect("save password");
            }
        }
        // Optional: "Forward" with a startup port forward on a port the caller keeps busy, so the
        // connection succeeds and the forward fails (the tab shows the failed-forward notice).
        if let Some(fwd) = std::env::var("NEKOTERM_SEED_FWD_PORT")
            .ok()
            .and_then(|p| p.parse::<u16>().ok())
        {
            let mut b = Bookmark::ssh("Forward", "127.0.0.1", "tester");
            if let nekoterm_store::Session::Ssh(s) = &mut b.session {
                s.port = port;
                s.auth_order = vec![nekoterm_store::model::AuthMethod::Password];
                s.forwards.push(nekoterm_store::model::PortForward::Local {
                    name: "busy".into(),
                    bind_host: Some("127.0.0.1".into()),
                    bind_port: fwd,
                    dest_host: "127.0.0.1".into(),
                    dest_port: 22,
                });
            }
            let b = store.create_bookmark(b).expect("forward bookmark");
            store
                .save_secret(
                    &store.vault(),
                    &nekoterm_store::SecretKey::password(&b.id),
                    &nekoterm_store::SecretString::new(password.clone()),
                    None,
                )
                .expect("save password");
        }
        // Optional: "Aliased" is a bookmark whose host is an ssh_config alias (`NEKOTERM_SEED_ALIAS`, defined in
        // the file `NEKOTERM_SSH_CONFIG` names), with no user and the default port: everything else comes from
        // the config. Its saved password is bound to the destination the config resolves it to.
        if let Ok(alias) = std::env::var("NEKOTERM_SEED_ALIAS") {
            nekoterm_store::secrets::set_destination_resolver(Some(std::sync::Arc::new(
                resolved_destination,
            )));
            let mut b = Bookmark::ssh("Aliased", alias, "");
            if let nekoterm_store::Session::Ssh(s) = &mut b.session {
                s.auth_order = vec![nekoterm_store::model::AuthMethod::Password];
            }
            let b = store.create_bookmark(b).expect("alias bookmark");
            store
                .save_secret(
                    &store.vault(),
                    &nekoterm_store::SecretKey::password(&b.id),
                    &nekoterm_store::SecretString::new(password.clone()),
                    None,
                )
                .expect("save password");
        }
        // Optional (`scripts/e2e-x11.sh`): "Xoff" (off), "Xrestricted" and "Xtrusted" forward X11 in that mode,
        // saved password like Alpha's.
        if std::env::var_os("NEKOTERM_SEED_X11").is_some() {
            for (title, mode) in [
                ("Xoff", nekoterm_store::model::X11Mode::Off),
                ("Xrestricted", nekoterm_store::model::X11Mode::Restricted),
                ("Xtrusted", nekoterm_store::model::X11Mode::Trusted),
            ] {
                let mut b = Bookmark::ssh(title, "127.0.0.1", "tester");
                if let nekoterm_store::Session::Ssh(s) = &mut b.session {
                    s.port = port;
                    s.auth_order = vec![nekoterm_store::model::AuthMethod::Password];
                    s.x11 = mode;
                }
                let b = store.create_bookmark(b).expect("x11 bookmark");
                store
                    .save_secret(
                        &store.vault(),
                        &nekoterm_store::SecretKey::password(&b.id),
                        &nekoterm_store::SecretString::new(password.clone()),
                        None,
                    )
                    .expect("save password");
            }
        }
        // Optional: "Legacy" has a password that was saved before bindings carried a digest (written
        // straight into the vault, no binding row at all): it must not be used until entered again.
        if std::env::var_os("NEKOTERM_SEED_LEGACY").is_some() {
            let mut b = Bookmark::ssh("Legacy", "127.0.0.1", "tester");
            if let nekoterm_store::Session::Ssh(s) = &mut b.session {
                s.port = port;
                s.auth_order = vec![nekoterm_store::model::AuthMethod::Password];
            }
            let b = store.create_bookmark(b).expect("legacy bookmark");
            use nekoterm_store::SecretStore;
            store
                .vault()
                .set(
                    &nekoterm_store::SecretKey::password(&b.id),
                    &nekoterm_store::SecretString::new(password.clone()),
                )
                .expect("raw password");
        }
        store.vault().lock();
    }

    /// `NEKOTERM_DATA_DIR=<dir> NEKOTERM_SEED_NEWMASTER=<pw> cargo test -p nekoterm-seed rekey_vault -- --ignored`: another
    /// process changes the master password of the vault (`correct horse battery staple` -> the new one) while an app
    /// has it open, which that app finds out the next time it uses the key.
    #[test]
    #[ignore = "re-keys the vault in $NEKOTERM_DATA_DIR"]
    fn rekey_vault() {
        let dir = std::env::var_os("NEKOTERM_DATA_DIR")
            .map(std::path::PathBuf::from)
            .expect("set NEKOTERM_DATA_DIR");
        let new = std::env::var("NEKOTERM_SEED_NEWMASTER").expect("new master password");
        let store = open_store(&dir);
        store
            .vault()
            .change_master_password("correct horse battery staple", &new)
            .expect("re-key");
    }

    /// `NEKOTERM_IMPORT_FILE=<file> NEKOTERM_DATA_DIR=<dir> cargo test -p nekoterm-seed seed_import_file --
    /// --ignored` for `scripts/e2e-bindings.sh`: imports the export file into that directory through
    /// the store's own import (settings included, Overwrite), as the import dialog does after its
    /// confirmations.
    #[test]
    #[ignore = "imports $NEKOTERM_IMPORT_FILE into $NEKOTERM_DATA_DIR"]
    fn seed_import_file() {
        use nekoterm_store::exchange::{ImportOptions, MergeStrategy};
        let dir = std::env::var_os("NEKOTERM_DATA_DIR")
            .map(std::path::PathBuf::from)
            .expect("set NEKOTERM_DATA_DIR");
        let file = std::env::var_os("NEKOTERM_IMPORT_FILE")
            .map(std::path::PathBuf::from)
            .expect("set NEKOTERM_IMPORT_FILE");
        let store = open_store(&dir);
        let json = std::fs::read_to_string(file).expect("read");
        let report = store
            .import_json(
                &json,
                &ImportOptions {
                    strategy: MergeStrategy::Overwrite,
                    include_settings: true,
                    ..Default::default()
                },
            )
            .expect("import");
        assert!(
            report.bookmarks.created + report.quick_commands.created >= 1,
            "{report:?}"
        );
    }

    /// `NEKOTERM_IMPORT_FILE=<file> NEKOTERM_DATA_DIR=<dir> NEKOTERM_SEED_PASSWORD=<pw> cargo test -p nekoterm-seed
    /// seed_encrypted_export -- --ignored`: an export file (passphrase `export-passphrase`) with a saved
    /// password inside, for the import dialog's passphrase field.
    #[test]
    #[ignore = "writes a database to $NEKOTERM_DATA_DIR and a file to $NEKOTERM_IMPORT_FILE"]
    fn seed_encrypted_export() {
        use nekoterm_store::exchange::ExportOptions;
        let dir = std::env::var_os("NEKOTERM_DATA_DIR")
            .map(std::path::PathBuf::from)
            .expect("set NEKOTERM_DATA_DIR");
        let file = std::env::var_os("NEKOTERM_IMPORT_FILE")
            .map(std::path::PathBuf::from)
            .expect("set NEKOTERM_IMPORT_FILE");
        let password = std::env::var("NEKOTERM_SEED_PASSWORD").expect("password");
        let store = open_store(&dir);
        store
            .update_settings(|s| {
                s.secret_backend = nekoterm_store::settings::SecretBackendChoice::Vault
            })
            .expect("backend");
        let v = store
            .vault()
            .with_params(nekoterm_store::crypto::KdfParams::weak_for_tests());
        v.init("correct horse battery staple").expect("init vault");
        let b = store
            .create_bookmark(Bookmark::ssh("Exported", "export.example.com", "ops"))
            .expect("bookmark");
        store
            .save_secret(
                &v,
                &nekoterm_store::SecretKey::password(&b.id),
                &nekoterm_store::SecretString::new(password),
                None,
            )
            .expect("save");
        let doc = store
            .export(&ExportOptions {
                secrets: Some((&v, "export-passphrase")),
                kdf: nekoterm_store::crypto::KdfParams::weak_for_tests(),
            })
            .expect("export");
        std::fs::write(&file, serde_json::to_string_pretty(&doc).expect("json")).expect("write");
        v.lock();
    }

    /// `NEKOTERM_IMPORT_FILE=<file> NEKOTERM_DATA_DIR=<dir> cargo test -p nekoterm-seed seed_import_demo -- --ignored`:
    /// a database with three bookmarks and an export file that, imported with Overwrite, moves two of
    /// them to other hosts and adds a startup command (for the import dialog's confirmation screen).
    #[test]
    #[ignore = "writes a database to $NEKOTERM_DATA_DIR and a file to $NEKOTERM_IMPORT_FILE"]
    fn seed_import_demo() {
        use nekoterm_store::exchange::ExportOptions;
        let dir = std::env::var_os("NEKOTERM_DATA_DIR")
            .map(std::path::PathBuf::from)
            .expect("set NEKOTERM_DATA_DIR");
        let file = std::env::var_os("NEKOTERM_IMPORT_FILE")
            .map(std::path::PathBuf::from)
            .expect("set NEKOTERM_IMPORT_FILE");
        let store = open_store(&dir);
        for (t, h) in [
            ("Web", "web.example.com"),
            ("Database", "db.example.com"),
            ("Build", "ci.example.com"),
        ] {
            store
                .create_bookmark(Bookmark::ssh(t, h, "ops"))
                .expect("bookmark");
        }
        let mut doc = store
            .export(&ExportOptions {
                secrets: None,
                kdf: nekoterm_store::crypto::KdfParams::weak_for_tests(),
            })
            .expect("export");
        for b in &mut doc.bookmarks {
            let moves = b.title != "Build";
            if let (true, nekoterm_store::Session::Ssh(s)) = (moves, &mut b.session) {
                s.host = format!("moved-{}", s.host);
            }
        }
        doc.bookmarks.push(Bookmark::new(
            "Maintenance shell",
            nekoterm_store::Session::Local(nekoterm_store::model::LocalSession {
                startup_input: Some("sudo -i".into()),
                ..Default::default()
            }),
        ));
        std::fs::write(&file, serde_json::to_string_pretty(&doc).expect("json")).expect("write");
    }

    /// `cargo test -p nekoterm-seed seed_demo_data -- --ignored` with `NEKOTERM_DATA_DIR` set fills
    /// that directory with 5,000 bookmarks in 200 groups (25 each) for the performance and
    /// end-to-end runs. Refuses to touch a directory that already has a database.
    #[test]
    #[ignore = "writes a demo database to $NEKOTERM_DATA_DIR"]
    fn seed_demo_data() {
        let dir = std::env::var_os("NEKOTERM_DATA_DIR")
            .map(std::path::PathBuf::from)
            .expect("set NEKOTERM_DATA_DIR");
        assert!(
            !dir.join(nekoterm_store::store::DB_FILE_NAME).exists(),
            "refusing to seed an existing database"
        );
        let store = open_store(&dir);
        let mut items = Vec::new();
        for g in 0..200 {
            let group = store
                .create_group(&format!("Group {g:03}"), None)
                .expect("group");
            for n in 0..25 {
                let mut b = Bookmark::ssh(
                    format!("host-{g:03}-{n:02}"),
                    format!("h{g}-{n}.example.com"),
                    "ops",
                );
                b.group_id = Some(group.id.clone());
                if n % 7 == 0 {
                    b.color = Some("#e06c75".into());
                }
                items.push(b);
            }
        }
        store.bulk_create(items).expect("bulk");
        assert_eq!(store.count_bookmarks().expect("count"), 5000);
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
        let dir =
            std::path::PathBuf::from(env("NEKOTERM_DATA_DIR").expect("set NEKOTERM_DATA_DIR"));
        let port: u16 = env("NEKOTERM_SEED_TELNET_PORT")
            .map(|p| p.parse().expect("port"))
            .unwrap_or(23);
        let password = env("NEKOTERM_SEED_TELNET_PASSWORD").unwrap_or_default();
        let store = open_store(&dir);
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
            for (title, reconnect, echo) in
                [("SerialPty", true, false), ("SerialEcho", false, true)]
            {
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

    /// Bookmarks for `scripts/e2e-resilient.sh`: "Mosh" and "Eternal" (the resilient fixture) and "Deaf", a Mosh
    /// bookmark on a UDP port nothing forwards, so its server never gets a datagram. They log in with the user's
    /// ssh_config (the script's own, with the fixture's key).
    #[test]
    #[ignore = "writes bookmarks to $NEKOTERM_DATA_DIR"]
    fn seed_resilient_bookmarks() {
        use nekoterm_store::model::SshTransport;
        let dir = std::env::var_os("NEKOTERM_DATA_DIR")
            .map(std::path::PathBuf::from)
            .expect("set NEKOTERM_DATA_DIR");
        let num = |name: &str| -> u16 {
            std::env::var(name)
                .expect("port variable")
                .parse()
                .expect("port number")
        };
        let (ssh, et) = (num("NEKOTERM_SEED_PORT"), num("NEKOTERM_SEED_ET_PORT"));
        let udp = (num("NEKOTERM_SEED_UDP_LOW"), num("NEKOTERM_SEED_UDP_HIGH"));
        let deaf = udp.1 + 1;
        let store = open_store(&dir);
        for (title, transport, ports) in [
            ("Mosh", SshTransport::Mosh, Some(udp)),
            ("Eternal", SshTransport::EternalTerminal, None),
            ("Deaf", SshTransport::Mosh, Some((deaf, deaf))),
        ] {
            let mut b = Bookmark::ssh(title, "127.0.0.1", "tester");
            if let nekoterm_store::Session::Ssh(s) = &mut b.session {
                s.port = ssh;
                s.transport = transport;
                s.transport_options.udp_ports = ports;
                s.transport_options.et_port = (ports.is_none()).then_some(et);
            }
            store.create_bookmark(b).expect("bookmark");
        }
    }

    /// Bookmarks for `scripts/e2e-remote-desktop.sh`: `"VNC Fixture"` (TigerVNC with
    /// `dynamic_resize: true`), `"RDP Classic"` (xrdp, `gfx: Some(false)`), and `"RDP Graphics"`
    /// (xrdp, `gfx: Some(true)`), all with saved passwords in a throwaway vault whose master
    /// password is `correct horse battery staple`.
    #[test]
    #[ignore = "writes remote desktop bookmarks and vault to $NEKOTERM_DATA_DIR"]
    fn seed_rd_bookmarks() {
        use nekoterm_store::model::{RdpSession, VncSession};
        let dir =
            std::path::PathBuf::from(env("NEKOTERM_DATA_DIR").expect("set NEKOTERM_DATA_DIR"));
        let vnc_port: u16 = env("NEKOTERM_SEED_TIGERVNC_PORT")
            .expect("set NEKOTERM_SEED_TIGERVNC_PORT")
            .parse()
            .expect("vnc port number");
        let xrdp_port: u16 = env("NEKOTERM_SEED_XRDP_PORT")
            .expect("set NEKOTERM_SEED_XRDP_PORT")
            .parse()
            .expect("xrdp port number");
        let vnc_password = env("NEKOTERM_SEED_VNC_PASSWORD").unwrap_or_else(|| "tester".into());
        let rdp_user = env("NEKOTERM_SEED_RDP_USER").unwrap_or_else(|| "tester".into());
        let rdp_password = env("NEKOTERM_SEED_RDP_PASSWORD").unwrap_or_else(|| "tester".into());

        let store = open_store(&dir);
        store
            .update_settings(|s| {
                s.secret_backend = nekoterm_store::settings::SecretBackendChoice::Vault
            })
            .expect("backend");
        store
            .vault()
            .init("correct horse battery staple")
            .expect("init vault");

        let vnc = store
            .create_bookmark(Bookmark::new(
                "VNC Fixture",
                Session::Vnc(VncSession {
                    host: "127.0.0.1".into(),
                    port: vnc_port,
                    dynamic_resize: true,
                    ..Default::default()
                }),
            ))
            .expect("vnc bookmark");
        store
            .save_secret(
                &store.vault(),
                &SecretKey::password(&vnc.id),
                &SecretString::new(vnc_password),
                None,
            )
            .expect("save vnc password");

        for (title, gfx) in [("RDP Classic", false), ("RDP Graphics", true)] {
            let b = store
                .create_bookmark(Bookmark::new(
                    title,
                    Session::Rdp(RdpSession {
                        host: "127.0.0.1".into(),
                        port: xrdp_port,
                        username: rdp_user.clone(),
                        width: 800,
                        height: 600,
                        tls_accept_self_signed: true,
                        gfx: Some(gfx),
                        ..Default::default()
                    }),
                ))
                .expect("rdp bookmark");
            store
                .save_secret(
                    &store.vault(),
                    &SecretKey::password(&b.id),
                    &SecretString::new(rdp_password.clone()),
                    None,
                )
                .expect("save rdp password");
        }
        store.vault().lock();
    }
}
