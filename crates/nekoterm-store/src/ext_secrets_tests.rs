use std::collections::BTreeMap;

use serde_json::json;

use super::*;
use crate::crypto::KdfParams;
use crate::exchange::{ExportOptions, ImportOptions, MergeStrategy};
use crate::model::{InlineHost, JumpHost, Risk};
use crate::secrets::{SecretStore, SecretString};

const GOOD: &[&str] = &[
    "op://Private/server/password",
    "op://My Vault/web server/admin section/pass word",
    "op://v/item #1/field",
    "op://v/100%25/f",
    "bw://0f8b3c9e-1111-2222-3333-444455556666",
    "bw://My Server#notes",
    "bw://item#field:root password",
    "bw://item#field:a#b",
    "keepassxc://Servers/web 1",
    "keepassxc://entry#UserName",
    "keepassxc://a/b#Password2",
    "vault://secret/team/web#password",
    "vault://kv/a%2Fb#f",
    "pass://servers/web",
    "pass://servers/web#Login name",
    "pass://host:22",
];

fn refused() -> Vec<(String, RefError)> {
    use RefError::*;
    let long = format!("pass://{}", "a".repeat(MAX_REF_CHARS - 6));
    [
        ("", Empty),
        ("plain", UnknownScheme),
        ("OP://v/i/f", UnknownScheme),
        ("op:v/i/f", UnknownScheme),
        ("ssh://host", UnknownScheme),
        ("op://v/i", OnePasswordShape),
        ("op://v/i/s/f/x", OnePasswordShape),
        ("op://v/i/f?attribute=otp", Query),
        ("op://-v/i/f", LeadingDash),
        ("op://v/--account/f", LeadingDash),
        ("op://v//f", EmptyPart),
        ("op://v/../f", DotPart),
        ("op://v/i/ f", OuterSpace),
        ("bw://", EmptyPart),
        ("bw://-x", LeadingDash),
        ("bw://a/b", BitwardenShape),
        ("bw://a#username", BitwardenShape),
        ("bw://a#field:", EmptyPart),
        ("bw://a#field:-x", LeadingDash),
        ("keepassxc:///abs", EmptyPart),
        ("keepassxc://a/-k", LeadingDash),
        ("keepassxc://a#-a", LeadingDash),
        ("keepassxc://a#", EmptyPart),
        ("keepassxc://a/./b", DotPart),
        ("vault://sys/mounts#x", VaultMount),
        ("vault://SYS/x#y", VaultMount),
        ("vault://auth/token/lookup-self#x", VaultMount),
        ("vault://cubbyhole/a#x", VaultMount),
        ("vault://identity/a#x", VaultMount),
        ("vault://secret/a", VaultShape),
        ("vault://secret#x", VaultShape),
        ("vault://secret/../sys/x#y", DotPart),
        ("vault://secret/a b#x", Space),
        ("vault://secret/a#x y", Space),
        ("pass://../../etc/passwd", DotPart),
        ("pass:///etc/passwd", EmptyPart),
        ("pass://a/", EmptyPart),
        ("pass://-c", LeadingDash),
        ("pass://a\\..\\b", PassPath),
        ("pass://C:/x", PassPath),
        ("pass://a#b:c", PassField),
        ("pass://a\nb", HiddenCharacter),
        ("pass://a\0b", HiddenCharacter),
        ("pass://a\u{1b}[2Jb", HiddenCharacter),
        ("pass://a\u{202e}b", HiddenCharacter),
        ("op://v/i\u{200b}/f", HiddenCharacter),
        ("bw://a\u{a0}b", HiddenCharacter),
        ("keepassxc://a\u{3164}", HiddenCharacter),
    ]
    .into_iter()
    .map(|(s, e)| (s.to_string(), e))
    .chain([(long, TooLong)])
    .collect()
}

