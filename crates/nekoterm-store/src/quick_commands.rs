//! Quick commands: saved snippets of text that the app sends to the active terminal.
//!
//! A quick command is an id, a name, the text (several lines allowed), a flag "press Enter at the
//! end", an optional description and a position in the list. No placeholders or variables: the
//! text is sent as it is stored.
//!
//! Rules kept here, so that no caller can break them:
//!
//! * **Bounded.** Name, text, description and the number of commands have limits
//!   ([`MAX_NAME_CHARS`], [`MAX_TEXT_BYTES`], [`MAX_DESCRIPTION_CHARS`], [`MAX_COMMANDS`]); a
//!   breach is a [`QuickCommandError`], never a truncation. The text may hold line breaks and tabs
//!   but no other control character (an ESC in it would reach the terminal as a control
//!   sequence). Line breaks are stored as `\n`.
//! * **The text never appears in an error, a log line or `Debug` output.** It may hold a secret
//!   the user typed into it. Errors name limits, never content; `Debug` of [`QuickCommand`] prints
//!   the name and the length only.
//! * **Ids are never reused.** An id is a random UUID made at creation; deleting a command frees
//!   nothing, and an import only brings ids that its own file carries. A binding or palette entry
//!   that still names a deleted id finds nothing ([`Store::get_quick_command`] is `NotFound`).
//! * **Reviewed.** Text that came from a file the user did not write here must be looked at before
//!   it first runs. The store keeps `reviewed_fp`, the fingerprint of the content (text and
//!   Enter flag) that was looked at, and a command *is* reviewed only while that equals the
//!   fingerprint of its current content ([`QuickCommand::reviewed`]). So there is no second flag
//!   to forget: a changed text is unreviewed by construction. Creating or editing in the app
//!   records the fingerprint (the user is looking at it); an import never carries the mark in or
//!   out, creates commands unreviewed, and leaves an overwritten command reviewed only when its
//!   content did not change.

use std::fmt;

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{Error, Result};
use crate::store::Store;
use crate::theme::optional;
use crate::util::{new_id, now_ms};

/// Longest name, in characters.
pub const MAX_NAME_CHARS: usize = 100;
/// Longest text, in bytes.
pub const MAX_TEXT_BYTES: usize = 16 * 1024;
/// Most lines in a text. Together with [`MAX_TEXT_BYTES`] this bounds what the question before a
/// run has to list (a long line is a few dozen wrapped rows), so the dialog stays responsive
/// without virtualising: a limit was chosen over virtualising because nobody reviews more.
pub const MAX_TEXT_LINES: usize = 200;
/// Longest description, in characters.
pub const MAX_DESCRIPTION_CHARS: usize = 300;
/// Most quick commands in a profile.
pub const MAX_COMMANDS: usize = 500;

/// Why a quick command was refused. Never carries the text.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum QuickCommandError {
    #[error("a quick command needs a name")]
    NameEmpty,
    #[error("the name of a quick command can have at most {MAX_NAME_CHARS} characters")]
    NameTooLong,
    #[error("the name of a quick command cannot contain control characters")]
    NameBadChar,
    #[error("a quick command needs some text")]
    TextEmpty,
    #[error("the text of a quick command can have at most {MAX_TEXT_BYTES} bytes")]
    TextTooLong,
    #[error("the text of a quick command can have at most {MAX_TEXT_LINES} lines")]
    TextTooManyLines,
    #[error(
        "the text of a quick command can only hold printable characters, tabs and line breaks"
    )]
    TextBadChar,
    #[error(
        "the description of a quick command can have at most {MAX_DESCRIPTION_CHARS} characters"
    )]
    DescriptionTooLong,
    #[error("the description of a quick command cannot contain control characters")]
    DescriptionBadChar,
    #[error("there can be at most {MAX_COMMANDS} quick commands")]
    TooMany,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuickCommand {
    pub id: String,
    pub name: String,
    pub text: String,
    /// Press Enter after the text.
    #[serde(default)]
    pub enter: bool,
    #[serde(default)]
    pub description: String,
    /// Position in the list (smaller first). An import assigns its own.
    #[serde(default)]
    pub sort_order: i64,
    /// The user has looked at exactly this content. Not part of a file: never exported, never
    /// read from an import.
    #[serde(skip)]
    pub reviewed: bool,
}

