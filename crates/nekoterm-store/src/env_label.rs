//! Environment labels: "Production", "Staging", "Development" and the user's own, set on a
//! bookmark, a folder (group) or a profile and inherited downward (bookmark over folder over
//! profile). The tab strip turns the label into a mark (`nekoterm::tab_mark`).
//!
//! Where things are kept, and why no schema change was needed:
//!
//! * The label of a bookmark or a folder is one text value, the label's id, under the key
//!   [`EXTRA_KEY`] in the generic `extra` map both already have (it survives a build that does
//!   not know it, like every unknown field). The sidebar needs a bookmark's label without
//!   parsing the whole document, so [`crate::BookmarkSummary::env_label`] is read with
//!   `json_extract` in the summary query.
//! * The label of a profile is the profile value [`PROFILE_KEY`] (`Scope::Profile`).
//! * The built-in labels are fixed. The user's own labels are the setting [`SETTING_KEY`]: a
//!   list of `{id, name, short, color, badge}`. A built-in's id may appear there too, and then only
//!   its `badge` flag counts (whether the tab shows PROD / STG / DEV).
//!
//! A value that does not name a known label (a custom label that was deleted, or text from an
//! imported file) is "no label at this level": the next level decides.

use std::collections::HashSet;

use serde_json::{Map, Value};

use crate::theme::Color;
use crate::util::is_unsafe_id_char;

/// The key in a bookmark's or folder's `extra` map.
pub const EXTRA_KEY: &str = "env_label";
/// The profile value that sets a label for every tab that uses the profile.
pub const PROFILE_KEY: &str = "ui.env_label";
/// The setting that holds the user's own labels.
pub const SETTING_KEY: &str = "ui.env_labels";

pub const PRODUCTION: &str = "production";
pub const STAGING: &str = "staging";
pub const DEVELOPMENT: &str = "development";

/// Most custom labels.
pub const MAX_CUSTOM: usize = 32;
/// Longest name, in characters.
pub const MAX_NAME: usize = 40;
/// Longest badge text, in characters.
pub const MAX_SHORT: usize = 6;
/// Longest id of a custom label, in characters.
const MAX_CUSTOM_ID: usize = 40;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnvLabel {
    pub id: String,
    pub name: String,
    /// The badge text (PROD, STG, DEV, or the user's own). May be empty: then there is no badge.
    pub short: String,
    pub color: Color,
    /// Whether a tab with this label shows the badge.
    pub badge: bool,
    pub builtin: bool,
}

/// The three built-in labels, in the order they are offered.
pub fn builtins() -> Vec<EnvLabel> {
    let b = |id: &str, name: &str, short: &str, color: Color| EnvLabel {
        id: id.into(),
        name: name.into(),
        short: short.into(),
        color,
        badge: true,
        builtin: true,
    };
    vec![
        b(
            PRODUCTION,
            "Production",
            "PROD",
            Color::new(0xd6, 0x3a, 0x3a),
        ),
        b(STAGING, "Staging", "STG", Color::new(0xdd, 0xa0, 0x1c)),
        b(
            DEVELOPMENT,
            "Development",
            "DEV",
            Color::new(0x3a, 0xa8, 0x55),
        ),
    ]
}

pub fn is_builtin(id: &str) -> bool {
    matches!(id, PRODUCTION | STAGING | DEVELOPMENT)
}

/// Whether `id` is an id a label can have: a built-in, or `c-` and 1 to 38 lower-case letters,
/// digits or dashes (40 characters in all; [`new_custom_id`] makes 14).
pub fn valid_ref(id: &str) -> bool {
    if is_builtin(id) {
        return true;
    }
    match id.strip_prefix("c-") {
        Some(rest) => {
            !rest.is_empty()
                && rest.len() <= MAX_CUSTOM_ID - 2
                && rest
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        }
        None => false,
    }
}

/// A fresh id for a custom label.
pub fn new_custom_id() -> String {
    let u = crate::util::new_id().replace('-', "");
    format!("c-{}", &u[..12.min(u.len())])
}

fn plain_text(s: &str, max: usize) -> bool {
    s.chars().count() <= max && !s.chars().any(is_unsafe_id_char)
}

/// `#rrggbb`, exactly (the stored form of a label colour).
pub fn parse_color(s: &str) -> Option<Color> {
    let d = s.strip_prefix('#')?;
    if d.len() != 6 || !d.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    Color::parse(s).ok()
}

