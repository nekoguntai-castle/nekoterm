//! Passwords from external password managers: the reference a bookmark holds, the machine-local
//! settings of the managers, and the approvals given on this computer.
//!
//! A bookmark holds entry names only. Database paths, server URLs, accounts and tokens stay in
//! this computer's settings and secret store. Looking a secret up is not done here.

use std::fmt;

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::bookmarks::get_raw;
use crate::error::{Error, Result};
use crate::model::{Bookmark, Session};
use crate::secrets::{slots, SecretString};
use crate::settings::AppSettings;
use crate::store::Store;
use crate::theme::optional;

/// Longest reference, in characters.
pub const MAX_REF_CHARS: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExternalProvider {
    OnePassword,
    Bitwarden,
    KeePassXc,
    HashiCorpVault,
    UnixPass,
}

impl ExternalProvider {
    pub const ALL: [ExternalProvider; 5] = [
        ExternalProvider::OnePassword,
        ExternalProvider::Bitwarden,
        ExternalProvider::KeePassXc,
        ExternalProvider::HashiCorpVault,
        ExternalProvider::UnixPass,
    ];

    /// The URL scheme of its references.
    pub fn scheme(self) -> &'static str {
        match self {
            ExternalProvider::OnePassword => "op",
            ExternalProvider::Bitwarden => "bw",
            ExternalProvider::KeePassXc => "keepassxc",
            ExternalProvider::HashiCorpVault => "vault",
            ExternalProvider::UnixPass => "pass",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ExternalProvider::OnePassword => "1Password",
            ExternalProvider::Bitwarden => "Bitwarden",
            ExternalProvider::KeePassXc => "KeePassXC",
            ExternalProvider::HashiCorpVault => "HashiCorp Vault",
            ExternalProvider::UnixPass => "pass",
        }
    }
}

/// Why a text is not a reference. The messages never repeat the text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RefError {
    #[error("the reference is empty")]
    Empty,
    #[error("the reference is longer than 512 characters")]
    TooLong,
    #[error("the reference has control, invisible or unusual space characters")]
    HiddenCharacter,
    #[error("a reference starts with op://, bw://, keepassxc://, vault:// or pass://")]
    UnknownScheme,
    #[error("\"?\" options are not supported in op:// references")]
    Query,
    #[error("a part of the reference is empty")]
    EmptyPart,
    #[error("a part of the reference must not start with \"-\"")]
    LeadingDash,
    #[error("a part of the reference must not be \".\" or \"..\"")]
    DotPart,
    #[error("a part of the reference must not start or end with a space")]
    OuterSpace,
    #[error("vault:// references cannot contain spaces")]
    Space,
    #[error("write it as op://vault/item/field or op://vault/item/section/field")]
    OnePasswordShape,
    #[error("write it as bw://item, bw://item#password, bw://item#notes or bw://item#field:name")]
    BitwardenShape,
    #[error("write it as vault://mount/path#field")]
    VaultShape,
    #[error("that Vault mount is not a secrets mount and cannot be read")]
    VaultMount,
    #[error("a pass entry is a path inside the password store, with \"/\" between folders")]
    PassPath,
    #[error("a pass field name cannot contain \":\"")]
    PassField,
}

/// Which part of a Bitwarden item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BitwardenField {
    Password,
    Notes,
    Custom(String),
}

/// A parsed reference. Build it with [`ExternalRef::parse`]; `Display` writes the canonical
/// form, and `parse` of that gives the same value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExternalRef {
    OnePassword {
        vault: String,
        item: String,
        section: Option<String>,
        field: String,
    },
    Bitwarden {
        /// Item id or exact name.
        item: String,
        field: BitwardenField,
    },
    KeePassXc {
        /// Entry path with `/` between groups.
        entry: String,
        attribute: String,
    },
    HashiCorpVault {
        mount: String,
        path: String,
        field: String,
    },
    UnixPass {
        entry: String,
        /// `None`: the first line.
        field: Option<String>,
    },
}

const KEEPASSXC_DEFAULT: &str = "Password";
const REFUSED_MOUNTS: &[&str] = &["sys", "auth", "cubbyhole", "identity"];

fn hidden(c: char) -> bool {
    crate::util::is_unsafe_id_char(c)
        || (c.is_whitespace() && c != ' ')
        || matches!(c,
            '\u{034F}' | '\u{115F}' | '\u{1160}' | '\u{17B4}' | '\u{17B5}'
            | '\u{180B}'..='\u{180D}' | '\u{180F}' | '\u{2800}' | '\u{3164}'
            | '\u{FE00}'..='\u{FE0F}' | '\u{FFA0}' | '\u{E0100}'..='\u{E01EF}')
}

