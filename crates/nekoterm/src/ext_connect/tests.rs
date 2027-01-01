//! References while connecting, against a fake manager.

use super::*;
use crate::connect::PlanDefaults;
use crate::connect::flow::{Prepared, prepare};
use nekoterm_core::ext_secrets::LookupError;
use nekoterm_core::ssh::SshShareKey;
use nekoterm_store::secrets::{SecretKey, SecretString};
use nekoterm_store::{Bookmark, Store};
use std::time::{Duration, Instant};

/// A manager that answers with `answer`, and counts who asked.
#[derive(Default)]
pub(crate) struct Fake {
    pub(crate) asked: Mutex<Vec<String>>,
    /// `None`: the lookup fails.
    pub(crate) answer: Option<&'static str>,
    /// Answer only when cancelled.
    pub(crate) hang: bool,
}

impl Fake {
    pub(crate) fn giving(answer: &'static str) -> Arc<Fake> {
        Arc::new(Fake {
            answer: Some(answer),
            ..Fake::default()
        })
    }

    pub(crate) fn count(&self) -> usize {
        lock(&self.asked).len()
    }
}

impl ExtLookup for Fake {
    fn lookup(
        &self,
        _: &Services,
        reference: &str,
        cancel: &Cancel,
    ) -> Result<Zeroizing<String>, BridgeError> {
        lock(&self.asked).push(reference.to_string());
        if self.hang {
            let until = Instant::now() + Duration::from_secs(10);
            while !cancel.is_cancelled() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        self.answer
            .map(|a| Zeroizing::new(a.to_string()))
            .ok_or(BridgeError::Lookup(LookupError::Disabled(Manager::Pass)))
    }
}

/// Turn the `pass` manager on, on this computer.
pub(crate) fn enable_pass(store: &Store) {
    store
        .update_settings(|s| {
            s.extra.insert(
                bridge::SETTING_KEY.into(),
                serde_json::json!({"pass": {"enabled": true}})
                    .to_string()
                    .into(),
            );
        })
        .expect("settings");
}

fn fixture(fake: &Arc<Fake>) -> (Services, Store) {
    let store = Store::open_in_memory().expect("store");
    store
        .update_settings(|s| {
            s.secret_backend = nekoterm_store::settings::SecretBackendChoice::Vault
        })
        .expect("settings");
    enable_pass(&store);
    let services = Services::new(store.clone()).with_ext_lookup(fake.clone());
    (services, store)
}

fn ssh(store: &Store, host: &str, reference: Option<&str>) -> Bookmark {
    let mut b = Bookmark::ssh("box", host, "tester");
    if let Some(r) = reference {
        b.external_refs.insert(slots::PASSWORD.into(), r.into());
    }
    store.create_bookmark(b).expect("bookmark")
}

fn prepared(services: &Services, id: &str) -> (Arc<ExtRefs>, Vec<ExtRef>) {
    match prepare(services, id, &PlanDefaults::default(), None) {
        Prepared::Ssh { external, .. } => (external.refs, external.approval),
        Prepared::Stream(p) => (p.external.refs, p.external.approval),
        Prepared::RemoteDesktop(p) => (p.external.refs, p.external.approval),
        _ => panic!("not prepared"),
    }
}

#[test]
fn nothing_is_looked_up_before_approval_and_once_after_it() {
    let fake = Fake::giving("from-the-manager");
    let (services, store) = fixture(&fake);
    let b = ssh(&store, "one.example", Some("pass://box"));
    let (refs, ask) = prepared(&services, &b.id);
    assert_eq!(ask.len(), 1);
    assert_eq!(fake.count(), 0);

    let events = Arc::new(Mutex::new(Vec::new()));
    let seen = events.clone();
    let refused =
        Attempt::new(&services, &refs, false, move |e| lock(&seen).push(e)).expect("attempt");
    let why = refused
        .fetch_blocking(Use::Password(0))
        .expect("a reference")
        .expect_err("refused");
    assert!(why.contains("has not been allowed"), "{why}");
    assert_eq!(fake.count(), 0);

    approve(&services, &ask).expect("approve");
    let (refs, ask) = prepared(&services, &b.id);
    assert!(ask.is_empty());
    assert_eq!(fake.count(), 0, "preparing looks nothing up");

    let attempt = Attempt::new(&services, &refs, false, |_| {}).expect("attempt");
    for _ in 0..3 {
        let lease = attempt
            .fetch_blocking(Use::Password(0))
            .expect("a reference")
            .expect("value");
        assert!(
            lease
                .with(|s| s.expose() == "from-the-manager")
                .expect("live")
        );
    }
    assert_eq!(fake.count(), 1, "one lookup per attempt");
    let all = format!("{attempt:?} {:?} {:?}", attempt.failure(), lock(&events));
    assert!(!all.contains("from-the-manager"), "{all}");
    assert!(attempt.fetch_blocking(Use::Passphrase(0)).is_none());
}

#[test]
fn a_changed_host_reference_or_jump_host_asks_again() {
    let fake = Fake::giving("x");
    let (services, store) = fixture(&fake);
    let jump = ssh(&store, "jump.example", Some("pass://jump"));
    let mut b = ssh(&store, "one.example", Some("pass://box"));
    if let Session::Ssh(s) = &mut b.session {
        s.jump_chain = vec![nekoterm_store::model::JumpHost::Bookmark {
            bookmark_id: jump.id.clone(),
        }];
    }
    let mut b = store.update_bookmark(&b).expect("update");
    let (_, ask) = prepared(&services, &b.id);
    assert_eq!(ask.len(), 2, "{ask:?}");
    approve(&services, &ask).expect("approve");
    assert!(prepared(&services, &b.id).1.is_empty());

    let owners = |v: Vec<ExtRef>| v.into_iter().map(|r| r.owner).collect::<Vec<_>>();

    if let Session::Ssh(s) = &mut b.session {
        s.host = "two.example".into();
    }
    let mut b = store.update_bookmark(&b).expect("update");
    let ask = prepared(&services, &b.id).1;
    assert_eq!(owners(ask.clone()), vec![b.id.clone()]);
    // An approval of what was shown before the change does not cover the change.
    b.external_refs
        .insert(slots::PASSWORD.into(), "pass://other".into());
    let b = store.update_bookmark(&b).expect("update");
    approve(&services, &ask).expect("approve");
    let ask = prepared(&services, &b.id).1;
    assert_eq!(ask.len(), 1);
    assert_eq!(ask[0].reference, "pass://other");
    approve(&services, &ask).expect("approve");

    let mut jump = store.get_bookmark(&jump.id).expect("jump");
    if let Session::Ssh(s) = &mut jump.session {
        s.host = "elsewhere.example".into();
    }
    store.update_bookmark(&jump).expect("update");
    assert_eq!(owners(prepared(&services, &b.id).1), vec![jump.id.clone()]);
}

#[test]
fn two_references_never_share_a_connection() {
    let fake = Fake::giving("x");
    let (services, store) = fixture(&fake);
    let mut b = ssh(&store, "one.example", Some("pass://box"));
    let key = |id: &str| {
        let Prepared::Ssh { plan, external, .. } =
            prepare(&services, id, &PlanDefaults::default(), None)
        else {
            panic!("not prepared");
        };
        let material = external
            .refs
            .tag_material(AuthMaterial::default(), Some(id));
        SshShareKey::from_options(&plan.options, &material).expect("key")
    };
    let first = key(&b.id);
    assert!(first == key(&b.id));
    b.external_refs
        .insert(slots::PASSWORD.into(), "pass://other".into());
    store.update_bookmark(&b).expect("update");
    assert!(first != key(&b.id));
    assert_eq!(fake.count(), 0);
}

#[test]
fn closing_or_locking_the_vault_stops_a_running_lookup() {
    for lock_vault in [false, true] {
        let fake = Arc::new(Fake {
            answer: Some("late"),
            hang: true,
            ..Fake::default()
        });
        let (services, store) = fixture(&fake);
        let vault = store
            .vault()
            .with_params(nekoterm_store::crypto::KdfParams::weak_for_tests());
        vault.init("correct horse battery").expect("init");
        let b = ssh(&store, "one.example", Some("pass://box"));
        approve(&services, &prepared(&services, &b.id).1).expect("approve");
        let (refs, _) = prepared(&services, &b.id);
        let attempt = Attempt::new(&services, &refs, false, |_| {}).expect("attempt");
        let owner = attempt.canceller();
        let running = {
            let attempt = attempt.clone();
            std::thread::spawn(move || attempt.fetch_blocking(Use::Password(0)))
        };
        let until = Instant::now() + Duration::from_secs(5);
        while fake.count() == 0 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        let started = Instant::now();
        if lock_vault {
            store.vault().lock();
        } else {
            drop(owner);
        }
        let result = running.join().expect("thread").expect("a reference");
        assert!(result.is_err(), "the late answer is not used");
        assert!(started.elapsed() < Duration::from_secs(5), "{lock_vault}");
    }
}

#[test]
fn a_saved_password_is_not_loaded_for_telnet_rdp_or_vnc_with_a_reference() {
    let fake = Fake::giving("x");
    let (services, store) = fixture(&fake);
    let vault = store
        .vault()
        .with_params(nekoterm_store::crypto::KdfParams::weak_for_tests());
    vault.init("correct horse battery").expect("init");
    let telnet = Session::Telnet(nekoterm_store::model::TelnetSession {
        host: "t.example".into(),
        port: 23,
        login: Some(
            serde_json::from_value(serde_json::json!({"username": "tester"})).expect("login"),
        ),
        ..Default::default()
    });
    let rdp = Session::Rdp(nekoterm_store::model::RdpSession {
        host: "r.example".into(),
        username: "tester".into(),
        ..Default::default()
    });
    let vnc = Session::Vnc(nekoterm_store::model::VncSession {
        host: "v.example".into(),
        ..Default::default()
    });
    for session in [telnet, rdp, vnc] {
        let mut b = Bookmark::new("s", session);
        b.external_refs
            .insert(slots::PASSWORD.into(), "pass://s".into());
        let b = store.create_bookmark(b).expect("bookmark");
        store
            .save_secret(
                &vault,
                &SecretKey::password(&b.id),
                &SecretString::new("saved-password"),
                None,
            )
            .expect("save");
        match prepare(&services, &b.id, &PlanDefaults::default(), None) {
            Prepared::Stream(p) => {
                assert!(p.password().is_none());
                assert_eq!(p.external.approval.len(), 1);
            }
            Prepared::RemoteDesktop(p) => {
                assert!(p.password.is_none());
                assert_eq!(p.external.approval.len(), 1);
            }
            _ => panic!("not prepared"),
        }
    }
    assert_eq!(fake.count(), 0);
}

#[test]
fn a_locked_vault_is_not_unlocked_only_for_a_reference() {
    let fake = Fake::giving("x");
    let (services, store) = fixture(&fake);
    let vault = store
        .vault()
        .with_params(nekoterm_store::crypto::KdfParams::weak_for_tests());
    vault.init("correct horse battery").expect("init");
    store.vault().lock();
    vault.lock();
    let b = ssh(&store, "one.example", Some("pass://box"));
    let (_, ask) = prepared(&services, &b.id);
    assert_eq!(ask.len(), 1);
}

#[test]
fn the_shortcut_fingerprint_covers_references_only_when_there_are_any() {
    let fake = Fake::giving("x");
    let (_, store) = fixture(&fake);
    let mut b = ssh(&store, "one.example", None);
    let text = |b: &Bookmark| {
        crate::binding_trust::resolve(b, &|id| store.get_bookmark(id).ok()).canonical()
    };
    let plain = text(&b);
    assert!(!plain.contains("\"external\""), "{plain}");
    b.external_refs
        .insert(slots::PASSWORD.into(), "pass://box".into());
    let first = text(&b);
    assert_ne!(plain, first);
    b.external_refs
        .insert(slots::PASSWORD.into(), "pass://other".into());
    assert_ne!(first, text(&b));
    b.external_refs.clear();
    assert_eq!(plain, text(&b));
}

/// Services whose `pass` manager is `fake`, and an approved bookmark of `session` with a
/// reference, prepared.
pub(crate) fn approved(fake: &Arc<Fake>, session: Session) -> (Services, Prepared) {
    let (services, store) = fixture(fake);
    let mut b = Bookmark::new("s", session);
    b.external_refs
        .insert(slots::PASSWORD.into(), "pass://s".into());
    let b = store.create_bookmark(b).expect("bookmark");
    approve(&services, &prepared(&services, &b.id).1).expect("approve");
    let ready = prepare(&services, &b.id, &PlanDefaults::default(), None);
    (services, ready)
}

/// The editor approves with no resolved destination when a bookmark is saved; connecting must
/// accept that approval.
#[test]
fn an_approval_the_editor_wrote_is_accepted_when_connecting() {
    use crate::connect::mapping::resolve_alias;
    use crate::ext_secrets_dest::approval_targets;
    use nekoterm_core::ssh::SshConfig;
    use nekoterm_store::model::{InlineHost, JumpHost, Proxy};

    let config = SshConfig::parse(
        "Host ext-alias\n  HostName 10.9.8.7\n  User aliased\n  Port 2200\n",
        std::path::Path::new("config"),
        std::path::Path::new("."),
    );
    // What the app installs, over this config; every other host stays as written.
    let resolver = config.clone();
    nekoterm_store::secrets::set_destination_resolver(Some(Arc::new(
        move |host: &str, port: u16, user: &str| match resolve_alias(&resolver, host, port, user) {
            Ok(r) if host == "ext-alias" => (
                r.options.target.host,
                r.options.target.port,
                r.options.target.user,
            ),
            _ => (host.to_string(), port, user.to_string()),
        },
    )));
    let defaults = PlanDefaults {
        config: Some(Arc::new(config)),
        ..PlanDefaults::default()
    };

    let fake = Fake::giving("x");
    let (services, store) = fixture(&fake);
    let editor_saves = |b: &Bookmark| {
        for t in approval_targets(b, None) {
            bridge::approve(&services, &b.id, &t.slot, &t.reference, &t.dest).expect("approve");
        }
    };
    let found = |id: &str| match prepare(&services, id, &defaults, None) {
        Prepared::Ssh { external, .. } => (external.refs, external.approval),
        _ => panic!("not prepared"),
    };
    let referenced = |host: &str, user: &str, slots: &[&str], edit: &dyn Fn(&mut Bookmark)| {
        let mut b = Bookmark::ssh("box", host, user);
        for slot in slots {
            b.external_refs
                .insert((*slot).into(), format!("pass://{slot}"));
        }
        edit(&mut b);
        let b = store.create_bookmark(b).expect("bookmark");
        editor_saves(&b);
        b
    };
    let login = ["password", "passphrase"];

    let plain = referenced("plain.example", "tester", &login, &|_| {});
    let alias = referenced("ext-alias", "", &login, &|_| {});
    let inline = referenced(
        "behind.example",
        "tester",
        &["hop.h1.password", "hop.h1.passphrase", "hop.gone.password"],
        &|b| {
            if let Session::Ssh(s) = &mut b.session {
                s.jump_chain = vec![JumpHost::Inline(InlineHost {
                    id: "h1".into(),
                    host: "inline.example".into(),
                    port: 2222,
                    username: "j".into(),
                    auth_order: Vec::new(),
                    key_path: Some("/keys/jump".into()),
                    use_agent: false,
                    extra: Default::default(),
                })];
            }
        },
    );
    let jump = referenced("ext-alias", "", &login, &|_| {});
    let jumped = referenced("behind.example", "tester", &[], &|b| {
        if let Session::Ssh(s) = &mut b.session {
            s.jump_chain = vec![JumpHost::Bookmark {
                bookmark_id: jump.id.clone(),
            }];
        }
    });
    let proxied = referenced("proxied.example", "tester", &["proxy.password"], &|b| {
        if let Session::Ssh(s) = &mut b.session {
            s.proxy = Some(Proxy::Socks5 {
                host: "proxy.example".into(),
                port: 1080,
                username: Some("p".into()),
            });
        }
    });

    for (b, count) in [
        (&plain, 2),
        (&alias, 2),
        (&inline, 2),
        (&jumped, 2),
        (&proxied, 1),
    ] {
        let (refs, ask) = found(&b.id);
        assert!(ask.is_empty(), "{}: {ask:?}", b.session.host());
        assert_eq!(refs.items.len(), count, "{:?}", refs.items);
    }
    let (refs, _) = found(&alias.id);
    assert!(refs.items[0].dest.contains("10.9.8.7"), "{:?}", refs.items);

    // A proxy that is gone leaves its reference with nowhere to go: nothing to look up.
    let mut b = proxied.clone();
    if let Session::Ssh(s) = &mut b.session {
        s.proxy = None;
    }
    store.update_bookmark(&b).expect("update");
    let (refs, ask) = found(&b.id);
    assert!(ask.is_empty() && refs.get(Use::ProxyPassword).is_none());
    assert_eq!(fake.count(), 0);
}
