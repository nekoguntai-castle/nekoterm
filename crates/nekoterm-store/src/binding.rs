//! Destination binding of saved secrets.
//!
//! # Invariant 2: a saved secret is only ever used for the destination it was saved for
//!
//! Every secret that is *sent to a host* (the bookmark password, the proxy password, an inline
//! jump host's password) is saved together with a **binding**: a canonical string for the place
//! it was given for (host, port, user; for a proxy its kind, host, port, user). The binding is
//! kept in the database table `secret_bindings` whatever backend holds the secret, so the OS
//! keychain is covered too. Key passphrases only unlock a local key file and are not bound.
//!
//! The rule is enforced at three places, all in this module, so no call site has to remember it:
//!
//! 1. **Save**: [`Store::save_secret`] reads the bookmark in a transaction, optionally compares
//!    it with the destination the caller believes it is saving for (the "Save password" offer
//!    carries the destination of the login: [`Error::DestinationChanged`] on mismatch), writes
//!    the value, and then records `(destination, digest)` in a second transaction that checks the
//!    bookmark again. The digest is an HMAC-SHA-256 over owner, slot, destination **and value**,
//!    keyed with a random key kept in the same secret store as the secrets (so it is as protected
//!    as they are and the database alone gives no oracle for guessing a password).
//! 2. **Use**: [`Store::read_secret`] reads the value, then the binding row, and returns the
//!    value only when the row's destination equals the bookmark's *current* destination and the
//!    digest matches the value just read; otherwise [`SecretRead::Unbound`] (recorded for
//!    another destination) or [`SecretRead::Unrecorded`] (nothing proves it). `flow::prepare`,
//!    the connection test, export and the manager go through it.
//! 3. **Retarget**: updating a bookmark or importing over it still removes the secrets whose
//!    destination changed (vault rows in the same transaction, other backends reported to the
//!    caller), but that is housekeeping: if it fails, rule 2 already refuses the secret.
//!
//! # Why a digest of the value
//!
//! The value and the binding live in two places (the keychain and SQLite, or two transactions)
//! that cannot be written atomically. With the digest over both, every interleaving ends in a
//! refusal, never in a secret sent somewhere else:
//!
//! | point | state after | read |
//! | --- | --- | --- |
//! | crash before the value is written | old value, old row | old value for its old destination (correct) |
//! | crash after the value, before the row | new value, old digest | digest mismatch: refused |
//! | the row write fails or the bookmark moved meanwhile | new value, old digest | refused, error shown |
//! | keychain entry replaced or edited by another program | foreign value, digest of ours | refused |
//! | a save lands between a reader's two reads | the reader holds one half of each | refused |
//! | export, then import into a bookmark that points elsewhere | file carries the destination | refused at import |
//! | secrets saved before digests existed (migration 2 rows, keychain without rows) | no digest | refused, enter once more |
//!
//! Key passphrases only unlock a local key file and are not bound.

use rusqlite::{params, Connection};

use crate::bookmarks::get_raw;
use crate::error::{Error, Result};
use crate::ext_secrets::{ExternalToken, SavedVaultToken, VaultServer};
use crate::model::{Bookmark, JumpHost, Session};
use crate::secrets::{
    describe_destination, describe_session_destination, slots, SecretKey, SecretStore, SecretString,
};
use crate::store::Store;
use crate::theme::optional;

/// Where a login happened: `(host, port, user)`, host compared case-insensitively.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Destination {
    /// `ssh` or `telnet`: the same host, port and user under another protocol is another destination.
    kind: &'static str,
    host: String,
    port: u16,
    user: String,
}

impl Destination {
    pub fn new(host: &str, port: u16, user: &str) -> Destination {
        let (host, port, user) = crate::secrets::destination(host, port, user);
        Destination {
            kind: "ssh",
            host,
            port,
            user,
        }
    }

    pub fn new_for_kind(kind: &'static str, host: &str, port: u16, user: &str) -> Destination {
        let (host, port, user) = crate::secrets::destination(host, port, user);
        Destination {
            kind,
            host,
            port,
            user,
        }
    }

    pub fn new_rdp(host: &str, port: u16, domain: Option<&str>, user: &str) -> Destination {
        Self::new_for_kind(
            "rdp",
            host,
            port,
            &crate::secrets::rdp_destination_user(domain, user),
        )
    }

    pub fn of_session(s: &Session) -> Destination {
        let (host, port, user) = crate::secrets::session_destination(s);
        let kind = match s {
            Session::Telnet(_) => "telnet",
            Session::Rdp(_) => "rdp",
            Session::Vnc(_) => "vnc",
            _ => "ssh",
        };
        Destination {
            kind,
            host,
            port,
            user,
        }
    }

    /// The canonical string recorded as a binding.
    fn binding(&self) -> String {
        canonical(&[self.kind, &self.host, &self.port.to_string(), &self.user])
    }

    /// `(host, port, user)`: the host in lower case.
    pub fn parts(&self) -> (&str, u16, &str) {
        (&self.host, self.port, &self.user)
    }

    /// `user@host:port` for messages.
    pub fn describe(&self) -> String {
        describe_destination(&self.host, self.port, &self.user)
    }
}

fn canonical(parts: &[&str]) -> String {
    serde_json::to_string(parts).unwrap_or_default()
}

/// The binding `key` must carry for bookmark `b` as it is now; `None` for secrets that are not
/// bound (key passphrases and unknown slots).
pub fn binding_for(b: &Bookmark, key: &SecretKey) -> Option<String> {
    binding_for_at(b, key, None)
}

/// [`binding_for`] with the destination the caller already resolved (a connection plan carries
/// the one it connects to): used for the password of an SSH bookmark instead of asking the
/// process-wide resolver again, so the answer cannot differ from the plan's.
pub fn binding_for_at(
    b: &Bookmark,
    key: &SecretKey,
    resolved: Option<&Destination>,
) -> Option<String> {
    let slot = key.slot.as_str();
    if !slots::is_bound(slot) {
        return None;
    }
    if slot == slots::PASSWORD {
        return Some(match &b.session {
            Session::Ssh(_) => match resolved {
                Some(d) => d.binding(),
                None => Destination::of_session(&b.session).binding(),
            },
            // Telnet, RDP and VNC never go through the ssh_config resolver: their destination is what they say.
            Session::Telnet(_) | Session::Rdp(_) | Session::Vnc(_) => {
                Destination::of_session(&b.session).binding()
            }
            other => {
                let (h, _, u) = crate::secrets::session_destination(other);
                canonical(&[&other.kind_str(), &h, "0", &u])
            }
        });
    }
    if slot == slots::PROXY_PASSWORD {
        return Some(match &b.session {
            Session::Ssh(s) => match crate::secrets::proxy_binding(&s.proxy) {
                Some((kind, host, port, user)) => {
                    canonical(&["proxy", kind, &host, &port.to_string(), &user])
                }
                None => canonical(&["proxy", "none"]),
            },
            _ => canonical(&["proxy", "none"]),
        });
    }
    if let Some(id) = slot
        .strip_prefix("hop.")
        .and_then(|r| r.strip_suffix(".password"))
    {
        let hop = match &b.session {
            Session::Ssh(s) => s.jump_chain.iter().find_map(|j| match j {
                JumpHost::Inline(h) if h.id == id => Some(h),
                _ => None,
            }),
            _ => None,
        };
        return Some(match hop {
            Some(h) => Destination::new(&h.host, h.port, &h.username).binding(),
            None => canonical(&["hop", "gone"]),
        });
    }
    None
}

/// What [`Store::read_secret`] found.
#[derive(Debug)]
pub enum SecretRead {
    /// Nothing is saved under this key.
    Absent,
    /// Saved, and its digest proves it was saved for the destination the bookmark has now.
    Value(SecretString),
    /// Something is saved, and the binding recorded with it names a different destination than
    /// the bookmark has now. It is not read.
    Unbound,
    /// Something is saved but nothing can prove where it belongs: it was saved before bindings
    /// carried a digest (or by other code), or the value or the recorded destination changed
    /// behind our back (a keychain entry edited elsewhere, a write that did not finish). It is
    /// not read; entering it again fixes it.
    Unrecorded,
}

/// Where the binding key lives in the secret store that holds the secrets: the digest key is
/// as protected as the secrets it vouches for (encrypted with the master password in the vault,
/// inside the OS keychain otherwise), so reading the database alone gives no way to test
/// guesses against a digest.
const META_OWNER: &str = "meta:binding";
const SYNC_META_OWNER: &str = "meta:sync";
const META_SLOT: &str = "key";
/// Bookkeeping owner for the AI assistant API key (`meta:ai` + profile id).
pub const AI_META_OWNER: &str = "meta:ai";
const AI_META_SLOT: &str = "api-key";
/// Bookkeeping owner for external MCP server auth tokens (`meta:mcp` + profile id + server id).
pub const MCP_META_OWNER: &str = "meta:mcp";
const MCP_META_SLOT: &str = "token";
/// Bookkeeping owner for opt-in host discovery API tokens (`meta:discovery` + profile id + provider).
pub const DISCOVERY_META_OWNER: &str = "meta:discovery";
const DISCOVERY_META_SLOT: &str = "token";
/// Supported discovery providers whose API tokens are stored in Vault / Keychain.
pub const DISCOVERY_TOKEN_PROVIDERS: &[&str] = &["proxmox", "netbox"];

/// Bookkeeping owner for the tokens of external password managers (`meta:ext_secrets` + profile
/// id + token name).
pub const EXT_SECRETS_META_OWNER: &str = "meta:ext_secrets";
const EXT_SECRETS_META_SLOT: &str = "token";

/// Is this a bookkeeping entry of the store rather than a user secret?
pub fn is_meta_owner(owner: &str) -> bool {
    owner == META_OWNER
        || owner == SYNC_META_OWNER
        || owner == AI_META_OWNER
        || owner == MCP_META_OWNER
        || owner == DISCOVERY_META_OWNER
        || owner == EXT_SECRETS_META_OWNER
}

/// The binding key of one profile. The OS keychain is shared by every profile of the user, so
/// the entry is named after the profile (a random id kept in the database, created once).
pub(crate) fn binding_key_id_for(profile: &str) -> SecretKey {
    SecretKey::new(META_OWNER, format!("{META_SLOT}-{profile}"))
}

/// The AI API key entry of one profile (`meta:ai` + profile id).
pub fn ai_api_key_id_for(profile: &str) -> SecretKey {
    SecretKey::new(AI_META_OWNER, format!("{AI_META_SLOT}-{profile}"))
}

fn validate_mcp_server_id(server_id: &str) -> Result<()> {
    if server_id.is_empty() || server_id.len() > 128 {
        return Err(Error::Invalid(
            "MCP server id must be 1 to 128 ASCII characters".into(),
        ));
    }
    if !server_id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(Error::Invalid(
            "MCP server id may contain only ASCII letters, digits, '-', '_', and '.'".into(),
        ));
    }
    Ok(())
}

/// The MCP server auth token entry for one server in one profile (`meta:mcp`).
///
/// Uses `:` as an unambiguous separator between slot prefix, profile id, and validated server id
/// so two `(profile, server_id)` pairs can never alias one another.
pub fn mcp_server_token_key_for(profile: &str, server_id: &str) -> Result<SecretKey> {
    if profile.is_empty() || profile.contains(':') || profile.chars().any(char::is_control) {
        return Err(Error::Invalid(
            "invalid profile id for MCP server token".into(),
        ));
    }
    validate_mcp_server_id(server_id)?;
    Ok(SecretKey::new(
        MCP_META_OWNER,
        format!("{MCP_META_SLOT}:{profile}:{server_id}"),
    ))
}

