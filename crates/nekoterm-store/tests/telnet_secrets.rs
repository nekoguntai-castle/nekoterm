//! A telnet login password is a secret bound to its destination (host, port, user, protocol), like an
//! SSH password: it is never used after the bookmark moves or changes kind.

use std::collections::BTreeMap;
use std::sync::Mutex;

use nekoterm_store::model::{Session, TelnetLogin, TelnetSession};
use nekoterm_store::secrets::{BackendKind, BackendState, SecretKey, SecretStore};
use nekoterm_store::{Bookmark, SecretRead, SecretString, Store};

#[derive(Debug, Default)]
struct Mock(Mutex<BTreeMap<SecretKey, String>>);

impl SecretStore for Mock {
    fn kind(&self) -> BackendKind {
        BackendKind::Keychain
    }
    fn state(&self) -> nekoterm_store::Result<BackendState> {
        Ok(BackendState::Ready)
    }
    fn set(&self, k: &SecretKey, v: &SecretString) -> nekoterm_store::Result<()> {
        self.0
            .lock()
            .unwrap()
            .insert(k.clone(), v.expose().to_string());
        Ok(())
    }
    fn get(&self, k: &SecretKey) -> nekoterm_store::Result<Option<SecretString>> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .get(k)
            .map(|s| SecretString::new(s.as_str())))
    }
    fn delete(&self, k: &SecretKey) -> nekoterm_store::Result<bool> {
        Ok(self.0.lock().unwrap().remove(k).is_some())
    }
}

fn telnet(host: &str, port: u16, user: &str) -> Bookmark {
    let login = Some(TelnetLogin {
        username: user.into(),
        require_remote_echo: true,
        extra: Default::default(),
    });
    Bookmark::new(
        "t",
        Session::Telnet(TelnetSession {
            host: host.into(),
            port,
            login,
            ..Default::default()
        }),
    )
}

fn readable(s: &Store, m: &Mock, k: &SecretKey) -> bool {
    matches!(s.read_secret(m, k, None).unwrap(), SecretRead::Value(_))
}

#[test]
fn a_telnet_password_follows_host_port_user_and_protocol() {
    let s = Store::open_in_memory().unwrap();
    let m = Mock::default();
    let b = s
        .create_bookmark(telnet("r1.example", 23, "admin"))
        .unwrap();
    let k = SecretKey::password(&b.id);
    s.save_secret(&m, &k, &SecretString::new("pw"), None)
        .unwrap();
    assert!(readable(&s, &m, &k));

    // Another port is another destination, even though the external store still holds the secret.
    let mut moved = b.clone();
    if let Session::Telnet(t) = &mut moved.session {
        t.port = 2323;
    }
    let (_, dropped) = s.update_bookmark_with_report(&moved).unwrap();
    assert_eq!(dropped, vec![k.clone()]);
    assert!(m.get(&k).unwrap().is_some());
    // Dropping the secret also forgot its binding row, so the leftover in the external store proves
    // nothing: refused as unrecorded (never `Value`).
    assert!(matches!(
        s.read_secret(&m, &k, None).unwrap(),
        SecretRead::Unrecorded | SecretRead::Unbound
    ));
    assert!(!readable(&s, &m, &k));

    // Saving again binds it to the new place; changing only the user name moves it too.
    s.save_secret(&m, &k, &SecretString::new("pw2"), None)
        .unwrap();
    assert!(readable(&s, &m, &k));
    let mut other_user = moved.clone();
    if let Session::Telnet(t) = &mut other_user.session {
        t.login = Some(TelnetLogin {
            username: "root".into(),
            require_remote_echo: true,
            extra: Default::default(),
        });
    }
    let (_, dropped) = s.update_bookmark_with_report(&other_user).unwrap();
    assert_eq!(dropped, vec![k.clone()]);
    assert!(!readable(&s, &m, &k));
}