#[test]
fn accepted_references_round_trip_through_their_canonical_form() {
    for s in GOOD {
        let r = ExternalRef::parse(s).unwrap_or_else(|e| panic!("{s}: {e}"));
        assert_eq!(&r.to_string(), s);
        assert_eq!(ExternalRef::parse(&r.to_string()), Ok(r));
    }
    for (long, short) in [
        ("bw://item#password", "bw://item"),
        ("keepassxc://e#Password", "keepassxc://e"),
    ] {
        let r = ExternalRef::parse(long).unwrap();
        assert_eq!(r.to_string(), short);
        assert_eq!(ExternalRef::parse(short), Ok(r));
    }
    // Exactly the longest.
    let s = format!("pass://{}", "é".repeat(MAX_REF_CHARS - 7));
    assert!(ExternalRef::parse(&s).is_ok());
}

#[test]
fn typed_fields_are_split_out() {
    assert_eq!(
        ExternalRef::parse("op://v/i/s/f"),
        Ok(ExternalRef::OnePassword {
            vault: "v".into(),
            item: "i".into(),
            section: Some("s".into()),
            field: "f".into()
        })
    );
    assert_eq!(
        ExternalRef::parse("vault://kv/a/b#f"),
        Ok(ExternalRef::HashiCorpVault {
            mount: "kv".into(),
            path: "a/b".into(),
            field: "f".into()
        })
    );
    assert_eq!(
        ExternalRef::parse("keepassxc://a/b").map(|r| r.provider()),
        Ok(ExternalProvider::KeePassXc)
    );
}

#[test]
fn hostile_references_are_refused_without_repeating_them() {
    for (s, why) in refused() {
        assert_eq!(ExternalRef::parse(&s), Err(why), "{s:?}");
        if s.len() > 8 {
            assert!(!why.to_string().contains(&s), "{s:?}");
        }
    }
}

fn hop(id: &str) -> JumpHost {
    JumpHost::Inline(InlineHost {
        id: id.into(),
        host: "jump".into(),
        port: 22,
        username: String::new(),
        auth_order: vec![],
        key_path: None,
        use_agent: true,
        extra: Default::default(),
    })
}

fn ssh_with_refs(slots: &[&str]) -> Bookmark {
    let mut b = Bookmark::ssh("t", "host", "user");
    if let Session::Ssh(s) = &mut b.session {
        s.jump_chain = vec![hop("h1"), hop("h2")];
    }
    for s in slots {
        b.external_refs
            .insert((*s).into(), "pass://servers/web".into());
    }
    b
}

fn slot_names(b: &Bookmark) -> Vec<&str> {
    b.external_refs.keys().map(String::as_str).collect()
}

#[test]
fn an_old_bookmark_keeps_its_exact_json() {
    let b = Bookmark::ssh("t", "host", "user");
    let old = serde_json::to_string(&b).unwrap();
    assert!(!old.contains("external_refs"));
    let back: Bookmark = serde_json::from_str(&old).unwrap();
    assert!(back.external_refs.is_empty() && back.extra.is_empty());
    assert_eq!(serde_json::to_string(&back).unwrap(), old);
    assert!(!back.risks().contains(&Risk::ExternalSecretRef));
}

#[test]
fn the_field_is_read_back_and_named_as_a_risk() {
    let b = ssh_with_refs(&["password"]);
    let back: Bookmark = serde_json::from_str(&serde_json::to_string(&b).unwrap()).unwrap();
    assert_eq!(back.external_refs, b.external_refs);
    assert!(back.extra.is_empty());
    assert_eq!(back.risks(), vec![Risk::ExternalSecretRef]);
}

