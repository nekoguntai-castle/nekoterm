//! The settings as a JSON file: a view of the store for backup, diffing and hand editing
//! (`docs/ui-design.md`, principle 8 and decision D4). The store stays the source of truth; this
//! module only turns [`AppSettings`] into text and text back into a checked change. No UI, no
//! file access.
//!
//! # What the file holds
//!
//! One JSON object keyed by registry key (`font_size`, `theme_id`, ...), in registry order, with a
//! `_comment` field first. It carries the settings that are **portable and not secret-adjacent**
//! (the same allow-list an export file uses, `settings::PORTABLE_SETTINGS`). Left out, so an edit
//! or a pasted file cannot change them: the secret storage choice and auto-lock, the default
//! shell and its arguments, the session log settings (a log directory and "log typed input" are
//! machine decisions), and the generic `ui.*` keys (window state, confirmed shortcuts).
//!
//! # How a file is imported ([`import`])
//!
//! * [`import_since`] skips keys whose value equals the same key in a baseline text (the file as
//!   last written), so a stale snapshot never undoes a later change; lists and objects over
//!   [`MAX_ENTRIES`] are rejected.
//! * The text must be a JSON object; otherwise nothing is applied and the parse error is
//!   returned.
//! * Keys that start with `_` or `$` (`_comment`, `$schema`) are comments and are skipped.
//! * Every other key is looked up in the registry. Not found: reported as unknown, ignored.
//!   Found but not in the file's key set (machine-local, secret-adjacent): rejected, ignored.
//! * A value that has the wrong type or range ([`SettingInfo::check_value`]), or whose change
//!   makes the settings invalid ([`validate_map`] on the result), is rejected with a reason and
//!   **the setting keeps its current value**. D4 says a bad value "falls back to the default";
//!   here it falls back to what is stored now instead, because the file is edited while the
//!   app runs and a typo in one line must not silently throw away a value the user set. The
//!   rejection is reported so the notice is visible either way.
//! * A key that is **missing** from the file leaves its setting unchanged (it is not reset).
//!   Partial files are legitimate (keep only the lines you care about), a file written by an
//!   older build lacks newer settings, and "reset to default" is an explicit action in the UI.
//! * After the per-key checks the whole result goes through [`validate_map`] once more. If that
//!   fails (a rule that looks at several values) nothing at all is applied.
//! * Values are never put in a [`Report`], only keys and reasons.

use serde_json::{Map, Value};

use crate::settings::AppSettings;
use crate::settings_registry::{self as registry, Kind, SettingInfo};

/// First field of the file.
pub const COMMENT_KEY: &str = "_comment";

const COMMENT: &str = "NekoTerm settings. Edit and save; changes apply while Settings is open. \
Missing keys are left unchanged. A value that is not valid is ignored and reported. Machine-local \
settings (shell, auto-lock, logging, secret storage) are not in this file.";

/// Longest file read by [`import`]; a settings file is a few kilobytes.
pub const MAX_BYTES: usize = 1024 * 1024;

/// Whether a setting is part of the JSON file.
pub fn in_file(info: &SettingInfo) -> bool {
    info.portable && !info.secret_adjacent
}

/// The settings in the file, in registry order.
pub fn file_settings() -> impl Iterator<Item = &'static SettingInfo> {
    registry::all().iter().filter(|i| in_file(i))
}

/// The file text for `s`: pretty JSON, `_comment` first, then the settings in registry order,
/// ending with a newline.
pub fn export(s: &AppSettings) -> String {
    let mut out = String::from("{\n");
    let s_map = settings_object(s);
    let mut entries: Vec<(String, Value)> = vec![(COMMENT_KEY.into(), Value::from(COMMENT))];
    for i in file_settings() {
        let v = i.stored_value_in(&s_map);
        let v = if v.is_null() {
            i.default.effective_json()
        } else {
            v
        };
        entries.push((i.key.to_string(), v));
    }
    let last = entries.len().saturating_sub(1);
    for (n, (k, v)) in entries.iter().enumerate() {
        let key = Value::from(k.as_str()).to_string();
        let body = serde_json::to_string_pretty(v).unwrap_or_else(|_| "null".into());
        out.push_str("  ");
        out.push_str(&key);
        out.push_str(": ");
        out.push_str(&body.replace('\n', "\n  "));
        out.push_str(if n == last { "\n" } else { ",\n" });
    }
    out.push_str("}\n");
    out
}

