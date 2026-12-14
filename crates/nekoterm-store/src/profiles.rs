//! Named profiles, the sparse connection layer of a bookmark, and the resolver that layers them
//! over the global settings. No UI. The design is `docs/profiles-proposal.md`.
//!
//! Values resolve in this order, later wins: the registry default, the global settings, the
//! bookmark's profile (or the default profile), the bookmark's own `overrides` (the connection
//! layer). A profile has no parent. Each layer is a sparse JSON object keyed by registry key
//! ([`crate::settings_registry`]); a key is accepted at a layer only when its `SettingInfo::scopes`
//! has that layer's scope and its value passes the registry's check.
//!
//! Rules kept here so that no caller can break them:
//!
//! * **Checked when written, again when imported, and never trusted when resolved.** A write
//!   through the store API refuses a known key with a bad value or a key that has no business at
//!   that layer ([`validate_layer`]). An import drops such keys one by one with a warning
//!   ([`sanitize_layer`]). The resolver skips a bad value at its layer, the next lower layer wins,
//!   and it never fails ([`resolve`]).
//! * **Unknown keys are kept verbatim and bounded.** A key this build does not know (a newer
//!   build wrote it) survives a round trip, is never shown and never resolved. At most
//!   [`MAX_KEYS`] keys per object, [`MAX_VALUE_BYTES`] per value and [`MAX_OBJECT_BYTES`] in all.
//! * **A value never appears in an error, a warning or a log line**, only key names.
//! * **Deleting a profile** clears `profile_id` on every bookmark that names it and the default
//!   profile if it was that one, in the same transaction ([`Store::delete_profile`]).

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex};

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::{Error, Result};
use crate::model::Bookmark;
use crate::settings::AppSettings;
use crate::settings_registry::{self as registry, Kind, Scope, SettingInfo};
use crate::store::Store;
use crate::theme::optional;
use crate::util::{fold, new_id, now_ms, shown_name};

/// A sparse layer of settings: registry key to value.
pub type Values = Map<String, Value>;

/// Longest profile name, in characters.
pub const MAX_NAME_CHARS: usize = 100;
/// Most profiles in a store.
pub const MAX_PROFILES: usize = 200;
/// Most keys in one layer object (a profile's values, a bookmark's overrides).
pub const MAX_KEYS: usize = 64;
/// Longest key, in characters.
pub const MAX_KEY_CHARS: usize = 128;
/// Largest single value, as compact JSON bytes.
pub const MAX_VALUE_BYTES: usize = 4 * 1024;
/// Largest layer object in all, as compact JSON bytes.
pub const MAX_OBJECT_BYTES: usize = 64 * 1024;

/// The layers, lowest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Layer {
    Default,
    Global,
    Profile,
    Connection,
}