#[test]
fn only_slots_the_session_has_are_accepted() {
    let s = Store::open_in_memory().unwrap();
    let all = [
        "password",
        "passphrase",
        "proxy.password",
        "hop.h1.password",
        "hop.h2.passphrase",
    ];
    s.create_bookmark(ssh_with_refs(&all)).unwrap();
    for bad in ["notes", "hop.h1.other", "hop.", ""] {
        assert!(s.create_bookmark(ssh_with_refs(&[bad])).is_err(), "{bad:?}");
    }
    let mut vnc = Bookmark::vnc("v", "host");
    vnc.external_refs
        .insert("password".into(), "pass://a".into());
    s.create_bookmark(vnc.clone()).unwrap();
    vnc.external_refs
        .insert("passphrase".into(), "pass://a".into());
    assert!(s.create_bookmark(vnc).is_err());
    let mut local = Bookmark::new("l", Session::Local(Default::default()));
    local
        .external_refs
        .insert("password".into(), "pass://a".into());
    assert!(s.create_bookmark(local).is_err());

    let mut bad = Bookmark::ssh("t", "host", "user");
    bad.external_refs
        .insert("password".into(), "pass://../secret-looking".into());
    let e = s.create_bookmark(bad).unwrap_err().to_string();
    assert!(e.contains("external password reference"), "{e}");
    assert!(!e.contains("secret-looking"), "{e}");
}

#[test]
fn removed_hops_lose_their_entries_on_every_write() {
    let s = Store::open_in_memory().unwrap();
    let made = s
        .create_bookmark(ssh_with_refs(&["hop.gone.password", "hop.h1.password"]))
        .unwrap();
    assert_eq!(slot_names(&made), ["hop.h1.password"]);
    let mut b = s.get_bookmark(&made.id).unwrap();
    assert_eq!(b, made);
    b.external_refs.insert("password".into(), "pass://a".into());
    if let Session::Ssh(x) = &mut b.session {
        x.jump_chain.retain(|j| *j != hop("h1"));
    }
    let updated = s.update_bookmark(&b).unwrap();
    assert_eq!(slot_names(&updated), ["password"]);
    assert_eq!(slot_names(&s.get_bookmark(&made.id).unwrap()), ["password"]);
}

/// Writes that are not an edit of the references keep what this build cannot use.
#[test]
fn copies_and_other_writes_keep_references_this_build_cannot_use() {
    let s = Store::open_in_memory().unwrap();
    let mut b = ssh_with_refs(&["hop.gone.passphrase", "notes"]);
    b.external_refs
        .insert("password".into(), "newer://x".into());
    let want = b.external_refs.clone();
    let made = s.bulk_create(vec![b]).unwrap().remove(0);
    let refs = |id: &str| s.get_bookmark(id).unwrap().external_refs;
    assert_eq!(refs(&made.id), want);

    s.touch_bookmark(&made.id).unwrap();
    s.reorder_bookmarks(None, std::slice::from_ref(&made.id))
        .unwrap();
    s.bulk_move(std::slice::from_ref(&made.id), None).unwrap();
    s.bulk_update(std::slice::from_ref(&made.id), |b| b.tags.push("t".into()))
        .unwrap();
    assert_eq!(refs(&made.id), want);

    let copy = s.duplicate_bookmark(&made.id, "copy").unwrap();
    assert_ne!(copy.id, made.id);
    assert_eq!(copy.title, "copy");
    assert_eq!((refs(&copy.id), refs(&made.id)), (want.clone(), want));
    // A changed or added one is checked.
    for slot in ["notes", "hop.gone.passphrase"] {
        let r = s.bulk_update(std::slice::from_ref(&made.id), |b| {
            b.external_refs.insert(slot.into(), "pass://new".into());
        });
        assert!(r.is_err(), "{slot}");
    }
}

/// The host was retyped, the references were not touched.
#[test]
fn a_change_of_the_session_type_keeps_what_was_stored() {
    let s = Store::open_in_memory().unwrap();
    let b = s
        .create_bookmark(ssh_with_refs(&["password", "passphrase"]))
        .unwrap();
    let mut t = Bookmark::vnc("v", "host");
    t.id = b.id.clone();
    t.external_refs = b.external_refs.clone();
    assert_eq!(
        slot_names(&s.update_bookmark(&t).unwrap()),
        ["passphrase", "password"]
    );
    t.external_refs
        .insert("passphrase".into(), "pass://other".into());
    assert!(s.update_bookmark(&t).is_err());
}

