//! Between the store (references, this computer's settings and tokens, approvals) and the lookups
//! in `nekoterm_core::ext_secrets`. Everything here may block: never call it on the UI thread.

use crate::app::Services;
use crate::binding_trust::TrustKey;
use nekoterm_core::ext_secrets::{self as core, Cancel, LookupError, Manager};
use nekoterm_store::ext_secrets::BitwardenField;
use nekoterm_store::{
    AppSettings, ExternalProvider, ExternalRef, ExternalToken, SavedVaultToken, VaultServer,
};
use std::path::PathBuf;
use zeroize::Zeroizing;

/// The setting that holds `ExternalSecretsSettings` (this computer only).
pub const SETTING_KEY: &str = "ui.ext_secrets";

const APPROVAL_DOMAIN: &[u8] = b"nekoterm/ext-secret-approval/v1\0";

pub const OTHER_SERVER: &str =
    "The saved Vault token is for another server. Enter the token for this one.";

/// Why no secret came back. The text holds no secret.
#[derive(Debug, Clone, PartialEq)]
pub enum BridgeError {
    /// The manager's token is in NekoTerm's own vault, which is locked.
    VaultLocked,
    /// The saved HashiCorp Vault token was given for another address or namespace.
    OtherServer,
    Token {
        manager: Manager,
        reason: String,
    },
    Reference(String),
    Lookup(LookupError),
}

impl std::fmt::Display for BridgeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BridgeError::VaultLocked => f.write_str("the vault is locked"),
            BridgeError::OtherServer => f.write_str(OTHER_SERVER),
            BridgeError::Token { manager, reason } => write!(
                f,
                "the saved token for {} could not be read: {reason}",
                manager.label()
            ),
            BridgeError::Reference(why) => f.write_str(why),
            BridgeError::Lookup(e) => e.fmt(f),
        }
    }
}

impl From<LookupError> for BridgeError {
    fn from(e: LookupError) -> Self {
        BridgeError::Lookup(e)
    }
}

pub fn manager(p: ExternalProvider) -> Manager {
    match p {
        ExternalProvider::OnePassword => Manager::OnePassword,
        ExternalProvider::Bitwarden => Manager::Bitwarden,
        ExternalProvider::KeePassXc => Manager::KeePassXc,
        ExternalProvider::HashiCorpVault => Manager::HashiCorpVault,
        ExternalProvider::UnixPass => Manager::Pass,
    }
}

fn to_lookup(r: ExternalRef) -> core::Lookup {
    match r {
        ExternalRef::OnePassword {
            vault,
            item,
            section,
            field,
        } => core::Lookup::OnePassword {
            vault,
            item,
            section,
            field,
        },
        ExternalRef::Bitwarden { item, field } => core::Lookup::Bitwarden {
            item,
            field: match field {
                BitwardenField::Password => core::BitwardenField::Password,
                BitwardenField::Notes => core::BitwardenField::Notes,
                BitwardenField::Custom(name) => core::BitwardenField::Custom(name),
            },
        },
        ExternalRef::KeePassXc { entry, attribute } => core::Lookup::KeePassXc { entry, attribute },
        ExternalRef::HashiCorpVault { mount, path, field } => {
            core::Lookup::HashiCorpVault { mount, path, field }
        }
        ExternalRef::UnixPass { entry, field } => core::Lookup::Pass { entry, field },
    }
}

fn text(s: &str) -> Option<String> {
    let s = s.trim();
    (!s.is_empty()).then(|| s.to_string())
}

