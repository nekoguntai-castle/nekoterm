//! Versioned JSON export/import (settings sync, backups, moving machines).
//!
//! One document holds groups, bookmarks, user themes and the portable
//! settings. Secrets are excluded unless the caller supplies a passphrase, in
//! which case they are added as an encrypted section (Argon2id +
//! XChaCha20-Poly1305, same primitives as the vault). Imports merge by id with a
//! chosen strategy and can be run as a dry run that reports exactly what a real
//! run would do.

use std::collections::{HashMap, HashSet};

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::binding::SecretRead;
use crate::bookmarks::{
    get_group_raw, get_raw, group_exists, insert_group_raw, insert_raw, update_group_raw,
    update_raw_with_stored,
};
use crate::crypto::{self, KdfParams};
use crate::error::{Error, Result};
use crate::layouts::{self, SavedLayout};
use crate::model::{Bookmark, Extra, Group, JumpHost, Proxy, Risk, Session};
use crate::pinned_paths::{self, PinnedPath};
use crate::quick_commands::{self, QuickCommand, QuickCommandInput};
use crate::secrets::{
    describe_destination, describe_session_destination, secret_keys_for_bookmark,
    unbound_secret_keys, BackendKind, BackendState, SecretKey, SecretStore, SecretString,
};
use crate::store::Store;
use crate::theme::{builtin_theme, insert_theme, Theme};
use crate::util::{new_id, now_ms};

pub const FORMAT: &str = "nekoterm-export";
/// Version 2 records, with every exported secret, the destination it is bound to (the entry's
/// `dest`, authenticated with the entry). Version 1 files are still read, but their secrets carry
/// no destination and are therefore not imported. Version 3 adds `profiles` and gives a bookmark
/// `overrides` and `profile_id` in place of the `terminal` object (which is still read), so a build
/// that does not know profiles refuses the file instead of silently dropping them.
pub const FORMAT_VERSION: u32 = 3;

const EXPORT_VERIFIER: &[u8] = b"nekoterm-export-verifier-v1";
const EXPORT_VERIFIER_AAD: &[u8] = b"nekoterm-export-verifier";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EncEntry {
    pub owner: String,
    pub slot: String,
    pub nonce: String,
    pub ct: String,
    /// The destination the secret was bound to when it was exported (`binding.rs`). Part of the
    /// authenticated data of the entry. Absent in version 1 files and for secrets that are not bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dest: Option<String>,
}

/// An entry's associated data: its place, plus its destination when it has one.
fn entry_aad(owner: &str, slot: &str, dest: Option<&str>) -> Vec<u8> {
    let mut v = crypto::secret_aad(owner, slot);
    if let Some(d) = dest {
        v.extend_from_slice(b"dest");
        v.extend_from_slice(&(d.len() as u32).to_le_bytes());
        v.extend_from_slice(d.as_bytes());
    }
    v
}

/// One secret read from a document: where it goes, its value, the destination the file says it
/// was bound to.
pub(crate) type Imported = (SecretKey, SecretString, Option<String>);

/// Secrets section: everything is base64; nothing here is plaintext.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EncryptedSecrets {
    pub cipher: String,
    pub kdf: KdfParams,
    pub salt: String,
    pub verifier_nonce: String,
    pub verifier_ct: String,
    pub entries: Vec<EncEntry>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExportDoc {
    pub format: String,
    pub version: u32,
    pub exported_at: i64,
    pub app: String,
    #[serde(default)]
    pub groups: Vec<Group>,
    #[serde(default)]
    pub bookmarks: Vec<Bookmark>,
    #[serde(default)]
    pub themes: Vec<Theme>,
    /// Saved snippets of text. The "reviewed" mark is not part of a file (see `quick_commands`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub quick_commands: Vec<QuickCommand>,
    /// Named profiles (sparse setting layers). Machine-local `default_profile_id` is never exported.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub profiles: Vec<crate::profiles::Profile>,
    /// Saved workspace layouts. The "reviewed" mark is not exported.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub layouts: Vec<SavedLayout>,
    /// Pinned remote folders per host.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pinned_paths: Vec<PinnedPath>,
    #[serde(default)]
    pub settings: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secrets: Option<EncryptedSecrets>,
    #[serde(flatten)]
    pub extra: Extra,
}

impl ExportDoc {
    pub fn empty() -> ExportDoc {
        ExportDoc {
            format: FORMAT.into(),
            version: FORMAT_VERSION,
            exported_at: now_ms(),
            app: format!("nekoterm-store {}", env!("CARGO_PKG_VERSION")),
            groups: vec![],
            bookmarks: vec![],
            themes: vec![],
            quick_commands: vec![],
            profiles: vec![],
            layouts: vec![],
            pinned_paths: vec![],
            settings: Map::new(),
            secrets: None,
            extra: Extra::new(),
        }
    }
}

#[derive(Default)]
pub struct ExportOptions<'a> {
    /// Include secrets, encrypted under this passphrase, read from this store.
    pub secrets: Option<(&'a dyn SecretStore, &'a str)>,
    pub kdf: KdfParams,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeStrategy {
    /// Keep what is already here when ids collide.
    Skip,
    /// Replace the local item with the imported one.
    Overwrite,
    /// Import the colliding item as a new item with a fresh id.
    Duplicate,
}

/// An imported profile has the name of a different local profile (another id).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProfileNameClash {
    /// Keep both: the new profile gets `name (copy)`, `name (copy 2)`, ...
    #[default]
    KeepBoth,
    /// Replace the local profile of that name with the imported content. The local profile keeps
    /// its id and position, so the bookmarks that name it keep working, and imported bookmarks
    /// that name the file's id are pointed at it.
    Replace,
}

pub struct ImportOptions<'a> {
    pub strategy: MergeStrategy,
    /// Compute the report but change nothing.
    pub dry_run: bool,
    /// Passphrase for the document's encrypted secrets section, if present.
    pub passphrase: Option<&'a str>,
    /// Where imported secrets are written.
    pub secrets: Option<&'a dyn SecretStore>,
    pub include_settings: bool,
    /// The report of the dry run the user confirmed. A real run whose effects differ from it (see
    /// [`ImportReport::same_effect`]) rolls back with [`Error::ImportChanged`] instead of applying
    /// something that was not shown.
    pub expect: Option<&'a ImportReport>,
    /// What to do with an imported profile whose name a different local profile already has.
    pub profile_name_clash: ProfileNameClash,
}

impl Default for ImportOptions<'_> {
    fn default() -> Self {
        ImportOptions {
            strategy: MergeStrategy::Skip,
            dry_run: false,
            passphrase: None,
            secrets: None,
            include_settings: true,
            expect: None,
            profile_name_clash: ProfileNameClash::KeepBoth,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Created,
    Updated,
    Skipped,
    Duplicated,
    Invalid,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub kind: &'static str,
    pub id: String,
    pub name: String,
    pub action: Action,
}

/// An imported bookmark that runs or types something (see [`Risk`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RiskyBookmark {
    pub id: String,
    pub title: String,
    pub what: Risk,
}

/// A bookmark (or one of its inline jump hosts) that points somewhere else after an Overwrite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostChange {
    pub id: String,
    pub title: String,
    /// `user@host:port`, or `jump host user@host:port`.
    pub old: String,
    pub new: String,
}

/// An imported bookmark that the import adds as a new bookmark although a bookmark already here
/// goes to the same place (the same [`Session::destination_key`], reached through the same jump
/// hosts and proxy, or RDP domain): importing it makes a second
/// bookmark for that place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SameTarget {
    /// The imported bookmark: its id and title in the file.
    pub id: String,
    pub title: String,
    /// The bookmark already here that goes to the same place.
    pub existing_id: String,
    pub existing_title: String,
    /// `user@host:port` both go to, as the bookmark already here writes it (not resolved through
    /// ssh_config), for messages.
    pub destination: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub created: usize,
    pub updated: usize,
    pub skipped: usize,
    pub duplicated: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportReport {
    pub dry_run: bool,
    pub groups: Counts,
    pub bookmarks: Counts,
    pub themes: Counts,
    pub quick_commands: Counts,
    pub profiles: Counts,
    pub layouts: Counts,
    pub pinned_paths: Counts,
    /// Of the quick commands this import wrote, how many are unreviewed afterwards (a created
    /// one, or one whose text or Enter flag the file changed). An overwrite that changed nothing
    /// sent leaves a reviewed command reviewed and is not counted.
    pub quick_unreviewed: usize,
    /// Of the layouts this import wrote that run startup commands or open remote sessions, how many
    /// are unreviewed afterwards and will ask for confirmation before running.
    pub layouts_unreviewed: usize,
    pub settings: Counts,
    pub secrets_imported: usize,
    /// Imported bookmarks that run or type something (one entry per bookmark and kind of
    /// thing). The caller must show these and ask for an extra confirmation when non-empty.
    pub risky: Vec<RiskyBookmark>,
    /// Bookmarks whose destination changes under Overwrite (old and new shown). Their saved
    /// secrets for the old destination are dropped, not sent to the new one.
    pub host_changes: Vec<HostChange>,
    /// New bookmarks that go to the same place as a bookmark already here (matched against the
    /// bookmarks as they were before this import), each naming that bookmark.
    pub same_target: Vec<SameTarget>,
    /// Saved secrets that existed and were dropped because their destination changed.
    pub secrets_dropped: Vec<SecretKey>,
    /// Per-item detail, in document order.
    pub changes: Vec<Change>,
    /// Anything skipped, dropped or approximated, in plain words.
    pub warnings: Vec<String>,
    /// The stored `keybindings` after this import, when it writes that setting (the current
    /// ones combined with the imported ones as the chosen strategy decides). The caller runs its
    /// real loader on it to say what would happen.
    pub keybindings_after: Option<std::collections::BTreeMap<String, String>>,
}

impl ImportReport {
    fn counts(&mut self, kind: &'static str) -> &mut Counts {
        match kind {
            "group" => &mut self.groups,
            "bookmark" => &mut self.bookmarks,
            "theme" => &mut self.themes,
            "quick command" => &mut self.quick_commands,
            "profile" => &mut self.profiles,
            "layout" => &mut self.layouts,
            "pinned folder" => &mut self.pinned_paths,
            _ => &mut self.settings,
        }
    }
    fn record(&mut self, kind: &'static str, id: &str, name: &str, action: Action) {
        let c = self.counts(kind);
        match action {
            Action::Created => c.created += 1,
            Action::Updated => c.updated += 1,
            Action::Skipped | Action::Invalid => c.skipped += 1,
            Action::Duplicated => c.duplicated += 1,
        }
        self.changes.push(Change {
            kind,
            id: id.into(),
            name: name.into(),
            action,
        });
    }
    /// A line of detail that does not count as an item of its own (a keybinding inside the
    /// `keybindings` setting).
    fn detail(&mut self, kind: &'static str, id: &str, name: &str, action: Action) {
        self.changes.push(Change {
            kind,
            id: id.into(),
            name: name.into(),
            action,
        });
    }
    /// The report without ids: `(kind, name, action)` per item. Use this to
    /// compare a dry run with the real run: under `Duplicate` the new ids are
    /// generated at run time and differ between the two.
    pub fn comparable(&self) -> Vec<(&'static str, String, Action)> {
        self.changes
            .iter()
            .map(|c| (c.kind, c.name.clone(), c.action))
            .collect()
    }

    /// Do two reports describe the same effects? Compares everything a user is shown and confirms:
    /// per-item results (without generated ids), counts, secrets, the risky, host-change and
    /// same-place lists and the warnings; not the dry-run flag.
    pub fn same_effect(&self, other: &ImportReport) -> bool {
        let risky = |r: &ImportReport| {
            r.risky
                .iter()
                .map(|x| (x.title.clone(), x.what))
                .collect::<Vec<_>>()
        };
        let moves = |r: &ImportReport| {
            r.host_changes
                .iter()
                .map(|x| (x.title.clone(), x.old.clone(), x.new.clone()))
                .collect::<Vec<_>>()
        };
        self.comparable() == other.comparable()
            && self.secrets_imported == other.secrets_imported
            && self.secrets_dropped == other.secrets_dropped
            && risky(self) == risky(other)
            && moves(self) == moves(other)
            && self.same_target == other.same_target
            && self.warnings == other.warnings
    }

    /// True when the import adds something the user should confirm explicitly.
    pub fn needs_confirmation(&self) -> bool {
        !self.risky.is_empty() || !self.host_changes.is_empty()
    }

    pub fn total_changes(&self) -> usize {
        [
            self.groups,
            self.bookmarks,
            self.themes,
            self.quick_commands,
            self.profiles,
            self.layouts,
            self.pinned_paths,
            self.settings,
        ]
        .iter()
        .map(|c| c.created + c.updated + c.duplicated)
        .sum()
    }
}

/// `name (copy)`, or `name (copy 2)`, `name (copy 3)`, ... : the first one no row of `table`
/// carries yet. Used for the copies an import with Duplicate makes, so they can be told apart.
pub(crate) fn copy_name(tx: &Connection, table: &str, column: &str, name: &str) -> Result<String> {
    let taken = |candidate: &str| -> Result<bool> {
        let n: i64 = tx.query_row(
            &format!("SELECT COUNT(*) FROM {table} WHERE {column} = ?1"),
            [candidate],
            |r| r.get(0),
        )?;
        Ok(n > 0)
    };
    let first = format!("{name} (copy)");
    if !taken(&first)? {
        return Ok(first);
    }
    for n in 2..10_000 {
        let c = format!("{name} (copy {n})");
        if !taken(&c)? {
            return Ok(c);
        }
    }
    Ok(format!("{name} (copy {})", new_id()))
}

// ---------------------------------------------------------------------------
// Secret enumeration and encryption
// ---------------------------------------------------------------------------

pub(crate) fn encrypt_secrets(
    items: &[Imported],
    passphrase: &str,
    kdf: KdfParams,
) -> Result<EncryptedSecrets> {
    if passphrase.is_empty() {
        return Err(Error::Invalid("export passphrase must not be empty".into()));
    }
    let salt = crypto::new_salt()?;
    let key = crypto::derive_key(passphrase, &salt, kdf)?;
    let (vn, vc) = crypto::seal(&key, EXPORT_VERIFIER_AAD, EXPORT_VERIFIER)?;
    let mut entries = Vec::new();
    for (k, v, dest) in items {
        let (n, c) = crypto::seal(
            &key,
            &entry_aad(&k.owner, &k.slot, dest.as_deref()),
            v.expose().as_bytes(),
        )?;
        entries.push(EncEntry {
            owner: k.owner.clone(),
            slot: k.slot.clone(),
            nonce: B64.encode(n),
            ct: B64.encode(c),
            dest: dest.clone(),
        });
    }
    Ok(EncryptedSecrets {
        cipher: "xchacha20poly1305".into(),
        kdf,
        salt: B64.encode(salt),
        verifier_nonce: B64.encode(vn),
        verifier_ct: B64.encode(vc),
        entries,
    })
}

