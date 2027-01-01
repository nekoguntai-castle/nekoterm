//! Password manager entries in the editor. The vault server is a local thread; the store is in
//! memory, so nothing touches a real keychain or home folder.

use super::ref_form::{RefForm, field_id};
use super::ref_ui::{self, LookupState};
use super::*;
use crate::ext_secrets_bridge::{self as bridge, SETTING_KEY};
use crate::ext_secrets_dest::approval_targets;
use gpui::{TestAppContext, VisualTestContext};
use nekoterm_store::model::{InlineHost, JumpHost, Proxy};
use nekoterm_store::{ExternalProvider, ExternalSecretsSettings};
use std::io::{Read, Write};

const VALUE: &str = "sekrit-from-the-vault-9f2";

/// A Vault KV server on loopback that answers every request with one secret.
fn vault_server() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("addr"));
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { break };
            let mut req = Vec::new();
            let mut buf = [0u8; 512];
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                match s.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => req.extend_from_slice(&buf[..n]),
                }
            }
            let body = format!("{{\"data\":{{\"data\":{{\"password\":\"{VALUE}\"}}}}}}");
            let _ = write!(
                s,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    url
}

/// A store with an unlocked vault, HashiCorp Vault switched on and its token saved.
fn services(url: &str) -> Services {
    let store = nekoterm_store::Store::open_in_memory().expect("store");
    store
        .vault()
        .with_params(nekoterm_store::crypto::KdfParams::weak_for_tests())
        .init("correct horse battery")
        .expect("init");
    let mut s = ExternalSecretsSettings::default();
    s.hashicorp_vault.enabled = true;
    s.hashicorp_vault.url = url.into();
    let json = s.to_json().expect("json");
    store
        .update_settings(|app| {
            app.extra.insert(SETTING_KEY.into(), json.into());
        })
        .expect("settings");
    let svc = Services::new(store);
    let ss = svc.secret_store().expect("secrets");
    svc.store()
        .save_vault_token(
            &*ss,
            &nekoterm_store::VaultServer::new(url, "").expect("server"),
            &SecretString::new("test-token"),
        )
        .expect("token");
    svc
}

use crate::app::Services;

struct Host {
    editor: Entity<BookmarkEditor>,
    _sub: gpui::Subscription,
    toasts: Vec<String>,
}

impl gpui::Render for Host {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
        self.editor.clone()
    }
}

fn open<'a>(
    cx: &'a mut TestAppContext,
    svc: &Services,
    target: EditTarget,
) -> (Entity<Host>, &'a mut VisualTestContext) {
    let settings = std::sync::Arc::new(svc.store().settings().expect("settings"));
    cx.update(|app| {
        app.set_global(svc.clone());
        app.set_global(app::SettingsGlobal(settings));
    });
    let (host, cx) = cx.add_window_view(|window, cx| {
        let editor = cx.new(|cx| BookmarkEditor::new(target, window, cx));
        let sub = cx.subscribe(&editor, |this: &mut Host, _, req: &AppRequest, _| {
            if let AppRequest::Toast(_, text) = req {
                this.toasts.push(text.clone());
            }
        });
        Host {
            editor,
            _sub: sub,
            toasts: Vec::new(),
        }
    });
    cx.run_until_parked();
    (host, cx)
}

fn editor(host: &Entity<Host>, cx: &mut VisualTestContext) -> Entity<BookmarkEditor> {
    host.read_with(cx, |h, _| h.editor.clone())
}

fn edit(
    ed: &Entity<BookmarkEditor>,
    cx: &mut VisualTestContext,
    f: impl FnOnce(&mut BookmarkEditor, &mut Window, &mut Context<BookmarkEditor>),
) {
    cx.update(|window, app| ed.update(app, |e, cx| f(e, window, cx)));
    cx.run_until_parked();
}

fn save(ed: &Entity<BookmarkEditor>, cx: &mut VisualTestContext) {
    edit(ed, cx, |e, window, cx| e.try_save(window, cx));
}

