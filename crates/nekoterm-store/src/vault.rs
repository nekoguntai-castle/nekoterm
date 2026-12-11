//! Encrypted vault stored inside the SQLite database.
//!
//! One Argon2id-derived key (from the master password and a random salt)
//! encrypts every secret with XChaCha20-Poly1305 under a fresh random nonce.
//! Only the derived key is kept in memory while unlocked (zeroised on lock or
//! drop); the master password itself is never stored. A fixed "verifier"
//! plaintext, encrypted under the key, lets us tell a wrong password from a
//! corrupt database.
//!
//! **Cached key vs. the database.** The unlocked key is cached together with an
//! *identity* of the vault it opens (salt + verifier nonce, both replaced by a
//! password change and by reset/init). Every read and write re-reads the vault
//! row **inside its own transaction** and compares: if another handle or
//! process changed the master password or reset the vault, the cached key is
//! dropped and the operation fails with [`Error::VaultChanged`] instead of
//! writing a row sealed under a dead key.
//!
//! **Threading.** `init`, `unlock` and `change_master_password` run Argon2id
//! (64 MiB, 3 passes by default; ~0.1-0.5 s). Call them off the UI thread.
//! `set`/`get` are a single AEAD operation and are fast.

use std::fmt;

use rusqlite::{params, Connection};

use crate::crypto::{self, KdfParams, Key};
use crate::error::{Error, Result};
use crate::secrets::{BackendKind, BackendState, SecretKey, SecretStore, SecretString};
use crate::store::Store;
use crate::theme::optional;
use crate::util::now_ms;

const VERIFIER_PLAINTEXT: &[u8] = b"nekoterm-vault-verifier-v1";
const VERIFIER_AAD: &[u8] = b"nekoterm-vault-verifier";

/// Test-only hook on the thread that runs `unlock`, `init` or `change_master_password`: runs once,
/// after the (new) key was derived and before it is stored, so a test can land a `lock` in that window without timing.
#[cfg(test)]
pub(crate) mod test_hook {
    use std::cell::RefCell;

    type Hook = Box<dyn FnOnce()>;

    thread_local! {
        static AFTER_DERIVE: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    pub(crate) fn set_after_derive(f: impl FnOnce() + 'static) {
        AFTER_DERIVE.with(|h| *h.borrow_mut() = Some(Box::new(f)));
    }

    pub(super) fn after_derive() {
        let f = AFTER_DERIVE.with(|h| h.borrow_mut().take());
        if let Some(f) = f {
            f();
        }
    }
}

/// The unlocked key plus the identity of the vault it belongs to.
#[derive(Clone)]
pub(crate) struct CachedKey {
    key: Key,
    ident: Vec<u8>,
}

#[derive(Clone)]
pub struct Vault {
    store: Store,
    /// Cost parameters used when (re)creating the vault. Existing vaults keep
    /// the parameters recorded in their metadata.
    params: KdfParams,
}

impl fmt::Debug for Vault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self
            .state()
            .map(|s| format!("{s:?}"))
            .unwrap_or_else(|_| "error".into());
        f.debug_struct("Vault")
            .field("state", &state)
            .finish_non_exhaustive()
    }
}

struct Meta {
    params: KdfParams,
    salt: Vec<u8>,
    verifier_nonce: Vec<u8>,
    verifier_ct: Vec<u8>,
}

impl Meta {
    fn ident(&self) -> Vec<u8> {
        ident_of(&self.salt, &self.verifier_nonce)
    }
}

fn ident_of(salt: &[u8], verifier_nonce: &[u8]) -> Vec<u8> {
    let mut v = salt.to_vec();
    v.extend_from_slice(verifier_nonce);
    v
}

fn read_meta_on(conn: &Connection) -> Result<Option<Meta>> {
    optional(
        conn.prepare_cached(
            "SELECT kdf_m_kib, kdf_t, kdf_p, salt, verifier_nonce, verifier_ct FROM vault_meta WHERE id = 1",
        )?
        .query_row([], |r| {
            Ok(Meta {
                params: KdfParams { m_kib: r.get(0)?, t: r.get(1)?, p: r.get(2)? },
                salt: r.get(3)?,
                verifier_nonce: r.get(4)?,
                verifier_ct: r.get(5)?,
            })
        }),
    )
}

impl Store {
    /// A handle on this database's vault. All handles of this `Store` share lock state.
    pub fn vault(&self) -> Vault {
        Vault {
            store: self.clone(),
            params: KdfParams::default(),
        }
    }
}

/// What a master password change could not carry over.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RekeyReport {
    /// Saved secrets that did not open under the old key; left as they were, still unreadable.
    pub unreadable: Vec<SecretKey>,
    /// Rows of the store's own bookkeeping (not a user secret) that did not open; same treatment.
    pub internal_unreadable: usize,
}

impl Vault {
    /// Use cheaper KDF settings when creating or re-keying the vault. Only for tests.
    #[doc(hidden)]
    pub fn with_params(mut self, params: KdfParams) -> Vault {
        self.params = params;
        self
    }

    /// Whether this vault lives in `store`'s database (same handle family).
    pub(crate) fn same_store(&self, store: &Store) -> bool {
        std::sync::Arc::ptr_eq(&self.store.inner, &store.inner)
    }

    fn slot(&self) -> std::sync::MutexGuard<'_, Option<CachedKey>> {
        self.store
            .inner
            .vault_key
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn cached(&self) -> Option<CachedKey> {
        self.slot().clone()
    }

    fn clear_if(&self, ident: &[u8]) {
        let mut g = self.slot();
        if g.as_ref().is_some_and(|c| c.ident == ident) {
            *g = None;
            drop(g);
            self.store.inner.lock_state.bump_changed();
        }
    }

    /// The cached key, verified against the vault row visible on `conn`.
    /// Must be called inside the transaction that will use the key.
    fn key_on(&self, conn: &Connection) -> Result<Key> {
        let meta = read_meta_on(conn)?;
        let cached = self.cached();
        match (meta, cached) {
            (None, c) => {
                if let Some(c) = c {
                    self.clear_if(&c.ident);
                }
                Err(Error::VaultNotInitialised)
            }
            (Some(_), None) => Err(Error::VaultLocked),
            (Some(m), Some(c)) => {
                if c.ident == m.ident() {
                    Ok(c.key)
                } else {
                    self.clear_if(&c.ident);
                    Err(Error::VaultChanged)
                }
            }
        }
    }