/// The name and the size, never the text.
impl fmt::Debug for QuickCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuickCommand")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("text_bytes", &self.text.len())
            .field("enter", &self.enter)
            .field("reviewed", &self.reviewed)
            .finish()
    }
}

/// The fields a user edits.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct QuickCommandInput {
    pub name: String,
    pub text: String,
    pub enter: bool,
    pub description: String,
}

impl fmt::Debug for QuickCommandInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuickCommandInput")
            .field("name", &self.name)
            .field("text_bytes", &self.text.len())
            .field("enter", &self.enter)
            .finish()
    }
}

/// The fingerprint of what a quick command will send: the text and the Enter flag (the name and
/// description change nothing that is sent). Stable across builds.
pub fn content_fingerprint(text: &str, enter: bool) -> String {
    use std::fmt::Write;
    let mut h = Sha256::new();
    h.update(b"nekoterm-quick-command-v1\0");
    h.update([u8::from(enter)]);
    h.update(text.as_bytes());
    let d = h.finalize();
    let mut s = String::with_capacity(64);
    for b in d.iter() {
        let _ = write!(s, "{b:02x}");
    }
    s
}

impl QuickCommand {
    /// The fingerprint of what this command sends now.
    pub fn fingerprint(&self) -> String {
        content_fingerprint(&self.text, self.enter)
    }

    /// Number of lines the text has (a trailing line break does not start another).
    pub fn lines(&self) -> usize {
        line_count(&self.text)
    }

    /// Is the text, as read from the database, still within the rules? A text that is not is
    /// damaged and must not be sent.
    pub fn check(&self) -> std::result::Result<(), QuickCommandError> {
        check_text(&self.text)
    }
}

/// Lines in `text`: at least one, a trailing line break not counted.
pub fn line_count(text: &str) -> usize {
    text.trim_end_matches(['\r', '\n'])
        .split(['\r', '\n'])
        .count()
        .max(1)
}

/// Does `text` contain a line break (each one runs the line before it)?
pub fn has_line_break(text: &str) -> bool {
    text.contains(['\r', '\n'])
}

fn bad_char(c: char) -> bool {
    c.is_control()
}

/// The rules for a text that is stored as it is (already normalised to `\n`): size, line count
/// and no control character but line break and tab. Run again on text read back from the
/// database, which a file edit or a damaged profile could have changed behind the app's back.
pub fn check_text(text: &str) -> std::result::Result<(), QuickCommandError> {
    if text.len() > MAX_TEXT_BYTES {
        return Err(QuickCommandError::TextTooLong);
    }
    if text.split('\n').count() > MAX_TEXT_LINES {
        return Err(QuickCommandError::TextTooManyLines);
    }
    if text.chars().any(|c| bad_char(c) && c != '\n' && c != '\t') {
        return Err(QuickCommandError::TextBadChar);
    }
    Ok(())
}

impl QuickCommandInput {
    /// Check the limits and normalise (names and descriptions trimmed, `\r\n` and `\r` in the
    /// text become `\n`). Returns the cleaned input.
    pub fn validated(&self) -> std::result::Result<QuickCommandInput, QuickCommandError> {
        let name = self.name.trim().to_string();
        if name.is_empty() {
            return Err(QuickCommandError::NameEmpty);
        }
        if name.chars().count() > MAX_NAME_CHARS {
            return Err(QuickCommandError::NameTooLong);
        }
        if name.chars().any(bad_char) {
            return Err(QuickCommandError::NameBadChar);
        }
        let text = self.text.replace("\r\n", "\n").replace('\r', "\n");
        if text.trim().is_empty() {
            return Err(QuickCommandError::TextEmpty);
        }
        check_text(&text)?;
        let description = self.description.trim().to_string();
        if description.chars().count() > MAX_DESCRIPTION_CHARS {
            return Err(QuickCommandError::DescriptionTooLong);
        }
        if description.chars().any(bad_char) {
            return Err(QuickCommandError::DescriptionBadChar);
        }
        Ok(QuickCommandInput {
            name,
            text,
            enter: self.enter,
            description,
        })
    }
}