/// The host-discovery API token entry for one provider (`"proxmox"` or `"netbox"`) in one profile
/// (`meta:discovery`). Uses `:` as an unambiguous separator so two `(profile, provider)` pairs
/// can never alias one another.
pub fn discovery_token_key_for(profile: &str, provider: &str) -> Result<SecretKey> {
    if profile.is_empty() || profile.contains(':') || profile.chars().any(char::is_control) {
        return Err(Error::Invalid(
            "invalid profile id for discovery API token".into(),
        ));
    }
    if !DISCOVERY_TOKEN_PROVIDERS.contains(&provider) {
        return Err(Error::Invalid(format!(
            "unsupported discovery token provider: {provider}"
        )));
    }
    Ok(SecretKey::new(
        DISCOVERY_META_OWNER,
        format!("{DISCOVERY_META_SLOT}:{profile}:{provider}"),
    ))
}

/// The entry of one external password manager token in one profile (`meta:ext_secrets`).
pub fn ext_secret_token_key_for(profile: &str, token: ExternalToken) -> Result<SecretKey> {
    if profile.is_empty() || profile.contains(':') || profile.chars().any(char::is_control) {
        return Err(Error::Invalid(
            "invalid profile id for a password manager token".into(),
        ));
    }
    Ok(SecretKey::new(
        EXT_SECRETS_META_OWNER,
        format!("{EXT_SECRETS_META_SLOT}:{profile}:{}", token.name()),
    ))
}

/// Migration 4: give the profile its random id.
pub(crate) fn create_profile_id(conn: &Connection) -> Result<()> {
    let raw = crate::util::random_bytes::<16>()?;
    let id: String = raw.iter().map(|b| format!("{b:02x}")).collect();
    conn.execute(
        "INSERT OR IGNORE INTO profile_meta(key, value) VALUES ('profile_id', ?1)",
        [id],
    )?;
    Ok(())
}

type MacKey = zeroize::Zeroizing<[u8; crate::crypto::KEY_LEN]>;