fn part(s: &str) -> std::result::Result<&str, RefError> {
    if s.is_empty() {
        Err(RefError::EmptyPart)
    } else if s.starts_with('-') {
        Err(RefError::LeadingDash)
    } else if s == "." || s == ".." {
        Err(RefError::DotPart)
    } else if s.starts_with(' ') || s.ends_with(' ') {
        Err(RefError::OuterSpace)
    } else {
        Ok(s)
    }
}

fn path_parts(s: &str) -> std::result::Result<Vec<&str>, RefError> {
    s.split('/').map(part).collect()
}

/// Split at the first `#`.
fn fragment(s: &str) -> (&str, Option<&str>) {
    match s.split_once('#') {
        Some((a, b)) => (a, Some(b)),
        None => (s, None),
    }
}

impl ExternalRef {
    pub fn parse(s: &str) -> std::result::Result<ExternalRef, RefError> {
        if s.is_empty() {
            return Err(RefError::Empty);
        }
        if s.chars().nth(MAX_REF_CHARS).is_some() {
            return Err(RefError::TooLong);
        }
        if s.chars().any(hidden) {
            return Err(RefError::HiddenCharacter);
        }
        let (provider, rest) = ExternalProvider::ALL
            .into_iter()
            .find_map(|p| {
                let rest = s.strip_prefix(p.scheme())?.strip_prefix("://")?;
                Some((p, rest))
            })
            .ok_or(RefError::UnknownScheme)?;
        match provider {
            ExternalProvider::OnePassword => {
                if rest.contains('?') {
                    return Err(RefError::Query);
                }
                let (vault, item, section, field) = match path_parts(rest)?[..] {
                    [v, i, f] => (v, i, None, f),
                    [v, i, s, f] => (v, i, Some(s), f),
                    _ => return Err(RefError::OnePasswordShape),
                };
                Ok(ExternalRef::OnePassword {
                    vault: vault.into(),
                    item: item.into(),
                    section: section.map(Into::into),
                    field: field.into(),
                })
            }
            ExternalProvider::Bitwarden => {
                let (item, frag) = fragment(rest);
                if item.contains('/') {
                    return Err(RefError::BitwardenShape);
                }
                let item = part(item)?.to_string();
                let field = match frag {
                    None | Some("password") => BitwardenField::Password,
                    Some("notes") => BitwardenField::Notes,
                    Some(f) => {
                        let name = f.strip_prefix("field:").ok_or(RefError::BitwardenShape)?;
                        BitwardenField::Custom(part(name)?.into())
                    }
                };
                Ok(ExternalRef::Bitwarden { item, field })
            }
            ExternalProvider::KeePassXc => {
                let (entry, frag) = fragment(rest);
                path_parts(entry)?;
                let attribute = match frag {
                    Some(a) => part(a)?,
                    None => KEEPASSXC_DEFAULT,
                };
                Ok(ExternalRef::KeePassXc {
                    entry: entry.into(),
                    attribute: attribute.into(),
                })
            }
            ExternalProvider::HashiCorpVault => {
                if rest.contains(' ') {
                    return Err(RefError::Space);
                }
                let (full, field) = fragment(rest);
                let field = part(field.ok_or(RefError::VaultShape)?)?;
                let (mount, path) = full.split_once('/').ok_or(RefError::VaultShape)?;
                part(mount)?;
                path_parts(path)?;
                if REFUSED_MOUNTS.iter().any(|m| mount.eq_ignore_ascii_case(m)) {
                    return Err(RefError::VaultMount);
                }
                Ok(ExternalRef::HashiCorpVault {
                    mount: mount.into(),
                    path: path.into(),
                    field: field.into(),
                })
            }
            ExternalProvider::UnixPass => {
                let (entry, field) = fragment(rest);
                let parts = path_parts(entry)?;
                // The entry becomes a file path: nothing another system reads as a separator or
                // a drive may be in it.
                let drive = parts.first().is_some_and(|p| {
                    let b = p.as_bytes();
                    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
                });
                if entry.contains('\\') || drive {
                    return Err(RefError::PassPath);
                }
                let field = match field {
                    Some(f) if f.contains(':') => return Err(RefError::PassField),
                    Some(f) => Some(part(f)?.to_string()),
                    None => None,
                };
                Ok(ExternalRef::UnixPass {
                    entry: entry.into(),
                    field,
                })
            }
        }
    }

