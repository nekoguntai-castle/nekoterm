//! The destination a saved secret is bound to is the one the application's resolver says the bookmark
//! connects to (ssh_config aliases and `HostName`), not the alias written in the bookmark. This is its own
//! test binary because the resolver is process-wide.

use nekoterm_store::secrets::set_destination_resolver;
use nekoterm_store::Destination;
use nekoterm_store::{Bookmark, SecretKey, SecretRead, SecretString, Session, Store};
use std::sync::{Arc, Mutex};

/// The resolver is process-wide: the tests of this binary take turns.
static SERIAL: Mutex<()> = Mutex::new(());

fn store_with(host: &str) -> (Store, Bookmark) {
    let s = Store::open_in_memory().expect("store");
    s.update_settings(|c| c.secret_backend = nekoterm_store::settings::SecretBackendChoice::Vault)
        .expect("settings");
    s.vault()
        .with_params(nekoterm_store::crypto::KdfParams::weak_for_tests())
        .init("pw")
        .expect("init");
    let b = s
        .create_bookmark(Bookmark::ssh("alias bookmark", host, ""))
        .expect("bookmark");
    (s, b)
}

#[test]
fn a_changed_host_name_makes_the_saved_password_unusable_instead_of_sending_it_to_the_new_host() {
    let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    // "ssh_config": the alias `box` means HostName <current>, user deploy.
    let target = Arc::new(Mutex::new("10.0.0.1".to_string()));
    let t = target.clone();
    set_destination_resolver(Some(Arc::new(move |host: &str, port: u16, user: &str| {
        if host == "box" {
            (
                t.lock().expect("lock").clone(),
                port,
                if user.is_empty() {
                    "deploy".to_string()
                } else {
                    user.to_string()
                },
            )
        } else {
            (host.to_string(), port, user.to_string())
        }
    })));

    let (s, b) = store_with("box");
    let vault = s.vault();
    let k = SecretKey::password(&b.id);
    s.save_secret(&vault, &k, &SecretString::new("pw-for-10.0.0.1"), None)
        .expect("save");
    let read = |s: &Store| match s.read_secret(&s.vault(), &k, None).expect("read") {
        SecretRead::Value(v) => Some(v.expose().to_string()),
        _ => None,
    };
    assert_eq!(read(&s).as_deref(), Some("pw-for-10.0.0.1"));
    // The binding is the resolved destination, not "box".
    let bound = s.secret_binding(&k).expect("binding").expect("recorded");
    assert!(
        bound.contains("10.0.0.1") && bound.contains("deploy") && !bound.contains("box"),
        "{bound}"
    );

    // ssh_config now maps the alias to another machine: the saved password is not used for it.
    *target.lock().expect("lock") = "10.0.0.99".into();
    assert!(
        read(&s).is_none(),
        "the old host's password must not go to the new one"
    );
    assert!(matches!(
        s.read_secret(&vault, &k, None).expect("read"),
        SecretRead::Unbound
    ));
    // Coming back restores nothing by itself: the value is still the one saved for the first host, and it is
    // usable again exactly because the destination is the first one again (nothing else changed).
    *target.lock().expect("lock") = "10.0.0.1".into();
    assert_eq!(read(&s).as_deref(), Some("pw-for-10.0.0.1"));

    // The same bookmark, written with the resolved values, is the same destination (nothing to re-enter).
    let mut direct = b.clone();
    if let Session::Ssh(x) = &mut direct.session {
        x.host = "10.0.0.1".into();
        x.username = "deploy".into();
    }
    assert!(matches!(
        s.read_secret(&vault, &k, Some(&direct)).expect("read"),
        SecretRead::Value(_)
    ));

    // The "save password" offer carries the destination of the login (resolved): moving the alias refuses it.
    let logged_in_to = s.bookmark_destination(&b.id).expect("destination");
    *target.lock().expect("lock") = "10.0.0.50".into();
    let err = s
        .save_secret(&vault, &k, &SecretString::new("late"), Some(&logged_in_to))
        .expect_err("refused");
    assert!(
        matches!(err, nekoterm_store::Error::DestinationChanged { .. }),
        "{err:?}"
    );

    set_destination_resolver(None);
}

