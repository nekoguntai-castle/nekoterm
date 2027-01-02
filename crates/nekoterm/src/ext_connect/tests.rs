//! References while connecting, against a fake manager.

use super::fakes::*;
use super::*;
use crate::connect::PlanDefaults;
use crate::connect::flow::{Prepared, prepare};
use nekoterm_core::ssh::SshShareKey;
use nekoterm_store::secrets::{SecretKey, SecretString};
use std::time::{Duration, Instant};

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
    let all = format!(
        "{attempt:?} {:?} {:?}",
        refused.any_failure(),
        lock(&events)
    );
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

fn every_turn(services: &Services) -> Vec<crate::ext_turns::Turn> {
    on_runtime(async {
        let mut turns = Vec::new();
        for _ in 0..4 {
            let go = Cancel::new();
            let turn = services.ext_turns().take(Manager::Pass, &go, || {});
            turns.extend(turn.await);
        }
        assert_eq!(turns.len(), 4);
        turns
    })
}

fn on_runtime<T>(f: impl Future<Output = T>) -> T {
    nekoterm_core::ssh::runtime::handle()
        .expect("runtime")
        .block_on(f)
}

fn until(mut done: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < end, "nothing happened");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// More lookups wait than the runtime has blocking threads, which also look up host names.
#[test]
fn waiting_lookups_leave_the_blocking_threads_to_others() {
    let fake = Fake::giving("x");
    let (services, store) = fixture(&fake);
    let b = ssh(&store, "one.example", Some("pass://box"));
    approve(&services, &prepared(&services, &b.id).1).expect("approve");
    let (refs, _) = prepared(&services, &b.id);
    let turns = every_turn(&services);
    let queued = Arc::new(Mutex::new(0));
    let handle = nekoterm_core::ssh::runtime::handle().expect("runtime");
    let waiting: Vec<_> = (0..40)
        .map(|_| {
            let n = queued.clone();
            let attempt = Attempt::new(&services, &refs, true, move |e| {
                *lock(&n) += usize::from(matches!(e, ExtEvent::Queued(_)));
            });
            handle.spawn(attempt.expect("attempt").fetch(Use::Password(0)))
        })
        .collect();
    until(|| *lock(&queued) == 40);
    let name = on_runtime(async {
        let lookup = tokio::net::lookup_host(("localhost", 22));
        tokio::time::timeout(Duration::from_secs(5), lookup)
            .await
            .map(|r| r.is_ok())
    });
    assert_eq!(name, Ok(true), "a host name is still looked up");
    assert_eq!(fake.count(), 0);
    drop(turns);
    for w in waiting {
        let got = on_runtime(w).expect("join").expect("a reference");
        assert!(got.is_ok());
    }
    assert_eq!(services.ext_turns().free(Manager::Pass), 4);
}

#[test]
fn every_turn_comes_back_after_a_cancel_a_lock_and_a_panic() {
    struct Panics;
    impl ExtLookup for Panics {
        fn lookup(
            &self,
            _: &Services,
            _: &str,
            _: &Cancel,
        ) -> Result<Zeroizing<String>, BridgeError> {
            panic!("the lookup of a test panics")
        }
    }
    #[derive(Clone, Copy, PartialEq, Debug)]
    enum End {
        Cancel,
        Dropped,
        Lock,
        Panic,
    }
    for end in [End::Cancel, End::Dropped, End::Lock, End::Panic] {
        let fake = Arc::new(Fake {
            answer: Some("late"),
            hang: true,
            ..Fake::default()
        });
        let (mut services, store) = fixture(&fake);
        let vault = store
            .vault()
            .with_params(nekoterm_store::crypto::KdfParams::weak_for_tests());
        vault.init("correct horse battery").expect("init");
        let b = ssh(&store, "one.example", Some("pass://box"));
        approve(&services, &prepared(&services, &b.id).1).expect("approve");
        let (refs, _) = prepared(&services, &b.id);
        if end == End::Panic {
            services = services.with_ext_lookup(Arc::new(Panics));
        }
        // Four ask and two wait.
        let attempts: Vec<_> = (0..6)
            .filter_map(|_| Attempt::new(&services, &refs, true, |_| {}))
            .collect();
        let handle = nekoterm_core::ssh::runtime::handle().expect("runtime");
        let jobs: Vec<_> = attempts
            .iter()
            .map(|a| handle.spawn(a.clone().fetch(Use::Password(0))))
            .collect();
        if end != End::Panic {
            until(|| fake.count() == 4);
            assert_eq!(services.ext_turns().free(Manager::Pass), 0);
        }
        let ended = Instant::now();
        match end {
            End::Cancel => attempts.iter().for_each(|a| drop(a.canceller())),
            End::Dropped => jobs.iter().for_each(|j| j.abort()),
            End::Lock => store.vault().lock(),
            End::Panic => {}
        }
        for job in jobs {
            let got = on_runtime(job);
            assert!(
                end == End::Dropped || got.expect("join").expect("a reference").is_err(),
                "{end:?}"
            );
        }
        until(|| services.ext_turns().free(Manager::Pass) == 4);
        assert!(end == End::Panic || fake.count() == 4, "{end:?}");
        // Without the end reaching them the lookups would go on for ten seconds.
        assert!(ended.elapsed() < Duration::from_secs(5), "{end:?}");
    }
}