    pub fn provider(&self) -> ExternalProvider {
        match self {
            ExternalRef::OnePassword { .. } => ExternalProvider::OnePassword,
            ExternalRef::Bitwarden { .. } => ExternalProvider::Bitwarden,
            ExternalRef::KeePassXc { .. } => ExternalProvider::KeePassXc,
            ExternalRef::HashiCorpVault { .. } => ExternalProvider::HashiCorpVault,
            ExternalRef::UnixPass { .. } => ExternalProvider::UnixPass,
        }
    }
}

impl fmt::Display for ExternalRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}://", self.provider().scheme())?;
        match self {
            ExternalRef::OnePassword {
                vault,
                item,
                section,
                field,
            } => {
                write!(f, "{vault}/{item}/")?;
                if let Some(s) = section {
                    write!(f, "{s}/")?;
                }
                f.write_str(field)
            }
            ExternalRef::Bitwarden { item, field } => {
                f.write_str(item)?;
                match field {
                    BitwardenField::Password => Ok(()),
                    BitwardenField::Notes => f.write_str("#notes"),
                    BitwardenField::Custom(n) => write!(f, "#field:{n}"),
                }
            }
            ExternalRef::KeePassXc { entry, attribute } => {
                f.write_str(entry)?;
                if attribute != KEEPASSXC_DEFAULT {
                    write!(f, "#{attribute}")?;
                }
                Ok(())
            }
            ExternalRef::HashiCorpVault { mount, path, field } => {
                write!(f, "{mount}/{path}#{field}")
            }
            ExternalRef::UnixPass { entry, field } => {
                f.write_str(entry)?;
                if let Some(x) = field {
                    write!(f, "#{x}")?;
                }
                Ok(())
            }
        }
    }
}

// ---------------------------------------------------------------------------
// The bookmark's slots
// ---------------------------------------------------------------------------

/// The hop id of `hop.<id>.password` or `hop.<id>.passphrase`.
fn hop_of(slot: &str) -> Option<&str> {
    let rest = slot.strip_prefix("hop.")?;
    rest.strip_suffix(".password")
        .or_else(|| rest.strip_suffix(".passphrase"))
}

/// May a bookmark with this session hold a reference in `slot`?
pub fn slot_allowed(session: &Session, slot: &str) -> bool {
    match session {
        Session::Ssh(_) => {
            slot == slots::PASSWORD
                || slot == slots::PASSPHRASE
                || slot == slots::PROXY_PASSWORD
                || hop_of(slot).is_some_and(|id| has_hop(session, id))
        }
        Session::Telnet(_) | Session::Rdp(_) | Session::Vnc(_) => slot == slots::PASSWORD,
        Session::Local(_) | Session::Serial(_) | Session::Unknown(_) => false,
    }
}

fn has_hop(session: &Session, id: &str) -> bool {
    match session {
        Session::Ssh(s) => s
            .jump_chain
            .iter()
            .any(|j| matches!(j, crate::model::JumpHost::Inline(h) if h.id == id)),
        _ => false,
    }
}

/// Is `slot` the entry of an inline jump host the session no longer has?
fn orphaned(session: &Session, slot: &str) -> bool {
    !matches!(session, Session::Unknown(_)) && hop_of(slot).is_some_and(|id| !has_hop(session, id))
}

impl Bookmark {
    /// Drop the references of inline jump hosts that are not in the session.
    pub fn prune_external_secrets(&mut self) {
        let session = &self.session;
        self.external_refs
            .retain(|slot, _| !orphaned(session, slot));
    }

    /// Drop the references of inline jump hosts that this edit of `old` removed. One that was
    /// already without its host in `old` stays as stored.
    pub(crate) fn prune_removed_hops(&mut self, old: &Bookmark) {
        let session = &self.session;
        self.external_refs.retain(|slot, _| {
            !(orphaned(session, slot) && hop_of(slot).is_some_and(|id| has_hop(&old.session, id)))
        });
    }
}