    pub(crate) fn set_on(
        &self,
        conn: &Connection,
        key: &SecretKey,
        value: &SecretString,
    ) -> Result<bool> {
        let k = self.key_on(conn)?;
        let (nonce, ct) = crypto::seal(
            &k,
            &crypto::secret_aad(&key.owner, &key.slot),
            value.expose().as_bytes(),
        )?;
        conn.prepare_cached(
            "INSERT INTO vault_secrets(owner, slot, nonce, ct, updated_at) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(owner, slot) DO UPDATE SET nonce = excluded.nonce, ct = excluded.ct, updated_at = excluded.updated_at",
        )?
        .execute(params![key.owner, key.slot, nonce.as_slice(), ct, now_ms()])?;
        crate::secrets::pin_vault_if_unresolved(conn)
    }

    pub(crate) fn get_on(
        &self,
        conn: &Connection,
        key: &SecretKey,
    ) -> Result<Option<SecretString>> {
        let k = self.key_on(conn)?;
        let row: Option<(Vec<u8>, Vec<u8>)> = optional(
            conn.prepare_cached(
                "SELECT nonce, ct FROM vault_secrets WHERE owner = ?1 AND slot = ?2",
            )?
            .query_row(params![key.owner, key.slot], |r| Ok((r.get(0)?, r.get(1)?))),
        )?;
        let Some((nonce, ct)) = row else {
            return Ok(None);
        };
        let plain = crypto::open(&k, &crypto::secret_aad(&key.owner, &key.slot), &nonce, &ct)?;
        let text = std::str::from_utf8(&plain).map_err(|_| Error::Tampered)?;
        Ok(Some(SecretString::new(text)))
    }

    /// Is something stored under `key`? By name only: nothing is decrypted, so the vault may be
    /// locked.
    pub fn contains(&self, key: &SecretKey) -> Result<bool> {
        self.store.with_conn(|c| {
            Ok(c.query_row(
                "SELECT EXISTS(SELECT 1 FROM vault_secrets WHERE owner = ?1 AND slot = ?2)",
                params![key.owner, key.slot],
                |r| r.get::<_, bool>(0),
            )?)
        })
    }

    pub fn is_initialised(&self) -> Result<bool> {
        Ok(self.store.with_conn(read_meta_on)?.is_some())
    }

    /// Whether this handle holds a cached key. It may be stale if another
    /// handle changed the vault; [`SecretStore::state`] checks against the
    /// database and is authoritative.
    pub fn is_unlocked(&self) -> bool {
        self.cached().is_some()
    }

    /// Create the vault with a master password and leave it unlocked.
    ///
    /// A lock requested while it runs (see [`Vault::unlock`]) leaves the new vault locked and the call
    /// returns [`Error::VaultLocked`] (the vault exists; unlock it with the new password).
    pub fn init(&self, master_password: &str) -> Result<()> {
        let ls = &self.store.inner.lock_state;
        let requests = ls.lock_requests();
        let _op = ls.key_op();
        if master_password.is_empty() {
            return Err(Error::Invalid("master password must not be empty".into()));
        }
        if self.is_initialised()? {
            return Err(Error::VaultAlreadyInitialised);
        }
        let salt = crypto::new_salt()?;
        let key = crypto::derive_key(master_password, &salt, self.params)?;
        #[cfg(test)]
        test_hook::after_derive();
        let (nonce, ct) = crypto::seal(&key, VERIFIER_AAD, VERIFIER_PLAINTEXT)?;
        let ident = ident_of(&salt, &nonce);
        let pinned = self.store.with_tx_then(
            |tx| {
                if read_meta_on(tx)?.is_some() {
                    return Err(Error::VaultAlreadyInitialised);
                }
                tx.execute(
                    "INSERT INTO vault_meta(id, kdf_m_kib, kdf_t, kdf_p, salt, verifier_nonce, verifier_ct, created_at)
                     VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![self.params.m_kib, self.params.t, self.params.p, salt.as_slice(), nonce.as_slice(), ct, now_ms()],
                )?;
                crate::secrets::pin_vault_if_unresolved(tx)
            },
            |pinned| {
                // Under the slot mutex, which `lock` also holds when it counts its request.
                let mut slot = self.slot();
                let locked_meanwhile = ls.lock_requests() != requests;
                if !locked_meanwhile {
                    *slot = Some(CachedKey { key, ident });
                }
                (pinned, locked_meanwhile)
            },
        )?;
        let (pinned, locked_meanwhile) = pinned;
        if pinned {
            self.store.notify(&crate::settings::SettingsChange {
                keys: vec!["secret_backend_resolved".into()],
            });
        }
        if locked_meanwhile {
            return Err(Error::VaultLocked);
        }
        Ok(())
    }

    fn verified_key(meta: &Meta, password: &str) -> Result<Key> {
        let key = crypto::derive_key(password, &meta.salt, meta.params)?;
        match crypto::open(&key, VERIFIER_AAD, &meta.verifier_nonce, &meta.verifier_ct) {
            Ok(p) if p.as_slice() == VERIFIER_PLAINTEXT => Ok(key),
            // The AEAD tag did not verify under this key: wrong password
            // (a damaged verifier is indistinguishable and reported the same way).
            _ => Err(Error::WrongPassword),
        }
    }

    /// Check a master password without unlocking anything: `Ok` when it is the right one,
    /// [`Error::WrongPassword`] otherwise. For "enter the master password again" confirmations,
    /// which must not turn a lock that happened meanwhile into an unlock.
    pub fn verify_password(&self, master_password: &str) -> Result<()> {
        let meta = self
            .store
            .with_conn(read_meta_on)?
            .ok_or(Error::VaultNotInitialised)?;
        Self::verified_key(&meta, master_password).map(drop)
    }