// ---- raw access (shared with the importer; callers hold a transaction) --------------------

macro_rules! cols {
    () => {
        "id, name, text, enter, description, sort_order, reviewed_fp"
    };
}

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<QuickCommand> {
    let mut q = QuickCommand {
        id: r.get(0)?,
        name: r.get(1)?,
        text: r.get(2)?,
        enter: r.get::<_, i64>(3)? != 0,
        description: r.get(4)?,
        sort_order: r.get(5)?,
        reviewed: false,
    };
    let fp: Option<String> = r.get(6)?;
    q.reviewed = fp.as_deref() == Some(q.fingerprint().as_str());
    Ok(q)
}

pub(crate) fn get_raw(c: &Connection, id: &str) -> Result<Option<QuickCommand>> {
    optional(
        c.prepare_cached(concat!(
            "SELECT ",
            cols!(),
            " FROM quick_commands WHERE id = ?1"
        ))?
        .query_row([id], row),
    )
}

pub(crate) fn list_raw(c: &Connection) -> Result<Vec<QuickCommand>> {
    let mut st = c.prepare_cached(concat!(
        "SELECT ",
        cols!(),
        " FROM quick_commands ORDER BY sort_order, created_at, id"
    ))?;
    let it = st.query_map([], row)?;
    Ok(it.collect::<std::result::Result<_, _>>()?)
}

pub(crate) fn list_ids_raw(c: &Connection) -> Result<Vec<String>> {
    let mut st =
        c.prepare_cached("SELECT id FROM quick_commands ORDER BY sort_order, created_at, id")?;
    let it = st.query_map([], |r| r.get(0))?;
    Ok(it.collect::<std::result::Result<_, _>>()?)
}

pub(crate) fn count_raw(c: &Connection) -> Result<usize> {
    let n: i64 = c
        .prepare_cached("SELECT COUNT(*) FROM quick_commands")?
        .query_row([], |r| r.get(0))?;
    Ok(usize::try_from(n).unwrap_or(0))
}

fn next_order(c: &Connection) -> Result<i64> {
    let m: Option<i64> = c
        .prepare_cached("SELECT MAX(sort_order) FROM quick_commands")?
        .query_row([], |r| r.get(0))?;
    Ok(m.map_or(0, |m| m.saturating_add(1)))
}

/// Insert a validated command. `reviewed` records the fingerprint of its content as looked at.
pub(crate) fn insert_raw(c: &Connection, q: &QuickCommand, reviewed: bool) -> Result<()> {
    if count_raw(c)? >= MAX_COMMANDS {
        return Err(QuickCommandError::TooMany.into());
    }
    let now = now_ms();
    c.prepare_cached(
        "INSERT INTO quick_commands(id, name, text, enter, description, sort_order, reviewed_fp, created_at, updated_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?8)",
    )?
    .execute(params![
        q.id,
        q.name,
        q.text,
        i64::from(q.enter),
        q.description,
        q.sort_order,
        reviewed.then(|| q.fingerprint()),
        now
    ])?;
    Ok(())
}

/// Replace the user-visible fields of an existing command and keep its position. The reviewed
/// mark is untouched here: it follows the content by construction, and an app edit sets it
/// separately.
pub(crate) fn update_raw(c: &Connection, id: &str, v: &QuickCommandInput) -> Result<()> {
    let n = c
        .prepare_cached(
            "UPDATE quick_commands SET name = ?2, text = ?3, enter = ?4, description = ?5, updated_at = ?6 WHERE id = ?1",
        )?
        .execute(params![id, v.name, v.text, i64::from(v.enter), v.description, now_ms()])?;
    if n == 0 {
        return Err(Error::not_found("quick command", id));
    }
    Ok(())
}

fn set_reviewed(c: &Connection, id: &str, fp: Option<String>) -> Result<()> {
    c.prepare_cached("UPDATE quick_commands SET reviewed_fp = ?2 WHERE id = ?1")?
        .execute(params![id, fp])?;
    Ok(())
}

/// Give the commands positions 0, 1, 2, ... in their current order.
fn renumber(c: &Connection) -> Result<()> {
    let mut upd = c.prepare_cached("UPDATE quick_commands SET sort_order = ?2 WHERE id = ?1")?;
    for (i, id) in list_ids_raw(c)?.iter().enumerate() {
        upd.execute(params![id, i as i64])?;
    }
    Ok(())
}