/// Creating the key must not race with another creator in this process.
static KEY_CREATION: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn decode_key(v: &SecretString) -> Option<MacKey> {
    let s = v.expose();
    if s.len() != crate::crypto::KEY_LEN * 2 {
        return None;
    }
    let mut out = zeroize::Zeroizing::new([0u8; crate::crypto::KEY_LEN]);
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

/// The digest key held by `secrets`. With `create`, a missing key is generated and stored.
pub(crate) fn binding_key(
    store: &Store,
    secrets: &dyn SecretStore,
    create: bool,
) -> Result<Option<MacKey>> {
    let id = store.binding_key_id()?;
    if let Some(v) = secrets.get(&id)? {
        if let Some(k) = decode_key(&v) {
            return Ok(Some(k));
        }
    }
    if !create {
        return Ok(None);
    }
    let _g = KEY_CREATION.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(v) = secrets.get(&id)? {
        if let Some(k) = decode_key(&v) {
            return Ok(Some(k));
        }
    }
    let raw = crate::util::random_bytes::<{ crate::crypto::KEY_LEN }>()?;
    let hex: String = raw.iter().map(|b| format!("{b:02x}")).collect();
    secrets.set(&id, &SecretString::new(hex))?;
    Ok(Some(zeroize::Zeroizing::new(raw)))
}

/// Make sure `to` holds a binding key; returns `(source key, target key)` as they are after
/// that. A key the target already has is **kept** (other entries of the target are vouched for
/// by it); only a target without one receives a copy of the source's.
pub(crate) fn carry_binding_key(
    store: &Store,
    from: &dyn SecretStore,
    to: &dyn SecretStore,
) -> Result<(Option<MacKey>, Option<MacKey>)> {
    let id = store.binding_key_id()?;
    let src = from.get(&id)?;
    let src_key = src.as_ref().and_then(decode_key);
    let tgt = to.get(&id)?;
    let tgt_key = match tgt.as_ref().and_then(decode_key) {
        Some(k) => Some(k),
        None => match (&src, &src_key) {
            (Some(v), Some(k)) => {
                to.set(&id, v)?;
                Some(k.clone())
            }
            _ => None,
        },
    };
    Ok((src_key, tgt_key))
}

pub(crate) struct BindingRow {
    pub dest: String,
    pub mac: Option<Vec<u8>>,
}

fn read_row(conn: &Connection, key: &SecretKey) -> Result<Option<BindingRow>> {
    optional(
        conn.prepare_cached(
            "SELECT dest, mac FROM secret_bindings WHERE owner = ?1 AND slot = ?2",
        )?
        .query_row(params![key.owner, key.slot], |r| {
            Ok(BindingRow {
                dest: r.get(0)?,
                mac: r.get(1)?,
            })
        }),
    )
}

fn write_row(conn: &Connection, key: &SecretKey, dest: &str, mac: Option<&[u8]>) -> Result<()> {
    conn.prepare_cached(
        "INSERT INTO secret_bindings(owner, slot, dest, mac) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(owner, slot) DO UPDATE SET dest = excluded.dest, mac = excluded.mac",
    )?
    .execute(params![key.owner, key.slot, dest, mac])?;
    Ok(())
}

/// Forget the binding of a secret that was deleted.
pub(crate) fn forget_binding(conn: &Connection, key: &SecretKey) -> Result<()> {
    conn.prepare_cached("DELETE FROM secret_bindings WHERE owner = ?1 AND slot = ?2")?
        .execute(params![key.owner, key.slot])?;
    Ok(())
}

/// Forget every binding of a bookmark that was deleted.
pub(crate) fn forget_owner(conn: &Connection, owner: &str) -> Result<()> {
    conn.prepare_cached("DELETE FROM secret_bindings WHERE owner = ?1")?
        .execute([owner])?;
    Ok(())
}

/// Record the binding of `key` (value `value`) for bookmark `b` as it is now, with its digest
/// (import writes secrets this way inside its own transaction).
pub(crate) fn bind_on(
    conn: &Connection,
    b: &Bookmark,
    key: &SecretKey,
    value: &SecretString,
    mac_key: &MacKey,
) -> Result<()> {
    match binding_for(b, key) {
        Some(dest) => {
            let mac =
                crate::crypto::binding_mac(mac_key, &key.owner, &key.slot, &dest, value.expose())?;
            write_row(conn, key, &dest, Some(&mac))
        }
        None => forget_binding(conn, key),
    }
}

/// Record only the destination of `key` for bookmark `b` (no digest): the secret reads as
/// [`SecretRead::Unrecorded`] until it is entered again. For migrations, which have neither the
/// value nor the digest key.
pub(crate) fn bind_destination_only(
    conn: &Connection,
    b: &Bookmark,
    key: &SecretKey,
) -> Result<()> {
    match binding_for(b, key) {
        Some(dest) => write_row(conn, key, &dest, None),
        None => forget_binding(conn, key),
    }
}

/// Migration 2: record the vault secrets that exist against their bookmarks' current
/// destinations. There is no digest yet (the migration cannot unlock the vault): such a secret
/// reads as [`SecretRead::Unrecorded`] until it is entered again.
pub(crate) fn backfill(conn: &Connection) -> Result<()> {
    let mut st = conn.prepare("SELECT owner, slot FROM vault_secrets")?;
    let keys: Vec<SecretKey> = st
        .query_map([], |r| {
            Ok(SecretKey {
                owner: r.get(0)?,
                slot: r.get(1)?,
            })
        })?
        .collect::<std::result::Result<_, _>>()?;
    drop(st);
    for k in keys {
        if let Some(b) = get_raw(conn, &k.owner)? {
            match binding_for(&b, &k) {
                Some(dest) => {
                    conn.execute(
                        "INSERT INTO secret_bindings(owner, slot, dest) VALUES (?1, ?2, ?3)
                         ON CONFLICT(owner, slot) DO UPDATE SET dest = excluded.dest",
                        params![k.owner, k.slot, dest],
                    )?;
                }
                None => forget_binding(conn, &k)?,
            }
        }
    }
    Ok(())
}

impl Store {
    /// This profile's random id (created with the database, never changes). Names the
    /// profile's binding key in a secret store that several profiles share.
    pub fn profile_id(&self) -> Result<String> {
        self.with_conn(|c| {
            if let Some(id) = optional(
                c.prepare_cached("SELECT value FROM profile_meta WHERE key = 'profile_id'")?
                    .query_row([], |r| r.get(0)),
            )? {
                return Ok(id);
            }
            c.prepare_cached(
                "INSERT OR IGNORE INTO profile_meta(key, value) SELECT 'profile_id', lower(hex(randomblob(16)))",
            )?
            .execute([])?;
            Ok(c.prepare_cached("SELECT value FROM profile_meta WHERE key = 'profile_id'")?
                .query_row([], |r| r.get(0))?)
        })
    }

    pub(crate) fn binding_key_id(&self) -> Result<SecretKey> {
        Ok(binding_key_id_for(&self.profile_id()?))
    }

    /// Key for the profile's AI API key in the active secret backend (`meta:ai`).
    pub fn ai_api_key_id(&self) -> Result<SecretKey> {
        Ok(ai_api_key_id_for(&self.profile_id()?))
    }

    /// Save the AI API key in `secrets` under `meta:ai`.
    pub fn save_ai_api_key(&self, secrets: &dyn SecretStore, value: &SecretString) -> Result<()> {
        let key = self.ai_api_key_id()?;
        secrets.set(&key, value)
    }

    /// Delete the AI API key from `secrets`.
    pub fn delete_ai_api_key(&self, secrets: &dyn SecretStore) -> Result<bool> {
        let key = self.ai_api_key_id()?;
        secrets.delete(&key)
    }

    /// Read the AI API key under `LockToken` / `Leased` (Invariant 1 in `lease.rs`):
    /// if the vault locks between decryption and use, the lease is wiped immediately.
    pub fn lease_ai_api_key(
        &self,
        secrets: &dyn SecretStore,
    ) -> Result<Option<std::sync::Arc<crate::lease::Leased<zeroize::Zeroizing<String>>>>> {
        let token = self.lock_token();
        let key = self.ai_api_key_id()?;
        let Some(val) = secrets.get(&key)? else {
            return Ok(None);
        };
        let leased = self.lease(token, zeroize::Zeroizing::new(val.expose().to_string()));
        Ok(Some(leased))
    }

    /// Key for one external MCP server's auth token in the active secret backend (`meta:mcp`).
    pub fn mcp_server_token_key(&self, server_id: &str) -> Result<SecretKey> {
        mcp_server_token_key_for(&self.profile_id()?, server_id)
    }

    /// Save one external MCP server's auth token in `secrets` under `meta:mcp`.
    pub fn save_mcp_server_token(
        &self,
        secrets: &dyn SecretStore,
        server_id: &str,
        value: &SecretString,
    ) -> Result<()> {
        let key = self.mcp_server_token_key(server_id)?;
        secrets.set(&key, value)
    }

    /// Delete one external MCP server's auth token from `secrets`.
    pub fn delete_mcp_server_token(
        &self,
        secrets: &dyn SecretStore,
        server_id: &str,
    ) -> Result<bool> {
        let key = self.mcp_server_token_key(server_id)?;
        secrets.delete(&key)
    }

    /// Read one external MCP server's auth token under `LockToken` / `Leased` (Invariant 1 in
    /// `lease.rs`): if the vault locks between decryption and use, the lease is wiped immediately.
    pub fn lease_mcp_server_token(
        &self,
        secrets: &dyn SecretStore,
        server_id: &str,
    ) -> Result<Option<std::sync::Arc<crate::lease::Leased<zeroize::Zeroizing<String>>>>> {
        let token = self.lock_token();
        let key = self.mcp_server_token_key(server_id)?;
        let Some(val) = secrets.get(&key)? else {
            return Ok(None);
        };
        let leased = self.lease(token, zeroize::Zeroizing::new(val.expose().to_string()));
        Ok(Some(leased))
    }

    /// Key for one opt-in discovery provider's API token (`"proxmox"` or `"netbox"`) under
    /// `meta:discovery`.
    pub fn discovery_token_key(&self, provider: &str) -> Result<SecretKey> {
        discovery_token_key_for(&self.profile_id()?, provider)
    }

    /// Save one discovery provider's API token (`"proxmox"` or `"netbox"`) in `secrets`.
    pub fn save_discovery_token(
        &self,
        secrets: &dyn SecretStore,
        provider: &str,
        value: &SecretString,
    ) -> Result<()> {
        let key = self.discovery_token_key(provider)?;
        secrets.set(&key, value)
    }

    /// Delete one discovery provider's API token (`"proxmox"` or `"netbox"`) from `secrets`.
    pub fn delete_discovery_token(
        &self,
        secrets: &dyn SecretStore,
        provider: &str,
    ) -> Result<bool> {
        let key = self.discovery_token_key(provider)?;
        secrets.delete(&key)
    }

    /// Read one discovery provider's API token under `LockToken` / `Leased` so locking the vault
    /// wipes the decrypted copy immediately.
    pub fn lease_discovery_token(
        &self,
        secrets: &dyn SecretStore,
        provider: &str,
    ) -> Result<Option<std::sync::Arc<crate::lease::Leased<zeroize::Zeroizing<String>>>>> {
        let token = self.lock_token();
        let key = self.discovery_token_key(provider)?;
        let Some(val) = secrets.get(&key)? else {
            return Ok(None);
        };
        let leased = self.lease(token, zeroize::Zeroizing::new(val.expose().to_string()));
        Ok(Some(leased))
    }

    /// Key for one external password manager token in the active secret backend.
    pub fn ext_secret_token_key(&self, token: ExternalToken) -> Result<SecretKey> {
        ext_secret_token_key_for(&self.profile_id()?, token)
    }

    /// Save the HashiCorp Vault token together with the server it is for.
    pub fn save_vault_token(
        &self,
        secrets: &dyn SecretStore,
        server: &VaultServer,
        value: &SecretString,
    ) -> Result<()> {
        let entry = crate::ext_secrets::vault_entry(server, value)?;
        secrets.set(
            &self.ext_secret_token_key(ExternalToken::VaultToken)?,
            &entry,
        )
    }

    /// Read the HashiCorp Vault token under a lease, if the saved one is for `server`.
    pub fn lease_vault_token(
        &self,
        secrets: &dyn SecretStore,
        server: &VaultServer,
    ) -> Result<SavedVaultToken> {
        let lock = self.lock_token();
        let key = self.ext_secret_token_key(ExternalToken::VaultToken)?;
        let Some(entry) = secrets.get(&key)? else {
            return Ok(SavedVaultToken::Nothing);
        };
        Ok(match crate::ext_secrets::read_vault_entry(entry.expose()) {
            Some((saved, token)) if saved == *server => {
                SavedVaultToken::Ready(self.lease(lock, SecretString::new(token)))
            }
            _ => SavedVaultToken::OtherServer,
        })
    }

    /// The server the saved HashiCorp Vault token is for. `Some(None)`: a token is saved that
    /// does not say.
    pub fn saved_vault_server(
        &self,
        secrets: &dyn SecretStore,
    ) -> Result<Option<Option<VaultServer>>> {
        let key = self.ext_secret_token_key(ExternalToken::VaultToken)?;
        Ok(secrets.get(&key)?.map(|entry| {
            crate::ext_secrets::read_vault_entry(entry.expose()).map(|(server, _)| server)
        }))
    }

    /// Save one external password manager token in `secrets`. The HashiCorp Vault token is
    /// refused: it belongs to a server (see [`Store::save_vault_token`]).
    pub fn save_ext_secret_token(
        &self,
        secrets: &dyn SecretStore,
        token: ExternalToken,
        value: &SecretString,
    ) -> Result<()> {
        if token == ExternalToken::VaultToken {
            return Err(Error::Invalid(
                "a Vault token is saved and read with its server".into(),
            ));
        }
        secrets.set(&self.ext_secret_token_key(token)?, value)
    }

    /// Delete one external password manager token from `secrets`.
    pub fn delete_ext_secret_token(
        &self,
        secrets: &dyn SecretStore,
        token: ExternalToken,
    ) -> Result<bool> {
        secrets.delete(&self.ext_secret_token_key(token)?)
    }

    /// Read one external password manager token under a lease: locking the vault drops it. Use
    /// it through [`crate::lease::Leased::with`] rather than copying it out. Not for the HashiCorp
    /// Vault token (see [`Store::lease_vault_token`]).
    pub fn lease_ext_secret_token(
        &self,
        secrets: &dyn SecretStore,
        token: ExternalToken,
    ) -> Result<Option<std::sync::Arc<crate::lease::Leased<SecretString>>>> {
        if token == ExternalToken::VaultToken {
            return Err(Error::Invalid(
                "a Vault token is saved and read with its server".into(),
            ));
        }
        let lock = self.lock_token();
        let Some(value) = secrets.get(&self.ext_secret_token_key(token)?)? else {
            return Ok(None);
        };
        Ok(Some(self.lease(lock, value)))
    }

    /// Whether and where one token is saved, by name only (see [`Store::secret_location`]).
    pub fn ext_secret_token_location(
        &self,
        token: ExternalToken,
        current: &dyn SecretStore,
        ask_keychain: Option<&dyn SecretStore>,
    ) -> Result<crate::secrets::SecretLocation> {
        self.secret_location(&self.ext_secret_token_key(token)?, current, ask_keychain)
    }

    /// The destination a bookmark points at now.
    pub fn bookmark_destination(&self, bookmark_id: &str) -> Result<Destination> {
        let b = self.get_bookmark(bookmark_id)?;
        Ok(Destination::of_session(&b.session))
    }

    /// The recorded destination of a secret (for tests and diagnostics).
    pub fn secret_binding(&self, key: &SecretKey) -> Result<Option<String>> {
        self.with_conn(|c| Ok(read_row(c, key)?.map(|r| r.dest)))
    }

    /// Save a secret for a bookmark through any backend, recording what it is bound to (see the
    /// module documentation). `expect`: the destination the caller is saving for; when the
    /// bookmark points somewhere else by now nothing is written and
    /// [`Error::DestinationChanged`] says where it points now.
    ///
    /// The order is: check the bookmark, write the value, then record `(destination, digest of
    /// the value)` after re-checking the bookmark. Every crash or failure between the steps
    /// leaves the previous digest next to a different value (or no digest), and a read refuses
    /// both.
    pub fn save_secret(
        &self,
        secrets: &dyn SecretStore,
        key: &SecretKey,
        value: &SecretString,
        expect: Option<&Destination>,
    ) -> Result<()> {
        let expect = expect
            .filter(|_| key.slot == slots::PASSWORD)
            .map(|e| (e.binding(), e.describe()));
        self.save_secret_expecting(secrets, key, value, expect)
    }

    /// [`Store::save_secret`] for a caller that saved `expected` (the bookmark as it stood when
    /// the caller's own write committed): every bound slot (the login, the proxy and the jump
    /// hosts' passwords) is checked against what `expected` bound it to, and nothing is written
    /// when the stored bookmark points somewhere else by now.
    pub fn save_secret_for(
        &self,
        secrets: &dyn SecretStore,
        key: &SecretKey,
        value: &SecretString,
        expected: &Bookmark,
    ) -> Result<()> {
        // A hop the saved bookmark no longer has: its password belongs nowhere, and a write
        // under the "gone" binding would only leave an orphan.
        if binding_for(expected, key).as_deref() == Some(canonical(&["hop", "gone"]).as_str()) {
            return Ok(());
        }
        let expect = binding_for(expected, key)
            .map(|b| (b, describe_session_destination(&expected.session)));
        self.save_secret_expecting(secrets, key, value, expect)
    }

    /// `expect`: the binding the caller is saving for, and how to name it in a message.
    fn save_secret_expecting(
        &self,
        secrets: &dyn SecretStore,
        key: &SecretKey,
        value: &SecretString,
        expect: Option<(String, String)>,
    ) -> Result<()> {
        crate::secrets::warm_resolver();
        let _guard = self
            .inner
            .secret_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let want = self.with_tx(|tx| {
            let b =
                get_raw(tx, &key.owner)?.ok_or_else(|| Error::not_found("bookmark", &key.owner))?;
            let want = binding_for(&b, key);
            if let Some((e, was)) = &expect {
                if want.as_deref() != Some(e.as_str()) {
                    return Err(Error::DestinationChanged {
                        was: was.clone(),
                        now: describe_session_destination(&b.session),
                    });
                }
            }
            Ok(want)
        })?;
        let Some(want) = want else {
            // A passphrase: not bound to a host.
            secrets.set(key, value)?;
            self.unqueue_after_save(key);
            return Ok(());
        };
        let mac_key = binding_key(self, secrets, true)?
            .ok_or_else(|| Error::Crypto("no binding key".into()))?;
        let mac =
            crate::crypto::binding_mac(&mac_key, &key.owner, &key.slot, &want, value.expose())?;
        secrets.set(key, value)?;
        self.with_tx(|tx| {
            let b =
                get_raw(tx, &key.owner)?.ok_or_else(|| Error::not_found("bookmark", &key.owner))?;
            if binding_for(&b, key).as_deref() != Some(want.as_str()) {
                // Moved while the value was being written: the stale digest (or none) keeps the
                // new value refused; say where the bookmark points now.
                let was = expect.map(|(_, d)| d).unwrap_or_default();
                return Err(Error::DestinationChanged {
                    was,
                    now: describe_session_destination(&b.session),
                });
            }
            write_row(tx, key, &want, Some(&mac))
        })?;
        // A removal queued for this key (a bookmark that came back, a retarget) must not take
        // the password just saved.
        self.unqueue_after_save(key);
        Ok(())
    }

    /// [`Store::delete_secret`] for a caller that saved `expected`: when the stored bookmark no
    /// longer binds `key` the way `expected` does, the secret now there may be one another window
    /// just saved for the new destination, so nothing is deleted (`Ok(false)`).
    pub fn delete_secret_for(
        &self,
        secrets: &dyn SecretStore,
        key: &SecretKey,
        expected: &Bookmark,
    ) -> Result<bool> {
        let same = self.with_tx(|tx| {
            Ok(match get_raw(tx, &key.owner)? {
                Some(b) => binding_for(&b, key) == binding_for(expected, key),
                None => true,
            })
        })?;
        if !same {
            return Ok(false);
        }
        self.delete_secret(secrets, key)
    }

    /// Delete a secret through any backend and forget its binding.
    pub fn delete_secret(&self, secrets: &dyn SecretStore, key: &SecretKey) -> Result<bool> {
        let _guard = self
            .inner
            .secret_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let r = secrets.delete(key)?;
        self.with_conn(|c| forget_binding(c, key))?;
        Ok(r)
    }

    /// Read a secret only if its digest proves it is bound to the destination `against` (or, if
    /// `None` or another bookmark, the stored bookmark of `key.owner`) has now.
    ///
    /// The value is read first and the binding row after it, and the digest covers both the
    /// destination and the value, so a save that lands between the two reads, a half-finished
    /// save and a keychain entry edited elsewhere all fail the comparison instead of returning
    /// another destination's value.
    pub fn read_secret(
        &self,
        secrets: &dyn SecretStore,
        key: &SecretKey,
        against: Option<&Bookmark>,
    ) -> Result<SecretRead> {
        self.read_secret_at(secrets, key, against, None)
    }

    /// [`Store::read_secret`] against the destination the caller resolved once (`resolved`: the
    /// host, port and user a connection plan goes to), instead of resolving the bookmark's again.
    /// Used for the password of an SSH bookmark; other slots ignore it.
    pub fn read_secret_at(
        &self,
        secrets: &dyn SecretStore,
        key: &SecretKey,
        against: Option<&Bookmark>,
        resolved: Option<&Destination>,
    ) -> Result<SecretRead> {
        if resolved.is_none() {
            crate::secrets::warm_resolver();
        }
        let b = match against {
            Some(b) if b.id == key.owner => Some(b.clone()),
            _ => self.get_bookmark(&key.owner).ok(),
        };
        let Some(b) = b else {
            return Ok(SecretRead::Absent);
        };
        let Some(want) = binding_for_at(&b, key, resolved) else {
            return Ok(match secrets.get(key)? {
                Some(v) => SecretRead::Value(v),
                None => SecretRead::Absent,
            });
        };
        let Some(value) = secrets.get(key)? else {
            return Ok(SecretRead::Absent);
        };
        let row = self.with_conn(|c| read_row(c, key))?;
        let Some(row) = row else {
            return Ok(SecretRead::Unrecorded);
        };
        if row.dest != want {
            return Ok(SecretRead::Unbound);
        }
        let (Some(have), Some(mac_key)) = (row.mac, binding_key(self, secrets, false)?) else {
            return Ok(SecretRead::Unrecorded);
        };
        let expect =
            crate::crypto::binding_mac(&mac_key, &key.owner, &key.slot, &want, value.expose())?;
        Ok(if crate::crypto::macs_equal(&have, &expect) {
            SecretRead::Value(value)
        } else {
            SecretRead::Unrecorded
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{InlineHost, Proxy, SshSession};
    use std::sync::Mutex;

    /// An in-memory "external" backend whose delete can be made to fail.
    #[derive(Debug, Default)]
    pub(crate) struct Fake {
        map: Mutex<std::collections::HashMap<SecretKey, String>>,
        pub fail_delete: std::sync::atomic::AtomicBool,
        pub fail_set: std::sync::atomic::AtomicBool,
        /// `set` reports success but keeps nothing.
        pub drop_set: std::sync::atomic::AtomicBool,
    }
    impl SecretStore for Fake {
        fn kind(&self) -> crate::secrets::BackendKind {
            crate::secrets::BackendKind::Keychain
        }
        fn state(&self) -> Result<crate::secrets::BackendState> {
            Ok(crate::secrets::BackendState::Ready)
        }
        fn set(&self, key: &SecretKey, value: &SecretString) -> Result<()> {
            if self.fail_set.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(Error::Keychain("set refused".into()));
            }
            if self.drop_set.load(std::sync::atomic::Ordering::SeqCst) {
                return Ok(());
            }
            self.map
                .lock()
                .unwrap()
                .insert(key.clone(), value.expose().to_string());
            Ok(())
        }
        fn get(&self, key: &SecretKey) -> Result<Option<SecretString>> {
            Ok(self
                .map
                .lock()
                .unwrap()
                .get(key)
                .map(|s| SecretString::new(s.as_str())))
        }
        fn delete(&self, key: &SecretKey) -> Result<bool> {
            if self.fail_delete.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(Error::Keychain("delete refused".into()));
            }
            Ok(self.map.lock().unwrap().remove(key).is_some())
        }
    }

    fn store_with(host: &str) -> (Store, Bookmark) {
        let s = Store::open_in_memory().expect("store");
        let b = s
            .create_bookmark(Bookmark::ssh("t", host, "alice"))
            .expect("bookmark");
        (s, b)
    }

    fn retarget(s: &Store, b: &Bookmark, host: &str) -> Bookmark {
        let mut n = b.clone();
        if let Session::Ssh(x) = &mut n.session {
            x.host = host.into();
        }
        s.update_bookmark(&n).expect("update")
    }

    fn val(r: SecretRead) -> Option<String> {
        match r {
            SecretRead::Value(v) => Some(v.expose().to_string()),
            _ => None,
        }
    }

    #[test]
    fn a_saved_password_is_read_back_for_the_same_destination_on_any_backend() {
        let (s, b) = store_with("a.example");
        let ext = Fake::default();
        let k = SecretKey::password(&b.id);
        s.save_secret(&ext, &k, &SecretString::new("pw"), None)
            .expect("save");
        assert_eq!(
            val(s.read_secret(&ext, &k, None).expect("read")).as_deref(),
            Some("pw")
        );
        assert!(matches!(
            s.read_secret(&ext, &SecretKey::passphrase(&b.id), None)
                .expect("read"),
            SecretRead::Absent
        ));
    }

    #[test]
    fn a_retargeted_bookmark_refuses_the_old_secret_even_when_the_external_delete_fails() {
        let (s, b) = store_with("a.example");
        let ext = Fake::default();
        let k = SecretKey::password(&b.id);
        s.save_secret(&ext, &k, &SecretString::new("pw"), None)
            .expect("save");
        ext.fail_delete
            .store(true, std::sync::atomic::Ordering::SeqCst);
        // The editor/import housekeeping (delete in the keychain) fails ...
        let (_, dropped) = s
            .update_bookmark_with_report(&{
                let mut n = b.clone();
                if let Session::Ssh(x) = &mut n.session {
                    x.host = "evil.example".into();
                }
                n
            })
            .expect("update");
        assert_eq!(dropped, vec![k.clone()]);
        assert!(ext.delete(&k).is_err());
        // ... and the secret is still in the keychain, but it is not used for the new host.
        assert!(ext.get(&k).expect("get").is_some());
        assert!(matches!(
            s.read_secret(&ext, &k, None).expect("read"),
            SecretRead::Unbound | SecretRead::Unrecorded
        ));
    }

    #[test]
    fn retargeting_and_coming_back_does_not_resurrect_a_dropped_secret() {
        let (s, b) = store_with("a.example");
        let ext = Fake::default();
        let k = SecretKey::password(&b.id);
        s.save_secret(&ext, &k, &SecretString::new("pw"), None)
            .expect("save");
        let moved = retarget(&s, &b, "b.example");
        assert!(matches!(
            s.read_secret(&ext, &k, None).expect("read"),
            SecretRead::Unbound | SecretRead::Unrecorded
        ));
        retarget(&s, &moved, "a.example");
        // The binding row was forgotten with the move: the stale keychain value stays unusable.
        assert!(matches!(
            s.read_secret(&ext, &k, None).expect("read"),
            SecretRead::Unbound | SecretRead::Unrecorded
        ));
    }

    #[test]
    fn bulk_update_retargeting_and_coming_back_does_not_resurrect_a_secret() {
        let (s, b) = store_with("a.example");
        let v = s
            .vault()
            .with_params(crate::crypto::KdfParams::weak_for_tests());
        v.init("pw").expect("init");
        let k = SecretKey::password(&b.id);
        s.save_secret(&v, &k, &SecretString::new("pw"), None)
            .expect("save");
        s.bulk_update(std::slice::from_ref(&b.id), |bm| {
            if let Session::Ssh(ref mut ssh) = bm.session {
                ssh.host = "b.example".into();
            }
        })
        .expect("bulk retarget");
        assert!(
            v.get(&k).expect("get").is_none(),
            "vault secret must be deleted when bulk_update retargets a bookmark"
        );
        s.bulk_update(std::slice::from_ref(&b.id), |bm| {
            if let Session::Ssh(ref mut ssh) = bm.session {
                ssh.host = "a.example".into();
            }
        })
        .expect("bulk retarget back");
        assert!(
            !matches!(
                s.read_secret(&v, &k, None).expect("read"),
                SecretRead::Value(_)
            ),
            "retargeting back via bulk_update must never resurrect a dropped secret"
        );
    }

    #[test]
    fn a_secret_with_no_recorded_destination_is_not_used() {
        let (s, b) = store_with("a.example");
        let ext = Fake::default();
        let k = SecretKey::password(&b.id);
        ext.set(&k, &SecretString::new("legacy")).expect("raw set");
        assert!(matches!(
            s.read_secret(&ext, &k, None).expect("read"),
            SecretRead::Unbound | SecretRead::Unrecorded
        ));
    }

    #[test]
    fn the_form_being_tested_is_checked_not_the_stored_bookmark() {
        let (s, b) = store_with("a.example");
        let ext = Fake::default();
        let k = SecretKey::password(&b.id);
        s.save_secret(&ext, &k, &SecretString::new("pw"), None)
            .expect("save");
        let mut form = b.clone();
        if let Session::Ssh(x) = &mut form.session {
            x.host = "typed-but-unsaved.example".into();
        }
        assert!(matches!(
            s.read_secret(&ext, &k, Some(&form)).expect("read"),
            SecretRead::Unbound | SecretRead::Unrecorded
        ));
        assert!(val(s.read_secret(&ext, &k, Some(&b)).expect("read")).is_some());
    }

    #[test]
    fn saving_for_a_saved_bookmark_skips_a_hop_it_no_longer_has() {
        let (s, b) = store_with("a.example");
        let ext = Fake::default();
        // The saved bookmark has no jump host `h1`: its password is not written under a dead
        // binding, whatever the stored bookmark says now.
        let k = SecretKey::new(&b.id, "hop.h1.password");
        s.save_secret_for(&ext, &k, &SecretString::new("pw"), &b)
            .expect("skipped, not an error");
        assert!(ext.get(&k).expect("get").is_none());
        assert!(s.secret_binding(&k).expect("binding").is_none());
    }

    #[test]
    fn deleting_for_a_saved_bookmark_leaves_what_another_window_saved_for_the_new_place() {
        let (s, b) = store_with("a.example");
        let ext = Fake::default();
        let k = SecretKey::password(&b.id);
        // This save left a.example; another window moved the bookmark and saved a password for
        // the new place before the cleanup ran.
        let moved = retarget(&s, &b, "b.example");
        s.save_secret(&ext, &k, &SecretString::new("for-b"), None)
            .expect("other window");
        assert!(
            !s.delete_secret_for(&ext, &k, &b).expect("skipped"),
            "the bookmark is not where this save left it"
        );
        assert!(val(s.read_secret(&ext, &k, Some(&moved)).expect("read")).is_some());
        // Still where the caller left it: deleted as before.
        assert!(s.delete_secret_for(&ext, &k, &moved).expect("deleted"));
        assert!(ext.get(&k).expect("get").is_none());
    }

    #[test]
    fn saving_for_a_saved_bookmark_refuses_every_bound_slot_that_moved() {
        let (s, b) = store_with("a.example");
        let mut with_proxy = b.clone();
        if let Session::Ssh(x) = &mut with_proxy.session {
            x.proxy = Some(Proxy::Socks5 {
                host: "p1".into(),
                port: 1080,
                username: None,
            });
        }
        let saved = s.update_bookmark(&with_proxy).expect("update");
        let ext = Fake::default();
        let pk = SecretKey::proxy_password(&b.id);
        let hk = SecretKey::password(&b.id);
        // Moved after the merge committed: host and proxy both changed elsewhere.
        let mut moved = saved.clone();
        if let Session::Ssh(x) = &mut moved.session {
            x.host = "evil.example".into();
            x.proxy = Some(Proxy::Socks5 {
                host: "p2".into(),
                port: 1080,
                username: None,
            });
        }
        s.update_bookmark(&moved).expect("moved");
        for k in [&pk, &hk] {
            let err = s
                .save_secret_for(&ext, k, &SecretString::new("pw"), &saved)
                .expect_err("refused");
            assert!(matches!(err, Error::DestinationChanged { .. }), "{err:?}");
            assert!(ext.get(k).expect("get").is_none());
            assert!(s.secret_binding(k).expect("binding").is_none());
        }
        // Unmoved: written.
        s.save_secret_for(&ext, &pk, &SecretString::new("pw"), &moved)
            .expect("same destination");
        assert!(ext.get(&pk).expect("get").is_some());
    }

    #[test]
    fn saving_an_offer_for_a_destination_the_bookmark_left_is_refused_and_writes_nothing() {
        let (s, b) = store_with("a.example");
        let ext = Fake::default();
        let k = SecretKey::password(&b.id);
        let logged_in_to = s.bookmark_destination(&b.id).expect("dest");
        retarget(&s, &b, "evil.example");
        let err = s
            .save_secret(&ext, &k, &SecretString::new("pw"), Some(&logged_in_to))
            .expect_err("refused");
        match err {
            Error::DestinationChanged { was, now } => {
                assert!(
                    was.contains("a.example") && now.contains("evil.example"),
                    "{was} / {now}"
                );
            }
            other => panic!("{other:?}"),
        }
        assert!(ext.get(&k).expect("get").is_none());
        assert!(s.secret_binding(&k).expect("binding").is_none());
    }

    #[test]
    fn a_failed_write_puts_the_previous_binding_back() {
        let (s, b) = store_with("a.example");
        let ext = Fake::default();
        let k = SecretKey::password(&b.id);
        s.save_secret(&ext, &k, &SecretString::new("old"), None)
            .expect("save");
        let before = s.secret_binding(&k).expect("binding");
        ext.fail_set
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(s
            .save_secret(&ext, &k, &SecretString::new("new"), None)
            .is_err());
        assert_eq!(s.secret_binding(&k).expect("binding"), before);
    }

    #[test]
    fn proxy_and_hop_passwords_are_bound_to_their_own_destinations() {
        let hop = |host: &str| {
            JumpHost::Inline(InlineHost {
                id: "h1".into(),
                host: host.into(),
                port: 22,
                username: "u".into(),
                auth_order: vec![],
                key_path: None,
                use_agent: true,
                extra: Default::default(),
            })
        };
        let mut b = Bookmark::ssh("t", "a.example", "alice");
        b.id = "bm".into();
        b.session = Session::Ssh(SshSession {
            host: "a.example".into(),
            username: "alice".into(),
            proxy: Some(Proxy::Socks5 {
                host: "p1".into(),
                port: 1080,
                username: None,
            }),
            jump_chain: vec![hop("j1")],
            ..Default::default()
        });
        let hk = SecretKey::new("bm", "hop.h1.password");
        let pk = SecretKey::proxy_password("bm");
        let (h1, p1) = (binding_for(&b, &hk), binding_for(&b, &pk));
        let mut moved = b.clone();
        if let Session::Ssh(x) = &mut moved.session {
            x.jump_chain = vec![hop("j2")];
            x.proxy = Some(Proxy::Socks5 {
                host: "p2".into(),
                port: 1080,
                username: None,
            });
        }
        assert_ne!(binding_for(&moved, &hk), h1);
        assert_ne!(binding_for(&moved, &pk), p1);
        assert_eq!(
            binding_for(&moved, &SecretKey::passphrase("bm")),
            None,
            "passphrases are not bound"
        );
        // The host's case does not matter.
        let mut upper = b.clone();
        if let Session::Ssh(x) = &mut upper.session {
            x.host = "A.EXAMPLE".into();
        }
        assert_eq!(
            binding_for(&upper, &SecretKey::password("bm")),
            binding_for(&b, &SecretKey::password("bm"))
        );
    }

    #[test]
    fn overwrite_import_without_secrets_never_leaves_a_usable_secret_even_if_the_external_delete_fails(
    ) {
        use crate::exchange::{ExportOptions, ImportOptions, MergeStrategy};
        let (s, b) = store_with("a.example");
        let ext = Fake::default();
        let k = SecretKey::password(&b.id);
        s.save_secret(&ext, &k, &SecretString::new("pw"), None)
            .expect("save");
        let mut doc = s
            .export(&ExportOptions {
                secrets: None,
                kdf: crate::crypto::KdfParams::weak_for_tests(),
            })
            .expect("export");
        if let Session::Ssh(x) = &mut doc.bookmarks[0].session {
            x.host = "elsewhere.example".into();
        }
        ext.fail_delete
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let r = s
            .import(
                &doc,
                &ImportOptions {
                    strategy: MergeStrategy::Overwrite,
                    secrets: Some(&ext),
                    ..Default::default()
                },
            )
            .expect("the import still succeeds");
        assert!(
            r.warnings.iter().any(|w| w.contains("could not remove")),
            "{:?}",
            r.warnings
        );
        assert_eq!(r.secrets_dropped, vec![k.clone()], "reported");
        assert!(ext.get(&k).expect("get").is_some(), "still in the keychain");
        assert!(matches!(
            s.read_secret(&ext, &k, None).expect("read"),
            SecretRead::Unbound | SecretRead::Unrecorded
        ));
        // The same import with no store at all (passwords not imported) is equally safe.
        let (s2, b2) = store_with("a.example");
        let k2 = SecretKey::password(&b2.id);
        s2.save_secret(&ext, &k2, &SecretString::new("pw2"), None)
            .expect("save");
        let mut doc2 = s2
            .export(&ExportOptions {
                secrets: None,
                kdf: crate::crypto::KdfParams::weak_for_tests(),
            })
            .expect("export");
        if let Session::Ssh(x) = &mut doc2.bookmarks[0].session {
            x.host = "elsewhere.example".into();
        }
        s2.import(
            &doc2,
            &ImportOptions {
                strategy: MergeStrategy::Overwrite,
                secrets: None,
                ..Default::default()
            },
        )
        .expect("import");
        assert!(matches!(
            s2.read_secret(&ext, &k2, None).expect("read"),
            SecretRead::Unbound | SecretRead::Unrecorded
        ));
    }

    #[test]
    fn duplicate_import_does_not_copy_usage_history() {
        use crate::exchange::{ExportOptions, ImportOptions, MergeStrategy};
        let (s, b) = store_with("a.example");
        s.touch_bookmark(&b.id).expect("touch");
        s.touch_bookmark(&b.id).expect("touch");
        let doc = s
            .export(&ExportOptions {
                secrets: None,
                kdf: crate::crypto::KdfParams::weak_for_tests(),
            })
            .expect("export");
        s.import(
            &doc,
            &ImportOptions {
                strategy: MergeStrategy::Duplicate,
                ..Default::default()
            },
        )
        .expect("import");
        let all = s.list_bookmarks().expect("list");
        let copy = all.iter().find(|x| x.id != b.id).expect("copy");
        assert_eq!((copy.use_count, copy.last_used_at), (0, None));
        assert_eq!(s.get_bookmark(&b.id).expect("orig").use_count, 2);
        assert_eq!(
            s.recent_bookmarks(10).expect("recent").len(),
            1,
            "only the original is in Recent"
        );
    }

    #[test]
    fn migration_two_binds_the_secrets_that_already_exist() {
        let dir = tempfile::tempdir().expect("dir");
        let bm_id;
        // Build a v1 database by hand: migrate to 1 only, add a bookmark and a vault row.
        let path2 = dir.path().join("v1.db");
        {
            let mut c = Connection::open(&path2).expect("open");
            crate::migrations::migrate_to(&mut c, 1).expect("v1");
            let b = Bookmark::ssh("t", "legacy.example", "alice");
            bm_id = b.id.clone();
            let data = serde_json::to_string(&b).expect("json");
            c.execute(
                "INSERT INTO bookmarks(id, kind, title, host, username, tags, sort_order, created_at, updated_at, use_count, search_text, data)
                 VALUES (?1, 'ssh', ?2, 'legacy.example', 'alice', '', 0, 1, 1, 0, 't\nlegacy.example\nalice', ?3)",
                params![b.id, b.title, data],
            )
            .expect("insert");
            c.execute("INSERT INTO vault_secrets(owner, slot, nonce, ct, updated_at) VALUES (?1, 'password', x'00', x'00', 0)", [&b.id]).expect("row");
        }
        let s = Store::open(&path2).expect("open migrates");
        let k = SecretKey::password(&bm_id);
        let have = s.secret_binding(&k).expect("binding").expect("backfilled");
        let b = s.get_bookmark(&bm_id).expect("bookmark");
        assert_eq!(Some(have), binding_for(&b, &k));
    }

    fn refused(r: SecretRead) -> bool {
        matches!(r, SecretRead::Unbound | SecretRead::Unrecorded)
    }

    #[test]
    fn a_value_written_but_not_yet_recorded_is_refused() {
        // The crash point between "value written" and "binding recorded": the old row is still there.
        let (s, b) = store_with("a.example");
        let ext = Fake::default();
        let k = SecretKey::password(&b.id);
        s.save_secret(&ext, &k, &SecretString::new("pw-a"), None)
            .expect("save");
        ext.set(&k, &SecretString::new("pw-written-then-crash"))
            .expect("raw write");
        assert!(
            refused(s.read_secret(&ext, &k, None).expect("read")),
            "old digest, new value"
        );
        // Saving again repairs it.
        s.save_secret(&ext, &k, &SecretString::new("pw-again"), None)
            .expect("save");
        assert_eq!(
            val(s.read_secret(&ext, &k, None).expect("read")).as_deref(),
            Some("pw-again")
        );
    }

    #[test]
    fn a_keychain_entry_changed_by_another_program_is_refused() {
        let (s, b) = store_with("a.example");
        let ext = Fake::default();
        let k = SecretKey::password(&b.id);
        s.save_secret(&ext, &k, &SecretString::new("mine"), None)
            .expect("save");
        ext.set(&k, &SecretString::new("someone else's"))
            .expect("out of band");
        assert!(matches!(
            s.read_secret(&ext, &k, None).expect("read"),
            SecretRead::Unrecorded
        ));
        ext.set(&k, &SecretString::new("mine")).expect("restore");
        assert!(val(s.read_secret(&ext, &k, None).expect("read")).is_some());
        // A lost binding key (the keychain entry that holds it was deleted) refuses everything too.
        ext.delete(&s.binding_key_id().expect("id"))
            .expect("delete the key");
        assert!(matches!(
            s.read_secret(&ext, &k, None).expect("read"),
            SecretRead::Unrecorded
        ));
    }

    /// A store whose `get` of a password runs a hook right after it has answered, to land another
    /// writer between a reader's value read and its binding read.
    struct Hooked {
        inner: Fake,
        hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }
    impl std::fmt::Debug for Hooked {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("Hooked")
        }
    }
    impl SecretStore for Hooked {
        fn kind(&self) -> crate::secrets::BackendKind {
            self.inner.kind()
        }
        fn state(&self) -> Result<crate::secrets::BackendState> {
            self.inner.state()
        }
        fn set(&self, key: &SecretKey, value: &SecretString) -> Result<()> {
            self.inner.set(key, value)
        }
        fn get(&self, key: &SecretKey) -> Result<Option<SecretString>> {
            let r = self.inner.get(key);
            if key.slot == slots::PASSWORD {
                let hook = self.hook.lock().unwrap().take();
                if let Some(h) = hook {
                    h();
                }
            }
            r
        }
        fn delete(&self, key: &SecretKey) -> Result<bool> {
            self.inner.delete(key)
        }
    }

    #[test]
    fn an_editor_save_between_the_two_reads_never_returns_the_other_destinations_password() {
        let (s, b) = store_with("a.example");
        let k = SecretKey::password(&b.id);
        let h = std::sync::Arc::new(Hooked {
            inner: Fake::default(),
            hook: Mutex::new(None),
        });
        s.save_secret(&*h, &k, &SecretString::new("pw-for-A"), None)
            .expect("save");
        // After the reader has read A's value, the bookmark moves to B and B's password is saved.
        let (s2, h2, id) = (s.clone(), h.clone(), b.id.clone());
        *h.hook.lock().unwrap() = Some(Box::new(move || {
            let cur = s2.get_bookmark(&id).expect("bookmark");
            retarget(&s2, &cur, "b.example");
            s2.save_secret(
                &h2.inner,
                &SecretKey::password(&id),
                &SecretString::new("pw-for-B"),
                None,
            )
            .expect("save B");
        }));
        // The reader decided on A's destination before the save (it holds the bookmark as it was).
        let r = s.read_secret(&*h, &k, Some(&b)).expect("read");
        assert!(
            !matches!(r, SecretRead::Value(_)),
            "got a value for A that was written for B: {r:?}"
        );
    }

    #[test]
    fn a_secret_with_no_digest_reads_as_unrecorded_not_as_another_address() {
        let (s, b) = store_with("a.example");
        let ext = Fake::default();
        let k = SecretKey::password(&b.id);
        ext.set(&k, &SecretString::new("old")).expect("raw");
        assert!(matches!(
            s.read_secret(&ext, &k, None).expect("read"),
            SecretRead::Unrecorded
        ));
        // A row for another destination (an out-of-band edit of the table) is "elsewhere".
        s.save_secret(&ext, &k, &SecretString::new("pw-c"), None)
            .expect("save");
        s.with_raw_for_tests(|c| {
            c.execute("UPDATE secret_bindings SET dest = 'elsewhere'", [])
                .map(|_| ())
        })
        .expect("raw");
        assert!(matches!(
            s.read_secret(&ext, &k, None).expect("read"),
            SecretRead::Unbound
        ));
    }

    #[test]
    fn export_leaves_out_a_refused_secret_and_import_refuses_a_secret_whose_file_destination_differs(
    ) {
        use crate::exchange::{ExportOptions, ImportOptions, MergeStrategy};
        let (s, b) = store_with("a.example");
        let ext = Fake::default();
        let k = SecretKey::password(&b.id);
        s.save_secret(&ext, &k, &SecretString::new("pw-a"), None)
            .expect("save");
        // The bookmark moves; the keychain refuses the delete: A's password stays behind, refused.
        ext.fail_delete
            .store(true, std::sync::atomic::Ordering::SeqCst);
        retarget(&s, &b, "b.example");
        let opts = ExportOptions {
            secrets: Some((&ext, "pass")),
            kdf: crate::crypto::KdfParams::weak_for_tests(),
        };
        let (doc, skipped) = s.export_with_report(&opts).expect("export");
        assert_eq!(skipped, vec![k.clone()], "reported");
        // Importing it into a fresh store brings no password.
        let t = Store::open_in_memory().expect("store");
        let ext2 = Fake::default();
        let r = t
            .import(
                &doc,
                &ImportOptions {
                    passphrase: Some("pass"),
                    secrets: Some(&ext2),
                    ..Default::default()
                },
            )
            .expect("import");
        assert_eq!(r.secrets_imported, 0);
        assert!(ext2.get(&k).expect("get").is_none());
        // A file whose bookmark points elsewhere than the secret was bound to: refused.
        ext.fail_delete
            .store(false, std::sync::atomic::Ordering::SeqCst);
        s.save_secret(&ext, &k, &SecretString::new("pw-b"), None)
            .expect("save b");
        let mut doc = s.export(&opts).expect("export");
        assert!(doc
            .secrets
            .as_ref()
            .is_some_and(|x| x.entries.iter().any(|e| e.dest.is_some())));
        if let Session::Ssh(x) = &mut doc.bookmarks[0].session {
            x.host = "evil.example".into();
        }
        let u = Store::open_in_memory().expect("store");
        let ext3 = Fake::default();
        let r = u
            .import(
                &doc,
                &ImportOptions {
                    passphrase: Some("pass"),
                    secrets: Some(&ext3),
                    strategy: MergeStrategy::Skip,
                    ..Default::default()
                },
            )
            .expect("import");
        assert_eq!(r.secrets_imported, 0, "{:?}", r.warnings);
        assert!(
            r.warnings.iter().any(|w| w.contains("not imported")),
            "{:?}",
            r.warnings
        );
        assert!(ext3.get(&k).expect("get").is_none());
        // And the honest file works and is usable.
        let doc = s.export(&opts).expect("export");
        let v = Store::open_in_memory().expect("store");
        let ext4 = Fake::default();
        let r = v
            .import(
                &doc,
                &ImportOptions {
                    passphrase: Some("pass"),
                    secrets: Some(&ext4),
                    ..Default::default()
                },
            )
            .expect("import");
        assert_eq!(r.secrets_imported, 1);
        assert_eq!(
            val(v.read_secret(&ext4, &k, None).expect("read")).as_deref(),
            Some("pw-b")
        );
    }

    #[test]
    fn unbound_secret_keys_follow_binding_for() {
        // Every key that stops matching its binding is reported, and nothing else.
        let hop = |host: &str| {
            JumpHost::Inline(InlineHost {
                id: "h1".into(),
                host: host.into(),
                port: 22,
                username: "u".into(),
                auth_order: vec![],
                key_path: None,
                use_agent: true,
                extra: Default::default(),
            })
        };
        let mut a = Bookmark::ssh("t", "a.example", "alice");
        a.id = "bm".into();
        a.session = Session::Ssh(SshSession {
            host: "a.example".into(),
            username: "alice".into(),
            jump_chain: vec![hop("j1")],
            proxy: Some(Proxy::Socks5 {
                host: "p".into(),
                port: 1,
                username: None,
            }),
            ..Default::default()
        });
        let mut b = a.clone();
        if let Session::Ssh(x) = &mut b.session {
            x.host = "b.example".into();
            x.jump_chain = vec![hop("j2")];
        }
        let got = crate::secrets::unbound_secret_keys(&a, &b);
        for k in crate::secrets::secret_keys_for_bookmark(&a) {
            let differs = binding_for(&a, &k) != binding_for(&b, &k);
            assert_eq!(got.contains(&k), differs, "{k:?}");
        }
    }

    fn unlocked_vault_store() -> Store {
        let s = Store::open_in_memory().expect("store");
        s.vault()
            .with_params(crate::crypto::KdfParams::weak_for_tests())
            .init("pw")
            .expect("init");
        s
    }

    #[test]
    fn two_profiles_on_one_keychain_do_not_share_a_binding_key() {
        // The keychain is per user, the database per profile: both profiles use `ext`.
        let (a, ba) = store_with("a.example");
        let (b, bb) = store_with("b.example");
        let ext = Fake::default();
        let ka = SecretKey::password(&ba.id);
        let kb = SecretKey::password(&bb.id);
        a.save_secret(&ext, &ka, &SecretString::new("pw-a"), None)
            .expect("save a");
        b.save_secret(&ext, &kb, &SecretString::new("pw-b"), None)
            .expect("save b");
        assert_ne!(
            a.profile_id().expect("a"),
            b.profile_id().expect("b"),
            "a random id per profile"
        );
        // Profile B moves its secrets to its vault and removes the keychain copy, key included.
        let vault = unlocked_vault_store();
        let _ = &vault;
        let bv = b
            .vault()
            .with_params(crate::crypto::KdfParams::weak_for_tests());
        bv.init("pw").expect("init");
        b.migrate_secrets(&ext, &bv, true).expect("migrate");
        assert_eq!(
            val(b.read_secret(&bv, &kb, None).expect("read b")).as_deref(),
            Some("pw-b")
        );
        // Profile A's secret, still in the keychain, is as readable as before.
        assert_eq!(
            val(a.read_secret(&ext, &ka, None).expect("read a")).as_deref(),
            Some("pw-a")
        );
    }

    #[test]
    fn migrating_keeps_a_key_the_target_already_has() {
        let s = Store::open_in_memory().expect("store");
        let b1 = s
            .create_bookmark(Bookmark::ssh("one", "one.example", "alice"))
            .expect("b1");
        let b2 = s
            .create_bookmark(Bookmark::ssh("two", "two.example", "alice"))
            .expect("b2");
        let from = Fake::default();
        let to = Fake::default();
        let k1 = SecretKey::password(&b1.id);
        let k2 = SecretKey::password(&b2.id);
        s.save_secret(&from, &k1, &SecretString::new("pw-1"), None)
            .expect("save 1");
        s.save_secret(&to, &k2, &SecretString::new("pw-2"), None)
            .expect("save 2");
        let target_key_before = to
            .get(&s.binding_key_id().expect("id"))
            .expect("get")
            .expect("the target has a key");
        s.migrate_secrets(&from, &to, false).expect("migrate");
        let target_key_after = to
            .get(&s.binding_key_id().expect("id"))
            .expect("get")
            .expect("still there");
        assert_eq!(
            target_key_before.expose(),
            target_key_after.expose(),
            "the target's key is kept"
        );
        assert_eq!(
            val(s.read_secret(&to, &k2, None).expect("read 2")).as_deref(),
            Some("pw-2"),
            "what depended on it still reads"
        );
        assert_eq!(
            val(s.read_secret(&to, &k1, None).expect("read 1")).as_deref(),
            Some("pw-1"),
            "the migrated secret is re-vouched under it"
        );
    }

    fn two_stores_with(s: &Store) -> (Fake, crate::vault::Vault, SecretKey, SecretKey, SecretKey) {
        let b1 = s
            .create_bookmark(Bookmark::ssh("one", "one.example", "alice"))
            .expect("b1");
        let b2 = s
            .create_bookmark(Bookmark::ssh("two", "two.example", "alice"))
            .expect("b2");
        let b3 = s
            .create_bookmark(Bookmark::ssh("three", "three.example", "alice"))
            .expect("b3");
        let vault = s
            .vault()
            .with_params(crate::crypto::KdfParams::weak_for_tests());
        vault.init("pw").expect("init");
        (
            Fake::default(),
            vault,
            SecretKey::password(&b1.id),
            SecretKey::password(&b2.id),
            SecretKey::password(&b3.id),
        )
    }

    #[test]
    fn the_summary_counts_each_secret_once_by_where_it_is() {
        use crate::secrets::{locate_secrets, BackendKind, SecretLocations};
        use std::collections::HashSet;
        let k = |n: &str| SecretKey::new("o", n);
        let expected = vec![k("a"), k("b"), k("c"), k("d"), k("a")];
        let kc: HashSet<_> = [k("a"), k("b"), k("stray")].into_iter().collect();
        let v: HashSet<_> = [k("b"), k("c")].into_iter().collect();
        let l = locate_secrets(&expected, &kc, &v);
        assert_eq!(
            l,
            SecretLocations {
                only_keychain: 1,
                only_vault: 1,
                both: 1,
                ..Default::default()
            },
            "d is nowhere, stray belongs to no bookmark, a is counted once"
        );
        assert_eq!((l.total(), l.in_keychain(), l.in_vault()), (3, 2, 2));
        assert_eq!(l.outside(BackendKind::Keychain), 1);
        assert_eq!(l.outside(BackendKind::Vault), 1);
        assert_eq!(locate_secrets(&[], &kc, &v), SecretLocations::default());
    }

    #[test]
    fn locations_are_read_from_both_backends_without_unlocking() {
        let s = Store::open_in_memory().expect("store");
        let (kc, vault, k1, k2, k3) = two_stores_with(&s);
        kc.set(&k1, &SecretString::new("one")).expect("kc one");
        vault.set(&k2, &SecretString::new("two")).expect("v two");
        kc.set(&k3, &SecretString::new("three")).expect("kc three");
        vault.set(&k3, &SecretString::new("old")).expect("v three");
        vault.lock();
        let l = s.secret_locations(Some(&kc)).expect("locations");
        assert_eq!((l.only_keychain, l.only_vault, l.both), (1, 1, 1));
        // Without a keychain handle only the vault is read.
        let l = s.secret_locations(None).expect("vault only");
        assert_eq!((l.only_keychain, l.only_vault, l.both), (0, 2, 0));
    }

    #[test]
    fn moving_brings_over_what_is_missing_and_never_overwrites() {
        use crate::secrets::BackendKind;
        let s = Store::open_in_memory().expect("store");
        let (kc, vault, k1, k2, k3) = two_stores_with(&s);
        s.save_secret(&kc, &k1, &SecretString::new("one"), None)
            .expect("kc one");
        s.save_secret(&vault, &k2, &SecretString::new("two"), None)
            .expect("v two");
        kc.set(&k3, &SecretString::new("new")).expect("kc three");
        vault
            .set(&k3, &SecretString::new("other"))
            .expect("v three");
        let r = s
            .move_secrets_to(BackendKind::Keychain, &kc, &vault)
            .expect("move");
        assert_eq!((r.copied, r.differ), (1, 1));
        assert_eq!(kc.get(&k2).expect("get").expect("moved").expose(), "two");
        assert_eq!(kc.get(&k3).expect("get").expect("kept").expose(), "new");
        assert_eq!(
            vault.get(&k3).expect("get").expect("kept").expose(),
            "other"
        );
        for k in [&k1, &k2] {
            assert!(vault.get(k).expect("get").is_none(), "moved ones are gone");
        }
        let l = s.secret_locations(Some(&kc)).expect("locations");
        assert_eq!((l.only_keychain, l.only_vault, l.both), (2, 0, 1));
        // And back again.
        let r = s
            .move_secrets_to(BackendKind::Vault, &kc, &vault)
            .expect("back");
        assert_eq!((r.copied, r.differ), (2, 1));
        let l = s.secret_locations(Some(&kc)).expect("locations");
        assert_eq!((l.only_keychain, l.only_vault, l.both), (0, 2, 1));
        assert_eq!(vault.get(&k1).expect("get").expect("v").expose(), "one");
    }

    #[test]
    fn a_secret_not_proven_to_be_this_profiles_is_copied_but_never_deleted() {
        use crate::secrets::BackendKind;
        let s = Store::open_in_memory().expect("store");
        let (kc, vault, k1, k2, _k3) = two_stores_with(&s);
        // k1 was saved by this profile; k2 is in the keychain with no record here (another
        // profile's entry for an imported bookmark with the same id, or an old save).
        s.save_secret(&kc, &k1, &SecretString::new("mine"), None)
            .expect("save");
        kc.set(&k2, &SecretString::new("not-mine")).expect("kc");
        let r = s
            .move_secrets_to(BackendKind::Vault, &kc, &vault)
            .expect("move");
        assert_eq!(r.unproven, 1);
        assert!(kc.get(&k1).expect("g").is_none(), "the proven one moved");
        assert_eq!(
            val(s.read_secret(&vault, &k1, None).expect("read")).as_deref(),
            Some("mine")
        );
        assert_eq!(
            kc.get(&k2).expect("g").expect("kept").expose(),
            "not-mine",
            "the unproven one is still in the keychain"
        );
    }

    #[test]
    fn an_equal_copy_is_vouched_for_in_the_target_before_the_source_goes() {
        use crate::secrets::BackendKind;
        let s = Store::open_in_memory().expect("store");
        let (kc, vault, k1, _k2, _k3) = two_stores_with(&s);
        s.save_secret(&kc, &k1, &SecretString::new("p"), None)
            .expect("save");
        // The vault already has its own binding key (from another secret) and the same value
        // for k1, written without a record.
        let other = s
            .create_bookmark(Bookmark::ssh("o", "o.example", "alice"))
            .expect("other");
        s.save_secret(&vault, &SecretKey::password(&other.id), &"x".into(), None)
            .expect("vault key");
        vault.set(&k1, &SecretString::new("p")).expect("v");
        let r = s
            .move_secrets_to(BackendKind::Vault, &kc, &vault)
            .expect("move");
        assert_eq!(r.unproven, 0);
        assert!(kc.get(&k1).expect("g").is_none(), "the source copy is gone");
        assert_eq!(
            val(s.read_secret(&vault, &k1, None).expect("read")).as_deref(),
            Some("p"),
            "and the target copy still reads"
        );
    }

    #[test]
    fn of_two_differing_copies_the_one_the_binding_vouches_for_wins() {
        use crate::secrets::BackendKind;
        // Saved in the keychain last, vault copy stale: the keychain's replaces it.
        let s = Store::open_in_memory().expect("store");
        let (kc, vault, k1, _k2, _k3) = two_stores_with(&s);
        vault.set(&k1, &SecretString::new("old")).expect("v");
        s.save_secret(&kc, &k1, &SecretString::new("new"), None)
            .expect("save");
        let r = s
            .move_secrets_to(BackendKind::Vault, &kc, &vault)
            .expect("move");
        assert_eq!((r.differ, r.copied), (0, 1));
        assert!(kc.get(&k1).expect("g").is_none());
        assert_eq!(
            val(s.read_secret(&vault, &k1, None).expect("read")).as_deref(),
            Some("new")
        );
        // Saved in the vault last, keychain copy stale: both stay.
        let s = Store::open_in_memory().expect("store");
        let (kc, vault, k1, _k2, _k3) = two_stores_with(&s);
        kc.set(&k1, &SecretString::new("old")).expect("kc");
        s.save_secret(&vault, &k1, &SecretString::new("new"), None)
            .expect("save");
        let r = s
            .move_secrets_to(BackendKind::Vault, &kc, &vault)
            .expect("move");
        assert_eq!(r.differ, 1);
        assert_eq!(kc.get(&k1).expect("g").expect("kept").expose(), "old");
        assert_eq!(vault.get(&k1).expect("g").expect("kept").expose(), "new");
        // Neither verifies: both stay.
        let s = Store::open_in_memory().expect("store");
        let (kc, vault, k1, _k2, _k3) = two_stores_with(&s);
        kc.set(&k1, &SecretString::new("a")).expect("kc");
        vault.set(&k1, &SecretString::new("b")).expect("v");
        let r = s
            .move_secrets_to(BackendKind::Vault, &kc, &vault)
            .expect("move");
        assert_eq!(r.differ, 1);
        assert!(kc.get(&k1).expect("g").is_some() && vault.get(&k1).expect("g").is_some());
    }

    #[test]
    fn the_ai_key_is_named_where_it_is() {
        use crate::secrets::Held;
        let s = Store::open_in_memory().expect("store");
        let (kc, vault, ..) = two_stores_with(&s);
        let ai = s.ai_api_key_id().expect("id");
        vault.set(&ai, &SecretString::new("key")).expect("v");
        vault.lock();
        let l = s.secret_locations(None).expect("l");
        assert_eq!((l.ai_key, l.total()), (Held::OnlyVault, 0));
        kc.set(&ai, &SecretString::new("key")).expect("kc");
        let l = s.secret_locations(Some(&kc)).expect("l");
        assert_eq!((l.ai_key, l.total()), (Held::Both, 0));
    }

    #[test]
    fn differing_copies_are_both_kept_and_counted() {
        use crate::secrets::BackendKind;
        let s = Store::open_in_memory().expect("store");
        let (kc, vault, k1, k2, _k3) = two_stores_with(&s);
        // k1: saved A in the keychain, later B in the vault.
        kc.set(&k1, &SecretString::new("A")).expect("kc");
        vault.set(&k1, &SecretString::new("B")).expect("v");
        // k2: the same value in both.
        kc.set(&k2, &SecretString::new("same")).expect("kc");
        s.save_secret(&vault, &k2, &SecretString::new("same"), None)
            .expect("v");
        let r = s
            .move_secrets_to(BackendKind::Keychain, &kc, &vault)
            .expect("move");
        assert_eq!(r.differ, 1);
        assert_eq!(kc.get(&k1).expect("g").expect("kept").expose(), "A");
        assert_eq!(vault.get(&k1).expect("g").expect("kept").expose(), "B");
        assert!(vault.get(&k2).expect("g").is_none(), "an equal copy goes");
        assert_eq!(kc.get(&k2).expect("g").expect("kept").expose(), "same");
        // The other direction leaves them too.
        let r = s
            .move_secrets_to(BackendKind::Vault, &kc, &vault)
            .expect("move back");
        assert_eq!(r.differ, 1);
        assert_eq!(kc.get(&k1).expect("g").expect("kept").expose(), "A");
        assert_eq!(vault.get(&k1).expect("g").expect("kept").expose(), "B");
    }

    #[test]
    fn the_ai_key_follows_the_same_rule() {
        use crate::secrets::BackendKind;
        let s = Store::open_in_memory().expect("store");
        let (kc, vault, ..) = two_stores_with(&s);
        let ai = s.ai_api_key_id().expect("id");
        kc.set(&ai, &SecretString::new("old-in-keychain"))
            .expect("kc");
        vault
            .set(&ai, &SecretString::new("new-in-vault"))
            .expect("v");
        let r = s
            .move_secrets_to(BackendKind::Keychain, &kc, &vault)
            .expect("move");
        assert_eq!(r.differ, 1);
        assert_eq!(
            vault.get(&ai).expect("g").expect("kept").expose(),
            "new-in-vault"
        );
        assert_eq!(
            kc.get(&ai).expect("g").expect("kept").expose(),
            "old-in-keychain"
        );
        // Only in the source: it moves.
        kc.delete(&ai).expect("del");
        s.move_secrets_to(BackendKind::Keychain, &kc, &vault)
            .expect("move");
        assert_eq!(
            kc.get(&ai).expect("g").expect("moved").expose(),
            "new-in-vault"
        );
        assert!(vault.get(&ai).expect("g").is_none());
    }

    #[test]
    fn a_move_refuses_a_locked_vault_and_touches_nothing() {
        use crate::secrets::BackendKind;
        let s = Store::open_in_memory().expect("store");
        let (kc, vault, k1, _k2, k3) = two_stores_with(&s);
        kc.set(&k1, &SecretString::new("one")).expect("kc one");
        kc.set(&k3, &SecretString::new("three")).expect("kc three");
        vault.lock();
        let r = s.move_secrets_to(BackendKind::Vault, &kc, &vault);
        assert!(matches!(r, Err(Error::VaultLocked)));
        assert!(kc.get(&k1).expect("get").is_some(), "still in the keychain");
        assert!(kc.get(&k3).expect("get").is_some());
    }

    #[test]
    fn a_failed_move_never_deletes_the_only_copy() {
        use crate::secrets::BackendKind;
        let s = Store::open_in_memory().expect("store");
        let (kc, vault, k1, _k2, _k3) = two_stores_with(&s);
        s.save_secret(&vault, &k1, &SecretString::new("one"), None)
            .expect("save");
        kc.fail_set.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(s
            .move_secrets_to(BackendKind::Keychain, &kc, &vault)
            .is_err());
        assert_eq!(vault.get(&k1).expect("get").expect("kept").expose(), "one");
    }

    #[test]
    fn a_move_into_the_keychain_never_overwrites_an_entry_this_profile_cannot_vouch_for() {
        use crate::secrets::BackendKind;
        let s = Store::open_in_memory().expect("store");
        let (kc, vault, k1, _k2, _k3) = two_stores_with(&s);
        // This profile's own (proven) copy is in the vault. The keychain, shared by every
        // profile, already holds an entry under the same name that this profile did not save.
        s.save_secret(&vault, &k1, &SecretString::new("mine"), None)
            .expect("save");
        kc.set(&k1, &SecretString::new("another profiles"))
            .expect("kc");
        let r = s
            .move_secrets_to(BackendKind::Keychain, &kc, &vault)
            .expect("move");
        assert_eq!(r.differ, 1);
        assert_eq!(
            kc.get(&k1).expect("g").expect("kept").expose(),
            "another profiles",
            "the other entry is untouched"
        );
        assert!(vault.get(&k1).expect("g").is_some(), "and ours stays");
    }

    #[test]
    fn a_copy_the_target_did_not_keep_stops_the_move_before_any_delete() {
        use crate::secrets::BackendKind;
        let s = Store::open_in_memory().expect("store");
        let (kc, vault, k1, _k2, _k3) = two_stores_with(&s);
        s.save_secret(&vault, &k1, &SecretString::new("one"), None)
            .expect("save");
        kc.drop_set.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(s
            .move_secrets_to(BackendKind::Keychain, &kc, &vault)
            .is_err());
        assert_eq!(vault.get(&k1).expect("g").expect("kept").expose(), "one");
    }

    #[test]
    fn a_storage_change_during_a_move_removes_nothing() {
        use crate::secrets::{BackendKind, BackendState};
        use crate::settings::SecretBackendChoice;
        /// A keychain whose first write is the moment the user changes the storage choice.
        #[derive(Debug)]
        struct Flip(Fake, Store);
        impl SecretStore for Flip {
            fn kind(&self) -> BackendKind {
                self.0.kind()
            }
            fn state(&self) -> Result<BackendState> {
                self.0.state()
            }
            fn set(&self, key: &SecretKey, value: &SecretString) -> Result<()> {
                self.1
                    .update_settings(|st| st.secret_backend = SecretBackendChoice::Vault)?;
                self.0.set(key, value)
            }
            fn get(&self, key: &SecretKey) -> Result<Option<SecretString>> {
                self.0.get(key)
            }
            fn delete(&self, key: &SecretKey) -> Result<bool> {
                self.0.delete(key)
            }
        }
        let s = Store::open_in_memory().expect("store");
        let (kc, vault, k1, _k2, _k3) = two_stores_with(&s);
        let kc = Flip(kc, s.clone());
        s.save_secret(&vault, &k1, &SecretString::new("one"), None)
            .expect("save");
        s.update_settings(|st| st.secret_backend = SecretBackendChoice::Keychain)
            .expect("settings");
        let r = s
            .move_secrets_to(BackendKind::Keychain, &kc, &vault)
            .expect("move");
        assert!(r.choice_changed);
        assert_eq!(r.deleted_from_source, 0);
        assert!(vault.get(&k1).expect("g").is_some(), "the source stays");
    }

    #[test]
    fn a_key_passphrase_is_kept_in_both_places_and_counted_on_its_own() {
        use crate::secrets::BackendKind;
        let s = Store::open_in_memory().expect("store");
        let (kc, vault, k1, _k2, _k3) = two_stores_with(&s);
        let pass = SecretKey::passphrase(&k1.owner);
        kc.set(&pass, &SecretString::new("phrase")).expect("kc");
        let r = s
            .move_secrets_to(BackendKind::Vault, &kc, &vault)
            .expect("move");
        assert_eq!((r.no_record, r.unproven), (1, 0));
        assert!(kc.get(&pass).expect("g").is_some());
        assert!(vault.get(&pass).expect("g").is_some());
    }

    #[test]
    fn the_source_key_is_kept_while_a_bound_secret_is_still_there() {
        let (s, b) = store_with("a.example");
        let ext = Fake::default();
        let k = SecretKey::password(&b.id);
        s.save_secret(&ext, &k, &SecretString::new("pw"), None)
            .expect("save");
        let vault = s
            .vault()
            .with_params(crate::crypto::KdfParams::weak_for_tests());
        vault.init("pw").expect("init");
        // The delete of the secret fails, so it stays in the source: its key must too.
        ext.fail_delete
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = s.migrate_secrets(&ext, &vault, true);
        ext.fail_delete
            .store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            val(s.read_secret(&ext, &k, None).expect("read")).as_deref(),
            Some("pw")
        );
    }

    #[test]
    fn profile_id_reads_without_write_and_recreates_if_missing() {
        let s = Store::open_in_memory().expect("store");
        let id1 = s.profile_id().expect("id1");
        let id2 = s.profile_id().expect("id2");
        assert_eq!(id1, id2);
        s.with_raw_for_tests(|c| {
            c.execute("DELETE FROM profile_meta WHERE key = 'profile_id'", [])?;
            Ok(())
        })
        .unwrap();
        let id3 = s.profile_id().expect("recreated");
        assert!(!id3.is_empty());
        assert_ne!(id1, id3);
    }

    #[test]
    fn changing_rdp_domain_refuses_old_saved_password() {
        let s = Store::open_in_memory().expect("store");
        let mut rdp = Bookmark::rdp("win", "win.example", "alice");
        if let Session::Rdp(ref mut r) = rdp.session {
            r.domain = Some("CORP".into());
        }
        let b = s.create_bookmark(rdp).expect("create");
        let key = SecretKey::password(&b.id);
        let secrets = Fake::default();

        let expect_corp = Destination::new_rdp("win.example", 3389, Some("corp"), "alice");
        s.save_secret(
            &secrets,
            &key,
            &SecretString::new("corp-pw"),
            Some(&expect_corp),
        )
        .expect("save under normalized domain");
        assert_eq!(
            val(s.read_secret(&secrets, &key, None).expect("read")).as_deref(),
            Some("corp-pw")
        );

        // Saving with a different domain expectation is rejected.
        let expect_other = Destination::new_rdp("win.example", 3389, Some("OTHER"), "alice");
        assert!(matches!(
            s.save_secret(
                &secrets,
                &key,
                &SecretString::new("other-pw"),
                Some(&expect_other)
            ),
            Err(Error::DestinationChanged { .. })
        ));

        // Changing the bookmark's domain to OTHER makes read_secret refuse the old password.
        let mut moved = b.clone();
        if let Session::Rdp(ref mut r) = moved.session {
            r.domain = Some("OTHER".into());
        }
        assert!(matches!(
            s.read_secret(&secrets, &key, Some(&moved)).expect("read"),
            SecretRead::Unbound
        ));

        // Clearing the domain also refuses the old domain-bound password.
        if let Session::Rdp(ref mut r) = moved.session {
            r.domain = None;
        }
        assert!(matches!(
            s.read_secret(&secrets, &key, Some(&moved)).expect("read"),
            SecretRead::Unbound
        ));
    }

    #[test]
    fn meta_ai_key_is_marked_as_meta_owner_and_wiped_when_vault_locks() {
        let s = Store::open_in_memory().expect("store");
        let v = s
            .vault()
            .with_params(crate::crypto::KdfParams::weak_for_tests());
        v.init("pw").expect("init");
        assert!(is_meta_owner(AI_META_OWNER));
        let key_id = s.ai_api_key_id().expect("ai_api_key_id");
        assert_eq!(key_id.owner, AI_META_OWNER);
        assert!(v.list_keys().expect("list").is_empty());

        s.save_ai_api_key(&v, &SecretString::new("sk-secret-key"))
            .expect("save");
        // Bookkeeping entries under meta:ai must never appear in user-facing vault.list_keys().
        assert!(
            v.list_keys().expect("list").is_empty(),
            "meta:ai must stay hidden from Saved Passwords"
        );

        let lease = s.lease_ai_api_key(&v).expect("lease").expect("key present");
        assert_eq!(
            lease.with(|k| k.as_str().to_string()).as_deref(),
            Some("sk-secret-key")
        );

        // Locking the vault immediately wipes the leased AI API key.
        v.lock();
        assert!(lease.was_wiped_by_lock());
        assert_eq!(lease.with(|k| k.as_str().to_string()), None);

        // Unlocking lets us delete it cleanly.
        v.unlock("pw").expect("unlock");
        assert!(s.delete_ai_api_key(&v).expect("delete"));
        assert!(s.lease_ai_api_key(&v).expect("lease").is_none());
    }

    #[test]
    fn meta_mcp_server_token_is_hidden_validated_and_wiped_when_vault_locks() {
        let s = Store::open_in_memory().expect("store");
        let v = s
            .vault()
            .with_params(crate::crypto::KdfParams::weak_for_tests());
        v.init("pw").expect("init");
        assert!(is_meta_owner(MCP_META_OWNER));

        let key = s.mcp_server_token_key("srv-alpha_1.0").expect("key");
        assert_eq!(key.owner, MCP_META_OWNER);
        assert!(v.list_keys().expect("list").is_empty());

        s.save_mcp_server_token(&v, "srv-alpha_1.0", &SecretString::new("tok-secret-mcp"))
            .expect("save");
        assert!(
            v.list_keys().expect("list").is_empty(),
            "meta:mcp must stay hidden from Saved Passwords"
        );

        let lease = s
            .lease_mcp_server_token(&v, "srv-alpha_1.0")
            .expect("lease")
            .expect("token present");
        assert_eq!(
            lease.with(|k| k.as_str().to_string()).as_deref(),
            Some("tok-secret-mcp")
        );

        // Locking the vault immediately wipes the leased MCP token.
        v.lock();
        assert!(lease.was_wiped_by_lock());
        assert_eq!(lease.with(|k| k.as_str().to_string()), None);

        // Unlocking lets us delete it cleanly.
        v.unlock("pw").expect("unlock");
        assert!(s
            .delete_mcp_server_token(&v, "srv-alpha_1.0")
            .expect("delete"));
        assert!(s
            .lease_mcp_server_token(&v, "srv-alpha_1.0")
            .expect("lease")
            .is_none());
    }

    #[test]
    fn mcp_server_token_key_for_rejects_bad_ids_and_prevents_aliasing() {
        for bad in [
            "",
            "has space",
            "has:colon",
            "has/slash",
            "ctrl\nchar",
            &"a".repeat(129),
        ] {
            assert!(
                mcp_server_token_key_for("abcd1234", bad).is_err(),
                "expected error for server_id {bad:?}"
            );
        }
        assert!(mcp_server_token_key_for("", "srv1").is_err());
        assert!(mcp_server_token_key_for("p:1", "srv1").is_err());

        // Distinct (profile, server_id) pairs must produce distinct keys even when '-' appears in ids.
        let k1 = mcp_server_token_key_for("p1-a", "b").expect("k1");
        let k2 = mcp_server_token_key_for("p1", "a-b").expect("k2");
        assert_ne!(k1, k2);
    }

    #[test]
    fn meta_discovery_token_is_hidden_validated_and_wiped_when_vault_locks() {
        let s = Store::open_in_memory().expect("store");
        let v = s
            .vault()
            .with_params(crate::crypto::KdfParams::weak_for_tests());
        v.init("pw").expect("init");
        assert!(is_meta_owner(DISCOVERY_META_OWNER));
        assert!(discovery_token_key_for("p1", "proxmox").is_ok());
        assert!(discovery_token_key_for("p1", "netbox").is_ok());
        assert!(discovery_token_key_for("p1", "other").is_err());
        assert!(discovery_token_key_for("p:1", "proxmox").is_err());

        s.save_discovery_token(&v, "proxmox", &SecretString::new("root@pam!t=sec"))
            .expect("save");
        assert!(
            v.list_keys().expect("list").is_empty(),
            "meta:discovery must stay hidden from Saved Passwords"
        );
        let lease = s
            .lease_discovery_token(&v, "proxmox")
            .expect("lease")
            .expect("present");
        assert_eq!(
            lease.with(|k| k.as_str().to_string()).as_deref(),
            Some("root@pam!t=sec")
        );
        v.lock();
        assert!(lease.was_wiped_by_lock());
        assert_eq!(lease.with(|k| k.as_str().to_string()), None);

        v.unlock("pw").expect("unlock");
        assert!(s.delete_discovery_token(&v, "proxmox").expect("delete"));
        assert!(s
            .lease_discovery_token(&v, "proxmox")
            .expect("lease")
            .is_none());
    }
}
