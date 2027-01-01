//! Machine-local saved serial macros (`serial_macros`, SQLite migration v14).
//!
//! Security & privacy invariants:
//! * Strictly machine-local (not synced or exported) and never saved from Private tabs (enforced in
//!   `StreamView`).
//! * Bounded: at most [`MAX_MACROS`] saved macros, name capped at [`MAX_MACRO_NAME_CHARS`] chars
//!   without control characters, payload capped at [`MAX_MACRO_PAYLOAD_BYTES`] bytes.
//! * `Debug` implementations on [`SerialMacro`] and [`SerialMacroInput`] redact `payload` and
//!   report only `payload_len`.

use std::fmt;

use rusqlite::params;
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::store::Store;
use crate::theme::optional;
use crate::util::{has_control_chars, new_id, now_ms, valid_id};

/// Maximum number of saved serial macros stored locally.
pub const MAX_MACROS: usize = 200;
/// Maximum character length of a macro name.
pub const MAX_MACRO_NAME_CHARS: usize = 64;
/// Maximum byte length of a stored macro payload (8 KiB).
pub const MAX_MACRO_PAYLOAD_BYTES: usize = 8192;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SerialMacroKind {
    #[default]
    Hex,
    Text,
}

impl SerialMacroKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SerialMacroKind::Hex => "hex",
            SerialMacroKind::Text => "text",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s {
            "hex" => Some(SerialMacroKind::Hex),
            "text" => Some(SerialMacroKind::Text),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SerialMacroSuffix {
    #[default]
    None,
    Cr,
    Lf,
    CrLf,
    Crc16Modbus,
    Xor8,
}

impl SerialMacroSuffix {
    pub fn as_str(self) -> &'static str {
        match self {
            SerialMacroSuffix::None => "none",
            SerialMacroSuffix::Cr => "cr",
            SerialMacroSuffix::Lf => "lf",
            SerialMacroSuffix::CrLf => "crlf",
            SerialMacroSuffix::Crc16Modbus => "crc16_modbus",
            SerialMacroSuffix::Xor8 => "xor8",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s {
            "none" => Some(SerialMacroSuffix::None),
            "cr" => Some(SerialMacroSuffix::Cr),
            "lf" => Some(SerialMacroSuffix::Lf),
            "crlf" => Some(SerialMacroSuffix::CrLf),
            "crc16_modbus" => Some(SerialMacroSuffix::Crc16Modbus),
            "xor8" => Some(SerialMacroSuffix::Xor8),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SerialMacroError {
    #[error("macro name cannot be empty")]
    NameEmpty,
    #[error("macro name exceeds {MAX_MACRO_NAME_CHARS} characters")]
    NameTooLong,
    #[error("macro name cannot contain control characters")]
    NameInvalid,
    #[error("macro payload cannot be empty")]
    PayloadEmpty,
    #[error("macro payload exceeds {MAX_MACRO_PAYLOAD_BYTES} bytes")]
    PayloadTooLong,
    #[error("macro payload is not valid hex")]
    InvalidHex,
    #[error("macro payload contains disallowed control characters")]
    InvalidText,
    #[error("invalid bookmark reference")]
    BookmarkInvalid,
    #[error("there can be at most {MAX_MACROS} saved serial macros")]
    TooMany,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SerialMacro {
    pub id: String,
    pub name: String,
    pub kind: SerialMacroKind,
    pub payload: String,
    pub suffix: SerialMacroSuffix,
    pub bookmark_id: Option<String>,
    pub sort_order: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

impl fmt::Debug for SerialMacro {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SerialMacro")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("payload_len", &self.payload.len())
            .field("suffix", &self.suffix)
            .field("bookmark_id", &self.bookmark_id)
            .field("sort_order", &self.sort_order)
            .finish()
    }
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct SerialMacroInput {
    pub name: String,
    pub kind: SerialMacroKind,
    pub payload: String,
    pub suffix: SerialMacroSuffix,
    pub bookmark_id: Option<String>,
    pub sort_order: i64,
}

impl fmt::Debug for SerialMacroInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SerialMacroInput")
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("payload_len", &self.payload.len())
            .field("suffix", &self.suffix)
            .field("bookmark_id", &self.bookmark_id)
            .field("sort_order", &self.sort_order)
            .finish()
    }
}

fn is_hex_sep(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b',' | b':' | b'-' | b';')
}

fn validate_hex_syntax(input: &str) -> bool {
    let bytes = input.as_bytes();
    let mut count = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && is_hex_sep(bytes[i]) {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        if bytes[i] == b'\\' {
            if i + 3 >= bytes.len()
                || !matches!(bytes[i + 1], b'x' | b'X')
                || !bytes[i + 2].is_ascii_hexdigit()
                || !bytes[i + 3].is_ascii_hexdigit()
            {
                return false;
            }
            count += 1;
            i += 4;
            continue;
        }
        if bytes[i] == b'0' && i + 1 < bytes.len() && matches!(bytes[i + 1], b'x' | b'X') {
            i += 2;
            if i >= bytes.len() || is_hex_sep(bytes[i]) || bytes[i] == b'\\' {
                return false;
            }
        }
        let start = i;
        while i < bytes.len() && !is_hex_sep(bytes[i]) && bytes[i] != b'\\' {
            if !bytes[i].is_ascii_hexdigit() {
                return false;
            }
            i += 1;
        }
        let len = i - start;
        if len == 0 || !len.is_multiple_of(2) {
            return false;
        }
        count += len / 2;
    }
    count > 0
}

fn validate_input(input: &SerialMacroInput) -> std::result::Result<String, SerialMacroError> {
    let name = input.name.trim();
    if name.is_empty() {
        return Err(SerialMacroError::NameEmpty);
    }
    if name.chars().count() > MAX_MACRO_NAME_CHARS {
        return Err(SerialMacroError::NameTooLong);
    }
    if has_control_chars(name) || name.chars().any(char::is_control) {
        return Err(SerialMacroError::NameInvalid);
    }
    if input.payload.is_empty() {
        return Err(SerialMacroError::PayloadEmpty);
    }
    if input.payload.len() > MAX_MACRO_PAYLOAD_BYTES {
        return Err(SerialMacroError::PayloadTooLong);
    }
    match input.kind {
        SerialMacroKind::Hex => {
            if !validate_hex_syntax(&input.payload) {
                return Err(SerialMacroError::InvalidHex);
            }
        }
        SerialMacroKind::Text => {
            if input
                .payload
                .chars()
                .any(|c| c.is_control() && !matches!(c, '\t' | '\n' | '\r'))
            {
                return Err(SerialMacroError::InvalidText);
            }
        }
    }
    if let Some(bid) = &input.bookmark_id {
        if !valid_id(bid) {
            return Err(SerialMacroError::BookmarkInvalid);
        }
    }
    Ok(name.to_string())
}

fn row_to_macro(r: &rusqlite::Row<'_>) -> rusqlite::Result<SerialMacro> {
    let kind_s: String = r.get(2)?;
    let suffix_s: String = r.get(4)?;
    Ok(SerialMacro {
        id: r.get(0)?,
        name: r.get(1)?,
        kind: SerialMacroKind::parse_str(&kind_s).unwrap_or(SerialMacroKind::Hex),
        payload: r.get(3)?,
        suffix: SerialMacroSuffix::parse_str(&suffix_s).unwrap_or(SerialMacroSuffix::None),
        bookmark_id: r.get(5)?,
        sort_order: r.get(6)?,
        created_at: r.get(7)?,
        updated_at: r.get(8)?,
    })
}

impl Store {
    /// List saved serial macros visible for `bookmark_id`: global macros (`bookmark_id IS NULL`)
    /// plus macros scoped to `bookmark_id` (if `Some`), ordered by `(sort_order, created_at)`.
    pub fn list_serial_macros(&self, bookmark_id: Option<&str>) -> Result<Vec<SerialMacro>> {
        let bid = bookmark_id.map(str::to_string);
        self.with_conn(move |conn| {
            let mut rows = Vec::new();
            match bid {
                Some(ref id) => {
                    let mut st = conn.prepare(
                        "SELECT id, name, kind, payload, suffix, bookmark_id, sort_order, created_at, updated_at
                         FROM serial_macros
                         WHERE bookmark_id IS NULL OR bookmark_id = ?1
                         ORDER BY sort_order ASC, created_at ASC",
                    )?;
                    for m in st.query_map(params![id], row_to_macro)? {
                        rows.push(m?);
                    }
                }
                None => {
                    let mut st = conn.prepare(
                        "SELECT id, name, kind, payload, suffix, bookmark_id, sort_order, created_at, updated_at
                         FROM serial_macros
                         WHERE bookmark_id IS NULL
                         ORDER BY sort_order ASC, created_at ASC",
                    )?;
                    for m in st.query_map([], row_to_macro)? {
                        rows.push(m?);
                    }
                }
            }
            Ok(rows)
        })
    }

    pub fn get_serial_macro(&self, id: &str) -> Result<SerialMacro> {
        let id_s = id.to_string();
        self.with_conn(move |conn| {
            let found = optional(conn.query_row(
                "SELECT id, name, kind, payload, suffix, bookmark_id, sort_order, created_at, updated_at
                 FROM serial_macros WHERE id = ?1",
                params![id_s],
                row_to_macro,
            ))?;
            found.ok_or_else(|| Error::not_found("serial macro", &id_s))
        })
    }

    pub fn create_serial_macro(&self, input: &SerialMacroInput) -> Result<SerialMacro> {
        let name = validate_input(input)?;
        let now = now_ms();
        let m = SerialMacro {
            id: new_id(),
            name,
            kind: input.kind,
            payload: input.payload.clone(),
            suffix: input.suffix,
            bookmark_id: input.bookmark_id.clone(),
            sort_order: input.sort_order,
            created_at: now,
            updated_at: now,
        };
        let ret = m.clone();
        self.with_tx(move |tx| {
            let count: i64 =
                tx.query_row("SELECT COUNT(*) FROM serial_macros", [], |r| r.get(0))?;
            if count as usize >= MAX_MACROS {
                return Err(Error::SerialMacro(SerialMacroError::TooMany));
            }
            if let Some(ref bid) = m.bookmark_id {
                let exists: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM bookmarks WHERE id = ?1",
                    params![bid],
                    |r| r.get(0),
                )?;
                if exists == 0 {
                    return Err(Error::SerialMacro(SerialMacroError::BookmarkInvalid));
                }
            }
            tx.execute(
                "INSERT INTO serial_macros
                 (id, name, kind, payload, suffix, bookmark_id, sort_order, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    m.id,
                    m.name,
                    m.kind.as_str(),
                    m.payload,
                    m.suffix.as_str(),
                    m.bookmark_id,
                    m.sort_order,
                    m.created_at,
                    m.updated_at,
                ],
            )?;
            Ok(ret)
        })
    }

    pub fn update_serial_macro(&self, id: &str, input: &SerialMacroInput) -> Result<SerialMacro> {
        let name = validate_input(input)?;
        let id_s = id.to_string();
        let kind = input.kind;
        let payload = input.payload.clone();
        let suffix = input.suffix;
        let bookmark_id = input.bookmark_id.clone();
        let sort_order = input.sort_order;
        let now = now_ms();
        self.with_tx(move |tx| {
            let existing = optional(tx.query_row(
                "SELECT id, name, kind, payload, suffix, bookmark_id, sort_order, created_at, updated_at
                 FROM serial_macros WHERE id = ?1",
                params![id_s],
                row_to_macro,
            ))?;
            let Some(mut cur) = existing else {
                return Err(Error::not_found("serial macro", &id_s));
            };
            if let Some(ref bid) = bookmark_id {
                let exists: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM bookmarks WHERE id = ?1",
                    params![bid],
                    |r| r.get(0),
                )?;
                if exists == 0 {
                    return Err(Error::SerialMacro(SerialMacroError::BookmarkInvalid));
                }
            }
            cur.name = name;
            cur.kind = kind;
            cur.payload = payload;
            cur.suffix = suffix;
            cur.bookmark_id = bookmark_id;
            cur.sort_order = sort_order;
            cur.updated_at = now;
            tx.execute(
                "UPDATE serial_macros
                 SET name = ?2, kind = ?3, payload = ?4, suffix = ?5, bookmark_id = ?6,
                     sort_order = ?7, updated_at = ?8
                 WHERE id = ?1",
                params![
                    cur.id,
                    cur.name,
                    cur.kind.as_str(),
                    cur.payload,
                    cur.suffix.as_str(),
                    cur.bookmark_id,
                    cur.sort_order,
                    cur.updated_at,
                ],
            )?;
            Ok(cur)
        })
    }

    pub fn delete_serial_macro(&self, id: &str) -> Result<bool> {
        let id_s = id.to_string();
        self.with_tx(move |tx| {
            let n = tx.execute("DELETE FROM serial_macros WHERE id = ?1", params![id_s])?;
            Ok(n > 0)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Bookmark, Session};
    use crate::stream_model::SerialSession;

    fn test_store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in_dir(dir.path()).unwrap();
        (dir, store)
    }

    #[test]
    fn crud_global_and_bookmark_scoped_and_on_delete_set_null() {
        let (_dir, s) = test_store();
        let bm = s
            .create_bookmark(Bookmark::new(
                "Sensor",
                Session::Serial(SerialSession {
                    port: "/dev/ttyUSB0".into(),
                    ..Default::default()
                }),
            ))
            .unwrap();

        let global = s
            .create_serial_macro(&SerialMacroInput {
                name: "Ping".into(),
                kind: SerialMacroKind::Hex,
                payload: "01 03 00 00 00 0A".into(),
                suffix: SerialMacroSuffix::Crc16Modbus,
                bookmark_id: None,
                sort_order: 1,
            })
            .unwrap();

        let scoped = s
            .create_serial_macro(&SerialMacroInput {
                name: "Reset".into(),
                kind: SerialMacroKind::Text,
                payload: "ATZ".into(),
                suffix: SerialMacroSuffix::CrLf,
                bookmark_id: Some(bm.id.clone()),
                sort_order: 2,
            })
            .unwrap();

        assert_eq!(s.list_serial_macros(None).unwrap().len(), 1);
        assert_eq!(s.list_serial_macros(Some(&bm.id)).unwrap().len(), 2);

        let updated = s
            .update_serial_macro(
                &global.id,
                &SerialMacroInput {
                    name: "Read Regs".into(),
                    kind: SerialMacroKind::Hex,
                    payload: "01030000000A".into(),
                    suffix: SerialMacroSuffix::Crc16Modbus,
                    bookmark_id: None,
                    sort_order: 0,
                },
            )
            .unwrap();
        assert_eq!(updated.name, "Read Regs");
        assert_eq!(s.get_serial_macro(&global.id).unwrap().name, "Read Regs");

        // Deleting the bookmark sets bookmark_id = NULL rather than deleting the macro.
        s.delete_bookmark(&bm.id).unwrap();
        let kept = s.get_serial_macro(&scoped.id).unwrap();
        assert_eq!(kept.bookmark_id, None);
        assert_eq!(s.list_serial_macros(None).unwrap().len(), 2);

        assert!(s.delete_serial_macro(&global.id).unwrap());
        assert!(!s.delete_serial_macro(&global.id).unwrap());
        assert_eq!(s.list_serial_macros(None).unwrap().len(), 1);
    }

    #[test]
    fn debug_redacts_payload() {
        let input = SerialMacroInput {
            name: "SecretFrame".into(),
            kind: SerialMacroKind::Text,
            payload: "SUPER_SECRET_CMD_12345".into(),
            suffix: SerialMacroSuffix::Cr,
            bookmark_id: None,
            sort_order: 0,
        };
        let dbg_in = format!("{input:?}");
        assert!(!dbg_in.contains("SUPER_SECRET_CMD_12345"), "{dbg_in}");
        assert!(dbg_in.contains("payload_len"), "{dbg_in}");

        let (_dir, s) = test_store();
        let saved = s.create_serial_macro(&input).unwrap();
        let dbg_saved = format!("{saved:?}");
        assert!(!dbg_saved.contains("SUPER_SECRET_CMD_12345"), "{dbg_saved}");
        assert!(dbg_saved.contains("payload_len"), "{dbg_saved}");
    }

    #[test]
    fn enforces_validation_and_max_macros_cap() {
        let (_dir, s) = test_store();

        assert!(matches!(
            s.create_serial_macro(&SerialMacroInput {
                name: "   ".into(),
                kind: SerialMacroKind::Hex,
                payload: "AA".into(),
                ..Default::default()
            }),
            Err(Error::SerialMacro(SerialMacroError::NameEmpty))
        ));

        assert!(matches!(
            s.create_serial_macro(&SerialMacroInput {
                name: "a".repeat(MAX_MACRO_NAME_CHARS + 1),
                kind: SerialMacroKind::Hex,
                payload: "AA".into(),
                ..Default::default()
            }),
            Err(Error::SerialMacro(SerialMacroError::NameTooLong))
        ));

        assert!(matches!(
            s.create_serial_macro(&SerialMacroInput {
                name: "BadHex".into(),
                kind: SerialMacroKind::Hex,
                payload: "01 ZZ".into(),
                ..Default::default()
            }),
            Err(Error::SerialMacro(SerialMacroError::InvalidHex))
        ));

        assert!(matches!(
            s.create_serial_macro(&SerialMacroInput {
                name: "TooBig".into(),
                kind: SerialMacroKind::Text,
                payload: "A".repeat(MAX_MACRO_PAYLOAD_BYTES + 1),
                ..Default::default()
            }),
            Err(Error::SerialMacro(SerialMacroError::PayloadTooLong))
        ));

        for i in 0..MAX_MACROS {
            s.create_serial_macro(&SerialMacroInput {
                name: format!("M{i}"),
                kind: SerialMacroKind::Hex,
                payload: "01".into(),
                ..Default::default()
            })
            .unwrap();
        }
        assert!(matches!(
            s.create_serial_macro(&SerialMacroInput {
                name: "Overflow".into(),
                kind: SerialMacroKind::Hex,
                payload: "01".into(),
                ..Default::default()
            }),
            Err(Error::SerialMacro(SerialMacroError::TooMany))
        ));
    }
}