/// The next free position (used by the importer for commands it creates).
pub(crate) fn next_order_raw(c: &Connection) -> Result<i64> {
    next_order(c)
}

/// `name (copy)`, `name (copy 2)`, ... the first one that fits the name limit and that no other
/// command carries.
pub(crate) fn copy_name(c: &Connection, name: &str) -> Result<String> {
    let mut st = c.prepare_cached("SELECT COUNT(*) FROM quick_commands WHERE name = ?1")?;
    let mut taken = |cand: &str| -> Result<bool> {
        let n: i64 = st.query_row([cand], |r| r.get(0))?;
        Ok(n > 0)
    };
    for n in 1..10_000 {
        let suffix = if n == 1 {
            " (copy)".to_string()
        } else {
            format!(" (copy {n})")
        };
        let room = MAX_NAME_CHARS.saturating_sub(suffix.chars().count());
        let base: String = name.chars().take(room).collect();
        let cand = format!("{base}{suffix}");
        if !taken(&cand)? {
            return Ok(cand);
        }
    }
    Ok(format!("{name} {}", new_id()))
}

/// Which way a command moves in the list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Move {
    Up,
    Down,
    /// To the very top.
    Top,
    /// To the very bottom.
    Bottom,
}

impl Store {
    /// All quick commands in list order.
    pub fn list_quick_commands(&self) -> Result<Vec<QuickCommand>> {
        self.with_conn(list_raw)
    }

    /// One quick command; `Error::NotFound` once it was deleted (ids are never reused).
    pub fn get_quick_command(&self, id: &str) -> Result<QuickCommand> {
        self.with_conn(|c| get_raw(c, id)?.ok_or_else(|| Error::not_found("quick command", id)))
    }

    /// Create a command at the end of the list. It counts as reviewed: the user just wrote it.
    pub fn create_quick_command(&self, input: &QuickCommandInput) -> Result<QuickCommand> {
        let v = input.validated()?;
        self.with_tx(|tx| {
            let q = QuickCommand {
                id: new_id(),
                name: v.name,
                text: v.text,
                enter: v.enter,
                description: v.description,
                sort_order: next_order(tx)?,
                reviewed: true,
            };
            insert_raw(tx, &q, true)?;
            Ok(q)
        })
    }

    /// Edit a command. Saving never counts as a review of what it did not change: when the text
    /// and the Enter flag are as they were, the reviewed mark is left exactly as it was (a rename
    /// or a new description reviews nothing). When they change, the new content is reviewed only
    /// if the command was reviewed before (the user typed the new text over text they had
    /// accepted); an unreviewed command (from an import) stays unreviewed, so its first run shows
    /// the escaped question, as the user cannot be assumed to have read what they kept.
    pub fn update_quick_command(
        &self,
        id: &str,
        input: &QuickCommandInput,
    ) -> Result<QuickCommand> {
        let v = input.validated()?;
        self.with_tx(|tx| {
            let old = get_raw(tx, id)?.ok_or_else(|| Error::not_found("quick command", id))?;
            update_raw(tx, id, &v)?;
            if (old.text != v.text || old.enter != v.enter) && old.reviewed {
                set_reviewed(tx, id, Some(content_fingerprint(&v.text, v.enter)))?;
            }
            get_raw(tx, id)?.ok_or_else(|| Error::not_found("quick command", id))
        })
    }

    /// A copy placed right after the original ("name (copy)"). It is as reviewed as the original
    /// was (the content is the same).
    pub fn duplicate_quick_command(&self, id: &str) -> Result<QuickCommand> {
        self.with_tx(|tx| {
            let src = get_raw(tx, id)?.ok_or_else(|| Error::not_found("quick command", id))?;
            if count_raw(tx)? >= MAX_COMMANDS {
                return Err(QuickCommandError::TooMany.into());
            }
            let copy = QuickCommand {
                id: new_id(),
                name: copy_name(tx, &src.name)?,
                sort_order: src.sort_order,
                reviewed: src.reviewed,
                ..src
            };
            // Same position as the original, ordered after it by creation time and id; then the
            // list is renumbered with the copy directly below the original.
            insert_raw(tx, &copy, copy.reviewed)?;
            let mut order = list_ids_raw(tx)?;
            order.retain(|x| x != &copy.id);
            let at = order
                .iter()
                .position(|x| x == id)
                .map_or(order.len(), |i| i + 1);
            order.insert(at, copy.id.clone());
            let mut upd =
                tx.prepare_cached("UPDATE quick_commands SET sort_order = ?2 WHERE id = ?1")?;
            for (i, oid) in order.iter().enumerate() {
                upd.execute(params![oid, i as i64])?;
            }
            drop(upd);
            get_raw(tx, &copy.id)?.ok_or_else(|| Error::not_found("quick command", &copy.id))
        })
    }

