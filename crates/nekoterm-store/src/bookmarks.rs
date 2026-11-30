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

/// The label is read out of the document (`json_extract`) rather than kept in a column of its
/// own, so labels need no schema change; a document that is not valid JSON has none.
const SUMMARY_COLS: &str =
    "id, title, group_id, kind, host, username, tags, color, sort_order, last_used_at, use_count, \
     CASE WHEN json_valid(data) THEN json_extract(data, '$.env_label') END, \
     CASE WHEN json_valid(data) THEN json_extract(data, '$.profile_id') END";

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
const GROUP_COLS: &str = "id, parent_id, name, color, sort_order, created_at, updated_at, extra";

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
        Session::Ssh(s) => {
            if s.host.trim().is_empty() {
                return Err(Error::Invalid("ssh bookmark needs a host".into()));
            }
            no_control("the start directory", &s.start_directory)?;
            no_control("the startup input", &s.startup_input)?;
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
    Ok(optional(conn.query_row("SELECT 1 FROM groups WHERE id = ?1", [id], |_| Ok(())))?.is_some())
}

fn next_bookmark_order(conn: &Connection, group: Option<&str>) -> Result<i64> {
    let max: Option<i64> = conn.query_row(
        "SELECT MAX(sort_order) FROM bookmarks WHERE group_id IS ?1",
        [group],
        |r| r.get(0),
    )?;
    Ok(max.map(|m| m + 1).unwrap_or(0))
}

fn next_group_order(conn: &Connection, parent: Option<&str>) -> Result<i64> {
    let max: Option<i64> = conn.query_row(
        "SELECT MAX(sort_order) FROM groups WHERE parent_id IS ?1",
        [parent],
        |r| r.get(0),
    )?;
    Ok(max.map(|m| m + 1).unwrap_or(0))
}

/// Insert a bookmark exactly as given (ids, times and order are kept).
pub(crate) fn insert_raw(conn: &Connection, b: &Bookmark) -> Result<()> {
    validate(b, None)?;
    if let Some(g) = &b.group_id {
        if !group_exists(conn, g)? {
            return Err(Error::not_found("group", g));
        }
    }
    let search = fold(&format!(
        "{}\n{}\n{}\n{}",
        b.title,
        b.session.host(),
        b.session.username(),
        b.tags.join("\n")
    ));
    conn.execute(
        "INSERT INTO bookmarks(id, group_id, kind, title, host, username, tags, color, sort_order,
                               created_at, updated_at, last_used_at, use_count, search_text, data)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)",
        params![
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
            serde_json::to_string(b)?
        ],
    )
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

/// Clear a bookmark's "last used" time (column and stored data together, so they never disagree).
fn forget_use(conn: &Connection, id: &str) -> Result<()> {
    conn.execute(
        &format!("UPDATE bookmarks SET {CLEAR_USE} WHERE id = ?1"),
        [id],
    )?;
    Ok(())
}

/// SQL that clears a bookmark's last-used time in the column and in the stored data, with no
/// validation: forgetting history must work for a bookmark the validator would refuse.
const CLEAR_USE: &str = "last_used_at = NULL, data = CASE WHEN json_valid(data) THEN json_remove(data, '$.last_used_at') ELSE data END";

pub(crate) fn update_raw(conn: &Connection, b: &Bookmark) -> Result<()> {
    // Overrides a newer build wrote and this one does not allow are kept as stored: only what
    // this write adds or changes is checked.
    let stored = get_raw(conn, &b.id).ok().flatten().map(|s| s.overrides);
    validate(b, stored.as_ref())?;
    if let Some(g) = &b.group_id {
        if !group_exists(conn, g)? {
            return Err(Error::not_found("group", g));
        }
    }
    let search = fold(&format!(
        "{}\n{}\n{}\n{}",
        b.title,
        b.session.host(),
        b.session.username(),
        b.tags.join("\n")
    ));
    let n = conn.execute(
        "UPDATE bookmarks SET group_id=?2, kind=?3, title=?4, host=?5, username=?6, tags=?7, color=?8,
             sort_order=?9, created_at=?10, updated_at=?11, last_used_at=?12, use_count=?13, search_text=?14, data=?15
         WHERE id=?1",
        params![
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
            serde_json::to_string(b)?
        ],
    )?;
    if n == 0 {
        return Err(Error::not_found("bookmark", &b.id));
    }
    Ok(())
}