/// Why a custom label with this name and colour is refused: it would pass for a built-in one
/// (the same name in any letter case, or exactly the same colour), so a tab could look like
/// Production, Staging or Development without being it. `None`: fine.
pub fn lookalike(name: &str, color: Color) -> Option<String> {
    let name = name.trim();
    for b in builtins() {
        if b.name.to_lowercase() == name.to_lowercase() {
            return Some(format!(
                "\"{}\" is the name of a built-in label. Pick another name.",
                b.name
            ));
        }
        if b.color == color {
            return Some(format!(
                "That colour is the {} label's colour. Pick another colour.",
                b.name
            ));
        }
    }
    None
}

/// One entry of the stored list, checked. `None`: not usable.
fn read_entry(v: &Value) -> Option<EnvLabel> {
    let o = v.as_object()?;
    let id = o.get("id")?.as_str()?;
    if !valid_ref(id) {
        return None;
    }
    let badge = match o.get("badge") {
        None => true,
        Some(b) => b.as_bool()?,
    };
    if is_builtin(id) {
        let mut b = builtins().into_iter().find(|b| b.id == id)?;
        b.badge = badge;
        return Some(b);
    }
    let name = o.get("name")?.as_str()?.trim();
    let short = o.get("short").map_or(Some(""), Value::as_str)?.trim();
    if name.is_empty() || !plain_text(name, MAX_NAME) || !plain_text(short, MAX_SHORT) {
        return None;
    }
    let color = parse_color(o.get("color")?.as_str()?)?;
    if lookalike(name, color).is_some() {
        return None;
    }
    Some(EnvLabel {
        id: id.into(),
        name: name.into(),
        short: short.into(),
        color,
        badge,
        builtin: false,
    })
}

/// Every label there is: the built-ins (with the badge choice stored for them), then the
/// user's own. Unusable entries, repeated ids and entries past [`MAX_CUSTOM`] are skipped.
pub fn labels(stored: Option<&Value>) -> Vec<EnvLabel> {
    let mut out = builtins();
    let Some(list) = stored.and_then(Value::as_array) else {
        return out;
    };
    let mut seen: HashSet<String> = HashSet::new();
    let mut custom = 0;
    for e in list {
        let Some(l) = read_entry(e) else { continue };
        if !seen.insert(l.id.clone()) {
            continue;
        }
        if l.builtin {
            if let Some(slot) = out.iter_mut().find(|b| b.id == l.id) {
                slot.badge = l.badge;
            }
        } else if custom < MAX_CUSTOM {
            custom += 1;
            out.push(l);
        }
    }
    out
}

/// The stored list for these labels: only what differs from the built-ins (a built-in appears
/// only when its badge is switched off).
pub fn to_setting(all: &[EnvLabel]) -> Value {
    let mut list = Vec::new();
    for l in all {
        if l.builtin {
            if !l.badge {
                list.push(serde_json::json!({"id": l.id, "badge": false}));
            }
        } else {
            list.push(serde_json::json!({
                "id": l.id,
                "name": l.name,
                "short": l.short,
                "color": l.color.to_hex(),
                "badge": l.badge,
            }));
        }
    }
    Value::Array(list)
}

pub fn find<'a>(all: &'a [EnvLabel], id: &str) -> Option<&'a EnvLabel> {
    all.iter().find(|l| l.id == id)
}

/// The first of `candidates` (strongest first) that names a known label.
pub fn resolve<'a, 'b>(
    all: &'a [EnvLabel],
    candidates: impl IntoIterator<Item = Option<&'b str>>,
) -> Option<&'a EnvLabel> {
    candidates
        .into_iter()
        .flatten()
        .find_map(|id| find(all, id))
}

/// The labels of a folder and its ancestors, nearest first. `lookup` gives a folder's parent and
/// own label. A loop in the hierarchy (a bad sync) ends the walk.
pub fn folder_chain(
    start: Option<&str>,
    lookup: impl Fn(&str) -> Option<(Option<String>, Option<String>)>,
) -> Vec<Option<String>> {
    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut cur = start.map(str::to_string);
    while let Some(id) = cur {
        if !seen.insert(id.clone()) || seen.len() > 256 {
            break;
        }
        let Some((parent, label)) = lookup(&id) else {
            break;
        };
        out.push(label);
        cur = parent;
    }
    out
}