/// The configuration for one manager. The others stay off, and only this manager's token is read,
/// and only when the manager is on.
pub fn config_for(
    svc: &Services,
    settings: &AppSettings,
    manager: Manager,
) -> Result<core::Config, BridgeError> {
    let s = nekoterm_store::ExternalSecretsSettings::from_settings(settings);
    let mut c = core::Config::default();
    let token = |enabled: bool, t: ExternalToken| {
        if enabled {
            read_token(svc, manager, t)
        } else {
            Ok(None)
        }
    };
    match manager {
        Manager::OnePassword => {
            c.onepassword.enabled = s.onepassword.enabled;
            c.onepassword.account = text(&s.onepassword.account);
        }
        Manager::Bitwarden => {
            c.bitwarden.enabled = s.bitwarden.enabled;
            c.bitwarden.allow_env_session = s.bitwarden.allow_env_session;
            c.bitwarden.session = token(s.bitwarden.enabled, ExternalToken::BitwardenSession)?;
        }
        Manager::KeePassXc => {
            c.keepassxc.enabled = s.keepassxc.enabled;
            c.keepassxc.database = text(&s.keepassxc.database).map(PathBuf::from);
            c.keepassxc.key_file = text(&s.keepassxc.key_file).map(PathBuf::from);
            c.keepassxc.password = token(s.keepassxc.enabled, ExternalToken::KeePassXcPassword)?;
        }
        Manager::HashiCorpVault => {
            let v = &s.hashicorp_vault;
            c.hashicorp.enabled = v.enabled;
            c.hashicorp.url = text(&v.url);
            c.hashicorp.namespace = text(&v.namespace);
            c.hashicorp.kv = if v.kv_version == 1 {
                core::KvVersion::V1
            } else {
                core::KvVersion::V2
            };
            c.hashicorp.allow_env_token = v.allow_env_token;
            // Without an address nothing is sent, and the lookup says what is missing.
            if let Some(server) = VaultServer::new(&v.url, &v.namespace).filter(|_| v.enabled) {
                c.hashicorp.token = read_vault_token(svc, &server)?;
            }
        }
        Manager::Pass => {
            c.pass.enabled = s.pass.enabled;
            c.pass.store_dir = text(&s.pass.store_dir).map(PathBuf::from);
        }
    }
    Ok(c)
}

fn read_token(
    svc: &Services,
    manager: Manager,
    token: ExternalToken,
) -> Result<Option<Zeroizing<String>>, BridgeError> {
    let leased = with_secret_store(svc, manager, |secrets| {
        svc.store().lease_ext_secret_token(secrets, token)
    })?;
    leased.flatten().map(copy_out).transpose()
}

/// The saved Vault token, only if it was saved for exactly this server and namespace.
fn read_vault_token(
    svc: &Services,
    server: &VaultServer,
) -> Result<Option<Zeroizing<String>>, BridgeError> {
    let found = with_secret_store(svc, Manager::HashiCorpVault, |secrets| {
        svc.store().lease_vault_token(secrets, server)
    })?;
    match found {
        None | Some(SavedVaultToken::Nothing) => Ok(None),
        Some(SavedVaultToken::OtherServer) => Err(BridgeError::OtherServer),
        Some(SavedVaultToken::Ready(l)) => copy_out(l).map(Some),
    }
}

fn copy_out(
    l: std::sync::Arc<nekoterm_store::lease::Leased<nekoterm_store::SecretString>>,
) -> Result<Zeroizing<String>, BridgeError> {
    // A lock between the read and here wiped the value.
    l.with(|s| Zeroizing::new(s.expose().to_string()))
        .ok_or(BridgeError::VaultLocked)
}

/// Run `work` with the secret store, once more if the storage changed under it. `None`: a vault
/// that was never set up.
fn with_secret_store<T>(
    svc: &Services,
    manager: Manager,
    work: impl Fn(&dyn nekoterm_store::SecretStore) -> nekoterm_store::Result<T>,
) -> Result<Option<T>, BridgeError> {
    use nekoterm_store::Error;
    let once = || work(&*svc.secret_store()?);
    let found = match once() {
        Err(Error::BackendChanged) => {
            svc.forget_secret_store();
            once()
        }
        other => other,
    };
    match found {
        Ok(v) => Ok(Some(v)),
        Err(Error::VaultNotInitialised) => Ok(None),
        Err(Error::VaultLocked) => Err(BridgeError::VaultLocked),
        Err(e) => Err(BridgeError::Token {
            manager,
            reason: e.to_string(),
        }),
    }
}

/// Look up one reference with this computer's current settings. The caller has checked the
/// approval ([`is_approved`]).
pub fn lookup(
    svc: &Services,
    reference: &str,
    cancel: &Cancel,
) -> Result<Zeroizing<String>, BridgeError> {
    let parsed =
        ExternalRef::parse(reference).map_err(|e| BridgeError::Reference(e.to_string()))?;
    let manager = manager(parsed.provider());
    let settings = svc
        .store()
        .settings()
        .map_err(|e| BridgeError::Reference(format!("the settings could not be read: {e}")))?;
    let config = config_for(svc, &settings, manager)?;
    Ok(core::lookup(&to_lookup(parsed), &config, cancel)?)
}

