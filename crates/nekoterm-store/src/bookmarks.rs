//! Bookmark and group persistence: CRUD, tree operations, search, recents, bulk.
//!
//! Each bookmark is one row. The full typed document is the `data` JSON column
//! (the single source of truth); a few columns are denormalised from it purely
//! so that lists, trees and search never need to parse JSON.

use std::collections::{HashMap, HashSet};

use rusqlite::{params, params_from_iter, Connection, Row};

use crate::error::{Error, Result};
use crate::model::*;
use crate::store::Store;
use crate::theme::optional;
use crate::util::{fold, new_id, now_ms};

/// Summary columns, including denormalised `env_label` and `profile_id` maintained on write.
macro_rules! summary_cols {
    () => {
        "id, title, group_id, kind, host, username, tags, color, sort_order, last_used_at, use_count, env_label, profile_id"
    };
}
const SUMMARY_COLS: &str = summary_cols!();

fn split_tags(s: &str) -> Vec<String> {
    s.split('\n')
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .collect()
}

fn row_summary(r: &Row<'_>) -> rusqlite::Result<BookmarkSummary> {
    Ok(BookmarkSummary {
        id: r.get(0)?,
        title: r.get(1)?,
        group_id: r.get(2)?,
        kind: r.get(3)?,
        host: r.get(4)?,
        username: r.get(5)?,
        tags: split_tags(&r.get::<_, String>(6)?),
        color: r.get(7)?,
        sort_order: r.get(8)?,
        last_used_at: r.get(9)?,
        use_count: r.get::<_, i64>(10)? as u64,
        env_label: r
            .get::<_, Option<String>>(11)
            .unwrap_or(None)
            .filter(|s| crate::env_label::valid_ref(s)),
        profile_id: r
            .get::<_, Option<String>>(12)
            .unwrap_or(None)
            .filter(|s| crate::util::valid_id(s)),
    })
}

fn row_group(r: &Row<'_>) -> rusqlite::Result<Group> {
    let extra: String = r.get(7)?;
    Ok(Group {
        id: r.get(0)?,
        parent_id: r.get(1)?,
        name: r.get(2)?,
        color: r.get(3)?,
        sort_order: r.get(4)?,
        created_at: r.get(5)?,
        updated_at: r.get(6)?,
        extra: serde_json::from_str(&extra).unwrap_or_default(),
    })
}
macro_rules! group_cols {
    () => {
        "id, parent_id, name, color, sort_order, created_at, updated_at, extra"
    };
}

/// Reject text that would be typed into a shell or used as a directory when it holds control
/// characters: a start directory of Ctrl-U, a command and CR would run that command.
fn no_control(what: &str, v: &Option<String>) -> Result<()> {
    match v {
        Some(t) if crate::util::has_control_chars(t) => Err(Error::Invalid(format!(
            "{what} must not contain control characters (it is one line of plain text)"
        ))),
        _ => Ok(()),
    }
}

/// Checks every write goes through (create, update, import, bulk): the same rules whatever the caller.
pub(crate) fn validate(
    b: &Bookmark,
    stored_overrides: Option<&serde_json::Map<String, serde_json::Value>>,
) -> Result<()> {
    if b.id.is_empty() {
        return Err(Error::Invalid("bookmark id is empty".into()));
    }
    if b.title.trim().is_empty() {
        return Err(Error::Invalid("bookmark title is empty".into()));
    }
    match &b.session {
        Session::Local(l) => {
            no_control("the start directory", &l.start_directory)?;
            no_control("the startup input", &l.startup_input)?;
        }
        Session::Unknown(_) => {}
        Session::Telnet(t) => {
            if let Some(why) = t.problem() {
                return Err(Error::Invalid(why));
            }
        }
        Session::Serial(s) => {
            if let Some(why) = s.problem() {
                return Err(Error::Invalid(why));
            }
        }
        Session::Rdp(r) => {
            if let Some(why) = r.problem() {
                return Err(Error::Invalid(why));
            }
        }
        Session::Vnc(v) => {
            if let Some(why) = v.problem() {
                return Err(Error::Invalid(why));
            }
        }
        Session::Ssh(s) => {
            if s.host.trim().is_empty() {
                return Err(Error::Invalid("ssh bookmark needs a host".into()));
            }
            no_control("the start directory", &s.start_directory)?;
            no_control("the startup input", &s.startup_input)?;
            if let Some(why) = s.transport_options.problem() {
                return Err(Error::Invalid(why.into()));
            }
            for f in &s.forwards {
                if let Some(why) = f.problem() {
                    return Err(Error::Invalid(why.into()));
                }
            }
        }
    }
    if let Some(p) = &b.profile_id {
        if !crate::util::valid_id(p) {
            return Err(Error::Invalid("the profile id is not acceptable".into()));
        }
    }
    crate::profiles::validate_layer_against(
        crate::settings_registry::Scope::Connection,
        &b.overrides,
        stored_overrides,
    )
    .map_err(|why| Error::Invalid(format!("overrides: {why}")))?;
    // Inline jump hosts carry their secrets under their id: it must exist and be unique.
    let hops = crate::secrets::inline_hop_ids(b);
    let mut seen = HashSet::new();
    for h in &hops {
        if h.is_empty() || !seen.insert(h.as_str()) {
            return Err(Error::Invalid(
                "inline jump hosts need unique, non-empty ids".into(),
            ));
        }
    }
    Ok(())
}

pub(crate) fn group_exists(conn: &Connection, id: &str) -> Result<bool> {
    Ok(optional(
        conn.prepare_cached("SELECT 1 FROM groups WHERE id = ?1")?
            .query_row([id], |_| Ok(())),
    )?
    .is_some())
}

fn next_bookmark_order(conn: &Connection, group: Option<&str>) -> Result<i64> {
    let max: Option<i64> = conn
        .prepare_cached("SELECT MAX(sort_order) FROM bookmarks WHERE group_id IS ?1")?
        .query_row([group], |r| r.get(0))?;
    Ok(max.map(|m| m + 1).unwrap_or(0))
}

fn next_group_order(conn: &Connection, parent: Option<&str>) -> Result<i64> {
    let max: Option<i64> = conn
        .prepare_cached("SELECT MAX(sort_order) FROM groups WHERE parent_id IS ?1")?
        .query_row([parent], |r| r.get(0))?;
    Ok(max.map(|m| m + 1).unwrap_or(0))
}

fn search_text_for(b: &Bookmark) -> String {
    let title = b.title.replace('\n', " ");
    fold(&format!(
        "{}\n{}\n{}\n{}",
        title,
        b.session.host(),
        b.session.username(),
        b.tags.join("\n")
    ))
}

/// Fill what is missing and insert every bookmark of `items` after the last one of its group.
fn insert_bulk(tx: &Connection, items: &mut [Bookmark]) -> Result<()> {
    let now = now_ms();
    let mut next: HashMap<Option<String>, i64> = HashMap::new();
    for b in items {
        if b.id.is_empty() {
            b.id = new_id();
        }
        if b.created_at == 0 {
            b.created_at = now;
        }
        if b.updated_at == 0 {
            b.updated_at = now;
        }
        let n = match next.get(&b.group_id) {
            Some(n) => *n,
            None => next_bookmark_order(tx, b.group_id.as_deref())?,
        };
        b.sort_order = n;
        next.insert(b.group_id.clone(), n + 1);
        insert_raw(tx, b)?;
    }
    Ok(())
}

/// Insert a bookmark exactly as given (ids, times and order are kept). External references are
/// not checked here: `ext_secrets::check_edited_refs` is for the writes that edit them.
pub(crate) fn insert_raw(conn: &Connection, b: &Bookmark) -> Result<()> {
    validate(b, None)?;
    // Only a new row is checked: the id of a stored row never changes on update, and a row an
    // older import wrote with an unsafe id must not make a batch of other changes fail.
    if !crate::util::valid_id(&b.id) {
        return Err(Error::Invalid(
            "bookmark id has characters that are not allowed or is too long".into(),
        ));
    }
    if let Some(g) = &b.group_id {
        if !group_exists(conn, g)? {
            return Err(Error::not_found("group", g));
        }
    }
    let search = search_text_for(b);
    let env_label = b.env_label();
    let profile_id = b.profile_id.as_deref().filter(|s| crate::util::valid_id(s));
    conn.prepare_cached(
        "INSERT INTO bookmarks(id, group_id, kind, title, host, username, tags, color, sort_order,
                               created_at, updated_at, last_used_at, use_count, search_text, data,
                               env_label, profile_id)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17)",
    )?
    .execute(params![
        b.id,
        b.group_id,
        b.kind_str(),
        b.title,
        b.session.host(),
        b.session.username(),
        b.tags.join("\n"),
        b.color,
        b.sort_order,
        b.created_at,
        b.updated_at,
        b.last_used_at,
        b.use_count as i64,
        search,
        serde_json::to_string(b)?,
        env_label,
        profile_id
    ])
    .map_err(|e| match e {
        rusqlite::Error::SqliteFailure(f, _)
            if f.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            Error::AlreadyExists {
                kind: "bookmark",
                id: b.id.clone(),
            }
        }
        e => Error::Db(e),
    })?;
    Ok(())
}

/// SQL that clears a bookmark's last-used time in the column and in the stored data, with no
/// validation: forgetting history must work for a bookmark the validator would refuse.
macro_rules! clear_use {
    () => {
        "last_used_at = NULL, data = CASE WHEN json_valid(data) THEN json_remove(data, '$.last_used_at') ELSE data END"
    };
}

/// Clear a bookmark's "last used" time (column and stored data together, so they never disagree).
fn forget_use(conn: &Connection, id: &str) -> Result<()> {
    conn.prepare_cached(concat!(
        "UPDATE bookmarks SET ",
        clear_use!(),
        " WHERE id = ?1"
    ))?
    .execute([id])?;
    Ok(())
}

pub(crate) fn update_raw_with_stored(
    conn: &Connection,
    b: &Bookmark,
    stored_overrides: Option<&serde_json::Map<String, serde_json::Value>>,
) -> Result<()> {
    validate(b, stored_overrides)?;
    if let Some(g) = &b.group_id {
        if !group_exists(conn, g)? {
            return Err(Error::not_found("group", g));
        }
    }
    let search = search_text_for(b);
    let env_label = b.env_label();
    let profile_id = b.profile_id.as_deref().filter(|s| crate::util::valid_id(s));
    let n = conn
        .prepare_cached(
            "UPDATE bookmarks SET group_id=?2, kind=?3, title=?4, host=?5, username=?6, tags=?7, color=?8,
                 sort_order=?9, created_at=?10, updated_at=?11, last_used_at=?12, use_count=?13, search_text=?14, data=?15,
                 env_label=?16, profile_id=?17
             WHERE id=?1",
        )?
        .execute(params![
            b.id,
            b.group_id,
            b.kind_str(),
            b.title,
            b.session.host(),
            b.session.username(),
            b.tags.join("\n"),
            b.color,
            b.sort_order,
            b.created_at,
            b.updated_at,
            b.last_used_at,
            b.use_count as i64,
            search,
            serde_json::to_string(b)?,
            env_label,
            profile_id
        ])?;
    if n == 0 {
        return Err(Error::not_found("bookmark", &b.id));
    }
    crate::ext_secrets::drop_unreferenced_approvals(conn, b)?;
    Ok(())
}

#[allow(dead_code)]
pub(crate) fn update_raw(conn: &Connection, b: &Bookmark) -> Result<()> {
    // Overrides a newer build wrote and this one does not allow are kept as stored: only what
    // this write adds or changes is checked.
    let stored = get_raw(conn, &b.id).ok().flatten().map(|s| s.overrides);
    update_raw_with_stored(conn, b, stored.as_ref())
}

/// Of `keys`, those with a binding record (a copy this profile saved), read inside the write that
/// is about to forget the records.
fn proven_among(
    conn: &Connection,
    keys: &[crate::secrets::SecretKey],
) -> Result<Vec<crate::secrets::SecretKey>> {
    let mut out = Vec::new();
    for k in keys {
        let bound: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM secret_bindings WHERE owner = ?1 AND slot = ?2)",
            [&k.owner, &k.slot],
            |r| r.get(0),
        )?;
        if bound {
            out.push(k.clone());
        }
    }
    Ok(out)
}