/// The label id stored in an `extra` map, when it is a well-formed id.
pub fn of_extra(extra: &Map<String, Value>) -> Option<&str> {
    extra
        .get(EXTRA_KEY)
        .and_then(Value::as_str)
        .filter(|s| valid_ref(s))
}

/// Set (`Some`) or remove (`None`) the label in an `extra` map.
pub fn set_extra(extra: &mut Map<String, Value>, id: Option<&str>) {
    match id {
        Some(id) if valid_ref(id) => {
            extra.insert(EXTRA_KEY.into(), Value::String(id.into()));
        }
        _ => {
            extra.remove(EXTRA_KEY);
        }
    }
}

/// Import check for the label in an `extra` map: removed, with a warning, when it is not a
/// well-formed id.
pub fn sanitize_extra(extra: &mut Map<String, Value>, what: &str, warnings: &mut Vec<String>) {
    let bad = match extra.get(EXTRA_KEY) {
        None => false,
        Some(Value::String(s)) => !valid_ref(s),
        Some(_) => true,
    };
    if bad {
        extra.remove(EXTRA_KEY);
        warnings.push(format!(
            "{what}: its environment label is not valid and was not imported"
        ));
    }
}

/// Whether `v` has the shape of the stored list (an array of objects, not too long). What each
/// entry holds is [`clean_list`]'s business.
pub fn list_shape_ok(v: &Value) -> bool {
    v.as_array()
        .is_some_and(|a| a.len() <= MAX_CUSTOM + 3 && a.iter().all(Value::is_object))
}

/// Import check for the stored list: unusable entries, repeated ids and surplus entries are
/// dropped with a warning, and each kept entry is rewritten in its canonical form (unknown
/// fields gone, a built-in reduced to its badge flag). `None` when `v` is not a list at all.
pub fn clean_list(v: &Value, warnings: &mut Vec<String>) -> Option<Value> {
    let list = v.as_array()?;
    let mut kept = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut custom = 0;
    let mut dropped = 0;
    for e in list.iter().take(MAX_CUSTOM + 64) {
        let Some(l) = read_entry(e) else {
            dropped += 1;
            continue;
        };
        if !seen.insert(l.id.clone()) || (!l.builtin && custom >= MAX_CUSTOM) {
            dropped += 1;
            continue;
        }
        if !l.builtin {
            custom += 1;
        }
        kept.push(l);
    }
    if list.len() > MAX_CUSTOM + 64 {
        dropped += list.len() - (MAX_CUSTOM + 64);
    }
    if dropped > 0 {
        warnings.push(format!(
            "settings: {dropped} environment label(s) were not valid and were not imported"
        ));
    }
    let mut all = builtins();
    for l in kept {
        match all.iter_mut().find(|b| b.id == l.id) {
            Some(slot) => slot.badge = l.badge,
            None => all.push(l),
        }
    }
    Some(to_setting(&all))
}

/// Merge a cleaned imported list (see [`clean_list`]) into the local one, whatever the import
/// strategy: labels are matched by id; an unknown id is added (up to [`MAX_CUSTOM`]); an id the
/// local list has keeps its local definition, and a built-in keeps its local badge flag (a file
/// never changes it). No local label is ever dropped, because bookmarks, folders and profiles
/// point at them by id. A collision whose definition differs, or a label that did not fit, is
/// reported in `warnings`.
pub fn merge_imported(
    local: Option<&Value>,
    imported: &Value,
    warnings: &mut Vec<String>,
) -> Value {
    let mut all = labels(local);
    let mut collided = 0;
    let mut surplus = 0;
    let mut custom = all.iter().filter(|l| !l.builtin).count();
    for l in labels(Some(imported)).into_iter().filter(|l| !l.builtin) {
        match all.iter().find(|x| x.id == l.id) {
            Some(mine) => {
                if *mine != l {
                    collided += 1;
                }
            }
            None if custom >= MAX_CUSTOM => surplus += 1,
            None => {
                custom += 1;
                all.push(l);
            }
        }
    }
    if collided > 0 {
        warnings.push(format!(
            "settings: {collided} environment label(s) already exist here with another definition; the local ones were kept"
        ));
    }
    if surplus > 0 {
        warnings.push(format!(
            "settings: {surplus} environment label(s) were not imported (at most {MAX_CUSTOM} of your own)"
        ));
    }
    to_setting(&all)
}