const HOP: &str = "h1";

/// An SSH bookmark with a SOCKS proxy, a typed-in jump host and a reference in every slot.
fn full_bookmark(reference: &str) -> Bookmark {
    let mut b = Bookmark::ssh("web", "web.example.com", "deploy");
    if let Session::Ssh(s) = &mut b.session {
        s.key_path = Some("/keys/web".into());
        s.proxy = Some(Proxy::Socks5 {
            host: "proxy.example.com".into(),
            port: 1080,
            username: Some("p".into()),
        });
        s.jump_chain = vec![JumpHost::Inline(InlineHost {
            id: HOP.into(),
            host: "jump.example.com".into(),
            port: 22,
            username: "j".into(),
            auth_order: nekoterm_store::model::default_auth_order(),
            key_path: Some("/keys/jump".into()),
            use_agent: false,
            extra: Default::default(),
        })];
    }
    for slot in SLOTS {
        b.external_refs.insert(slot.into(), reference.into());
    }
    b
}

const SLOTS: [&str; 5] = [
    "password",
    "passphrase",
    "proxy.password",
    "hop.h1.password",
    "hop.h1.passphrase",
];

const REFERENCES: [(ExternalProvider, &str); 5] = [
    (ExternalProvider::OnePassword, "op://v/item/section/field"),
    (ExternalProvider::Bitwarden, "bw://item#field:name"),
    (ExternalProvider::KeePassXc, "keepassxc://group/entry#Notes"),
    (
        ExternalProvider::HashiCorpVault,
        "vault://secret/web#password",
    ),
    (ExternalProvider::UnixPass, "pass://folder/entry#login"),
];

fn approved(svc: &Services, b: &Bookmark, slot: &str) -> bool {
    approval_targets(b, None)
        .iter()
        .find(|t| t.slot == slot)
        .is_some_and(|t| bridge::is_approved(svc, &b.id, slot, &t.reference, &t.dest))
}

fn show_all(ed: &mut BookmarkEditor) {
    ed.folds.insert(Fold::Advanced);
    ed.folds.insert(Fold::Jumps);
}

#[test]
fn every_managers_reference_survives_the_form_in_every_slot() {
    for (_, reference) in REFERENCES {
        let b = full_bookmark(reference);
        let mut out = b.clone();
        FormModel::from_bookmark(&b).apply_to(&mut out);
        assert_eq!(out.external_refs, b.external_refs, "{reference}");
    }
}

#[test]
fn a_removed_jump_host_or_another_type_drops_its_references() {
    let b = full_bookmark("pass://a");
    let mut m = FormModel::from_bookmark(&b);
    m.jumps.clear();
    m.prune_refs();
    let mut out = b.clone();
    m.apply_to(&mut out);
    assert!(!out.external_refs.keys().any(|k| k.starts_with("hop.")));
    assert!(out.external_refs.contains_key("password"));
    let mut m = FormModel::from_bookmark(&b);
    m.set_kind(Kind::Telnet);
    m.prune_refs();
    let mut out = b.clone();
    m.apply_to(&mut out);
    assert_eq!(out.external_refs.keys().collect::<Vec<_>>(), ["password"]);
    // A proxy switched off is not written; switching back brings it back.
    let mut m = FormModel::from_bookmark(&b);
    m.proxy = form::ProxyChoice::None;
    let mut out = b.clone();
    m.apply_to(&mut out);
    assert!(!out.external_refs.contains_key("proxy.password"));
    m.proxy = form::ProxyChoice::Socks5;
    assert!(m.refs.contains_key("proxy.password"));
}

