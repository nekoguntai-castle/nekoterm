//! Where each external password of a bookmark may go: the destination strings an approval covers
//! (`ext_secrets_bridge::approve`). Pure: nothing is read or written here.
//!
//! * `password`, `hop.<id>.password`, `proxy.password`: the same destination string a saved
//!   password of that owner and slot is bound to (`nekoterm_store::binding`).
//! * `passphrase`, `hop.<id>.passphrase`: `["key", <key path as written>, <login destination>]`.

use nekoterm_store::binding::{binding_for, binding_for_at};
use nekoterm_store::ext_secrets::slot_allowed;
use nekoterm_store::model::{JumpHost, Proxy};
use nekoterm_store::secrets::slots;
use nekoterm_store::{Bookmark, Destination, SecretKey, Session};

/// One reference of a bookmark and the destination it would send its password to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalTarget {
    pub slot: String,
    pub reference: String,
    pub dest: String,
}

/// The targets of every reference of `b`. `resolved` is the login destination a connection plan
/// already resolved (`None`: resolve it as a saved password would be). A slot the bookmark has no
/// place for (a removed jump host, a proxy that is not there) has no target.
pub fn approval_targets(b: &Bookmark, resolved: Option<&Destination>) -> Vec<ApprovalTarget> {
    b.external_refs
        .iter()
        .filter(|(slot, _)| slot_allowed(&b.session, slot))
        .filter_map(|(slot, reference)| {
            Some(ApprovalTarget {
                slot: slot.clone(),
                reference: reference.clone(),
                dest: destination_of(b, slot, resolved)?,
            })
        })
        .collect()
}

fn destination_of(b: &Bookmark, slot: &str, resolved: Option<&Destination>) -> Option<String> {
    let login = || binding_for_at(b, &SecretKey::password(&b.id), resolved);
    let key = |path: &Option<String>, login: String| {
        serde_json::json!(["key", path.as_deref().unwrap_or_default(), login]).to_string()
    };
    if slot == slots::PASSWORD {
        return login();
    }
    if slot == slots::PASSPHRASE {
        let Session::Ssh(s) = &b.session else {
            return None;
        };
        return Some(key(&s.key_path, login()?));
    }
    let Session::Ssh(s) = &b.session else {
        return None;
    };
    if slot == slots::PROXY_PASSWORD {
        // Only a SOCKS or HTTP proxy takes a password.
        if !matches!(s.proxy, Some(Proxy::Socks5 { .. } | Proxy::Http { .. })) {
            return None;
        }
        return binding_for(b, &SecretKey::proxy_password(&b.id));
    }
    s.jump_chain.iter().find_map(|j| {
        let JumpHost::Inline(h) = j else { return None };
        let password = slots::hop_password(&h.id);
        let dest = binding_for(b, &SecretKey::new(&b.id, password.clone()))?;
        if slot == password {
            Some(dest)
        } else if slot == slots::hop_passphrase(&h.id) {
            Some(key(&h.key_path, dest))
        } else {
            None
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_store::model::InlineHost;

    fn with_refs(mut b: Bookmark, refs: &[&str]) -> Bookmark {
        for slot in refs {
            b.external_refs
                .insert((*slot).to_string(), format!("pass://{slot}"));
        }
        b
    }

    fn dest(b: &Bookmark, slot: &str) -> Option<String> {
        approval_targets(b, None)
            .into_iter()
            .find(|t| t.slot == slot)
            .map(|t| t.dest)
    }

    fn jumped() -> Bookmark {
        let mut b = Bookmark::ssh("web", "web.example.com", "deploy");
        if let Session::Ssh(s) = &mut b.session {
            s.key_path = Some("/keys/web".into());
            s.proxy = Some(Proxy::Socks5 {
                host: "proxy.example.com".into(),
                port: 1080,
                username: Some("p".into()),
            });
            s.jump_chain = vec![JumpHost::Inline(InlineHost {
                id: "h1".into(),
                host: "jump.example.com".into(),
                port: 2222,
                username: "j".into(),
                auth_order: Vec::new(),
                key_path: Some("/keys/jump".into()),
                use_agent: false,
                extra: Default::default(),
            })];
        }
        with_refs(
            b,
            &[
                "password",
                "passphrase",
                "proxy.password",
                "hop.h1.password",
                "hop.h1.passphrase",
                "hop.gone.password",
            ],
        )
    }

    #[test]
    fn a_password_goes_where_a_saved_one_would() {
        let b = jumped();
        for (slot, key) in [
            ("password", SecretKey::password(&b.id)),
            ("proxy.password", SecretKey::proxy_password(&b.id)),
            ("hop.h1.password", SecretKey::new(&b.id, "hop.h1.password")),
        ] {
            assert_eq!(dest(&b, slot), binding_for(&b, &key), "{slot}");
        }
        let resolved = Destination::new("10.0.0.1", 22, "deploy");
        let t = approval_targets(&b, Some(&resolved));
        let login = t.iter().find(|t| t.slot == "password").expect("password");
        assert!(login.dest.contains("10.0.0.1"), "{}", login.dest);
    }

    #[test]
    fn a_passphrase_is_tied_to_its_key_file_and_login() {
        let b = jumped();
        let login = dest(&b, "password").expect("login");
        assert_eq!(
            dest(&b, "passphrase"),
            Some(serde_json::json!(["key", "/keys/web", login]).to_string())
        );
        let hop = dest(&b, "hop.h1.password").expect("hop");
        assert_eq!(
            dest(&b, "hop.h1.passphrase"),
            Some(serde_json::json!(["key", "/keys/jump", hop]).to_string())
        );
        let mut other = b.clone();
        if let Session::Ssh(s) = &mut other.session {
            s.key_path = Some("/keys/other".into());
        }
        assert_ne!(dest(&other, "passphrase"), dest(&b, "passphrase"));
        assert_eq!(dest(&other, "password"), dest(&b, "password"));
    }

    #[test]
    fn a_slot_without_a_place_has_no_target() {
        let mut b = jumped();
        assert_eq!(dest(&b, "hop.gone.password"), None);
        if let Session::Ssh(s) = &mut b.session {
            s.proxy = None;
        }
        assert_eq!(dest(&b, "proxy.password"), None);
        let local = with_refs(
            Bookmark::new("l", Session::Local(Default::default())),
            &["password"],
        );
        assert!(approval_targets(&local, None).is_empty());
    }
}