#[test]
fn a_stored_reference_this_build_cannot_read_does_not_block_other_writes() {
    let s = Store::open_in_memory().unwrap();
    let b = s.create_bookmark(ssh_with_refs(&["password"])).unwrap();
    s.with_conn(|c| {
        c.execute(
            "UPDATE bookmarks SET data = json_set(data, '$.external_refs', json('[[\"password\",\"newer://x\"]]')) WHERE id = ?1",
            [&b.id],
        )?;
        Ok(())
    })
    .unwrap();
    s.touch_bookmark(&b.id).unwrap();
    let mut got = s.get_bookmark(&b.id).unwrap();
    got.title = "renamed".into();
    s.update_bookmark(&got).unwrap();
    got.external_refs
        .insert("password".into(), "newer://y".into());
    assert!(s.update_bookmark(&got).is_err());
}

fn approvals(s: &Store) -> i64 {
    s.with_conn(|c| {
        Ok(
            c.query_row("SELECT COUNT(*) FROM ext_secret_approvals", [], |r| {
                r.get(0)
            })?,
        )
    })
    .unwrap()
}

#[test]
fn approvals_are_set_replaced_and_deleted() {
    let s = Store::open_in_memory().unwrap();
    let b = s
        .create_bookmark(ssh_with_refs(&["password", "passphrase"]))
        .unwrap();
    assert_eq!(s.ext_secret_approval(&b.id, "password").unwrap(), None);
    s.set_ext_secret_approval(&b.id, "password", "tag-1")
        .unwrap();
    s.set_ext_secret_approval(&b.id, "password", "tag-2")
        .unwrap();
    s.set_ext_secret_approval(&b.id, "passphrase", "tag-3")
        .unwrap();
    assert_eq!(
        s.ext_secret_approval(&b.id, "password").unwrap().as_deref(),
        Some("tag-2")
    );
    assert_eq!(approvals(&s), 2);
    assert!(s.delete_ext_secret_approval(&b.id, "password").unwrap());
    assert!(!s.delete_ext_secret_approval(&b.id, "password").unwrap());
    assert_eq!(s.delete_ext_secret_approvals(&b.id).unwrap(), 1);
    assert!(s
        .set_ext_secret_approval(&b.id, "proxy.password", "t")
        .is_err());
    assert!(s
        .set_ext_secret_approval("no-such", "password", "t")
        .is_err());
    assert!(s.set_ext_secret_approval(&b.id, "password", "").is_err());
    assert_eq!(approvals(&s), 0);
}

#[test]
fn approvals_go_with_the_reference_and_with_the_bookmark() {
    let s = Store::open_in_memory().unwrap();
    let approve = |slots: &[&str]| {
        let b = s.create_bookmark(ssh_with_refs(slots)).unwrap();
        for slot in slots {
            s.set_ext_secret_approval(&b.id, slot, "t").unwrap();
        }
        b
    };
    let mut b = approve(&["password", "passphrase"]);
    s.touch_bookmark(&b.id).unwrap();
    assert_eq!(approvals(&s), 2);
    b.external_refs.remove("passphrase");
    s.update_bookmark(&b).unwrap();
    assert_eq!(approvals(&s), 1);
    s.bulk_update(std::slice::from_ref(&b.id), |b| b.external_refs.clear())
        .unwrap();
    assert_eq!(approvals(&s), 0);

    let mut hopped = approve(&["hop.h1.password"]);
    if let Session::Ssh(x) = &mut hopped.session {
        x.jump_chain.clear();
    }
    s.update_bookmark(&hopped).unwrap();
    assert_eq!(approvals(&s), 0);

    let one = approve(&["password"]);
    let two = approve(&["password"]);
    s.delete_bookmark(&one.id).unwrap();
    assert_eq!(approvals(&s), 1);
    s.bulk_delete(std::slice::from_ref(&two.id)).unwrap();
    assert_eq!(approvals(&s), 0);

    let g = s.create_group("g", None).unwrap();
    let mut in_group = ssh_with_refs(&["password"]);
    in_group.group_id = Some(g.id.clone());
    let in_group = s.create_bookmark(in_group).unwrap();
    s.set_ext_secret_approval(&in_group.id, "password", "t")
        .unwrap();
    s.delete_group(&g.id, crate::model::DeleteMode::DeleteChildren)
        .unwrap();
    assert_eq!(approvals(&s), 0);
}