pub(crate) fn decrypt_secrets(enc: &EncryptedSecrets, passphrase: &str) -> Result<Vec<Imported>> {
    if enc.cipher != "xchacha20poly1305" {
        return Err(Error::BadExport(format!(
            "unsupported secrets cipher {:?}",
            enc.cipher
        )));
    }
    let dec = |s: &str| {
        B64.decode(s)
            .map_err(|_| Error::BadExport("secrets section is not valid base64".into()))
    };
    let key = crypto::derive_key(passphrase, &dec(&enc.salt)?, enc.kdf)?;
    match crypto::open(
        &key,
        EXPORT_VERIFIER_AAD,
        &dec(&enc.verifier_nonce)?,
        &dec(&enc.verifier_ct)?,
    ) {
        Ok(p) if p.as_slice() == EXPORT_VERIFIER => {}
        _ => return Err(Error::WrongPassword),
    }
    let mut out = Vec::new();
    for e in &enc.entries {
        let plain = crypto::open(
            &key,
            &entry_aad(&e.owner, &e.slot, e.dest.as_deref()),
            &dec(&e.nonce)?,
            &dec(&e.ct)?,
        )?;
        let text = std::str::from_utf8(&plain).map_err(|_| Error::Tampered)?;
        out.push((
            SecretKey::new(&e.owner, &e.slot),
            SecretString::new(text),
            e.dest.clone(),
        ));
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Export
// ---------------------------------------------------------------------------

impl Store {
    pub fn export(&self, opts: &ExportOptions<'_>) -> Result<ExportDoc> {
        Ok(self.export_with_report(opts)?.0)
    }

    /// As [`Store::export`], also returning the saved secrets that were **left out** because
    /// nothing proves which destination they belong to ([`SecretRead::Unbound`] and
    /// [`SecretRead::Unrecorded`]): an export carries only secrets whose binding checks out,
    /// each with the destination it is bound to.
    pub fn export_with_report(
        &self,
        opts: &ExportOptions<'_>,
    ) -> Result<(ExportDoc, Vec<SecretKey>)> {
        crate::secrets::warm_resolver();
        let mut skipped = Vec::new();
        let mut doc = ExportDoc::empty();
        doc.groups = self.list_groups()?;
        doc.bookmarks = self.list_bookmarks()?;
        doc.themes = self.list_user_themes()?;
        doc.quick_commands = self.list_quick_commands()?;
        doc.profiles = self.list_profiles()?;
        for p in &mut doc.profiles {
            crate::profiles::strip_local_paths(&mut p.values);
        }
        doc.layouts = self.list_layouts()?;
        doc.pinned_paths = self.list_all_pinned_paths()?;
        doc.settings = self.settings_map()?;
        // Only the allow-list leaves the machine.
        doc.settings.retain(|k, _| crate::settings::is_exchanged(k));
        if let Some((store, passphrase)) = opts.secrets {
            let token = self.lock_token();
            match store.state()? {
                BackendState::Ready => {}
                BackendState::Locked => return Err(Error::VaultLocked),
                BackendState::NotInitialised => return Err(Error::VaultNotInitialised),
            }
            let mut items = Vec::new();
            for b in &doc.bookmarks {
                for key in secret_keys_for_bookmark(b) {
                    match self.read_secret(store, &key, Some(b))? {
                        SecretRead::Value(v) => {
                            let dest = crate::binding::binding_for(b, &key);
                            items.push((key, v, dest));
                        }
                        SecretRead::Absent => {}
                        SecretRead::Unbound | SecretRead::Unrecorded => skipped.push(key),
                    }
                }
            }
            let leased = self.lease(token.clone(), items);
            let enc = leased
                .with(|items| encrypt_secrets(items, passphrase, opts.kdf))
                .ok_or(Error::VaultLocked)??;
            if !token.is_current() {
                return Err(Error::VaultLocked);
            }
            doc.secrets = Some(enc);
        }
        Ok((doc, skipped))
    }

    pub fn export_json(&self, opts: &ExportOptions<'_>) -> Result<String> {
        Ok(serde_json::to_string_pretty(&self.export(opts)?)?)
    }

    // ---- import ------------------------------------------------------------

    pub fn import_json(&self, json: &str, opts: &ImportOptions<'_>) -> Result<ImportReport> {
        let doc: ExportDoc = serde_json::from_str(json)
            .map_err(|e| Error::BadExport(format!("not a NekoTerm export: {e}")))?;
        self.import(&doc, opts)
    }

    pub fn import(&self, doc: &ExportDoc, opts: &ImportOptions<'_>) -> Result<ImportReport> {
        self.import_inner(doc, &[], opts)
    }

    /// Import a parsed third-party export (PuTTY, MobaXterm, Tabby, Electerm, Windows Terminal).
    ///
    /// Forces `include_settings: false` and `passphrase: None`, rejects any document carrying a
    /// `secrets` section, preserves `opts.secrets` solely so `Overwrite` destination changes unbind
    /// and drop existing NekoTerm secrets, and seeds `parsed.warnings` before `apply()` and
    /// `opts.expect.same_effect(&report)` so preview and apply reports match identically.
    pub fn import_parsed(
        &self,
        parsed: &crate::importers::ParsedImport,
        opts: &ImportOptions<'_>,
    ) -> Result<ImportReport> {
        if parsed.doc.secrets.is_some() {
            return Err(Error::BadExport(
                "third-party imports must not contain secrets".into(),
            ));
        }
        let safe_opts = ImportOptions {
            strategy: opts.strategy,
            dry_run: opts.dry_run,
            passphrase: None,
            secrets: opts.secrets,
            include_settings: false,
            expect: opts.expect,
            profile_name_clash: opts.profile_name_clash,
        };
        self.import_inner(&parsed.doc, &parsed.warnings, &safe_opts)
    }

    fn import_inner(
        &self,
        doc: &ExportDoc,
        seed_warnings: &[String],
        opts: &ImportOptions<'_>,
    ) -> Result<ImportReport> {
        crate::secrets::warm_resolver();
        if doc.format != FORMAT {
            return Err(Error::BadExport(format!(
                "format {:?} is not {FORMAT:?}",
                doc.format
            )));
        }
        if doc.version > FORMAT_VERSION {
            return Err(Error::BadExport(format!(
                "export version {} is newer than this build understands ({FORMAT_VERSION})",
                doc.version
            )));
        }
        let mut warnings = seed_warnings.to_vec();
        let secrets = match (&doc.secrets, opts.passphrase) {
            (Some(enc), Some(p)) => decrypt_secrets(enc, p)?,
            (Some(_), None) => {
                warnings.push("the document contains encrypted secrets but no passphrase was given: secrets not imported".into());
                Vec::new()
            }
            (None, _) => Vec::new(),
        };
        // Atomicity: the database changes and the secrets are one unit. For the
        // in-database vault the secrets are written inside the same SQL
        // transaction. For other backends (the OS keychain) they are written
        // *before the commit*, remembering each previous value; if any write fails,
        // or the commit does, the database transaction is rolled back and the
        // keychain entries already written are restored or deleted, and the error
        // is returned. A dry run does the same checks and the same database work,
        // writes no secret, and rolls back.
        // The same pre-flight for dry and real runs, so a dry run predicts failures.
        if !secrets.is_empty() {
            if let Some(s) = opts.secrets {
                match s.state()? {
                    BackendState::Ready => {}
                    BackendState::Locked => return Err(Error::VaultLocked),
                    BackendState::NotInitialised => return Err(Error::VaultNotInitialised),
                }
                match s.in_database_vault() {
                    Some(v) if !v.same_store(self) => {
                        return Err(Error::Invalid(
                            "the secret vault belongs to a different database handle".into(),
                        ));
                    }
                    None if s.kind() == BackendKind::Vault => {
                        return Err(Error::Invalid(
                            "a vault must be the one in this database to take part in an import"
                                .into(),
                        ));
                    }
                    _ => {}
                }
            }
        }
        // The key that signs the bindings of the secrets written below; created now (outside the
        // transaction) so a real run can use it inside one. A dry run writes nothing.
        let mac_key = match (secrets.is_empty(), opts.secrets) {
            (false, Some(store)) if !opts.dry_run => {
                crate::binding::binding_key(self, store, true)?
            }
            _ => None,
        };
        let mut report = ImportReport {
            dry_run: opts.dry_run,
            warnings,
            ..Default::default()
        };
        let mut plan = Plan::default();
        let mut undo: Vec<(SecretKey, Option<SecretString>)> = Vec::new();

        // An external store (the OS keychain) is only ever called OUTSIDE the database
        // transaction: a keychain call can wait for the user for minutes, and the store's
        // connection mutex (and the handle `Store::secret_store` hands out, which takes it in its
        // own checks) must not be held meanwhile.
        //   phase 0: the database work is planned in a transaction that is rolled back (which
        //            bookmarks get which ids, which saved secrets are orphaned, which imported
        //            secrets are accepted);
        //   phase 1: no transaction held: the old entries of orphaned secrets are read, and (a
        //            real run) the imported values are written, each with its previous value kept
        //            (zeroised on drop) so it can be put back;
        //   phase 2: the real transaction commits the bindings; it must find the same plan, or it
        //            fails with `ImportChanged` and phase 1 is undone;
        //   phase 3: the orphaned entries are deleted (they are unreachable already: their binding
        //            is gone).
        let ext_store = opts.secrets.filter(|s| s.in_database_vault().is_none());
        let mut checked: HashMap<SecretKey, Checked> = HashMap::new();
        let mut planned: Option<(Vec<SecretKey>, Vec<SecretKey>)> = None;
        if let Some(store) = ext_store {
            let (unbound, accepted, phase0_ids) = self.with_tx_rollback(|tx| {
                let mut r = ImportReport {
                    dry_run: true,
                    ..Default::default()
                };
                let mut p = Plan::default();
                apply(tx, doc, opts, &mut r, &mut p)?;
                let acc = accept_secrets(tx, &secrets, &p, true)?;
                Ok((p.unbound, acc, p.bookmark_ids))
            })?;
            let accepted_keys: Vec<SecretKey> =
                accepted.items.iter().map(|(_, k)| k.clone()).collect();
            for k in &unbound {
                if accepted_keys.contains(k) {
                    continue; // the document brings an accepted replacement value
                }
                checked.insert(
                    k.clone(),
                    match store.get(k) {
                        Ok(Some(_)) => Checked::Present,
                        Ok(None) => Checked::Absent,
                        Err(e) => Checked::Failed(e.to_string()),
                    },
                );
            }
            if !opts.dry_run {
                for (i, key) in &accepted.items {
                    let step = store.get(key).and_then(|prev| {
                        store.set(key, &secrets[*i].1)?;
                        Ok(prev)
                    });
                    match step {
                        Ok(prev) => undo.push((key.clone(), prev)),
                        Err(e) => return Err(self.restore_after_failure(store, undo, e, doc)),
                    }
                }
            }
            plan.chosen_copy_ids = phase0_ids;
            planned = Some((unbound, accepted_keys));
        }
        let mut pinned_vault = false;
        let result = {
            let run = |tx: &rusqlite::Transaction<'_>| -> Result<()> {
                apply(tx, doc, opts, &mut report, &mut plan)?;
                let acc = accept_secrets(tx, &secrets, &plan, opts.secrets.is_some())?;
                let now: Vec<SecretKey> = acc.items.iter().map(|(_, k)| k.clone()).collect();
                if let Some((unbound, accepted_keys)) = &planned {
                    if &plan.unbound != unbound || &now != accepted_keys {
                        return Err(Error::ImportChanged);
                    }
                }
                // Secrets bound to a destination the import changed: report dropped only when the
                // import did not bring an accepted replacement for that key.
                for k in &plan.vault_unbound {
                    if !now.contains(k) {
                        report.secrets_dropped.push(k.clone());
                    }
                }
                for k in &plan.unbound {
                    if now.contains(k) {
                        continue; // the document brings an accepted replacement value
                    }
                    let Some(store) = ext_store else {
                        continue;
                    };
                    match checked.get(k) {
                        Some(Checked::Present) => report.secrets_dropped.push(k.clone()),
                        Some(Checked::Failed(e)) => report.warnings.push(format!("could not check the {:?} store for old secrets: {e}; they will not be used", store.kind())),
                        Some(Checked::Absent) | None => {}
                    }
                }
                for (i, key) in &acc.items {
                    let v = &secrets[*i].1;
                    if !opts.dry_run {
                        if let Some(vt) = opts.secrets.and_then(|s| s.in_database_vault()) {
                            pinned_vault |= vt.set_on(tx, key, v)?;
                        }
                        if let (Some(b), Some(mk)) = (get_raw(tx, &key.owner)?, mac_key.as_ref()) {
                            crate::binding::bind_on(tx, &b, key, v, mk)?;
                        }
                    }
                }
                let (imported, refused, dropped) = (acc.items.len(), acc.refused, acc.dropped);
                // Finalise the report inside the transaction, so a real run can be checked against
                // the preview and rolled back when it would do something different.
                report.secrets_imported = imported;
                if refused > 0 {
                    report.warnings.push(format!(
                        "{refused} secret(s) not imported: the file does not say they belong to the address their bookmark has (or comes from an older version that did not record it); enter them again"
                    ));
                }
                if dropped > 0 {
                    report.warnings.push(format!(
                        "{dropped} secret(s) not imported (their bookmark was skipped, or no secret store was supplied)"
                    ));
                }
                if !report.secrets_dropped.is_empty() {
                    let mut owners: Vec<&str> = report
                        .secrets_dropped
                        .iter()
                        .map(|k| k.owner.as_str())
                        .collect();
                    owners.dedup();
                    report.warnings.push(format!(
                        "{} saved secret(s) of {} bookmark(s) were dropped because the bookmark now points somewhere else; enter them again",
                        report.secrets_dropped.len(),
                        owners.len()
                    ));
                }
                if let Some(expected) = opts.expect {
                    if !expected.same_effect(&report) {
                        return Err(Error::ImportChanged);
                    }
                }
                Ok(())
            };
            if opts.dry_run {
                self.with_tx_rollback(run)
            } else {
                self.with_tx(run)
            }
        };
        if let Err(e) = result {
            // The database side rolled back; put the external store back as it was.
            if let Some(store) = opts.secrets {
                return Err(self.restore_after_failure(store, undo, e, doc));
            }
            return Err(e);
        }
        // Phase 3: the committed bindings no longer cover the old entries; removing them is
        // housekeeping, reported when it fails.
        if let (false, Some(store)) = (opts.dry_run, ext_store) {
            for (k, c) in &checked {
                if let Checked::Present = c {
                    if let Err(e) = store.delete(k) {
                        report.warnings.push(format!(
                            "could not remove an old saved secret ({}) from the {:?} store: {e}; it will not be used",
                            k.slot, store.kind()
                        ));
                    }
                }
            }
        }
        if !opts.dry_run && !plan.profiles_changed.is_empty() {
            self.notify_profiles(&crate::profiles::ProfileChange {
                kind: crate::profiles::ProfileChangeKind::Imported,
                ids: plan.profiles_changed.clone(),
                default_cleared: false,
                bookmarks_cleared: 0,
            });
            self.notify_event(&crate::store::StoreEvent::Profiles);
        }
        if !opts.dry_run && (!plan.settings_changed.is_empty() || pinned_vault) {
            let mut keys = plan.settings_changed.clone();
            if pinned_vault && !keys.iter().any(|k| k == "secret_backend_resolved") {
                keys.push("secret_backend_resolved".into());
            }
            self.notify(&crate::settings::SettingsChange { keys: keys.clone() });
            self.notify_event(&crate::store::StoreEvent::Settings(keys));
        }
        if !opts.dry_run {
            let changed = |c: Counts| c.created + c.updated + c.duplicated > 0;
            if changed(report.groups) {
                self.notify_event(&crate::store::StoreEvent::Groups);
            }
            if changed(report.bookmarks) {
                self.notify_event(&crate::store::StoreEvent::Bookmarks);
            }
            if changed(report.themes) {
                self.notify_event(&crate::store::StoreEvent::Themes);
            }
            if changed(report.quick_commands) {
                self.notify_event(&crate::store::StoreEvent::QuickCommands);
            }
            if changed(report.layouts) {
                self.notify_event(&crate::store::StoreEvent::Layouts);
            }
            if changed(report.pinned_paths) {
                self.notify_event(&crate::store::StoreEvent::PinnedPathsChanged);
            }
        }
        Ok(report)
    }
}

/// What phase 1 of an import found in an external store for a secret whose destination changed.
enum Checked {
    Present,
    Absent,
    Failed(String),
}

/// The imported secrets that will really be written (index into the decrypted list and the key
/// they get), and how many were refused or have no bookmark; database work only.
struct Accepted {
    items: Vec<(usize, SecretKey)>,
    refused: usize,
    dropped: usize,
}

fn accept_secrets(
    tx: &rusqlite::Transaction<'_>,
    secrets: &[Imported],
    plan: &Plan,
    have_store: bool,
) -> Result<Accepted> {
    let mut acc = Accepted {
        items: Vec::new(),
        refused: 0,
        dropped: 0,
    };
    for (i, (k, _v, file_dest)) in secrets.iter().enumerate() {
        // Only secrets of bookmarks that were really written.
        let owner = plan.bookmark_ids.get(&k.owner).cloned();
        let (Some(owner), true) = (owner, have_store) else {
            acc.dropped += 1;
            continue;
        };
        let key = SecretKey::new(owner, &k.slot);
        // A bound secret is accepted only for the destination the file says it was saved for: the
        // bookmark in the file may point somewhere else than the secret was given for (an edited
        // file, or a bookmark moved before the export), and then the secret must not come with it.
        if let Some(b) = get_raw(tx, &key.owner)? {
            if let Some(want) = crate::binding::binding_for(&b, &key) {
                if file_dest.as_deref() != Some(want.as_str()) {
                    acc.refused += 1;
                    continue;
                }
            }
        }
        acc.items.push((i, key));
    }
    Ok(acc)
}

impl Store {
    /// The database rolled back (or never started); put the external store back as it was and
    /// build the error to return.
    fn restore_after_failure(
        &self,
        store: &dyn SecretStore,
        undo: Vec<(SecretKey, Option<SecretString>)>,
        cause: Error,
        doc: &ExportDoc,
    ) -> Error {
        let failed = restore_external_secrets(store, undo);
        if failed.is_empty() {
            return cause;
        }
        // The database rolled back, but these entries still hold imported values whose binding
        // rows are gone: they would be refused from now on. Say so.
        let mut bookmarks: Vec<String> = Vec::new();
        for k in &failed {
            // The import rolled back, so the bookmark may not exist (any more): the title the
            // file gives it, or the one in the database, else the id.
            let title = doc
                .bookmarks
                .iter()
                .find(|b| b.id == k.owner)
                .map(|b| b.title.clone())
                .or_else(|| self.get_bookmark(&k.owner).ok().map(|b| b.title))
                .unwrap_or_else(|| k.owner.clone());
            if !bookmarks.contains(&title) {
                bookmarks.push(title);
            }
        }
        Error::ImportRestoreFailed {
            cause: cause.to_string(),
            keys: failed,
            bookmarks,
        }
    }
}

/// Put the external store back as it was before the import (newest change first). The previous
/// values were kept in memory (zeroised on drop) for this. A second pass retries what failed for a
/// reason other than the keychain not answering; once it is not answering (or the user cancelled
/// the wait) nothing more is asked of it. Returns the keys that could not be restored.
pub(crate) fn restore_external_secrets(
    store: &dyn SecretStore,
    undo: Vec<(SecretKey, Option<SecretString>)>,
) -> Vec<SecretKey> {
    let mut pending: Vec<(SecretKey, Option<SecretString>)> = undo.into_iter().rev().collect();
    for _pass in 0..2 {
        let mut again = Vec::new();
        let mut gave_up = false;
        for (k, prev) in pending {
            if gave_up {
                again.push((k, prev));
                continue;
            }
            let r = match &prev {
                Some(p) => store.set(&k, p),
                None => store.delete(&k).map(|_| ()),
            };
            if let Err(e) = r {
                gave_up = matches!(
                    e,
                    Error::KeychainNotAnswering
                        | Error::KeychainCancelled
                        | Error::KeychainStillWaiting
                );
                again.push((k, prev));
            }
        }
        pending = again;
        if pending.is_empty() || gave_up {
            break;
        }
    }
    pending.into_iter().map(|(k, _)| k).collect()
}

#[derive(Default)]
pub(crate) struct Plan {
    /// document bookmark id -> id it has in the database (only written ones).
    pub(crate) bookmark_ids: HashMap<String, String>,
    /// Ids that phase 0 chose for the bookmarks `Duplicate` copies (document id -> new id): phase 2
    /// uses the same ones, so both phases plan the same keys for the secrets.
    pub(crate) chosen_copy_ids: HashMap<String, String>,
    pub(crate) settings_changed: Vec<String>,
    /// Ids of the profiles an import wrote (one change event after the commit).
    pub(crate) profiles_changed: Vec<String>,
    /// Keys whose destination changed (the vault rows are already deleted).
    pub(crate) unbound: Vec<SecretKey>,
    /// Subset of `unbound` that were actually present in `vault_secrets` before deletion; reported
    /// as dropped only if the import does not bring an accepted replacement.
    pub(crate) vault_unbound: Vec<SecretKey>,
    /// Subset of `unbound` that had a binding record (this profile proved it saved them).
    pub(crate) proven_unbound: Vec<SecretKey>,
}

// ---------------------------------------------------------------------------
// Scrubbing untrusted unknown keys
// ---------------------------------------------------------------------------

/// Field-name fragments that mark credentials (compared lower-case).
const SECRET_PATTERNS: &[&str] = &[
    "password",
    "passwd",
    "passphrase",
    "privatekey",
    "private_key",
    "certificate",
    "token",
    "secret",
    "credential",
    "apikey",
    "api_key",
    "authheader",
    "interactive",
];

/// Does this key name look like a credential?
pub fn looks_secret(name: &str) -> bool {
    let n = name.to_lowercase();
    SECRET_PATTERNS.iter().any(|p| n.contains(p))
}

/// Remove credential-looking keys, at any depth, from a value that came from a document.
/// Each dropped key is named (with its path) in `warnings`; values are never copied.
pub fn scrub(v: &mut Value, label: &str, path: &str, warnings: &mut Vec<String>) {
    match v {
        Value::Object(m) => scrub_map(m, label, path, warnings),
        Value::Array(a) => {
            for child in a.iter_mut() {
                scrub(child, label, path, warnings);
            }
        }
        _ => {}
    }
}

/// [`scrub`] for a map (every `extra` of a persisted struct).
pub fn scrub_map(m: &mut Map<String, Value>, label: &str, path: &str, warnings: &mut Vec<String>) {
    let bad: Vec<String> = m.keys().filter(|k| looks_secret(k)).cloned().collect();
    for k in bad {
        m.remove(&k);
        let at = if path.is_empty() {
            k.clone()
        } else {
            format!("{path}.{k}")
        };
        warnings.push(format!(
            "{label}: field \"{at}\" looks like a credential; dropped, not stored"
        ));
    }
    for (k, child) in m.iter_mut() {
        let p = if path.is_empty() {
            k.clone()
        } else {
            format!("{path}.{k}")
        };
        scrub(child, label, &p, warnings);
    }
}

pub(crate) fn scrub_bookmark(b: &mut Bookmark, warnings: &mut Vec<String>) {
    let label = format!("bookmark {:?}", b.title);
    scrub_map(&mut b.extra, &label, "", warnings);
    scrub_map(&mut b.overrides, &label, "overrides", warnings);
    match &mut b.session {
        Session::Ssh(s) => {
            scrub_map(&mut s.extra, &label, "session", warnings);
            for j in &mut s.jump_chain {
                if let JumpHost::Inline(h) = j {
                    scrub_map(&mut h.extra, &label, "session.jump_chain", warnings);
                }
            }
        }
        Session::Local(l) => scrub_map(&mut l.extra, &label, "session", warnings),
        Session::Telnet(t) => {
            scrub_map(&mut t.extra, &label, "session", warnings);
            if let Some(l) = &mut t.login {
                scrub_map(&mut l.extra, &label, "session.login", warnings);
            }
        }
        Session::Serial(s) => scrub_map(&mut s.extra, &label, "session", warnings),
        Session::Rdp(r) => scrub_map(&mut r.extra, &label, "session", warnings),
        Session::Vnc(v) => scrub_map(&mut v.extra, &label, "session", warnings),
        Session::Unknown(v) => scrub(v, &label, "session", warnings),
    }
}

fn apply(
    tx: &Connection,
    doc: &ExportDoc,
    opts: &ImportOptions<'_>,
    report: &mut ImportReport,
    plan: &mut Plan,
) -> Result<()> {
    let strat = opts.strategy;

    // ---- groups (parents first) -------------------------------------------
    // A group whose id is not acceptable is left out; its children move to the top level.
    let mut pending: Vec<&Group> = Vec::new();
    for g in &doc.groups {
        if crate::util::valid_id(&g.id) {
            pending.push(g);
        } else {
            report.warnings.push(format!(
                "group {:?} skipped: its id is not acceptable",
                g.name
            ));
            report.record(
                "group",
                &crate::util::shown_name(&g.id),
                &g.name,
                Action::Invalid,
            );
        }
    }
    let doc_group_ids: HashSet<&str> = pending.iter().map(|g| g.id.as_str()).collect();
    let mut gmap: HashMap<String, String> = HashMap::new();
    while !pending.is_empty() {
        let before = pending.len();
        let mut next = Vec::new();
        for g in pending {
            let parent_ready = match &g.parent_id {
                None => true,
                Some(p) => {
                    !doc_group_ids.contains(p.as_str()) || gmap.contains_key(p) || p == &g.id
                }
            };
            if !parent_ready {
                next.push(g);
                continue;
            }
            let mut g2 = g.clone();
            scrub_map(
                &mut g2.extra,
                &format!("group {:?}", g.name),
                "",
                &mut report.warnings,
            );
            crate::env_label::sanitize_extra(
                &mut g2.extra,
                &format!("group {:?}", g.name),
                &mut report.warnings,
            );
            let now = now_ms();
            if g2.created_at == 0 {
                g2.created_at = now;
            }
            if g2.updated_at == 0 {
                g2.updated_at = now;
            }
            g2.parent_id = match &g.parent_id {
                None => None,
                Some(p) if p == &g.id => {
                    report.warnings.push(format!(
                        "group {:?} listed itself as its parent; moved to top level",
                        g.name
                    ));
                    None
                }
                Some(p) => match gmap.get(p) {
                    Some(m) => Some(m.clone()),
                    None if group_exists(tx, p)? => Some(p.clone()),
                    None => {
                        report.warnings.push(format!(
                            "group {:?}: parent {p} not found; moved to top level",
                            g.name
                        ));
                        None
                    }
                },
            };
            let existing = get_group_raw(tx, &g.id)?;
            match (existing.is_some(), strat) {
                (false, _) => {
                    insert_group_raw(tx, &g2)?;
                    gmap.insert(g.id.clone(), g.id.clone());
                    report.record("group", &g.id, &g.name, Action::Created);
                }
                (true, MergeStrategy::Skip) => {
                    gmap.insert(g.id.clone(), g.id.clone());
                    report.record("group", &g.id, &g.name, Action::Skipped);
                }
                (true, MergeStrategy::Overwrite) => {
                    update_group_raw(tx, &g2)?;
                    gmap.insert(g.id.clone(), g.id.clone());
                    report.record("group", &g.id, &g.name, Action::Updated);
                }
                (true, MergeStrategy::Duplicate) => {
                    g2.id = new_id();
                    g2.name = copy_name(tx, "groups", "name", &g.name)?;
                    insert_group_raw(tx, &g2)?;
                    gmap.insert(g.id.clone(), g2.id.clone());
                    report.record("group", &g2.id, &g.name, Action::Duplicated);
                }
            }
        }
        if next.len() == before {
            return Err(Error::BadExport("groups form a parent cycle".into()));
        }
        pending = next;
    }
    // Overwrite can re-parent existing groups; make sure no cycle resulted.
    if strat == MergeStrategy::Overwrite {
        let mut parent: HashMap<String, Option<String>> = HashMap::new();
        let mut st = tx.prepare("SELECT id, parent_id FROM groups")?;
        for r in st.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
        })? {
            let (id, p) = r?;
            parent.insert(id, p);
        }
        for start in parent.keys() {
            let mut cur = parent.get(start).cloned().flatten();
            let mut steps = 0;
            while let Some(c) = cur {
                if &c == start || steps > parent.len() {
                    return Err(Error::Cycle);
                }
                cur = parent.get(&c).cloned().flatten();
                steps += 1;
            }
        }
    }

    // ---- profiles (before bookmarks: they are renamed or replaced, and bookmarks follow) ----
    let profile_ids = apply_profiles(tx, doc, opts, report, plan)?;

    // ---- bookmarks ----------------------------------------------------------
    // The places the bookmarks already here go to, read before this import writes any: a new
    // bookmark for one of them is reported (`same_target`) with the first bookmark found that also
    // gets there the same way (see `same_route`). A stored row that cannot be read is left out of
    // this check only (it must not make every import fail).
    let mut saved_places: HashMap<String, Vec<Bookmark>> = HashMap::new();
    {
        let mut st = tx.prepare(
            "SELECT data FROM bookmarks ORDER BY group_id, sort_order, title COLLATE NOCASE",
        )?;
        for data in st.query_map([], |r| r.get::<_, String>(0))? {
            let Ok(old) = serde_json::from_str::<Bookmark>(&data?) else {
                continue;
            };
            if let Some(key) = old.session.destination_key() {
                saved_places.entry(key).or_default().push(old);
            }
        }
    }
    // Pass 1: decide final ids so references between bookmarks can be remapped.
    let mut final_id: HashMap<String, String> = HashMap::new();
    let mut action: HashMap<usize, Action> = HashMap::new();
    let mut seen_bookmark_ids: HashSet<&str> = HashSet::new();
    for (i, b) in doc.bookmarks.iter().enumerate() {
        if !seen_bookmark_ids.insert(b.id.as_str()) {
            report.warnings.push(format!(
                "bookmark {:?}: duplicate id {:?} in the same file; skipped",
                b.title, b.id
            ));
            action.insert(i, Action::Skipped);
            continue;
        }
        let exists = get_raw(tx, &b.id)?.is_some();
        let (id, a) = match (exists, strat) {
            (false, _) => (b.id.clone(), Action::Created),
            (true, MergeStrategy::Skip) => (b.id.clone(), Action::Skipped),
            (true, MergeStrategy::Overwrite) => (b.id.clone(), Action::Updated),
            (true, MergeStrategy::Duplicate) => (
                plan.chosen_copy_ids
                    .get(&b.id)
                    .cloned()
                    .unwrap_or_else(new_id),
                Action::Duplicated,
            ),
        };
        final_id.insert(b.id.clone(), id);
        action.insert(i, a);
    }
    // Pass 2: write.
    for (i, b) in doc.bookmarks.iter().enumerate() {
        let a = action[&i];
        if a == Action::Skipped {
            report.record("bookmark", &b.id, &b.title, Action::Skipped);
            continue;
        }
        let mut nb = b.clone();
        scrub_bookmark(&mut nb, &mut report.warnings);
        crate::env_label::sanitize_extra(
            &mut nb.extra,
            &format!("bookmark {:?}", b.title),
            &mut report.warnings,
        );
        // The connection layer: known keys are checked one by one, unknown ones are bounded.
        crate::profiles::sanitize_layer(
            crate::settings_registry::Scope::Connection,
            &mut nb.overrides,
            &format!("bookmark {:?}", b.title),
            &mut report.warnings,
        );
        nb.profile_id = match nb.profile_id.take() {
            Some(p) if !crate::util::valid_id(&p) => {
                report.warnings.push(format!(
                    "bookmark {:?}: its profile id is not acceptable; the profile was not kept",
                    b.title
                ));
                None
            }
            // A profile that was renamed, replaced or copied on the way in: follow it.
            Some(p) => Some(profile_ids.get(&p).cloned().unwrap_or(p)),
            None => None,
        };
        // A document must not be able to start recording what the user types (passwords included):
        // typed-input logging is switched on only by the user, on this machine.
        if let Some(l) = nb.log.as_mut().filter(|l| l.log_input == Some(true)) {
            l.log_input = None;
            report.warnings.push(format!(
                "bookmark {:?}: \"log what I type\" was not imported (switch it on in the bookmark if you want it)",
                b.title
            ));
        }
        // An imported file must not silently opt in to remote clipboard image sharing; sync
        // between a user's own devices (which calls `scrub_bookmark`, not `apply`) keeps it.
        if let Session::Rdp(r) = &mut nb.session {
            if r.clipboard_images {
                r.clipboard_images = false;
                report.warnings.push(format!(
                    "bookmark {:?}: image clipboard sharing was turned off on import (turn it on in the bookmark if you want it)",
                    b.title
                ));
            }
        }
        let now = now_ms();
        if nb.created_at == 0 {
            nb.created_at = now;
        }
        if nb.updated_at == 0 {
            nb.updated_at = now;
        }
        nb.id = final_id[&b.id].clone();
        nb.group_id = match &b.group_id {
            None => None,
            Some(g) => match gmap.get(g) {
                Some(m) => Some(m.clone()),
                None if group_exists(tx, g)? => Some(g.clone()),
                None => {
                    report.warnings.push(format!(
                        "bookmark {:?}: group {g} not found; placed at top level",
                        b.title
                    ));
                    None
                }
            },
        };
        if let Session::Ssh(s) = &mut nb.session {
            for j in &mut s.jump_chain {
                if let JumpHost::Bookmark { bookmark_id } = j {
                    if let Some(m) = final_id.get(bookmark_id.as_str()) {
                        *bookmark_id = m.clone();
                    }
                }
            }
        }
        if a == Action::Duplicated {
            // A copy is told apart from its original: "title (copy)", "title (copy 2)", ...
            nb.title = copy_name(tx, "bookmarks", "title", &b.title)?;
            // A copy has not been used: it must not appear in "Recent" with the original's history.
            nb.last_used_at = None;
            nb.use_count = 0;
        }
        let mut old_bookmark = None;
        let res = if a == Action::Updated {
            old_bookmark = get_raw(tx, &nb.id)?;
            update_raw_with_stored(tx, &nb, old_bookmark.as_ref().map(|o| &o.overrides))
        } else {
            insert_raw(tx, &nb)
        };
        match res {
            Ok(()) => {
                if let Some(old) = &old_bookmark {
                    unbind_changed_destination(tx, old, &nb, plan, report)?;
                }
                plan.bookmark_ids.insert(b.id.clone(), nb.id.clone());
                report.record("bookmark", &nb.id, &nb.title, a);
                // A new bookmark (not a copy the user asked for under Duplicate) for a place a
                // bookmark already here goes to.
                if a == Action::Created {
                    let same = nb
                        .session
                        .destination_key()
                        .and_then(|k| saved_places.get(&k))
                        .and_then(|olds| olds.iter().find(|o| same_route(&o.session, &nb.session)));
                    if let Some(old) = same {
                        report.same_target.push(SameTarget {
                            id: nb.id.clone(),
                            title: nb.title.clone(),
                            existing_id: old.id.clone(),
                            existing_title: old.title.clone(),
                            destination: written_destination(&old.session),
                        });
                    }
                }
                for what in nb.risks() {
                    report.risky.push(RiskyBookmark {
                        id: nb.id.clone(),
                        title: nb.title.clone(),
                        what,
                    });
                }
            }
            Err(Error::Invalid(why)) => {
                report
                    .warnings
                    .push(format!("bookmark {:?} skipped: {why}", b.title));
                report.record(
                    "bookmark",
                    &crate::util::shown_name(&b.id),
                    &b.title,
                    Action::Invalid,
                );
            }
            Err(e) => return Err(e),
        }
    }

    // ---- themes -------------------------------------------------------------
    for t in &doc.themes {
        if !crate::util::valid_id(&t.id) {
            report.warnings.push(format!(
                "theme {:?} skipped: its id is not acceptable",
                t.name
            ));
            report.record(
                "theme",
                &crate::util::shown_name(&t.id),
                &t.name,
                Action::Invalid,
            );
            continue;
        }
        if t.is_builtin() || builtin_theme(&t.id).is_some() {
            report.warnings.push(format!(
                "theme {:?} uses a reserved built-in id; skipped",
                t.name
            ));
            report.record("theme", &t.id, &t.name, Action::Skipped);
            continue;
        }
        let exists = tx
            .query_row("SELECT 1 FROM themes WHERE id = ?1", [&t.id], |_| Ok(()))
            .map(|_| true)
            .or_else(|e| {
                if matches!(e, rusqlite::Error::QueryReturnedNoRows) {
                    Ok(false)
                } else {
                    Err(e)
                }
            })?;
        let mut nt = t.clone();
        scrub_map(
            &mut nt.extra,
            &format!("theme {:?}", t.name),
            "",
            &mut report.warnings,
        );
        match (exists, strat) {
            (false, _) => {
                insert_theme(tx, &nt, false)?;
                report.record("theme", &t.id, &t.name, Action::Created);
            }
            (true, MergeStrategy::Skip) => report.record("theme", &t.id, &t.name, Action::Skipped),
            (true, MergeStrategy::Overwrite) => {
                insert_theme(tx, &nt, true)?;
                report.record("theme", &t.id, &t.name, Action::Updated);
            }
            (true, MergeStrategy::Duplicate) => {
                nt.id = new_id();
                nt.name = copy_name(tx, "themes", "name", &t.name)?;
                insert_theme(tx, &nt, false)?;
                report.record("theme", &nt.id, &t.name, Action::Duplicated);
            }
        }
    }

    // ---- quick commands -------------------------------------------------------
    apply_quick_commands(tx, doc, strat, report, &plan.bookmark_ids)?;

    // ---- layouts (after bookmarks so bookmark ids can be remapped) ----------
    apply_layouts(tx, doc, strat, &final_id, report)?;

    // ---- pinned remote paths (after bookmarks so bookmark ids remap) --------
    apply_pinned_paths(tx, doc, strat, &plan.bookmark_ids, report)?;

    // ---- settings -----------------------------------------------------------
    if opts.include_settings {
        let now = now_ms();
        // Values are validated through the typed settings path before anything is written.
        let current = crate::settings::settings_map_on(tx)?;
        let base = crate::settings::AppSettings::from_map(current.clone());
        let base_map = match serde_json::to_value(&base)? {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        for (k, v) in &doc.settings {
            if !crate::settings::is_exchanged(k) {
                report.warnings.push(format!(
                    "setting {k:?} is not portable (it stays on this machine) and was not imported"
                ));
                report.record("setting", k, k, Action::Skipped);
                continue;
            }
            // The user's own environment labels are checked entry by entry.
            let cleaned_labels;
            let v = if k == crate::env_label::SETTING_KEY {
                match crate::env_label::clean_list(v, &mut report.warnings) {
                    Some(c) => {
                        // Labels merge by id whatever the strategy: nothing local is dropped.
                        cleaned_labels = crate::env_label::merge_imported(
                            current.get(k),
                            &c,
                            &mut report.warnings,
                        );
                        &cleaned_labels
                    }
                    None => {
                        report
                            .warnings
                            .push(format!("setting {k:?} skipped: invalid value (not a list)"));
                        report.record("setting", k, k, Action::Invalid);
                        continue;
                    }
                }
            } else if k == crate::toolbar::SETTING_KEY {
                if let Err(why) = crate::toolbar::validate_value(v) {
                    report
                        .warnings
                        .push(format!("setting {k:?} skipped: invalid value ({why})"));
                    report.record("setting", k, k, Action::Invalid);
                    continue;
                }
                v
            } else if crate::settings_registry::is_extra_key(k) {
                if crate::settings_registry::find(k).is_some_and(|info| !info.check_value(v)) {
                    report
                        .warnings
                        .push(format!("setting {k:?} skipped: invalid value"));
                    report.record("setting", k, k, Action::Invalid);
                    continue;
                }
                v
            } else {
                v
            };
            let mut probe = base_map.clone();
            probe.insert(k.clone(), v.clone());
            let valid =
                serde_json::from_value::<crate::settings::AppSettings>(Value::Object(probe))
                    .map_err(|e| e.to_string())
                    .and_then(|s| s.validate());
            if let Err(why) = valid {
                report
                    .warnings
                    .push(format!("setting {k:?} skipped: invalid value ({why})"));
                report.record("setting", k, k, Action::Invalid);
                continue;
            }
            let existing = current.get(k);
            let write = match (existing, strat) {
                (None, _) => Some(Action::Created),
                // The merged label list replaces the stored one under every strategy.
                (Some(old), _) if k == crate::env_label::SETTING_KEY => {
                    if old == v {
                        report.record("setting", k, k, Action::Skipped);
                        None
                    } else {
                        Some(Action::Updated)
                    }
                }
                // Settings have no identity: Duplicate behaves like Skip.
                (Some(_), MergeStrategy::Skip | MergeStrategy::Duplicate) => {
                    report.record("setting", k, k, Action::Skipped);
                    None
                }
                (Some(old), MergeStrategy::Overwrite) => {
                    if old == v {
                        report.record("setting", k, k, Action::Skipped);
                        None
                    } else {
                        Some(Action::Updated)
                    }
                }
            };
            if k == "keybindings" {
                keybinding_details(existing, v, write.is_some(), report);
            }
            if k == crate::toolbar::SETTING_KEY && write.is_some() {
                if let Ok(cfg) = crate::toolbar::validate_value(v) {
                    let ext = cfg.external_button_count();
                    if ext > 0 {
                        report.warnings.push(format!(
                            "imported toolbar contains {ext} button(s) that send text or run external actions; each asks for confirmation before its first run"
                        ));
                    }
                }
            }
            if let Some(a) = write {
                tx.execute(
                    "INSERT INTO settings(key, value, updated_at) VALUES (?1,?2,?3)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                    rusqlite::params![k, serde_json::to_string(v)?, now],
                )?;
                plan.settings_changed.push(k.clone());
                report.record("setting", k, k, a);
            }
        }
    }

    // Labels the file's folders, bookmarks and profiles point at that nothing defines here.
    let all = crate::env_label::labels(
        crate::settings::settings_map_on(tx)?.get(crate::env_label::SETTING_KEY),
    );
    let used = doc
        .groups
        .iter()
        .filter_map(|g| g.env_label())
        .chain(doc.bookmarks.iter().filter_map(|b| b.env_label()))
        .chain(doc.profiles.iter().filter_map(|p| {
            p.values
                .get(crate::env_label::PROFILE_KEY)
                .and_then(Value::as_str)
                .filter(|s| crate::env_label::valid_ref(s))
        }));
    let missing = crate::env_label::undefined_refs(&all, used);
    if !missing.is_empty() {
        report.warnings.push(format!(
            "environment label(s) used by the file have no definition here and show no mark: {}",
            missing.join(", ")
        ));
    }
    Ok(())
}

