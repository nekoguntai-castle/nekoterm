//! Quick commands: saved snippets of text that the app sends to the active terminal.
//!
//! A quick command is an id, a name, the text (several lines allowed), a flag "press Enter at the
//! end", an optional description, an optional folder name, an optional bookmark scope, and a
//! position in the list.
//!
//! ## Placeholders
//!
//! Command text may include `{{name}}` or `{{name=default}}` placeholders. When present, the app
//! prompts for each unique variable (preserving first-occurrence order) before sending.
//! Escapes: `{{{{` produces a literal `{{` and `}}}}` produces a literal `}}`. Backslashes are
//! always preserved verbatim (so Windows paths like `C:\{{dir}}` work naturally). Unclosed `{{`
//! or `{{` spanning a line break is treated as literal text.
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

use std::collections::HashMap;
use std::fmt;

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{Error, Result};
use crate::store::Store;
use crate::theme::optional;
use crate::util::{new_id, now_ms, valid_id};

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
/// Longest folder name, in characters.
pub const MAX_FOLDER_CHARS: usize = 80;
/// Longest placeholder variable name, in characters.
pub const MAX_VAR_NAME_CHARS: usize = 64;
/// Most unique placeholder variables allowed in one command.
pub const MAX_VARS_PER_COMMAND: usize = 50;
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
    #[error("the folder of a quick command can have at most {MAX_FOLDER_CHARS} characters")]
    FolderTooLong,
    #[error("the folder of a quick command cannot contain control characters")]
    FolderBadChar,
    #[error("the bookmark scope id of a quick command is not valid")]
    BookmarkInvalid,
    #[error("a quick command can have at most {MAX_VARS_PER_COMMAND} variables")]
    TooManyVars,
    #[error("there can be at most {MAX_COMMANDS} quick commands")]
    TooMany,
    /// What is stored now, read inside the failed compare-and-set transaction (so a caller can
    /// ask and rebase on exactly the row that was compared). Its text is never printed.
    #[error("this quick command was changed somewhere else since this list was read")]
    ChangedMeanwhile(Box<QuickCommandInput>),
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
    /// Optional folder name (`""` = unfiled).
    #[serde(default)]
    pub folder: String,
    /// Optional bookmark id this command is scoped to (`None` = global).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bookmark_id: Option<String>,
    /// Position in the list (smaller first). An import assigns its own.
    #[serde(default)]
    pub sort_order: i64,
    /// The user has looked at exactly this content. Not part of a file: never exported, never
    /// read from an import.
    #[serde(skip)]
    pub reviewed: bool,
}

/// The name, metadata and size, never the text.
impl fmt::Debug for QuickCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuickCommand")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("text_bytes", &self.text.len())
            .field("enter", &self.enter)
            .field("folder", &self.folder)
            .field("bookmark_id", &self.bookmark_id)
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
    pub folder: String,
    pub bookmark_id: Option<String>,
}

impl QuickCommandInput {
    /// The editable fields of a stored command.
    pub fn of(q: &QuickCommand) -> Self {
        Self {
            name: q.name.clone(),
            text: q.text.clone(),
            enter: q.enter,
            description: q.description.clone(),
            folder: q.folder.clone(),
            bookmark_id: q.bookmark_id.clone(),
        }
    }
}

impl fmt::Debug for QuickCommandInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuickCommandInput")
            .field("name", &self.name)
            .field("text_bytes", &self.text.len())
            .field("enter", &self.enter)
            .field("folder", &self.folder)
            .field("bookmark_id", &self.bookmark_id)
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

/// A `{{name}}` or `{{name=default}}` placeholder extracted from quick-command text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placeholder {
    pub name: String,
    pub default: Option<String>,
}

/// Piece of a parsed quick-command template.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TemplateToken {
    Literal(String),
    Var {
        name: String,
        default: Option<String>,
    },
}