    /// Derive the key and keep it in memory. `WrongPassword` if it does not match.
    pub fn unlock(&self, master_password: &str) -> Result<()> {
        // Count lock requests from the very start (before anything that can wait, such as the
        // connection mutex): a `lock` that lands while the key is being derived finds no key to
        // drop and moves nothing, and must not be undone below.
        let ls = &self.store.inner.lock_state;
        let requests = ls.lock_requests();
        let _op = ls.key_op();
        let meta = self
            .store
            .with_conn(read_meta_on)?
            .ok_or(Error::VaultNotInitialised)?;
        let key = Self::verified_key(&meta, master_password)?;
        #[cfg(test)]
        test_hook::after_derive();
        let expected_ident = meta.ident();
        self.store.with_conn(|c| {
            let Some(current) = read_meta_on(c)? else {
                self.clear_if(&expected_ident);
                return Err(Error::VaultNotInitialised);
            };
            if current.ident() != expected_ident {
                self.clear_if(&expected_ident);
                return Err(Error::VaultChanged);
            }
            // Checked under the slot mutex, which `lock` also holds when it counts its request.
            let mut slot = self.slot();
            if self.store.inner.lock_state.lock_requests() != requests {
                return Err(Error::VaultLocked);
            }
            *slot = Some(CachedKey {
                key,
                ident: expected_ident,
            });
            Ok(())
        })
    }

    /// Whether an `unlock`, `init` or `change_master_password` is running on this store right now
    /// (any handle). A `lock` made then is not "nothing to lock": it makes that operation leave the
    /// vault locked.
    pub fn key_operation_running(&self) -> bool {
        self.store.inner.lock_state.key_ops_running()
    }

    /// Forget the key (zeroised on drop).
    ///
    /// Advances the lock generation and wipes every lease on decrypted secrets (`lease.rs`)
    /// when a key was held; locking an already locked vault changes nothing.
    ///
    /// A lock requested while [`Vault::unlock`] is deriving its key finds no key to drop, but it is
    /// counted: that unlock then fails with [`Error::VaultLocked`] and the vault stays locked.
    ///
    /// When this call took the key, it returns only after it has called every observer
    /// registered before it (`LockState::deliver_all`), whatever other threads are delivering.
    pub fn lock(&self) {
        debug_assert!(
            !crate::secrets::store_lock_held(),
            "Vault::lock must not be called while this thread holds the connection mutex"
        );
        let had = {
            let mut slot = self.slot();
            self.store.inner.lock_state.count_lock_request();
            slot.take().is_some()
        };
        if had {
            self.store.inner.lock_state.bump();
            self.store.inner.lock_state.deliver_all();
        }
    }

    /// Re-encrypt every secret under a new master password, atomically: either
    /// all rows and the verifier change, or nothing does. Requires the old
    /// password even when unlocked. The vault row is re-read inside the
    /// transaction; if another handle changed it meanwhile this fails with
    /// [`Error::VaultChanged`] and nothing is modified. Leaves the vault
    /// unlocked with the new key. Truncates the WAL afterwards so old
    /// ciphertexts and the old salt do not linger on disk.
    pub fn change_master_password(&self, old: &str, new: &str) -> Result<()> {
        self.change_master_password_full(old, new).map(drop)
    }

    /// As [`Vault::change_master_password`], and says whether the vault is unlocked afterwards.
    pub fn change_master_password_unlocked(&self, old: &str, new: &str) -> Result<bool> {
        self.change_master_password_full(old, new)
            .map(|(unlocked, _)| unlocked)
    }

    /// As [`Vault::change_master_password`], and says which secrets could not be re-encrypted.
    ///
    /// A row that does not open under the old key (corrupt or tampered) used to make the whole
    /// change fail, and the only way out was to reset the vault. It is now left exactly as it is:
    /// it stays unreadable (it was before), nothing of it is deleted, and its key is returned so
    /// the caller can tell the person. Every other row moves to the new password.
    pub fn change_master_password_report(&self, old: &str, new: &str) -> Result<RekeyReport> {
        self.change_master_password_full(old, new)
            .map(|(_, report)| report)
    }

    /// Both answers: whether the vault is unlocked afterwards, and what could not be re-encrypted.
    /// The data is always re-encrypted; the new key is cached (vault left unlocked) only if the
    /// vault was unlocked under the old key when the call began and no lock was requested since.
    /// Called on a locked vault, or locked meanwhile (idle timer, "Lock now"), it leaves the vault
    /// locked and returns `false`.
    pub fn change_master_password_full(&self, old: &str, new: &str) -> Result<(bool, RekeyReport)> {
        let ls = &self.store.inner.lock_state;
        let requests = ls.lock_requests();
        let _op = ls.key_op();
        if new.is_empty() {
            return Err(Error::Invalid("master password must not be empty".into()));
        }
        let meta = self
            .store
            .with_conn(read_meta_on)?
            .ok_or(Error::VaultNotInitialised)?;
        let old_ident = meta.ident();
        // Unlocked now? Then it must still be unlocked under the old key when the re-key is done,
        // or a lock that happened meanwhile (the idle timer, "Lock now") would be silently undone.
        // Decided before the slow key derivation, which is where such a lock usually lands.
        let was_unlocked = self.cached().is_some_and(|c| c.ident == old_ident);
        let old_key = Self::verified_key(&meta, old)?;
        let new_params = self.params.max_with(meta.params);
        let new_salt = crypto::new_salt()?;
        let new_key = crypto::derive_key(new, &new_salt, new_params)?;
        #[cfg(test)]
        test_hook::after_derive();
        let (vn, vc) = crypto::seal(&new_key, VERIFIER_AAD, VERIFIER_PLAINTEXT)?;
        let new_ident = ident_of(&new_salt, &vn);
        let (unlocked, left) = self.store.with_tx_then(
            |tx| {
                let Some(now_meta) = read_meta_on(tx)? else {
                    self.clear_if(&old_ident);
                    return Err(Error::VaultNotInitialised);
                };
                if now_meta.ident() != old_ident {
                    self.clear_if(&old_ident);
                    return Err(Error::VaultChanged);
                }
                let rows: Vec<(String, String, Vec<u8>, Vec<u8>)> = {
                    let mut st = tx.prepare("SELECT owner, slot, nonce, ct FROM vault_secrets")?;
                    let it =
                        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
                    it.collect::<std::result::Result<_, _>>()?
                };
                let now = now_ms();
                let mut unreadable: Vec<SecretKey> = Vec::new();
                let mut internal = 0usize;
                let mut upd = tx.prepare_cached(
                    "UPDATE vault_secrets SET nonce = ?3, ct = ?4, updated_at = ?5 WHERE owner = ?1 AND slot = ?2",
                )?;
                for (owner, slot, nonce, ct) in rows {
                    let aad = crypto::secret_aad(&owner, &slot);
                    let Ok(plain) = crypto::open(&old_key, &aad, &nonce, &ct) else {
                        if crate::binding::is_meta_owner(&owner) {
                            internal += 1;
                        } else {
                            unreadable.push(SecretKey { owner, slot });
                        }
                        continue;
                    };
                    let (n2, c2) = crypto::seal(&new_key, &aad, &plain)?;
                    upd.execute(params![owner, slot, n2.as_slice(), c2, now])?;
                }
                drop(upd);
                tx.execute(
                    "UPDATE vault_meta SET kdf_m_kib = ?1, kdf_t = ?2, kdf_p = ?3, salt = ?4, verifier_nonce = ?5, verifier_ct = ?6 WHERE id = 1",
                    params![new_params.m_kib, new_params.t, new_params.p, new_salt.as_slice(), vn.as_slice(), vc],
                )?;
                Ok((new_key, (unreadable, internal)))
            },
            |(new_key, left)| {
                let mut g = self.slot();
                let keep = was_unlocked
                    && ls.lock_requests() == requests
                    && g.as_ref().is_some_and(|c| c.ident == old_ident);
                if keep {
                    *g = Some(CachedKey {
                        key: new_key,
                        ident: new_ident,
                    });
                } else if g.as_ref().is_some_and(|c| c.ident == old_ident) {
                    // Locked at the start but unlocked with the old password while re-keying: that
                    // key no longer opens anything. Drop it, so the vault really ends locked.
                    *g = None;
                    drop(g);
                    ls.bump();
                }
                // else: locked at the start, or a lock was requested while re-keying: the data is
                // under the new password, the vault stays locked.
                (keep, left)
            },
        )?;
        self.store.checkpoint();
        let (unreadable, internal_unreadable) = left;
        Ok((
            unlocked,
            RekeyReport {
                unreadable,
                internal_unreadable,
            },
        ))
    }