/// `name (copy)`, `name (copy 2)`, ...: the first one no profile has (names compare without
/// regard to case), cut to fit the name limit.
pub(crate) fn copy_profile_name(
    tx: &Connection,
    name: &str,
    self_id: Option<&str>,
) -> Result<String> {
    for n in 1..10_000 {
        let suffix = if n == 1 {
            " (copy)".to_string()
        } else {
            format!(" (copy {n})")
        };
        let room = crate::profiles::MAX_NAME_CHARS.saturating_sub(suffix.chars().count());
        let base: String = name.chars().take(room).collect();
        let cand = format!("{base}{suffix}");
        if crate::profiles::id_by_name(tx, &cand, self_id)?.is_none() {
            return Ok(cand);
        }
    }
    Ok(format!("profile {}", new_id()))
}

/// Merge the document's profiles. Returns, for each profile in the file, the id it has here
/// (the same id, a fresh one for Duplicate, or the local profile it replaced), so bookmarks can
/// follow. Values are checked key by key (`sanitize_layer`): a bad value, a key that cannot be
/// set in a profile (`default_shell`) or surplus unknown keys are dropped with a warning that
/// never shows the value. A profile that breaks the name rules, or would be the 201st, is skipped.
fn apply_profiles(
    tx: &Connection,
    doc: &ExportDoc,
    opts: &ImportOptions<'_>,
    report: &mut ImportReport,
    plan: &mut Plan,
) -> Result<HashMap<String, String>> {
    use crate::profiles as pr;
    let mut ids: HashMap<String, String> = HashMap::new();
    for p in &doc.profiles {
        let shown = crate::util::shown_name(&p.id);
        let label = format!("profile {:?}", crate::util::shown_name(&p.name));
        if !crate::util::valid_id(&p.id) {
            report
                .warnings
                .push(format!("{label} skipped: its id is not acceptable"));
            report.record("profile", &shown, &p.name, Action::Invalid);
            continue;
        }
        let mut name = match pr::clean_name(&p.name) {
            Ok(n) => n,
            Err(e) => {
                report.warnings.push(format!("{label} skipped: {e}"));
                report.record("profile", &shown, &p.name, Action::Invalid);
                continue;
            }
        };
        let existing = pr::get_raw(tx, &p.id)?;
        if existing.is_some() && opts.strategy == MergeStrategy::Skip {
            ids.insert(p.id.clone(), p.id.clone());
            report.record("profile", &p.id, &name, Action::Skipped);
            continue;
        }
        let mut values = p.values.clone();
        scrub_map(&mut values, &label, "", &mut report.warnings);
        pr::sanitize_layer(
            crate::settings_registry::Scope::Profile,
            &mut values,
            &label,
            &mut report.warnings,
        );
        let (mut target, mut action) = match (&existing, opts.strategy) {
            (None, _) => (p.id.clone(), Action::Created),
            (Some(_), MergeStrategy::Duplicate) => (new_id(), Action::Duplicated),
            (Some(_), _) => (p.id.clone(), Action::Updated),
        };
        // The name rules, by what is being done with the profile:
        // * update by id: it never takes a name another profile has, and it is never renamed to
        //   "(copy)": under KeepBoth it keeps its current name (and says so), under Replace the
        //   profile that has the name is the one replaced;
        // * duplicate: always a new profile; the original (same name) is not a clash to resolve,
        //   the copy just gets a free name;
        // * new profile: a name another profile has is KeepBoth (renamed copy) or Replace.
        match action {
            Action::Updated => {
                if let Some(other) = pr::id_by_name(tx, &name, Some(&target))? {
                    match opts.profile_name_clash {
                        ProfileNameClash::KeepBoth => {
                            if let Some(cur) = &existing {
                                report.warnings.push(format!(
                                    "{label}: another profile already has that name; the name was not changed"
                                ));
                                name = cur.name.clone();
                            }
                        }
                        ProfileNameClash::Replace => target = other,
                    }
                }
            }
            Action::Duplicated => {
                if pr::id_by_name(tx, &name, None)?.is_some() {
                    name = copy_profile_name(tx, &name, None)?;
                }
            }
            _ => {
                if let Some(other) = pr::id_by_name(tx, &name, None)? {
                    match opts.profile_name_clash {
                        ProfileNameClash::KeepBoth => name = copy_profile_name(tx, &name, None)?,
                        ProfileNameClash::Replace => {
                            target = other;
                            action = Action::Updated;
                        }
                    }
                }
            }
        }
        let now = now_ms();
        if action == Action::Updated {
            let Some(mut cur) = pr::get_raw(tx, &target)? else {
                continue;
            };
            ids.insert(p.id.clone(), target.clone());
            // The picture path is machine-local and never in a file: keep this machine's.
            for (k, v) in &cur.values {
                if crate::settings_registry::find(k).is_some_and(|i| i.local_path)
                    && !values.contains_key(k)
                {
                    values.insert(k.clone(), v.clone());
                }
            }
            if cur.name == name && cur.values == values {
                // Nothing would change: not an update, no event.
                report.record("profile", &target, &name, Action::Skipped);
                continue;
            }
            cur.name = name.clone();
            cur.values = values;
            cur.updated_at = now;
            pr::update_content_raw(tx, &cur)?;
        } else {
            if pr::count(tx)? >= pr::MAX_PROFILES {
                report.warnings.push(format!(
                    "{label} skipped: there can be at most {} profiles",
                    pr::MAX_PROFILES
                ));
                report.record("profile", &shown, &name, Action::Invalid);
                continue;
            }
            pr::insert_raw(
                tx,
                &pr::Profile {
                    id: target.clone(),
                    name: name.clone(),
                    sort_order: pr::next_order_raw(tx)?,
                    values,
                    created_at: if p.created_at > 0 { p.created_at } else { now },
                    updated_at: now,
                },
            )?;
        }
        ids.insert(p.id.clone(), target.clone());
        plan.profiles_changed.push(target.clone());
        report.record("profile", &target, &name, action);
    }
    Ok(ids)
}