pub(crate) fn get_raw(conn: &Connection, id: &str) -> Result<Option<Bookmark>> {
    let data: Option<String> = optional(
        conn.prepare_cached("SELECT data FROM bookmarks WHERE id = ?1")?
            .query_row([id], |r| r.get(0)),
    )?;
    data.map(|d| serde_json::from_str(&d).map_err(Error::from))
        .transpose()
}

/// Remove bookmarks and everything that hangs off them: vault secrets, quick
/// command scopes, connection history (foreign key cascade). OS-keychain
/// entries are outside the database: the report lists their keys.
/// Bookmarks that used a deleted one as a jump host are *not* rewritten; they are
/// reported as dangling.
pub(crate) fn delete_raw(conn: &Connection, ids: &[String]) -> Result<DeleteBookmarksReport> {
    Ok(delete_raw_with_pins(conn, ids)?.0)
}

fn delete_raw_with_pins(
    conn: &Connection,
    ids: &[String],
) -> Result<(DeleteBookmarksReport, usize)> {
    let mut report = DeleteBookmarksReport::default();
    let mut deleted_pins = 0usize;
    for id in ids {
        let Some(b) = get_raw(conn, id)? else {
            continue;
        };
        if conn
            .prepare_cached("DELETE FROM bookmarks WHERE id = ?1")?
            .execute([id])?
            > 0
        {
            conn.prepare_cached("DELETE FROM vault_secrets WHERE owner = ?1")?
                .execute([id])?;
            let keys = crate::secrets::secret_keys_for_bookmark(&b);
            for k in &keys {
                let bound: bool = conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM secret_bindings WHERE owner = ?1 AND slot = ?2)",
                    [&k.owner, &k.slot],
                    |r| r.get(0),
                )?;
                if bound {
                    report.proven_secret_keys.push(k.clone());
                }
            }
            crate::binding::forget_owner(conn, id)?;
            deleted_pins += crate::pinned_paths::delete_for_bookmark_raw(conn, id)?;
            report
                .secret_keys
                .extend(crate::secrets::secret_keys_for_bookmark(&b));
            report.deleted.push(id.clone());
        }
    }
    if !report.deleted.is_empty() {
        report.dangling = dangling_on(conn, Some(&report.deleted))?;
    }
    Ok((report, deleted_pins))
}

enum DanglingFilter<'a> {
    Only(HashSet<&'a str>),
    Missing(HashSet<String>),
}