/// One setting an import refused, and why. The reason never contains the value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rejected {
    pub key: String,
    pub reason: String,
}

/// What an import did, for the notice shown to the user.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    /// Settings whose value changed.
    pub applied: Vec<String>,
    /// Settings in the file whose value was already the current one.
    pub unchanged: Vec<String>,
    /// Keys the registry does not know (typos, settings from a newer build).
    pub unknown: Vec<String>,
    /// Known keys whose value was refused; they keep their current value.
    pub rejected: Vec<Rejected>,
    /// Set when the whole file was refused (every setting keeps its current value).
    pub failed: Option<String>,
}

impl Report {
    /// Anything the user should look at: an unknown key, a refused value or a refused file.
    pub fn has_problems(&self) -> bool {
        !self.unknown.is_empty() || !self.rejected.is_empty() || self.failed.is_some()
    }

    /// A short multi-part sentence for a toast.
    pub fn summary(&self) -> String {
        if let Some(why) = &self.failed {
            return format!("Settings file not applied: {why}.");
        }
        let mut parts = Vec::new();
        if self.applied.is_empty() {
            parts.push("No settings changed".to_string());
        } else {
            parts.push(format!(
                "Applied {} setting{}: {}",
                self.applied.len(),
                plural(self.applied.len()),
                list(&self.applied)
            ));
        }
        if !self.rejected.is_empty() {
            let items: Vec<String> = self
                .rejected
                .iter()
                .map(|r| format!("{} ({})", r.key, r.reason))
                .collect();
            parts.push(format!(
                "kept the current value of {}",
                items
                    .iter()
                    .take(MAX_LISTED)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("; ")
                    + &more(items.len())
            ));
        }
        if !self.unknown.is_empty() {
            parts.push(format!(
                "ignored unknown key{}: {}",
                plural(self.unknown.len()),
                list(&self.unknown)
            ));
        }
        format!("{}.", parts.join(". "))
    }
}

const MAX_LISTED: usize = 4;

fn plural(n: usize) -> &'static str {
    if n == 1 {
        ""
    } else {
        "s"
    }
}

fn more(n: usize) -> String {
    if n > MAX_LISTED {
        format!(" and {} more", n - MAX_LISTED)
    } else {
        String::new()
    }
}

fn list(items: &[String]) -> String {
    items
        .iter()
        .take(MAX_LISTED)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ")
        + &more(items.len())
}

/// The result of [`import`]: the settings with the accepted values applied, and the report.
#[derive(Debug, Clone, PartialEq)]
pub struct Import {
    /// The current settings with the accepted values written in. Equal to the input when nothing
    /// applied.
    pub settings: AppSettings,
    pub report: Report,
}

impl Import {
    /// Write the applied values into `target` (the settings as they are at the moment of the
    /// store write, which may have changed since [`import`] read them): only the applied keys are
    /// touched.
    pub fn apply_to(&self, target: &mut AppSettings) {
        for key in &self.report.applied {
            if let Some(info) = registry::find(key) {
                info.copy_from(&self.settings, target);
            }
        }
    }

    /// Take back one applied key because the caller knows something the registry does not (a
    /// theme that is not installed): the setting returns to its value in `current`, and the key
    /// moves from `applied` to `rejected` with `reason`.
    pub fn reject_applied(&mut self, current: &AppSettings, key: &str, reason: &str) {
        let Some(info) = registry::find(key) else {
            return;
        };
        if let Some(n) = self.report.applied.iter().position(|k| k == key) {
            self.report.applied.remove(n);
            info.copy_from(current, &mut self.settings);
            self.report.rejected.push(Rejected {
                key: key.to_string(),
                reason: reason.to_string(),
            });
        }
    }
}

/// A key from the file, made safe to show: no control characters, at most 60 characters.
fn display_key(k: &str) -> String {
    let clean: String = k
        .chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect();
    if clean.chars().count() > 60 {
        let cut: String = clean.chars().take(57).collect();
        format!("{cut}...")
    } else {
        clean
    }
}

/// Longest list or object a value may hold (keybindings, shell arguments).
pub const MAX_ENTRIES: usize = 500;