/// Merge the document's quick commands by id. Imported text is never trusted: a created command
/// is unreviewed, an overwritten one stays reviewed only when its text and Enter flag did not
/// change (the mark follows the content), and the mark in a file is ignored. New commands go to
/// the end of the list in document order; an overwrite keeps the command's place. Names are not
/// unique, so two commands with one name round-trip as two. A command that breaks a limit is
/// skipped with a warning naming it (never its text). Warnings name each kind once.
fn apply_quick_commands(
    tx: &Connection,
    doc: &ExportDoc,
    strat: MergeStrategy,
    report: &mut ImportReport,
    bookmark_ids: &HashMap<String, String>,
) -> Result<()> {
    let mut touched: Vec<String> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for q in &doc.quick_commands {
        let shown = crate::util::shown_name(&q.name);
        let mut resolved_bookmark = q
            .bookmark_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|id| {
                bookmark_ids
                    .get(id)
                    .cloned()
                    .unwrap_or_else(|| id.to_string())
            });
        let input = QuickCommandInput {
            name: q.name.clone(),
            text: q.text.clone(),
            enter: q.enter,
            description: q.description.clone(),
            folder: q.folder.clone(),
            bookmark_id: resolved_bookmark.clone(),
        };
        let mut v = match input.validated() {
            Ok(v) => v,
            Err(quick_commands::QuickCommandError::BookmarkInvalid)
                if resolved_bookmark.is_some() =>
            {
                // Fall back to global if the bookmark id itself is invalid.
                resolved_bookmark = None;
                let retry = QuickCommandInput {
                    bookmark_id: None,
                    ..input
                };
                match retry.validated() {
                    Ok(v) => {
                        report.warnings.push(format!(
                            "quick command {shown:?}: scoped bookmark id was invalid and was imported as global"
                        ));
                        v
                    }
                    Err(e) => {
                        report
                            .warnings
                            .push(format!("quick command {shown:?} skipped: {e}"));
                        report.record("quick command", &q.id, &shown, Action::Invalid);
                        continue;
                    }
                }
            }
            Err(e) => {
                report
                    .warnings
                    .push(format!("quick command {shown:?} skipped: {e}"));
                report.record("quick command", &q.id, &shown, Action::Invalid);
                continue;
            }
        };
        if let Some(ref bid) = v.bookmark_id {
            if !quick_commands::bookmark_exists_raw(tx, bid)? {
                report.warnings.push(format!(
                    "quick command {shown:?}: scoped bookmark was not found and was imported as global"
                ));
                v.bookmark_id = None;
            }
        }
        // A document that lists one id twice: the first wins, the rest are skipped.
        if !crate::util::valid_id(&q.id) || !seen.insert(q.id.as_str()) {
            report.warnings.push(format!(
                "quick command {shown:?} skipped: its id is missing, repeated or has characters that are not allowed"
            ));
            report.record("quick command", &q.id, &shown, Action::Invalid);
            continue;
        }
        let existing = quick_commands::get_raw(tx, &q.id)?;
        let action = match (existing.is_some(), strat) {
            (false, _) => Action::Created,
            (true, MergeStrategy::Skip) => Action::Skipped,
            (true, MergeStrategy::Overwrite) => Action::Updated,
            (true, MergeStrategy::Duplicate) => Action::Duplicated,
        };
        if action == Action::Skipped {
            report.record("quick command", &q.id, &shown, action);
            continue;
        }
        let res: Result<String> = (|| match (&existing, action) {
            (Some(old), Action::Updated) => {
                quick_commands::update_raw(tx, &q.id, &v)?;
                let _ = old;
                touched.push(q.id.clone());
                Ok(q.id.clone())
            }
            _ => {
                let id = if action == Action::Duplicated {
                    new_id()
                } else {
                    q.id.clone()
                };
                let name = if action == Action::Duplicated {
                    quick_commands::copy_name(tx, &v.name)?
                } else {
                    v.name.clone()
                };
                let n = QuickCommand {
                    id: id.clone(),
                    name,
                    text: v.text.clone(),
                    enter: v.enter,
                    description: v.description.clone(),
                    folder: v.folder.clone(),
                    bookmark_id: v.bookmark_id.clone(),
                    sort_order: quick_commands::next_order_raw(tx)?,
                    reviewed: false,
                };
                quick_commands::insert_raw(tx, &n, false)?;
                touched.push(id.clone());
                Ok(id)
            }
        })();
        match res {
            Ok(id) => report.record("quick command", &id, &shown, action),
            Err(Error::QuickCommand(e)) => {
                report
                    .warnings
                    .push(format!("quick command {shown:?} skipped: {e}"));
                report.record("quick command", &q.id, &shown, Action::Invalid);
            }
            Err(e) => return Err(e),
        }
    }
    // Count what is really unreviewed now (the mark follows the content), not what was written.
    let mut to_review = 0usize;
    for id in &touched {
        if quick_commands::get_raw(tx, id)?.is_some_and(|q| !q.reviewed) {
            to_review += 1;
        }
    }
    report.quick_unreviewed = to_review;
    if to_review > 0 {
        report.warnings.push(format!(
            "{to_review} quick command(s) came from the file and ask for your review before their first run"
        ));
    }
    Ok(())
}