/// Jump-chain references to missing bookmarks. With `only`, just references to
/// those ids (used right after a deletion); without, every reference to an id
/// that does not exist.
pub(crate) fn dangling_on(conn: &Connection, only: Option<&[String]>) -> Result<Vec<DanglingRef>> {
    if only.is_some_and(|ids| ids.is_empty()) {
        return Ok(Vec::new());
    }
    let filter = match only {
        Some(ids) => DanglingFilter::Only(ids.iter().map(String::as_str).collect()),
        None => {
            let mut st = conn.prepare_cached("SELECT id FROM bookmarks")?;
            let v: HashSet<String> = st
                .query_map([], |r| r.get(0))?
                .collect::<std::result::Result<_, _>>()?;
            DanglingFilter::Missing(v)
        }
    };
    let rows: Vec<String> = {
        let mut st = conn.prepare_cached(
            "SELECT data FROM bookmarks WHERE kind = 'ssh' AND instr(data, '\"jump_chain\"') > 0",
        )?;
        let v: Vec<String> = st
            .query_map([], |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        v
    };
    let mut out = Vec::new();
    for data in rows {
        let b: Bookmark = serde_json::from_str(&data)?;
        if let Session::Ssh(s) = &b.session {
            for j in &s.jump_chain {
                if let JumpHost::Bookmark { bookmark_id } = j {
                    let missing = match &filter {
                        DanglingFilter::Only(set) => set.contains(bookmark_id.as_str()),
                        DanglingFilter::Missing(set) => !set.contains(bookmark_id),
                    };
                    if missing {
                        out.push(DanglingRef {
                            bookmark_id: b.id.clone(),
                            bookmark_title: b.title.clone(),
                            missing_id: bookmark_id.clone(),
                        });
                    }
                }
            }
        }
    }
    Ok(out)
}

impl Store {
    // ---- bookmarks ---------------------------------------------------------

    /// Insert a bookmark at the end of its group. An empty id gets a fresh one;
    /// `created_at`/`updated_at` of 0 become "now"; `sort_order` is ignored.
    pub fn create_bookmark(&self, mut b: Bookmark) -> Result<Bookmark> {
        if b.id.is_empty() {
            b.id = new_id();
        }
        let now = now_ms();
        if b.created_at == 0 {
            b.created_at = now;
        }
        if b.updated_at == 0 {
            b.updated_at = now;
        }
        b.prune_external_secrets();
        crate::ext_secrets::check_edited_refs(&b, None)?;
        self.insert_last(b)
    }

    /// Insert `b` after the last bookmark of its group.
    fn insert_last(&self, mut b: Bookmark) -> Result<Bookmark> {
        self.with_tx(|tx| {
            b.sort_order = next_bookmark_order(tx, b.group_id.as_deref())?;
            insert_raw(tx, &b)?;
            Ok(())
        })?;
        self.notify_event(&crate::store::StoreEvent::Bookmarks);
        Ok(b)
    }

    /// A copy of a stored bookmark under a new id and `title`, at the end of its group and never
    /// used. Its content is taken as stored, external references included; secrets and approvals
    /// are not copied.
    pub fn duplicate_bookmark(&self, id: &str, title: &str) -> Result<Bookmark> {
        let mut b = self.get_bookmark(id)?;
        b.id = new_id();
        b.title = title.to_string();
        b.use_count = 0;
        b.last_used_at = None;
        b.created_at = now_ms();
        b.updated_at = b.created_at;
        self.insert_last(b)
    }

    pub fn get_bookmark(&self, id: &str) -> Result<Bookmark> {
        self.with_conn(|c| get_raw(c, id)?.ok_or_else(|| Error::not_found("bookmark", id)))
    }

    /// Fetch many bookmarks in a single connection lock (missing ids are simply absent).
    pub fn get_bookmarks(&self, ids: &[String]) -> Result<HashMap<String, Bookmark>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        self.with_conn(|c| {
            let mut out = HashMap::with_capacity(ids.len());
            for chunk in ids.chunks(500) {
                let placeholders = vec!["?"; chunk.len()].join(",");
                let sql = format!("SELECT id, data FROM bookmarks WHERE id IN ({placeholders})");
                let mut st = c.prepare(&sql)?;
                let rows = st
                    .query_map(params_from_iter(chunk.iter().map(String::as_str)), |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    })?;
                for row in rows {
                    let (id, data) = row?;
                    let b: Bookmark = serde_json::from_str(&data)?;
                    out.insert(id, b);
                }
            }
            Ok(out)
        })
    }

    /// Replace a bookmark's content. `created_at`, `last_used_at` and
    /// `use_count` are kept from the stored row; `updated_at` is set to now.
    ///
    /// Saved secrets stay bound to where they were given: a changed destination (host, port,
    /// user), a moved proxy, a retargeted or removed inline jump host drops the secrets that
    /// would otherwise be sent to the new place (see [`crate::secrets::unbound_secret_keys`]),
    /// in the same transaction. With the OS keychain use [`Store::update_bookmark_with_report`]
    /// and delete the returned keys.
    pub fn update_bookmark(&self, b: &Bookmark) -> Result<Bookmark> {
        Ok(self.update_bookmark_with_report(b)?.0)
    }

    /// Like [`Store::update_bookmark`], also returning the secret keys that were dropped
    /// (already deleted from the vault; pass them to `SecretStore::delete_keys` for the
    /// keychain backend).
    pub fn update_bookmark_with_report(
        &self,
        b: &Bookmark,
    ) -> Result<(Bookmark, Vec<crate::secrets::SecretKey>)> {
        let (b, dropped, _) = self.update_bookmark_with_proven(b)?;
        Ok((b, dropped))
    }

    /// [`Store::update_bookmark_with_report`], also returning which dropped keys had a binding
    /// record (see [`Store::update_bookmark_merged_proven`]).
    #[allow(clippy::type_complexity)]
    pub fn update_bookmark_with_proven(
        &self,
        b: &Bookmark,
    ) -> Result<(
        Bookmark,
        Vec<crate::secrets::SecretKey>,
        Vec<crate::secrets::SecretKey>,
    )> {
        crate::secrets::warm_resolver();
        let mut b = b.clone();
        let (dropped, proven) = self.with_tx(|tx| {
            let old = get_raw(tx, &b.id)?.ok_or_else(|| Error::not_found("bookmark", &b.id))?;
            b.created_at = old.created_at;
            b.last_used_at = old.last_used_at;
            b.use_count = old.use_count;
            b.updated_at = now_ms();
            b.prune_removed_hops(&old);
            crate::ext_secrets::check_edited_refs(&b, Some(&old))?;
            update_raw_with_stored(tx, &b, Some(&old.overrides))?;
            let dropped = crate::secrets::unbound_secret_keys(&old, &b);
            let proven = proven_among(tx, &dropped)?;
            let mut del =
                tx.prepare_cached("DELETE FROM vault_secrets WHERE owner = ?1 AND slot = ?2")?;
            for k in &dropped {
                del.execute(params![k.owner, k.slot])?;
                crate::binding::forget_binding(tx, k)?;
            }
            Ok((dropped, proven))
        })?;
        self.notify_event(&crate::store::StoreEvent::Bookmarks);
        Ok((b, dropped, proven))
    }

    /// Update a bookmark with a value worked out from the bookmark as it is stored *inside the
    /// write transaction*, so what `merge` saw is what is replaced: nothing can land between the
    /// read and the write. `merge` gets the stored bookmark and a lookup that says whether a
    /// profile exists (in the same transaction); it returns the bookmark to write, or `Err` to
    /// write nothing (a conflict to ask about). Everything else is as
    /// [`Store::update_bookmark_with_report`].
    pub fn update_bookmark_merged<E>(
        &self,
        id: &str,
        merge: impl FnOnce(&Bookmark, &dyn Fn(&str) -> bool) -> std::result::Result<Bookmark, E>,
    ) -> Result<std::result::Result<(Bookmark, Vec<crate::secrets::SecretKey>), E>> {
        Ok(self
            .update_bookmark_merged_proven(id, merge)?
            .map(|(b, dropped, _)| (b, dropped)))
    }

    /// [`Store::update_bookmark_merged`], also returning which of the dropped keys had a binding
    /// record (a copy this profile saved), read before the write forgets the records: with them
    /// [`Store::keychain_keys_of_deleted`] knows which keychain copies are this profile's to
    /// remove after a switch to the vault.
    #[allow(clippy::type_complexity)]
    pub fn update_bookmark_merged_proven<E>(
        &self,
        id: &str,
        merge: impl FnOnce(&Bookmark, &dyn Fn(&str) -> bool) -> std::result::Result<Bookmark, E>,
    ) -> Result<
        std::result::Result<
            (
                Bookmark,
                Vec<crate::secrets::SecretKey>,
                Vec<crate::secrets::SecretKey>,
            ),
            E,
        >,
    > {
        crate::secrets::warm_resolver();
        let out = self.with_tx(|tx| {
            let old = get_raw(tx, id)?.ok_or_else(|| Error::not_found("bookmark", id))?;
            // A lookup that fails counts as "exists": the choice is kept rather than lost.
            let exists = |p: &str| !matches!(crate::profiles::get_raw(tx, p), Ok(None));
            let mut b = match merge(&old, &exists) {
                Ok(b) => b,
                Err(e) => return Ok(Err(e)),
            };
            b.id = old.id.clone();
            b.created_at = old.created_at;
            b.last_used_at = old.last_used_at;
            b.use_count = old.use_count;
            b.updated_at = now_ms();
            b.prune_removed_hops(&old);
            crate::ext_secrets::check_edited_refs(&b, Some(&old))?;
            update_raw_with_stored(tx, &b, Some(&old.overrides))?;
            let dropped = crate::secrets::unbound_secret_keys(&old, &b);
            let proven = proven_among(tx, &dropped)?;
            let mut del =
                tx.prepare_cached("DELETE FROM vault_secrets WHERE owner = ?1 AND slot = ?2")?;
            for k in &dropped {
                del.execute(params![k.owner, k.slot])?;
                crate::binding::forget_binding(tx, k)?;
            }
            Ok(Ok((b, dropped, proven)))
        })?;
        if out.is_ok() {
            self.notify_event(&crate::store::StoreEvent::Bookmarks);
        }
        Ok(out)
    }

    /// Delete a bookmark. The report lists secrets to purge from a keychain and
    /// bookmarks left with a dangling jump reference.
    pub fn delete_bookmark(&self, id: &str) -> Result<DeleteBookmarksReport> {
        let (r, deleted_pins) = self.with_tx(|tx| delete_raw_with_pins(tx, &[id.to_string()]))?;
        if r.deleted.is_empty() {
            return Err(Error::not_found("bookmark", id));
        }
        self.notify_event(&crate::store::StoreEvent::Bookmarks);
        if deleted_pins > 0 {
            self.notify_event(&crate::store::StoreEvent::PinnedPathsChanged);
        }
        Ok(r)
    }

    /// Jump-chain references to bookmarks that do not exist (after deletions,
    /// partial imports or hand edits). Nothing is rewritten.
    pub fn dangling_jump_references(&self) -> Result<Vec<DanglingRef>> {
        self.with_conn(|c| dangling_on(c, None))
    }

    /// Full documents, ordered by group then sort order. Parses every JSON
    /// document; prefer [`Store::list_summaries`] for UI lists.
    pub fn list_bookmarks(&self) -> Result<Vec<Bookmark>> {
        self.with_conn(list_bookmarks_on)
    }

    pub fn list_summaries(&self) -> Result<Vec<BookmarkSummary>> {
        self.with_conn(list_summaries_on)
    }

    /// Bookmarks directly inside `group` (`None` = top level), in display order.
    pub fn bookmarks_in_group(&self, group: Option<&str>) -> Result<Vec<BookmarkSummary>> {
        self.with_conn(|c| {
            let mut st = c.prepare_cached(concat!(
                "SELECT ",
                summary_cols!(),
                " FROM bookmarks WHERE group_id IS ?1 ORDER BY sort_order, title COLLATE NOCASE"
            ))?;
            let it = st.query_map([group], row_summary)?;
            Ok(it.collect::<std::result::Result<_, _>>()?)
        })
    }

    pub fn count_bookmarks(&self) -> Result<u64> {
        self.with_conn(|c| {
            Ok(c.prepare_cached("SELECT COUNT(*) FROM bookmarks")?
                .query_row([], |r| r.get::<_, i64>(0))? as u64)
        })
    }

    fn search_with<T>(
        &self,
        cols: &str,
        query: &str,
        limit: Option<usize>,
        map_row: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<Vec<T>> {
        let terms: Vec<String> = query.split_whitespace().map(fold).collect();
        let sql = build_search_query(cols, &terms, limit);
        self.with_conn(|c| {
            if terms.len() <= 4 {
                let mut st = c.prepare_cached(&sql)?;
                run_search_stmt(&mut st, &terms, limit, map_row)
            } else {
                let mut st = c.prepare(&sql)?;
                run_search_stmt(&mut st, &terms, limit, map_row)
            }
        })
    }

    /// Case-insensitive (Unicode-aware) search over title, host, username and
    /// tags. Every whitespace-separated term must match somewhere. Results are
    /// ranked: title prefix, title substring, then the rest by recency.
    pub fn search_bookmarks(
        &self,
        query: &str,
        limit: Option<usize>,
    ) -> Result<Vec<BookmarkSummary>> {
        self.search_with(SUMMARY_COLS, query, limit, row_summary)
    }

    /// Matching bookmark IDs in the exact same order as [`Store::search_bookmarks`],
    /// without reading summary columns.
    pub fn search_bookmark_ids(&self, query: &str, limit: Option<usize>) -> Result<Vec<String>> {
        self.search_with("id", query, limit, |r| r.get(0))
    }

    /// Most recently used bookmarks (never-used ones are not listed).
    pub fn recent_bookmarks(&self, limit: usize) -> Result<Vec<BookmarkSummary>> {
        self.with_conn(|c| {
            let mut st = c.prepare_cached(concat!(
                "SELECT ",
                summary_cols!(),
                " FROM bookmarks WHERE last_used_at IS NOT NULL ORDER BY last_used_at DESC LIMIT ?1"
            ))?;
            let it = st.query_map([limit as i64], row_summary)?;
            Ok(it.collect::<std::result::Result<_, _>>()?)
        })
    }

    /// Record a connection: sets `last_used_at` to now and increments `use_count`.
    pub fn touch_bookmark(&self, id: &str) -> Result<()> {
        self.with_tx(|tx| {
            let history_on = optional(
                tx.prepare_cached("SELECT value FROM settings WHERE key = 'history_enabled'")?
                    .query_row([], |r| r.get::<_, String>(0)),
            )?
            .and_then(|v| serde_json::from_str::<bool>(&v).ok())
            .unwrap_or(true);
            let mut b = get_raw(tx, id)?.ok_or_else(|| Error::not_found("bookmark", id))?;
            // With history off nothing new becomes "recent"; the use count still counts.
            if history_on {
                b.last_used_at = Some(now_ms());
            }
            b.use_count += 1;
            // Keep `updated_at`: using a bookmark is not editing it.
            update_raw_with_stored(tx, &b, Some(&b.overrides))
        })
    }

    /// Take one bookmark out of the Recent list ("Remove" on its row). The bookmark stays, and so
    /// does its use count; it is listed again the next time it is opened. A bookmark that is not
    /// there is not an error: the row was already gone.
    pub fn forget_bookmark_use(&self, id: &str) -> Result<()> {
        self.with_tx(|tx| forget_use(tx, id))
    }

    /// Empty the bookmarks' share of the Recent list ("Clear"). No bookmark is changed otherwise.
    pub fn clear_bookmark_use(&self) -> Result<()> {
        self.with_conn(|c| {
            c.prepare_cached(concat!(
                "UPDATE bookmarks SET ",
                clear_use!(),
                " WHERE last_used_at IS NOT NULL"
            ))?
            .execute([])?;
            Ok(())
        })
    }

    /// Empty the whole Recent list.
    pub fn clear_recent_lists(&self) -> Result<()> {
        self.with_tx(|tx| {
            tx.prepare_cached("DELETE FROM history_quick_connect")?
                .execute([])?;
            tx.prepare_cached(concat!(
                "UPDATE bookmarks SET ",
                clear_use!(),
                " WHERE last_used_at IS NOT NULL"
            ))?
            .execute([])?;
            Ok(())
        })
    }

    // ---- bulk (each is a single transaction) -------------------------------

    /// All-or-nothing insert. Ids, timestamps and order are kept; missing ones
    /// are filled as in [`Store::create_bookmark`], and every bookmark goes after
    /// the last one of its group (in the given order).
    pub fn bulk_create(&self, items: Vec<Bookmark>) -> Result<Vec<Bookmark>> {
        let mut items = items;
        self.with_tx(|tx| insert_bulk(tx, &mut items))?;
        if !items.is_empty() {
            self.notify_event(&crate::store::StoreEvent::Bookmarks);
        }
        Ok(items)
    }

    /// Make a new top-level group named `name` and put `items` in it, in one transaction: if any
    /// bookmark is refused, no group is left behind either.
    pub fn bulk_create_in_new_group(
        &self,
        name: &str,
        items: Vec<Bookmark>,
    ) -> Result<(Group, Vec<Bookmark>)> {
        if name.trim().is_empty() {
            return Err(Error::Invalid("group name is empty".into()));
        }
        let mut items = items;
        let now = now_ms();
        let g = self.with_tx(|tx| {
            let g = Group {
                id: new_id(),
                name: name.to_string(),
                parent_id: None,
                color: None,
                sort_order: next_group_order(tx, None)?,
                created_at: now,
                updated_at: now,
                extra: Default::default(),
            };
            insert_group_raw(tx, &g)?;
            for b in &mut items {
                b.group_id = Some(g.id.clone());
            }
            insert_bulk(tx, &mut items)?;
            Ok(g)
        })?;
        self.notify_event(&crate::store::StoreEvent::Groups);
        if !items.is_empty() {
            self.notify_event(&crate::store::StoreEvent::Bookmarks);
        }
        Ok((g, items))
    }

    /// Ids that existed are deleted; the report says which, plus secrets to purge
    /// from a keychain and jump references left dangling.
    pub fn bulk_delete(&self, ids: &[String]) -> Result<DeleteBookmarksReport> {
        let (r, deleted_pins) = self.with_tx(|tx| delete_raw_with_pins(tx, ids))?;
        if !r.deleted.is_empty() {
            self.notify_event(&crate::store::StoreEvent::Bookmarks);
        }
        if deleted_pins > 0 {
            self.notify_event(&crate::store::StoreEvent::PinnedPathsChanged);
        }
        Ok(r)
    }

    /// Move many bookmarks into `group` (appended in the given order).
    pub fn bulk_move(&self, ids: &[String], group: Option<&str>) -> Result<()> {
        self.with_tx(|tx| {
            if let Some(g) = group {
                if !group_exists(tx, g)? {
                    return Err(Error::not_found("group", g));
                }
            }
            let first = next_bookmark_order(tx, group)?;
            for (i, id) in ids.iter().enumerate() {
                let mut b = get_raw(tx, id)?.ok_or_else(|| Error::not_found("bookmark", id))?;
                b.group_id = group.map(str::to_string);
                b.sort_order = first + i as i64;
                b.updated_at = now_ms();
                update_raw_with_stored(tx, &b, Some(&b.overrides))?;
            }
            Ok(())
        })?;
        if !ids.is_empty() {
            self.notify_event(&crate::store::StoreEvent::Bookmarks);
        }
        Ok(())
    }

    /// Apply `f` to each listed bookmark in one transaction (e.g. add a tag to many).
    pub fn bulk_update(&self, ids: &[String], f: impl FnMut(&mut Bookmark)) -> Result<()> {
        self.bulk_update_with_report(ids, f).map(|_| ())
    }

    /// Like [`Store::bulk_update`], also returning any secret keys whose destination changed and
    /// whose vault/binding rows were dropped (pass them to `SecretStore::delete_keys` for an
    /// external keychain backend).
    pub fn bulk_update_with_report(
        &self,
        ids: &[String],
        mut f: impl FnMut(&mut Bookmark),
    ) -> Result<Vec<crate::secrets::SecretKey>> {
        crate::secrets::warm_resolver();
        let dropped = self.with_tx(|tx| {
            let mut all_dropped = Vec::new();
            for id in ids {
                let old = get_raw(tx, id)?.ok_or_else(|| Error::not_found("bookmark", id))?;
                let mut b = old.clone();
                f(&mut b);
                b.id = old.id.clone();
                b.created_at = old.created_at;
                b.last_used_at = old.last_used_at;
                b.use_count = old.use_count;
                b.updated_at = now_ms();
                b.prune_removed_hops(&old);
                crate::ext_secrets::check_edited_refs(&b, Some(&old))?;
                update_raw_with_stored(tx, &b, Some(&old.overrides))?;
                let dropped = crate::secrets::unbound_secret_keys(&old, &b);
                for k in &dropped {
                    tx.prepare_cached("DELETE FROM vault_secrets WHERE owner = ?1 AND slot = ?2")?
                        .execute(params![k.owner, k.slot])?;
                    crate::binding::forget_binding(tx, k)?;
                }
                all_dropped.extend(dropped);
            }
            Ok(all_dropped)
        })?;
        if !ids.is_empty() {
            self.notify_event(&crate::store::StoreEvent::Bookmarks);
        }
        Ok(dropped)
    }

    /// Persist a new manual order for the bookmarks of one group. Ids not
    /// listed keep their relative order after the listed ones.
    pub fn reorder_bookmarks(&self, group: Option<&str>, ordered: &[String]) -> Result<()> {
        self.with_tx(|tx| {
            let mut ids: Vec<String> = ordered.to_vec();
            let existing: Vec<String> = {
                let mut st = tx.prepare_cached("SELECT id FROM bookmarks WHERE group_id IS ?1 ORDER BY sort_order, title COLLATE NOCASE")?;
                let it = st.query_map([group], |r| r.get(0))?;
                it.collect::<std::result::Result<_, _>>()?
            };
            let known: HashSet<&String> = existing.iter().collect();
            ids.retain(|i| known.contains(i));
            let listed: HashSet<String> = ids.iter().cloned().collect();
            ids.extend(existing.into_iter().filter(|i| !listed.contains(i)));
            for (i, id) in ids.iter().enumerate() {
                set_bookmark_order(tx, id, i as i64)?;
            }
            Ok(())
        })?;
        self.notify_event(&crate::store::StoreEvent::Bookmarks);
        Ok(())
    }

    // ---- groups ------------------------------------------------------------

    pub fn create_group(&self, name: &str, parent: Option<&str>) -> Result<Group> {
        if name.trim().is_empty() {
            return Err(Error::Invalid("group name is empty".into()));
        }
        let now = now_ms();
        let g = self.with_tx(|tx| {
            if let Some(p) = parent {
                if !group_exists(tx, p)? {
                    return Err(Error::not_found("group", p));
                }
            }
            let g = Group {
                id: new_id(),
                name: name.to_string(),
                parent_id: parent.map(str::to_string),
                color: None,
                sort_order: next_group_order(tx, parent)?,
                created_at: now,
                updated_at: now,
                extra: Default::default(),
            };
            insert_group_raw(tx, &g)?;
            Ok(g)
        })?;
        self.notify_event(&crate::store::StoreEvent::Groups);
        Ok(g)
    }

    pub fn get_group(&self, id: &str) -> Result<Group> {
        self.with_conn(|c| {
            optional(
                c.prepare_cached(concat!(
                    "SELECT ",
                    group_cols!(),
                    " FROM groups WHERE id = ?1"
                ))?
                .query_row([id], row_group),
            )?
            .ok_or_else(|| Error::not_found("group", id))
        })
    }

    pub fn list_groups(&self) -> Result<Vec<Group>> {
        self.with_conn(list_groups_on)
    }

    pub fn rename_group(&self, id: &str, name: &str) -> Result<()> {
        if name.trim().is_empty() {
            return Err(Error::Invalid("group name is empty".into()));
        }
        let n = self.with_conn(|c| {
            Ok(
                c.prepare_cached("UPDATE groups SET name = ?2, updated_at = ?3 WHERE id = ?1")?
                    .execute(params![id, name, now_ms()])?,
            )
        })?;
        if n == 0 {
            return Err(Error::not_found("group", id));
        }
        self.notify_event(&crate::store::StoreEvent::Groups);
        Ok(())
    }

    /// Set (`Some`) or clear (`None`) the environment label of a folder (see [`crate::env_label`]).
    /// An id that is not a well-formed label id is refused.
    pub fn set_group_env_label(&self, id: &str, label: Option<&str>) -> Result<()> {
        if label.is_some_and(|l| !crate::env_label::valid_ref(l)) {
            return Err(Error::Invalid("the environment label is not valid".into()));
        }
        self.with_tx(|tx| {
            let mut g = optional(
                tx.prepare_cached(concat!(
                    "SELECT ",
                    group_cols!(),
                    " FROM groups WHERE id = ?1"
                ))?
                .query_row([id], row_group),
            )?
            .ok_or_else(|| Error::not_found("group", id))?;
            crate::env_label::set_extra(&mut g.extra, label);
            g.updated_at = now_ms();
            update_group_raw(tx, &g)
        })?;
        self.notify_event(&crate::store::StoreEvent::Groups);
        Ok(())
    }

    /// Move a group under `new_parent` (`None` = top level) at `position`
    /// among its new siblings (`None` = last). Moving into itself or one of its
    /// descendants is [`Error::Cycle`].
    pub fn move_group(
        &self,
        id: &str,
        new_parent: Option<&str>,
        position: Option<usize>,
    ) -> Result<()> {
        self.with_tx(|tx| {
            if !group_exists(tx, id)? {
                return Err(Error::not_found("group", id));
            }
            if let Some(p) = new_parent {
                if !group_exists(tx, p)? {
                    return Err(Error::not_found("group", p));
                }
                // Walk up from the target; meeting `id` means a cycle.
                let mut cur = Some(p.to_string());
                let mut guard = 0;
                let mut parent_st =
                    tx.prepare_cached("SELECT parent_id FROM groups WHERE id = ?1")?;
                while let Some(c) = cur {
                    if c == id {
                        return Err(Error::Cycle);
                    }
                    cur = optional(parent_st.query_row([&c], |r| r.get::<_, Option<String>>(0)))?
                        .flatten();
                    guard += 1;
                    if guard > 10_000 {
                        return Err(Error::Cycle);
                    }
                }
            }
            let old_parent: Option<String> = tx
                .prepare_cached("SELECT parent_id FROM groups WHERE id = ?1")?
                .query_row([id], |r| r.get(0))?;
            let mut sibs = child_group_ids(tx, new_parent)?;
            sibs.retain(|s| s != id);
            let pos = position.unwrap_or(sibs.len()).min(sibs.len());
            sibs.insert(pos, id.to_string());
            tx.prepare_cached("UPDATE groups SET parent_id = ?2, updated_at = ?3 WHERE id = ?1")?
                .execute(params![id, new_parent, now_ms()])?;
            let mut upd = tx.prepare_cached("UPDATE groups SET sort_order = ?2 WHERE id = ?1")?;
            for (i, s) in sibs.iter().enumerate() {
                upd.execute(params![s, i as i64])?;
            }
            if old_parent.as_deref() != new_parent {
                let old = child_group_ids(tx, old_parent.as_deref())?;
                for (i, s) in old.iter().enumerate() {
                    upd.execute(params![s, i as i64])?;
                }
            }
            Ok(())
        })?;
        self.notify_event(&crate::store::StoreEvent::Groups);
        Ok(())
    }

    /// Persist a manual order for the child groups of `parent`. Unlisted
    /// children keep their relative order after the listed ones.
    pub fn reorder_groups(&self, parent: Option<&str>, ordered: &[String]) -> Result<()> {
        self.with_tx(|tx| {
            let existing = child_group_ids(tx, parent)?;
            let known: HashSet<&String> = existing.iter().collect();
            let mut ids: Vec<String> = ordered
                .iter()
                .filter(|i| known.contains(i))
                .cloned()
                .collect();
            let listed: HashSet<String> = ids.iter().cloned().collect();
            ids.extend(existing.into_iter().filter(|i| !listed.contains(i)));
            let mut upd = tx.prepare_cached("UPDATE groups SET sort_order = ?2 WHERE id = ?1")?;
            for (i, id) in ids.iter().enumerate() {
                upd.execute(params![id, i as i64])?;
            }
            Ok(())
        })?;
        self.notify_event(&crate::store::StoreEvent::Groups);
        Ok(())
    }

    /// Delete a group. See [`DeleteMode`]. With the vault backend, secrets of
    /// deleted bookmarks are removed in the same transaction; with the
    /// keychain, call `SecretStore::delete_owner` for each id in
    /// `deleted_bookmarks`.
    pub fn delete_group(&self, id: &str, mode: DeleteMode) -> Result<DeleteReport> {
        let (report, deleted_pins) = self.with_tx(|tx| {
            let g = optional(
                tx.prepare_cached(concat!("SELECT ", group_cols!(), " FROM groups WHERE id = ?1"))?
                    .query_row([id], row_group),
            )?
            .ok_or_else(|| Error::not_found("group", id))?;
            let mut report = DeleteReport::default();
            let mut deleted_pins = 0usize;
            match mode {
                DeleteMode::Reparent => {
                    let parent = g.parent_id.as_deref();
                    let g_first = next_group_order(tx, parent)?;
                    let mut upd_group = tx.prepare_cached(
                        "UPDATE groups SET parent_id = ?2, sort_order = ?3, updated_at = ?4 WHERE id = ?1",
                    )?;
                    for (i, child) in child_group_ids(tx, Some(id))?.into_iter().enumerate() {
                        upd_group.execute(params![child, parent, g_first + i as i64, now_ms()])?;
                        report.moved_groups.push(child);
                    }
                    drop(upd_group);
                    let b_first = next_bookmark_order(tx, parent)?;
                    let kids: Vec<String> = {
                        let mut st = tx.prepare_cached("SELECT id FROM bookmarks WHERE group_id = ?1 ORDER BY sort_order, title COLLATE NOCASE")?;
                        let it = st.query_map([id], |r| r.get(0))?;
                        it.collect::<std::result::Result<_, _>>()?
                    };
                    for (i, bid) in kids.into_iter().enumerate() {
                        let mut b = get_raw(tx, &bid)?.ok_or_else(|| Error::not_found("bookmark", &bid))?;
                        b.group_id = parent.map(str::to_string);
                        b.sort_order = b_first + i as i64;
                        update_raw_with_stored(tx, &b, Some(&b.overrides))?;
                        report.moved_bookmarks.push(bid);
                    }
                    tx.prepare_cached("DELETE FROM groups WHERE id = ?1")?
                        .execute([id])?;
                    report.deleted_groups.push(id.to_string());
                }
                DeleteMode::DeleteChildren => {
                    // UNION (not UNION ALL) de-duplicates, so a cycle in the data
                    // (corruption, sync, hand edit) terminates instead of growing forever.
                    let all: Vec<String> = {
                        let mut st = tx.prepare_cached(
                            "WITH RECURSIVE sub(id) AS (SELECT ?1 UNION SELECT g.id FROM groups g JOIN sub ON g.parent_id = sub.id)
                             SELECT id FROM sub",
                        )?;
                        let v: Vec<String> = st
                            .query_map([id], |r| r.get(0))?
                            .collect::<std::result::Result<_, _>>()?;
                        v
                    };
                    let mut all_ids = Vec::new();
                    {
                        let mut s2 =
                            tx.prepare_cached("SELECT id FROM bookmarks WHERE group_id = ?1")?;
                        for gid in &all {
                            let mut it = s2.query_map([gid], |r| r.get::<_, String>(0))?;
                            while let Some(bid) = it.next().transpose()? {
                                all_ids.push(bid);
                            }
                        }
                    }
                    let (r, pins) = delete_raw_with_pins(tx, &all_ids)?;
                    deleted_pins = pins;
                    report.deleted_bookmarks = r.deleted;
                    report.secret_keys = r.secret_keys;
                    report.proven_secret_keys = r.proven_secret_keys;
                    report.dangling = r.dangling;
                    // Detach first so parent/child order (or a cycle) cannot trip the foreign key.
                    let mut detach_st =
                        tx.prepare_cached("UPDATE groups SET parent_id = NULL WHERE id = ?1")?;
                    for gid in &all {
                        detach_st.execute([gid])?;
                    }
                    drop(detach_st);
                    let mut del_st = tx.prepare_cached("DELETE FROM groups WHERE id = ?1")?;
                    for gid in &all {
                        del_st.execute([gid])?;
                    }
                    report.deleted_groups = all;
                }
            }
            // Close the gap left in the old sibling list.
            let sibs = child_group_ids(tx, g.parent_id.as_deref())?;
            let mut upd = tx.prepare_cached("UPDATE groups SET sort_order = ?2 WHERE id = ?1")?;
            for (i, s) in sibs.iter().enumerate() {
                upd.execute(params![s, i as i64])?;
            }
            Ok((report, deleted_pins))
        })?;
        self.notify_event(&crate::store::StoreEvent::Groups);
        if !report.deleted_bookmarks.is_empty() || !report.moved_bookmarks.is_empty() {
            self.notify_event(&crate::store::StoreEvent::Bookmarks);
        }
        if deleted_pins > 0 {
            self.notify_event(&crate::store::StoreEvent::PinnedPathsChanged);
        }
        Ok(report)
    }

    /// How many bookmarks, folders and profiles name the environment label `id` (the question
    /// before a custom label is deleted).
    pub fn env_label_uses(&self, id: &str) -> Result<usize> {
        self.with_read_tx(|tx| {
            let bookmarks: i64 = tx
                .prepare_cached("SELECT COUNT(*) FROM bookmarks WHERE env_label = ?1")?
                .query_row([id], |r| r.get(0))?;
            let mut folders = 0usize;
            {
                let mut st = tx.prepare_cached(
                    "SELECT extra FROM groups WHERE instr(extra, '\"env_label\"') > 0",
                )?;
                let mut rows = st.query([])?;
                while let Some(r) = rows.next()? {
                    let extra: String = r.get(0)?;
                    if let Ok(m) =
                        serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&extra)
                    {
                        if crate::env_label::of_extra(&m) == Some(id) {
                            folders += 1;
                        }
                    }
                }
            }
            let mut profiles = 0usize;
            {
                let mut st = tx.prepare_cached(
                    "SELECT data FROM profiles WHERE instr(data, '\"ui.env_label\"') > 0",
                )?;
                let mut rows = st.query([])?;
                while let Some(r) = rows.next()? {
                    let data: String = r.get(0)?;
                    if let Ok(serde_json::Value::Object(m)) =
                        serde_json::from_str::<serde_json::Value>(&data)
                    {
                        if m.get(crate::env_label::PROFILE_KEY)
                            .and_then(|v| v.as_str())
                            == Some(id)
                        {
                            profiles += 1;
                        }
                    }
                }
            }
            // A global value of the profile-level key resolves for every tab, so it counts as one use.
            let global: usize = optional(
                tx.prepare_cached("SELECT value FROM settings WHERE key = ?1")?
                    .query_row([crate::env_label::PROFILE_KEY], |r| r.get::<_, String>(0)),
            )?
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .is_some_and(|v| v.as_str() == Some(id))
            .into();
            // Not counted: a bookmark's own `overrides`. `ui.env_label` is a profile-level key, so
            // the editor cannot set it on a bookmark and an import drops it from the connection layer.
            Ok(bookmarks as usize + folders + profiles + global)
        })
    }

    /// The whole hierarchy: nested groups, each with its bookmarks (summaries),
    /// plus top-level bookmarks. Two queries, no JSON parsing.
    pub fn tree(&self) -> Result<Tree> {
        let (groups, summaries) = self.with_read_tx(|tx| {
            let groups = list_groups_on(tx)?;
            let summaries = list_summaries_on(tx)?;
            Ok((groups, summaries))
        })?;
        Ok(build_tree(groups, summaries))
    }

    /// Repair the group hierarchy after corruption, a bad sync or a hand edit:
    /// groups whose parent is missing, themselves, or part of a cycle are moved
    /// to the top level (one per cycle), and bookmarks pointing at a missing
    /// group are moved to the top level. Returns what changed. A no-op on healthy data.
    pub fn repair_groups(&self) -> Result<RepairReport> {
        let report = self.with_tx(|tx| {
            let groups = {
                let mut st =
                    tx.prepare_cached(concat!("SELECT ", group_cols!(), " FROM groups"))?;
                let v: Vec<Group> = st.query_map([], row_group)?.collect::<std::result::Result<_, _>>()?;
                v
            };
            let detach = groups_to_detach(&groups);
            let mut upd = tx.prepare_cached(
                "UPDATE groups SET parent_id = NULL, updated_at = ?2 WHERE id = ?1",
            )?;
            for id in &detach {
                upd.execute(params![id, now_ms()])?;
            }
            drop(upd);
            let orphans: Vec<String> = {
                let mut st = tx.prepare_cached("SELECT id FROM bookmarks WHERE group_id IS NOT NULL AND group_id NOT IN (SELECT id FROM groups)")?;
                let v: Vec<String> = st.query_map([], |r| r.get(0))?.collect::<std::result::Result<_, _>>()?;
                v
            };
            for id in &orphans {
                if let Some(mut b) = get_raw(tx, id)? {
                    b.group_id = None;
                    update_raw_with_stored(tx, &b, Some(&b.overrides))?;
                }
            }
            Ok(RepairReport { groups_moved_to_top: detach, bookmarks_moved_to_top: orphans })
        })?;
        if !report.groups_moved_to_top.is_empty() {
            self.notify_event(&crate::store::StoreEvent::Groups);
        }
        if !report.bookmarks_moved_to_top.is_empty() {
            self.notify_event(&crate::store::StoreEvent::Bookmarks);
        }
        Ok(report)
    }
}