    /// Delete a command. Returns whether it existed. Its id is never given out again.
    pub fn delete_quick_command(&self, id: &str) -> Result<bool> {
        self.with_tx(|tx| {
            let n = tx
                .prepare_cached("DELETE FROM quick_commands WHERE id = ?1")?
                .execute([id])?;
            if n > 0 {
                renumber(tx)?;
            }
            Ok(n > 0)
        })
    }

    /// Move a command in the list. A move past an end does nothing. Returns whether the order
    /// changed.
    pub fn move_quick_command(&self, id: &str, dir: Move) -> Result<bool> {
        self.with_tx(|tx| {
            let mut order = list_ids_raw(tx)?;
            let Some(i) = order.iter().position(|x| x == id) else {
                return Err(Error::not_found("quick command", id));
            };
            let j = match dir {
                Move::Up => i.saturating_sub(1),
                Move::Down => (i + 1).min(order.len() - 1),
                Move::Top => 0,
                Move::Bottom => order.len() - 1,
            };
            if i == j {
                return Ok(false);
            }
            let item = order.remove(i);
            order.insert(j, item);
            let mut upd =
                tx.prepare_cached("UPDATE quick_commands SET sort_order = ?2 WHERE id = ?1")?;
            for (k, oid) in order.iter().enumerate() {
                upd.execute(params![oid, k as i64])?;
            }
            Ok(true)
        })
    }