/// An entry in a slot the bookmark's type does not have (an older build changed the type or
/// removed the jump host) is not shown, does not make the form look edited, and stays as stored.
#[gpui::test]
fn a_title_change_keeps_entries_the_form_has_no_row_for(cx: &mut TestAppContext) {
    let svc = services("http://127.0.0.1:1");
    let store = svc.store();
    let mut made = Vec::new();
    for (mut b, extra) in [
        (Bookmark::vnc("v", "host"), "passphrase"),
        (Bookmark::ssh("s", "host", "u"), "proxy.password"),
        (Bookmark::ssh("h", "host", "u"), "hop.gone.password"),
    ] {
        b.external_refs.insert("password".into(), "pass://a".into());
        b.external_refs.insert(extra.into(), "pass://old".into());
        made.push((
            store.bulk_create(vec![b]).expect("bookmark").remove(0),
            extra,
        ));
    }
    for (b, extra) in made {
        let mut m = FormModel::from_bookmark(&b);
        if extra != "proxy.password" {
            assert!(!m.refs.contains_key(extra), "{extra}");
        }
        let before = m.clone();
        m.prune_refs();
        assert!(!m.differs_from(&before), "{extra}");
        let (host, cx) = open(cx, &svc, EditTarget::Existing(b.id.clone()));
        let ed = editor(&host, cx);
        edit(&ed, cx, |e, _, cx| {
            if let Some(f) = e.fields.get("title") {
                f.update(cx, |f, cx| f.set_text("renamed", cx));
            }
            e.on_changed(cx);
        });
        save(&ed, cx);
        let now = store.get_bookmark(&b.id).expect("read");
        assert_eq!(now.title, "renamed", "{extra}");
        assert_eq!(now.external_refs, b.external_refs, "{extra}");
    }
}

#[test]
fn a_change_of_the_references_elsewhere_is_named_in_words() {
    let opened = full_bookmark("pass://a");
    let mut mine = opened.clone();
    mine.external_refs
        .insert("password".into(), "pass://mine".into());
    let mut stored = opened.clone();
    stored
        .external_refs
        .insert("password".into(), "pass://theirs".into());
    let m = merge_bookmark(&opened, &opened, &mine, &stored, Pick::Ask).expect("merge");
    assert_eq!(m.conflicts, ["Password manager entries"]);
}

#[gpui::test]
fn save_approves_what_is_on_screen_and_closing_approves_nothing(cx: &mut TestAppContext) {
    let svc = services("http://127.0.0.1:1");
    let b = svc
        .store()
        .create_bookmark(full_bookmark("pass://a"))
        .expect("bookmark");
    let (host, cx) = open(cx, &svc, EditTarget::Existing(b.id.clone()));
    let ed = editor(&host, cx);
    assert!(SLOTS.iter().all(|s| !approved(&svc, &b, s)));
    edit(&ed, cx, |e, window, cx| e.request_close(window, cx));
    assert!(SLOTS.iter().all(|s| !approved(&svc, &b, s)));
    // Advanced is closed: the proxy and jump host rows are not on screen.
    save(&ed, cx);
    assert!(approved(&svc, &b, "password"));
    assert!(approved(&svc, &b, "passphrase"));
    assert!(!approved(&svc, &b, "proxy.password"));
    assert!(!approved(&svc, &b, "hop.h1.password"));
    edit(&ed, cx, |e, window, cx| {
        show_all(e);
        e.try_save(window, cx);
    });
    for slot in SLOTS {
        assert!(approved(&svc, &b, slot), "{slot}");
    }
}