fn list_summaries_on(c: &Connection) -> Result<Vec<BookmarkSummary>> {
    let mut st = c.prepare_cached(concat!(
        "SELECT ",
        summary_cols!(),
        " FROM bookmarks ORDER BY group_id, sort_order, title COLLATE NOCASE"
    ))?;
    let it = st.query_map([], row_summary)?;
    Ok(it.collect::<std::result::Result<_, _>>()?)
}

pub(crate) fn list_bookmarks_on(c: &Connection) -> Result<Vec<Bookmark>> {
    let mut st = c.prepare_cached(
        "SELECT data FROM bookmarks ORDER BY group_id, sort_order, title COLLATE NOCASE",
    )?;
    let it = st.query_map([], |r| r.get::<_, String>(0))?;
    let mut out = Vec::new();
    for d in it {
        out.push(serde_json::from_str(&d?)?);
    }
    Ok(out)
}

pub(crate) fn list_groups_on(c: &Connection) -> Result<Vec<Group>> {
    let mut st = c.prepare_cached(concat!(
        "SELECT ",
        group_cols!(),
        " FROM groups ORDER BY parent_id, sort_order, name COLLATE NOCASE"
    ))?;
    let it = st.query_map([], row_group)?;
    Ok(it.collect::<std::result::Result<_, _>>()?)
}