/// A comment key, or a key whose value is the same as in the baseline.
fn comment_or_untouched(key: &str, value: &Value, baseline: &Map<String, Value>) -> bool {
    key.starts_with('_')
        || key.starts_with('$')
        || baseline.get(key).is_some_and(|b| same(b, value))
}

fn expected(info: &SettingInfo) -> String {
    match info.kind {
        Kind::Bool => "expected true or false".into(),
        Kind::Int { min, max } => format!("expected a whole number from {min} to {max}"),
        Kind::Float { min, max } => format!("expected a number from {min} to {max}"),
        Kind::Text => "expected text".into(),
        Kind::Choice(c) => format!(
            "expected one of {}",
            c.iter().map(|c| c.value).collect::<Vec<_>>().join(", ")
        ),
        Kind::TextList => "expected a list of text".into(),
        Kind::ChordMap => "expected an object of text values".into(),
        Kind::ObjectList => "expected a list of objects".into(),
        Kind::Toolbar => "expected a valid toolbar configuration object".into(),
    }
}

fn settings_object(s: &AppSettings) -> Map<String, Value> {
    match serde_json::to_value(s) {
        Ok(Value::Object(m)) => m,
        _ => Map::new(),
    }
}

/// Put `v` at the setting's place in a serialised `AppSettings`.
fn put(map: &mut Map<String, Value>, info: &SettingInfo, v: Value) {
    match info.field {
        Some(f) => {
            if let Some(o) = map.get_mut(info.row).and_then(Value::as_object_mut) {
                o.insert(f.to_string(), v);
            }
        }
        None => {
            map.insert(info.row.to_string(), v);
        }
    }
}

fn same(a: &Value, b: &Value) -> bool {
    match (a.as_f64(), b.as_f64()) {
        (Some(x), Some(y)) => x == y,
        _ => a == b,
    }
}

/// Check `text` against the registry and work out what it would change in `current`.
/// Pure: nothing is written; see the module docs for the rules.
pub fn import(current: &AppSettings, text: &str) -> Import {
    import_with(current, text, in_file, &Map::new())
}

/// [`import`] that only looks at keys whose value in `text` differs from the same key in
/// `baseline_text` (the file as last written or last imported). The file is a snapshot, so a
/// key the user did not touch in the file must not undo a change made in Settings since: it
/// is skipped, not even reported. An unreadable baseline counts as empty (every key counts).
pub fn import_since(current: &AppSettings, text: &str, baseline_text: &str) -> Import {
    let base = match serde_json::from_str::<Value>(baseline_text) {
        Ok(Value::Object(m)) => m,
        _ => Map::new(),
    };
    import_with(current, text, in_file, &base)
}

fn fail(current: &AppSettings, report: Report, why: String) -> Import {
    Import {
        settings: current.clone(),
        report: Report {
            failed: Some(why),
            ..report
        },
    }
}