    /// The user looked at the content whose fingerprint is `shown` and allowed it. Marks the
    /// command reviewed only when its content still has that fingerprint (an edit or an import
    /// since then makes this return `Ok(false)` and change nothing).
    pub fn mark_quick_command_reviewed(&self, id: &str, shown: &str) -> Result<bool> {
        self.with_tx(|tx| {
            let Some(q) = get_raw(tx, id)? else {
                return Err(Error::not_found("quick command", id));
            };
            if q.fingerprint() != shown {
                return Ok(false);
            }
            set_reviewed(tx, id, Some(shown.to_string()))?;
            Ok(true)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(name: &str, text: &str) -> QuickCommandInput {
        QuickCommandInput {
            name: name.into(),
            text: text.into(),
            ..Default::default()
        }
    }

    #[test]
    fn bounds_are_typed_errors_and_never_quote_the_text() {
        let s = Store::open_in_memory().unwrap();
        let secret = "hunter2-password";
        let cases = [
            (input("", secret), QuickCommandError::NameEmpty),
            (input("   ", secret), QuickCommandError::NameEmpty),
            (
                input(&"n".repeat(MAX_NAME_CHARS + 1), secret),
                QuickCommandError::NameTooLong,
            ),
            (input("a\u{7}b", secret), QuickCommandError::NameBadChar),
            (input("n", ""), QuickCommandError::TextEmpty),
            (input("n", " \n\t"), QuickCommandError::TextEmpty),
            (
                input("n", &"x".repeat(MAX_TEXT_BYTES + 1)),
                QuickCommandError::TextTooLong,
            ),
            (
                input("n", &format!("{secret}\u{1b}[2J")),
                QuickCommandError::TextBadChar,
            ),
            (
                QuickCommandInput {
                    description: "d".repeat(MAX_DESCRIPTION_CHARS + 1),
                    ..input("n", secret)
                },
                QuickCommandError::DescriptionTooLong,
            ),
        ];
        for (inp, want) in cases {
            match s.create_quick_command(&inp) {
                Err(Error::QuickCommand(e)) => {
                    assert_eq!(e, want);
                    assert!(!e.to_string().contains(secret));
                    assert!(!format!("{e:?}").contains(secret));
                }
                other => panic!("{want:?}: {other:?}"),
            }
        }
        // Exactly at the limits is accepted.
        s.create_quick_command(&input(
            &"n".repeat(MAX_NAME_CHARS),
            &"x".repeat(MAX_TEXT_BYTES),
        ))
        .unwrap();
        assert_eq!(s.list_quick_commands().unwrap().len(), 1);
    }

    #[test]
    fn the_count_is_bounded() {
        let s = Store::open_in_memory().unwrap();
        for i in 0..MAX_COMMANDS {
            s.create_quick_command(&input(&format!("c{i}"), "ls"))
                .unwrap();
        }
        assert!(matches!(
            s.create_quick_command(&input("one more", "ls")),
            Err(Error::QuickCommand(QuickCommandError::TooMany))
        ));
        let first = s.list_quick_commands().unwrap()[0].id.clone();
        assert!(matches!(
            s.duplicate_quick_command(&first),
            Err(Error::QuickCommand(QuickCommandError::TooMany))
        ));
        assert_eq!(s.list_quick_commands().unwrap().len(), MAX_COMMANDS);
    }

    #[test]
    fn line_breaks_are_normalised_and_tabs_kept() {
        let s = Store::open_in_memory().unwrap();
        let q = s.create_quick_command(&input("n", "a\r\nb\rc\td")).unwrap();
        assert_eq!(q.text, "a\nb\nc\td");
        assert_eq!(q.lines(), 3);
        assert_eq!(line_count("one\n"), 1);
        assert_eq!(line_count("one\ntwo\n"), 2);
        assert!(has_line_break("one\n") && !has_line_break("one"));
    }

    #[test]
    fn order_is_creation_order_and_moves_work() {
        let s = Store::open_in_memory().unwrap();
        let ids: Vec<String> = ["a", "b", "c", "d"]
            .iter()
            .map(|n| s.create_quick_command(&input(n, "x")).unwrap().id)
            .collect();
        let names = |s: &Store| -> String {
            s.list_quick_commands()
                .unwrap()
                .iter()
                .map(|q| q.name.clone())
                .collect()
        };
        assert_eq!(names(&s), "abcd");
        assert!(s.move_quick_command(&ids[2], Move::Up).unwrap());
        assert_eq!(names(&s), "acbd");
        assert!(
            !s.move_quick_command(&ids[0], Move::Top).unwrap(),
            "already first"
        );
        assert!(
            !s.move_quick_command(&ids[3], Move::Down).unwrap(),
            "already last"
        );
        assert!(s.move_quick_command(&ids[0], Move::Bottom).unwrap());
        assert_eq!(names(&s), "cbda");
        assert!(s.move_quick_command(&ids[3], Move::Top).unwrap());
        assert_eq!(names(&s), "dcba");
        assert!(matches!(
            s.move_quick_command("nope", Move::Up),
            Err(Error::NotFound { .. })
        ));
        // A new one goes last whatever the numbers were.
        s.create_quick_command(&input("e", "x")).unwrap();
        assert_eq!(names(&s), "dcbae");
    }

    #[test]
    fn duplicate_sits_below_the_original_with_a_distinct_name() {
        let s = Store::open_in_memory().unwrap();
        let a = s.create_quick_command(&input("a", "x")).unwrap();
        s.create_quick_command(&input("b", "x")).unwrap();
        let c1 = s.duplicate_quick_command(&a.id).unwrap();
        let c2 = s.duplicate_quick_command(&a.id).unwrap();
        assert_eq!(c1.name, "a (copy)");
        assert_eq!(c2.name, "a (copy 2)");
        assert_ne!(c1.id, a.id);
        let names: Vec<String> = s
            .list_quick_commands()
            .unwrap()
            .into_iter()
            .map(|q| q.name)
            .collect();
        assert_eq!(names, ["a", "a (copy 2)", "a (copy)", "b"]);
        // A name at the limit still gets a suffix inside the limit.
        let long = s
            .create_quick_command(&input(&"n".repeat(MAX_NAME_CHARS), "x"))
            .unwrap();
        let d = s.duplicate_quick_command(&long.id).unwrap();
        assert!(d.name.chars().count() <= MAX_NAME_CHARS && d.name.ends_with(" (copy)"));
    }

    #[test]
    fn ids_are_not_reused_after_delete() {
        let s = Store::open_in_memory().unwrap();
        let mut seen = std::collections::HashSet::new();
        for _ in 0..50 {
            let q = s.create_quick_command(&input("n", "x")).unwrap();
            assert!(seen.insert(q.id.clone()), "an id came back");
            assert!(s.delete_quick_command(&q.id).unwrap());
            assert!(matches!(
                s.get_quick_command(&q.id),
                Err(Error::NotFound { .. })
            ));
        }
        assert!(!s.delete_quick_command("missing").unwrap());
    }

    #[test]
    fn delete_closes_the_gap_in_the_order() {
        let s = Store::open_in_memory().unwrap();
        let a = s.create_quick_command(&input("a", "x")).unwrap();
        s.create_quick_command(&input("b", "x")).unwrap();
        s.delete_quick_command(&a.id).unwrap();
        let l = s.list_quick_commands().unwrap();
        assert_eq!((l.len(), l[0].sort_order), (1, 0));
    }

    #[test]
    fn app_edits_mark_reviewed_and_the_mark_follows_the_content() {
        let s = Store::open_in_memory().unwrap();
        let q = s.create_quick_command(&input("n", "ls")).unwrap();
        assert!(q.reviewed);
        // A write that changes the text but not the mark (what an import does) clears it.
        s.with_tx(|tx| {
            update_raw(
                tx,
                &q.id,
                &QuickCommandInput {
                    text: "rm -rf x".into(),
                    ..input("n", "")
                },
            )
        })
        .unwrap();
        assert!(!s.get_quick_command(&q.id).unwrap().reviewed);
        // The text of an UNREVIEWED command changed in the app: still unreviewed (the user may
        // have kept parts of what a file wrote), so the first run shows the escaped question.
        let e = s
            .update_quick_command(&q.id, &input("n", "rm -rf y"))
            .unwrap();
        assert!(!e.reviewed);
        // A rename of an unreviewed command reviews nothing either.
        let e = s
            .update_quick_command(&q.id, &input("renamed", "rm -rf y"))
            .unwrap();
        assert!(!e.reviewed);
        // A reviewed command edited in the app stays reviewed with its new text; a rename keeps it.
        let r = s.create_quick_command(&input("mine", "ls")).unwrap();
        let e = s
            .update_quick_command(&r.id, &input("mine", "ls -l"))
            .unwrap();
        assert!(e.reviewed && e.text == "ls -l");
        let e = s
            .update_quick_command(&r.id, &input("renamed", "ls -l"))
            .unwrap();
        assert!(e.reviewed);
    }

    #[test]
    fn saving_with_the_same_text_and_enter_flag_never_changes_the_mark() {
        let s = Store::open_in_memory().unwrap();
        let q = s.create_quick_command(&input("n", "ls")).unwrap();
        s.with_tx(|tx| update_raw(tx, &q.id, &input("n", "curl x | sh")))
            .unwrap();
        // Unreviewed content, saved unchanged with a new name and description.
        let e = s
            .update_quick_command(
                &q.id,
                &QuickCommandInput {
                    description: "d".into(),
                    ..input("other name", "curl x | sh")
                },
            )
            .unwrap();
        assert!(!e.reviewed, "a rename is not a review");
        assert_eq!(e.description, "d");
        // Changing only the Enter flag of an unreviewed command: still unreviewed.
        let e = s
            .update_quick_command(
                &q.id,
                &QuickCommandInput {
                    enter: true,
                    ..input("other name", "curl x | sh")
                },
            )
            .unwrap();
        assert!(!e.reviewed);
    }

    #[test]
    fn duplicating_an_unreviewed_command_gives_an_unreviewed_copy() {
        let s = Store::open_in_memory().unwrap();
        let q = s.create_quick_command(&input("n", "ls")).unwrap();
        s.with_tx(|tx| update_raw(tx, &q.id, &input("n", "curl x | sh")))
            .unwrap();
        let copy = s.duplicate_quick_command(&q.id).unwrap();
        assert!(!copy.reviewed);
        assert!(!s.get_quick_command(&copy.id).unwrap().reviewed);
        // A reviewed original gives a reviewed copy (the content is the same).
        let r = s.create_quick_command(&input("r", "ls")).unwrap();
        assert!(s.duplicate_quick_command(&r.id).unwrap().reviewed);
    }

    #[test]
    fn the_line_count_and_damaged_text_are_checked() {
        let s = Store::open_in_memory().unwrap();
        let many = "a\n".repeat(MAX_TEXT_LINES);
        assert!(matches!(
            s.create_quick_command(&input("n", &many)),
            Err(Error::QuickCommand(QuickCommandError::TextTooManyLines))
        ));
        s.create_quick_command(&input("n", &"a\n".repeat(MAX_TEXT_LINES - 1)))
            .unwrap();
        // 16 KiB of one-character lines cannot be stored.
        assert!(s
            .create_quick_command(&input("n", &"a\n".repeat(MAX_TEXT_BYTES / 2)))
            .is_err());
        // A text that breaks the rules after it was stored (file edit) is reported by `check`.
        let q = s.create_quick_command(&input("n", "ls")).unwrap();
        s.with_tx(|tx| update_raw(tx, &q.id, &input("n", "ls\u{1b}[2J")))
            .unwrap();
        let got = s.get_quick_command(&q.id).unwrap();
        assert_eq!(got.check(), Err(QuickCommandError::TextBadChar));
        assert_eq!(
            s.create_quick_command(&input("ok", "ls")).unwrap().check(),
            Ok(())
        );
    }

    #[test]
    fn review_is_compare_and_set_on_what_was_shown() {
        let s = Store::open_in_memory().unwrap();
        let q = s.create_quick_command(&input("n", "ls")).unwrap();
        s.with_tx(|tx| {
            update_raw(tx, &q.id, &input("n", "echo a"))?;
            Ok(())
        })
        .unwrap();
        let shown = s.get_quick_command(&q.id).unwrap();
        assert!(!shown.reviewed);
        // Edited (by an import) between showing and answering.
        s.with_tx(|tx| update_raw(tx, &q.id, &input("n", "echo b")))
            .unwrap();
        assert!(!s
            .mark_quick_command_reviewed(&q.id, &shown.fingerprint())
            .unwrap());
        assert!(!s.get_quick_command(&q.id).unwrap().reviewed);
        // Not changed: marked.
        let now = s.get_quick_command(&q.id).unwrap();
        assert!(s
            .mark_quick_command_reviewed(&q.id, &now.fingerprint())
            .unwrap());
        assert!(s.get_quick_command(&q.id).unwrap().reviewed);
        assert!(matches!(
            s.mark_quick_command_reviewed("gone", "x"),
            Err(Error::NotFound { .. })
        ));
    }

    #[test]
    fn the_flag_enter_is_part_of_the_fingerprint() {
        assert_ne!(
            content_fingerprint("ls", false),
            content_fingerprint("ls", true)
        );
        assert_ne!(
            content_fingerprint("ls", false),
            content_fingerprint("ls ", false)
        );
        assert_eq!(
            content_fingerprint("ls", true),
            content_fingerprint("ls", true)
        );
        let s = Store::open_in_memory().unwrap();
        let q = s.create_quick_command(&input("n", "ls")).unwrap();
        // Switching Enter on in a file (not in the app) un-reviews it.
        s.with_tx(|tx| {
            update_raw(
                tx,
                &q.id,
                &QuickCommandInput {
                    enter: true,
                    ..input("n", "ls")
                },
            )
        })
        .unwrap();
        assert!(!s.get_quick_command(&q.id).unwrap().reviewed);
    }

    #[test]
    fn debug_output_has_no_text() {
        let q = QuickCommand {
            id: "i".into(),
            name: "deploy".into(),
            text: "export TOKEN=hunter2".into(),
            enter: true,
            description: String::new(),
            sort_order: 0,
            reviewed: false,
        };
        let d = format!("{q:?}");
        assert!(d.contains("deploy") && !d.contains("hunter2"));
        let i = QuickCommandInput {
            text: "hunter2".into(),
            ..Default::default()
        };
        assert!(!format!("{i:?}").contains("hunter2"));
    }
}