#[gpui::test]
fn each_managers_fields_are_saved_as_a_reference_and_approved(cx: &mut TestAppContext) {
    let svc = services("http://127.0.0.1:1");
    let b = svc
        .store()
        .create_bookmark(Bookmark::ssh("web", "web.example.com", "deploy"))
        .expect("bookmark");
    for (provider, reference) in REFERENCES {
        // A save closes the editor: each manager gets its own.
        let (host, cx) = open(cx, &svc, EditTarget::Existing(b.id.clone()));
        let ed = editor(&host, cx);
        let wanted = RefForm::from_stored(reference);
        edit(&ed, cx, |e, window, cx| {
            e.set_ref("password", Some(RefForm::new(provider)), window, cx);
            // The choices (Bitwarden's kind of field) first, then the typed fields.
            if provider == ExternalProvider::Bitwarden {
                let mut r = RefForm::new(provider);
                r.set(1, &wanted.parts[1]);
                e.set_ref("password", Some(r), window, cx);
            }
            for (i, v) in wanted.parts.iter().enumerate() {
                if let Some(f) = e.fields.get(&field_id("password", i)) {
                    f.update(cx, |f, cx| f.set_text(v, cx));
                }
            }
            e.on_changed(cx);
        });
        save(&ed, cx);
        let now = svc.store().get_bookmark(&b.id).expect("read");
        assert_eq!(
            now.external_refs.get("password").map(String::as_str),
            Some(reference)
        );
        assert!(approved(&svc, &now, "password"), "{reference}");
    }
}

#[gpui::test]
fn a_destination_changed_underneath_is_saved_but_not_approved(cx: &mut TestAppContext) {
    let svc = services("http://127.0.0.1:1");
    let mut b = Bookmark::ssh("web", "web.example.com", "deploy");
    b.external_refs.insert("password".into(), "pass://a".into());
    let b = svc.store().create_bookmark(b).expect("bookmark");
    let (host, cx) = open(cx, &svc, EditTarget::Existing(b.id.clone()));
    let ed = editor(&host, cx);
    // A sync moves the host while the editor is open.
    svc.store()
        .bulk_update(std::slice::from_ref(&b.id), |b| {
            if let Session::Ssh(s) = &mut b.session {
                s.host = "elsewhere.example.com".into();
            }
        })
        .expect("retarget");
    save(&ed, cx);
    let now = svc.store().get_bookmark(&b.id).expect("read");
    assert!(
        approval_targets(&now, None)[0]
            .dest
            .contains("elsewhere.example.com")
    );
    assert!(!approved(&svc, &now, "password"));
}

#[gpui::test]
fn a_reference_changed_underneath_is_not_approved(cx: &mut TestAppContext) {
    let svc = services("http://127.0.0.1:1");
    let mut b = Bookmark::ssh("web", "web.example.com", "deploy");
    b.external_refs.insert("password".into(), "pass://a".into());
    let b = svc.store().create_bookmark(b).expect("bookmark");
    let (host, cx) = open(cx, &svc, EditTarget::Existing(b.id.clone()));
    let ed = editor(&host, cx);
    svc.store()
        .bulk_update(std::slice::from_ref(&b.id), |b| {
            b.external_refs
                .insert("password".into(), "pass://planted".into());
        })
        .expect("change");
    save(&ed, cx);
    let now = svc.store().get_bookmark(&b.id).expect("read");
    assert_eq!(now.external_refs["password"], "pass://planted");
    assert!(!approved(&svc, &now, "password"));
}

#[test]
fn a_duplicate_and_a_bulk_edit_carry_no_approval() {
    let svc = services("http://127.0.0.1:1");
    let mut b = Bookmark::ssh("web", "web.example.com", "deploy");
    b.external_refs.insert("password".into(), "pass://a".into());
    let b = svc.store().create_bookmark(b).expect("bookmark");
    assert!(ref_ui::approve_shown(&b, &b, &["password".into()], &|t| {
        bridge::approve(&svc, &b.id, &t.slot, &t.reference, &t.dest).is_ok()
    }));
    assert!(approved(&svc, &b, "password"));
    let mut copy = b.clone();
    copy.id = nekoterm_store::util::new_id();
    let copy = svc.store().create_bookmark(copy).expect("duplicate");
    assert_eq!(copy.external_refs, b.external_refs);
    assert!(!approved(&svc, &copy, "password"));
    svc.store()
        .bulk_update(std::slice::from_ref(&b.id), |b| {
            if let Session::Ssh(s) = &mut b.session {
                s.username = "root".into();
            }
        })
        .expect("bulk");
    let now = svc.store().get_bookmark(&b.id).expect("read");
    assert!(!approved(&svc, &now, "password"));
}