/// A failure is the reason only for an end of the connection that it can have caused.
#[test]
fn a_lookup_failure_belongs_to_its_own_question() {
    let (services, refs) = chained(&Arc::new(Fake::default()));
    let attempt = Attempt::new(&services, &refs, true, |_| {}).expect("attempt");
    let refused = || SshError::AuthFailed { tried: Vec::new() };
    let at_jump = |source| SshError::Jump {
        hop: 0,
        host: "jump.example".into(),
        source: Box::new(source),
    };
    let changed = || SshError::HostKeyRevoked {
        host: "h".into(),
        port: 22,
    };
    let said = |e: SshError| attempt.failure_for(&e, 1).is_some();
    attempt.fetch_blocking(Use::Password(0));
    assert!(said(at_jump(refused())) && said(at_jump(SshError::Cancelled)));
    assert!(!said(refused()) && !said(SshError::Proxy("x".into())));
    assert!(!said(changed()) && !said(at_jump(changed())));
    attempt.accepted(Use::Password(0));
    assert!(!said(at_jump(refused())));
    attempt.fetch_blocking(Use::ProxyPassword);
    assert!(said(SshError::Proxy("x".into())) && !said(refused()));
}

/// A lookup that has to wait says so, is not counted as asked, stops when its tab goes away, and
/// looks again whether it may ask once its turn came.
#[test]
fn a_lookup_waits_for_its_turn_and_checks_again_when_it_came() {
    let fake = Fake::giving("x");
    let (services, store) = fixture(&fake);
    let b = ssh(&store, "one.example", Some("pass://box"));
    approve(&services, &prepared(&services, &b.id).1).expect("approve");
    let (refs, _) = prepared(&services, &b.id);
    for cancelled in [true, false] {
        let turns = every_turn(&services);
        let (tx, rx) = std::sync::mpsc::channel();
        let attempt = Attempt::new(&services, &refs, true, move |e| {
            let _ = tx.send(e);
        })
        .expect("attempt");
        let waiting = attempt.canceller();
        let runs = attempt.clone();
        let job = std::thread::spawn(move || runs.fetch_blocking(Use::Password(0)));
        for said in [ExtEvent::Started, ExtEvent::Queued("pass")] {
            assert_eq!(rx.recv_timeout(Duration::from_secs(10)), Ok(said));
        }
        if cancelled {
            drop(waiting);
        } else {
            store
                .update_settings(|s| {
                    s.extra.remove(bridge::SETTING_KEY);
                })
                .expect("settings");
            drop(turns);
        }
        let why = job.join().expect("join").expect("a reference");
        let why = why.map(|_| ()).expect_err("nothing was asked");
        let want = if cancelled { "cancelled" } else { "turned off" };
        assert!(why.contains(want), "{why}");
        assert!(matches!(rx.try_recv(), Ok(ExtEvent::Failed(..))));
    }
    assert_eq!(fake.count(), 0);
}

#[test]
fn the_question_counts_the_entries_and_names_the_key_file() {
    let fake = Fake::giving("x");
    let (services, store) = fixture(&fake);
    let mut b = Bookmark::ssh("box", "one.example", "tester");
    if let Session::Ssh(s) = &mut b.session {
        s.key_path = Some("/keys/web".into());
    }
    b.external_refs
        .insert(slots::PASSPHRASE.into(), "pass://key".into());
    let b = store.create_bookmark(b).expect("bookmark");
    let (_, ask) = prepared(&services, &b.id);
    assert_eq!(what_is_asked(&ask), "a key passphrase");
    let lines = question_lines(&ask);
    assert!(
        lines[1].text.starts_with("key file \"/keys/web\""),
        "{lines:?}"
    );

    let mut b = b;
    b.external_refs
        .insert(slots::PASSWORD.into(), "pass://box".into());
    let b = store.update_bookmark(&b).expect("update");
    let (_, ask) = prepared(&services, &b.id);
    assert_eq!(what_is_asked(&ask), "2 passwords and key passphrases");
    let pw: Vec<_> = ask
        .iter()
        .filter(|r| r.use_ == Use::Password(0))
        .cloned()
        .collect();
    assert_eq!(what_is_asked(&pw), "a password");
    assert_eq!(what_is_asked(&vec![pw[0].clone(); 3]), "3 passwords");
}

/// Kept as it is (sync and import bring such entries), but nothing asks about it or looks it up.
#[test]
fn a_reference_this_build_cannot_use_is_neither_asked_about_nor_looked_up() {
    let fake = Fake::giving("x");
    let (services, store) = fixture(&fake);
    let long = format!("pass://{}", "a".repeat(100_000));
    for (reference, why) in [
        (long.as_str(), "characters"),
        ("dashlane://x/y", "password manager"),
    ] {
        let mut b = Bookmark::ssh("box", "one.example", "tester");
        b.external_refs
            .insert(slots::PASSWORD.into(), reference.into());
        // As an import does: without the editor's check.
        let b = store.bulk_create(vec![b]).expect("bookmark").remove(0);
        let (refs, ask) = prepared(&services, &b.id);
        assert!(ask.is_empty(), "{why}");
        let attempt = Attempt::new(&services, &refs, true, |_| {}).expect("attempt");
        let said = attempt
            .fetch_blocking(Use::Password(0))
            .expect("a reference")
            .map(|_| ())
            .expect_err("unusable");
        assert!(said.contains(why) && said.len() < 300, "{said}");
    }
    assert_eq!(fake.count(), 0);
}