    /// Destroy the vault and every secret in it (the "forgot master password"
    /// path). Irreversible. Leaves the vault uninitialised and locked.
    pub fn reset(&self) -> Result<()> {
        self.store.with_tx_then(
            |tx| {
                if !backend_uses_keychain_on(tx)? {
                    tx.execute(
                        "DELETE FROM secret_bindings
                         WHERE EXISTS (
                             SELECT 1 FROM vault_secrets v
                             WHERE v.owner = secret_bindings.owner AND v.slot = secret_bindings.slot
                         )",
                        [],
                    )?;
                }
                tx.execute("DELETE FROM vault_secrets", [])?;
                tx.execute("DELETE FROM vault_meta", [])?;
                Ok(())
            },
            |()| {
                if self.slot().take().is_some() {
                    self.store.inner.lock_state.bump();
                }
            },
        )?;
        self.store.checkpoint();
        Ok(())
    }

    /// Names (never values) of everything stored.
    pub fn list_keys(&self) -> Result<Vec<SecretKey>> {
        self.store.with_conn(|c| {
            let mut st =
                c.prepare_cached("SELECT owner, slot FROM vault_secrets ORDER BY owner, slot")?;
            let it = st.query_map([], |r| {
                Ok(SecretKey {
                    owner: r.get(0)?,
                    slot: r.get(1)?,
                })
            })?;
            let all: Vec<SecretKey> = it.collect::<std::result::Result<_, _>>()?;
            // The store's own bookkeeping (the binding key) is not a user secret.
            Ok(all
                .into_iter()
                .filter(|k| !crate::binding::is_meta_owner(&k.owner))
                .collect())
        })
    }

    /// Delete every secret of `owner`.
    pub fn delete_owner(&self, owner: &str) -> Result<()> {
        self.store.with_conn(|c| {
            c.prepare_cached("DELETE FROM vault_secrets WHERE owner = ?1")?
                .execute([owner])?;
            Ok(())
        })
    }
}

fn backend_uses_keychain_on(conn: &Connection) -> Result<bool> {
    let read = |key: &str| -> Result<Option<serde_json::Value>> {
        let raw: Option<String> = optional(conn.query_row(
            "SELECT value FROM settings WHERE key = ?1",
            [key],
            |r| r.get(0),
        ))?;
        Ok(raw.and_then(|r| serde_json::from_str(&r).ok()))
    };
    let choice: crate::settings::SecretBackendChoice = read("secret_backend")?
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    let resolved: Option<BackendKind> =
        read("secret_backend_resolved")?.and_then(|v| serde_json::from_value(v).ok());
    Ok(choice == crate::settings::SecretBackendChoice::Keychain
        || (choice == crate::settings::SecretBackendChoice::Auto
            && resolved == Some(BackendKind::Keychain)))
}

impl KdfParams {
    /// Component-wise maximum, so re-keying never weakens an existing vault.
    fn max_with(self, o: KdfParams) -> KdfParams {
        KdfParams {
            m_kib: self.m_kib.max(o.m_kib),
            t: self.t.max(o.t),
            p: self.p.max(o.p),
        }
    }
}

impl SecretStore for Vault {
    fn kind(&self) -> BackendKind {
        BackendKind::Vault
    }

    fn state(&self) -> Result<BackendState> {
        self.store.with_conn(|conn| {
            let meta = read_meta_on(conn)?;
            Ok(match (meta, self.cached()) {
                (None, Some(c)) => {
                    // Another handle or process reset the vault under the key this handle holds:
                    // drop it now; `with_conn` delivers to lock watchers once `conn` is released.
                    self.clear_if(&c.ident);
                    BackendState::NotInitialised
                }
                (None, None) => BackendState::NotInitialised,
                (Some(m), Some(c)) if c.ident == m.ident() => BackendState::Ready,
                (Some(_), Some(c)) => {
                    // Another handle or process re-keyed the vault under the key this handle holds:
                    // drop it now; `with_conn` delivers to lock watchers once `conn` is released.
                    self.clear_if(&c.ident);
                    BackendState::Locked
                }
                (Some(_), None) => BackendState::Locked,
            })
        })
    }

    fn set(&self, key: &SecretKey, value: &SecretString) -> Result<()> {
        let pinned = self.store.with_tx(|tx| self.set_on(tx, key, value))?;
        if pinned {
            self.store.notify(&crate::settings::SettingsChange {
                keys: vec!["secret_backend_resolved".into()],
            });
        }
        Ok(())
    }

    fn get(&self, key: &SecretKey) -> Result<Option<SecretString>> {
        self.store.with_read_tx(|tx| self.get_on(tx, key))
    }