#[test]
fn an_approval_that_cannot_be_written_is_reported_and_the_rest_are_tried() {
    let mut b = full_bookmark("pass://a");
    b.id = "x".into();
    let tried = std::cell::Cell::new(0);
    let shown: Vec<String> = SLOTS.iter().map(|s| s.to_string()).collect();
    assert!(!ref_ui::approve_shown(&b, &b, &shown, &|_| {
        tried.set(tried.get() + 1);
        false
    }));
    assert_eq!(tried.get(), SLOTS.len());
}

#[gpui::test]
fn test_lookup_says_found_and_never_holds_the_value(cx: &mut TestAppContext) {
    let svc = services(&vault_server());
    let mut b = Bookmark::ssh("web", "web.example.com", "deploy");
    b.external_refs
        .insert("password".into(), "vault://secret/web#password".into());
    let b = svc.store().create_bookmark(b).expect("bookmark");
    let (host, cx) = open(cx, &svc, EditTarget::Existing(b.id.clone()));
    let ed = editor(&host, cx);
    edit(&ed, cx, |e, window, cx| {
        e.test_lookup("password", window, cx)
    });
    ed.read_with(cx, |e, cx| {
        let t = e.lookups.get("password").expect("test");
        assert_eq!(t.state, LookupState::Found);
        assert!(
            e.fields
                .values()
                .all(|f| !f.read(cx).text().contains(VALUE))
        );
        assert!(!e.password.read(cx).text().contains(VALUE));
        assert!(e.save_error.is_none());
    });
    host.read_with(cx, |h, _| {
        assert!(h.toasts.iter().all(|t| !t.contains(VALUE)))
    });
    // Testing approves nothing.
    assert!(!approved(&svc, &b, "password"));
}

#[gpui::test]
fn test_lookup_of_a_manager_that_is_off_says_so(cx: &mut TestAppContext) {
    let svc = services("http://127.0.0.1:1");
    let mut b = Bookmark::ssh("web", "web.example.com", "deploy");
    b.external_refs.insert("password".into(), "pass://a".into());
    let b = svc.store().create_bookmark(b).expect("bookmark");
    let (host, cx) = open(cx, &svc, EditTarget::Existing(b.id.clone()));
    let ed = editor(&host, cx);
    edit(&ed, cx, |e, window, cx| {
        e.test_lookup("password", window, cx)
    });
    ed.read_with(cx, |e, _| {
        assert_eq!(
            e.lookups.get("password").map(|t| t.state.clone()),
            Some(LookupState::Failed(
                "pass is turned off on this computer".into()
            ))
        );
    });
}

#[gpui::test]
fn a_saved_password_stays_until_its_removal_is_chosen(cx: &mut TestAppContext) {
    let svc = services("http://127.0.0.1:1");
    let b = svc
        .store()
        .create_bookmark(Bookmark::ssh("web", "web.example.com", "deploy"))
        .expect("bookmark");
    let key = SecretKey::password(&b.id);
    let ss = svc.secret_store().expect("secrets");
    svc.store()
        .save_secret(&*ss, &key, &SecretString::new("saved"), None)
        .expect("save");
    let (host, cx) = open(cx, &svc, EditTarget::Existing(b.id.clone()));
    let ed = editor(&host, cx);
    edit(&ed, cx, |e, window, cx| {
        e.password.update(cx, |f, cx| f.set_text("typed", cx));
        let mut r = RefForm::new(ExternalProvider::UnixPass);
        r.set(0, "web");
        e.set_ref("password", Some(r), window, cx);
    });
    ed.read_with(cx, |e, cx| {
        assert!(
            e.password.read(cx).text().is_empty(),
            "typed text is cleared"
        );
        assert_eq!(e.status.password, Saved::Yes);
        assert!(!e.remove_password);
    });
    save(&ed, cx);
    assert!(ss.get(&key).expect("get").is_some(), "not silently deleted");
    edit(&ed, cx, |e, window, cx| {
        e.remove_password = true;
        e.try_save(window, cx);
    });
    assert!(ss.get(&key).expect("get").is_none());
}