/// Check the references an edit adds or changes: every one that `stored` (the same bookmark as it
/// is saved) does not hold unchanged. What is kept may be something this build cannot use (written
/// by a newer build, or left over by an older one). It is never looked up, and the writes that are
/// not an edit (sync, import, a copy) do not check at all: refusing it would stop them, and
/// dropping it would sync the loss to the other devices. A session type this build does not know
/// is not checked.
pub(crate) fn check_edited_refs(b: &Bookmark, stored: Option<&Bookmark>) -> Result<()> {
    if matches!(b.session, Session::Unknown(_)) {
        return Ok(());
    }
    for (slot, reference) in &b.external_refs {
        if stored.is_some_and(|s| s.external_refs.get(slot) == Some(reference)) {
            continue;
        }
        if !slot_allowed(&b.session, slot) {
            return Err(Error::Invalid(
                "an external password is set for something this bookmark does not have".into(),
            ));
        }
        ExternalRef::parse(reference)
            .map_err(|e| Error::Invalid(format!("external password reference: {e}")))?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Machine-local settings (`ui.ext_secrets`)
// ---------------------------------------------------------------------------

const MAX_SETTINGS_BYTES: usize = 64 * 1024;
const MAX_PATH_BYTES: usize = 4096;
const MAX_NAME_BYTES: usize = 256;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OnePasswordSettings {
    pub enabled: bool,
    /// `op --account`; empty: the tool's default.
    pub account: String,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BitwardenSettings {
    pub enabled: bool,
    /// Use `BW_SESSION` from the environment when no session is saved.
    pub allow_env_session: bool,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct KeePassXcSettings {
    pub enabled: bool,
    pub database: String,
    /// Empty: no key file.
    pub key_file: String,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HashiCorpVaultSettings {
    pub enabled: bool,
    /// `https`, or `http` for a loopback address; empty: not set.
    pub url: String,
    /// KV engine version, 1 or 2.
    pub kv_version: u8,
    pub namespace: String,
    /// Use `VAULT_TOKEN` from the environment when no token is saved.
    pub allow_env_token: bool,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for HashiCorpVaultSettings {
    fn default() -> Self {
        HashiCorpVaultSettings {
            enabled: false,
            url: String::new(),
            kv_version: 2,
            namespace: String::new(),
            allow_env_token: false,
            extra: Map::new(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PassSettings {
    pub enabled: bool,
    /// Empty: `PASSWORD_STORE_DIR`, else `~/.password-store`.
    pub store_dir: String,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// The settings of the external password managers on this computer. Everything is off by
/// default. Unknown keys are kept.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExternalSecretsSettings {
    pub onepassword: OnePasswordSettings,
    pub bitwarden: BitwardenSettings,
    pub keepassxc: KeePassXcSettings,
    pub hashicorp_vault: HashiCorpVaultSettings,
    pub pass: PassSettings,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Why the stored settings are refused. The messages never repeat a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SettingsError {
    #[error("the password manager settings are not a valid JSON object")]
    Malformed,
    #[error("the Vault address must be https (http only for this computer), with no user name, password, \"?\" or \"#\"")]
    Url,
    #[error("the KV version must be 1 or 2")]
    KvVersion,
    #[error("the 1Password account is not acceptable")]
    Account,
    #[error("the Vault namespace is not acceptable")]
    Namespace,
    #[error("a file or folder path is not acceptable")]
    Path,
}

impl ExternalSecretsSettings {
    /// Parse and check the stored JSON object.
    pub fn parse(json: &str) -> std::result::Result<Self, SettingsError> {
        if json.len() > MAX_SETTINGS_BYTES || !json.trim_start().starts_with('{') {
            return Err(SettingsError::Malformed);
        }
        let s: Self = serde_json::from_str(json).map_err(|_| SettingsError::Malformed)?;
        s.validate()?;
        Ok(s)
    }

    pub fn validate(&self) -> std::result::Result<(), SettingsError> {
        let account = &self.onepassword.account;
        if account.len() > MAX_NAME_BYTES || account.starts_with('-') || account.chars().any(hidden)
        {
            return Err(SettingsError::Account);
        }
        let v = &self.hashicorp_vault;
        if !crate::settings_registry::check_discovery_url_or_empty(&v.url)
            || v.url.chars().any(hidden)
        {
            return Err(SettingsError::Url);
        }
        if !matches!(v.kv_version, 1 | 2) {
            return Err(SettingsError::KvVersion);
        }
        // Sent as an HTTP header.
        if v.namespace.len() > MAX_NAME_BYTES || !v.namespace.bytes().all(|b| b.is_ascii_graphic())
        {
            return Err(SettingsError::Namespace);
        }
        for p in [
            &self.keepassxc.database,
            &self.keepassxc.key_file,
            &self.pass.store_dir,
        ] {
            if p.len() > MAX_PATH_BYTES || p.chars().any(char::is_control) {
                return Err(SettingsError::Path);
            }
        }
        Ok(())
    }

    /// The stored form.
    pub fn to_json(&self) -> Result<String> {
        Ok(serde_json::to_string(self)?)
    }

    /// The settings in effect: everything off when nothing is stored or it is refused.
    pub fn from_settings(s: &AppSettings) -> Self {
        s.extra
            .get(crate::settings_registry::EXT_SECRETS_KEY)
            .and_then(Value::as_str)
            .and_then(|j| Self::parse(j).ok())
            .unwrap_or_default()
    }

    pub fn is_enabled(&self, p: ExternalProvider) -> bool {
        match p {
            ExternalProvider::OnePassword => self.onepassword.enabled,
            ExternalProvider::Bitwarden => self.bitwarden.enabled,
            ExternalProvider::KeePassXc => self.keepassxc.enabled,
            ExternalProvider::HashiCorpVault => self.hashicorp_vault.enabled,
            ExternalProvider::UnixPass => self.pass.enabled,
        }
    }
}

/// A profile-wide secret a manager needs, kept in the secret store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExternalToken {
    VaultToken,
    BitwardenSession,
    KeePassXcPassword,
}

impl ExternalToken {
    pub const ALL: [ExternalToken; 3] = [
        ExternalToken::VaultToken,
        ExternalToken::BitwardenSession,
        ExternalToken::KeePassXcPassword,
    ];

    /// Part of the stored key: never change it.
    pub fn name(self) -> &'static str {
        match self {
            ExternalToken::VaultToken => "vault_token",
            ExternalToken::BitwardenSession => "bitwarden_session",
            ExternalToken::KeePassXcPassword => "keepassxc_password",
        }
    }
}

/// The Vault server and namespace a token belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaultServer {
    /// `scheme://host:port`, lower case, the port always written.
    origin: String,
    namespace: String,
}

impl VaultServer {
    /// `None`: no address, or one the settings refuse.
    pub fn new(url: &str, namespace: &str) -> Option<VaultServer> {
        let (url, namespace) = (url.trim(), namespace.trim());
        if url.is_empty()
            || !crate::settings_registry::check_discovery_url_or_empty(url)
            || namespace.chars().any(char::is_control)
        {
            return None;
        }
        let (scheme, rest) = url.split_once("://")?;
        let authority = rest.split('/').next()?.to_ascii_lowercase();
        let has_port = match authority.rsplit_once(']') {
            Some((_, after)) => after.starts_with(':'),
            None => authority.contains(':'),
        };
        let authority = match (has_port, scheme) {
            (true, _) => {
                let (host, port) = authority.rsplit_once(':')?;
                format!("{host}:{}", port.parse::<u16>().ok()?)
            }
            (false, "https") => format!("{authority}:443"),
            (false, _) => format!("{authority}:80"),
        };
        Some(VaultServer {
            origin: format!("{scheme}://{authority}"),
            namespace: namespace.to_string(),
        })
    }

    pub fn origin(&self) -> &str {
        &self.origin
    }

    pub fn namespace(&self) -> &str {
        &self.namespace
    }
}

/// First line of a stored Vault token. The server's origin, the namespace and the token follow,
/// one line each: one entry, so that a token is never next to another server's address.
const VAULT_ENTRY: &str = "nekoterm-vault-token/1";

pub(crate) fn vault_entry(server: &VaultServer, token: &SecretString) -> Result<SecretString> {
    let token = token.expose();
    if token.is_empty() || token.chars().any(char::is_control) {
        return Err(Error::Invalid("the Vault token is not acceptable".into()));
    }
    let len = VAULT_ENTRY.len() + server.origin.len() + server.namespace.len() + token.len() + 3;
    // Allocated once, so no copy of the token is left behind.
    let mut text = zeroize::Zeroizing::new(String::with_capacity(len));
    for part in [
        VAULT_ENTRY,
        "\n",
        &server.origin,
        "\n",
        &server.namespace,
        "\n",
        token,
    ] {
        text.push_str(part);
    }
    Ok(SecretString::new(text.as_str()))
}

/// The server and the token of a stored entry. `None`: it does not say which server it is for.
pub(crate) fn read_vault_entry(entry: &str) -> Option<(VaultServer, &str)> {
    let mut lines = entry.splitn(4, '\n');
    if lines.next()? != VAULT_ENTRY {
        return None;
    }
    let (origin, namespace) = (lines.next()?.to_string(), lines.next()?.to_string());
    let server = VaultServer { origin, namespace };
    Some((server, lines.next().filter(|t| !t.is_empty())?))
}

/// What [`Store::lease_vault_token`] found.
pub enum SavedVaultToken {
    Nothing,
    /// A token is saved, but not for this server and namespace: it must not be used.
    OtherServer,
    Ready(std::sync::Arc<crate::lease::Leased<SecretString>>),
}

// ---------------------------------------------------------------------------
// Approvals: this computer only, never exported or synced
// ---------------------------------------------------------------------------

const MAX_TAG_BYTES: usize = 512;

/// Drop the approvals of slots `b` holds no reference for any more (the bookmark's deletion
/// removes them all through the foreign key).
pub(crate) fn drop_unreferenced_approvals(conn: &Connection, b: &Bookmark) -> Result<()> {
    let held: Vec<String> = {
        let mut st =
            conn.prepare_cached("SELECT slot FROM ext_secret_approvals WHERE bookmark_id = ?1")?;
        let rows = st.query_map([&b.id], |r| r.get(0))?;
        rows.collect::<std::result::Result<_, _>>()?
    };
    for slot in held {
        if !b.external_refs.contains_key(&slot) {
            delete_approval(conn, &b.id, &slot)?;
        }
    }
    Ok(())
}

fn delete_approval(conn: &Connection, bookmark_id: &str, slot: &str) -> Result<bool> {
    Ok(conn
        .prepare_cached("DELETE FROM ext_secret_approvals WHERE bookmark_id = ?1 AND slot = ?2")?
        .execute([bookmark_id, slot])?
        > 0)
}

impl Store {
    /// The approval tag of a bookmark's slot, if one was given on this computer. The tag is
    /// opaque here: the caller computes and compares it.
    pub fn ext_secret_approval(&self, bookmark_id: &str, slot: &str) -> Result<Option<String>> {
        self.with_conn(|c| {
            optional(
                c.prepare_cached(
                    "SELECT tag FROM ext_secret_approvals WHERE bookmark_id = ?1 AND slot = ?2",
                )?
                .query_row([bookmark_id, slot], |r| r.get(0)),
            )
        })
    }

    /// Record (or replace) the approval of a slot the stored bookmark has a reference for.
    pub fn set_ext_secret_approval(&self, bookmark_id: &str, slot: &str, tag: &str) -> Result<()> {
        if tag.is_empty() || tag.len() > MAX_TAG_BYTES {
            return Err(Error::Invalid("the approval tag is not acceptable".into()));
        }
        self.with_tx(|tx| {
            let b = get_raw(tx, bookmark_id)?
                .ok_or_else(|| Error::not_found("bookmark", bookmark_id))?;
            if !b.external_refs.contains_key(slot) {
                return Err(Error::Invalid(
                    "the bookmark has no external password there to approve".into(),
                ));
            }
            tx.prepare_cached(
                "INSERT INTO ext_secret_approvals(bookmark_id, slot, tag) VALUES (?1, ?2, ?3)
                 ON CONFLICT(bookmark_id, slot) DO UPDATE SET tag = excluded.tag",
            )?
            .execute(params![bookmark_id, slot, tag])?;
            Ok(())
        })
    }

    pub fn delete_ext_secret_approval(&self, bookmark_id: &str, slot: &str) -> Result<bool> {
        self.with_conn(|c| delete_approval(c, bookmark_id, slot))
    }

    /// Remove every approval of a bookmark; returns how many there were.
    pub fn delete_ext_secret_approvals(&self, bookmark_id: &str) -> Result<usize> {
        self.with_conn(|c| {
            Ok(
                c.prepare_cached("DELETE FROM ext_secret_approvals WHERE bookmark_id = ?1")?
                    .execute([bookmark_id])?,
            )
        })
    }
}

/// The references of a bookmark as a list of `[slot, reference]` pairs.
pub(crate) mod pairs {
    use serde::{Deserialize, Deserializer, Serializer};
    use std::collections::BTreeMap;

    pub fn serialize<S: Serializer>(
        refs: &BTreeMap<String, String>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        s.collect_seq(refs)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<BTreeMap<String, String>, D::Error> {
        let pairs = Vec::<(String, String)>::deserialize(d)?;
        let count = pairs.len();
        let refs: BTreeMap<_, _> = pairs.into_iter().collect();
        if refs.len() != count {
            return Err(serde::de::Error::custom("a password slot is named twice"));
        }
        Ok(refs)
    }
}

#[cfg(test)]
#[path = "ext_secrets_tests.rs"]
mod tests;