#[test]
fn export_and_import_carry_references_and_never_approvals_or_settings() {
    let a = Store::open_in_memory().unwrap();
    let b = a.create_bookmark(ssh_with_refs(&["password"])).unwrap();
    a.set_ext_secret_approval(&b.id, "password", "APPROVAL-TAG")
        .unwrap();
    a.update_settings(|c| {
        c.extra.insert(
            "ui.ext_secrets".into(),
            json!(r#"{"keepassxc":{"database":"/home/x/MACHINE.kdbx"}}"#),
        );
    })
    .unwrap();
    let text = a.export_json(&ExportOptions::default()).unwrap();
    assert!(text.contains("pass://servers/web"));
    for never in [
        "APPROVAL-TAG",
        "ext_secret_approvals",
        "MACHINE",
        "ui.ext_secrets",
    ] {
        assert!(!text.contains(never), "{never}");
    }
    let c = Store::open_in_memory().unwrap();
    let report = c.import_json(&text, &ImportOptions::default()).unwrap();
    assert!(report
        .risky
        .iter()
        .any(|r| r.what == Risk::ExternalSecretRef));
    assert_eq!(
        c.get_bookmark(&b.id).unwrap().external_refs,
        b.external_refs
    );
    assert_eq!(c.ext_secret_approval(&b.id, "password").unwrap(), None);

    // One over the length limit is taken in as it is, like any this build cannot use.
    let long = format!("pass://{}", "a".repeat(100_000));
    let mut doc: serde_json::Value = serde_json::from_str(&text).unwrap();
    doc["bookmarks"][0]["external_refs"] = json!([["password", long]]);
    let d = Store::open_in_memory().unwrap();
    d.import_json(&doc.to_string(), &ImportOptions::default())
        .unwrap();
    assert_eq!(
        d.get_bookmark(&b.id).unwrap().external_refs["password"],
        long
    );

    // Overwriting with a document that no longer has the reference drops the approval.
    let mut doc: serde_json::Value = serde_json::from_str(&text).unwrap();
    doc["bookmarks"][0]
        .as_object_mut()
        .unwrap()
        .remove("external_refs");
    let opts = ImportOptions {
        strategy: MergeStrategy::Overwrite,
        ..Default::default()
    };
    a.import_json(&doc.to_string(), &opts).unwrap();
    assert!(a.get_bookmark(&b.id).unwrap().external_refs.is_empty());
    assert_eq!(approvals(&a), 0);
}

#[test]
fn settings_are_off_by_default_and_keep_unknown_keys() {
    let d = ExternalSecretsSettings::parse("{}").unwrap();
    assert_eq!(d, ExternalSecretsSettings::default());
    assert!(ExternalProvider::ALL.iter().all(|p| !d.is_enabled(*p)));
    assert_eq!(d.hashicorp_vault.kv_version, 2);
    assert!(!d.bitwarden.allow_env_session && !d.hashicorp_vault.allow_env_token);

    let text = r#"{"future":1,"pass":{"enabled":true,"later":[2]},"hashicorp_vault":{"url":"https://vault.example:8200","kv_version":1}}"#;
    let s = ExternalSecretsSettings::parse(text).unwrap();
    assert!(s.is_enabled(ExternalProvider::UnixPass));
    assert_eq!(s.hashicorp_vault.kv_version, 1);
    let back: serde_json::Value = serde_json::from_str(&s.to_json().unwrap()).unwrap();
    assert_eq!(back["future"], 1);
    assert_eq!(back["pass"]["later"], json!([2]));
}

#[test]
fn bad_settings_are_refused_and_read_as_everything_off() {
    let info = crate::settings_registry::find("ui.ext_secrets").unwrap();
    assert!(!info.portable && info.secret_adjacent);
    assert!(info.check_value(&json!("{}")));
    for ok in [
        "http://127.0.0.1:8200",
        "http://localhost:8200",
        "http://[::1]:8200",
        "https://vault.example/base",
    ] {
        let j = json!({"hashicorp_vault": {"url": ok}}).to_string();
        assert!(info.check_value(&json!(j)), "{ok}");
    }
    let mut bad: Vec<String> = [
        "",
        "not json",
        "[]",
        "{",
        r#"{"pass":{"enabled":"yes"}}"#,
        r#"{"pass":3}"#,
        r#"{"hashicorp_vault":{"kv_version":3}}"#,
        r#"{"onepassword":{"account":"--config"}}"#,
        r#"{"hashicorp_vault":{"namespace":"a\r\nX-Other: 1"}}"#,
        r#"{"keepassxc":{"database":"a\u0000b"}}"#,
    ]
    .map(String::from)
    .to_vec();
    for url in [
        "http://vault.example",
        "ftp://vault.example",
        "vault.example",
        "https://user:pw@vault.example",
        "https://vault.example?x=1",
        "https://vault.example#x",
    ] {
        bad.push(json!({"hashicorp_vault": {"enabled": true, "url": url}}).to_string());
    }
    for j in bad {
        let e = ExternalSecretsSettings::parse(&j).expect_err(&j);
        assert!(!e.to_string().contains("vault.example"));
        assert!(!info.check_value(&json!(j)), "{j}");
        let mut a = AppSettings::default();
        a.extra.insert("ui.ext_secrets".into(), json!(j));
        assert_eq!(
            ExternalSecretsSettings::from_settings(&a),
            ExternalSecretsSettings::default()
        );
    }
}

#[test]
fn tokens_are_hidden_leased_and_wiped_by_a_lock() {
    let s = Store::open_in_memory().unwrap();
    let v = s.vault().with_params(KdfParams::weak_for_tests());
    v.init("pw").unwrap();
    assert!(crate::binding::is_meta_owner("meta:ext_secrets"));
    let mut names = BTreeMap::new();
    for t in ExternalToken::ALL {
        let key = s.ext_secret_token_key(t).unwrap();
        assert_eq!(key.owner, "meta:ext_secrets");
        assert!(names.insert(key.slot.clone(), t).is_none());
        if t == ExternalToken::VaultToken {
            // Only together with its server.
            assert!(s.lease_ext_secret_token(&v, t).is_err());
            assert!(s
                .save_ext_secret_token(&v, t, &SecretString::new("x"))
                .is_err());
            continue;
        }
        assert!(s.lease_ext_secret_token(&v, t).unwrap().is_none());
        s.save_ext_secret_token(&v, t, &SecretString::new(t.name()))
            .unwrap();
    }
    assert!(v.list_keys().unwrap().is_empty());
    let t = ExternalToken::BitwardenSession;
    let lease = s.lease_ext_secret_token(&v, t).unwrap().unwrap();
    assert_eq!(
        lease.with(|x| x.expose() == "bitwarden_session"),
        Some(true)
    );
    v.lock();
    assert!(lease.was_wiped_by_lock());
    // Presence is by name: a locked vault answers.
    assert_eq!(
        s.ext_secret_token_location(t, &v, None).unwrap(),
        crate::secrets::SecretLocation::Current
    );
    v.unlock("pw").unwrap();
    assert!(s.delete_ext_secret_token(&v, t).unwrap());
    assert_eq!(
        s.ext_secret_token_location(t, &v, None).unwrap(),
        crate::secrets::SecretLocation::Nowhere
    );
}

#[test]
fn a_vault_token_is_read_only_for_the_server_and_namespace_it_was_saved_for() {
    let s = Store::open_in_memory().unwrap();
    let v = s
        .vault()
        .with_params(crate::crypto::KdfParams::weak_for_tests());
    v.init("pw").unwrap();
    let server = |url: &str, ns: &str| VaultServer::new(url, ns).unwrap();
    let read = |x: &VaultServer| match s.lease_vault_token(&v, x).unwrap() {
        SavedVaultToken::Nothing => "nothing".to_string(),
        SavedVaultToken::OtherServer => "other".to_string(),
        SavedVaultToken::Ready(l) => l.with(|t| t.expose().to_string()).unwrap(),
    };
    let mine = server("https://vault.example.com", "team");
    assert_eq!(read(&mine), "nothing");
    assert_eq!(s.saved_vault_server(&v).unwrap(), None);
    s.save_vault_token(&v, &mine, &SecretString::new("hvs.tok"))
        .unwrap();
    assert_eq!(s.saved_vault_server(&v).unwrap(), Some(Some(mine.clone())));
    // Other spellings of the same server.
    for same in [
        "https://Vault.Example.com/",
        "https://vault.example.com:443/v1",
        " https://vault.example.com:0443 ",
    ] {
        assert_eq!(read(&server(same, "team")), "hvs.tok", "{same}");
    }
    for (url, ns) in [
        ("https://vault.example.com:8200", "team"),
        ("https://vault.example.com.evil.example", "team"),
        ("http://127.0.0.1:443", "team"),
        ("https://vault.example.com", ""),
        ("https://vault.example.com", "other"),
    ] {
        assert_eq!(read(&server(url, ns)), "other", "{url} {ns}");
    }
    // A value that does not say which server it is for.
    let key = s.ext_secret_token_key(ExternalToken::VaultToken).unwrap();
    for raw in [
        "hvs.tok",
        "nekoterm-vault-token/1\nhttps://vault.example.com:443\nteam",
    ] {
        v.set(&key, &SecretString::new(raw)).unwrap();
        assert_eq!(read(&mine), "other");
        assert_eq!(s.saved_vault_server(&v).unwrap(), Some(None));
    }
    for bad in ["", "a\nb"] {
        let e = s
            .save_vault_token(&v, &mine, &SecretString::new(bad))
            .unwrap_err();
        assert!(!e.to_string().contains("a\nb"));
    }
    for none in ["", "ftp://x", "https://u:p@x", "http://vault.example.com"] {
        assert_eq!(VaultServer::new(none, ""), None, "{none}");
    }
}

#[test]
fn the_credential_filter_of_older_builds_keeps_references() {
    let mut b = Bookmark::ssh("t", "h", "u");
    for slot in ["password", "passphrase", "proxy.password"] {
        b.external_refs.insert(slot.into(), "op://v/i/f".into());
    }
    // An older build has the field in `extra` and runs this filter over it.
    let doc = serde_json::to_value(&b).unwrap();
    let field = doc["external_refs"].clone();
    let mut extra = serde_json::Map::from_iter([("external_refs".to_string(), field)]);
    let (before, mut warnings) = (extra.clone(), Vec::new());
    crate::exchange::scrub_map(&mut extra, "b", "", &mut warnings);
    assert_eq!((extra, warnings), (before, Vec::new()));
    assert_eq!(serde_json::from_value::<Bookmark>(doc).unwrap(), b);
}

#[test]
fn a_slot_named_twice_is_refused() {
    let mut doc = serde_json::to_value(Bookmark::ssh("t", "h", "u")).unwrap();
    doc["external_refs"] = serde_json::json!([["password", "pass://a"], ["password", "pass://b"]]);
    assert!(serde_json::from_value::<Bookmark>(doc).is_err());
}