#[gpui::test]
fn a_saved_jump_host_password_can_be_removed(cx: &mut TestAppContext) {
    let svc = services("http://127.0.0.1:1");
    let mut b = full_bookmark("pass://a");
    b.external_refs.clear();
    let b = svc.store().create_bookmark(b).expect("bookmark");
    let key = SecretKey::new(&b.id, slots::hop_password(HOP));
    let ss = svc.secret_store().expect("secrets");
    svc.store()
        .save_secret(&*ss, &key, &SecretString::new("saved"), None)
        .expect("save");
    let (host, cx) = open(cx, &svc, EditTarget::Existing(b.id.clone()));
    let ed = editor(&host, cx);
    ed.read_with(cx, |e, _| {
        assert_eq!(e.status.password, Saved::No, "the others are read");
        assert!(e.status.hops.is_empty(), "not read while nobody sees them");
    });
    edit(&ed, cx, |e, _, cx| {
        show_all(e);
        cx.notify();
    });
    ed.read_with(cx, |e, _| {
        assert_eq!(e.status.hops.get("hop.h1.password"), Some(&Saved::Yes));
    });
    edit(&ed, cx, |e, window, cx| {
        show_all(e);
        let mut r = RefForm::new(ExternalProvider::UnixPass);
        r.set(0, "jump");
        e.set_ref("hop.h1.password", Some(r), window, cx);
        e.remove_hops.insert("hop.h1.password".into());
        e.try_save(window, cx);
    });
    assert!(ss.get(&key).expect("get").is_none());
}

#[gpui::test]
fn test_connection_stops_on_an_unseen_entry_and_shows_it(cx: &mut TestAppContext) {
    let svc = services("http://127.0.0.1:1");
    let b = svc
        .store()
        .create_bookmark(full_bookmark("pass://a"))
        .expect("bookmark");
    let (host, cx) = open(cx, &svc, EditTarget::Existing(b.id.clone()));
    let ed = editor(&host, cx);
    edit(&ed, cx, |e, window, cx| e.run_test(window, cx));
    ed.read_with(cx, |e, _| {
        assert!(matches!(&e.test, TestState::Failed(w) if w.contains("under Advanced")));
        assert!(e.folds.contains(&Fold::Jumps));
    });
}

#[gpui::test]
fn test_connection_does_not_fall_back_when_the_lookup_fails(cx: &mut TestAppContext) {
    let svc = services("http://127.0.0.1:1");
    let mut b = Bookmark::ssh("web", "web.example.com", "deploy");
    b.external_refs.insert("password".into(), "pass://a".into());
    let b = svc.store().create_bookmark(b).expect("bookmark");
    let (host, cx) = open(cx, &svc, EditTarget::Existing(b.id.clone()));
    let ed = editor(&host, cx);
    edit(&ed, cx, |e, window, cx| e.run_test(window, cx));
    ed.read_with(cx, |e, _| {
        assert!(
            matches!(&e.test, TestState::Failed(w) if w.contains("password: pass is turned off")),
            "the test was not stopped"
        );
    });
    assert!(!approved(&svc, &b, "password"));
}

fn plan_of(b: &Bookmark, all: &HashMap<String, Bookmark>) -> crate::connect::ConnectPlan {
    plan_from_bookmark(b, &|id| all.get(id).cloned(), &PlanDefaults::default()).expect("plan")
}