pub(crate) fn get_raw(conn: &Connection, id: &str) -> Result<Option<Bookmark>> {
    let data: Option<String> = optional(conn.query_row(
        "SELECT data FROM bookmarks WHERE id = ?1",
        [id],
        |r| r.get(0),
    ))?;
    data.map(|d| serde_json::from_str(&d).map_err(Error::from))
        .transpose()
}

/// Remove bookmarks and everything that hangs off them: vault secrets, quick
/// command scopes, connection history (foreign key cascade). OS-keychain
/// entries are outside the database: the report lists their keys.
/// Bookmarks that used a deleted one as a jump host are *not* rewritten; they are
/// reported as dangling.
pub(crate) fn delete_raw(conn: &Connection, ids: &[String]) -> Result<DeleteBookmarksReport> {
    let mut report = DeleteBookmarksReport::default();
    for id in ids {
        let Some(b) = get_raw(conn, id)? else {
            continue;
        };
        if conn.execute("DELETE FROM bookmarks WHERE id = ?1", [id])? > 0 {
            conn.execute("DELETE FROM vault_secrets WHERE owner = ?1", [id])?;
            crate::binding::forget_owner(conn, id)?;
            report
                .secret_keys
                .extend(crate::secrets::secret_keys_for_bookmark(&b));
            report.deleted.push(id.clone());
        }
    }
    if !report.deleted.is_empty() {
        report.dangling = dangling_on(conn, Some(&report.deleted))?;
    }
    Ok(report)
}