/// Merge the document's saved layouts by id, remapping bookmark references when bookmarks were
/// duplicated on import. Imported layouts are never marked reviewed; any imported layout with a
/// startup command or remote connection is counted in `layouts_unreviewed` and warned about.
fn apply_layouts(
    tx: &Connection,
    doc: &ExportDoc,
    strat: MergeStrategy,
    bookmark_ids: &HashMap<String, String>,
    report: &mut ImportReport,
) -> Result<()> {
    let mut touched: Vec<String> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for l in &doc.layouts {
        let shown = crate::util::shown_name(&l.name);
        if !crate::util::valid_id(&l.id) || !seen.insert(l.id.as_str()) {
            report.warnings.push(format!(
                "layout {shown:?} skipped: its id is missing, repeated or has characters that are not allowed"
            ));
            report.record("layout", &l.id, &shown, Action::Invalid);
            continue;
        }
        let clean_name = match layouts::clean_name(&l.name) {
            Ok(n) => n,
            Err(e) => {
                report
                    .warnings
                    .push(format!("layout {shown:?} skipped: {e}"));
                report.record("layout", &l.id, &shown, Action::Invalid);
                continue;
            }
        };
        let mut tree = l.tree.clone();
        tree.remap_bookmarks(bookmark_ids);
        let (tree, json) = match layouts::prepare_tree(tree) {
            Ok(v) => v,
            Err(e) => {
                report
                    .warnings
                    .push(format!("layout {shown:?} skipped: {e}"));
                report.record("layout", &l.id, &shown, Action::Invalid);
                continue;
            }
        };
        let existing = layouts::get_raw(tx, &l.id)?;
        let action = match (existing.is_some(), strat) {
            (false, _) => Action::Created,
            (true, MergeStrategy::Skip) => Action::Skipped,
            (true, MergeStrategy::Overwrite) => Action::Updated,
            (true, MergeStrategy::Duplicate) => Action::Duplicated,
        };
        if action == Action::Skipped {
            report.record("layout", &l.id, &clean_name, action);
            continue;
        }
        let now = now_ms();
        let res: Result<(String, String)> = (|| match (&existing, action) {
            (Some(old), Action::Updated) => {
                let target_name = if layouts::name_taken_by_other(tx, &clean_name, Some(&l.id))? {
                    report.warnings.push(format!(
                        "layout {shown:?}: another layout already has that name; kept its previous name"
                    ));
                    old.name.clone()
                } else {
                    clean_name.clone()
                };
                layouts::update_imported_raw(
                    tx,
                    &l.id,
                    &target_name,
                    &json,
                    if l.updated_at > 0 { l.updated_at } else { now },
                )?;
                touched.push(l.id.clone());
                Ok((l.id.clone(), target_name))
            }
            _ => {
                let id = if action == Action::Duplicated {
                    new_id()
                } else {
                    l.id.clone()
                };
                let target_name = if layouts::name_taken_by_other(tx, &clean_name, None)? {
                    layouts::copy_name(tx, &clean_name, None)?
                } else {
                    clean_name.clone()
                };
                let inserted = SavedLayout {
                    id: id.clone(),
                    name: target_name.clone(),
                    tree: tree.clone(),
                    updated_at: if l.updated_at > 0 { l.updated_at } else { now },
                    reviewed: false,
                };
                layouts::insert_raw(tx, &inserted, &json, false)?;
                touched.push(id.clone());
                Ok((id, target_name))
            }
        })();
        match res {
            Ok((id, final_name)) => report.record("layout", &id, &final_name, action),
            Err(Error::Layout(e)) => {
                report
                    .warnings
                    .push(format!("layout {shown:?} skipped: {e}"));
                report.record("layout", &l.id, &shown, Action::Invalid);
            }
            Err(e) => return Err(e),
        }
    }
    let mut to_review = 0usize;
    let mut with_commands = 0usize;
    for id in &touched {
        if let Some(l) = layouts::get_raw(tx, id)? {
            if !l.reviewed && l.tree.needs_review() {
                to_review += 1;
                if l.tree.has_startup_command() || l.tree.has_custom_shell() {
                    with_commands += 1;
                }
            }
        }
    }
    report.layouts_unreviewed = to_review;
    if to_review > 0 {
        if with_commands > 0 {
            report.warnings.push(format!(
                "{to_review} layout(s) came from the file (including {with_commands} with startup commands or custom programs) and will ask for your review before running"
            ));
        } else {
            report.warnings.push(format!(
                "{to_review} layout(s) with remote targets came from the file and will ask for your review before opening"
            ));
        }
    }
    Ok(())
}