/// Strip all control characters (including CR, LF, TAB, ESC) from a placeholder input or default
/// value so single-line placeholder inputs cannot inject newlines or terminal escape sequences.
pub fn sanitize_var_value(value: &str) -> String {
    value.chars().filter(|c| !c.is_control()).collect()
}

fn valid_var_name(name: &str) -> bool {
    !name.is_empty()
        && name.chars().count() <= MAX_VAR_NAME_CHARS
        && !name.chars().any(|c| c.is_control() || c == '{' || c == '}')
}

enum TemplatePiece<'a> {
    Literal(&'a str),
    Var {
        name: &'a str,
        default: Option<String>,
    },
}

/// Visit template tokens in `text` without allocating the full token list upfront.
fn visit_template(
    text: &str,
    mut f: impl FnMut(TemplatePiece<'_>) -> std::ops::ControlFlow<()>,
) -> std::ops::ControlFlow<()> {
    let mut rest = text;
    while !rest.is_empty() {
        if let Some(tail) = rest.strip_prefix("{{{{") {
            f(TemplatePiece::Literal("{{"))?;
            rest = tail;
            continue;
        }
        if let Some(tail) = rest.strip_prefix("}}}}") {
            f(TemplatePiece::Literal("}}"))?;
            rest = tail;
            continue;
        }
        if let Some(after_open) = rest.strip_prefix("{{") {
            if let Some((name, default, tail)) = try_parse_var_ref(after_open) {
                f(TemplatePiece::Var { name, default })?;
                rest = tail;
                continue;
            }
        }
        // Consume one char and any following literal bytes up to the next '{' or '}'.
        let first_len = rest.chars().next().map_or(0, char::len_utf8);
        let next_brace = rest[first_len..]
            .find(['{', '}'])
            .map_or(rest.len(), |i| first_len + i);
        f(TemplatePiece::Literal(&rest[..next_brace]))?;
        rest = &rest[next_brace..];
    }
    std::ops::ControlFlow::Continue(())
}

/// Tokenise `text` into literal chunks (with `{{{{` unescaped to `{{` and `}}}}` to `}}`) and
/// valid `{{name}}` / `{{name=default}}` placeholders.
///
/// Rules:
/// - `{{{{` emits literal `{{` and `}}}}` emits literal `}}`. Backslashes are preserved verbatim.
/// - `{{name}}` or `{{name=default}}` must close with `}}` on the same line (before `\n`, `\r`, or
///   another `{{`), with a trimmed non-empty name of at most [`MAX_VAR_NAME_CHARS`] characters and
///   no control characters or `{` / `}`. Invalid or unclosed `{{` sequences stay literal text.
pub fn tokenize_template(text: &str) -> Vec<TemplateToken> {
    let mut out: Vec<TemplateToken> = Vec::new();
    let mut lit = String::new();
    let _ = visit_template(text, |piece| {
        match piece {
            TemplatePiece::Literal(s) => lit.push_str(s),
            TemplatePiece::Var { name, default } => {
                if !lit.is_empty() {
                    out.push(TemplateToken::Literal(std::mem::take(&mut lit)));
                }
                out.push(TemplateToken::Var {
                    name: name.to_string(),
                    default,
                });
            }
        }
        std::ops::ControlFlow::Continue(())
    });
    if !lit.is_empty() {
        out.push(TemplateToken::Literal(lit));
    }
    out
}

fn try_parse_var_ref(after_open: &str) -> Option<(&str, Option<String>, &str)> {
    // Must close before a line break or another `{{`.
    let close = after_open.find("}}")?;
    let inner = &after_open[..close];
    if inner.contains(['\n', '\r']) || inner.contains("{{") {
        return None;
    }
    let (raw_name, raw_default) = match inner.split_once('=') {
        Some((n, d)) => (n, Some(d)),
        None => (inner, None),
    };
    let name = raw_name.trim();
    if !valid_var_name(name) {
        return None;
    }
    let default = raw_default.map(sanitize_var_value);
    Some((name, default, &after_open[close + 2..]))
}

/// Unique placeholders in `text`, in order of first occurrence. Repeated occurrences of the same
/// variable name are deduplicated; if the first occurrence had no default and a later one has a
/// default, the default is preserved.
pub fn parse_placeholders(text: &str) -> Vec<Placeholder> {
    let mut out: Vec<Placeholder> = Vec::new();
    let mut index_by_name: HashMap<String, usize> = HashMap::new();
    for tok in tokenize_template(text) {
        if let TemplateToken::Var { name, default } = tok {
            if let Some(&ix) = index_by_name.get(&name) {
                if out[ix].default.is_none() && default.is_some() {
                    out[ix].default = default;
                }
            } else {
                index_by_name.insert(name.clone(), out.len());
                out.push(Placeholder { name, default });
            }
        }
    }
    out
}

/// Whether `text` contains at least one `{{name}}` / `{{name=default}}` placeholder.
pub fn has_placeholders(text: &str) -> bool {
    let mut found = false;
    let _ = visit_template(text, |piece| {
        if matches!(piece, TemplatePiece::Var { .. }) {
            found = true;
            std::ops::ControlFlow::Break(())
        } else {
            std::ops::ControlFlow::Continue(())
        }
    });
    found
}

fn push_str_bounded(
    out: &mut String,
    s: &str,
    limit: usize,
) -> std::result::Result<(), QuickCommandError> {
    if out.len().saturating_add(s.len()) > limit {
        return Err(QuickCommandError::TextTooLong);
    }
    out.push_str(s);
    Ok(())
}

/// Substitute `values` into `text`, sanitizing variable values and unescaping `{{{{` / `}}}}` to
/// `{{` / `}}`. Missing keys fall back to the placeholder's default (or `""` if none).
/// Returns [`QuickCommandError::TextTooLong`] as soon as the accumulated output exceeds
/// [`MAX_TEXT_BYTES`], without allocating beyond that bound.
pub fn substitute_placeholders_bounded(
    text: &str,
    values: &HashMap<String, String>,
) -> std::result::Result<String, QuickCommandError> {
    let mut out = String::with_capacity(text.len().min(MAX_TEXT_BYTES));
    let flow = visit_template(text, |piece| match piece {
        TemplatePiece::Literal(s) => {
            if push_str_bounded(&mut out, s, MAX_TEXT_BYTES).is_err() {
                std::ops::ControlFlow::Break(())
            } else {
                std::ops::ControlFlow::Continue(())
            }
        }
        TemplatePiece::Var { name, default } => {
            if let Some(v) = values.get(name) {
                for ch in v.chars().filter(|c| !c.is_control()) {
                    if out.len().saturating_add(ch.len_utf8()) > MAX_TEXT_BYTES {
                        return std::ops::ControlFlow::Break(());
                    }
                    out.push(ch);
                }
            } else if let Some(d) = default {
                if push_str_bounded(&mut out, &d, MAX_TEXT_BYTES).is_err() {
                    return std::ops::ControlFlow::Break(());
                }
            }
            std::ops::ControlFlow::Continue(())
        }
    });
    if flow.is_break() {
        Err(QuickCommandError::TextTooLong)
    } else {
        Ok(out)
    }
}

/// Substitute `values` into `text`, sanitizing variable values and unescaping `{{{{` / `}}}}` to
/// `{{` / `}}`. Missing keys fall back to the placeholder's default (or `""` if none).
/// Output is bounded to [`MAX_TEXT_BYTES`] (truncated at a character boundary if exceeded).
pub fn substitute_placeholders(text: &str, values: &HashMap<String, String>) -> String {
    match substitute_placeholders_bounded(text, values) {
        Ok(s) => s,
        Err(_) => {
            let mut out = String::with_capacity(MAX_TEXT_BYTES);
            let _ = visit_template(text, |piece| {
                let push_chars = |out: &mut String, s: &str, filter_ctl: bool| {
                    for ch in s.chars() {
                        if filter_ctl && ch.is_control() {
                            continue;
                        }
                        if out.len() + ch.len_utf8() > MAX_TEXT_BYTES {
                            return std::ops::ControlFlow::Break(());
                        }
                        out.push(ch);
                    }
                    std::ops::ControlFlow::Continue(())
                };
                match piece {
                    TemplatePiece::Literal(s) => push_chars(&mut out, s, false),
                    TemplatePiece::Var { name, default } => {
                        if let Some(v) = values.get(name) {
                            push_chars(&mut out, v, true)
                        } else if let Some(d) = default {
                            push_chars(&mut out, &d, false)
                        } else {
                            std::ops::ControlFlow::Continue(())
                        }
                    }
                }
            });
            out
        }
    }
}

/// Check resolved command text (after placeholder substitution): byte limit, line count, and
/// allowed characters (printable, tabs, and `\n` line breaks). Unlike [`check_text`], this does
/// not enforce [`MAX_VARS_PER_COMMAND`] because resolved output may legitimately contain literal
/// `{{...}}` tokens from escaped braces or user-entered Go/Jinja templates.
pub fn check_resolved_text(text: &str) -> std::result::Result<(), QuickCommandError> {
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

/// The rules for a text that is stored as it is (already normalised to `\n`): size, line count,
/// variable count, and no control character but line break and tab. Run again on text read back
/// from the database, which a file edit or a damaged profile could have changed behind the app's
/// back.
pub fn check_text(text: &str) -> std::result::Result<(), QuickCommandError> {
    check_resolved_text(text)?;
    if parse_placeholders(text).len() > MAX_VARS_PER_COMMAND {
        return Err(QuickCommandError::TooManyVars);
    }
    Ok(())
}

impl QuickCommandInput {
    /// Check the limits and normalise (names, descriptions, and folders trimmed, `\r\n` and `\r`
    /// in the text become `\n`, empty bookmark scope becomes `None`). Returns the cleaned input.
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
        let folder = self.folder.trim().to_string();
        if folder.chars().count() > MAX_FOLDER_CHARS {
            return Err(QuickCommandError::FolderTooLong);
        }
        if folder.chars().any(bad_char) {
            return Err(QuickCommandError::FolderBadChar);
        }
        let bookmark_id = self
            .bookmark_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if let Some(ref bid) = bookmark_id {
            if !valid_id(bid) {
                return Err(QuickCommandError::BookmarkInvalid);
            }
        }
        Ok(QuickCommandInput {
            name,
            text,
            enter: self.enter,
            description,
            folder,
            bookmark_id,
        })
    }
}

// ---- raw access (shared with the importer; callers hold a transaction) --------------------

macro_rules! cols {
    () => {
        "id, name, text, enter, description, folder, bookmark_id, sort_order, reviewed_fp"
    };
}

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<QuickCommand> {
    let mut q = QuickCommand {
        id: r.get(0)?,
        name: r.get(1)?,
        text: r.get(2)?,
        enter: r.get::<_, i64>(3)? != 0,
        description: r.get(4)?,
        folder: r.get(5)?,
        bookmark_id: r.get(6)?,
        sort_order: r.get(7)?,
        reviewed: false,
    };
    let fp: Option<String> = r.get(8)?;
    q.reviewed = fp.as_deref() == Some(q.fingerprint().as_str());
    Ok(q)
}

pub(crate) fn bookmark_exists_raw(c: &Connection, id: &str) -> Result<bool> {
    Ok(optional(c.query_row("SELECT 1 FROM bookmarks WHERE id = ?1", [id], |_| Ok(())))?.is_some())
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
        "INSERT INTO quick_commands(id, name, text, enter, description, folder, bookmark_id, sort_order, reviewed_fp, created_at, updated_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?10)",
    )?
    .execute(params![
        q.id,
        q.name,
        q.text,
        i64::from(q.enter),
        q.description,
        q.folder,
        q.bookmark_id,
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
            "UPDATE quick_commands SET name = ?2, text = ?3, enter = ?4, description = ?5, folder = ?6, bookmark_id = ?7, updated_at = ?8 WHERE id = ?1",
        )?
        .execute(params![
            id,
            v.name,
            v.text,
            i64::from(v.enter),
            v.description,
            v.folder,
            v.bookmark_id,
            now_ms()
        ])?;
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
        let q = self.with_tx(|tx| {
            if let Some(ref bid) = v.bookmark_id {
                if !bookmark_exists_raw(tx, bid)? {
                    return Err(Error::not_found("bookmark", bid));
                }
            }
            let q = QuickCommand {
                id: new_id(),
                name: v.name,
                text: v.text,
                enter: v.enter,
                description: v.description,
                folder: v.folder,
                bookmark_id: v.bookmark_id,
                sort_order: next_order(tx)?,
                reviewed: true,
            };
            insert_raw(tx, &q, true)?;
            Ok(q)
        })?;
        self.notify_event(&crate::store::StoreEvent::QuickCommands);
        Ok(q)
    }

    /// Edit a command. Saving never counts as a review of what it did not change: when the text
    /// and the Enter flag are as they were, the reviewed mark is left exactly as it was (a rename,
    /// folder change, scope change, or a new description reviews nothing). When they change, the new
    /// content is reviewed only if the command was reviewed before (the user typed the new text over
    /// text they had accepted); an unreviewed command (from an import) stays unreviewed, so its
    /// first run shows the escaped question, as the user cannot be assumed to have read what they
    /// kept.
    pub fn update_quick_command(
        &self,
        id: &str,
        input: &QuickCommandInput,
    ) -> Result<QuickCommand> {
        let v = input.validated()?;
        let q = self.with_tx(|tx| {
            if let Some(ref bid) = v.bookmark_id {
                if !bookmark_exists_raw(tx, bid)? {
                    return Err(Error::not_found("bookmark", bid));
                }
            }
            let old = get_raw(tx, id)?.ok_or_else(|| Error::not_found("quick command", id))?;
            update_raw(tx, id, &v)?;
            if (old.text != v.text || old.enter != v.enter) && old.reviewed {
                set_reviewed(tx, id, Some(content_fingerprint(&v.text, v.enter)))?;
            }
            get_raw(tx, id)?.ok_or_else(|| Error::not_found("quick command", id))
        })?;
        self.notify_event(&crate::store::StoreEvent::QuickCommands);
        Ok(q)
    }

    /// [`Self::update_quick_command`] only when the stored command still has the fields the editor
    /// loaded (`expected`); otherwise [`QuickCommandError::ChangedMeanwhile`] and nothing is
    /// written. The check and the write are one transaction, so a pull or another window that
    /// saved in between is never replaced unseen.
    pub fn update_quick_command_if_unchanged(
        &self,
        id: &str,
        expected: &QuickCommandInput,
        input: &QuickCommandInput,
    ) -> Result<QuickCommand> {
        let v = input.validated()?;
        let q = self.with_tx(|tx| {
            if let Some(ref bid) = v.bookmark_id {
                if !bookmark_exists_raw(tx, bid)? {
                    return Err(Error::not_found("bookmark", bid));
                }
            }
            let old = get_raw(tx, id)?.ok_or_else(|| Error::not_found("quick command", id))?;
            if old.name != expected.name
                || old.text != expected.text
                || old.enter != expected.enter
                || old.description != expected.description
                || old.folder != expected.folder
                || old.bookmark_id != expected.bookmark_id
            {
                return Err(
                    QuickCommandError::ChangedMeanwhile(Box::new(QuickCommandInput::of(&old)))
                        .into(),
                );
            }
            update_raw(tx, id, &v)?;
            if (old.text != v.text || old.enter != v.enter) && old.reviewed {
                set_reviewed(tx, id, Some(content_fingerprint(&v.text, v.enter)))?;
            }
            get_raw(tx, id)?.ok_or_else(|| Error::not_found("quick command", id))
        })?;
        self.notify_event(&crate::store::StoreEvent::QuickCommands);
        Ok(q)
    }

    /// A copy placed right after the original ("name (copy)"). It is as reviewed as the original
    /// was (the content is the same).
    pub fn duplicate_quick_command(&self, id: &str) -> Result<QuickCommand> {
        let copy = self.with_tx(|tx| {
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
        })?;
        self.notify_event(&crate::store::StoreEvent::QuickCommands);
        Ok(copy)
    }

    /// Delete a command. Returns whether it existed. Its id is never given out again.
    pub fn delete_quick_command(&self, id: &str) -> Result<bool> {
        let deleted = self.with_tx(|tx| {
            let n = tx
                .prepare_cached("DELETE FROM quick_commands WHERE id = ?1")?
                .execute([id])?;
            if n > 0 {
                renumber(tx)?;
            }
            Ok(n > 0)
        })?;
        if deleted {
            self.notify_event(&crate::store::StoreEvent::QuickCommands);
        }
        Ok(deleted)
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
    fn stale_quick_command_save_is_a_conflict() {
        let s = Store::open_in_memory().unwrap();
        let q = s
            .create_quick_command(&input("Deploy", "make deploy"))
            .unwrap();
        // The editor loaded this row.
        let loaded = QuickCommandInput::of(&q);
        // Another window (or a pull) saves newer text meanwhile.
        s.update_quick_command(&q.id, &input("Deploy", "make deploy-prod"))
            .unwrap();
        let err = s
            .update_quick_command_if_unchanged(&q.id, &loaded, &input("Deploy", "make deploy-x"))
            .unwrap_err();
        // The error carries the row as it was inside the transaction.
        let Error::QuickCommand(QuickCommandError::ChangedMeanwhile(now)) = err else {
            panic!("expected ChangedMeanwhile, got {err:?}");
        };
        assert_eq!(now.text, "make deploy-prod");
        assert_eq!(s.get_quick_command(&q.id).unwrap().text, "make deploy-prod");
        // Rebased on that snapshot, the save goes through.
        let saved = s
            .update_quick_command_if_unchanged(&q.id, &now, &input("Deploy", "make deploy-x"))
            .unwrap();
        assert_eq!(saved.text, "make deploy-x");
    }

    #[test]
    fn a_third_change_before_the_second_save_asks_again() {
        let s = Store::open_in_memory().unwrap();
        let q = s.create_quick_command(&input("Deploy", "v1")).unwrap();
        let loaded = QuickCommandInput::of(&q);
        s.update_quick_command(&q.id, &input("Deploy", "v2"))
            .unwrap();
        let Error::QuickCommand(QuickCommandError::ChangedMeanwhile(now)) = s
            .update_quick_command_if_unchanged(&q.id, &loaded, &input("Deploy", "mine"))
            .unwrap_err()
        else {
            panic!("first save must ask");
        };
        // Someone changes it again after the editor was rebased on v2.
        s.update_quick_command(&q.id, &input("Deploy", "v3"))
            .unwrap();
        let Error::QuickCommand(QuickCommandError::ChangedMeanwhile(newest)) = s
            .update_quick_command_if_unchanged(&q.id, &now, &input("Deploy", "mine"))
            .unwrap_err()
        else {
            panic!("second save must ask again");
        };
        assert_eq!(newest.text, "v3");
        assert_eq!(s.get_quick_command(&q.id).unwrap().text, "v3");
    }

    #[test]
    fn a_command_deleted_meanwhile_is_not_recreated_by_the_second_save() {
        let s = Store::open_in_memory().unwrap();
        let q = s.create_quick_command(&input("Deploy", "v1")).unwrap();
        let loaded = QuickCommandInput::of(&q);
        s.delete_quick_command(&q.id).unwrap();
        let err = s
            .update_quick_command_if_unchanged(&q.id, &loaded, &input("Deploy", "mine"))
            .unwrap_err();
        assert!(matches!(err, Error::NotFound { .. }), "{err:?}");
        assert!(s.list_quick_commands().unwrap().is_empty());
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
            folder: String::new(),
            bookmark_id: None,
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

    #[test]
    fn placeholders_parse_deduplicate_and_preserve_first_order() {
        let cmd = "ssh {{user=root}}@{{host}} -p {{port=22}} && echo {{user}} {{host=fallback}}";
        let vars = parse_placeholders(cmd);
        assert_eq!(
            vars,
            vec![
                Placeholder {
                    name: "user".into(),
                    default: Some("root".into()),
                },
                Placeholder {
                    name: "host".into(),
                    default: Some("fallback".into()),
                },
                Placeholder {
                    name: "port".into(),
                    default: Some("22".into()),
                },
            ]
        );
        assert!(has_placeholders(cmd));

        let mut vals = HashMap::new();
        vals.insert("user".into(), "deploy".into());
        vals.insert("host".into(), "10.0.0.5".into());
        // port omitted -> uses default "22"
        assert_eq!(
            substitute_placeholders(cmd, &vals),
            "ssh deploy@10.0.0.5 -p 22 && echo deploy 10.0.0.5"
        );
    }

    #[test]
    fn placeholders_escape_and_reject_invalid_syntax() {
        // Escaped braces {{{{ and }}}} produce literal {{ and }} and do not trigger prompts.
        assert!(!has_placeholders(
            r"docker inspect -f '{{{{.State.Running}}}}'"
        ));
        assert!(has_placeholders(
            r"docker inspect -f '{{{{.State.Running}}}}' {{id}}"
        ));
        let vars = parse_placeholders(r"docker inspect -f '{{{{.State.Running}}}}' {{{{.Id}}}}");
        assert!(vars.is_empty());
        assert_eq!(
            substitute_placeholders_bounded(
                r"docker inspect -f '{{{{.State.Running}}}}' {{{{.Id}}}}",
                &HashMap::new()
            )
            .unwrap(),
            "docker inspect -f '{{.State.Running}}' {{.Id}}"
        );
        assert_eq!(
            substitute_placeholders("{{{{foo}}}}", &HashMap::new()),
            "{{foo}}"
        );
        // Windows backslash paths immediately before {{var}} parse the variable cleanly.
        let win_vars = parse_placeholders(r"C:\{{dir}}\file && \\server\{{share}}");
        assert_eq!(
            win_vars,
            vec![
                Placeholder {
                    name: "dir".into(),
                    default: None,
                },
                Placeholder {
                    name: "share".into(),
                    default: None,
                },
            ]
        );
        let mut win_vals = HashMap::new();
        win_vals.insert("dir".into(), "Users\\ops".into());
        win_vals.insert("share".into(), "logs".into());
        assert_eq!(
            substitute_placeholders_bounded(r"C:\{{dir}}\file && \\server\{{share}}", &win_vals)
                .unwrap(),
            r"C:\Users\ops\file && \\server\logs"
        );
        // Backslashes not preceding {{ stay verbatim.
        assert_eq!(
            substitute_placeholders(r"printf 'a\nb' {{x=1}}", &HashMap::new()),
            r"printf 'a\nb' 1"
        );
        // Unclosed or newline-spanning braces stay literal.
        assert!(!has_placeholders("echo {{unclosed"));
        assert!(!has_placeholders("echo {{a\nb}}"));
        assert!(!has_placeholders("echo {{   }}"));
        assert!(!has_placeholders("echo {{a{b}}"));
    }

    #[test]
    fn substitute_placeholders_bounded_stops_at_limit_and_check_resolved_allows_many_literal_tokens(
    ) {
        // Repeated {{a}} with huge input returns TextTooLong without huge allocation.
        let template = "{{a}}".repeat(2000);
        let mut vals = HashMap::new();
        vals.insert("a".into(), "x".repeat(1000));
        assert_eq!(
            substitute_placeholders_bounded(&template, &vals),
            Err(QuickCommandError::TextTooLong)
        );
        // Huge single variable value also returns TextTooLong immediately.
        let mut huge = HashMap::new();
        huge.insert("a".into(), "y".repeat(MAX_TEXT_BYTES + 100));
        assert_eq!(
            substitute_placeholders_bounded("echo {{a}}", &huge),
            Err(QuickCommandError::TextTooLong)
        );

        // Resolved output containing >50 {{...}} tokens (from escaped braces or user-entered
        // Go/Jinja template text) passes check_resolved_text cleanly.
        let escaped_many = (0..60)
            .map(|i| format!("{{{{{{{{v{i}}}}}}}}}"))
            .collect::<Vec<_>>()
            .join(" ");
        // The template itself has 0 placeholder variables, and resolved output has 60 literal {{vN}}.
        assert!(check_text(&escaped_many).is_ok());
        let resolved_escaped =
            substitute_placeholders_bounded(&escaped_many, &HashMap::new()).unwrap();
        assert!(check_resolved_text(&resolved_escaped).is_ok());

        // Also user-entered literal {{vN}} via a single placeholder variable.
        let user_tpl = (0..60)
            .map(|i| format!("{{{{k{i}}}}}"))
            .collect::<Vec<_>>()
            .join(" ");
        let mut user_vals = HashMap::new();
        user_vals.insert("tpl".into(), user_tpl);
        let resolved_user = substitute_placeholders_bounded("echo {{tpl}}", &user_vals).unwrap();
        assert!(check_resolved_text(&resolved_user).is_ok());
    }

    #[test]
    fn placeholder_values_strip_control_chars_and_newlines() {
        let mut vals = HashMap::new();
        vals.insert("msg".into(), "hello\nrm -rf /\r\x1b[2J".into());
        assert_eq!(
            substitute_placeholders("echo {{msg}}", &vals),
            "echo hellorm -rf /[2J"
        );
    }

    #[test]
    fn folder_and_bookmark_scope_round_trip_and_unscope_on_bookmark_delete() {
        let s = Store::open_in_memory().unwrap();
        let mut bm =
            crate::model::Bookmark::new("srv", crate::model::Session::Local(Default::default()));
        bm.id = "bm-1".into();
        s.create_bookmark(bm).unwrap();

        let q = s
            .create_quick_command(&QuickCommandInput {
                name: "restart".into(),
                text: "systemctl restart app".into(),
                enter: true,
                description: "restart service".into(),
                folder: "  Ops  ".into(),
                bookmark_id: Some("bm-1".into()),
            })
            .unwrap();
        assert_eq!(q.folder, "Ops");
        assert_eq!(q.bookmark_id.as_deref(), Some("bm-1"));

        // Duplicating preserves folder and bookmark scope.
        let copy = s.duplicate_quick_command(&q.id).unwrap();
        assert_eq!(copy.folder, "Ops");
        assert_eq!(copy.bookmark_id.as_deref(), Some("bm-1"));

        // Non-existent bookmark scope is rejected cleanly.
        let err = s.create_quick_command(&QuickCommandInput {
            name: "bad".into(),
            text: "ls".into(),
            bookmark_id: Some("missing-bm".into()),
            ..Default::default()
        });
        assert!(matches!(err, Err(Error::NotFound { .. })));

        // Deleting the bookmark unscopes the quick commands (ON DELETE SET NULL).
        s.delete_bookmark("bm-1").unwrap();
        let after = s.get_quick_command(&q.id).unwrap();
        assert_eq!(after.bookmark_id, None);
        assert_eq!(after.folder, "Ops");
    }
}