    fn delete(&self, key: &SecretKey) -> Result<bool> {
        // Deleting does not need the key, so a locked vault can still drop
        // secrets of removed bookmarks.
        self.store.with_conn(|c| {
            Ok(
                c.prepare_cached("DELETE FROM vault_secrets WHERE owner = ?1 AND slot = ?2")?
                    .execute(params![key.owner, key.slot])?
                    > 0,
            )
        })
    }

    fn in_database_vault(&self) -> Option<&Vault> {
        Some(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vault() -> (Store, Vault) {
        let s = Store::open_in_memory().unwrap();
        let v = s.vault().with_params(KdfParams::weak_for_tests());
        (s, v)
    }

    fn ct_column(s: &Store) -> Vec<Vec<u8>> {
        s.with_conn(|c| {
            let mut st = c.prepare("SELECT ct FROM vault_secrets ORDER BY owner")?;
            let rows: Vec<Vec<u8>> = st
                .query_map([], |r| r.get(0))?
                .collect::<std::result::Result<_, _>>()?;
            Ok(rows)
        })
        .unwrap()
    }

    /// Flip the last byte of the ciphertext blobs (done in Rust so the column keeps its BLOB type).
    fn corrupt_vault_ct(s: &Store, table: &str, filter: &str) {
        let col = if table == "vault_meta" {
            "verifier_ct"
        } else {
            "ct"
        };
        s.with_conn(|c| {
            let rows: Vec<(i64, Vec<u8>)> = {
                let mut st = c.prepare(&format!("SELECT rowid, {col} FROM {table} {filter}"))?;
                let v: Vec<(i64, Vec<u8>)> = st
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<std::result::Result<_, _>>()?;
                v
            };
            for (rowid, mut ct) in rows {
                let last = ct.len() - 1;
                ct[last] ^= 0xff;
                c.execute(
                    &format!("UPDATE {table} SET {col} = ?1 WHERE rowid = ?2"),
                    params![ct, rowid],
                )?;
            }
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn lifecycle_states() {
        let (_s, v) = vault();
        assert_eq!(v.state().unwrap(), BackendState::NotInitialised);
        assert!(matches!(
            v.get(&SecretKey::password("a")),
            Err(Error::VaultNotInitialised)
        ));
        assert!(matches!(v.unlock("x"), Err(Error::VaultNotInitialised)));
        v.init("master").unwrap();
        assert_eq!(v.state().unwrap(), BackendState::Ready);
        assert!(matches!(
            v.init("again"),
            Err(Error::VaultAlreadyInitialised)
        ));
        v.lock();
        assert_eq!(v.state().unwrap(), BackendState::Locked);
        assert!(matches!(
            v.get(&SecretKey::password("a")),
            Err(Error::VaultLocked)
        ));
        assert!(matches!(
            v.set(&SecretKey::password("a"), &"x".into()),
            Err(Error::VaultLocked)
        ));
        v.unlock("master").unwrap();
        assert_eq!(v.state().unwrap(), BackendState::Ready);
    }

    #[test]
    fn empty_master_password_rejected() {
        let (_s, v) = vault();
        assert!(matches!(v.init(""), Err(Error::Invalid(_))));
    }

    #[test]
    fn set_get_delete_overwrite() {
        let (_s, v) = vault();
        v.init("m").unwrap();
        let k = SecretKey::password("bm1");
        assert!(v.get(&k).unwrap().is_none());
        v.set(&k, &"first".into()).unwrap();
        v.set(&k, &"second \u{1F510} unicode".into()).unwrap();
        assert_eq!(
            v.get(&k).unwrap().unwrap().expose(),
            "second \u{1F510} unicode"
        );
        assert!(v.delete(&k).unwrap());
        assert!(!v.delete(&k).unwrap());
        assert!(v.get(&k).unwrap().is_none());
    }

    #[test]
    fn wrong_password_is_detected_reliably() {
        let (_s, v) = vault();
        v.init("correct horse").unwrap();
        v.lock();
        for bad in [
            "",
            "wrong",
            "correct horse ",
            "Correct horse",
            "correct hors",
        ] {
            assert!(
                matches!(v.unlock(bad), Err(Error::WrongPassword)),
                "{bad:?}"
            );
            assert!(!v.is_unlocked());
        }
        v.unlock("correct horse").unwrap();
    }

    #[test]
    fn empty_value_and_long_value() {
        let (_s, v) = vault();
        v.init("m").unwrap();
        let k = SecretKey::new("o", "s");
        v.set(&k, &"".into()).unwrap();
        assert_eq!(v.get(&k).unwrap().unwrap().expose(), "");
        let big = "x".repeat(100_000);
        v.set(&k, &big.as_str().into()).unwrap();
        assert_eq!(v.get(&k).unwrap().unwrap().expose().len(), 100_000);
    }

    #[test]
    fn persists_across_reopen_and_nothing_plaintext_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let secret = "TOP-SECRET-PLAINTEXT-MARKER-123";
        {
            let s = Store::open_in_dir(dir.path()).unwrap();
            let v = s.vault().with_params(KdfParams::weak_for_tests());
            v.init("m").unwrap();
            v.set(&SecretKey::password("b"), &secret.into()).unwrap();
            s.close_gracefully().unwrap();
        }
        for entry in std::fs::read_dir(dir.path()).unwrap() {
            let bytes = std::fs::read(entry.unwrap().path()).unwrap();
            assert!(!bytes.windows(secret.len()).any(|w| w == secret.as_bytes()));
        }
        let s = Store::open_in_dir(dir.path()).unwrap();
        let v = s.vault();
        assert_eq!(v.state().unwrap(), BackendState::Locked);
        v.unlock("m").unwrap();
        assert_eq!(
            v.get(&SecretKey::password("b")).unwrap().unwrap().expose(),
            secret
        );
    }

    #[test]
    fn tampered_ciphertext_is_detected() {
        let (s, v) = vault();
        v.init("m").unwrap();
        let k = SecretKey::password("b");
        v.set(&k, &"value".into()).unwrap();
        corrupt_vault_ct(&s, "vault_secrets", "");
        assert!(matches!(v.get(&k), Err(Error::Tampered)));
    }

    #[test]
    fn rows_cannot_be_swapped_between_slots() {
        let (s, v) = vault();
        v.init("m").unwrap();
        v.set(&SecretKey::password("a"), &"aaa".into()).unwrap();
        v.set(&SecretKey::password("b"), &"bbb".into()).unwrap();
        s.with_conn(|c| {
            c.execute(
                "UPDATE vault_secrets SET nonce = (SELECT nonce FROM vault_secrets WHERE owner='a'),
                 ct = (SELECT ct FROM vault_secrets WHERE owner='a') WHERE owner = 'b'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        assert!(matches!(
            v.get(&SecretKey::password("b")),
            Err(Error::Tampered)
        ));
        assert_eq!(
            v.get(&SecretKey::password("a")).unwrap().unwrap().expose(),
            "aaa"
        );
    }

    #[test]
    fn nul_bytes_in_names_cannot_alias_rows() {
        let (s, v) = vault();
        v.init("m").unwrap();
        v.set(&SecretKey::new("a", "b\0c"), &"for-a".into())
            .unwrap();
        // Re-key the row to owner "a\0b", slot "c" (what the old NUL-joined AAD could not tell apart).
        s.with_conn(|c| {
            c.execute(
                "UPDATE vault_secrets SET owner = 'a' || char(0) || 'b', slot = 'c'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        assert!(matches!(
            v.get(&SecretKey::new("a\0b", "c")),
            Err(Error::Tampered)
        ));
    }

    #[test]
    fn tampered_verifier_reads_as_wrong_password() {
        let (s, v) = vault();
        v.init("m").unwrap();
        v.lock();
        corrupt_vault_ct(&s, "vault_meta", "");
        assert!(matches!(v.unlock("m"), Err(Error::WrongPassword)));
    }

    #[test]
    fn change_master_password_reencrypts_everything() {
        let (s, v) = vault();
        v.init("old").unwrap();
        for i in 0..20 {
            v.set(
                &SecretKey::new(format!("bm{i}"), "password"),
                &format!("pw-{i}").as_str().into(),
            )
            .unwrap();
        }
        let before = ct_column(&s);
        assert!(matches!(
            v.change_master_password("not-old", "new"),
            Err(Error::WrongPassword)
        ));
        v.change_master_password("old", "new").unwrap();
        let after = ct_column(&s);
        assert_eq!(before.len(), after.len());
        assert!(before.iter().zip(&after).all(|(a, b)| a != b));
        v.lock();
        assert!(matches!(v.unlock("old"), Err(Error::WrongPassword)));
        v.unlock("new").unwrap();
        for i in 0..20 {
            assert_eq!(
                v.get(&SecretKey::new(format!("bm{i}"), "password"))
                    .unwrap()
                    .unwrap()
                    .expose(),
                format!("pw-{i}")
            );
        }
    }

    #[test]
    fn the_password_change_report_names_the_rows_it_could_not_re_encrypt() {
        let (s, v) = vault();
        v.init("old").unwrap();
        v.set(&SecretKey::password("a"), &"A".into()).unwrap();
        v.set(&SecretKey::password("b"), &"B".into()).unwrap();
        corrupt_vault_ct(&s, "vault_secrets", "WHERE owner = 'b'");
        let left = v
            .change_master_password_report("old", "new")
            .unwrap()
            .unreadable;
        assert_eq!(left, vec![SecretKey::password("b")]);
        // The row is kept (not deleted) and still unreadable.
        assert!(v.list_keys().unwrap().contains(&SecretKey::password("b")));
        assert!(v.get(&SecretKey::password("b")).is_err());
        // A later change names the same row again.
        let again = v
            .change_master_password_report("new", "newer")
            .unwrap()
            .unreadable;
        assert_eq!(again, vec![SecretKey::password("b")]);
        assert_eq!(
            v.get(&SecretKey::password("a")).unwrap().unwrap().expose(),
            "A"
        );
    }

    #[test]
    fn a_damaged_bookkeeping_row_is_counted_not_skipped_silently() {
        let (s, v) = vault();
        v.init("old").unwrap();
        v.set(&SecretKey::password("a"), &"A".into()).unwrap();
        v.set(&SecretKey::password("b"), &"B".into()).unwrap();
        v.set(&SecretKey::new("meta:ai", "k"), &"M".into()).unwrap();
        corrupt_vault_ct(
            &s,
            "vault_secrets",
            "WHERE owner = 'b' OR owner = 'meta:ai'",
        );
        let r = v.change_master_password_report("old", "new").unwrap();
        // A user secret is named; the store's own row is only counted (its name is no use to a
        // person), but it is not silently skipped.
        assert_eq!(r.unreadable, vec![SecretKey::password("b")]);
        assert_eq!(r.internal_unreadable, 1);
    }

    #[test]
    fn an_undecryptable_row_does_not_block_a_password_change() {
        let (s, v) = vault();
        v.init("old").unwrap();
        v.set(&SecretKey::password("a"), &"A".into()).unwrap();
        v.set(&SecretKey::password("b"), &"B".into()).unwrap();
        corrupt_vault_ct(&s, "vault_secrets", "WHERE owner = 'b'");
        // The one bad row used to make the change impossible (the only way out was to reset the
        // vault). It must go through, and the readable secret must follow the new password.
        v.change_master_password("old", "new").unwrap();
        v.lock();
        assert!(matches!(v.unlock("old"), Err(Error::WrongPassword)));
        v.unlock("new").unwrap();
        assert_eq!(
            v.get(&SecretKey::password("a")).unwrap().unwrap().expose(),
            "A"
        );
    }

    #[test]
    fn reset_wipes_vault() {
        let (_s, v) = vault();
        v.init("m").unwrap();
        v.set(&SecretKey::password("a"), &"A".into()).unwrap();
        v.reset().unwrap();
        assert_eq!(v.state().unwrap(), BackendState::NotInitialised);
        assert!(v.list_keys().unwrap().is_empty());
        v.init("fresh").unwrap();
        assert!(v.get(&SecretKey::password("a")).unwrap().is_none());
    }

    #[test]
    fn reset_clears_vault_secret_bindings_but_preserves_keychain_bindings() {
        let (s, v) = vault();
        v.init("m").unwrap();
        let b = s
            .create_bookmark(crate::model::Bookmark::ssh("srv", "h.example", "alice"))
            .unwrap();
        let key = SecretKey::password(&b.id);
        s.save_secret(&v, &key, &"pw".into(), None).unwrap();
        assert!(s.secret_binding(&key).unwrap().is_some());

        v.reset().unwrap();
        assert!(
            s.secret_binding(&key).unwrap().is_none(),
            "vault-owned binding must be cleared on Vault::reset"
        );

        // When keychain is the active backend, resetting an old vault must not wipe
        // keychain-owned bindings.
        let (s2, v2) = vault();
        v2.init("m").unwrap();
        let b2 = s2
            .create_bookmark(crate::model::Bookmark::ssh("srv2", "h2.example", "bob"))
            .unwrap();
        let key2 = SecretKey::password(&b2.id);
        s2.save_secret(&v2, &key2, &"pw2".into(), None).unwrap();
        s2.update_settings(|cfg| {
            cfg.secret_backend = crate::settings::SecretBackendChoice::Keychain;
            cfg.secret_backend_resolved = Some(BackendKind::Keychain);
        })
        .unwrap();
        v2.reset().unwrap();
        assert!(
            s2.secret_binding(&key2).unwrap().is_some(),
            "keychain-owned binding must survive Vault::reset"
        );
    }

    #[test]
    fn delete_owner_and_locked_delete() {
        let (_s, v) = vault();
        v.init("m").unwrap();
        v.set(&SecretKey::password("a"), &"1".into()).unwrap();
        v.set(&SecretKey::passphrase("a"), &"2".into()).unwrap();
        v.set(&SecretKey::password("b"), &"3".into()).unwrap();
        v.lock();
        v.delete_owner("a").unwrap();
        assert_eq!(v.list_keys().unwrap(), vec![SecretKey::password("b")]);
    }

    #[test]
    fn debug_output_has_no_secrets() {
        let (_s, v) = vault();
        v.init("super-secret-master").unwrap();
        v.set(&SecretKey::password("a"), &"super-secret-value".into())
            .unwrap();
        let d = format!(
            "{v:?} {:?} {:?}",
            v.list_keys().unwrap(),
            v.get(&SecretKey::password("a"))
        );
        assert!(!d.contains("super-secret"));
        for e in [
            Error::WrongPassword,
            Error::Tampered,
            Error::VaultLocked,
            Error::VaultChanged,
        ] {
            assert!(!format!("{e} {e:?}").contains("super-secret"));
        }
    }

    #[test]
    fn works_across_threads() {
        let (_s, v) = vault();
        v.init("m").unwrap();
        let handles: Vec<_> = (0..4)
            .map(|i| {
                let v = v.clone();
                std::thread::spawn(move || {
                    for j in 0..10 {
                        let k = SecretKey::new(format!("t{i}"), format!("s{j}"));
                        v.set(&k, &format!("{i}-{j}").as_str().into()).unwrap();
                        assert_eq!(v.get(&k).unwrap().unwrap().expose(), format!("{i}-{j}"));
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(v.list_keys().unwrap().len(), 40);
    }

    // ---- two handles on one file (two processes behave the same way) -------

    fn two_handles() -> (tempfile::TempDir, Vault, Vault) {
        let d = tempfile::tempdir().unwrap();
        let a = Store::open_in_dir(d.path())
            .unwrap()
            .vault()
            .with_params(KdfParams::weak_for_tests());
        let b = Store::open_in_dir(d.path())
            .unwrap()
            .vault()
            .with_params(KdfParams::weak_for_tests());
        (d, a, b)
    }

    #[test]
    fn stale_key_after_password_change_by_another_handle() {
        let (_d, a, b) = two_handles();
        a.init("old").unwrap();
        a.set(&SecretKey::password("x"), &"X-secret".into())
            .unwrap();
        b.unlock("old").unwrap();
        b.change_master_password("old", "new").unwrap();

        // A's cached key is dead: it must say so (the look at the state drops the key, as a lock) and must not write anything.
        assert_eq!(a.state().unwrap(), BackendState::Locked);
        assert!(
            !a.is_unlocked(),
            "the stale key was dropped by the state check"
        );
        let before = a.list_keys().unwrap();
        let r = a.set(&SecretKey::password("y"), &"Y-secret".into());
        assert!(matches!(r, Err(Error::VaultLocked)), "{r:?}");
        assert_eq!(
            a.list_keys().unwrap(),
            before,
            "no row sealed under the old key"
        );
        assert!(matches!(
            a.get(&SecretKey::password("x")),
            Err(Error::VaultLocked)
        ));
        // After unlocking with the new password everything is consistent.
        a.unlock("new").unwrap();
        a.set(&SecretKey::password("y"), &"Y-secret".into())
            .unwrap();
        assert_eq!(
            b.get(&SecretKey::password("y")).unwrap().unwrap().expose(),
            "Y-secret"
        );
        assert_eq!(
            b.get(&SecretKey::password("x")).unwrap().unwrap().expose(),
            "X-secret"
        );
    }

    #[test]
    fn stale_change_of_password_is_refused() {
        let (_d, a, b) = two_handles();
        a.init("one").unwrap();
        b.unlock("one").unwrap();
        b.change_master_password("one", "two").unwrap();
        // A still believes the password is "one" but the vault moved on: wrong password, nothing changes.
        assert!(a.change_master_password("one", "three").is_err());
        b.lock();
        b.unlock("two").unwrap();
    }

    #[test]
    fn stale_key_after_reset_by_another_handle() {
        let (_d, a, b) = two_handles();
        a.init("old").unwrap();
        b.reset().unwrap();
        assert_eq!(a.state().unwrap(), BackendState::NotInitialised);
        let r = a.set(&SecretKey::password("z"), &"Z".into());
        assert!(matches!(r, Err(Error::VaultNotInitialised)), "{r:?}");
        assert!(b.list_keys().unwrap().is_empty(), "no orphan row");
        b.init("fresh").unwrap();
        // A's old key does not match the re-created vault either.
        assert!(matches!(
            a.set(&SecretKey::password("z"), &"Z".into()),
            Err(Error::VaultLocked) | Err(Error::VaultNotInitialised)
        ));
        assert!(b.list_keys().unwrap().is_empty());
    }

    #[test]
    fn state_after_external_reset_wipes_cached_key_and_leases() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let sa = Store::open(&path).unwrap();
        let sb = Store::open(&path).unwrap();
        let a = sa.vault().with_params(KdfParams::weak_for_tests());
        let b = sb.vault().with_params(KdfParams::weak_for_tests());
        a.init("old").unwrap();
        let tok = sa.lock_token();
        let lease = sa.lease(tok.clone(), SecretString::new("top-secret"));
        let fired = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let f2 = fired.clone();
        let _watch = sa.watch_lock(&tok, move || {
            f2.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        b.reset().unwrap();
        assert_eq!(a.state().unwrap(), BackendState::NotInitialised);
        assert!(
            !a.is_unlocked(),
            "cached key must be wiped when state() observes an external reset"
        );
        assert!(
            lease.with(|_| ()).is_none(),
            "live leases must be invalidated when state() observes an external reset"
        );
        assert!(
            fired.load(std::sync::atomic::Ordering::SeqCst),
            "lock watchers must fire when state() observes an external reset"
        );
    }

    #[test]
    fn pin_vault_notifies_settings_subscribers() {
        let s = Store::open_in_memory().unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen2 = seen.clone();
        let _sub = s.subscribe_settings(move |ch| {
            seen2.lock().unwrap().extend(ch.keys.clone());
        });
        let v = s.vault().with_params(KdfParams::weak_for_tests());
        v.init("pw").unwrap();
        assert!(
            seen.lock()
                .unwrap()
                .iter()
                .any(|k| k == "secret_backend_resolved"),
            "pinning secret_backend_resolved must notify settings subscribers"
        );
    }

    #[test]
    fn concurrent_sets_and_password_change_never_leave_undecryptable_rows() {
        let s = Store::open_in_memory().unwrap();
        let v = s.vault().with_params(KdfParams::weak_for_tests());
        v.init("old").unwrap();
        let writers: Vec<_> = (0..3)
            .map(|i| {
                let v = v.clone();
                std::thread::spawn(move || {
                    for j in 0..30 {
                        // Errors are acceptable during the change; silent bad rows are not.
                        let _ = v.set(
                            &SecretKey::new(format!("w{i}"), format!("s{j}")),
                            &"value".into(),
                        );
                    }
                })
            })
            .collect();
        v.change_master_password("old", "new").unwrap();
        for w in writers {
            w.join().unwrap();
        }
        v.lock();
        v.unlock("new").unwrap();
        for k in v.list_keys().unwrap() {
            assert_eq!(
                v.get(&k).unwrap().unwrap().expose(),
                "value",
                "row {k:?} must decrypt under the new key"
            );
        }
    }

    #[test]
    fn password_change_leaves_no_old_salt_or_ciphertext_in_files() {
        let d = tempfile::tempdir().unwrap();
        let s = Store::open_in_dir(d.path()).unwrap();
        let v = s.vault().with_params(KdfParams::weak_for_tests());
        v.init("old").unwrap();
        for i in 0..30 {
            v.set(
                &SecretKey::new(format!("pad{i}"), "password"),
                &format!("padding-value-{i}").as_str().into(),
            )
            .unwrap();
        }
        let old_ct = ct_column(&s).remove(5);
        let old_salt: Vec<u8> = s
            .with_conn(|c| Ok(c.query_row("SELECT salt FROM vault_meta", [], |r| r.get(0))?))
            .unwrap();
        s.close_gracefully().unwrap();
        v.change_master_password("old", "new").unwrap();
        // No explicit close: change_master_password itself must have checkpointed.
        for e in std::fs::read_dir(d.path()).unwrap() {
            let p = e.unwrap().path();
            let b = std::fs::read(&p).unwrap();
            assert!(
                !b.windows(old_salt.len()).any(|w| w == old_salt.as_slice()),
                "old salt left in {}",
                p.display()
            );
            assert!(
                !b.windows(old_ct.len()).any(|w| w == old_ct.as_slice()),
                "old ciphertext left in {}",
                p.display()
            );
        }
    }

    #[test]
    fn deleted_and_reset_secrets_do_not_linger() {
        let d = tempfile::tempdir().unwrap();
        let s = Store::open_in_dir(d.path()).unwrap();
        let v = s.vault().with_params(KdfParams::weak_for_tests());
        v.init("m").unwrap();
        v.set(
            &SecretKey::password("gone"),
            &"x".repeat(200).as_str().into(),
        )
        .unwrap();
        let ct: Vec<u8> = s
            .with_conn(|c| Ok(c.query_row("SELECT ct FROM vault_secrets", [], |r| r.get(0))?))
            .unwrap();
        s.close_gracefully().unwrap();
        v.delete(&SecretKey::password("gone")).unwrap();
        s.close_gracefully().unwrap();
        for e in std::fs::read_dir(d.path()).unwrap() {
            let b = std::fs::read(e.unwrap().path()).unwrap();
            assert!(
                !b.windows(ct.len()).any(|w| w == ct.as_slice()),
                "deleted ciphertext still on disk"
            );
        }
        v.reset().unwrap();
        let meta_gone: i64 = s
            .with_conn(|c| Ok(c.query_row("SELECT COUNT(*) FROM vault_meta", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(meta_gone, 0);
    }

    #[test]
    fn verifying_a_password_never_unlocks() {
        let s = Store::open_in_memory().unwrap();
        let v = s.vault().with_params(KdfParams::weak_for_tests());
        v.init("pw").unwrap();
        v.lock();
        assert!(matches!(
            v.verify_password("nope"),
            Err(Error::WrongPassword)
        ));
        v.verify_password("pw").unwrap();
        assert!(!v.is_unlocked(), "verify_password is not unlock");
    }

    #[test]
    fn a_lock_that_lands_during_a_re_key_is_not_undone() {
        // The vault is unlocked when the change starts and locked by the time it finishes: the
        // data is under the new password, but the vault stays locked. Default (slow) KDF
        // parameters make the window wide enough to land in.
        let s = Store::open_in_memory().unwrap();
        let v = s.vault();
        v.init("pw").unwrap();
        let v2 = v.clone();
        let t = std::thread::spawn(move || v2.change_master_password("pw", "pw2"));
        std::thread::sleep(std::time::Duration::from_millis(50));
        v.lock();
        t.join().unwrap().unwrap();
        assert!(!v.is_unlocked(), "the lock that landed meanwhile stands");
        v.unlock("pw2").unwrap();
    }

    #[test]
    fn a_write_with_a_stale_key_reports_the_change_and_drops_the_key() {
        let (_d, a, b) = two_handles();
        a.init("old").unwrap();
        b.unlock("old").unwrap();
        b.change_master_password("old", "new").unwrap();
        // No look at the state first: the write itself finds the key stale.
        let r = a.set(&SecretKey::password("y"), &"Y-secret".into());
        assert!(matches!(r, Err(Error::VaultChanged)), "{r:?}");
        assert!(!a.is_unlocked());
    }
}