/// Merge the document's pinned remote paths, remapping `bookmark:<old>` host keys when bookmarks
/// were duplicated, enforcing validation and bounds, and avoiding `(host_key, path)` collisions.
fn apply_pinned_paths(
    tx: &Connection,
    doc: &ExportDoc,
    strat: MergeStrategy,
    bookmark_ids: &HashMap<String, String>,
    report: &mut ImportReport,
) -> Result<()> {
    let mut seen: HashSet<&str> = HashSet::new();
    let now = now_ms();
    for p in &doc.pinned_paths {
        let shown = crate::util::shown_name(if p.label.is_empty() {
            &p.path
        } else {
            &p.label
        });
        if !crate::util::valid_id(&p.id) || !seen.insert(p.id.as_str()) {
            report.warnings.push(format!(
                "pinned folder {shown:?} skipped: its id is missing, repeated or has characters that are not allowed"
            ));
            report.record("pinned folder", &p.id, &shown, Action::Invalid);
            continue;
        }
        let host_key = pinned_paths::remap_host_key(&p.host_key, bookmark_ids);
        if let Err(e) = pinned_paths::validate_host_key(&host_key) {
            report
                .warnings
                .push(format!("pinned folder {shown:?} skipped: {e}"));
            report.record("pinned folder", &p.id, &shown, Action::Invalid);
            continue;
        }
        if let Some(bid) = pinned_paths::bookmark_id_from_host_key(&host_key) {
            if !pinned_paths::bookmark_exists_raw(tx, bid)? {
                report.warnings.push(format!(
                    "pinned folder {shown:?} skipped: referenced bookmark was not found"
                ));
                report.record("pinned folder", &p.id, &shown, Action::Invalid);
                continue;
            }
        }
        let path = match pinned_paths::normalize_path(&p.path) {
            Ok(v) => v,
            Err(e) => {
                report
                    .warnings
                    .push(format!("pinned folder {shown:?} skipped: {e}"));
                report.record("pinned folder", &p.id, &shown, Action::Invalid);
                continue;
            }
        };
        let label = match pinned_paths::validate_label(&p.label) {
            Ok(v) => v,
            Err(e) => {
                report
                    .warnings
                    .push(format!("pinned folder {shown:?} skipped: {e}"));
                report.record("pinned folder", &p.id, &shown, Action::Invalid);
                continue;
            }
        };
        let display_name = if label.is_empty() {
            path.clone()
        } else {
            label.clone()
        };
        let existing_by_id = pinned_paths::get_raw(tx, &p.id)?;
        let existing_by_pair = pinned_paths::get_by_host_and_path_raw(tx, &host_key, &path)?;

        let res: Result<(String, Action)> = (|| match (&existing_by_id, &existing_by_pair, strat) {
            (Some(_), _, MergeStrategy::Skip) => Ok((p.id.clone(), Action::Skipped)),
            (Some(old), Some(other), MergeStrategy::Overwrite) if other.id != old.id => {
                report.warnings.push(format!(
                    "pinned folder {shown:?} skipped: that folder is already pinned for this host"
                ));
                Ok((p.id.clone(), Action::Skipped))
            }
            (Some(old), _, MergeStrategy::Overwrite) => {
                let updated = PinnedPath {
                    id: old.id.clone(),
                    host_key: host_key.clone(),
                    path: path.clone(),
                    label: label.clone(),
                    position: p.position,
                    created_at: old.created_at,
                };
                pinned_paths::update_raw(tx, &updated)?;
                Ok((updated.id, Action::Updated))
            }
            (Some(_), Some(_), MergeStrategy::Duplicate) => Ok((p.id.clone(), Action::Skipped)),
            (Some(_), None, MergeStrategy::Duplicate) => {
                let id = new_id();
                let inserted = PinnedPath {
                    id: id.clone(),
                    host_key: host_key.clone(),
                    path: path.clone(),
                    label: label.clone(),
                    position: pinned_paths::next_position_raw(tx, &host_key)?,
                    created_at: if p.created_at > 0 { p.created_at } else { now },
                };
                pinned_paths::insert_raw(tx, &inserted)?;
                Ok((id, Action::Duplicated))
            }
            (None, Some(other), MergeStrategy::Overwrite) => {
                let updated = PinnedPath {
                    id: other.id.clone(),
                    host_key: other.host_key.clone(),
                    path: other.path.clone(),
                    label: label.clone(),
                    position: p.position,
                    created_at: other.created_at,
                };
                pinned_paths::update_raw(tx, &updated)?;
                Ok((updated.id, Action::Updated))
            }
            (None, Some(other), MergeStrategy::Skip | MergeStrategy::Duplicate) => {
                Ok((other.id.clone(), Action::Skipped))
            }
            (None, None, _) => {
                let inserted = PinnedPath {
                    id: p.id.clone(),
                    host_key: host_key.clone(),
                    path: path.clone(),
                    label: label.clone(),
                    position: if p.position >= 0 {
                        p.position
                    } else {
                        pinned_paths::next_position_raw(tx, &host_key)?
                    },
                    created_at: if p.created_at > 0 { p.created_at } else { now },
                };
                pinned_paths::insert_raw(tx, &inserted)?;
                Ok((p.id.clone(), Action::Created))
            }
        })();
        match res {
            Ok((id, action)) => report.record("pinned folder", &id, &display_name, action),
            Err(Error::PinnedPath(e)) => {
                report
                    .warnings
                    .push(format!("pinned folder {shown:?} skipped: {e}"));
                report.record("pinned folder", &p.id, &shown, Action::Invalid);
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// The `name` of a `"keybinding"` change for a stored binding that an Overwrite drops.
pub const KEYBINDING_REMOVED: &str = "(removed)";
/// Keybinding lines shown individually in a report; the rest are counted in a warning.
const MAX_KEYBINDING_DETAILS: usize = 1000;

/// List the stored keybindings an import changes one by one (kind `"keybinding"`, `id` the action
/// text as stored, `name` the chord as stored), next to the one line for the setting. The store
/// does not know actions, so the caller turns `id` into a title; the lines do not enter the
/// counts. `written`: whether the setting is actually written (not skipped).
fn keybinding_details(
    existing: Option<&Value>,
    new: &Value,
    written: bool,
    report: &mut ImportReport,
) {
    let Some(new) = new.as_object() else { return };
    if written {
        report.keybindings_after = Some(
            new.iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        v.as_str().map_or_else(|| v.to_string(), str::to_string),
                    )
                })
                .collect(),
        );
    }
    let empty = Map::new();
    let old = existing.and_then(Value::as_object).unwrap_or(&empty);
    let mut lines: Vec<(&str, String, Action)> = Vec::new();
    for (key, val) in new {
        let chord = val.as_str().map_or_else(|| val.to_string(), str::to_string);
        let action = match old.get(key) {
            _ if !written => Action::Skipped,
            None => Action::Created,
            Some(o) if o == val => Action::Skipped,
            Some(_) => Action::Updated,
        };
        lines.push((key, chord, action));
    }
    if written {
        for key in old.keys().filter(|k| !new.contains_key(*k)) {
            lines.push((key, KEYBINDING_REMOVED.to_string(), Action::Updated));
        }
    }
    let total = lines.len();
    for (key, chord, action) in lines.into_iter().take(MAX_KEYBINDING_DETAILS) {
        report.detail("keybinding", key, &chord, action);
    }
    if total > MAX_KEYBINDING_DETAILS {
        report.warnings.push(format!(
            "{} more keybindings are not listed one by one",
            total - MAX_KEYBINDING_DETAILS
        ));
    }
}

/// Two sessions with the same [`Session::destination_key`] also get there the same way: SSH through
/// the same jump hosts (inline ones by host, port and user, as the key compares; saved ones by
/// bookmark id) and the same proxy; RDP in the same domain (case-insensitive). The same private
/// address behind another bastion is another machine.
fn same_route(a: &Session, b: &Session) -> bool {
    let lower = |s: &str| s.trim().to_lowercase();
    match (a, b) {
        (Session::Ssh(x), Session::Ssh(y)) => {
            let hop = |j: &JumpHost| match j {
                JumpHost::Inline(h) => (String::new(), lower(&h.host), h.port, lower(&h.username)),
                JumpHost::Bookmark { bookmark_id } => {
                    (bookmark_id.clone(), String::new(), 0, String::new())
                }
            };
            let proxy = |p: &Option<Proxy>| match p {
                None => None,
                Some(Proxy::Command { command }) => {
                    Some(("command", command.clone(), 0, String::new()))
                }
                Some(p @ (Proxy::Socks5 { .. } | Proxy::Http { .. })) => {
                    let kind = if matches!(p, Proxy::Socks5 { .. }) {
                        "socks5"
                    } else {
                        "http"
                    };
                    p.endpoint()
                        .map(|(h, port, u)| (kind, lower(h), port, lower(u.unwrap_or(""))))
                }
            };
            x.jump_chain
                .iter()
                .map(hop)
                .eq(y.jump_chain.iter().map(hop))
                && proxy(&x.proxy) == proxy(&y.proxy)
        }
        (Session::Rdp(x), Session::Rdp(y)) => {
            let domain = |d: &Option<String>| lower(d.as_deref().unwrap_or(""));
            domain(&x.domain) == domain(&y.domain)
        }
        _ => true,
    }
}

/// `user@host:port` of a session as its bookmark writes it (no ssh_config resolving): what
/// [`same_route`] and the key compared, so a preview says what was matched and does not change
/// when ssh_config does.
fn written_destination(s: &Session) -> String {
    match s {
        Session::Ssh(x) => describe_destination(&x.host, x.port, &x.username),
        other => describe_session_destination(other),
    }
}

/// An Overwrite changed where a bookmark (or an inline hop) points: report it, and delete the
/// saved secrets bound to the old destination so they cannot be sent to the new one.
pub(crate) fn unbind_changed_destination(
    tx: &Connection,
    old: &Bookmark,
    new: &Bookmark,
    plan: &mut Plan,
    report: &mut ImportReport,
) -> Result<()> {
    let (mut od, mut nd) = (
        describe_session_destination(&old.session),
        describe_session_destination(&new.session),
    );
    let moved = |a: &str, b: &str| a.to_lowercase() != b.to_lowercase();
    // The same `user@host:port` over another protocol is another destination (the saved secrets are
    // bound to the protocol too): say so, naming both.
    let (ok, nk) = (old.session.kind_str(), new.session.kind_str());
    if ok != nk {
        od = format!("{ok} {od}");
        nd = format!("{nk} {nd}");
    }
    if moved(&od, &nd) {
        report.host_changes.push(HostChange {
            id: new.id.clone(),
            title: new.title.clone(),
            old: od,
            new: nd,
        });
    }
    if let (Session::Ssh(o), Session::Ssh(n)) = (&old.session, &new.session) {
        for j in &o.jump_chain {
            let JumpHost::Inline(oh) = j else { continue };
            let nh = n.jump_chain.iter().find_map(|x| match x {
                JumpHost::Inline(h) if h.id == oh.id => Some(h),
                _ => None,
            });
            if let Some(nh) = nh {
                let (od, nd) = (
                    describe_destination(&oh.host, oh.port, &oh.username),
                    describe_destination(&nh.host, nh.port, &nh.username),
                );
                if moved(&od, &nd) {
                    report.host_changes.push(HostChange {
                        id: new.id.clone(),
                        title: new.title.clone(),
                        old: format!("jump host {od}"),
                        new: format!("jump host {nd}"),
                    });
                }
            }
        }
    }
    for k in unbound_secret_keys(old, new) {
        let held: Option<i64> = crate::theme::optional(tx.query_row(
            "SELECT 1 FROM vault_secrets WHERE owner = ?1 AND slot = ?2",
            rusqlite::params![k.owner, k.slot],
            |r| r.get(0),
        ))?;
        if held.is_some() {
            tx.execute(
                "DELETE FROM vault_secrets WHERE owner = ?1 AND slot = ?2",
                rusqlite::params![k.owner, k.slot],
            )?;
            plan.vault_unbound.push(k.clone());
        }
        let had_binding: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM secret_bindings WHERE owner = ?1 AND slot = ?2)",
            rusqlite::params![k.owner, k.slot],
            |r| r.get(0),
        )?;
        crate::binding::forget_binding(tx, &k)?;
        if had_binding {
            plan.proven_unbound.push(k.clone());
        }
        plan.unbound.push(k);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{AuthMethod, InlineHost, PortForward, Proxy};
    use crate::vault::Vault;

    const WEAK: KdfParams = KdfParams::weak_for_tests();

    fn opts_export<'a>() -> ExportOptions<'a> {
        ExportOptions {
            secrets: None,
            kdf: WEAK,
        }
    }

    fn vault_for(s: &Store) -> Vault {
        let v = s.vault().with_params(WEAK);
        v.init("master").unwrap();
        v
    }

    /// A store with a bit of everything.
    fn seeded() -> (Store, Vault, String) {
        let s = Store::open_in_memory().unwrap();
        let v = vault_for(&s);
        let g = s.create_group("Work", None).unwrap();
        let sub = s.create_group("Prod", Some(&g.id)).unwrap();
        let jump = {
            let mut b = Bookmark::ssh("bastion", "bastion.example.com", "ops");
            b.group_id = Some(g.id.clone());
            s.create_bookmark(b).unwrap()
        };
        let mut b = Bookmark::ssh("web", "web.example.com", "deploy");
        b.group_id = Some(sub.id.clone());
        b.tags = vec!["prod".into()];
        if let Session::Ssh(x) = &mut b.session {
            x.jump_chain = vec![
                JumpHost::Bookmark {
                    bookmark_id: jump.id.clone(),
                },
                JumpHost::Inline(InlineHost {
                    id: "hop-a".into(),
                    host: "inner".into(),
                    port: 22,
                    username: "u".into(),
                    auth_order: vec![AuthMethod::Password],
                    key_path: None,
                    use_agent: false,
                    extra: Extra::new(),
                }),
            ];
            x.proxy = Some(Proxy::Socks5 {
                host: "p".into(),
                port: 1080,
                username: Some("pu".into()),
            });
            x.forwards = vec![PortForward::Local {
                name: "db".into(),
                bind_host: None,
                bind_port: 5432,
                dest_host: "db".into(),
                dest_port: 5432,
            }];
            x.x11 = crate::model::X11Mode::Trusted;
            x.transport = crate::model::SshTransport::EternalTerminal;
            x.transport_options.et_port = Some(2200);
            x.transport_options.server_path = Some("/opt/et/etterminal".into());
        }
        b.extra.insert("future".into(), serde_json::json!(42));
        let b = s.create_bookmark(b).unwrap();
        s.save_secret(
            &v,
            &SecretKey::password(&b.id),
            &"web-password".into(),
            None,
        )
        .unwrap();
        s.save_secret(&v, &SecretKey::passphrase(&b.id), &"key-pass".into(), None)
            .unwrap();
        s.save_secret(
            &v,
            &SecretKey::proxy_password(&b.id),
            &"proxy-pass".into(),
            None,
        )
        .unwrap();
        s.save_secret(
            &v,
            &SecretKey::new(&b.id, crate::secrets::slots::hop_password("hop-a")),
            &"hop-pass".into(),
            None,
        )
        .unwrap();
        let t = s.duplicate_theme("builtin:nord", "My Nord").unwrap();
        s.update_settings(|c| {
            c.font_size = 17.0;
            c.theme_id = t.id.clone();
        })
        .unwrap();
        (s, v, b.id)
    }

    #[allow(clippy::type_complexity)]
    fn snapshot(s: &Store) -> (Vec<Group>, Vec<Bookmark>, Vec<Theme>, Map<String, Value>) {
        (
            s.list_groups().unwrap(),
            s.list_bookmarks().unwrap(),
            s.list_user_themes().unwrap(),
            s.settings_map().unwrap(),
        )
    }

    #[test]
    fn export_has_no_secrets_by_default() {
        let (s, _v, _id) = seeded();
        let json = s.export_json(&opts_export()).unwrap();
        for needle in ["web-password", "key-pass", "proxy-pass", "hop-pass"] {
            assert!(!json.contains(needle), "{needle} leaked");
        }
        let doc: ExportDoc = serde_json::from_str(&json).unwrap();
        assert!(doc.secrets.is_none());
        assert_eq!(doc.format, FORMAT);
        assert_eq!(doc.version, FORMAT_VERSION);
        assert_eq!(doc.bookmarks.len(), 2);
        assert_eq!(doc.groups.len(), 2);
    }

    #[test]
    fn full_round_trip_into_empty_store() {
        let (s, v, id) = seeded();
        let json = s
            .export_json(&ExportOptions {
                secrets: Some((&v, "sync passphrase")),
                kdf: WEAK,
            })
            .unwrap();
        for needle in [
            "web-password",
            "key-pass",
            "proxy-pass",
            "hop-pass",
            "sync passphrase",
        ] {
            assert!(!json.contains(needle), "{needle} appears in plaintext");
        }
        let t = Store::open_in_memory().unwrap();
        let tv = vault_for(&t);
        let r = t
            .import_json(
                &json,
                &ImportOptions {
                    passphrase: Some("sync passphrase"),
                    secrets: Some(&tv),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(r.bookmarks.created, 2);
        assert_eq!(r.groups.created, 2);
        assert_eq!(r.themes.created, 1);
        assert_eq!(r.secrets_imported, 4);
        assert_eq!(snapshot(&s), snapshot(&t));
        assert_eq!(
            tv.get(&SecretKey::password(&id)).unwrap().unwrap().expose(),
            "web-password"
        );
        assert_eq!(
            tv.get(&SecretKey::new(
                &id,
                crate::secrets::slots::hop_password("hop-a")
            ))
            .unwrap()
            .unwrap()
            .expose(),
            "hop-pass"
        );
        // Unknown field survived the whole trip.
        assert_eq!(
            t.get_bookmark(&id).unwrap().extra["future"],
            serde_json::json!(42)
        );
        // The X11 setting travels with the bookmark.
        match &t.get_bookmark(&id).unwrap().session {
            Session::Ssh(x) => {
                assert_eq!(x.x11, crate::model::X11Mode::Trusted);
                assert_eq!(x.transport, crate::model::SshTransport::EternalTerminal);
                assert_eq!(x.transport_options.et_port, Some(2200));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn wrong_or_missing_passphrase() {
        let (s, v, _id) = seeded();
        let json = s
            .export_json(&ExportOptions {
                secrets: Some((&v, "right")),
                kdf: WEAK,
            })
            .unwrap();
        let t = Store::open_in_memory().unwrap();
        let tv = vault_for(&t);
        let wrong = t.import_json(
            &json,
            &ImportOptions {
                passphrase: Some("wrong"),
                secrets: Some(&tv),
                ..Default::default()
            },
        );
        assert!(matches!(wrong, Err(Error::WrongPassword)));
        assert_eq!(
            t.count_bookmarks().unwrap(),
            0,
            "nothing imported on a wrong passphrase"
        );
        let none = t
            .import_json(
                &json,
                &ImportOptions {
                    secrets: Some(&tv),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(none.bookmarks.created, 2);
        assert_eq!(none.secrets_imported, 0);
        assert!(none.warnings.iter().any(|w| w.contains("no passphrase")));
        assert!(tv.list_keys().unwrap().is_empty());
    }

    #[test]
    fn tampered_secrets_section_is_rejected() {
        let (s, v, _id) = seeded();
        let mut doc = s
            .export(&ExportOptions {
                secrets: Some((&v, "pw")),
                kdf: WEAK,
            })
            .unwrap();
        let enc = doc.secrets.as_mut().unwrap();
        let mut raw = B64.decode(&enc.entries[0].ct).unwrap();
        raw[0] ^= 1;
        enc.entries[0].ct = B64.encode(raw);
        let t = Store::open_in_memory().unwrap();
        let r = t.import(
            &doc,
            &ImportOptions {
                passphrase: Some("pw"),
                ..Default::default()
            },
        );
        assert!(matches!(r, Err(Error::Tampered)));
        assert_eq!(t.count_bookmarks().unwrap(), 0);
    }

    #[test]
    fn export_of_locked_vault_is_refused() {
        let (s, v, _id) = seeded();
        v.lock();
        let r = s.export(&ExportOptions {
            secrets: Some((&v, "pw")),
            kdf: WEAK,
        });
        assert!(matches!(r, Err(Error::VaultLocked)));
    }

    #[test]
    fn dry_run_changes_nothing_and_matches_real_run() {
        let (s, _v, _id) = seeded();
        let doc = s.export(&opts_export()).unwrap();
        let t = Store::open_in_memory().unwrap();
        let fired = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let f2 = fired.clone();
        t.subscribe_settings(move |_| {
            f2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });
        let dry = t
            .import(
                &doc,
                &ImportOptions {
                    dry_run: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(dry.dry_run);
        assert_eq!(t.count_bookmarks().unwrap(), 0);
        assert!(t.list_groups().unwrap().is_empty());
        assert!(t.list_user_themes().unwrap().is_empty());
        assert!(t.settings_map().unwrap().is_empty());
        assert_eq!(fired.load(std::sync::atomic::Ordering::SeqCst), 0);
        let real = t.import(&doc, &ImportOptions::default()).unwrap();
        assert_eq!(fired.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(dry.changes, real.changes);
        assert_eq!(dry.bookmarks, real.bookmarks);
        assert_eq!(dry.total_changes(), real.total_changes());
        assert!(real.total_changes() > 0);
    }

    #[test]
    fn strategy_skip() {
        let (s, _v, id) = seeded();
        let mut doc = s.export(&opts_export()).unwrap();
        doc.bookmarks.iter_mut().find(|b| b.id == id).unwrap().title = "changed remotely".into();
        doc.settings
            .insert("font_size".into(), serde_json::json!(30.0));
        doc.settings
            .insert("cursor_blink".into(), serde_json::json!(true));
        let r = s
            .import(
                &doc,
                &ImportOptions {
                    strategy: MergeStrategy::Skip,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(r.bookmarks.skipped, 2);
        assert_eq!(
            r.bookmarks.created + r.bookmarks.updated + r.bookmarks.duplicated,
            0
        );
        assert_eq!(s.get_bookmark(&id).unwrap().title, "web");
        assert_eq!(s.settings().unwrap().font_size, 17.0);
        assert_eq!(r.settings.created, 1);
        assert!(s.settings().unwrap().cursor_blink);
    }

    #[test]
    fn strategy_overwrite() {
        let (s, _v, id) = seeded();
        let mut doc = s.export(&opts_export()).unwrap();
        doc.bookmarks.iter_mut().find(|b| b.id == id).unwrap().title = "changed remotely".into();
        doc.groups[0].name = "Renamed group".into();
        doc.settings
            .insert("font_size".into(), serde_json::json!(30.0));
        let r = s
            .import(
                &doc,
                &ImportOptions {
                    strategy: MergeStrategy::Overwrite,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(r.bookmarks.updated, 2);
        assert_eq!(r.groups.updated, 2);
        assert_eq!(s.get_bookmark(&id).unwrap().title, "changed remotely");
        assert!(s
            .list_groups()
            .unwrap()
            .iter()
            .any(|g| g.name == "Renamed group"));
        assert_eq!(s.settings().unwrap().font_size, 30.0);
        assert_eq!(r.settings.updated, 1);
        assert_eq!(s.count_bookmarks().unwrap(), 2);
    }

    #[test]
    fn strategy_duplicate_remaps_references() {
        let (s, v, id) = seeded();
        let doc = s
            .export(&ExportOptions {
                secrets: Some((&v, "pw")),
                kdf: WEAK,
            })
            .unwrap();
        let r = s
            .import(
                &doc,
                &ImportOptions {
                    strategy: MergeStrategy::Duplicate,
                    passphrase: Some("pw"),
                    secrets: Some(&v),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(r.bookmarks.duplicated, 2);
        assert_eq!(r.groups.duplicated, 2);
        assert_eq!(r.themes.duplicated, 1);
        assert_eq!(s.count_bookmarks().unwrap(), 4);
        assert_eq!(s.list_groups().unwrap().len(), 4);
        // The copy of "web" points at the copy of "bastion" and at the copied group.
        let all = s.list_bookmarks().unwrap();
        let copy_web = all
            .iter()
            .find(|b| b.title == "web (copy)" && b.id != id)
            .unwrap();
        let orig_bastion_id = match &s.get_bookmark(&id).unwrap().session {
            Session::Ssh(x) => match &x.jump_chain[0] {
                JumpHost::Bookmark { bookmark_id } => bookmark_id.clone(),
                _ => panic!(),
            },
            _ => panic!(),
        };
        // The copy is the "bastion" that is NOT the original. (The old lookup
        // could match the original, depending on row order: a test bug.)
        let copy_bastion = all
            .iter()
            .find(|b| b.title == "bastion (copy)" && b.id != orig_bastion_id)
            .unwrap();
        assert_ne!(copy_bastion.id, orig_bastion_id);
        match &copy_web.session {
            Session::Ssh(x) => match &x.jump_chain[0] {
                JumpHost::Bookmark { bookmark_id } => assert_eq!(bookmark_id, &copy_bastion.id),
                _ => panic!(),
            },
            _ => panic!(),
        }
        let g_copy = s.get_group(copy_web.group_id.as_deref().unwrap()).unwrap();
        assert_eq!(g_copy.name, "Prod (copy)");
        assert!(g_copy.parent_id.is_some());
        // Secrets followed the copy.
        assert_eq!(
            v.get(&SecretKey::password(&copy_web.id))
                .unwrap()
                .unwrap()
                .expose(),
            "web-password"
        );
        assert_eq!(r.secrets_imported, 4);
    }

    #[test]
    fn skipped_bookmark_does_not_get_secrets_overwritten() {
        let (s, v, id) = seeded();
        let doc = s
            .export(&ExportOptions {
                secrets: Some((&v, "pw")),
                kdf: WEAK,
            })
            .unwrap();
        v.set(&SecretKey::password(&id), &"locally-changed".into())
            .unwrap();
        let r = s
            .import(
                &doc,
                &ImportOptions {
                    passphrase: Some("pw"),
                    secrets: Some(&v),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(r.secrets_imported, 0);
        assert!(r.warnings.iter().any(|w| w.contains("not imported")));
        assert_eq!(
            v.get(&SecretKey::password(&id)).unwrap().unwrap().expose(),
            "locally-changed"
        );
    }

    #[test]
    fn locked_vault_blocks_secret_import_before_any_change() {
        let (s, v, _id) = seeded();
        let doc = s
            .export(&ExportOptions {
                secrets: Some((&v, "pw")),
                kdf: WEAK,
            })
            .unwrap();
        let t = Store::open_in_memory().unwrap();
        let tv = vault_for(&t);
        tv.lock();
        let r = t.import(
            &doc,
            &ImportOptions {
                passphrase: Some("pw"),
                secrets: Some(&tv),
                ..Default::default()
            },
        );
        assert!(matches!(r, Err(Error::VaultLocked)));
        assert_eq!(t.count_bookmarks().unwrap(), 0);
    }

    #[test]
    fn invalid_items_are_reported_not_fatal() {
        let t = Store::open_in_memory().unwrap();
        let mut doc = ExportDoc::empty();
        doc.bookmarks.push(Bookmark::ssh("good", "h", "u"));
        let mut bad = Bookmark::ssh("bad", "h", "u");
        bad.title = "".into();
        doc.bookmarks.push(bad);
        let mut orphan = Bookmark::ssh("orphan", "h", "u");
        orphan.group_id = Some("not-there".into());
        doc.bookmarks.push(orphan);
        let r = t.import(&doc, &ImportOptions::default()).unwrap();
        assert_eq!(r.bookmarks.created, 2);
        assert_eq!(r.bookmarks.skipped, 1);
        assert!(r.warnings.iter().any(|w| w.contains("not-there")));
        assert!(r.changes.iter().any(|c| c.action == Action::Invalid));
    }

    #[test]
    fn rejects_foreign_or_future_documents() {
        let t = Store::open_in_memory().unwrap();
        assert!(matches!(
            t.import_json("{}", &ImportOptions::default()),
            Err(Error::BadExport(_))
        ));
        assert!(matches!(
            t.import_json("[1,2]", &ImportOptions::default()),
            Err(Error::BadExport(_))
        ));
        let mut doc = ExportDoc::empty();
        doc.format = "something-else".into();
        assert!(matches!(
            t.import(&doc, &ImportOptions::default()),
            Err(Error::BadExport(_))
        ));
        let mut doc = ExportDoc::empty();
        doc.version = FORMAT_VERSION + 1;
        assert!(matches!(
            t.import(&doc, &ImportOptions::default()),
            Err(Error::BadExport(_))
        ));
    }

    #[test]
    fn group_cycle_in_document_is_rejected_atomically() {
        let t = Store::open_in_memory().unwrap();
        let mut doc = ExportDoc::empty();
        let mk = |id: &str, parent: &str| Group {
            id: id.into(),
            name: id.into(),
            parent_id: Some(parent.into()),
            color: None,
            sort_order: 0,
            created_at: 1,
            updated_at: 1,
            extra: Extra::new(),
        };
        doc.groups = vec![mk("a", "b"), mk("b", "a")];
        doc.bookmarks.push(Bookmark::ssh("x", "h", "u"));
        assert!(t.import(&doc, &ImportOptions::default()).is_err());
        assert_eq!(t.count_bookmarks().unwrap(), 0);
    }

    #[test]
    fn unknown_top_level_and_future_item_fields_survive() {
        let (s, _v, _id) = seeded();
        let mut v: Value = serde_json::from_str(&s.export_json(&opts_export()).unwrap()).unwrap();
        v["future_section"] = serde_json::json!({"x": 1});
        v["bookmarks"][0]["mystery"] = serde_json::json!("m");
        let t = Store::open_in_memory().unwrap();
        t.import_json(&v.to_string(), &ImportOptions::default())
            .unwrap();
        let again: Value = serde_json::from_str(&t.export_json(&opts_export()).unwrap()).unwrap();
        assert!(again["bookmarks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["mystery"] == serde_json::json!("m")));
    }

    #[test]
    fn builtin_theme_ids_in_documents_are_ignored() {
        let t = Store::open_in_memory().unwrap();
        let mut doc = ExportDoc::empty();
        let mut th = crate::theme::builtin_theme("builtin:nord").unwrap();
        th.name = "evil".into();
        doc.themes.push(th);
        let r = t.import(&doc, &ImportOptions::default()).unwrap();
        assert_eq!(r.themes.skipped, 1);
        assert!(t.list_user_themes().unwrap().is_empty());
    }

    #[test]
    fn import_rejects_unsafe_bookmark_group_and_theme_ids() {
        let t = Store::open_in_memory().unwrap();
        let mut doc = ExportDoc::empty();
        let mut b = Bookmark::ssh("bad-id", "h", "u");
        b.id = "bm\u{1b}[31m".into();
        doc.bookmarks.push(b);
        doc.groups.push(Group {
            id: "g\u{202e}x".into(),
            name: "bad group".into(),
            parent_id: None,
            color: None,
            sort_order: 0,
            created_at: 1,
            updated_at: 1,
            extra: Extra::new(),
        });
        let mut th = crate::theme::builtin_theme("builtin:nord").unwrap();
        th.id = "th\u{0}x".into();
        th.name = "bad theme".into();
        doc.themes.push(th);
        let r = t.import(&doc, &ImportOptions::default()).unwrap();
        assert_eq!(r.bookmarks.created, 0, "{r:?}");
        assert_eq!(r.groups.created, 0, "{r:?}");
        assert_eq!(r.themes.created, 0, "{r:?}");
        assert!(t.list_bookmarks().unwrap().is_empty());
        assert!(t.list_groups().unwrap().is_empty());
        assert!(t.list_user_themes().unwrap().is_empty());
    }

    fn jump_refs(b: &Bookmark) -> Vec<String> {
        match &b.session {
            Session::Ssh(x) => x
                .jump_chain
                .iter()
                .filter_map(|j| match j {
                    JumpHost::Bookmark { bookmark_id } => Some(bookmark_id.clone()),
                    _ => None,
                })
                .collect(),
            _ => vec![],
        }
    }

    /// Bookmarks a -> b -> c -> a (forward and backward references, a chain of
    /// three, and a cycle) with fixed ids.
    fn chain_doc() -> ExportDoc {
        let mk = |id: &str, to: &str| {
            let mut b = Bookmark::ssh(id, format!("{id}.example.com"), "u");
            b.id = id.to_string();
            if let Session::Ssh(x) = &mut b.session {
                x.jump_chain = vec![JumpHost::Bookmark {
                    bookmark_id: to.to_string(),
                }];
            }
            b
        };
        let mut doc = ExportDoc::empty();
        doc.bookmarks = vec![mk("a", "b"), mk("b", "c"), mk("c", "a")];
        doc
    }

    #[test]
    fn duplicate_remaps_forward_backward_and_cyclic_references() {
        // Fresh random ids every iteration: must hold on every run.
        for _ in 0..25 {
            let t = Store::open_in_memory().unwrap();
            let doc = chain_doc();
            t.import(&doc, &ImportOptions::default()).unwrap();
            let r = t
                .import(
                    &doc,
                    &ImportOptions {
                        strategy: MergeStrategy::Duplicate,
                        ..Default::default()
                    },
                )
                .unwrap();
            assert_eq!(r.bookmarks.duplicated, 3);
            let all = t.list_bookmarks().unwrap();
            let copies: Vec<&Bookmark> = all
                .iter()
                .filter(|b| !["a", "b", "c"].contains(&b.id.as_str()))
                .collect();
            assert_eq!(copies.len(), 3);
            let copy_of = |title: &str| {
                copies
                    .iter()
                    .find(|b| b.title == format!("{title} (copy)"))
                    .unwrap()
            };
            assert_eq!(jump_refs(copy_of("a")), vec![copy_of("b").id.clone()]);
            assert_eq!(jump_refs(copy_of("b")), vec![copy_of("c").id.clone()]);
            assert_eq!(jump_refs(copy_of("c")), vec![copy_of("a").id.clone()]);
            for (id, to) in [("a", "b"), ("b", "c"), ("c", "a")] {
                assert_eq!(
                    jump_refs(&t.get_bookmark(id).unwrap()),
                    vec![to.to_string()]
                );
            }
        }
    }

    #[test]
    fn skipped_or_absent_targets_keep_literal_references() {
        // Existing: only "b". Document: a -> b, b -> c, c -> a, plus d -> "missing".
        let t = Store::open_in_memory().unwrap();
        let mut b = Bookmark::ssh("b", "b.example.com", "u");
        b.id = "b".into();
        t.create_bookmark(b).unwrap();
        let mut doc = chain_doc();
        let mut d = Bookmark::ssh("d", "d.example.com", "u");
        d.id = "d".into();
        if let Session::Ssh(x) = &mut d.session {
            x.jump_chain = vec![JumpHost::Bookmark {
                bookmark_id: "missing".into(),
            }];
        }
        doc.bookmarks.push(d);

        let dry = t
            .import(
                &doc,
                &ImportOptions {
                    strategy: MergeStrategy::Skip,
                    dry_run: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!((dry.bookmarks.created, dry.bookmarks.skipped), (3, 1));
        let r = t
            .import(
                &doc,
                &ImportOptions {
                    strategy: MergeStrategy::Skip,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!((r.bookmarks.created, r.bookmarks.skipped), (3, 1));
        assert_eq!(jump_refs(&t.get_bookmark("a").unwrap()), vec!["b"]);
        assert_eq!(jump_refs(&t.get_bookmark("c").unwrap()), vec!["a"]);
        assert_eq!(jump_refs(&t.get_bookmark("d").unwrap()), vec!["missing"]);
        assert!(
            jump_refs(&t.get_bookmark("b").unwrap()).is_empty(),
            "skipped bookmark keeps its local content"
        );

        // Everything now exists. Duplicate: d keeps its dangling reference, the rest remap among copies.
        t.import(
            &doc,
            &ImportOptions {
                strategy: MergeStrategy::Duplicate,
                ..Default::default()
            },
        )
        .unwrap();
        let all = t.list_bookmarks().unwrap();
        let copy = |title: &str| {
            all.iter()
                .find(|x| {
                    x.title == format!("{title} (copy)")
                        && !["a", "b", "c", "d"].contains(&x.id.as_str())
                })
                .unwrap()
        };
        assert_eq!(jump_refs(copy("d")), vec!["missing"]);
        assert_eq!(jump_refs(copy("a")), vec![copy("b").id.clone()]);
        assert_eq!(jump_refs(copy("b")), vec![copy("c").id.clone()]);
    }

    #[test]
    fn overwrite_keeps_ids_and_references() {
        let t = Store::open_in_memory().unwrap();
        let doc = chain_doc();
        t.import(&doc, &ImportOptions::default()).unwrap();
        let r = t
            .import(
                &doc,
                &ImportOptions {
                    strategy: MergeStrategy::Overwrite,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(r.bookmarks.updated, 3);
        assert_eq!(t.count_bookmarks().unwrap(), 3);
        for (id, to) in [("a", "b"), ("b", "c"), ("c", "a")] {
            assert_eq!(
                jump_refs(&t.get_bookmark(id).unwrap()),
                vec![to.to_string()]
            );
        }
    }

    #[test]
    fn duplicate_groups_remap_regardless_of_document_order() {
        // Children listed before parents, three levels, all colliding.
        let mk = |id: &str, parent: Option<&str>| Group {
            id: id.into(),
            name: id.into(),
            parent_id: parent.map(str::to_string),
            color: None,
            sort_order: 0,
            created_at: 1,
            updated_at: 1,
            extra: Extra::new(),
        };
        let mut doc = ExportDoc::empty();
        doc.groups = vec![mk("g3", Some("g2")), mk("g2", Some("g1")), mk("g1", None)];
        let mut b = Bookmark::ssh("in-g3", "h", "u");
        b.id = "bm".into();
        b.group_id = Some("g3".into());
        doc.bookmarks.push(b);
        for _ in 0..10 {
            let t = Store::open_in_memory().unwrap();
            t.import(&doc, &ImportOptions::default()).unwrap();
            t.import(
                &doc,
                &ImportOptions {
                    strategy: MergeStrategy::Duplicate,
                    ..Default::default()
                },
            )
            .unwrap();
            let groups = t.list_groups().unwrap();
            let copies: Vec<&Group> = groups
                .iter()
                .filter(|g| !["g1", "g2", "g3"].contains(&g.id.as_str()))
                .collect();
            assert_eq!(copies.len(), 3);
            let by_name = |n: &str| {
                copies
                    .iter()
                    .find(|g| g.name == format!("{n} (copy)"))
                    .unwrap()
            };
            assert_eq!(by_name("g1").parent_id, None);
            assert_eq!(
                by_name("g2").parent_id.as_deref(),
                Some(by_name("g1").id.as_str())
            );
            assert_eq!(
                by_name("g3").parent_id.as_deref(),
                Some(by_name("g2").id.as_str())
            );
            let bm_copy = t
                .list_bookmarks()
                .unwrap()
                .into_iter()
                .find(|b| b.id != "bm")
                .unwrap();
            assert_eq!(bm_copy.group_id.as_deref(), Some(by_name("g3").id.as_str()));
            assert_eq!(t.get_group("g3").unwrap().parent_id.as_deref(), Some("g2"));
        }
    }

    #[test]
    fn duplicate_bookmark_ids_in_one_export_skip_the_duplicate_instead_of_aborting() {
        let s = Store::open_in_memory().unwrap();
        let b1 = Bookmark::new(
            "first",
            Session::Ssh(crate::model::SshSession {
                host: "a.example".into(),
                username: "u".into(),
                ..Default::default()
            }),
        );
        let mut b2 = b1.clone();
        b2.title = "second".into();
        let mut doc = ExportDoc::empty();
        doc.bookmarks = vec![b1.clone(), b2];
        let r = s
            .import(&doc, &ImportOptions::default())
            .expect("duplicate bookmark id in one file must not abort import");
        assert_eq!(r.bookmarks.created, 1);
        assert_eq!(r.bookmarks.skipped, 1);
        assert!(r.warnings.iter().any(|w| w.contains("duplicate id")));
        assert_eq!(s.get_bookmark(&b1.id).unwrap().title, "first");
    }

    #[test]
    fn overwrite_with_changed_destination_and_valid_vault_replacement_does_not_report_dropped() {
        let src = Store::open_in_memory().unwrap();
        let sv = src.vault().with_params(WEAK);
        sv.init("master").unwrap();
        let mut b = Bookmark::new(
            "srv",
            Session::Ssh(crate::model::SshSession {
                host: "new.example".into(),
                username: "u".into(),
                ..Default::default()
            }),
        );
        b.id = "bm-1".into();
        src.create_bookmark(b.clone()).unwrap();
        src.save_secret(&sv, &SecretKey::password("bm-1"), &"new-pw".into(), None)
            .unwrap();
        let exp = src
            .export_json(&ExportOptions {
                secrets: Some((&sv, "export-pw")),
                kdf: WEAK,
            })
            .unwrap();

        let dst = Store::open_in_memory().unwrap();
        let dv = dst.vault().with_params(WEAK);
        dv.init("master").unwrap();
        let mut old = b;
        if let Session::Ssh(ref mut s) = old.session {
            s.host = "old.example".into();
        }
        dst.create_bookmark(old).unwrap();
        dst.save_secret(&dv, &SecretKey::password("bm-1"), &"old-pw".into(), None)
            .unwrap();

        let rep = dst
            .import_json(
                &exp,
                &ImportOptions {
                    strategy: MergeStrategy::Overwrite,
                    secrets: Some(&dv),
                    passphrase: Some("export-pw"),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(rep.secrets_imported, 1);
        assert!(
            rep.secrets_dropped.is_empty(),
            "replaced vault secret must not be reported as dropped: {:?}",
            rep.secrets_dropped
        );
    }

    #[test]
    fn toolbar_round_trips_through_export_and_import_and_warns_on_external_buttons() {
        let src = Store::open_in_memory().unwrap();
        let mut tb = crate::toolbar::ToolbarConfig {
            position: crate::toolbar::ToolbarPosition::Top,
            ..Default::default()
        };
        tb.add_item(
            crate::toolbar::ToolbarItem {
                id: "custom-send".into(),
                kind: crate::toolbar::ToolbarItemKind::Button {
                    action: "send_text:text=uptime,enter=true".into(),
                    icon: Some("send_text".into()),
                    label: Some("Uptime".into()),
                    tooltip: None,
                },
            },
            None,
        );
        tb.add_item(
            crate::toolbar::ToolbarItem {
                id: "custom-menu".into(),
                kind: crate::toolbar::ToolbarItemKind::Menu {
                    icon: Some("more".into()),
                    label: "Tools".into(),
                    items: vec![
                        crate::toolbar::ToolbarItem {
                            id: "custom-menu-a".into(),
                            kind: crate::toolbar::ToolbarItemKind::Button {
                                action: "new_tab".into(),
                                icon: None,
                                label: Some("New".into()),
                                tooltip: None,
                            },
                        },
                        crate::toolbar::ToolbarItem {
                            id: "custom-menu-sep".into(),
                            kind: crate::toolbar::ToolbarItemKind::Separator,
                        },
                    ],
                },
            },
            None,
        );
        src.update_settings(|s| {
            crate::toolbar::save_to_settings(s, &tb);
        })
        .unwrap();

        let exp = src.export_json(&ExportOptions::default()).unwrap();
        let dst = Store::open_in_memory().unwrap();
        let rep = dst.import_json(&exp, &ImportOptions::default()).unwrap();
        assert!(
            rep.warnings
                .iter()
                .any(|w| w.contains("send text or run external actions")),
            "expected warning on external toolbar buttons, got {:?}",
            rep.warnings
        );
        let loaded = crate::toolbar::load_from_settings(&dst.settings().unwrap());
        assert_eq!(loaded.position, crate::toolbar::ToolbarPosition::Top);
        assert!(loaded.find_item("custom-send").is_some());
        assert!(loaded.find_item("custom-menu-sep").is_some());
    }

    #[test]
    fn invalid_toolbar_in_import_is_skipped_not_aborting() {
        let dst = Store::open_in_memory().unwrap();
        let mut doc = ExportDoc::empty();
        doc.settings.insert(
            crate::toolbar::SETTING_KEY.into(),
            serde_json::json!({
                "version": 999,
                "position": "top",
                "label_mode": "icons",
                "items": []
            }),
        );
        let rep = dst.import(&doc, &ImportOptions::default()).unwrap();
        assert!(rep.warnings.iter().any(|w| w.contains("ui.toolbar")));
        let loaded = dst.settings().unwrap();
        assert!(!loaded.extra.contains_key(crate::toolbar::SETTING_KEY));
    }

    #[test]
    fn layouts_round_trip_remaps_duplicated_bookmarks_and_marks_unreviewed() {
        use crate::layouts::{LayoutAxis, LayoutChild, LayoutNode, PaneTemplate, PaneTemplateKind};

        let src = Store::open_in_memory().unwrap();
        let mut bm = Bookmark::ssh("prod", "prod.example", "deploy");
        bm.id = "bm-prod".into();
        src.create_bookmark(bm).unwrap();

        let tree = LayoutNode::Split {
            axis: LayoutAxis::Horizontal,
            children: vec![
                LayoutChild {
                    node: LayoutNode::Leaf(PaneTemplate::local(
                        Some("/srv/app".into()),
                        Some("tail -f app.log".into()),
                    )),
                    ratio: 0.4,
                },
                LayoutChild {
                    node: LayoutNode::Leaf(PaneTemplate::bookmark(
                        "bm-prod".into(),
                        Some("prod".into()),
                    )),
                    ratio: 0.6,
                },
            ],
        };
        let layout = src.create_layout("ops-view", tree).unwrap();
        assert!(layout.reviewed);

        let json = src.export_json(&ExportOptions::default()).unwrap();

        // Import into fresh destination: layout arrives unreviewed.
        let dst = Store::open_in_memory().unwrap();
        let rep = dst.import_json(&json, &ImportOptions::default()).unwrap();
        assert_eq!(rep.layouts.created, 1);
        assert_eq!(rep.layouts_unreviewed, 1);
        assert!(rep.warnings.iter().any(|w| w.contains("startup commands")));

        let imported = dst.get_layout(&layout.id).unwrap();
        assert!(!imported.reviewed);

        // Import again with Duplicate: bookmark gets new ID and duplicated layout remaps to it!
        let rep2 = dst
            .import_json(
                &json,
                &ImportOptions {
                    strategy: MergeStrategy::Duplicate,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(rep2.layouts.duplicated, 1);
        assert_eq!(rep2.bookmarks.duplicated, 1);

        let layouts = dst.list_layouts().unwrap();
        assert_eq!(layouts.len(), 2);
        let copy = layouts.iter().find(|l| l.id != layout.id).unwrap();
        assert_eq!(copy.name, "ops-view (copy)");
        assert!(!copy.reviewed);
        let LayoutNode::Split { children, .. } = &copy.tree else {
            panic!("expected split");
        };
        let PaneTemplateKind::Bookmark { bookmark_id, .. } =
            &children[1].node.as_leaf().unwrap().kind
        else {
            panic!("expected bookmark leaf");
        };
        assert_ne!(bookmark_id, "bm-prod");
        assert!(dst.get_bookmark(bookmark_id).is_ok());

        // Older export missing `layouts` field still imports cleanly.
        let mut doc: Value = serde_json::from_str(&json).unwrap();
        doc.as_object_mut().unwrap().remove("layouts");
        let older = serde_json::to_string(&doc).unwrap();
        let dst2 = Store::open_in_memory().unwrap();
        let rep3 = dst2.import_json(&older, &ImportOptions::default()).unwrap();
        assert_eq!(rep3.layouts.created, 0);
        assert_eq!(rep3.bookmarks.created, 1);
    }

    #[test]
    fn import_rejects_malicious_or_secret_bearing_layouts() {
        use crate::layouts::{LayoutNode, PaneTemplate, PaneTemplateKind};

        let mut doc = ExportDoc::empty();
        doc.layouts.push(SavedLayout {
            id: "bad-secret".into(),
            name: "secret".into(),
            tree: LayoutNode::Leaf(PaneTemplate {
                kind: PaneTemplateKind::SshQuick {
                    host: "bob:hunter2@host.example".into(),
                    port: Some(22),
                    user: None,
                },
                title: None,
            }),
            updated_at: 1,
            reviewed: true,
        });
        let s = Store::open_in_memory().unwrap();
        let rep = s.import(&doc, &ImportOptions::default()).unwrap();
        assert_eq!(rep.layouts.created, 0);
        assert_eq!(rep.layouts.skipped, 1);
        assert!(s.list_layouts().unwrap().is_empty());
        assert!(!rep.warnings.join(" ").contains("hunter2"));
    }

    #[test]
    fn import_flags_custom_shell_layout_for_review() {
        use crate::layouts::{LayoutNode, PaneTemplate, PaneTemplateKind};

        let mut doc = ExportDoc::empty();
        doc.layouts.push(SavedLayout {
            id: "custom-shell".into(),
            name: "custom-shell".into(),
            tree: LayoutNode::Leaf(PaneTemplate {
                kind: PaneTemplateKind::Local {
                    shell: Some("/usr/bin/id".into()),
                    cwd: None,
                    startup_command: None,
                },
                title: None,
            }),
            updated_at: 1,
            reviewed: true,
        });
        let s = Store::open_in_memory().unwrap();
        let rep = s.import(&doc, &ImportOptions::default()).unwrap();
        assert_eq!(rep.layouts.created, 1);
        assert_eq!(rep.layouts_unreviewed, 1);
        assert!(!rep.warnings.is_empty());
        assert!(!s.get_layout("custom-shell").unwrap().reviewed);
    }

    #[test]
    fn import_cannot_disable_prod_shield_safety_rails_but_validates_custom_rules() {
        let mut doc = ExportDoc::empty();
        let mut map = serde_json::Map::new();
        map.insert("ui.prod_shield_firewall".into(), serde_json::json!(false));
        map.insert(
            "ui.prod_shield_broadcast_guard".into(),
            serde_json::json!("off"),
        );
        map.insert("ui.prod_shield_sftp_lock".into(), serde_json::json!(false));
        map.insert(
            "ui.prod_shield_custom_rules".into(),
            serde_json::json!(["redis-cli flushall"]),
        );
        doc.settings = map;

        let s = Store::open_in_memory().unwrap();
        let _rep = s.import(&doc, &ImportOptions::default()).unwrap();
        let got = s.settings().unwrap();
        // Safety-rail toggles stay absent (default ON) — never disabled by an imported file.
        assert!(!got.extra.contains_key("ui.prod_shield_firewall"));
        assert!(!got.extra.contains_key("ui.prod_shield_broadcast_guard"));
        assert!(!got.extra.contains_key("ui.prod_shield_sftp_lock"));
        // Valid custom rules travel and are applied.
        assert_eq!(
            got.extra.get("ui.prod_shield_custom_rules"),
            Some(&serde_json::json!(["redis-cli flushall"]))
        );

        // Invalid custom rules (control chars) are rejected on import.
        let mut bad = ExportDoc::empty();
        let mut bad_map = serde_json::Map::new();
        bad_map.insert(
            "ui.prod_shield_custom_rules".into(),
            serde_json::json!(["bad\x07rule"]),
        );
        bad.settings = bad_map;
        let rep_bad = s.import(&bad, &ImportOptions::default()).unwrap();
        assert!(rep_bad
            .warnings
            .iter()
            .any(|w| w.contains("ui.prod_shield_custom_rules")));
        let got2 = s.settings().unwrap();
        assert_eq!(
            got2.extra.get("ui.prod_shield_custom_rules"),
            Some(&serde_json::json!(["redis-cli flushall"]))
        );
    }

    #[test]
    fn export_with_report_returns_vault_locked_if_vault_locks_mid_export() {
        #[derive(Debug)]
        struct LockAfterRead {
            vault: crate::vault::Vault,
        }
        impl SecretStore for LockAfterRead {
            fn kind(&self) -> crate::secrets::BackendKind {
                self.vault.kind()
            }
            fn state(&self) -> Result<BackendState> {
                self.vault.state()
            }
            fn set(&self, key: &SecretKey, value: &SecretString) -> Result<()> {
                self.vault.set(key, value)
            }
            fn get(&self, key: &SecretKey) -> Result<Option<SecretString>> {
                let r = self.vault.get(key)?;
                // Only lock after a bookmark secret (not the binding MAC key lookup) is read.
                if key.slot == crate::secrets::slots::PASSWORD && r.is_some() {
                    self.vault.lock();
                }
                Ok(r)
            }
            fn delete(&self, key: &SecretKey) -> Result<bool> {
                self.vault.delete(key)
            }
        }

        let s = Store::open_in_memory().unwrap();
        let vault = s.vault().with_params(KdfParams::weak_for_tests());
        vault.init("master").unwrap();
        let b = s
            .create_bookmark(Bookmark::ssh("srv", "h.example", "alice"))
            .unwrap();
        s.save_secret(&vault, &SecretKey::password(&b.id), &"s3cret".into(), None)
            .unwrap();

        let wrapper = LockAfterRead { vault: s.vault() };
        let res = s.export_with_report(&ExportOptions {
            secrets: Some((&wrapper, "export-pass")),
            kdf: KdfParams::weak_for_tests(),
        });
        assert!(
            matches!(res, Err(Error::VaultLocked)),
            "expected VaultLocked when vault locks mid-export, got {res:?}"
        );
    }

    #[test]
    fn import_turns_off_rdp_clipboard_images_with_warning() {
        let json = serde_json::json!({
            "format": FORMAT,
            "version": FORMAT_VERSION,
            "exported_at": 1,
            "app": "nekoterm-store test",
            "bookmarks": [{
                "id": "rdp-img-1",
                "title": "WinBox",
                "session": {
                    "type": "rdp",
                    "host": "win.example",
                    "port": 3389,
                    "username": "alice",
                    "clipboard_mode": "bidirectional",
                    "clipboard_images": true
                }
            }]
        })
        .to_string();

        let s = Store::open_in_memory().unwrap();
        let rep = s.import_json(&json, &ImportOptions::default()).unwrap();
        assert_eq!(rep.bookmarks.created, 1);
        assert!(
            rep.warnings
                .iter()
                .any(|w| w.contains("WinBox") && w.contains("image clipboard")),
            "expected warning about image clipboard sharing, got {:?}",
            rep.warnings
        );
        let got = s.get_bookmark("rdp-img-1").unwrap();
        let Session::Rdp(r) = got.session else {
            panic!("expected RDP session");
        };
        assert!(!r.clipboard_images);
    }

    #[test]
    fn scrub_bookmark_preserves_rdp_clipboard_images_for_sync() {
        let mut rdp = crate::model::RdpSession {
            host: "win.example".into(),
            clipboard_images: true,
            ..Default::default()
        };
        rdp.extra
            .insert("api_token".into(), serde_json::json!("should-be-dropped"));
        let mut b = Bookmark::new("SyncedWinBox", Session::Rdp(rdp));

        let mut warnings = Vec::new();
        scrub_bookmark(&mut b, &mut warnings);

        let Session::Rdp(r) = &b.session else {
            panic!("expected RDP session");
        };
        assert!(
            r.clipboard_images,
            "scrub_bookmark must preserve clipboard_images for cross-device sync"
        );
        assert!(
            !r.extra.contains_key("api_token"),
            "credential-looking extra keys must still be scrubbed"
        );
        assert!(
            !warnings.iter().any(|w| w.contains("image clipboard")),
            "scrub_bookmark must not warn about clipboard_images, got {warnings:?}"
        );
    }
}