#[test]
fn a_test_takes_the_managers_value_in_place_of_the_saved_one() {
    let svc = services(&vault_server());
    let mut b = Bookmark::ssh("web", "web.example.com", "deploy");
    b.external_refs
        .insert("password".into(), "vault://secret/web#password".into());
    let all = HashMap::new();
    let plan = plan_of(&b, &all);
    let cancel = nekoterm_core::ext_secrets::Cancel::new();
    let Ok(external) = ref_ui::external_for_test(&svc, &b, &all, &plan, &cancel) else {
        panic!("the lookup failed");
    };
    let mut saved = SavedSecrets::none();
    saved
        .typed_mut()
        .passwords
        .insert(0, Secret::new("saved-in-nekoterm"));
    let token = svc.store().lock_token();
    let saved = external.apply(saved, &plan, svc.store(), token);
    assert_eq!(
        saved.password(0).map(|s| s.expose().to_string()),
        Some(VALUE.into())
    );
    // A lock of the vault drops the looked-up value with the rest.
    svc.store().vault().lock();
    assert!(saved.password(0).is_none());
}

#[test]
fn a_saved_jump_hosts_entry_needs_its_own_approval() {
    let svc = services(&vault_server());
    let mut jump = Bookmark::ssh("jump", "jump.example.com", "j");
    jump.external_refs
        .insert("password".into(), "vault://secret/web#password".into());
    let jump = svc.store().create_bookmark(jump).expect("jump");
    let mut b = Bookmark::ssh("web", "web.example.com", "deploy");
    if let Session::Ssh(s) = &mut b.session {
        s.jump_chain = vec![JumpHost::Bookmark {
            bookmark_id: jump.id.clone(),
        }];
    }
    let all = HashMap::from([(jump.id.clone(), jump.clone())]);
    let plan = plan_of(&b, &all);
    let cancel = nekoterm_core::ext_secrets::Cancel::new();
    let Err(refused) = ref_ui::external_for_test(&svc, &b, &all, &plan, &cancel) else {
        panic!("used without approval");
    };
    assert!(refused.why.contains("not approved"), "{}", refused.why);
    assert!(ref_ui::approve_shown(
        &jump,
        &jump,
        &["password".into()],
        &|t| { bridge::approve(&svc, &jump.id, &t.slot, &t.reference, &t.dest).is_ok() }
    ));
    assert!(ref_ui::external_for_test(&svc, &b, &all, &plan, &cancel).is_ok());
}

/// Telnet, RDP and VNC have no "Test connection"; "Test lookup" asks for the entry on screen.
#[cfg(not(windows))]
#[gpui::test]
fn telnet_and_remote_desktop_bookmarks_can_test_their_lookup(cx: &mut TestAppContext) {
    use nekoterm_store::model::{RdpSession, TelnetSession, VncSession};
    let login = serde_json::from_value(serde_json::json!({"username": "u"})).expect("login");
    let sessions = [
        Session::Telnet(TelnetSession {
            host: "one.example".into(),
            login: Some(login),
            ..Default::default()
        }),
        Session::Rdp(RdpSession {
            host: "one.example".into(),
            ..Default::default()
        }),
        Session::Vnc(VncSession {
            host: "one.example".into(),
            ..Default::default()
        }),
    ];
    for session in sessions {
        let fake = crate::ext_connect::tests::Fake::giving("value");
        let svc = services("http://127.0.0.1:1").with_ext_lookup(fake.clone());
        let mut b = Bookmark::new("box", session);
        b.external_refs.insert("password".into(), "pass://a".into());
        let b = svc.store().create_bookmark(b).expect("bookmark");
        let (host, cx) = open(cx, &svc, EditTarget::Existing(b.id.clone()));
        let ed = editor(&host, cx);
        edit(&ed, cx, |e, window, cx| {
            assert_eq!(e.shown_ref_slots(), ["password"]);
            e.run_test(window, cx);
            assert!(matches!(e.test, super::TestState::Idle));
            e.test_lookup("password", window, cx);
        });
        ed.read_with(cx, |e, _| {
            let l = e.lookups.get("password").expect("a result");
            assert_eq!(l.state, LookupState::Found);
        });
        assert_eq!(*fake.asked.lock().expect("asked"), ["pass://a"]);
        assert!(!approved(&svc, &b, "password"), "a test approves nothing");
    }
}