/// [`lookup`], after waiting for a turn at the manager. BLOCKING, and not for a thread of the
/// tokio runtime.
pub fn lookup_in_turn(
    svc: &Services,
    reference: &str,
    cancel: &Cancel,
) -> Result<Zeroizing<String>, BridgeError> {
    let parsed =
        ExternalRef::parse(reference).map_err(|e| BridgeError::Reference(e.to_string()))?;
    let runtime =
        nekoterm_core::ssh::runtime::handle().map_err(|e| BridgeError::Reference(e.to_string()))?;
    let turns = svc.ext_turns();
    let Some(_turn) = runtime.block_on(turns.take(manager(parsed.provider()), cancel, || {}))
    else {
        return Err(LookupError::Cancelled.into());
    };
    svc.ext_lookup().lookup(svc, reference, cancel)
}

/// The approval of one lookup: this reference, in this slot of this bookmark, for this
/// destination. Any change of the four needs a new approval.
fn approval_tag(
    key: &TrustKey,
    bookmark_id: &str,
    slot: &str,
    reference: &str,
    dest: &str,
) -> String {
    let data = serde_json::json!([bookmark_id, slot, reference, dest]).to_string();
    key.mac(APPROVAL_DOMAIN, data.as_bytes())
}

/// Whether the user approved exactly this on this computer. An unreadable record is none.
pub fn is_approved(
    svc: &Services,
    bookmark_id: &str,
    slot: &str,
    reference: &str,
    dest: &str,
) -> bool {
    let Ok(Some(stored)) = svc.store().ext_secret_approval(bookmark_id, slot) else {
        return false;
    };
    let want = approval_tag(svc.trust_key(), bookmark_id, slot, reference, dest);
    stored.len() == want.len()
        && stored
            .bytes()
            .zip(want.bytes())
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0
}

/// Record the user's approval. `reference` and `dest` are the ones the user was shown.
pub fn approve(
    svc: &Services,
    bookmark_id: &str,
    slot: &str,
    reference: &str,
    dest: &str,
) -> nekoterm_store::Result<()> {
    let tag = approval_tag(svc.trust_key(), bookmark_id, slot, reference, dest);
    svc.store().set_ext_secret_approval(bookmark_id, slot, &tag)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_store::{Bookmark, Store};

    fn services() -> Services {
        Services::new(Store::open_in_memory().expect("store"))
    }

    #[test]
    fn the_setting_name_is_the_registered_one() {
        assert_eq!(
            SETTING_KEY,
            nekoterm_store::settings_registry::EXT_SECRETS_KEY
        );
    }

    #[test]
    fn an_approval_covers_exactly_what_was_shown() {
        let svc = services();
        let mut b = Bookmark::ssh("t", "host", "user");
        for slot in ["password", "passphrase"] {
            b.external_refs.insert(slot.into(), "pass://a".into());
        }
        let b = svc.store().create_bookmark(b).expect("bookmark");
        let ok = |id: &str, slot: &str, r: &str, d: &str| is_approved(&svc, id, slot, r, d);
        assert!(!ok(&b.id, "password", "pass://a", "d"));
        approve(&svc, &b.id, "password", "pass://a", "d").expect("approve");
        assert!(ok(&b.id, "password", "pass://a", "d"));
        assert!(!ok(&b.id, "password", "pass://b", "d"));
        assert!(!ok(&b.id, "password", "pass://a", "other"));
        assert!(!ok(&b.id, "passphrase", "pass://a", "d"));
        // A record copied to another slot, or written without the key, approves nothing.
        let tag = svc
            .store()
            .ext_secret_approval(&b.id, "password")
            .expect("read")
            .expect("tag");
        for forged in [tag.as_str(), "invalid"] {
            svc.store()
                .set_ext_secret_approval(&b.id, "passphrase", forged)
                .expect("set");
            assert!(!ok(&b.id, "passphrase", "pass://a", "d"));
        }
    }

    #[test]
    fn a_manager_that_is_off_is_not_asked_and_its_token_is_not_read() {
        let svc = services();
        let c = config_for(&svc, &AppSettings::default(), Manager::HashiCorpVault).expect("config");
        assert!(Manager::ALL.iter().all(|m| !c.is_enabled(*m)));
        assert_eq!(
            lookup(&svc, "vault://secret/a#b", &Cancel::new()).map(|_| ()),
            Err(BridgeError::Lookup(LookupError::Disabled(
                Manager::HashiCorpVault
            )))
        );
        assert!(matches!(
            lookup(&svc, "nonsense", &Cancel::new()),
            Err(BridgeError::Reference(_))
        ));
    }
}