#[test]
fn a_secret_is_checked_against_the_destination_the_plan_resolved_not_a_second_lookup() {
    let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let target = Arc::new(Mutex::new("10.0.0.1".to_string()));
    let t = target.clone();
    set_destination_resolver(Some(Arc::new(move |host: &str, port: u16, user: &str| {
        if host == "box" {
            (
                t.lock().expect("lock").clone(),
                port,
                if user.is_empty() {
                    "deploy".to_string()
                } else {
                    user.to_string()
                },
            )
        } else {
            (host.to_string(), port, user.to_string())
        }
    })));
    let (s, b) = store_with("box");
    let vault = s.vault();
    let k = SecretKey::password(&b.id);
    s.save_secret(&vault, &k, &SecretString::new("pw-for-10.0.0.1"), None)
        .expect("save");
    let plan_c1 = Destination::new("10.0.0.1", 22, "deploy");
    let plan_c2 = Destination::new("10.0.0.99", 22, "deploy");
    let value = |r: SecretRead| match r {
        SecretRead::Value(v) => Some(v.expose().to_string()),
        _ => None,
    };

    // A -> B -> A: the plan was made under C1 (10.0.0.1); the file is C2 when the secrets are read.
    // The login goes to the plan's host, and the secret saved for that host is the right one.
    *target.lock().expect("lock") = "10.0.0.99".into();
    assert_eq!(
        value(
            s.read_secret_at(&vault, &k, Some(&b), Some(&plan_c1))
                .expect("read")
        )
        .as_deref(),
        Some("pw-for-10.0.0.1")
    );
    // The opposite: a plan made under C2 (the login goes to .99) is refused the password saved for
    // .1 even though the process-wide resolver says .1 again at this moment.
    *target.lock().expect("lock") = "10.0.0.1".into();
    assert!(matches!(
        s.read_secret_at(&vault, &k, Some(&b), Some(&plan_c2))
            .expect("read"),
        SecretRead::Unbound
    ));
    // Without a plan's destination the old behaviour stands (resolver).
    assert!(value(s.read_secret(&vault, &k, Some(&b)).expect("read")).is_some());

    // The save offer carries the plan's destination; the config moved to X2 meanwhile: refused, nothing written.
    *target.lock().expect("lock") = "10.0.0.2".into();
    let err = s
        .save_secret(
            &vault,
            &k,
            &SecretString::new("typed for X1"),
            Some(&plan_c1),
        )
        .expect_err("refused");
    assert!(
        matches!(err, nekoterm_store::Error::DestinationChanged { .. }),
        "{err:?}"
    );
    let bound = s.secret_binding(&k).expect("binding").expect("recorded");
    assert!(
        bound.contains("10.0.0.1"),
        "the old binding is untouched: {bound}"
    );
    set_destination_resolver(None);
}

#[test]
fn the_resolver_is_told_when_it_runs_inside_a_store_transaction() {
    let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let seen_in_lock = Arc::new(Mutex::new(Vec::<bool>::new()));
    let seen = seen_in_lock.clone();
    set_destination_resolver(Some(Arc::new(move |host: &str, port: u16, user: &str| {
        seen.lock()
            .expect("lock")
            .push(nekoterm_store::secrets::store_lock_held());
        (host.to_string(), port, user.to_string())
    })));
    let (s, b) = store_with("box");
    s.save_secret(
        &s.vault(),
        &SecretKey::password(&b.id),
        &SecretString::new("x"),
        None,
    )
    .expect("save");
    let seen = seen_in_lock.lock().expect("lock").clone();
    assert!(
        seen.contains(&false),
        "the store resolves once before it takes its mutex (warm-up): {seen:?}"
    );
    assert!(
        seen.contains(&true),
        "and the resolver can tell when it is called inside a transaction: {seen:?}"
    );
    assert!(
        !nekoterm_store::secrets::store_lock_held(),
        "not held outside"
    );
    set_destination_resolver(None);
}

#[test]
fn the_import_preview_names_the_same_place_as_written_and_an_ssh_config_change_does_not_void_it() {
    let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let target = Arc::new(Mutex::new("10.0.0.1".to_string()));
    let t = target.clone();
    set_destination_resolver(Some(Arc::new(move |host: &str, port: u16, user: &str| {
        if host == "box" {
            (t.lock().expect("lock").clone(), port, user.to_string())
        } else {
            (host.to_string(), port, user.to_string())
        }
    })));
    let s = Store::open_in_memory().expect("store");
    let mut b = Bookmark::ssh("box", "box", "deploy");
    if let Session::Ssh(x) = &mut b.session {
        x.port = 22;
    }
    s.create_bookmark(b).expect("bookmark");
    let doc = serde_json::json!({"format": "nekoterm-export", "version": 1, "exported_at": 1, "app": "x",
        "bookmarks": [{"id": "imp-box", "title": "box again", "session": {"type": "ssh", "host": "box", "port": 22, "username": "deploy"}}]})
    .to_string();
    let opts = |dry_run, expect| nekoterm_store::exchange::ImportOptions {
        dry_run,
        expect,
        ..Default::default()
    };
    let preview = s.import_json(&doc, &opts(true, None)).expect("preview");
    assert_eq!(preview.same_target.len(), 1);
    // What was compared (the host as written), not what ssh_config makes of it today.
    assert_eq!(preview.same_target[0].destination, "deploy@box:22");
    // ssh_config now points `box` elsewhere: the same bookmarks match, so the import still applies.
    *target.lock().expect("lock") = "10.0.0.2".to_string();
    let applied = s.import_json(&doc, &opts(false, Some(&preview)));
    set_destination_resolver(None);
    let applied = applied.expect("applies as previewed");
    assert_eq!(applied.same_target, preview.same_target);
}