/// Jump-chain references to missing bookmarks. With `only`, just references to
/// those ids (used right after a deletion); without, every reference to an id
/// that does not exist.
pub(crate) fn dangling_on(conn: &Connection, only: Option<&[String]>) -> Result<Vec<DanglingRef>> {
    let existing: HashSet<String> = {
        let mut st = conn.prepare("SELECT id FROM bookmarks")?;
        let v: HashSet<String> = st
            .query_map([], |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        v
    };
    let rows: Vec<(String, String)> = {
        let mut st = conn.prepare("SELECT id, data FROM bookmarks WHERE kind = 'ssh' AND instr(data, '\"jump_chain\"') > 0")?;
        let v: Vec<(String, String)> = st
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<std::result::Result<_, _>>()?;
        v
    };
    let mut out = Vec::new();
    for (_, data) in rows {
        let b: Bookmark = serde_json::from_str(&data)?;
        if let Session::Ssh(s) = &b.session {
            for j in &s.jump_chain {
                if let JumpHost::Bookmark { bookmark_id } = j {
                    let missing = match only {
                        Some(ids) => ids.contains(bookmark_id),
                        None => !existing.contains(bookmark_id),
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
        self.with_tx(|tx| {
            b.sort_order = next_bookmark_order(tx, b.group_id.as_deref())?;
            insert_raw(tx, &b)?;
            Ok(())
        })?;
        Ok(b)
    }

    pub fn get_bookmark(&self, id: &str) -> Result<Bookmark> {
        self.with_conn(|c| get_raw(c, id)?.ok_or_else(|| Error::not_found("bookmark", id)))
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
        crate::secrets::warm_resolver();
        let mut b = b.clone();
        let dropped = self.with_tx(|tx| {
            let old = get_raw(tx, &b.id)?.ok_or_else(|| Error::not_found("bookmark", &b.id))?;
            b.created_at = old.created_at;
            b.last_used_at = old.last_used_at;
            b.use_count = old.use_count;
            b.updated_at = now_ms();
            update_raw(tx, &b)?;
            let dropped = crate::secrets::unbound_secret_keys(&old, &b);
            for k in &dropped {
                tx.execute(
                    "DELETE FROM vault_secrets WHERE owner = ?1 AND slot = ?2",
                    params![k.owner, k.slot],
                )?;
                crate::binding::forget_binding(tx, k)?;
            }
            Ok(dropped)
        })?;
        Ok((b, dropped))
    }

    /// Delete a bookmark. The report lists secrets to purge from a keychain and
    /// bookmarks left with a dangling jump reference.
    pub fn delete_bookmark(&self, id: &str) -> Result<DeleteBookmarksReport> {
        let r = self.with_tx(|tx| delete_raw(tx, &[id.to_string()]))?;
        if r.deleted.is_empty() {
            return Err(Error::not_found("bookmark", id));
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
        self.with_conn(|c| {
            let mut st = c.prepare(
                "SELECT data FROM bookmarks ORDER BY group_id, sort_order, title COLLATE NOCASE",
            )?;
            let it = st.query_map([], |r| r.get::<_, String>(0))?;
            let mut out = Vec::new();
            for d in it {
                out.push(serde_json::from_str(&d?)?);
            }
            Ok(out)
        })
    }

    pub fn list_summaries(&self) -> Result<Vec<BookmarkSummary>> {
        self.with_conn(|c| {
            let mut st = c.prepare(&format!(
                "SELECT {SUMMARY_COLS} FROM bookmarks ORDER BY group_id, sort_order, title COLLATE NOCASE"
            ))?;
            let it = st.query_map([], row_summary)?;
            Ok(it.collect::<std::result::Result<_, _>>()?)
        })
    }

    /// Bookmarks directly inside `group` (`None` = top level), in display order.
    pub fn bookmarks_in_group(&self, group: Option<&str>) -> Result<Vec<BookmarkSummary>> {
        self.with_conn(|c| {
            let mut st = c.prepare(&format!(
                "SELECT {SUMMARY_COLS} FROM bookmarks WHERE group_id IS ?1 ORDER BY sort_order, title COLLATE NOCASE"
            ))?;
            let it = st.query_map([group], row_summary)?;
            Ok(it.collect::<std::result::Result<_, _>>()?)
        })
    }

    pub fn count_bookmarks(&self) -> Result<u64> {
        self.with_conn(|c| {
            Ok(c.query_row("SELECT COUNT(*) FROM bookmarks", [], |r| r.get::<_, i64>(0))? as u64)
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
        let terms: Vec<String> = query.split_whitespace().map(fold).collect();
        let mut sql = format!("SELECT {SUMMARY_COLS} FROM bookmarks");
        if !terms.is_empty() {
            sql += " WHERE ";
            sql += &(1..=terms.len())
                .map(|i| format!("instr(search_text, ?{i}) > 0"))
                .collect::<Vec<_>>()
                .join(" AND ");
        }
        sql += " ORDER BY last_used_at IS NULL, last_used_at DESC, title COLLATE NOCASE";
        let mut rows: Vec<BookmarkSummary> = self.with_conn(|c| {
            let mut st = c.prepare(&sql)?;
            let it = st.query_map(params_from_iter(terms.iter()), row_summary)?;
            Ok(it.collect::<std::result::Result<_, _>>()?)
        })?;
        if let Some(first) = terms.first() {
            // Stable sort keeps the recency order inside each rank.
            rows.sort_by_key(|b| {
                let t = fold(&b.title);
                if t.starts_with(first.as_str()) {
                    0
                } else if t.contains(first.as_str()) {
                    1
                } else {
                    2
                }
            });
        }
        if let Some(l) = limit {
            rows.truncate(l);
        }
        Ok(rows)
    }

    /// Most recently used bookmarks (never-used ones are not listed).
    pub fn recent_bookmarks(&self, limit: usize) -> Result<Vec<BookmarkSummary>> {
        self.with_conn(|c| {
            let mut st = c.prepare(&format!(
                "SELECT {SUMMARY_COLS} FROM bookmarks WHERE last_used_at IS NOT NULL ORDER BY last_used_at DESC LIMIT ?1"
            ))?;
            let it = st.query_map([limit as i64], row_summary)?;
            Ok(it.collect::<std::result::Result<_, _>>()?)
        })
    }

    /// Record a connection: sets `last_used_at` to now and increments `use_count`.
    pub fn touch_bookmark(&self, id: &str) -> Result<()> {
        let history_on = self.settings()?.history_enabled;
        self.with_tx(|tx| {
            let mut b = get_raw(tx, id)?.ok_or_else(|| Error::not_found("bookmark", id))?;
            // With history off nothing new becomes "recent"; the use count still counts.
            if history_on {
                b.last_used_at = Some(now_ms());
            }
            b.use_count += 1;
            // Keep `updated_at`: using a bookmark is not editing it.
            update_raw(tx, &b)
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
            c.execute(
                &format!("UPDATE bookmarks SET {CLEAR_USE} WHERE last_used_at IS NOT NULL"),
                [],
            )?;
            Ok(())
        })
    }

    /// Empty the whole Recent list.
    pub fn clear_recent_lists(&self) -> Result<()> {
        self.with_tx(|tx| {
            tx.execute("DELETE FROM history_quick_connect", [])?;
            tx.execute(
                &format!("UPDATE bookmarks SET {CLEAR_USE} WHERE last_used_at IS NOT NULL"),
                [],
            )?;
            Ok(())
        })
    }

    // ---- bulk (each is a single transaction) -------------------------------

    /// All-or-nothing insert. Ids, timestamps and order are kept; missing ones
    /// are filled as in [`Store::create_bookmark`], and every bookmark goes after
    /// the last one of its group (in the given order).
    pub fn bulk_create(&self, items: Vec<Bookmark>) -> Result<Vec<Bookmark>> {
        let mut items = items;
        self.with_tx(|tx| {
            let now = now_ms();
            let mut next: HashMap<Option<String>, i64> = HashMap::new();
            for b in &mut items {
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
        })?;
        Ok(items)
    }

    /// Ids that existed are deleted; the report says which, plus secrets to purge
    /// from a keychain and jump references left dangling.
    pub fn bulk_delete(&self, ids: &[String]) -> Result<DeleteBookmarksReport> {
        self.with_tx(|tx| delete_raw(tx, ids))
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
                update_raw(tx, &b)?;
            }
            Ok(())
        })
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
        self.with_tx(|tx| {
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
                update_raw(tx, &b)?;
                let dropped = crate::secrets::unbound_secret_keys(&old, &b);
                for k in &dropped {
                    tx.execute(
                        "DELETE FROM vault_secrets WHERE owner = ?1 AND slot = ?2",
                        params![k.owner, k.slot],
                    )?;
                    crate::binding::forget_binding(tx, k)?;
                }
                all_dropped.extend(dropped);
            }
            Ok(all_dropped)
        })
    }

    /// Persist a new manual order for the bookmarks of one group. Ids not
    /// listed keep their relative order after the listed ones.
    pub fn reorder_bookmarks(&self, group: Option<&str>, ordered: &[String]) -> Result<()> {
        self.with_tx(|tx| {
            let mut ids: Vec<String> = ordered.to_vec();
            let existing: Vec<String> = {
                let mut st = tx.prepare("SELECT id FROM bookmarks WHERE group_id IS ?1 ORDER BY sort_order, title COLLATE NOCASE")?;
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
        })
    }

    // ---- groups ------------------------------------------------------------

    pub fn create_group(&self, name: &str, parent: Option<&str>) -> Result<Group> {
        if name.trim().is_empty() {
            return Err(Error::Invalid("group name is empty".into()));
        }
        let now = now_ms();
        self.with_tx(|tx| {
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
        })
    }

    pub fn get_group(&self, id: &str) -> Result<Group> {
        self.with_conn(|c| {
            optional(c.query_row(
                &format!("SELECT {GROUP_COLS} FROM groups WHERE id = ?1"),
                [id],
                row_group,
            ))?
            .ok_or_else(|| Error::not_found("group", id))
        })
    }

    pub fn list_groups(&self) -> Result<Vec<Group>> {
        self.with_conn(|c| {
            let mut st = c.prepare(&format!("SELECT {GROUP_COLS} FROM groups ORDER BY parent_id, sort_order, name COLLATE NOCASE"))?;
            let it = st.query_map([], row_group)?;
            Ok(it.collect::<std::result::Result<_, _>>()?)
        })
    }

    pub fn rename_group(&self, id: &str, name: &str) -> Result<()> {
        if name.trim().is_empty() {
            return Err(Error::Invalid("group name is empty".into()));
        }
        let n = self.with_conn(|c| {
            Ok(c.execute(
                "UPDATE groups SET name = ?2, updated_at = ?3 WHERE id = ?1",
                params![id, name, now_ms()],
            )?)
        })?;
        if n == 0 {
            return Err(Error::not_found("group", id));
        }
        Ok(())
    }

    pub fn set_group_color(&self, id: &str, color: Option<&str>) -> Result<()> {
        let n = self.with_conn(|c| {
            Ok(c.execute(
                "UPDATE groups SET color = ?2, updated_at = ?3 WHERE id = ?1",
                params![id, color, now_ms()],
            )?)
        })?;
        if n == 0 {
            return Err(Error::not_found("group", id));
        }
        Ok(())
    }

    /// Set (`Some`) or clear (`None`) the environment label of a folder (see [`crate::env_label`]).
    /// An id that is not a well-formed label id is refused.
    pub fn set_group_env_label(&self, id: &str, label: Option<&str>) -> Result<()> {
        if label.is_some_and(|l| !crate::env_label::valid_ref(l)) {
            return Err(Error::Invalid("the environment label is not valid".into()));
        }
        self.with_tx(|tx| {
            let mut g = optional(tx.query_row(
                &format!("SELECT {GROUP_COLS} FROM groups WHERE id = ?1"),
                [id],
                row_group,
            ))?
            .ok_or_else(|| Error::not_found("group", id))?;
            crate::env_label::set_extra(&mut g.extra, label);
            g.updated_at = now_ms();
            update_group_raw(tx, &g)
        })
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
                while let Some(c) = cur {
                    if c == id {
                        return Err(Error::Cycle);
                    }
                    cur = optional(tx.query_row(
                        "SELECT parent_id FROM groups WHERE id = ?1",
                        [&c],
                        |r| r.get::<_, Option<String>>(0),
                    ))?
                    .flatten();
                    guard += 1;
                    if guard > 10_000 {
                        return Err(Error::Cycle);
                    }
                }
            }
            let old_parent: Option<String> =
                tx.query_row("SELECT parent_id FROM groups WHERE id = ?1", [id], |r| {
                    r.get(0)
                })?;
            let mut sibs = child_group_ids(tx, new_parent)?;
            sibs.retain(|s| s != id);
            let pos = position.unwrap_or(sibs.len()).min(sibs.len());
            sibs.insert(pos, id.to_string());
            tx.execute(
                "UPDATE groups SET parent_id = ?2, updated_at = ?3 WHERE id = ?1",
                params![id, new_parent, now_ms()],
            )?;
            for (i, s) in sibs.iter().enumerate() {
                tx.execute(
                    "UPDATE groups SET sort_order = ?2 WHERE id = ?1",
                    params![s, i as i64],
                )?;
            }
            if old_parent.as_deref() != new_parent {
                let old = child_group_ids(tx, old_parent.as_deref())?;
                for (i, s) in old.iter().enumerate() {
                    tx.execute(
                        "UPDATE groups SET sort_order = ?2 WHERE id = ?1",
                        params![s, i as i64],
                    )?;
                }
            }
            Ok(())
        })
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
            for (i, id) in ids.iter().enumerate() {
                tx.execute(
                    "UPDATE groups SET sort_order = ?2 WHERE id = ?1",
                    params![id, i as i64],
                )?;
            }
            Ok(())
        })
    }

    /// Delete a group. See [`DeleteMode`]. With the vault backend, secrets of
    /// deleted bookmarks are removed in the same transaction; with the
    /// keychain, call `SecretStore::delete_owner` for each id in
    /// `deleted_bookmarks`.
    pub fn delete_group(&self, id: &str, mode: DeleteMode) -> Result<DeleteReport> {
        self.with_tx(|tx| {
            let g = optional(tx.query_row(&format!("SELECT {GROUP_COLS} FROM groups WHERE id = ?1"), [id], row_group))?
                .ok_or_else(|| Error::not_found("group", id))?;
            let mut report = DeleteReport::default();
            match mode {
                DeleteMode::Reparent => {
                    let parent = g.parent_id.as_deref();
                    let g_first = next_group_order(tx, parent)?;
                    for (i, child) in child_group_ids(tx, Some(id))?.into_iter().enumerate() {
                        tx.execute(
                            "UPDATE groups SET parent_id = ?2, sort_order = ?3, updated_at = ?4 WHERE id = ?1",
                            params![child, parent, g_first + i as i64, now_ms()],
                        )?;
                        report.moved_groups.push(child);
                    }
                    let b_first = next_bookmark_order(tx, parent)?;
                    let kids: Vec<String> = {
                        let mut st = tx.prepare("SELECT id FROM bookmarks WHERE group_id = ?1 ORDER BY sort_order, title COLLATE NOCASE")?;
                        let it = st.query_map([id], |r| r.get(0))?;
                        it.collect::<std::result::Result<_, _>>()?
                    };
                    for (i, bid) in kids.into_iter().enumerate() {
                        let mut b = get_raw(tx, &bid)?.ok_or_else(|| Error::not_found("bookmark", &bid))?;
                        b.group_id = parent.map(str::to_string);
                        b.sort_order = b_first + i as i64;
                        update_raw(tx, &b)?;
                        report.moved_bookmarks.push(bid);
                    }
                    tx.execute("DELETE FROM groups WHERE id = ?1", [id])?;
                    report.deleted_groups.push(id.to_string());
                }
                DeleteMode::DeleteChildren => {
                    // UNION (not UNION ALL) de-duplicates, so a cycle in the data
                    // (corruption, sync, hand edit) terminates instead of growing forever.
                    let mut st = tx.prepare(
                        "WITH RECURSIVE sub(id) AS (SELECT ?1 UNION SELECT g.id FROM groups g JOIN sub ON g.parent_id = sub.id)
                         SELECT id FROM sub",
                    )?;
                    let all: Vec<String> = st.query_map([id], |r| r.get(0))?.collect::<std::result::Result<_, _>>()?;
                    drop(st);
                    for gid in &all {
                        let ids: Vec<String> = {
                            let mut s2 = tx.prepare("SELECT id FROM bookmarks WHERE group_id = ?1")?;
                            let it = s2.query_map([gid], |r| r.get(0))?;
                            it.collect::<std::result::Result<_, _>>()?
                        };
                        let r = delete_raw(tx, &ids)?;
                        report.deleted_bookmarks.extend(r.deleted);
                        report.secret_keys.extend(r.secret_keys);
                        report.dangling.extend(r.dangling);
                    }
                    // Detach first so parent/child order (or a cycle) cannot trip the foreign key.
                    for gid in &all {
                        tx.execute("UPDATE groups SET parent_id = NULL WHERE id = ?1", [gid])?;
                    }
                    for gid in &all {
                        tx.execute("DELETE FROM groups WHERE id = ?1", [gid])?;
                    }
                    report.deleted_groups = all;
                }
            }
            // Close the gap left in the old sibling list.
            let sibs = child_group_ids(tx, g.parent_id.as_deref())?;
            for (i, s) in sibs.iter().enumerate() {
                tx.execute("UPDATE groups SET sort_order = ?2 WHERE id = ?1", params![s, i as i64])?;
            }
            Ok(report)
        })
    }

    /// How many bookmarks, folders and profiles name the environment label `id` (the question
    /// before a custom label is deleted).
    pub fn env_label_uses(&self, id: &str) -> Result<usize> {
        let bookmarks = self
            .list_summaries()?
            .iter()
            .filter(|b| b.env_label.as_deref() == Some(id))
            .count();
        let folders = self
            .list_groups()?
            .iter()
            .filter(|g| g.env_label() == Some(id))
            .count();
        let profiles = self
            .list_profiles()?
            .iter()
            .filter(|p| {
                p.values
                    .get(crate::env_label::PROFILE_KEY)
                    .and_then(|v| v.as_str())
                    == Some(id)
            })
            .count();
        // A global value of the profile-level key resolves for every tab, so it counts as one use.
        let global = usize::from(
            self.settings_map()?
                .get(crate::env_label::PROFILE_KEY)
                .and_then(|v| v.as_str())
                == Some(id),
        );
        // Not counted: a bookmark's own `overrides`. `ui.env_label` is a profile-level key, so
        // the editor cannot set it on a bookmark and an import drops it from the connection layer.
        Ok(bookmarks + folders + profiles + global)
    }

    /// The whole hierarchy: nested groups, each with its bookmarks (summaries),
    /// plus top-level bookmarks. Two queries, no JSON parsing.
    pub fn tree(&self) -> Result<Tree> {
        let groups = self.list_groups()?;
        let summaries = self.list_summaries()?;
        Ok(build_tree(groups, summaries))
    }

    /// Repair the group hierarchy after corruption, a bad sync or a hand edit:
    /// groups whose parent is missing, themselves, or part of a cycle are moved
    /// to the top level (one per cycle), and bookmarks pointing at a missing
    /// group are moved to the top level. Returns what changed. A no-op on healthy data.
    pub fn repair_groups(&self) -> Result<RepairReport> {
        self.with_tx(|tx| {
            let groups = {
                let mut st = tx.prepare(&format!("SELECT {GROUP_COLS} FROM groups"))?;
                let v: Vec<Group> = st.query_map([], row_group)?.collect::<std::result::Result<_, _>>()?;
                v
            };
            let detach = groups_to_detach(&groups);
            for id in &detach {
                tx.execute("UPDATE groups SET parent_id = NULL, updated_at = ?2 WHERE id = ?1", params![id, now_ms()])?;
            }
            let orphans: Vec<String> = {
                let mut st = tx.prepare("SELECT id FROM bookmarks WHERE group_id IS NOT NULL AND group_id NOT IN (SELECT id FROM groups)")?;
                let v: Vec<String> = st.query_map([], |r| r.get(0))?.collect::<std::result::Result<_, _>>()?;
                v
            };
            for id in &orphans {
                if let Some(mut b) = get_raw(tx, id)? {
                    b.group_id = None;
                    update_raw(tx, &b)?;
                }
            }
            Ok(RepairReport { groups_moved_to_top: detach, bookmarks_moved_to_top: orphans })
        })
    }
}

fn set_bookmark_order(conn: &Connection, id: &str, order: i64) -> Result<()> {
    // Keep the JSON document and the column in step.
    if let Some(mut b) = get_raw(conn, id)? {
        b.sort_order = order;
        update_raw(conn, &b)?;
    }
    Ok(())
}

fn child_group_ids(conn: &Connection, parent: Option<&str>) -> Result<Vec<String>> {
    let mut st = conn.prepare(
        "SELECT id FROM groups WHERE parent_id IS ?1 ORDER BY sort_order, name COLLATE NOCASE",
    )?;
    let it = st.query_map([parent], |r| r.get(0))?;
    Ok(it.collect::<std::result::Result<_, _>>()?)
}

pub(crate) fn insert_group_raw(conn: &Connection, g: &Group) -> Result<()> {
    conn.execute(
        "INSERT INTO groups(id, parent_id, name, color, sort_order, created_at, updated_at, extra) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
        params![g.id, g.parent_id, g.name, g.color, g.sort_order, g.created_at, g.updated_at, serde_json::to_string(&g.extra)?],
    )
    .map_err(|e| match e {
        rusqlite::Error::SqliteFailure(f, _) if f.code == rusqlite::ErrorCode::ConstraintViolation => {
            Error::AlreadyExists { kind: "group", id: g.id.clone() }
        }
        e => Error::Db(e),
    })?;
    Ok(())
}

pub(crate) fn update_group_raw(conn: &Connection, g: &Group) -> Result<()> {
    conn.execute(
        "UPDATE groups SET parent_id=?2, name=?3, color=?4, sort_order=?5, updated_at=?6, extra=?7 WHERE id=?1",
        params![g.id, g.parent_id, g.name, g.color, g.sort_order, g.updated_at, serde_json::to_string(&g.extra)?],
    )?;
    Ok(())
}

pub(crate) fn get_group_raw(conn: &Connection, id: &str) -> Result<Option<Group>> {
    optional(conn.query_row(
        &format!("SELECT {GROUP_COLS} FROM groups WHERE id = ?1"),
        [id],
        row_group,
    ))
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

/// Build the nested structure. Groups that no root can reach (missing parent,
/// self parent, cycles) are promoted to the top level, so nothing disappears
/// from the UI; [`Store::repair_groups`] makes that permanent.
pub fn build_tree(groups: Vec<Group>, summaries: Vec<BookmarkSummary>) -> Tree {
    let detach: HashSet<String> = groups_to_detach(&groups).into_iter().collect();
    let ids: HashSet<&str> = groups.iter().map(|g| g.id.as_str()).collect();
    let mut kids: HashMap<Option<String>, Vec<Group>> = HashMap::new();
    for g in &groups {
        let parent = if detach.contains(&g.id) {
            None
        } else {
            g.parent_id.clone().filter(|p| ids.contains(p.as_str()))
        };
        kids.entry(parent).or_default().push(g.clone());
    }
    let mut marks: HashMap<Option<String>, Vec<BookmarkSummary>> = HashMap::new();
    for s in summaries {
        let key = s.group_id.clone().filter(|g| ids.contains(g.as_str()));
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
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        list.into_iter()
            .map(|g| {
                let id = g.id.clone();
                let mut bm = marks.remove(&Some(id.clone())).unwrap_or_default();
                bm.sort_by(|a, b| {
                    a.sort_order
                        .cmp(&b.sort_order)
                        .then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase()))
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
            .then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase()))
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
}