fn build_search_query(cols: &str, terms: &[String], limit: Option<usize>) -> String {
    use std::fmt::Write;
    let mut sql = format!("SELECT {cols} FROM bookmarks");
    if !terms.is_empty() {
        sql += " WHERE ";
        for i in 1..=terms.len() {
            if i > 1 {
                sql += " AND ";
            }
            let _ = write!(sql, "instr(search_text, ?{i}) > 0");
        }
        sql += " ORDER BY CASE \
            WHEN substr(search_text, 1, length(?1)) = ?1 THEN 0 \
            WHEN instr(CASE WHEN instr(search_text, char(10)) > 0 \
                THEN substr(search_text, 1, instr(search_text, char(10)) - 1) \
                ELSE search_text END, ?1) > 0 THEN 1 \
            ELSE 2 END, last_used_at IS NULL, last_used_at DESC, title COLLATE NOCASE";
    } else {
        sql += " ORDER BY last_used_at IS NULL, last_used_at DESC, title COLLATE NOCASE";
    }
    if limit.is_some() {
        let _ = write!(sql, " LIMIT ?{}", terms.len() + 1);
    }
    sql
}

fn run_search_stmt<T>(
    st: &mut rusqlite::Statement<'_>,
    terms: &[String],
    limit: Option<usize>,
    map_row: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
) -> Result<Vec<T>> {
    let limit_i64 = limit.map(|l| i64::try_from(l).unwrap_or(i64::MAX));
    let mut args: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(terms.len() + 1);
    for t in terms {
        args.push(t);
    }
    if let Some(ref l) = limit_i64 {
        args.push(l);
    }
    let it = st.query_map(params_from_iter(args), map_row)?;
    Ok(it.collect::<std::result::Result<_, _>>()?)
}

fn set_bookmark_order(conn: &Connection, id: &str, order: i64) -> Result<()> {
    // Keep the JSON document and the column in step.
    if let Some(mut b) = get_raw(conn, id)? {
        b.sort_order = order;
        update_raw_with_stored(conn, &b, Some(&b.overrides))?;
    }
    Ok(())
}

fn child_group_ids(conn: &Connection, parent: Option<&str>) -> Result<Vec<String>> {
    let mut st = conn.prepare_cached(
        "SELECT id FROM groups WHERE parent_id IS ?1 ORDER BY sort_order, name COLLATE NOCASE",
    )?;
    let it = st.query_map([parent], |r| r.get(0))?;
    Ok(it.collect::<std::result::Result<_, _>>()?)
}

pub(crate) fn insert_group_raw(conn: &Connection, g: &Group) -> Result<()> {
    conn.prepare_cached(
        "INSERT INTO groups(id, parent_id, name, color, sort_order, created_at, updated_at, extra) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
    )?
    .execute(params![g.id, g.parent_id, g.name, g.color, g.sort_order, g.created_at, g.updated_at, serde_json::to_string(&g.extra)?])
    .map_err(|e| match e {
        rusqlite::Error::SqliteFailure(f, _) if f.code == rusqlite::ErrorCode::ConstraintViolation => {
            Error::AlreadyExists { kind: "group", id: g.id.clone() }
        }
        e => Error::Db(e),
    })?;
    Ok(())
}

pub(crate) fn update_group_raw(conn: &Connection, g: &Group) -> Result<()> {
    conn.prepare_cached(
        "UPDATE groups SET parent_id=?2, name=?3, color=?4, sort_order=?5, updated_at=?6, extra=?7 WHERE id=?1",
    )?
    .execute(params![g.id, g.parent_id, g.name, g.color, g.sort_order, g.updated_at, serde_json::to_string(&g.extra)?])?;
    Ok(())
}

pub(crate) fn get_group_raw(conn: &Connection, id: &str) -> Result<Option<Group>> {
    optional(
        conn.prepare_cached(concat!(
            "SELECT ",
            group_cols!(),
            " FROM groups WHERE id = ?1"
        ))?
        .query_row([id], row_group),
    )
}

/// Result of [`Store::repair_groups`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepairReport {
    pub groups_moved_to_top: Vec<String>,
    pub bookmarks_moved_to_top: Vec<String>,
}

/// Which groups must lose their parent link so that every group is reachable
/// from a root: groups with a missing or self parent, plus one group per cycle
/// (the first by sort order, then name, then id, so the choice is deterministic).
pub(crate) fn groups_to_detach(groups: &[Group]) -> Vec<String> {
    let ids: HashSet<&str> = groups.iter().map(|g| g.id.as_str()).collect();
    let mut detach: Vec<String> = Vec::new();
    let mut parent: HashMap<&str, Option<&str>> = HashMap::new();
    for g in groups {
        let p = g
            .parent_id
            .as_deref()
            .filter(|p| ids.contains(p) && *p != g.id);
        if p.is_none() && g.parent_id.is_some() {
            detach.push(g.id.clone());
        }
        parent.insert(g.id.as_str(), p);
    }
    // Reachability from roots.
    let mut children: HashMap<&str, Vec<&str>> = HashMap::new();
    for (c, p) in &parent {
        if let Some(p) = p {
            children.entry(p).or_default().push(c);
        }
    }
    let mut reached: HashSet<&str> = HashSet::new();
    let mut stack: Vec<&str> = parent
        .iter()
        .filter(|(_, p)| p.is_none())
        .map(|(c, _)| *c)
        .collect();
    while let Some(n) = stack.pop() {
        if reached.insert(n) {
            if let Some(k) = children.get(n) {
                stack.extend(k.iter().copied());
            }
        }
    }
    // Whatever is left lives on a cycle (or hangs below one): promote deterministically.
    let mut left: Vec<&Group> = groups
        .iter()
        .filter(|g| !reached.contains(g.id.as_str()))
        .collect();
    left.sort_by(|a, b| {
        a.sort_order
            .cmp(&b.sort_order)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.id.cmp(&b.id))
    });
    for g in left {
        if reached.contains(g.id.as_str()) {
            continue;
        }
        detach.push(g.id.clone());
        let mut stack = vec![g.id.as_str()];
        while let Some(n) = stack.pop() {
            if reached.insert(n) {
                if let Some(k) = children.get(n) {
                    stack.extend(k.iter().copied());
                }
            }
        }
    }
    detach
}

fn cmp_fold(a: &str, b: &str) -> std::cmp::Ordering {
    if a.is_ascii() && b.is_ascii() {
        a.bytes()
            .map(|c| c.to_ascii_lowercase())
            .cmp(b.bytes().map(|c| c.to_ascii_lowercase()))
    } else {
        a.to_lowercase().cmp(&b.to_lowercase())
    }
}