/// The ids in `used` that no label in `all` defines, each once, in first-seen order.
pub fn undefined_refs<'a>(
    all: &[EnvLabel],
    used: impl IntoIterator<Item = &'a str>,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for id in used {
        if find(all, id).is_none() && !out.iter().any(|o| o == id) {
            out.push(id.to_string());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_custom_label_cannot_pass_for_a_built_in_one() {
        let prod = builtins()[0].clone();
        let other = Color::new(1, 2, 3);
        // Same name, whatever the letter case or the spaces around it.
        for name in ["Production", "production", "PRODUCTION", "  Staging "] {
            assert!(lookalike(name, other).is_some(), "{name}");
        }
        // Same colour, exactly.
        assert!(lookalike("Mine", prod.color).is_some());
        assert!(lookalike("Mine", Color::new(prod.color.r, prod.color.g, 0)).is_none());
        assert!(lookalike("Mine", other).is_none());
        assert!(lookalike("Production 2", other).is_none());
        // The stored list drops such an entry (a typed row, an import), keeps a good one.
        let list = json!([
            {"id": "c-a", "name": "production", "short": "P", "color": "#010203"},
            {"id": "c-b", "name": "Mine", "short": "M", "color": prod.color.to_hex()},
            {"id": "c-c", "name": "Fine", "short": "F", "color": "#010203"},
        ]);
        let all = labels(Some(&list));
        assert_eq!(all.len(), 3 + 1);
        assert!(find(&all, "c-c").is_some());
        let mut w = Vec::new();
        let cleaned = clean_list(&list, &mut w).unwrap();
        assert_eq!(labels(Some(&cleaned)).len(), 4);
        assert_eq!(w.len(), 1);
    }

    #[test]
    fn merging_keeps_local_labels_and_adds_unknown_ones() {
        let local = json!([
            {"id": "staging", "badge": false},
            {"id": "c-mine", "name": "Mine", "short": "M", "color": "#112233", "badge": true},
        ]);
        let imported = json!([
            {"id": "staging", "badge": true},
            {"id": "production", "badge": false},
            {"id": "c-mine", "name": "Theirs", "short": "T", "color": "#445566", "badge": true},
            {"id": "c-new", "name": "New", "short": "N", "color": "#778899", "badge": true},
        ]);
        let mut w = Vec::new();
        let out = merge_imported(Some(&local), &imported, &mut w);
        let all = labels(Some(&out));
        assert!(
            !find(&all, "staging").unwrap().badge,
            "local badge flag kept"
        );
        assert!(
            find(&all, "production").unwrap().badge,
            "a file cannot switch a badge off"
        );
        assert_eq!(find(&all, "c-mine").unwrap().name, "Mine");
        assert_eq!(find(&all, "c-new").unwrap().name, "New");
        assert_eq!(w.len(), 1, "{w:?}");
        let mut w = Vec::new();
        let out = merge_imported(None, &imported, &mut w);
        assert_eq!(labels(Some(&out)).len(), 3 + 2);
        assert!(w.is_empty());
    }

    #[test]
    fn merging_respects_the_limit_and_names_undefined_refs() {
        let many = |p: &str, n: usize| {
            Value::Array(
                (0..n)
                    .map(|i| json!({"id": format!("c-{p}{i}"), "name": "x", "color": "#336699"}))
                    .collect(),
            )
        };
        let mut w = Vec::new();
        let out = merge_imported(Some(&many("a", 30)), &many("b", 5), &mut w);
        assert_eq!(labels(Some(&out)).len(), 3 + MAX_CUSTOM);
        assert_eq!(w.len(), 1);
        let all = labels(None);
        assert_eq!(
            undefined_refs(&all, ["production", "c-x", "c-y", "c-x"]),
            ["c-x", "c-y"]
        );
    }

    #[test]
    fn clean_list_limits_and_valid_ref_boundary() {
        // More than 96 entries: the surplus is dropped and counted.
        let list: Vec<Value> = (0..200)
            .map(|i| json!({"id": format!("c-{i}"), "name": "x", "color": "#336699"}))
            .collect();
        let mut w = Vec::new();
        let out = clean_list(&Value::Array(list), &mut w).unwrap();
        assert_eq!(out.as_array().unwrap().len(), MAX_CUSTOM);
        assert_eq!(w.len(), 1);
        assert!(w[0].starts_with("settings: 168 "), "{w:?}");
        // Huge strings are refused, not stored.
        let huge = "x".repeat(1_000_000);
        let mut w = Vec::new();
        let out = clean_list(
            &json!([
                {"id": "c-a", "name": huge, "color": "#336699"},
                {"id": "c-b", "name": "ok", "short": huge, "color": "#336699"},
                {"id": huge, "name": "ok", "color": "#336699"},
            ]),
            &mut w,
        )
        .unwrap();
        assert_eq!(out, json!([]));
        assert_eq!(w.len(), 1);
    }

    #[test]
    fn valid_ref_accepts_exactly_the_documented_length() {
        // `c-` plus 1 to 38 characters: 40 in all (MAX_CUSTOM_ID).
        assert!(valid_ref(&format!("c-{}", "a".repeat(38))));
        assert!(!valid_ref(&format!("c-{}", "a".repeat(39))));
        assert!(valid_ref("c-a"));
        assert!(!valid_ref("c-"));
    }

    #[test]
    fn built_ins_are_fixed_and_distinct() {
        let b = builtins();
        assert_eq!(b.len(), 3);
        assert_eq!(b[0].short, "PROD");
        assert_eq!(b[1].short, "STG");
        assert_eq!(b[2].short, "DEV");
        assert!(b.iter().all(|l| l.builtin && l.badge && valid_ref(&l.id)));
        assert_ne!(b[0].color, b[1].color);
        assert_ne!(b[1].color, b[2].color);
    }

    #[test]
    fn ids_are_checked() {
        assert!(valid_ref("production"));
        assert!(valid_ref("c-0a1b2c3d4e5f"));
        assert!(valid_ref(&new_custom_id()));
        for bad in [
            "",
            "c-",
            "prod",
            "Production",
            "c-UPPER",
            "c-a b",
            "c-\u{200b}x",
            "c-é",
            &format!("c-{}", "a".repeat(39)),
        ] {
            assert!(!valid_ref(bad), "{bad:?}");
        }
        assert_ne!(new_custom_id(), new_custom_id());
    }

    #[test]
    fn colours_must_be_six_hex_digits() {
        assert_eq!(parse_color("#00ff7f"), Some(Color::new(0, 255, 127)));
        for bad in [
            "", "00ff7f", "#0f7", "#+f0000", "#gggggg", "#00ff7f0", "red",
        ] {
            assert_eq!(parse_color(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn labels_are_the_built_ins_plus_the_valid_custom_ones() {
        let stored = json!([
            {"id": "c-aaa", "name": "Lab", "short": "LAB", "color": "#336699", "badge": false},
            {"id": "c-aaa", "name": "Again", "short": "X", "color": "#000000"},
            {"id": "c-bbb", "name": "", "short": "B", "color": "#336699"},
            {"id": "c-ccc", "name": "No colour", "short": "C"},
            {"id": "c-ddd", "name": "Long", "short": "TOOLONGBADGE", "color": "#336699"},
            {"id": "staging", "badge": false, "name": "ignored", "color": "#000000"},
            "not an object",
            {"id": "c-eee", "name": "Bidi\u{202e}", "short": "E", "color": "#336699"},
            {"id": "c-fff", "name": "Plain", "color": "#336699"},
        ]);
        let all = labels(Some(&stored));
        let ids: Vec<&str> = all.iter().map(|l| l.id.as_str()).collect();
        assert_eq!(
            ids,
            ["production", "staging", "development", "c-aaa", "c-fff"]
        );
        let lab = find(&all, "c-aaa").unwrap();
        assert_eq!(
            (lab.name.as_str(), lab.short.as_str(), lab.badge),
            ("Lab", "LAB", false)
        );
        // A built-in keeps its colour and name; only its badge flag can change.
        let stg = find(&all, "staging").unwrap();
        assert_eq!(stg.color, builtins()[1].color);
        assert!(!stg.badge);
        assert!(find(&all, "c-fff").unwrap().short.is_empty());
        assert_eq!(labels(None).len(), 3);
        assert_eq!(labels(Some(&json!("junk"))).len(), 3);
    }

    #[test]
    fn at_most_32_custom_labels() {
        let list: Vec<Value> = (0..50)
            .map(|i| json!({"id": format!("c-{i}"), "name": "x", "color": "#336699"}))
            .collect();
        assert_eq!(labels(Some(&Value::Array(list))).len(), 3 + MAX_CUSTOM);
    }

    #[test]
    fn the_stored_form_round_trips() {
        let mut all = builtins();
        all[2].badge = false;
        all.push(EnvLabel {
            id: new_custom_id(),
            name: "Lab".into(),
            short: "LAB".into(),
            color: Color::new(1, 2, 3),
            badge: true,
            builtin: false,
        });
        let v = to_setting(&all);
        assert_eq!(v.as_array().unwrap().len(), 2, "only what differs");
        assert_eq!(labels(Some(&v)), all);
        assert_eq!(to_setting(&builtins()), json!([]));
    }

    #[test]
    fn the_strongest_known_label_wins_and_a_dangling_one_is_skipped() {
        let all = labels(None);
        let pick = |c: &[Option<&str>]| resolve(&all, c.iter().copied()).map(|l| l.id.as_str());
        assert_eq!(
            pick(&[Some("staging"), Some("production"), Some("development")]),
            Some("staging")
        );
        assert_eq!(
            pick(&[None, Some("production"), Some("development")]),
            Some("production")
        );
        // A deleted custom label does not hide the folder's label.
        assert_eq!(
            pick(&[Some("c-gone"), Some("development")]),
            Some("development")
        );
        assert_eq!(pick(&[Some("c-gone"), None]), None);
        assert_eq!(pick(&[]), None);
    }

    #[test]
    fn the_folder_chain_goes_up_and_survives_a_loop() {
        let lookup = |id: &str| match id {
            "leaf" => Some((Some("mid".to_string()), None)),
            "mid" => Some((Some("top".to_string()), Some("staging".to_string()))),
            "top" => Some((None, Some("production".to_string()))),
            "a" => Some((Some("b".to_string()), None)),
            "b" => Some((Some("a".to_string()), None)),
            _ => None,
        };
        assert_eq!(
            folder_chain(Some("leaf"), lookup),
            [None, Some("staging".into()), Some("production".into())]
        );
        assert_eq!(folder_chain(None, lookup), Vec::<Option<String>>::new());
        assert_eq!(folder_chain(Some("missing"), lookup).len(), 0);
        assert_eq!(folder_chain(Some("a"), lookup).len(), 2);
    }

    #[test]
    fn extra_maps_carry_the_label() {
        let mut m = Map::new();
        assert_eq!(of_extra(&m), None);
        set_extra(&mut m, Some("production"));
        assert_eq!(of_extra(&m), Some("production"));
        set_extra(&mut m, Some("not valid"));
        assert_eq!(of_extra(&m), None, "a bad id removes it");
        set_extra(&mut m, Some("c-abc"));
        set_extra(&mut m, None);
        assert!(m.is_empty());
        m.insert(EXTRA_KEY.into(), json!(7));
        assert_eq!(of_extra(&m), None);
    }

    #[test]
    fn an_import_drops_a_bad_label_and_says_so() {
        for bad in [
            json!(7),
            json!("prod uction"),
            json!(["production"]),
            json!(""),
        ] {
            let mut m = Map::new();
            m.insert(EXTRA_KEY.into(), bad);
            m.insert("other".into(), json!(1));
            let mut w = Vec::new();
            sanitize_extra(&mut m, "bookmark \"x\"", &mut w);
            assert!(!m.contains_key(EXTRA_KEY));
            assert!(m.contains_key("other"));
            assert_eq!(w.len(), 1);
        }
        let mut ok = Map::new();
        ok.insert(EXTRA_KEY.into(), json!("c-abc"));
        let mut w = Vec::new();
        sanitize_extra(&mut ok, "x", &mut w);
        assert!(ok.contains_key(EXTRA_KEY) && w.is_empty());
    }

    #[test]
    fn an_imported_list_is_rewritten_clean() {
        let v = json!([
            {"id": "c-aaa", "name": "Lab", "short": "LAB", "color": "#336699", "evil": {"x": 1}},
            {"id": "c-bbb", "name": "Bad colour", "color": "blue"},
            {"id": "development", "badge": false, "color": "#000000"},
            {"id": "production"},
        ]);
        let mut w = Vec::new();
        let out = clean_list(&v, &mut w).unwrap();
        assert_eq!(w.len(), 1, "{w:?}");
        let a = out.as_array().unwrap();
        assert_eq!(a.len(), 2);
        assert_eq!(a[0], json!({"id": "development", "badge": false}));
        assert_eq!(a[1]["id"], "c-aaa");
        assert!(a[1].get("evil").is_none());
        assert_eq!(clean_list(&json!({"id": "x"}), &mut w), None);
        assert!(list_shape_ok(&v));
        assert!(!list_shape_ok(&json!([1])));
        assert!(!list_shape_ok(&json!("x")));
    }
}