impl Layer {
    fn scope(self) -> Option<Scope> {
        match self {
            Layer::Profile => Some(Scope::Profile),
            Layer::Connection => Some(Scope::Connection),
            Layer::Default | Layer::Global => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Checking one layer object
// ---------------------------------------------------------------------------

/// What a key means at a layer.
enum KeyClass {
    /// A registry key with this scope.
    Known(&'static SettingInfo),
    /// A registry key that has no scope here (`default_shell` in a profile): never allowed.
    OutOfScope,
    /// Not in the registry: kept verbatim, bounded, never resolved.
    Unknown,
}

fn classify(scope: Scope, key: &str) -> KeyClass {
    match registry::find(key) {
        Some(i) if i.scopes.contains(&scope) => KeyClass::Known(i),
        Some(_) => KeyClass::OutOfScope,
        None => KeyClass::Unknown,
    }
}

/// Type, range and length of the value of a known key (the rules `AppSettings::validate` applies
/// to the same fields). `null` is not a value at a layer: absence means "not set here".
fn check_known(info: &SettingInfo, v: &Value) -> bool {
    if v.is_null() || !info.check_value(v) {
        return false;
    }
    match (info.key, v.as_str()) {
        ("font_family", Some(s)) => s.len() <= 512,
        ("theme_id", Some(s)) => s.len() <= 256,
        ("ui.env_label", Some(s)) => s.is_empty() || crate::env_label::valid_ref(s),
        _ => true,
    }
}

fn value_bytes(v: &Value) -> usize {
    serde_json::to_string(v)
        .map(|s| s.len())
        .unwrap_or(usize::MAX)
}

fn key_ok(k: &str) -> bool {
    !k.is_empty() && k.chars().count() <= MAX_KEY_CHARS && !k.chars().any(|c| c.is_control())
}

/// Strict check for a write through the store API when nothing is stored yet; see
/// [`validate_layer_against`].
pub fn validate_layer(scope: Scope, map: &Values) -> std::result::Result<(), String> {
    validate_layer_against(scope, map, None)
}

/// Check a layer about to be written. The rule: **only what is new or changed is checked.** A
/// key whose value equals the stored one is kept verbatim, whatever it is: a newer build may have
/// written a key that has no scope here or a value outside this build's range, and that must not
/// make the row unwritable (the resolver skips such a value anyway). A new or changed key must
/// belong at `scope` and pass the registry; unknown keys must fit the bounds. The size limits
/// (key count, total bytes) apply unless the object is no larger than the stored one. The error
/// names a key, never a value.
pub fn validate_layer_against(
    scope: Scope,
    map: &Values,
    stored: Option<&Values>,
) -> std::result::Result<(), String> {
    let total = |m: &Values| {
        m.iter().fold(0usize, |t, (k, v)| {
            t.saturating_add(value_bytes(v) + k.len())
        })
    };
    let growing = stored.is_none_or(|s| map.len() > s.len());
    if map.len() > MAX_KEYS && growing {
        return Err(format!("at most {MAX_KEYS} settings can be set here"));
    }
    for (k, v) in map {
        if stored.is_some_and(|s| s.get(k) == Some(v)) {
            continue;
        }
        if !key_ok(k) {
            return Err("a setting name is empty, too long or has control characters".into());
        }
        match classify(scope, k) {
            KeyClass::Known(i) => {
                if !check_known(i, v) {
                    return Err(format!("{} has a wrong type or is out of range", i.key));
                }
            }
            KeyClass::OutOfScope => {
                return Err(format!("{} cannot be set here", shown_name(k)));
            }
            KeyClass::Unknown => {}
        }
        if value_bytes(v) > MAX_VALUE_BYTES {
            return Err(format!(
                "the value of {} is larger than {MAX_VALUE_BYTES} bytes",
                shown_name(k)
            ));
        }
    }
    let size = total(map);
    if size > MAX_OBJECT_BYTES && stored.is_none_or(|s| size > total(s)) {
        return Err(format!(
            "the settings are larger than {MAX_OBJECT_BYTES} bytes"
        ));
    }
    Ok(())
}

/// Remove the values that name a file on this machine (`SettingInfo::local_path`) from a
/// profile's values: they are not exported.
/// An empty value (\"No picture\") names no file, so it stays: it is a choice, not a path. A
/// background pack picture (`builtin:<id>`) is the same on every install, so it stays too.
pub fn strip_local_paths(values: &mut Values) {
    values.retain(|k, v| !registry::find(k).is_some_and(|i| i.local_path) || is_no_path(v));
}

/// A local-path value that names no file on this machine: empty or blank text, or a background
/// pack picture.
fn is_no_path(v: &Value) -> bool {
    v.as_str()
        .is_some_and(|s| s.trim().is_empty() || registry::is_builtin_picture(s))
}

/// Lenient check for an import: drop, one key at a time, a known key with a bad value, a known
/// key that does not belong at `scope`, and unknown keys beyond the bounds, each with a warning
/// that names `label` and the key. Known keys are counted first, so a flood of unknown keys never
/// pushes a real setting out.
pub fn sanitize_layer(scope: Scope, map: &mut Values, label: &str, warnings: &mut Vec<String>) {
    let mut drop_known: Vec<(String, &'static str)> = Vec::new();
    let mut unknown: Vec<String> = Vec::new();
    for (k, v) in map.iter() {
        if !key_ok(k) {
            drop_known.push((k.clone(), "its name is not acceptable"));
            continue;
        }
        match classify(scope, k) {
            KeyClass::Known(i) if i.local_path && scope == Scope::Profile && !is_no_path(v) => {
                drop_known.push((k.clone(), "it names a file on another computer"))
            }
            KeyClass::Known(i) => {
                if !check_known(i, v) {
                    drop_known.push((k.clone(), "its value is invalid"));
                } else if value_bytes(v) > MAX_VALUE_BYTES {
                    drop_known.push((k.clone(), "its value is too large"));
                }
            }
            KeyClass::OutOfScope => drop_known.push((k.clone(), "it cannot be set here")),
            KeyClass::Unknown => unknown.push(k.clone()),
        }
    }
    for (k, why) in drop_known {
        map.remove(&k);
        warnings.push(format!(
            "{label}: setting {:?} was not imported ({why})",
            shown_name(&k)
        ));
    }
    let mut kept = map.len() - unknown.iter().filter(|k| map.contains_key(*k)).count();
    let mut total: usize = map
        .iter()
        .filter(|(k, _)| !unknown.contains(k))
        .map(|(k, v)| k.len() + value_bytes(v))
        .sum();
    let mut dropped = 0usize;
    for k in unknown {
        let n = map.get(&k).map(value_bytes).unwrap_or(0);
        if kept >= MAX_KEYS || n > MAX_VALUE_BYTES || total + n + k.len() > MAX_OBJECT_BYTES {
            map.remove(&k);
            dropped += 1;
        } else {
            kept += 1;
            total += n + k.len();
        }
    }
    if dropped > 0 {
        warnings.push(format!(
            "{label}: {dropped} setting(s) this version does not know were not imported (over the size limits)"
        ));
    }
}

/// Fold the `terminal` object of a bookmark written before profiles into its `overrides`: every
/// non-null key moves over under the same name (`theme_id`, `font_family`, `font_size`, and
/// unknown keys as they are). A key already in `overrides` wins.
pub(crate) fn fold_legacy_terminal(overrides: &mut Values, old: Values) {
    for (k, v) in old {
        if !v.is_null() {
            overrides.entry(k).or_insert(v);
        }
    }
}

/// Migration 7: every stored bookmark loses its `terminal` object; the keys move into
/// `overrides`. Done on the JSON text so that a bookmark this build cannot read is rewritten the
/// same way and nothing else about it changes.
pub(crate) fn migrate_terminal_rows(conn: &Connection) -> Result<()> {
    let mut st = conn.prepare("SELECT id, data FROM bookmarks")?;
    let rows: Vec<(String, String)> = st
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<std::result::Result<_, _>>()?;
    drop(st);
    for (id, data) in rows {
        let Ok(Value::Object(mut obj)) = serde_json::from_str::<Value>(&data) else {
            continue;
        };
        let Some(old) = obj.remove("terminal") else {
            continue;
        };
        if let Value::Object(old) = old {
            let mut ov = match obj.remove("overrides") {
                Some(Value::Object(m)) => m,
                _ => Map::new(),
            };
            fold_legacy_terminal(&mut ov, old);
            // The result must pass what every later write checks; old builds stored anything.
            sanitize_layer(Scope::Connection, &mut ov, "", &mut Vec::new());
            if !ov.is_empty() {
                obj.insert("overrides".into(), Value::Object(ov));
            }
        }
        conn.execute(
            "UPDATE bookmarks SET data = ?2 WHERE id = ?1",
            params![id, serde_json::to_string(&Value::Object(obj))?],
        )?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// The resolver
// ---------------------------------------------------------------------------

/// One named profile: a sparse layer of settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Profile {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub sort_order: i64,
    /// Registry key to value; only the keys this profile sets.
    #[serde(default)]
    pub values: Values,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub updated_at: i64,
}

/// A value that was skipped because it is not valid at its layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedValue {
    pub layer: Layer,
    pub key: &'static str,
    /// Why the value is not accepted, in words that name no value (see [`why_invalid`]).
    pub reason: String,
}

/// The effective values and where each profile-capable one came from.
#[derive(Debug, Clone, PartialEq)]
pub struct Resolved {
    /// The global settings with the profile and connection values applied.
    pub values: AppSettings,
    /// For every key that has `Scope::Profile` or `Scope::Connection`: the layer its value comes
    /// from. `Default` means the global row holds the registry default (a value set to the
    /// default and no value at all look the same).
    pub source: BTreeMap<&'static str, Layer>,
    /// Values skipped as invalid (also reported once in the log).
    pub skipped: Vec<SkippedValue>,
}

enum Accept {
    Use,
    /// Empty text for a font or theme means "not set at this layer" (as the old per-bookmark
    /// override did); not an error.
    Blank,
    Bad,
}

fn accept(info: &SettingInfo, v: &Value) -> Accept {
    // Null is "not set at this layer", as an absent key is.
    if v.is_null() {
        return Accept::Blank;
    }
    if matches!(info.key, "font_family" | "theme_id")
        && v.as_str().is_some_and(|s| s.trim().is_empty())
    {
        return Accept::Blank;
    }
    if check_known(info, v) {
        Accept::Use
    } else {
        Accept::Bad
    }
}

/// Why the resolver does not use `v` for `info`: what is expected, never the value itself.
pub fn why_invalid(info: &SettingInfo, v: &Value) -> String {
    let num = |n: f64| {
        if n.fract() == 0.0 && n.abs() < 1e15 {
            format!("{}", n as i64)
        } else {
            format!("{n}")
        }
    };
    if v.is_null() {
        return "it holds no value".to_string();
    }
    match info.kind {
        Kind::Bool => "it must be on or off".to_string(),
        Kind::Int { .. } if v.is_number() && v.as_i64().is_none() => {
            "it must be a whole number".to_string()
        }
        Kind::Int { min, max } if v.is_number() => format!("it must be from {min} to {max}"),
        Kind::Float { min, max } if v.is_number() => {
            format!("it must be from {} to {}", num(min), num(max))
        }
        Kind::Int { .. } => "it must be a whole number".to_string(),
        Kind::Float { .. } => "it must be a number".to_string(),
        Kind::Choice(choices) if v.is_string() => format!(
            "it must be one of: {}",
            choices
                .iter()
                .map(|c| c.label)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Kind::Choice(_) => "it must be one of the listed choices".to_string(),
        Kind::Text if v.is_string() => "the text is too long or not allowed here".to_string(),
        Kind::Text => "it must be text".to_string(),
        _ if v.is_string() => "the text is too long or not allowed here".to_string(),
        _ => "it is not the kind of value this setting takes".to_string(),
    }
}

/// The values of `profile` the resolver skips (they are not valid), in registry order, without
/// logging. What Settings shows next to the field, so the page and the resolver cannot disagree:
/// both decide through [`accept`].
pub fn skipped_in_profile(profile: &Profile) -> Vec<SkippedValue> {
    registry::all()
        .iter()
        .filter(|info| info.scopes.contains(&Scope::Profile))
        .filter_map(|info| {
            let v = profile.values.get(info.key)?;
            matches!(accept(info, v), Accept::Bad).then(|| SkippedValue {
                layer: Layer::Profile,
                key: info.key,
                reason: why_invalid(info, v),
            })
        })
        .collect()
}

/// Layer `profile` and `overrides` over `global`. Never fails: a value that is not valid at its
/// layer, or a key that has no scope there, is skipped and the layer below decides. Skipped values
/// are reported once to the log (see [`log_skipped`]).
pub fn resolve(global: &AppSettings, profile: Option<&Profile>, overrides: &Values) -> Resolved {
    let r = resolve_quiet(global, profile, overrides);
    log_all(&r, profile.map(|p| p.id.as_str()));
    r
}

fn log_all(r: &Resolved, profile_id: Option<&str>) {
    for s in &r.skipped {
        log_skipped(s.layer, profile_id, s.key);
    }
}

/// [`resolve`] without the log line, for a caller that holds a lock (no output under the
/// database connection).
fn resolve_quiet(global: &AppSettings, profile: Option<&Profile>, overrides: &Values) -> Resolved {
    let global_map = global.to_map().unwrap_or_default();
    let mut map = global_map.clone();
    let mut source = BTreeMap::new();
    let mut skipped = Vec::new();
    let layers: [(Layer, Option<&Values>); 2] = [
        (Layer::Profile, profile.map(|p| &p.values)),
        (Layer::Connection, Some(overrides)),
    ];
    for info in registry::all() {
        let Some(row) = (!info.scopes.iter().all(|s| *s == Scope::Global)).then_some(info.row)
        else {
            continue;
        };
        let mut from = if info.differs_in(&global_map) {
            Layer::Global
        } else {
            Layer::Default
        };
        for (layer, values) in layers {
            let Some(scope) = layer.scope() else { continue };
            if !info.scopes.contains(&scope) {
                continue;
            }
            let Some(v) = values.and_then(|m| m.get(info.key)) else {
                continue;
            };
            match accept(info, v) {
                Accept::Use => {
                    map.insert(row.to_string(), v.clone());
                    from = layer;
                }
                Accept::Blank => {}
                Accept::Bad => {
                    skipped.push(SkippedValue {
                        layer,
                        key: info.key,
                        reason: why_invalid(info, v),
                    });
                }
            }
        }
        source.insert(info.key, from);
    }
    // Every value was checked against its kind, so this cannot fail; if it ever does, the global
    // settings are the safe answer.
    let values = serde_json::from_value::<AppSettings>(Value::Object(map)).unwrap_or_else(|_| {
        source.values_mut().for_each(|l| *l = Layer::Global);
        global.clone()
    });
    Resolved {
        values,
        source,
        skipped,
    }
}

/// Most distinct skipped values reported in one process; after that the log stays quiet.
const LOG_CAP: usize = 256;

static LOGGED: Mutex<Option<HashSet<String>>> = Mutex::new(None);

/// Report a skipped value once per (profile, key), or once per key for the connection layer. The
/// value itself is never written. Bounded by [`LOG_CAP`]. The store has no logging facility of its
/// own; the application's convention is a `nekoterm:` line on stderr.
fn log_skipped(layer: Layer, profile_id: Option<&str>, key: &str) {
    let tag = match layer {
        Layer::Profile => format!("profile {}", shown_name(profile_id.unwrap_or("?"))),
        _ => "a bookmark".to_string(),
    };
    let id = format!("{tag}\u{0}{key}");
    let mut g = LOGGED.lock().unwrap_or_else(|e| e.into_inner());
    let set = g.get_or_insert_with(HashSet::new);
    if set.len() >= LOG_CAP || !set.insert(id) {
        return;
    }
    eprintln!("nekoterm: the value of {key} set by {tag} is not valid and was skipped");
}

// ---------------------------------------------------------------------------
// Change events
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileChangeKind {
    Created,
    Renamed,
    Reordered,
    ValuesChanged,
    Deleted,
    Imported,
}

/// What one profile write did. The store sends exactly one per write (an import is one write).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileChange {
    pub kind: ProfileChangeKind,
    /// The profiles written or deleted.
    pub ids: Vec<String>,
    /// The default profile was the one deleted, so `default_profile_id` is `None` now.
    pub default_cleared: bool,
    /// Bookmarks whose `profile_id` was cleared by a delete.
    pub bookmarks_cleared: usize,
}

impl ProfileChange {
    /// Must a tab re-resolve its settings? `tab_profile_id` is the profile id the tab recorded
    /// when it opened (`None`: its bookmark named none), `default_profile_id` the default now.
    /// The rule is conservative on purpose: a tab is told when its recorded profile is named, when
    /// the default is named or was cleared. A tab that recorded an id which no longer names a
    /// profile uses the default, so it follows the default too; only the tab can know whether its
    /// id still exists, the store does not guess. A rename or a reorder changes no value.
    ///
    /// What a tab does on each event kind: `Created`, `ValuesChanged`, `Imported`: when `affects`,
    /// resolve again (`Store::resolve_for` with the bookmark read afresh). `Deleted`: when
    /// `affects`, resolve again; a tab that recorded the deleted id also reads its bookmark again
    /// first (its `profile_id` was cleared in the same transaction) and records that id, so it
    /// never keeps the deleted id. A tab on another profile that still exists, or that only
    /// followed the default, keeps its recorded id. `Renamed`, `Reordered`: nothing. When
    /// `default_cleared`, the settings subscribers have been told as well (`default_profile_id`),
    /// after the commit.
    pub fn affects(&self, tab_profile_id: Option<&str>, default_profile_id: Option<&str>) -> bool {
        if matches!(
            self.kind,
            ProfileChangeKind::Renamed | ProfileChangeKind::Reordered
        ) {
            return false;
        }
        let named = |id: &str| self.ids.iter().any(|i| i == id);
        tab_profile_id.is_some_and(named)
            || self.default_cleared
            || default_profile_id.is_some_and(named)
    }
}

pub(crate) type ProfileListener = Arc<dyn Fn(&ProfileChange) + Send + Sync>;

/// What deleting a profile changed besides the profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeleteProfileReport {
    pub bookmarks_cleared: usize,
    pub default_cleared: bool,
}

// ---------------------------------------------------------------------------
// Rows
// ---------------------------------------------------------------------------

macro_rules! cols {
    () => {
        "id, name, sort_order, data, created_at, updated_at"
    };
}

fn row_profile(r: &rusqlite::Row<'_>) -> rusqlite::Result<Profile> {
    let data: String = r.get(3)?;
    // A row whose JSON is damaged reads as "sets nothing" rather than hiding the profile.
    let values = match serde_json::from_str::<Value>(&data) {
        Ok(Value::Object(m)) => m,
        _ => Map::new(),
    };
    Ok(Profile {
        id: r.get(0)?,
        name: r.get(1)?,
        sort_order: r.get(2)?,
        values,
        created_at: r.get(4)?,
        updated_at: r.get(5)?,
    })
}

pub(crate) fn list_raw(c: &Connection) -> Result<Vec<Profile>> {
    let mut st = c.prepare_cached(concat!(
        "SELECT ",
        cols!(),
        " FROM profiles ORDER BY sort_order, created_at, id"
    ))?;
    let rows = st.query_map([], row_profile)?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

pub(crate) fn get_raw(c: &Connection, id: &str) -> Result<Option<Profile>> {
    optional(
        c.prepare_cached(concat!("SELECT ", cols!(), " FROM profiles WHERE id = ?1"))?
            .query_row([id], row_profile),
    )
}

/// The id of the profile named `name` (case-insensitively), other than `except`.
pub(crate) fn id_by_name(
    c: &Connection,
    name: &str,
    except: Option<&str>,
) -> Result<Option<String>> {
    optional(
        c.prepare_cached("SELECT id FROM profiles WHERE name_key = ?1 AND id IS NOT ?2")?
            .query_row(params![fold(name), except], |r| r.get(0)),
    )
}

fn count_raw(c: &Connection) -> Result<usize> {
    let n: i64 = c
        .prepare_cached("SELECT COUNT(*) FROM profiles")?
        .query_row([], |r| r.get(0))?;
    Ok(n as usize)
}

fn next_order(c: &Connection) -> Result<i64> {
    let max: Option<i64> = c
        .prepare_cached("SELECT MAX(sort_order) FROM profiles")?
        .query_row([], |r| r.get(0))?;
    Ok(max.map(|m| m + 1).unwrap_or(0))
}

/// A name as stored: trimmed, 1 to [`MAX_NAME_CHARS`] characters, no control characters.
pub fn clean_name(name: &str) -> Result<String> {
    let n = name.trim();
    if n.is_empty() {
        return Err(Error::Invalid("a profile needs a name".into()));
    }
    if n.chars().count() > MAX_NAME_CHARS {
        return Err(Error::Invalid(format!(
            "the name of a profile can have at most {MAX_NAME_CHARS} characters"
        )));
    }
    if n.chars().any(crate::util::is_unsafe_id_char) {
        return Err(Error::Invalid(
            "the name of a profile cannot contain control, invisible or text-reordering characters"
                .into(),
        ));
    }
    Ok(n.to_string())
}

fn taken(name: &str) -> Error {
    Error::AlreadyExists {
        kind: "profile",
        id: shown_name(name),
    }
}

pub(crate) fn insert_raw(c: &Connection, p: &Profile) -> Result<()> {
    c.prepare_cached(
        "INSERT INTO profiles(id, name, name_key, sort_order, data, created_at, updated_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7)",
    )?
    .execute(params![
        p.id,
        p.name,
        fold(&p.name),
        p.sort_order,
        serde_json::to_string(&p.values)?,
        p.created_at,
        p.updated_at
    ])?;
    Ok(())
}

/// Replace name and values of the profile `p.id`; keeps its position and creation time.
pub(crate) fn update_content_raw(c: &Connection, p: &Profile) -> Result<()> {
    let n = c
        .prepare_cached(
            "UPDATE profiles SET name = ?2, name_key = ?3, data = ?4, updated_at = ?5 WHERE id = ?1",
        )?
        .execute(params![
            p.id,
            p.name,
            fold(&p.name),
            serde_json::to_string(&p.values)?,
            p.updated_at
        ])?;
    if n == 0 {
        return Err(Error::not_found("profile", &p.id));
    }
    Ok(())
}

pub(crate) fn next_order_raw(c: &Connection) -> Result<i64> {
    next_order(c)
}

pub(crate) fn count(c: &Connection) -> Result<usize> {
    count_raw(c)
}

// ---------------------------------------------------------------------------
// The store API
// ---------------------------------------------------------------------------

impl Store {
    /// Call `cb` after every profile write (create, rename, reorder, values, delete, import), on
    /// the thread that made it, after the commit and outside the database lock. One call per
    /// write. A delete that clears the default profile says so in the same event; a change of
    /// the default profile alone is a settings change (`default_profile_id`).
    pub fn subscribe_profiles(
        &self,
        cb: impl Fn(&ProfileChange) + Send + Sync + 'static,
    ) -> crate::settings::SubscriptionId {
        let mut next = self
            .inner
            .next_listener
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let id = *next;
        *next += 1;
        self.inner
            .profile_listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((id, Arc::new(cb)));
        crate::settings::SubscriptionId(id)
    }

    pub fn unsubscribe_profiles(&self, id: crate::settings::SubscriptionId) {
        self.inner
            .profile_listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(i, _)| *i != id.0);
    }

    pub(crate) fn notify_profiles(&self, change: &ProfileChange) {
        let snapshot: Vec<_> = self
            .inner
            .profile_listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(_, l)| l.clone())
            .collect();
        for l in snapshot {
            l(change);
        }
    }

    /// All profiles in their order.
    pub fn list_profiles(&self) -> Result<Vec<Profile>> {
        self.with_conn(list_raw)
    }

    pub fn get_profile(&self, id: &str) -> Result<Profile> {
        self.with_conn(|c| get_raw(c, id))?
            .ok_or_else(|| Error::not_found("profile", id))
    }

    /// The profile `id`, or `None` when there is none (a dangling reference).
    pub fn find_profile(&self, id: &str) -> Result<Option<Profile>> {
        self.with_conn(|c| get_raw(c, id))
    }

    /// Add a profile at the end. The name must be new (compared case-insensitively) and the
    /// values valid at `Scope::Profile`.
    pub fn create_profile(&self, name: &str, values: Values) -> Result<Profile> {
        let name = clean_name(name)?;
        validate_layer(Scope::Profile, &values).map_err(Error::Invalid)?;
        let p = self.with_tx(|tx| {
            if count_raw(tx)? >= MAX_PROFILES {
                return Err(Error::Invalid(format!(
                    "there can be at most {MAX_PROFILES} profiles"
                )));
            }
            if id_by_name(tx, &name, None)?.is_some() {
                return Err(taken(&name));
            }
            let now = now_ms();
            let p = Profile {
                id: new_id(),
                name: name.clone(),
                sort_order: next_order(tx)?,
                values,
                created_at: now,
                updated_at: now,
            };
            insert_raw(tx, &p)?;
            Ok(p)
        })?;
        self.notify_profiles(&ProfileChange {
            kind: ProfileChangeKind::Created,
            ids: vec![p.id.clone()],
            default_cleared: false,
            bookmarks_cleared: 0,
        });
        self.notify_event(&crate::store::StoreEvent::Profiles);
        Ok(p)
    }

    /// Change only the name. Bookmarks refer to the id, so nothing else moves.
    pub fn rename_profile(&self, id: &str, name: &str) -> Result<Profile> {
        let name = clean_name(name)?;
        let (p, changed) = self.with_tx(|tx| {
            let mut p = get_raw(tx, id)?.ok_or_else(|| Error::not_found("profile", id))?;
            if id_by_name(tx, &name, Some(id))?.is_some() {
                return Err(taken(&name));
            }
            if p.name == name {
                return Ok((p, false));
            }
            p.name = name.clone();
            p.updated_at = now_ms();
            update_content_raw(tx, &p)?;
            Ok((p, true))
        })?;
        if changed {
            self.notify_profiles(&ProfileChange {
                kind: ProfileChangeKind::Renamed,
                ids: vec![id.to_string()],
                default_cleared: false,
                bookmarks_cleared: 0,
            });
            self.notify_event(&crate::store::StoreEvent::Profiles);
        }
        Ok(p)
    }

    /// Put the profiles in this order. `ids` must name every profile exactly once.
    pub fn reorder_profiles(&self, ids: &[String]) -> Result<()> {
        let changed = self.with_tx(|tx| {
            let current = list_raw(tx)?;
            let mut want: Vec<&str> = ids.iter().map(String::as_str).collect();
            want.sort_unstable();
            let mut have: Vec<&str> = current.iter().map(|p| p.id.as_str()).collect();
            have.sort_unstable();
            if want != have {
                return Err(Error::Invalid(
                    "the new order must list every profile exactly once".into(),
                ));
            }
            if current.iter().map(|p| &p.id).eq(ids.iter()) {
                return Ok(false);
            }
            let mut upd = tx.prepare_cached("UPDATE profiles SET sort_order = ?2 WHERE id = ?1")?;
            for (i, id) in ids.iter().enumerate() {
                upd.execute(params![id, i as i64])?;
            }
            Ok(true)
        })?;
        if changed {
            self.notify_profiles(&ProfileChange {
                kind: ProfileChangeKind::Reordered,
                ids: ids.to_vec(),
                default_cleared: false,
                bookmarks_cleared: 0,
            });
        }
        Ok(())
    }

    /// Change the values of a profile. `f` sees the stored values, including keys this build does
    /// not know (leave them alone to keep them); the result must be valid at `Scope::Profile`.
    pub fn update_profile_values(&self, id: &str, f: impl FnOnce(&mut Values)) -> Result<Profile> {
        let (p, changed) = self.with_tx(|tx| {
            let mut p = get_raw(tx, id)?.ok_or_else(|| Error::not_found("profile", id))?;
            let before = p.values.clone();
            f(&mut p.values);
            validate_layer_against(Scope::Profile, &p.values, Some(&before))
                .map_err(Error::Invalid)?;
            if p.values == before {
                return Ok((p, false));
            }
            p.updated_at = now_ms();
            update_content_raw(tx, &p)?;
            Ok((p, true))
        })?;
        if changed {
            self.notify_profiles(&ProfileChange {
                kind: ProfileChangeKind::ValuesChanged,
                ids: vec![id.to_string()],
                default_cleared: false,
                bookmarks_cleared: 0,
            });
            self.notify_event(&crate::store::StoreEvent::Profiles);
        }
        Ok(p)
    }

    /// Set (`Some`) or remove (`None`) one value of a profile.
    pub fn set_profile_value(&self, id: &str, key: &str, value: Option<Value>) -> Result<Profile> {
        self.update_profile_values(id, |m| match value {
            Some(v) if !v.is_null() => {
                m.insert(key.to_string(), v);
            }
            _ => {
                m.remove(key);
            }
        })
    }

    /// Delete a profile. In one transaction: every bookmark that names it loses its `profile_id`
    /// (its `updated_at` moves, so a sync sees the change), and `default_profile_id` is cleared
    /// when it was this profile. One [`ProfileChange`] says all of it.
    pub fn delete_profile(&self, id: &str) -> Result<DeleteProfileReport> {
        let report = self.with_tx(|tx| {
            if tx
                .prepare_cached("DELETE FROM profiles WHERE id = ?1")?
                .execute([id])?
                == 0
            {
                return Err(Error::not_found("profile", id));
            }
            let mut bookmarks_cleared = 0;
            let rows: Vec<(String, String)> = {
                let mut st =
                    tx.prepare_cached("SELECT id, data FROM bookmarks WHERE profile_id = ?1")?;
                let v = st
                    .query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<std::result::Result<_, _>>()?;
                v
            };
            let now = now_ms();
            let mut upd = tx.prepare_cached(
                "UPDATE bookmarks SET profile_id = NULL, data = ?2, updated_at = ?3 WHERE id = ?1",
            )?;
            let mut clear_col =
                tx.prepare_cached("UPDATE bookmarks SET profile_id = NULL WHERE id = ?1")?;
            for (bid, data) in rows {
                let Ok(Value::Object(mut obj)) = serde_json::from_str::<Value>(&data) else {
                    clear_col.execute([&bid])?;
                    continue;
                };
                if obj.get("profile_id").and_then(Value::as_str) != Some(id) {
                    clear_col.execute([&bid])?;
                    continue;
                }
                obj.remove("profile_id");
                obj.insert("updated_at".into(), Value::from(now));
                upd.execute(params![
                    bid,
                    serde_json::to_string(&Value::Object(obj))?,
                    now
                ])?;
                bookmarks_cleared += 1;
            }
            drop(clear_col);
            drop(upd);
            let stored: Option<String> = optional(
                tx.prepare_cached("SELECT value FROM settings WHERE key = 'default_profile_id'")?
                    .query_row([], |r| r.get(0)),
            )?;
            let was_default = stored
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .is_some_and(|v| v.as_str() == Some(id));
            if was_default {
                tx.prepare_cached("DELETE FROM settings WHERE key = 'default_profile_id'")?
                    .execute([])?;
            }
            Ok(DeleteProfileReport {
                bookmarks_cleared,
                default_cleared: was_default,
            })
        })?;
        if report.default_cleared {
            // The settings cache and anything that holds `default_profile_id` must not keep the
            // deleted id; told after the commit, before the profile event.
            self.notify(&crate::settings::SettingsChange {
                keys: vec!["default_profile_id".into()],
            });
        }
        self.notify_profiles(&ProfileChange {
            kind: ProfileChangeKind::Deleted,
            ids: vec![id.to_string()],
            default_cleared: report.default_cleared,
            bookmarks_cleared: report.bookmarks_cleared,
        });
        self.notify_event(&crate::store::StoreEvent::Profiles);
        if report.bookmarks_cleared > 0 {
            self.notify_event(&crate::store::StoreEvent::Bookmarks);
        }
        Ok(report)
    }

    /// Choose the profile local tabs and unnamed bookmarks use (`None`: no profile layer). The
    /// check that the profile exists and the write are one transaction. It is a settings write
    /// (`default_profile_id`), so settings subscribers hear it after the commit.
    pub fn set_default_profile(&self, id: Option<&str>) -> Result<()> {
        let changed = self.with_tx(|tx| {
            if let Some(id) = id {
                if get_raw(tx, id)?.is_none() {
                    return Err(Error::not_found("profile", id));
                }
            }
            let stored: Option<String> = optional(
                tx.prepare_cached("SELECT value FROM settings WHERE key = 'default_profile_id'")?
                    .query_row([], |r| r.get(0)),
            )?;
            let current = stored
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .and_then(|v| v.as_str().map(str::to_string));
            if current.as_deref() == id {
                return Ok(false);
            }
            match id {
                Some(id) => tx
                    .prepare_cached(
                        "INSERT INTO settings(key, value, updated_at) VALUES ('default_profile_id', ?1, ?2)
                         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                    )?
                    .execute(params![serde_json::to_string(id)?, now_ms()])?,
                None => tx
                    .prepare_cached("DELETE FROM settings WHERE key = 'default_profile_id'")?
                    .execute([])?,
            };
            Ok(true)
        })?;
        if changed {
            self.notify(&crate::settings::SettingsChange {
                keys: vec!["default_profile_id".into()],
            });
        }
        Ok(())
    }

    /// The effective settings for a tab. `bookmark: None` is a local tab. A bookmark that names a
    /// profile that exists uses it; one that names none, or names one that does not exist (a sync
    /// or an import brought the id), uses the default profile; the bookmark's `overrides` go on
    /// top. Settings and profiles are read in one transaction.
    pub fn resolve_for(&self, bookmark: Option<&Bookmark>) -> Result<Resolved> {
        let (resolved, profile_id) = self.with_read_tx(|c| {
            let global = AppSettings::from_map(crate::settings::settings_map_on(c)?);
            let named = match bookmark.and_then(|b| b.profile_id.as_deref()) {
                Some(id) => get_raw(c, id)?,
                None => None,
            };
            let profile = match named {
                Some(p) => Some(p),
                None => match &global.default_profile_id {
                    Some(id) => get_raw(c, id)?,
                    None => None,
                },
            };
            let none = Map::new();
            let r = resolve_quiet(
                &global,
                profile.as_ref(),
                bookmark.map(|b| &b.overrides).unwrap_or(&none),
            );
            Ok((r, profile.map(|p| p.id)))
        })?;
        // Reported after the connection is released: no output while the database is held.
        log_all(&resolved, profile_id.as_deref());
        Ok(resolved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn vals(v: Value) -> Values {
        match v {
            Value::Object(m) => m,
            _ => Map::new(),
        }
    }

    fn global() -> AppSettings {
        AppSettings {
            font_size: 16.0,
            theme_id: "builtin:nord".into(),
            ..AppSettings::default()
        }
    }

    #[test]
    fn registry_scopes_are_exactly_the_agreed_keys() {
        let mut prof: Vec<&str> = registry::all()
            .iter()
            .filter(|s| s.scopes.contains(&Scope::Profile))
            .map(|s| s.key)
            .collect();
        prof.sort_unstable();
        let mut want = vec![
            "theme_id",
            "font_family",
            "font_size",
            "ui.font_ligatures",
            "cursor_style",
            "cursor_blink",
            "scrollback_lines",
            "copy_on_select",
            "ui.window_opacity",
            "ui.window_backdrop",
            "ui.bg_image",
            "ui.bg_image_fit",
            "ui.bg_image_position",
            "ui.bg_image_dim",
            "ui.min_contrast",
            "ui.tab_tint",
            "ui.env_label",
        ];
        want.sort_unstable();
        assert_eq!(prof, want);
        let mut conn: Vec<&str> = registry::all()
            .iter()
            .filter(|s| s.scopes.contains(&Scope::Connection))
            .map(|s| s.key)
            .collect();
        conn.sort_unstable();
        assert_eq!(conn, ["font_family", "font_size", "theme_id"]);
        // Only portable values may sit in a profile, so an import cannot reach a local one.
        for s in registry::all()
            .iter()
            .filter(|s| s.scopes.contains(&Scope::Profile))
        {
            assert!(
                s.portable || s.key.starts_with("ui."),
                "{} is in a profile but not portable",
                s.key
            );
            assert!(!s.secret_adjacent, "{}", s.key);
            assert!(
                !matches!(s.kind, Kind::ChordMap | Kind::TextList),
                "{}",
                s.key
            );
        }
    }

    #[test]
    fn precedence_default_global_profile_connection() {
        let g = global();
        let p = Profile {
            id: "p".into(),
            name: "P".into(),
            sort_order: 0,
            values: vals(
                json!({"font_size": 20.0, "cursor_style": "beam", "theme_id": "builtin:dracula"}),
            ),
            created_at: 0,
            updated_at: 0,
        };
        let ov = vals(json!({"font_size": 30.0}));
        let r = resolve(&g, Some(&p), &ov);
        assert_eq!(r.values.font_size, 30.0);
        assert_eq!(r.values.theme_id, "builtin:dracula");
        assert_eq!(r.values.cursor_style, crate::settings::CursorStyle::Beam);
        assert_eq!(r.source["font_size"], Layer::Connection);
        assert_eq!(r.source["theme_id"], Layer::Profile);
        assert_eq!(r.source["cursor_style"], Layer::Profile);
        assert_eq!(r.source["scrollback_lines"], Layer::Default);
        let none = resolve(&g, None, &Map::new());
        assert_eq!(none.values, g);
        assert_eq!(none.source["font_size"], Layer::Global);
        assert_eq!(none.source["theme_id"], Layer::Global);
        assert_eq!(none.source["copy_on_select"], Layer::Default);
        assert!(none.skipped.is_empty());
    }

    fn profile_with(v: Value) -> Profile {
        Profile {
            id: "p".into(),
            name: "P".into(),
            sort_order: 0,
            values: vals(v),
            created_at: 0,
            updated_at: 0,
        }
    }

    #[test]
    fn skipped_profile_values_are_reported_with_a_reason_and_never_the_value() {
        let p = profile_with(json!({
            "font_size": 99999.0,
            "cursor_style": "secret-looking-word",
            "copy_on_select": "yes",
            "scrollback_lines": 5000,
            "font_family": "x".repeat(600),
        }));
        let got = skipped_in_profile(&p);
        let keys: Vec<_> = got.iter().map(|s| s.key).collect();
        assert!(keys.contains(&"font_size"));
        assert!(keys.contains(&"cursor_style"));
        assert!(keys.contains(&"copy_on_select"));
        assert!(
            keys.contains(&"font_family"),
            "too long: the resolver skips it, so the list has it"
        );
        assert!(!keys.contains(&"scrollback_lines"), "a good value is used");
        let why = |k: &str| got.iter().find(|s| s.key == k).unwrap().reason.clone();
        assert!(
            why("font_size").starts_with("it must be from"),
            "{}",
            why("font_size")
        );
        assert!(why("cursor_style").contains("one of"));
        assert_eq!(why("copy_on_select"), "it must be on or off");
        for s in &got {
            assert!(!s.reason.contains("secret-looking-word"));
            assert!(!s.reason.contains("99999"));
        }
        // The list is what the resolver reports for the same profile.
        let r = resolve_quiet(&AppSettings::default(), Some(&p), &Values::default());
        let mut a: Vec<_> = r.skipped.iter().map(|s| s.key).collect();
        let mut b = keys.clone();
        a.sort();
        b.sort();
        assert_eq!(a, b);
        assert!(skipped_in_profile(&profile_with(json!({"font_size": 14.0}))).is_empty());
    }

    #[test]
    fn a_fractional_number_for_a_whole_number_setting_says_so() {
        let p = profile_with(json!({"scrollback_lines": 5.5, "font_size": 1e9}));
        let got = skipped_in_profile(&p);
        let why = |k: &str| got.iter().find(|s| s.key == k).unwrap().reason.clone();
        assert_eq!(why("scrollback_lines"), "it must be a whole number");
        assert!(why("font_size").starts_with("it must be from"));
    }

    #[test]
    fn a_bad_value_is_skipped_and_the_lower_layer_wins() {
        let g = global();
        let p = Profile {
            id: "bad-profile".into(),
            name: "P".into(),
            sort_order: 0,
            values: vals(
                json!({"font_size": 20.0, "cursor_style": "sparkle", "scrollback_lines": -5}),
            ),
            created_at: 0,
            updated_at: 0,
        };
        let ov = vals(json!({"font_size": "huge", "theme_id": 7}));
        let r = resolve(&g, Some(&p), &ov);
        assert_eq!(
            r.values.font_size, 20.0,
            "bad connection value: profile wins"
        );
        assert_eq!(r.source["font_size"], Layer::Profile);
        assert_eq!(r.values.cursor_style, g.cursor_style);
        assert_eq!(r.values.scrollback_lines, g.scrollback_lines);
        assert_eq!(r.values.theme_id, "builtin:nord");
        let keys: Vec<_> = r.skipped.iter().map(|s| (s.layer, s.key)).collect();
        assert!(keys.contains(&(Layer::Connection, "font_size")));
        assert!(keys.contains(&(Layer::Profile, "cursor_style")));
        assert!(keys.contains(&(Layer::Profile, "scrollback_lines")));
        assert!(keys.contains(&(Layer::Connection, "theme_id")));
    }

    #[test]
    fn keys_without_scope_or_unknown_are_never_resolved() {
        let g = global();
        // cursor_style has no Connection scope; default_shell has neither; the last is unknown.
        let ov = vals(json!({"cursor_style": "beam", "default_shell": "/bin/evil", "future": 1}));
        let p = Profile {
            id: "p".into(),
            name: "P".into(),
            sort_order: 0,
            values: vals(
                json!({"default_shell": "/bin/evil", "auto_lock_minutes": 0, "future": [1]}),
            ),
            created_at: 0,
            updated_at: 0,
        };
        let r = resolve(&g, Some(&p), &ov);
        assert_eq!(r.values, g);
        assert!(r.skipped.is_empty(), "ignored, not even reported");
    }

    #[test]
    fn blank_font_or_theme_means_not_set() {
        let g = global();
        let ov = vals(json!({"font_family": "  ", "theme_id": ""}));
        let r = resolve(&g, None, &ov);
        assert_eq!(r.values, g);
        assert!(r.skipped.is_empty());
    }

    #[test]
    fn validate_layer_names_keys_not_values() {
        assert!(validate_layer(Scope::Profile, &vals(json!({"font_size": 12}))).is_ok());
        let e =
            validate_layer(Scope::Profile, &vals(json!({"font_size": "SECRET-TEXT"}))).unwrap_err();
        assert!(e.contains("font_size") && !e.contains("SECRET-TEXT"));
        assert!(validate_layer(Scope::Profile, &vals(json!({"font_size": 500}))).is_err());
        assert!(validate_layer(Scope::Profile, &vals(json!({"font_size": null}))).is_err());
        assert!(validate_layer(Scope::Profile, &vals(json!({"default_shell": "x"}))).is_err());
        assert!(validate_layer(Scope::Connection, &vals(json!({"cursor_style": "beam"}))).is_err());
        assert!(validate_layer(Scope::Connection, &vals(json!({"theme_id": "t"}))).is_ok());
        assert!(
            validate_layer(Scope::Profile, &vals(json!({"theme_id": "x".repeat(300)}))).is_err()
        );
        assert!(validate_layer(Scope::Profile, &vals(json!({"future_key": {"a": 1}}))).is_ok());
    }

    #[test]
    fn unknown_keys_are_bounded() {
        let mut many = Map::new();
        for i in 0..=MAX_KEYS {
            many.insert(format!("k{i:03}"), json!(i));
        }
        assert!(validate_layer(Scope::Profile, &many).is_err());
        let big = vals(json!({"k": "x".repeat(MAX_VALUE_BYTES + 1)}));
        assert!(validate_layer(Scope::Profile, &big).is_err());
        let mut total = Map::new();
        for i in 0..20 {
            total.insert(format!("k{i}"), json!("x".repeat(MAX_VALUE_BYTES - 10)));
        }
        assert!(validate_layer(Scope::Profile, &total).is_err());
    }

    #[test]
    fn sanitize_drops_key_by_key_and_keeps_known_first() {
        let mut m = Map::new();
        m.insert("font_size".into(), json!(15.0));
        m.insert("cursor_style".into(), json!("nope"));
        m.insert("default_shell".into(), json!("/bin/sh"));
        for i in 0..100 {
            m.insert(format!("u{i:03}"), json!(i));
        }
        m.insert("huge".into(), json!("x".repeat(MAX_VALUE_BYTES + 1)));
        let mut w = Vec::new();
        sanitize_layer(Scope::Profile, &mut m, "profile \"P\"", &mut w);
        assert_eq!(m["font_size"], json!(15.0));
        assert!(!m.contains_key("cursor_style") && !m.contains_key("default_shell"));
        assert!(!m.contains_key("huge"));
        assert_eq!(m.len(), MAX_KEYS, "known first, unknown fill up to the cap");
        assert!(w.iter().any(|x| x.contains("cursor_style")));
        assert!(w.iter().any(|x| x.contains("default_shell")));
        assert!(w
            .iter()
            .any(|x| x.contains("do not know") || x.contains("does not know")));
        assert!(w
            .iter()
            .all(|x| !x.contains("/bin/sh") && !x.contains("nope")));
        assert!(validate_layer(Scope::Profile, &m).is_ok());
    }

    #[test]
    fn names_with_invisible_or_reordering_characters_are_refused() {
        let s = Store::open_in_memory().unwrap();
        for bad in [
            "a\u{202e}b",
            "a\u{200b}b",
            "a\u{feff}b",
            "a\u{2066}b",
            "a\u{00ad}b",
        ] {
            assert!(
                matches!(s.create_profile(bad, Map::new()), Err(Error::Invalid(_))),
                "{bad:?}"
            );
        }
        assert!(s.create_profile("Büro 日本語", Map::new()).is_ok());
    }

    #[test]
    fn a_stored_layer_is_only_checked_where_it_changes() {
        let stored = vals(json!({"cursor_style": "beam", "font_size": 9999, "future": 1}));
        // Written by a newer build (a key with no scope here, a value out of this build's range):
        // unchanged keys are kept verbatim and never block a write.
        assert!(validate_layer_against(Scope::Connection, &stored, Some(&stored)).is_ok());
        let mut edited = stored.clone();
        edited.insert("theme_id".into(), json!("t"));
        assert!(validate_layer_against(Scope::Connection, &edited, Some(&stored)).is_ok());
        // A new or changed key is checked as always.
        edited.insert("font_size".into(), json!(9998));
        assert!(validate_layer_against(Scope::Connection, &edited, Some(&stored)).is_err());
        let mut fresh = stored.clone();
        fresh.insert("default_shell".into(), json!("x"));
        assert!(validate_layer_against(Scope::Connection, &fresh, Some(&stored)).is_err());
        // Nothing stored: the strict check.
        assert!(validate_layer_against(Scope::Connection, &stored, None).is_err());
    }

    #[test]
    fn names_are_unique_case_insensitively_and_not_empty() {
        let s = Store::open_in_memory().unwrap();
        let a = s.create_profile("  Work ", Map::new()).unwrap();
        assert_eq!(a.name, "Work");
        assert!(matches!(
            s.create_profile("WORK", Map::new()),
            Err(Error::AlreadyExists { .. })
        ));
        assert!(matches!(
            s.create_profile("   ", Map::new()),
            Err(Error::Invalid(_))
        ));
        assert!(s.create_profile("a\u{7}b", Map::new()).is_err());
        assert!(s.create_profile(&"x".repeat(101), Map::new()).is_err());
        let b = s.create_profile("Home", Map::new()).unwrap();
        assert!(matches!(
            s.rename_profile(&b.id, "work"),
            Err(Error::AlreadyExists { .. })
        ));
        // Renaming to a different case of its own name is allowed.
        assert_eq!(s.rename_profile(&a.id, "WORK").unwrap().name, "WORK");
        // Non-ASCII folds too.
        s.create_profile("Ärger", Map::new()).unwrap();
        assert!(s.create_profile("ärger", Map::new()).is_err());
    }

    #[test]
    fn rename_changes_only_the_name() {
        let s = Store::open_in_memory().unwrap();
        let p = s
            .create_profile("A", vals(json!({"font_size": 12})))
            .unwrap();
        let mut b = Bookmark::ssh("x", "h", "u");
        b.profile_id = Some(p.id.clone());
        let b = s.create_bookmark(b).unwrap();
        let r = s.rename_profile(&p.id, "B").unwrap();
        assert_eq!((r.id.as_str(), r.name.as_str()), (p.id.as_str(), "B"));
        assert_eq!(r.values, p.values);
        assert_eq!(s.get_bookmark(&b.id).unwrap().profile_id, Some(p.id));
    }

    #[test]
    fn create_validates_values_and_order() {
        let s = Store::open_in_memory().unwrap();
        assert!(s
            .create_profile("a", vals(json!({"font_size": 0})))
            .is_err());
        assert!(s
            .create_profile("a", vals(json!({"default_shell": "x"})))
            .is_err());
        let a = s.create_profile("a", Map::new()).unwrap();
        let b = s.create_profile("b", Map::new()).unwrap();
        let c = s.create_profile("c", Map::new()).unwrap();
        let ids = |s: &Store| -> Vec<String> {
            s.list_profiles()
                .unwrap()
                .into_iter()
                .map(|p| p.name)
                .collect()
        };
        assert_eq!(ids(&s), ["a", "b", "c"]);
        s.reorder_profiles(&[c.id.clone(), a.id.clone(), b.id.clone()])
            .unwrap();
        assert_eq!(ids(&s), ["c", "a", "b"]);
        assert!(s.reorder_profiles(std::slice::from_ref(&a.id)).is_err());
        assert!(s
            .reorder_profiles(&[a.id.clone(), a.id.clone(), b.id.clone()])
            .is_err());
        assert_eq!(ids(&s), ["c", "a", "b"]);
    }

    #[test]
    fn update_values_keeps_unknown_keys_and_validates() {
        let s = Store::open_in_memory().unwrap();
        let p = s
            .create_profile("a", vals(json!({"future": {"x": 1}, "font_size": 12})))
            .unwrap();
        let p = s
            .set_profile_value(&p.id, "cursor_blink", Some(json!(true)))
            .unwrap();
        assert_eq!(p.values["future"], json!({"x": 1}));
        assert!(s
            .set_profile_value(&p.id, "font_size", Some(json!("big")))
            .is_err());
        assert_eq!(s.get_profile(&p.id).unwrap().values["font_size"], json!(12));
        let p = s.set_profile_value(&p.id, "font_size", None).unwrap();
        assert!(!p.values.contains_key("font_size"));
        assert!(matches!(
            s.set_profile_value("nope", "font_size", Some(json!(12))),
            Err(Error::NotFound { .. })
        ));
    }

    #[test]
    fn delete_clears_bookmarks_and_default_in_one_step_and_sends_one_profile_event() {
        let s = Store::open_in_memory().unwrap();
        let p = s.create_profile("a", Map::new()).unwrap();
        let q = s.create_profile("b", Map::new()).unwrap();
        let mut on_p = Bookmark::ssh("on p", "h", "u");
        on_p.profile_id = Some(p.id.clone());
        let on_p = s.create_bookmark(on_p).unwrap();
        let mut on_q = Bookmark::ssh("on q", "h", "u");
        on_q.profile_id = Some(q.id.clone());
        let on_q = s.create_bookmark(on_q).unwrap();
        s.set_default_profile(Some(&p.id)).unwrap();
        let events = Arc::new(Mutex::new(Vec::<ProfileChange>::new()));
        let e2 = events.clone();
        s.subscribe_profiles(move |c| e2.lock().unwrap().push(c.clone()));
        let settings_events = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
        let se = settings_events.clone();
        s.subscribe_settings(move |c| {
            se.lock().unwrap().push(c.keys.clone());
        });
        let rep = s.delete_profile(&p.id).unwrap();
        assert_eq!(
            rep,
            DeleteProfileReport {
                bookmarks_cleared: 1,
                default_cleared: true
            }
        );
        assert_eq!(s.get_bookmark(&on_p.id).unwrap().profile_id, None);
        assert!(s.get_bookmark(&on_p.id).unwrap().updated_at >= on_p.updated_at);
        assert_eq!(
            s.get_bookmark(&on_q.id).unwrap().profile_id,
            Some(q.id.clone())
        );
        assert_eq!(s.settings().unwrap().default_profile_id, None);
        assert!(matches!(s.get_profile(&p.id), Err(Error::NotFound { .. })));
        let ev = events.lock().unwrap();
        assert_eq!(ev.len(), 1, "one event per profile write");
        assert_eq!(ev[0].kind, ProfileChangeKind::Deleted);
        assert!(ev[0].default_cleared);
        assert_eq!(ev[0].bookmarks_cleared, 1);
        // Tabs that used the default, or this profile, re-resolve.
        assert!(ev[0].affects(None, None));
        assert!(ev[0].affects(Some(&p.id), None));
        // A tab whose own profile id may have been dangling falls back to the default, so it
        // re-reads too when the default is cleared.
        assert!(ev[0].affects(Some(&q.id), None));
        // The settings cache hears that the default is gone, once (after the commit).
        assert_eq!(
            *settings_events.lock().unwrap(),
            vec![vec!["default_profile_id".to_string()]]
        );
        drop(ev);
        // The profile that is the default now: deleting it clears the default again.
        s.set_default_profile(Some(&q.id)).unwrap();
        let rep = s.delete_profile(&q.id).unwrap();
        assert!(rep.default_cleared);
        assert!(matches!(
            s.delete_profile(&q.id),
            Err(Error::NotFound { .. })
        ));
    }

    #[test]
    fn delete_of_a_non_default_profile_keeps_the_default() {
        let s = Store::open_in_memory().unwrap();
        let p = s.create_profile("a", Map::new()).unwrap();
        let q = s.create_profile("b", Map::new()).unwrap();
        s.set_default_profile(Some(&p.id)).unwrap();
        let rep = s.delete_profile(&q.id).unwrap();
        assert!(!rep.default_cleared);
        assert_eq!(s.settings().unwrap().default_profile_id, Some(p.id));
    }

    #[test]
    fn one_event_per_write_and_none_for_a_no_op() {
        let s = Store::open_in_memory().unwrap();
        let n = Arc::new(AtomicUsize::new(0));
        let n2 = n.clone();
        let id = s.subscribe_profiles(move |_| {
            n2.fetch_add(1, Ordering::SeqCst);
        });
        let p = s.create_profile("a", Map::new()).unwrap(); // 1
        s.rename_profile(&p.id, "b").unwrap(); // 2
        s.rename_profile(&p.id, "b").unwrap(); // no change
        s.set_profile_value(&p.id, "font_size", Some(json!(11)))
            .unwrap(); // 3
        s.set_profile_value(&p.id, "font_size", Some(json!(11)))
            .unwrap(); // no change
        s.delete_profile(&p.id).unwrap(); // 4
        assert_eq!(n.load(Ordering::SeqCst), 4);
        s.unsubscribe_profiles(id);
        s.create_profile("c", Map::new()).unwrap();
        assert_eq!(n.load(Ordering::SeqCst), 4);
    }

    #[test]
    fn editing_a_profile_reaches_the_tabs_that_use_it() {
        let ch = ProfileChange {
            kind: ProfileChangeKind::ValuesChanged,
            ids: vec!["p".into()],
            default_cleared: false,
            bookmarks_cleared: 0,
        };
        assert!(ch.affects(Some("p"), None));
        assert!(
            ch.affects(None, Some("p")),
            "a local tab follows the default"
        );
        // A tab whose profile id names nothing (dangling) uses the default, so it follows it too.
        assert!(ch.affects(Some("q"), Some("p")));
        assert!(!ch.affects(Some("q"), Some("other")));
        assert!(!ch.affects(None, Some("q")));
        assert!(!ch.affects(None, None));
        let rename = ProfileChange {
            kind: ProfileChangeKind::Renamed,
            ..ch
        };
        assert!(!rename.affects(Some("p"), Some("p")));
    }

    /// A tab recorded `Some(P)` when it opened. P is deleted (the bookmark now has no profile, so
    /// it uses the default), and later the default is edited: the tab must still be told. It was
    /// not when `affects` compared the recorded id only.
    #[test]
    fn a_tab_that_recorded_a_deleted_profile_still_follows_later_edits_of_the_default() {
        let s = Store::open_in_memory().unwrap();
        let p = s.create_profile("p", Map::new()).unwrap();
        let d = s.create_profile("d", Map::new()).unwrap();
        s.set_default_profile(Some(&d.id)).unwrap();
        let events = Arc::new(Mutex::new(Vec::<ProfileChange>::new()));
        let e2 = events.clone();
        s.subscribe_profiles(move |c| e2.lock().unwrap().push(c.clone()));
        let tab_profile = Some(p.id.clone());
        s.delete_profile(&p.id).unwrap();
        s.set_profile_value(&d.id, "font_size", Some(json!(19)))
            .unwrap();
        let ev = events.lock().unwrap();
        assert_eq!(ev.len(), 2);
        let default = s.settings().unwrap().default_profile_id;
        assert!(ev[0].affects(tab_profile.as_deref(), default.as_deref()));
        assert!(
            ev[1].affects(tab_profile.as_deref(), default.as_deref()),
            "the edit of the default reaches a tab that still records the deleted id"
        );
    }

    #[test]
    fn resolve_for_uses_the_profile_and_falls_back_to_the_default() {
        let s = Store::open_in_memory().unwrap();
        let p = s
            .create_profile("a", vals(json!({"font_size": 21, "cursor_blink": true})))
            .unwrap();
        let d = s
            .create_profile("d", vals(json!({"font_size": 9})))
            .unwrap();
        s.set_default_profile(Some(&d.id)).unwrap();
        // Local tab: the default profile.
        assert_eq!(s.resolve_for(None).unwrap().values.font_size, 9.0);
        let mut b = Bookmark::ssh("x", "h", "u");
        // No profile named: the default.
        assert_eq!(s.resolve_for(Some(&b)).unwrap().values.font_size, 9.0);
        b.profile_id = Some(p.id.clone());
        b.overrides.insert("theme_id".into(), json!("builtin:nord"));
        let r = s.resolve_for(Some(&b)).unwrap();
        assert_eq!(r.values.font_size, 21.0);
        assert!(r.values.cursor_blink);
        assert_eq!(r.values.theme_id, "builtin:nord");
        // A dangling id resolves as no profile named, which is the default profile.
        b.profile_id = Some("gone".into());
        let r = s.resolve_for(Some(&b)).unwrap();
        assert_eq!(r.values.font_size, 9.0);
        // A dangling default is no profile.
        s.with_tx(|tx| {
            tx.execute("DELETE FROM profiles WHERE id = ?1", [&d.id])?;
            Ok(())
        })
        .unwrap();
        assert_eq!(s.resolve_for(None).unwrap().values.font_size, 14.0);
    }

    #[test]
    fn set_default_profile_needs_a_real_profile() {
        let s = Store::open_in_memory().unwrap();
        assert!(matches!(
            s.set_default_profile(Some("nope")),
            Err(Error::NotFound { .. })
        ));
        let p = s.create_profile("a", Map::new()).unwrap();
        s.set_default_profile(Some(&p.id)).unwrap();
        s.set_default_profile(None).unwrap();
        assert_eq!(s.settings().unwrap().default_profile_id, None);
    }

    #[test]
    fn legacy_terminal_is_folded_and_overrides_win() {
        let mut o = vals(json!({"font_size": 20}));
        fold_legacy_terminal(
            &mut o,
            vals(json!({"font_size": 12, "theme_id": "t", "font_family": null, "future": 1})),
        );
        assert_eq!(
            Value::Object(o),
            json!({"font_size": 20, "theme_id": "t", "future": 1})
        );
    }

    #[test]
    fn appearance_keys_resolve_through_profiles_and_are_checked() {
        let g = AppSettings::default();
        let p = Profile {
            id: "p".into(),
            name: "p".into(),
            sort_order: 0,
            values: vals(json!({
                "ui.window_opacity": 70,
                "ui.window_backdrop": "clear",
                "ui.bg_image_dim": 95
            })),
            created_at: 0,
            updated_at: 0,
        };
        let r = resolve_quiet(&g, Some(&p), &Values::default());
        assert_eq!(r.values.extra.get("ui.window_opacity"), Some(&json!(70)));
        assert_eq!(
            r.values.extra.get("ui.window_backdrop"),
            Some(&json!("clear"))
        );
        // 95 is outside 0..=90: skipped, the global (absent) value applies.
        assert_eq!(r.values.extra.get("ui.bg_image_dim"), None);
        assert_eq!(r.source.get("ui.window_opacity"), Some(&Layer::Profile));
        assert_eq!(r.skipped.len(), 1);
    }

    #[test]
    fn an_image_path_is_not_exported_and_not_imported_in_a_profile() {
        let mut v = vals(json!({"ui.bg_image": "/pics/a.png", "ui.bg_image_dim": 40}));
        strip_local_paths(&mut v);
        assert_eq!(Value::Object(v), json!({"ui.bg_image_dim": 40}));
        let mut w = Vec::new();
        let mut v = vals(json!({"ui.bg_image": "/pics/a.png", "ui.bg_image_dim": 40}));
        sanitize_layer(Scope::Profile, &mut v, "profile", &mut w);
        assert!(!v.contains_key("ui.bg_image"));
        assert!(v.contains_key("ui.bg_image_dim"));
        assert_eq!(w.len(), 1);
        // The write path (a person choosing the picture on this machine) still takes it.
        assert!(
            validate_layer(Scope::Profile, &vals(json!({"ui.bg_image": "/pics/a.png"}))).is_ok()
        );
        // A bookmark cannot set any of these.
        assert!(
            validate_layer(Scope::Connection, &vals(json!({"ui.window_opacity": 80}))).is_err()
        );
    }

    #[test]
    fn a_pack_picture_travels_in_a_profile_but_a_path_does_not() {
        let mut v = vals(json!({"ui.bg_image": "builtin:aurora", "ui.bg_image_dim": 40}));
        strip_local_paths(&mut v);
        assert_eq!(
            Value::Object(v),
            json!({"ui.bg_image": "builtin:aurora", "ui.bg_image_dim": 40})
        );
        let mut w = Vec::new();
        let mut v = vals(json!({"ui.bg_image": "builtin:ember"}));
        sanitize_layer(Scope::Profile, &mut v, "profile", &mut w);
        assert!(v.contains_key("ui.bg_image"));
        assert!(w.is_empty());
        assert!(validate_layer(
            Scope::Profile,
            &vals(json!({"ui.bg_image": "builtin:dawn"}))
        )
        .is_ok());
        // Something that only looks like one is still a path.
        let mut v = vals(json!({"ui.bg_image": "builtin:../../x.png"}));
        strip_local_paths(&mut v);
        assert!(!v.contains_key("ui.bg_image"));
    }

    #[test]
    fn delete_profile_clears_bookmarks_with_json_escaped_profile_id() {
        let store = Store::open_in_memory().unwrap();
        let p = store.create_profile("ops", Values::new()).unwrap();
        let escaped_id = "team\\ops\"1";
        // Simulate an imported profile whose id contains JSON-escaped characters (`\` and `"`).
        store
            .with_tx(|tx| {
                tx.execute(
                    "UPDATE profiles SET id = ?1 WHERE id = ?2",
                    params![escaped_id, p.id],
                )?;
                Ok(())
            })
            .unwrap();
        let mut b = Bookmark::new(
            "srv",
            crate::model::Session::Ssh(crate::model::SshSession {
                host: "h.example".into(),
                username: "u".into(),
                ..Default::default()
            }),
        );
        b.profile_id = Some(escaped_id.into());
        let bid = b.id.clone();
        store.create_bookmark(b).unwrap();
        let rep = store.delete_profile(escaped_id).unwrap();
        assert_eq!(rep.bookmarks_cleared, 1);
        assert_eq!(store.get_bookmark(&bid).unwrap().profile_id, None);
    }

    #[test]
    fn delete_profile_clears_stale_profile_id_column_when_data_is_malformed() {
        let s = Store::open_in_memory().unwrap();
        let p = s.create_profile("Temp", Map::new()).unwrap();
        s.with_raw_for_tests(|c| {
            c.execute(
                "INSERT INTO bookmarks(id, kind, title, host, username, tags, sort_order, created_at, updated_at, use_count, search_text, data, profile_id)
                 VALUES ('bad-json', 'ssh', 'bad', 'h', 'u', '', 0, 1, 1, 0, 'bad\nh\nu\n', '{broken json', ?1)",
                [&p.id],
            )?;
            Ok(())
        })
        .unwrap();

        let rep = s.delete_profile(&p.id).unwrap();
        assert_eq!(rep.bookmarks_cleared, 0);

        s.with_raw_for_tests(|c| {
            let (col, data): (Option<String>, String) = c.query_row(
                "SELECT profile_id, data FROM bookmarks WHERE id = 'bad-json'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            assert_eq!(col, None);
            assert_eq!(data, "{broken json");
            Ok(())
        })
        .unwrap();
    }
}