#[test]
fn changing_a_bookmark_from_telnet_to_ssh_never_hands_the_password_on() {
    let s = Store::open_in_memory().unwrap();
    let m = Mock::default();
    let b = s
        .create_bookmark(telnet("r1.example", 22, "admin"))
        .unwrap();
    let k = SecretKey::password(&b.id);
    s.save_secret(&m, &k, &SecretString::new("pw"), None)
        .unwrap();
    let mut ssh = b.clone();
    ssh.session = Session::Ssh(nekoterm_store::model::SshSession {
        host: "r1.example".into(),
        port: 22,
        username: "admin".into(),
        ..Default::default()
    });
    let (_, dropped) = s.update_bookmark_with_report(&ssh).unwrap();
    assert!(dropped.contains(&k));
    assert!(!readable(&s, &m, &k));
}

#[test]
fn importing_a_bookmark_that_logs_typed_input_is_flagged_and_log_settings_stay_on_this_machine() {
    use nekoterm_store::exchange::ImportOptions;
    use nekoterm_store::model::Risk;
    let s = Store::open_in_memory().unwrap();
    let doc = serde_json::json!({
        "format": "nekoterm-export", "version": 1, "exported_at": 1, "app": "x",
        "bookmarks": [{"id": "t", "title": "t", "log": {"mode": "text", "log_input": true}, "session": {"type": "telnet", "host": "h"}}]
    })
    .to_string();
    let r = s.import_json(&doc, &ImportOptions::default()).unwrap();
    // The flag itself is dropped on import (a document cannot turn input logging on) and the preview says so.
    assert!(
        !r.risky.iter().any(|x| x.what == Risk::LogsInput),
        "{:?}",
        r.risky
    );
    assert!(
        r.warnings.iter().any(|w| w.contains("log what I type")),
        "{:?}",
        r.warnings
    );
    let stored = s.list_bookmarks().unwrap();
    let l = stored[0].log.as_ref().expect("the mode override is kept");
    assert_eq!(l.log_input, None);
    assert_eq!(l.mode, Some(nekoterm_store::model::LogKind::Text));
    assert!(
        !nekoterm_store::settings::PORTABLE_SETTINGS.contains(&"session_log"),
        "where logs go is never imported"
    );
}

#[test]
fn a_telnet_and_an_ssh_destination_with_the_same_host_port_and_user_never_match() {
    use nekoterm_store::model::SshSession;
    use nekoterm_store::{binding::binding_for, Destination};
    let t = telnet("r1.example", 22, "admin");
    let mut ssh = t.clone();
    ssh.session = Session::Ssh(SshSession {
        host: "r1.example".into(),
        port: 22,
        username: "admin".into(),
        ..Default::default()
    });
    let k = SecretKey::password(&t.id);
    assert_ne!(binding_for(&t, &k), binding_for(&ssh, &k));
    assert_ne!(
        Destination::of_session(&t.session),
        Destination::of_session(&ssh.session)
    );
    assert_eq!(
        Destination::of_session(&ssh.session),
        Destination::new("R1.example", 22, "admin")
    );

    // A password saved for the ssh bookmark is refused for the telnet one, and the other way round.
    let s = Store::open_in_memory().unwrap();
    let m = Mock::default();
    let b = s.create_bookmark(ssh.clone()).unwrap();
    let key = SecretKey::password(&b.id);
    s.save_secret(&m, &key, &SecretString::new("pw"), None)
        .unwrap();
    assert!(readable(&s, &m, &key));
    assert!(!matches!(
        s.read_secret(
            &m,
            &key,
            Some(&Bookmark {
                session: t.session.clone(),
                ..b.clone()
            })
        )
        .unwrap(),
        SecretRead::Value(_)
    ));
    // The destination a save was offered for must carry the protocol too.
    let telnet_dest = Destination::of_session(&t.session);
    assert!(s
        .save_secret(&m, &key, &SecretString::new("x"), Some(&telnet_dest))
        .is_err());
}
