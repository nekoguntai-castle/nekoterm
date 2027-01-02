//! A fake password manager and bookmarks that refer to it, for the tests of everything that
//! connects. No gpui and nothing of one platform: this compiles wherever the tests do.

use super::*;
use crate::connect::PlanDefaults;
use crate::connect::flow::{Prepared, prepare};
use nekoterm_core::ext_secrets::LookupError;
use nekoterm_store::Store;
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

pub(crate) fn fixture(fake: &Arc<Fake>) -> (Services, Store) {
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

pub(crate) fn ssh(store: &Store, host: &str, reference: Option<&str>) -> Bookmark {
    let mut b = Bookmark::ssh("box", host, "tester");
    if let Some(r) = reference {
        b.external_refs.insert(slots::PASSWORD.into(), r.into());
    }
    store.create_bookmark(b).expect("bookmark")
}

pub(crate) fn prepared(services: &Services, id: &str) -> (Arc<ExtRefs>, Vec<ExtRef>) {
    match prepare(services, id, &PlanDefaults::default(), None) {
        Prepared::Ssh { external, .. } => (external.refs, external.approval),
        Prepared::Stream(p) => (p.external.refs, p.external.approval),
        Prepared::RemoteDesktop(p) => (p.external.refs, p.external.approval),
        _ => panic!("not prepared"),
    }
}

/// An SSH connection through a jump host and a proxy whose three passwords are references,
/// approved: `(services, refs)`. The jump host is hop 0, the target hop 1.
pub(crate) fn chained(fake: &Arc<Fake>) -> (Services, Arc<ExtRefs>) {
    let (services, store) = fixture(fake);
    let mut b = Bookmark::ssh("t", "target.example", "tester");
    if let Session::Ssh(s) = &mut b.session {
        s.proxy = Some(nekoterm_store::model::Proxy::Socks5 {
            host: "proxy.example".into(),
            port: 1080,
            username: Some("p".into()),
        });
        s.jump_chain = vec![JumpHost::Inline(nekoterm_store::model::InlineHost {
            id: "h1".into(),
            host: "jump.example".into(),
            port: 22,
            username: "j".into(),
            auth_order: Vec::new(),
            key_path: None,
            use_agent: false,
            extra: Default::default(),
        })];
    }
    for slot in ["password", "hop.h1.password", "proxy.password"] {
        b.external_refs
            .insert(slot.into(), format!("pass://{slot}"));
    }
    let b = store.create_bookmark(b).expect("bookmark");
    approve(&services, &prepared(&services, &b.id).1).expect("approve");
    let (refs, ask) = prepared(&services, &b.id);
    assert!(ask.is_empty() && refs.items.len() == 3, "{refs:?}");
    (services, refs)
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

/// `refs` without the one for `use_`.
#[cfg(not(windows))]
pub(crate) fn without(refs: &ExtRefs, use_: Use) -> Arc<ExtRefs> {
    let mut refs = refs.clone();
    refs.items.retain(|i| i.use_ != use_);
    Arc::new(refs)
}