/// [`import`] with the set of accepted settings chosen by `allow` (tests widen it to reach rules
/// that need non-portable settings).
fn import_with(
    current: &AppSettings,
    text: &str,
    allow: fn(&SettingInfo) -> bool,
    baseline: &Map<String, Value>,
) -> Import {
    let mut report = Report::default();
    if text.len() > MAX_BYTES {
        return fail(current, report, "the file is larger than 1 MiB".into());
    }
    let doc: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => {
            return fail(
                current,
                report,
                format!("not valid JSON (line {}, column {})", e.line(), e.column()),
            )
        }
    };
    let Value::Object(doc) = doc else {
        return fail(
            current,
            report,
            "the top level must be a JSON object".into(),
        );
    };

    let current_map = settings_object(current);
    let mut map = current_map.clone();
    for (key, value) in &doc {
        if comment_or_untouched(key, value, baseline) {
            continue;
        }
        let Some(info) = registry::find(key) else {
            report.unknown.push(display_key(key));
            continue;
        };
        let reject = |report: &mut Report, reason: String| {
            report.rejected.push(Rejected {
                key: info.key.to_string(),
                reason,
            })
        };
        if !allow(info) {
            reject(
                &mut report,
                "not changed from this file; use Settings".into(),
            );
            continue;
        }
        if !info.check_value(value) {
            reject(&mut report, expected(info));
            continue;
        }
        if value.as_array().map_or(0, Vec::len) > MAX_ENTRIES
            || value.as_object().map_or(0, Map::len) > MAX_ENTRIES
        {
            reject(&mut report, format!("more than {MAX_ENTRIES} entries"));
            continue;
        }
        // The value alone must leave valid settings (text limits, rules between fields).
        let mut trial = map.clone();
        put(&mut trial, info, value.clone());
        if let Err(why) = registry::validate_map(&trial) {
            reject(&mut report, why);
            continue;
        }
        map = trial;
    }

    // The whole result, once more, as one document.
    if let Err(why) = registry::validate_map(&map) {
        return fail(current, report, why);
    }
    let settings = match serde_json::from_value::<AppSettings>(Value::Object(map)) {
        Ok(s) => s,
        Err(_) => return fail(current, report, "a setting has the wrong shape".into()),
    };
    let settings_map = settings_object(&settings);

    for (key, value) in doc
        .iter()
        .filter(|(k, v)| !comment_or_untouched(k, v, baseline))
    {
        let Some(info) = registry::find(key) else {
            continue;
        };
        let _ = value;
        if report.rejected.iter().any(|r| r.key == info.key) {
            continue;
        }
        if same(
            &info.stored_value_in(&current_map),
            &info.stored_value_in(&settings_map),
        ) {
            report.unchanged.push(info.key.to_string());
        } else {
            report.applied.push(info.key.to_string());
        }
    }
    // The JSON map's iteration order depends on serde_json's features (sorted keys, or insertion
    // order with `preserve_order`), which feature unification can switch per platform: report in
    // registry order so the result is the same everywhere.
    let rank = |k: &str| {
        registry::all()
            .iter()
            .position(|i| i.key == k)
            .unwrap_or(usize::MAX)
    };
    report.applied.sort_by_key(|k| rank(k));
    report.unchanged.sort_by_key(|k| rank(k));
    report.rejected.sort_by_key(|r| rank(&r.key));
    report.unknown.sort();
    Import { settings, report }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::CursorStyle;
    use serde_json::json;

    fn allow_all(_: &SettingInfo) -> bool {
        true
    }

    fn sample() -> AppSettings {
        AppSettings {
            font_family: "Cascadia Mono".into(),
            font_size: 15.5,
            theme_id: "some-theme".into(),
            scrollback_lines: 5000,
            cursor_style: CursorStyle::Beam,
            cursor_blink: true,
            copy_on_select: true,
            confirm_on_close: false,
            keybindings: [("new_tab".to_string(), "ctrl-shift-t".to_string())].into(),
            history_max_connections: 7,
            ..AppSettings::default()
        }
    }

    #[test]
    fn export_is_pretty_json_in_registry_order_with_a_comment_first() {
        let text = export(&AppSettings::default());
        assert!(text.ends_with("}\n"));
        let v: Value = serde_json::from_str(&text).unwrap();
        let obj = v.as_object().unwrap();
        assert!(obj[COMMENT_KEY].is_string());
        let positions: Vec<usize> = std::iter::once(COMMENT_KEY)
            .chain(file_settings().map(|i| i.key))
            .map(|k| text.find(&format!("\"{k}\":")).unwrap())
            .collect();
        assert!(positions.windows(2).all(|w| w[0] < w[1]), "{positions:?}");
        assert!(text.contains("\n  \"font_size\": 14.0"), "{text}");
    }

    #[test]
    fn export_has_only_portable_non_secret_settings() {
        let mut s = AppSettings {
            default_shell: Some("/bin/secret-shell".into()),
            ..AppSettings::default()
        };
        s.session_log.directory = "/var/private-logs".into();
        s.extra.insert("ui.sidebar_width".into(), json!(321.0));
        let text = export(&s);
        let v: Value = serde_json::from_str(&text).unwrap();
        let keys: Vec<&String> = v.as_object().unwrap().keys().collect();
        for i in registry::all() {
            assert_eq!(
                keys.iter().any(|k| *k == i.key),
                in_file(i) && i.key != COMMENT_KEY,
                "{}",
                i.key
            );
        }
        for banned in [
            "secret_backend",
            "auto_lock_minutes",
            "default_shell",
            "session_log",
            "ui.",
        ] {
            assert!(!keys.iter().any(|k| k.starts_with(banned)), "{banned}");
        }
        assert!(!text.contains("secret-shell") && !text.contains("private-logs"));
        assert!(!text.contains("321"));
    }

    #[test]
    fn export_matches_the_export_allow_list() {
        let names: Vec<&str> = file_settings().map(|i| i.row).collect();
        let mut allow = crate::settings::PORTABLE_SETTINGS.to_vec();
        allow.sort_unstable();
        let mut got = names.clone();
        got.sort_unstable();
        assert_eq!(got, allow);
    }

    #[test]
    fn round_trip_changes_nothing() {
        let s = sample();
        let imp = import(&s, &export(&s));
        assert_eq!(imp.settings, s);
        assert!(imp.report.applied.is_empty(), "{:?}", imp.report);
        assert!(imp.report.unknown.is_empty() && imp.report.rejected.is_empty());
        assert_eq!(imp.report.unchanged.len(), file_settings().count());
        assert!(!imp.report.has_problems());
    }

    #[test]
    fn round_trip_into_other_settings_reproduces_the_exported_ones() {
        let src = sample();
        let dst = AppSettings {
            default_shell: Some("zsh".into()),
            auto_lock_minutes: 3,
            ..AppSettings::default()
        };
        let imp = import(&dst, &export(&src));
        let mut expect = src.clone();
        expect.default_shell = dst.default_shell.clone();
        expect.auto_lock_minutes = 3;
        assert_eq!(imp.settings, expect);
        assert!(imp.report.applied.contains(&"font_size".to_string()));
        assert!(!imp.report.has_problems());
    }

    #[test]
    fn valid_values_apply_and_are_reported() {
        let cur = AppSettings::default();
        let imp = import(&cur, r#"{"font_size": 18, "cursor_style": "underline"}"#);
        assert_eq!(imp.settings.font_size, 18.0);
        assert_eq!(imp.settings.cursor_style, CursorStyle::Underline);
        // Registry order, whatever the JSON map's order.
        assert_eq!(imp.report.applied, vec!["font_size", "cursor_style"]);
        assert!(!imp.report.has_problems());
    }

    #[test]
    fn unknown_keys_are_reported_and_ignored() {
        let cur = AppSettings::default();
        let imp = import(
            &cur,
            r#"{"font_sise": 18, "$schema": "x", "_comment": "c"}"#,
        );
        assert_eq!(imp.report.unknown, vec!["font_sise"]);
        assert_eq!(imp.settings, cur);
        assert!(imp.report.has_problems());
        assert!(imp.report.summary().contains("font_sise"));
    }

    #[test]
    fn unknown_key_names_are_shown_safely() {
        let long = "k".repeat(500);
        let text = serde_json::to_string(&json!({ long.clone(): 1, "a\u{1b}[31mb": 2 })).unwrap();
        let imp = import(&AppSettings::default(), &text);
        assert!(imp.report.unknown.iter().all(|k| k.chars().count() <= 60));
        assert!(imp.report.unknown.iter().all(|k| !k.contains('\u{1b}')));
    }

    #[test]
    fn wrong_type_keeps_the_current_value_and_the_rest_applies() {
        let cur = sample();
        let imp = import(
            &cur,
            r#"{"font_size": "big", "scrollback_lines": 100, "cursor_blink": "yes"}"#,
        );
        assert_eq!(imp.settings.font_size, 15.5);
        assert!(imp.settings.cursor_blink);
        assert_eq!(imp.settings.scrollback_lines, 100);
        let keys: Vec<&str> = imp.report.rejected.iter().map(|r| r.key.as_str()).collect();
        assert_eq!(keys, vec!["font_size", "cursor_blink"]);
        assert!(imp.report.rejected[0].reason.contains("expected a number"));
        assert_eq!(imp.report.applied, vec!["scrollback_lines"]);
        assert!(imp.report.failed.is_none());
    }

    #[test]
    fn out_of_range_and_bad_choice_are_rejected() {
        let cur = sample();
        let imp = import(
            &cur,
            r#"{"font_size": 9000, "cursor_style": "blob", "scrollback_lines": -5}"#,
        );
        assert_eq!(imp.settings, cur);
        assert_eq!(imp.report.rejected.len(), 3);
        assert!(imp
            .report
            .rejected
            .iter()
            .any(|r| r.key == "cursor_style" && r.reason.contains("block")));
        assert!(imp.report.applied.is_empty());
    }

    #[test]
    fn a_missing_key_is_left_unchanged_not_reset() {
        let cur = sample();
        let imp = import(&cur, r#"{"font_size": 20}"#);
        assert_eq!(imp.settings.font_size, 20.0);
        // everything else keeps its non-default value
        let mut expect = cur.clone();
        expect.font_size = 20.0;
        assert_eq!(imp.settings, expect);
        assert_eq!(imp.report.applied, vec!["font_size"]);
        let empty = import(&cur, "{}");
        assert_eq!(empty.settings, cur);
        assert!(empty.report.summary().starts_with("No settings changed"));
    }

    #[test]
    fn settings_outside_the_file_cannot_be_changed_by_it() {
        let cur = AppSettings::default();
        let imp = import(
            &cur,
            r#"{"auto_lock_minutes": 0, "default_shell": "evil", "secret_backend": "vault",
                "session_log.directory": "/x", "ui.confirmed_bindings": ["a"]}"#,
        );
        assert_eq!(imp.settings, cur);
        assert_eq!(imp.report.rejected.len(), 5);
        assert!(imp.report.unknown.is_empty());
    }

    #[test]
    fn a_cross_field_rule_failure_rejects_that_key() {
        // Rotation on with zero files kept is refused by `LogSettings::validate`.
        let mut cur = AppSettings::default();
        cur.session_log.rotate_mib = 0;
        cur.session_log.keep = 0;
        let imp = import_with(
            &cur,
            r#"{"session_log.rotate_mib": 10}"#,
            allow_all,
            &Map::new(),
        );
        assert_eq!(imp.settings, cur);
        assert_eq!(imp.report.rejected.len(), 1);
        assert!(imp.report.rejected[0].reason.contains("at least 1"));
        // A pair that is valid together applies; each is checked in file order against the
        // result so far.
        let ok = import_with(
            &cur,
            r#"{"session_log.keep": 3, "session_log.rotate_mib": 10}"#,
            allow_all,
            &Map::new(),
        );
        assert_eq!(ok.settings.session_log.keep, 3);
        assert_eq!(ok.settings.session_log.rotate_mib, 10);
        assert!(ok.report.rejected.is_empty());
    }

    #[test]
    fn text_limits_come_from_the_whole_settings_check() {
        let cur = AppSettings::default();
        let long = "x".repeat(600);
        let text = serde_json::to_string(&json!({ "font_family": long })).unwrap();
        let imp = import(&cur, &text);
        assert_eq!(imp.settings, cur);
        assert_eq!(imp.report.rejected[0].key, "font_family");
        assert!(imp.report.rejected[0].reason.contains("text length"));
    }

    #[test]
    fn parse_errors_and_non_objects_apply_nothing() {
        let cur = sample();
        for bad in ["{\"font_size\": ", "[1,2]", "", "42", "null"] {
            let imp = import(&cur, bad);
            assert_eq!(imp.settings, cur, "{bad}");
            assert!(imp.report.failed.is_some(), "{bad}");
            assert!(imp.report.applied.is_empty());
            assert!(imp
                .report
                .summary()
                .starts_with("Settings file not applied"));
        }
        let e = import(&cur, "{\n  \"a\": ,\n}");
        assert!(e.report.failed.unwrap().contains("line 2"));
    }

    #[test]
    fn an_oversized_file_is_refused() {
        let big = format!("{{\"_comment\": \"{}\"}}", "x".repeat(MAX_BYTES));
        assert!(import(&AppSettings::default(), &big)
            .report
            .failed
            .is_some());
    }

    #[test]
    fn the_report_never_holds_a_value() {
        let cur = AppSettings::default();
        let imp = import(
            &cur,
            r#"{"default_shell": "TOPSECRETVALUE", "font_size": "TOPSECRETVALUE2",
                "nope": "TOPSECRETVALUE3"}"#,
        );
        let all = format!("{:?} {}", imp.report, imp.report.summary());
        assert!(!all.contains("TOPSECRET"), "{all}");
    }

    #[test]
    fn apply_to_touches_only_applied_keys() {
        let cur = AppSettings::default();
        let imp = import(&cur, r#"{"font_size": 22, "scrollback_lines": 1}"#);
        // The store changed meanwhile: the theme was set elsewhere.
        let mut target = AppSettings {
            theme_id: "changed-elsewhere".into(),
            ..AppSettings::default()
        };
        imp.apply_to(&mut target);
        assert_eq!(target.font_size, 22.0);
        assert_eq!(target.scrollback_lines, 1);
        assert_eq!(target.theme_id, "changed-elsewhere");
    }

    #[test]
    fn summary_lists_applied_rejected_and_unknown() {
        let imp = import(
            &AppSettings::default(),
            r#"{"font_size": 20, "theme_id": 5, "zzz": 1}"#,
        );
        let s = imp.report.summary();
        assert!(s.contains("Applied 1 setting: font_size"), "{s}");
        assert!(s.contains("kept the current value of theme_id"), "{s}");
        assert!(s.contains("unknown key: zzz"), "{s}");
    }

    #[test]
    fn integers_given_as_floats_and_floats_as_integers() {
        let cur = AppSettings::default();
        let imp = import(&cur, r#"{"font_size": 14, "scrollback_lines": 10000.0}"#);
        // 14 equals the stored 14.0; 10000.0 is not a whole number type for an integer setting
        assert!(imp.report.unchanged.contains(&"font_size".to_string()));
        assert!(imp
            .report
            .rejected
            .iter()
            .any(|r| r.key == "scrollback_lines"));
    }

    #[test]
    fn a_change_made_in_settings_survives_saving_an_older_file() {
        let at_export = AppSettings::default();
        let file = export(&at_export);
        // The user changes the font size in Settings after the file was written ...
        let now = AppSettings {
            font_size: 19.0,
            ..AppSettings::default()
        };
        // ... then edits a different key in the file and saves.
        let edited = file.replace("\"cursor_blink\": false", "\"cursor_blink\": true");
        assert_ne!(edited, file);
        let imp = import_since(&now, &edited, &file);
        assert_eq!(imp.settings.font_size, 19.0);
        assert!(imp.settings.cursor_blink);
        assert_eq!(imp.report.applied, vec!["cursor_blink"]);
        assert!(imp.report.unchanged.is_empty());
        // Without the baseline the stale font size would be written back.
        assert_eq!(import(&now, &edited).settings.font_size, 14.0);
    }

    #[test]
    fn baseline_keys_are_not_reported_and_a_new_baseline_follows_the_import() {
        let cur = AppSettings::default();
        let base = export(&cur);
        let edited = base.replace("\"font_size\": 14.0", "\"font_size\": 30");
        let imp = import_since(&cur, &edited, &base);
        assert_eq!(imp.report.applied, vec!["font_size"]);
        // Saving the same text again changes nothing: it is the baseline now.
        let again = import_since(&imp.settings, &edited, &edited);
        assert!(again.report.applied.is_empty() && again.report.unchanged.is_empty());
        // An unreadable baseline means every key counts.
        assert_eq!(
            import_since(&cur, &edited, "garbage").report.applied.len(),
            1
        );
    }

    #[test]
    fn a_bad_value_is_reported_once_not_on_every_save() {
        let cur = AppSettings::default();
        let bad = export(&cur).replace("\"font_size\": 14.0", "\"font_size\": \"x\"");
        let first = import_since(&cur, &bad, &export(&cur));
        assert_eq!(first.report.rejected.len(), 1);
        let second = import_since(&cur, &bad, &bad);
        assert!(second.report.rejected.is_empty());
    }

    #[test]
    fn huge_lists_and_maps_are_refused() {
        let cur = AppSettings::default();
        let map: serde_json::Map<String, Value> = (0..=MAX_ENTRIES)
            .map(|i| (format!("a{i}"), json!("ctrl-x")))
            .collect();
        let text = serde_json::to_string(&json!({ "keybindings": map })).unwrap();
        let imp = import(&cur, &text);
        assert_eq!(imp.settings, cur);
        assert!(imp.report.rejected[0].reason.contains("entries"));
    }

    #[test]
    fn reject_applied_restores_the_current_value() {
        let cur = AppSettings::default();
        let mut imp = import(&cur, r#"{"theme_id": "nope", "font_size": 20}"#);
        imp.reject_applied(&cur, "theme_id", "no such theme");
        assert_eq!(imp.settings.theme_id, cur.theme_id);
        assert_eq!(imp.settings.font_size, 20.0);
        assert_eq!(imp.report.applied, vec!["font_size"]);
        assert_eq!(imp.report.rejected[0].reason, "no such theme");
        let mut target = AppSettings::default();
        imp.apply_to(&mut target);
        assert_eq!(target.theme_id, cur.theme_id);
    }
}