/// Build the nested structure. Groups that no root can reach (missing parent,
/// self parent, cycles) are promoted to the top level, so nothing disappears
/// from the UI; [`Store::repair_groups`] makes that permanent.
pub fn build_tree(groups: Vec<Group>, summaries: Vec<BookmarkSummary>) -> Tree {
    let detach: HashSet<String> = groups_to_detach(&groups).into_iter().collect();
    let ids: HashSet<String> = groups.iter().map(|g| g.id.clone()).collect();
    let mut kids: HashMap<Option<String>, Vec<Group>> = HashMap::new();
    for g in groups {
        let parent = if detach.contains(&g.id) {
            None
        } else {
            g.parent_id.as_ref().filter(|p| ids.contains(*p)).cloned()
        };
        kids.entry(parent).or_default().push(g);
    }
    let mut marks: HashMap<Option<String>, Vec<BookmarkSummary>> = HashMap::new();
    for s in summaries {
        let key = s.group_id.as_ref().filter(|g| ids.contains(*g)).cloned();
        marks.entry(key).or_default().push(s);
    }
    fn build(
        parent: Option<String>,
        kids: &mut HashMap<Option<String>, Vec<Group>>,
        marks: &mut HashMap<Option<String>, Vec<BookmarkSummary>>,
    ) -> Vec<GroupNode> {
        let mut list = kids.remove(&parent).unwrap_or_default();
        list.sort_by(|a, b| {
            a.sort_order
                .cmp(&b.sort_order)
                .then_with(|| cmp_fold(&a.name, &b.name))
        });
        list.into_iter()
            .map(|g| {
                let id = g.id.clone();
                let mut bm = marks.remove(&Some(id.clone())).unwrap_or_default();
                bm.sort_by(|a, b| {
                    a.sort_order
                        .cmp(&b.sort_order)
                        .then_with(|| cmp_fold(&a.title, &b.title))
                });
                // `kids.remove` consumes each list once, so this terminates even on odd data.
                let groups = build(Some(id), kids, marks);
                GroupNode {
                    group: g,
                    groups,
                    bookmarks: bm,
                }
            })
            .collect()
    }
    let top = build(None, &mut kids, &mut marks);
    let mut root = marks.remove(&None).unwrap_or_default();
    root.sort_by(|a, b| {
        a.sort_order
            .cmp(&b.sort_order)
            .then_with(|| cmp_fold(&a.title, &b.title))
    });
    Tree {
        groups: top,
        bookmarks: root,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st() -> Store {
        Store::open_in_memory().unwrap()
    }

    fn ssh(title: &str, host: &str, user: &str) -> Bookmark {
        Bookmark::ssh(title, host, user)
    }

    #[test]
    fn a_legacy_row_with_an_unsafe_id_does_not_abort_a_move_of_other_rows() {
        let s = st();
        let g = s.create_group("G", None).unwrap();
        let old = s.create_bookmark(ssh("old", "h1", "u")).unwrap();
        let other = s.create_bookmark(ssh("other", "h2", "u")).unwrap();
        // Only an older native import could write such an id.
        let bad = "old\u{1b}id".to_string();
        s.with_conn(|c| {
            c.execute(
                "UPDATE bookmarks SET id = ?1, data = json_set(data, '$.id', ?1) WHERE id = ?2",
                params![bad, old.id],
            )?;
            Ok(())
        })
        .unwrap();
        s.bulk_move(&[other.id.clone(), bad], Some(&g.id))
            .expect("a stored id is not checked again on update");
        assert_eq!(
            s.get_bookmark(&other.id).unwrap().group_id.as_deref(),
            Some(g.id.as_str())
        );
    }

    #[test]
    fn a_failed_bulk_create_in_a_new_group_leaves_no_group_and_no_bookmark() {
        let s = st();
        let good = ssh("good", "h1", "u");
        let mut bad = ssh("bad", "h2", "u");
        bad.title = "  ".into();
        assert!(s
            .bulk_create_in_new_group("Imported", vec![good, bad])
            .is_err());
        assert!(s.list_groups().unwrap().is_empty());
        assert!(s.list_bookmarks().unwrap().is_empty());
        let (g, made) = s
            .bulk_create_in_new_group("Imported", vec![ssh("a", "h", "u")])
            .unwrap();
        assert_eq!(made.len(), 1);
        assert_eq!(made[0].group_id.as_deref(), Some(g.id.as_str()));
    }

    #[test]
    fn update_bookmark_merged_sees_the_stored_bookmark_and_a_refusal_writes_nothing() {
        let s = st();
        let b = s
            .create_bookmark(ssh("web", "web.example.com", "deploy"))
            .unwrap();
        let g = s.create_group("prod", None).unwrap();
        let mut moved = b.clone();
        moved.group_id = Some(g.id.clone());
        s.update_bookmark(&moved).unwrap();
        // The merge closure is handed the bookmark as stored now (moved), and builds from it.
        let out = s
            .update_bookmark_merged::<String>(&b.id, |old, _exists| {
                assert_eq!(old.group_id.as_deref(), Some(g.id.as_str()));
                let mut n = old.clone();
                n.title = "renamed".into();
                Ok(n)
            })
            .unwrap();
        let (saved, _) = out.unwrap();
        assert_eq!(saved.title, "renamed");
        let got = s.get_bookmark(&b.id).unwrap();
        assert_eq!(
            (got.title.as_str(), got.group_id.as_deref()),
            ("renamed", Some(g.id.as_str()))
        );
        // A refusal from the closure writes nothing and comes back as it was.
        let before = s.get_bookmark(&b.id).unwrap();
        let out = s
            .update_bookmark_merged(&b.id, |_old, _| Err::<Bookmark, _>("conflict".to_string()))
            .unwrap();
        assert_eq!(out.unwrap_err(), "conflict");
        assert_eq!(s.get_bookmark(&b.id).unwrap(), before);
        // A bookmark that is gone is the store's own error.
        assert!(matches!(
            s.update_bookmark_merged::<String>("nope", |o, _| Ok(o.clone())),
            Err(Error::NotFound { .. })
        ));
    }

    #[test]
    fn update_bookmark_merged_tells_whether_a_profile_exists_in_the_same_transaction() {
        let s = st();
        let b = s
            .create_bookmark(ssh("web", "web.example.com", "deploy"))
            .unwrap();
        let p = s
            .create_profile("work", crate::profiles::Values::default())
            .unwrap();
        let out = s
            .update_bookmark_merged::<String>(&b.id, |old, exists| {
                assert!(exists(&p.id));
                assert!(!exists("missing"));
                Ok(old.clone())
            })
            .unwrap();
        assert!(out.is_ok());
    }

    #[test]
    fn crud_round_trip() {
        let s = st();
        let mut b = ssh("Prod web", "web1.example.com", "deploy");
        b.tags = vec!["prod".into(), "web".into()];
        b.description = "primary".into();
        b.color = Some("#ff0000".into());
        if let Session::Ssh(x) = &mut b.session {
            x.port = 2222;
            x.env.insert("LANG".into(), "C".into());
        }
        let created = s.create_bookmark(b.clone()).unwrap();
        let got = s.get_bookmark(&created.id).unwrap();
        assert_eq!(got, created);
        assert_eq!(got.session.host(), "web1.example.com");

        let mut edited = got.clone();
        edited.title = "Prod web 1".into();
        edited.tags.push("eu".into());
        std::thread::sleep(std::time::Duration::from_millis(2));
        let saved = s.update_bookmark(&edited).unwrap();
        assert!(saved.updated_at > got.updated_at);
        assert_eq!(s.get_bookmark(&got.id).unwrap().title, "Prod web 1");

        s.delete_bookmark(&got.id).unwrap();
        assert!(matches!(
            s.get_bookmark(&got.id),
            Err(Error::NotFound { .. })
        ));
        assert!(matches!(
            s.delete_bookmark(&got.id),
            Err(Error::NotFound { .. })
        ));
        assert!(matches!(
            s.update_bookmark(&got),
            Err(Error::NotFound { .. })
        ));
    }

    #[test]
    fn validation_and_duplicates() {
        let s = st();
        assert!(matches!(
            s.create_bookmark(ssh("", "h", "u")),
            Err(Error::Invalid(_))
        ));
        assert!(matches!(
            s.create_bookmark(ssh("t", " ", "u")),
            Err(Error::Invalid(_))
        ));
        let mut b = ssh("t", "h", "u");
        b.group_id = Some("nope".into());
        assert!(matches!(
            s.create_bookmark(b),
            Err(Error::NotFound { kind: "group", .. })
        ));
        let ok = s.create_bookmark(ssh("t", "h", "u")).unwrap();
        assert!(matches!(
            s.create_bookmark(ok),
            Err(Error::AlreadyExists { .. })
        ));
    }

    #[test]
    fn unknown_fields_survive_the_database() {
        let s = st();
        let b: Bookmark = serde_json::from_value(serde_json::json!({
            "id": "x1", "title": "t", "future": {"k": [1, 2, 3]},
            "session": {"type": "ssh", "host": "h", "future_ssh": "yes"}
        }))
        .unwrap();
        s.create_bookmark(b).unwrap();
        let back = s.get_bookmark("x1").unwrap();
        assert_eq!(back.extra["future"], serde_json::json!({"k": [1, 2, 3]}));
        match back.session {
            Session::Ssh(x) => assert_eq!(x.extra["future_ssh"], serde_json::json!("yes")),
            _ => panic!(),
        }
        // Update through the typed API keeps them too.
        let mut again = s.get_bookmark("x1").unwrap();
        again.title = "renamed".into();
        s.update_bookmark(&again).unwrap();
        assert_eq!(
            s.get_bookmark("x1").unwrap().extra["future"],
            serde_json::json!({"k": [1, 2, 3]})
        );
        // An unknown session type is stored and searchable by title.
        let u: Bookmark = serde_json::from_value(serde_json::json!({
            "id": "u1", "title": "from the future", "session": {"type": "hologram", "host": "h", "beam": 7}
        }))
        .unwrap();
        s.create_bookmark(u).unwrap();
        assert_eq!(s.get_bookmark("u1").unwrap().session.kind_str(), "hologram");
        assert_eq!(s.search_bookmarks("future", None).unwrap().len(), 1);
    }

    #[test]
    fn search_is_case_insensitive_unicode_and_multi_term() {
        let s = st();
        let mut a = ssh("Straße Server", "BERLIN.example.com", "Admin");
        a.tags = vec!["Prod".into()];
        s.create_bookmark(a).unwrap();
        s.create_bookmark(ssh("db", "db.internal", "postgres"))
            .unwrap();
        s.create_bookmark(ssh("ÉCOLE", "ecole.fr", "prof")).unwrap();
        assert_eq!(s.search_bookmarks("berlin", None).unwrap().len(), 1);
        assert_eq!(s.search_bookmarks("ADMIN", None).unwrap().len(), 1);
        assert_eq!(s.search_bookmarks("prod", None).unwrap().len(), 1);
        assert_eq!(s.search_bookmarks("école", None).unwrap().len(), 1);
        assert_eq!(s.search_bookmarks("straße berlin", None).unwrap().len(), 1);
        assert_eq!(
            s.search_bookmarks("straße postgres", None).unwrap().len(),
            0
        );
        assert_eq!(s.search_bookmarks("", None).unwrap().len(), 3);
        // LIKE wildcards are plain text.
        assert_eq!(s.search_bookmarks("%", None).unwrap().len(), 0);
        assert_eq!(s.search_bookmarks("_", None).unwrap().len(), 0);
        assert_eq!(s.search_bookmarks("", Some(2)).unwrap().len(), 2);
    }

    #[test]
    fn search_ranks_title_prefix_first() {
        let s = st();
        s.create_bookmark(ssh("zeta", "alpha.host", "u")).unwrap();
        s.create_bookmark(ssh("my alpha", "h2", "u")).unwrap();
        s.create_bookmark(ssh("alpha one", "h3", "u")).unwrap();
        let r = s.search_bookmarks("alpha", None).unwrap();
        assert_eq!(
            r.iter().map(|b| b.title.as_str()).collect::<Vec<_>>(),
            vec!["alpha one", "my alpha", "zeta"]
        );
    }

    #[test]
    fn search_follows_updates() {
        let s = st();
        let b = s.create_bookmark(ssh("old", "h", "u")).unwrap();
        let mut e = b.clone();
        e.title = "brand new".into();
        s.update_bookmark(&e).unwrap();
        assert!(s.search_bookmarks("old", None).unwrap().is_empty());
        assert_eq!(s.search_bookmarks("brand", None).unwrap().len(), 1);
    }

    #[test]
    fn forgetting_bookmark_use_leaves_the_bookmark() {
        let s = st();
        let a = s.create_bookmark(ssh("a", "h", "u")).unwrap();
        let b = s.create_bookmark(ssh("b", "h", "u")).unwrap();
        s.touch_bookmark(&a.id).unwrap();
        s.touch_bookmark(&b.id).unwrap();
        s.forget_bookmark_use(&a.id).unwrap();
        let r = s.recent_bookmarks(10).unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].id, b.id);
        let kept = s.get_bookmark(&a.id).unwrap();
        assert_eq!((kept.last_used_at, kept.use_count), (None, 1));
        s.forget_bookmark_use("no-such-id").unwrap();
        s.clear_bookmark_use().unwrap();
        assert!(s.recent_bookmarks(10).unwrap().is_empty());
        assert_eq!(s.tree().unwrap().bookmarks.len(), 2, "nothing was deleted");
        s.touch_bookmark(&a.id).unwrap();
        assert_eq!(
            s.recent_bookmarks(10).unwrap().len(),
            1,
            "listed again once opened"
        );
    }

    /// A bookmark the validator refuses (an empty title, as an odd import can leave it).
    fn make_invalid(s: &Store, id: &str) {
        s.with_conn(|c| {
            c.execute(
                "UPDATE bookmarks SET title = '', data = json_set(data, '$.title', '') WHERE id = ?1",
                [id],
            )?;
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn forgetting_the_use_of_a_bookmark_that_fails_validation_still_works() {
        let s = st();
        let a = s.create_bookmark(ssh("a", "h", "u")).unwrap();
        s.touch_bookmark(&a.id).unwrap();
        make_invalid(&s, &a.id);
        s.forget_bookmark_use(&a.id).unwrap();
        assert!(s.recent_bookmarks(10).unwrap().is_empty());
        // The stored data agrees with the column.
        let data: String = s
            .with_conn(|c| {
                Ok(
                    c.query_row("SELECT data FROM bookmarks WHERE id = ?1", [&a.id], |r| {
                        r.get(0)
                    })?,
                )
            })
            .unwrap();
        assert!(!data.contains("last_used_at\":1"), "{data}");
        let v: serde_json::Value = serde_json::from_str(&data).unwrap();
        assert!(v.get("last_used_at").is_none_or(|x| x.is_null()));
    }

    #[test]
    fn clearing_the_recent_lists_is_all_or_nothing_and_ignores_validation() {
        let s = st();
        let a = s.create_bookmark(ssh("a", "h", "u")).unwrap();
        let b = s.create_bookmark(ssh("b", "h2", "u")).unwrap();
        s.touch_bookmark(&a.id).unwrap();
        s.touch_bookmark(&b.id).unwrap();
        s.record_quick_connect("alice@host").unwrap();
        make_invalid(&s, &a.id);
        s.clear_recent_lists().unwrap();
        assert!(s.recent_bookmarks(10).unwrap().is_empty());
        assert!(s.recent_quick_connects(10).unwrap().is_empty());
        assert_eq!(s.tree().unwrap().bookmarks.len(), 2, "nothing was deleted");
    }

    #[test]
    fn with_history_off_opening_a_bookmark_is_not_recorded_as_recent() {
        let s = st();
        let a = s.create_bookmark(ssh("a", "h", "u")).unwrap();
        s.update_settings(|c| c.history_enabled = false).unwrap();
        s.touch_bookmark(&a.id).unwrap();
        assert!(s.recent_bookmarks(10).unwrap().is_empty());
        assert_eq!(s.get_bookmark(&a.id).unwrap().last_used_at, None);
        s.update_settings(|c| c.history_enabled = true).unwrap();
        s.touch_bookmark(&a.id).unwrap();
        assert_eq!(s.recent_bookmarks(10).unwrap().len(), 1);
    }
    #[test]
    fn recent_and_touch() {
        let s = st();
        let a = s.create_bookmark(ssh("a", "h", "u")).unwrap();
        let b = s.create_bookmark(ssh("b", "h", "u")).unwrap();
        s.create_bookmark(ssh("never", "h", "u")).unwrap();
        assert!(s.recent_bookmarks(10).unwrap().is_empty());
        s.touch_bookmark(&a.id).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(3));
        s.touch_bookmark(&b.id).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(3));
        s.touch_bookmark(&a.id).unwrap();
        let r = s.recent_bookmarks(10).unwrap();
        assert_eq!(
            r.iter().map(|x| x.title.as_str()).collect::<Vec<_>>(),
            vec!["a", "b"]
        );
        assert_eq!(r[0].use_count, 2);
        assert_eq!(s.recent_bookmarks(1).unwrap().len(), 1);
        assert_eq!(s.get_bookmark(&a.id).unwrap().use_count, 2);
        // Editing keeps usage stats.
        let mut e = s.get_bookmark(&a.id).unwrap();
        e.use_count = 0;
        e.last_used_at = None;
        s.update_bookmark(&e).unwrap();
        assert_eq!(s.get_bookmark(&a.id).unwrap().use_count, 2);
    }

    #[test]
    fn groups_create_rename_nest() {
        let s = st();
        let work = s.create_group("Work", None).unwrap();
        let prod = s.create_group("Prod", Some(&work.id)).unwrap();
        s.rename_group(&prod.id, "Production").unwrap();
        assert_eq!(s.get_group(&prod.id).unwrap().name, "Production");
        assert_eq!(
            s.get_group(&prod.id).unwrap().parent_id.as_deref(),
            Some(work.id.as_str())
        );
        assert!(matches!(
            s.create_group("x", Some("missing")),
            Err(Error::NotFound { .. })
        ));
        assert!(matches!(s.create_group("  ", None), Err(Error::Invalid(_))));
        assert!(matches!(
            s.rename_group("missing", "x"),
            Err(Error::NotFound { .. })
        ));
    }

    #[test]
    fn move_group_and_cycle_detection() {
        let s = st();
        let a = s.create_group("a", None).unwrap();
        let b = s.create_group("b", Some(&a.id)).unwrap();
        let c = s.create_group("c", Some(&b.id)).unwrap();
        assert!(matches!(
            s.move_group(&a.id, Some(&c.id), None),
            Err(Error::Cycle)
        ));
        assert!(matches!(
            s.move_group(&a.id, Some(&a.id), None),
            Err(Error::Cycle)
        ));
        s.move_group(&c.id, Some(&a.id), Some(0)).unwrap();
        let t = s.tree().unwrap();
        let a_node = &t.groups[0];
        assert_eq!(
            a_node
                .groups
                .iter()
                .map(|g| g.group.name.as_str())
                .collect::<Vec<_>>(),
            vec!["c", "b"]
        );
        s.move_group(&b.id, None, Some(0)).unwrap();
        let t = s.tree().unwrap();
        assert_eq!(
            t.groups
                .iter()
                .map(|g| g.group.name.as_str())
                .collect::<Vec<_>>(),
            vec!["b", "a"]
        );
        assert!(matches!(
            s.move_group("missing", None, None),
            Err(Error::NotFound { .. })
        ));
    }

    #[test]
    fn reorder_groups_and_bookmarks() {
        let s = st();
        let g1 = s.create_group("one", None).unwrap();
        let g2 = s.create_group("two", None).unwrap();
        let g3 = s.create_group("three", None).unwrap();
        s.reorder_groups(None, &[g3.id.clone(), g1.id.clone()])
            .unwrap();
        let names: Vec<_> = s
            .tree()
            .unwrap()
            .groups
            .iter()
            .map(|g| g.group.name.clone())
            .collect();
        assert_eq!(names, vec!["three", "one", "two"]);
        let _ = g2;
        let a = s.create_bookmark(ssh("a", "h", "u")).unwrap();
        let b = s.create_bookmark(ssh("b", "h", "u")).unwrap();
        let c = s.create_bookmark(ssh("c", "h", "u")).unwrap();
        s.reorder_bookmarks(None, &[c.id.clone(), a.id.clone(), b.id.clone()])
            .unwrap();
        let titles: Vec<_> = s
            .bookmarks_in_group(None)
            .unwrap()
            .into_iter()
            .map(|b| b.title)
            .collect();
        assert_eq!(titles, vec!["c", "a", "b"]);
        // JSON document agrees with the column.
        assert_eq!(s.get_bookmark(&c.id).unwrap().sort_order, 0);
    }

    fn populated() -> (Store, Group, Group, Vec<Bookmark>) {
        let s = st();
        let top = s.create_group("top", None).unwrap();
        let sub = s.create_group("sub", Some(&top.id)).unwrap();
        let mut items = Vec::new();
        for (t, g) in [
            ("in-top", Some(&top)),
            ("in-sub", Some(&sub)),
            ("loose", None),
        ] {
            let mut b = ssh(t, "h", "u");
            b.group_id = g.map(|g| g.id.clone());
            items.push(s.create_bookmark(b).unwrap());
        }
        (s, top, sub, items)
    }

    #[test]
    fn delete_group_reparent() {
        let (s, top, sub, items) = populated();
        let r = s.delete_group(&top.id, DeleteMode::Reparent).unwrap();
        assert_eq!(r.deleted_groups, vec![top.id.clone()]);
        assert_eq!(r.moved_groups, vec![sub.id.clone()]);
        assert_eq!(r.moved_bookmarks, vec![items[0].id.clone()]);
        let t = s.tree().unwrap();
        assert_eq!(t.groups.len(), 1);
        assert_eq!(t.groups[0].group.id, sub.id);
        assert_eq!(t.groups[0].bookmarks[0].title, "in-sub");
        let root: Vec<_> = t.bookmarks.iter().map(|b| b.title.as_str()).collect();
        assert!(root.contains(&"in-top") && root.contains(&"loose"));
        assert_eq!(s.count_bookmarks().unwrap(), 3);
        assert_eq!(s.get_bookmark(&items[0].id).unwrap().group_id, None);
    }

    #[test]
    fn delete_group_with_children() {
        let (s, top, sub, items) = populated();
        let r = s.delete_group(&top.id, DeleteMode::DeleteChildren).unwrap();
        assert_eq!(r.deleted_groups.len(), 2);
        assert!(r.deleted_groups.contains(&sub.id));
        assert_eq!(r.deleted_bookmarks.len(), 2);
        assert_eq!(s.count_bookmarks().unwrap(), 1);
        assert!(s.get_bookmark(&items[2].id).is_ok());
        assert!(s.list_groups().unwrap().is_empty());
    }

    #[test]
    fn delete_removes_vault_secrets_and_scopes() {
        use crate::secrets::{SecretKey, SecretStore};
        let (s, top, _sub, items) = populated();
        let v = s
            .vault()
            .with_params(crate::crypto::KdfParams::weak_for_tests());
        v.init("m").unwrap();
        v.set(&SecretKey::password(&items[1].id), &"pw".into())
            .unwrap();
        v.set(&SecretKey::password(&items[2].id), &"keep".into())
            .unwrap();
        s.delete_group(&top.id, DeleteMode::DeleteChildren).unwrap();
        assert!(v.get(&SecretKey::password(&items[1].id)).unwrap().is_none());
        assert!(v.get(&SecretKey::password(&items[2].id)).unwrap().is_some());
        s.delete_bookmark(&items[2].id).unwrap();
        assert!(v.list_keys().unwrap().is_empty());
    }

    #[test]
    fn bulk_operations_are_atomic() {
        let s = st();
        let ok = ssh("a", "h", "u");
        let bad = ssh("", "h", "u");
        assert!(s.bulk_create(vec![ok.clone(), bad]).is_err());
        assert_eq!(
            s.count_bookmarks().unwrap(),
            0,
            "failed bulk insert must roll back"
        );
        let made = s
            .bulk_create((0..50).map(|i| ssh(&format!("b{i}"), "h", "u")).collect())
            .unwrap();
        assert_eq!(s.count_bookmarks().unwrap(), 50);
        let orders: Vec<i64> = made.iter().map(|b| b.sort_order).collect();
        assert!(orders.windows(2).all(|w| w[0] < w[1]));

        let g = s.create_group("g", None).unwrap();
        let ids: Vec<String> = made.iter().take(10).map(|b| b.id.clone()).collect();
        s.bulk_move(&ids, Some(&g.id)).unwrap();
        assert_eq!(s.bookmarks_in_group(Some(&g.id)).unwrap().len(), 10);
        let mut with_missing = ids.clone();
        with_missing.push("missing".into());
        assert!(s.bulk_move(&with_missing, None).is_err());
        assert_eq!(
            s.bookmarks_in_group(Some(&g.id)).unwrap().len(),
            10,
            "bulk_move rolled back"
        );

        s.bulk_update(&ids, |b| b.tags.push("batch".into()))
            .unwrap();
        assert_eq!(s.search_bookmarks("batch", None).unwrap().len(), 10);

        let gone = s
            .bulk_delete(&[ids[0].clone(), ids[1].clone(), "nope".into()])
            .unwrap();
        assert_eq!(gone.deleted.len(), 2);
        assert_eq!(s.count_bookmarks().unwrap(), 48);
    }

    #[test]
    fn tree_promotes_orphans() {
        let g = |id: &str, parent: Option<&str>| Group {
            id: id.into(),
            name: id.into(),
            parent_id: parent.map(str::to_string),
            color: None,
            sort_order: 0,
            created_at: 0,
            updated_at: 0,
            extra: Default::default(),
        };
        let t = build_tree(vec![g("a", Some("gone")), g("b", Some("b"))], vec![]);
        assert_eq!(t.groups.len(), 2);
    }

    #[test]
    fn data_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let id;
        {
            let s = Store::open_in_dir(dir.path()).unwrap();
            let g = s.create_group("g", None).unwrap();
            let mut b = ssh("t", "h", "u");
            b.group_id = Some(g.id);
            id = s.create_bookmark(b).unwrap().id;
        }
        let s = Store::open_in_dir(dir.path()).unwrap();
        assert!(s.get_bookmark(&id).unwrap().group_id.is_some());
        assert_eq!(s.tree().unwrap().groups[0].bookmarks.len(), 1);
    }

    #[test]
    fn concurrent_writers_do_not_corrupt() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open_in_dir(dir.path()).unwrap();
        let hs: Vec<_> = (0..4)
            .map(|t| {
                let s = s.clone();
                std::thread::spawn(move || {
                    for i in 0..25 {
                        s.create_bookmark(Bookmark::ssh(format!("t{t}-{i}"), "h", "u"))
                            .unwrap();
                    }
                })
            })
            .collect();
        for h in hs {
            h.join().unwrap();
        }
        assert_eq!(s.count_bookmarks().unwrap(), 100);
    }

    #[test]
    fn search_bookmark_ids_matches_search_bookmarks_across_variants() {
        let s = st();
        let mut b1 = ssh("Alpha One", "box1.example", "alice");
        b1.tags = vec!["prod".into()];
        let b1 = s.create_bookmark(b1).unwrap();

        let mut b2 = ssh("My Alpha", "box2.example", "bob");
        b2.tags = vec!["prod".into()];
        let b2 = s.create_bookmark(b2).unwrap();

        let mut b3 = ssh("Zeta", "alpha.internal", "alice");
        b3.tags = vec!["staging".into()];
        let b3 = s.create_bookmark(b3).unwrap();

        let mut b4 = ssh("Straße Server", "berlin.example", "admin");
        b4.tags = vec!["prod".into()];
        let b4 = s.create_bookmark(b4).unwrap();

        let b5 = s.create_bookmark(ssh("ÉCOLE", "ecole.fr", "prof")).unwrap();

        // Raw row without `\n` in search_text to verify safe title-range fallback.
        s.with_conn(|c| {
            c.execute(
                "INSERT INTO bookmarks(id, kind, title, host, username, tags, sort_order, created_at, updated_at, use_count, search_text, data)
                 VALUES ('raw-no-nl', 'ssh', 'Raw Alpha', 'h', 'u', '', 0, 1, 1, 0, 'raw alpha', '{\"id\":\"raw-no-nl\",\"title\":\"Raw Alpha\",\"session\":{\"type\":\"ssh\",\"host\":\"h\"}}')",
                [],
            )?;
            Ok(())
        })
        .unwrap();

        // Give distinct recency timestamps for tie-breaking.
        s.touch_bookmark(&b3.id).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(3));
        s.touch_bookmark(&b2.id).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(3));
        s.touch_bookmark(&b4.id).unwrap();
        let _ = (b1, b5);

        for query in [
            "",
            "   ",
            "alpha",
            "ALPHA",
            "prod",
            "alice",
            "straße",
            "STRASSE",
            "école",
            "straße berlin",
            "raw",
            "nonexistent",
        ] {
            for limit in [None, Some(0), Some(1), Some(2), Some(3), Some(10)] {
                let full: Vec<String> = s
                    .search_bookmarks(query, limit)
                    .unwrap()
                    .into_iter()
                    .map(|b| b.id)
                    .collect();
                let ids = s.search_bookmark_ids(query, limit).unwrap();
                assert_eq!(ids, full, "query={query:?} limit={limit:?}");
            }
        }
    }

    #[test]
    fn summary_columns_and_overrides_stay_synced_on_updates() {
        let s = st();
        let g1 = s.create_group("G1", None).unwrap();
        let p1 = s.create_profile("P1", Default::default()).unwrap();

        let mut b = ssh("srv", "h", "u");
        b.group_id = Some(g1.id.clone());
        b.profile_id = Some(p1.id.clone());
        b.set_env_label(Some("production"));
        b.overrides
            .insert("font_size".into(), serde_json::json!(18));
        let b = s.create_bookmark(b).unwrap();

        // Plant an out-of-scope override as a newer build might have written.
        s.with_conn(|c| {
            let data: String =
                c.query_row("SELECT data FROM bookmarks WHERE id = ?1", [&b.id], |r| {
                    r.get(0)
                })?;
            let mut v: serde_json::Value = serde_json::from_str(&data)?;
            v["overrides"]["cursor_style"] = serde_json::json!("beam");
            c.execute(
                "UPDATE bookmarks SET data = ?2 WHERE id = ?1",
                params![b.id, v.to_string()],
            )?;
            Ok(())
        })
        .unwrap();

        // touch_bookmark, bulk_move, bulk_update, reorder_bookmarks, delete_group(Reparent)
        // must all preserve the stored out-of-scope override and keep env_label/profile_id synced.
        s.touch_bookmark(&b.id).unwrap();
        s.bulk_move(std::slice::from_ref(&b.id), None).unwrap();
        s.bulk_update(std::slice::from_ref(&b.id), |bm| {
            bm.set_env_label(Some("staging"));
        })
        .unwrap();
        s.reorder_bookmarks(None, std::slice::from_ref(&b.id))
            .unwrap();

        let sum = s
            .list_summaries()
            .unwrap()
            .into_iter()
            .find(|x| x.id == b.id)
            .unwrap();
        assert_eq!(sum.env_label.as_deref(), Some("staging"));
        assert_eq!(sum.profile_id.as_deref(), Some(p1.id.as_str()));
        assert_eq!(s.env_label_uses("staging").unwrap(), 1);
        assert_eq!(s.env_label_uses("production").unwrap(), 0);

        let full = s.get_bookmark(&b.id).unwrap();
        assert_eq!(
            full.overrides.get("cursor_style"),
            Some(&serde_json::json!("beam"))
        );

        // Deleting profile clears profile_id column and summary too.
        s.delete_profile(&p1.id).unwrap();
        let sum2 = s
            .list_summaries()
            .unwrap()
            .into_iter()
            .find(|x| x.id == b.id)
            .unwrap();
        assert_eq!(sum2.profile_id, None);
    }

    #[test]
    fn cmp_fold_matches_to_lowercase_for_ascii_and_unicode() {
        for (a, b) in [
            ("Alpha", "beta"),
            ("beta", "Alpha"),
            ("same", "SAME"),
            ("Ärger", "ärger"),
            ("École", "delta"),
        ] {
            assert_eq!(
                cmp_fold(a, b),
                a.to_lowercase().cmp(&b.to_lowercase()),
                "{a:?} vs {b:?}"
            );
        }
    }

    #[test]
    fn multiline_titles_keep_exact_rank_and_id_parity() {
        let s = st();
        let prod_alpha = s.create_bookmark(ssh("Prod\nAlpha", "h1", "u1")).unwrap();
        let leading_nl = s.create_bookmark(ssh("\nAlpha", "h2", "u2")).unwrap();
        let host_only = s
            .create_bookmark(ssh("Zeta", "alpha.example", "u3"))
            .unwrap();

        // "prod" is a title prefix on "Prod\nAlpha" -> rank 0.
        assert_eq!(
            s.search_bookmark_ids("prod", None).unwrap(),
            vec![prod_alpha.id.clone()]
        );
        assert_eq!(
            s.search_bookmarks("prod", None)
                .unwrap()
                .into_iter()
                .map(|b| b.id)
                .collect::<Vec<_>>(),
            vec![prod_alpha.id.clone()]
        );

        // "alpha": both "Prod\nAlpha" and "\nAlpha" are title substrings (rank 1),
        // NOT rank 0 for "\nAlpha" and NOT demoted to rank 2 for "Prod\nAlpha",
        // beating host-only "Zeta" (rank 2).
        let by_summary: Vec<String> = s
            .search_bookmarks("alpha", None)
            .unwrap()
            .into_iter()
            .map(|b| b.id)
            .collect();
        let by_id = s.search_bookmark_ids("alpha", None).unwrap();
        assert_eq!(by_id, by_summary);
        assert_eq!(by_id.len(), 3);
        assert_eq!(by_id[2], host_only.id);

        // Make "\nAlpha" more recent than "Prod\nAlpha" and verify it ties inside rank 1
        // (and does not become rank 0).
        let alpha_prefix = s.create_bookmark(ssh("Alpha Top", "h4", "u4")).unwrap();
        s.touch_bookmark(&leading_nl.id).unwrap();
        let by_summary2: Vec<String> = s
            .search_bookmarks("alpha", None)
            .unwrap()
            .into_iter()
            .map(|b| b.id)
            .collect();
        let by_id2 = s.search_bookmark_ids("alpha", None).unwrap();
        assert_eq!(by_id2, by_summary2);
        assert_eq!(by_id2[0], alpha_prefix.id);
        assert_eq!(by_id2[1], leading_nl.id);
        assert_eq!(by_id2[2], prod_alpha.id);
        assert_eq!(by_id2[3], host_only.id);

        // >4 search terms exercises the non-cached prepare() path cleanly.
        let mut many = ssh("Prod\nAlpha Five", "host.prod.internal", "deploy");
        many.tags = vec!["tag1".into(), "tag2".into()];
        let many = s.create_bookmark(many).unwrap();
        assert_eq!(
            s.search_bookmark_ids("prod alpha host deploy tag1 tag2", None)
                .unwrap(),
            vec![many.id.clone()]
        );
        assert_eq!(
            s.search_bookmarks("prod alpha host deploy tag1 tag2", None)
                .unwrap()
                .into_iter()
                .map(|b| b.id)
                .collect::<Vec<_>>(),
            vec![many.id]
        );
    }

    #[test]
    fn batch_get_bookmarks_returns_present_subset() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open_in_dir(dir.path()).unwrap();
        assert!(s.get_bookmarks(&[]).unwrap().is_empty());

        let b1 = s.create_bookmark(ssh("one", "h1", "u1")).unwrap();
        let b2 = s.create_bookmark(ssh("two", "h2", "u2")).unwrap();
        let _b3 = s.create_bookmark(ssh("three", "h3", "u3")).unwrap();

        let got = s
            .get_bookmarks(&[b1.id.clone(), "missing".into(), b2.id.clone()])
            .unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got[&b1.id].title, "one");
        assert_eq!(got[&b2.id].title, "two");
        assert!(!got.contains_key("missing"));
    }
}
