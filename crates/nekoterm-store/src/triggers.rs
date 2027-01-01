//! Keyword highlight and trigger rules (`ui.triggers`), UI-free and ReDoS-bounded.
//!
//! Rules are stored under `ui.triggers` in `AppSettings::extra`. Regexes are compiled with Rust's
//! linear-time `regex` engine and strict size/DFA limits (`64 KiB` each), and matches per line are
//! capped. Triggers support visual highlighting, notifications, and bell alerts—never automatic
//! command execution.

use std::borrow::Cow;
use std::collections::HashSet;

use regex::{Regex, RegexBuilder, RegexSet, RegexSetBuilder};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::theme::Color;
use crate::util::is_unsafe_id_char;

/// Settings key in `AppSettings::extra`.
pub const SETTING_KEY: &str = "ui.triggers";

/// Maximum number of stored trigger rules.
pub const MAX_RULES: usize = 64;
/// Maximum characters allowed in a trigger pattern.
pub const MAX_PATTERN_CHARS: usize = 256;
/// Maximum characters allowed in a trigger name.
pub const MAX_NAME_CHARS: usize = 64;
/// Maximum highlight matches collected per line.
pub const MAX_MATCHES_PER_LINE: usize = 32;
/// Linear-time regex compiled NFA/DFA size limits (64 KiB each).
pub const REGEX_SIZE_LIMIT: usize = 64 * 1024;
pub const REGEX_DFA_SIZE_LIMIT: usize = 64 * 1024;
/// Combined NFA/DFA size limits for the prefilter `RegexSet` across all enabled rules.
/// Exceeding these cleanly falls back to per-rule matching.
const REGEX_SET_SIZE_LIMIT: usize = 512 * 1024;
const REGEX_SET_DFA_SIZE_LIMIT: usize = 512 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerRule {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub pattern: String,
    pub is_regex: bool,
    pub case_sensitive: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub highlight_fg: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub highlight_bg: Option<String>,
    #[serde(default)]
    pub notify: bool,
    #[serde(default)]
    pub bell: bool,
}

/// A fresh rule id (`t-<12 hex>`).
pub fn new_rule_id() -> String {
    let u = crate::util::new_id().replace('-', "");
    format!("t-{}", &u[..12.min(u.len())])
}

/// Whether `id` is a safe trigger rule id.
pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 40
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}

/// Parse an exact `#rrggbb` hex color string.
pub fn parse_color(s: &str) -> Option<Color> {
    let d = s.strip_prefix('#')?;
    if d.len() != 6 || !d.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    Color::parse(s).ok()
}

fn clean_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > MAX_NAME_CHARS
        || trimmed.chars().any(is_unsafe_id_char)
    {
        return None;
    }
    Some(trimmed.to_string())
}

fn effective_pattern(pattern: &str, is_regex: bool) -> Cow<'_, str> {
    if is_regex {
        Cow::Borrowed(pattern)
    } else {
        Cow::Owned(regex::escape(pattern))
    }
}

/// Build an optional `RegexSet` prefilter from `(effective_pattern, case_sensitive)` entries.
/// Preserves exact per-rule case sensitivity and returns `None` on empty input or if the
/// combined automaton exceeds size bounds (falling back to per-rule matching).
fn build_regex_set(patterns: &[(String, bool)]) -> Option<RegexSet> {
    if patterns.is_empty() {
        return None;
    }
    let all_cs = patterns.iter().all(|(_, cs)| *cs);
    let all_ci = patterns.iter().all(|(_, cs)| !*cs);
    if all_cs || all_ci {
        return RegexSetBuilder::new(patterns.iter().map(|(p, _)| p.as_str()))
            .size_limit(REGEX_SET_SIZE_LIMIT)
            .dfa_size_limit(REGEX_SET_DFA_SIZE_LIMIT)
            .case_insensitive(all_ci)
            .build()
            .ok();
    }
    let wrapped: Vec<Cow<'_, str>> = patterns
        .iter()
        .map(|(p, cs)| {
            if *cs {
                Cow::Borrowed(p.as_str())
            } else {
                Cow::Owned(format!("(?i){p}"))
            }
        })
        .collect();
    RegexSetBuilder::new(wrapped.iter().map(Cow::as_ref))
        .size_limit(REGEX_SET_SIZE_LIMIT)
        .dfa_size_limit(REGEX_SET_DFA_SIZE_LIMIT)
        .case_insensitive(false)
        .build()
        .ok()
}

/// Validate and compile a pattern using `regex::RegexBuilder` with strict NFA/DFA size bounds.
pub fn compile_pattern(
    pattern: &str,
    is_regex: bool,
    case_sensitive: bool,
) -> Result<Regex, String> {
    if pattern.is_empty() {
        return Err("Pattern must not be empty.".into());
    }
    if pattern.chars().count() > MAX_PATTERN_CHARS {
        return Err(format!(
            "Pattern must be at most {MAX_PATTERN_CHARS} characters."
        ));
    }
    if pattern
        .chars()
        .any(|c| matches!(c, '\n' | '\r' | '\0') || (c.is_control() && c != '\t'))
    {
        return Err("Pattern must not contain control characters or line breaks.".into());
    }
    let effective = effective_pattern(pattern, is_regex);
    RegexBuilder::new(&effective)
        .size_limit(REGEX_SIZE_LIMIT)
        .dfa_size_limit(REGEX_DFA_SIZE_LIMIT)
        .case_insensitive(!case_sensitive)
        .build()
        .map_err(|e| format!("Invalid pattern: {e}"))
}

/// Validate a rule's fields for UI/store feedback.
pub fn validate_rule(rule: &TriggerRule) -> Result<(), String> {
    if !valid_id(&rule.id) {
        return Err("Invalid trigger id.".into());
    }
    if clean_name(&rule.name).is_none() {
        return Err(format!(
            "Name must be 1..={MAX_NAME_CHARS} characters with no control characters."
        ));
    }
    compile_pattern(&rule.pattern, rule.is_regex, rule.case_sensitive)?;
    if let Some(fg) = &rule.highlight_fg {
        if parse_color(fg.trim()).is_none() {
            return Err("Foreground colour must be #rrggbb.".into());
        }
    }
    if let Some(bg) = &rule.highlight_bg {
        if parse_color(bg.trim()).is_none() {
            return Err("Background colour must be #rrggbb.".into());
        }
    }
    Ok(())
}

fn read_entry(v: &Value) -> Option<TriggerRule> {
    let mut rule: TriggerRule = serde_json::from_value(v.clone()).ok()?;
    if !valid_id(&rule.id) {
        return None;
    }
    rule.name = clean_name(&rule.name)?;
    compile_pattern(&rule.pattern, rule.is_regex, rule.case_sensitive).ok()?;
    rule.highlight_fg = match rule.highlight_fg {
        Some(ref s) if !s.trim().is_empty() => {
            let c = parse_color(s.trim())?;
            Some(c.to_hex())
        }
        _ => None,
    };
    rule.highlight_bg = match rule.highlight_bg {
        Some(ref s) if !s.trim().is_empty() => {
            let c = parse_color(s.trim())?;
            Some(c.to_hex())
        }
        _ => None,
    };
    Some(rule)
}

/// Load bounded, validated trigger rules from `ui.triggers` JSON.
pub fn load_rules(stored: Option<&Value>) -> Vec<TriggerRule> {
    let Some(list) = stored.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for item in list {
        if out.len() >= MAX_RULES {
            break;
        }
        let Some(rule) = read_entry(item) else {
            continue;
        };
        if seen.insert(rule.id.clone()) {
            out.push(rule);
        }
    }
    out
}

/// Serialize trigger rules for storage in `AppSettings::extra`.
pub fn to_setting(rules: &[TriggerRule]) -> Value {
    let capped: Vec<&TriggerRule> = rules.iter().take(MAX_RULES).collect();
    serde_json::to_value(capped).unwrap_or_else(|_| Value::Array(Vec::new()))
}

/// Shape check used by `settings_registry::SettingInfo::check_value`.
pub fn list_shape_ok(v: &Value) -> bool {
    v.as_array()
        .is_some_and(|a| a.len() <= MAX_RULES && a.iter().all(Value::is_object))
}

/// A compiled enabled trigger rule ready for linear-time line scanning.
#[derive(Clone, Debug)]
pub struct CompiledRule {
    pub id: String,
    pub name: String,
    pub regex: Regex,
    pub fg: Option<Color>,
    pub bg: Option<Color>,
    pub notify: bool,
    pub bell: bool,
}

/// Byte span to highlight on a single line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HighlightSpan {
    pub byte_start: usize,
    pub byte_end: usize,
    pub fg: Option<Color>,
    pub bg: Option<Color>,
}

/// Trigger alert fired for a line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AlertMatch {
    pub rule_id: String,
    pub rule_name: String,
    pub notify: bool,
    pub bell: bool,
}

/// Precompiled set of enabled trigger rules.
#[derive(Clone, Debug, Default)]
pub struct TriggerMatcher {
    rules: Vec<CompiledRule>,
    has_highlights: bool,
    has_alerts: bool,
    highlight_rule_indices: Vec<usize>,
    highlight_set: Option<RegexSet>,
    alert_rule_indices: Vec<usize>,
    alert_set: Option<RegexSet>,
}

impl TriggerMatcher {
    /// Compile all enabled, valid rules into a fast matcher.
    pub fn compile(rules: &[TriggerRule]) -> Self {
        let mut compiled = Vec::new();
        let mut has_highlights = false;
        let mut has_alerts = false;
        let mut highlight_rule_indices = Vec::new();
        let mut highlight_patterns: Vec<(String, bool)> = Vec::new();
        let mut alert_rule_indices = Vec::new();
        let mut alert_patterns: Vec<(String, bool)> = Vec::new();
        for r in rules.iter().take(MAX_RULES) {
            if !r.enabled {
                continue;
            }
            let Ok(regex) = compile_pattern(&r.pattern, r.is_regex, r.case_sensitive) else {
                continue;
            };
            let fg = r.highlight_fg.as_deref().and_then(parse_color);
            let bg = r.highlight_bg.as_deref().and_then(parse_color);
            let is_hl = fg.is_some() || bg.is_some();
            let is_alert = r.notify || r.bell;
            if !is_hl && !is_alert {
                continue;
            }
            let rule_idx = compiled.len();
            let eff = effective_pattern(&r.pattern, r.is_regex);
            if is_hl {
                has_highlights = true;
                highlight_rule_indices.push(rule_idx);
                highlight_patterns.push((eff.as_ref().to_string(), r.case_sensitive));
            }
            if is_alert {
                has_alerts = true;
                alert_rule_indices.push(rule_idx);
                alert_patterns.push((eff.into_owned(), r.case_sensitive));
            }
            compiled.push(CompiledRule {
                id: r.id.clone(),
                name: r.name.clone(),
                regex,
                fg,
                bg,
                notify: r.notify,
                bell: r.bell,
            });
        }
        let highlight_set = build_regex_set(&highlight_patterns);
        let alert_set = build_regex_set(&alert_patterns);
        TriggerMatcher {
            rules: compiled,
            has_highlights,
            has_alerts,
            highlight_rule_indices,
            highlight_set,
            alert_rule_indices,
            alert_set,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    pub fn has_highlights(&self) -> bool {
        self.has_highlights
    }

    pub fn has_alerts(&self) -> bool {
        self.has_alerts
    }

    /// Collect bounded highlight byte spans for a single line.
    pub fn highlight_spans(&self, line: &str) -> Vec<HighlightSpan> {
        if !self.has_highlights || line.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        let collect_rule = |rule: &CompiledRule, out: &mut Vec<HighlightSpan>| -> bool {
            for m in rule.regex.find_iter(line) {
                if m.start() == m.end() {
                    continue;
                }
                out.push(HighlightSpan {
                    byte_start: m.start(),
                    byte_end: m.end(),
                    fg: rule.fg,
                    bg: rule.bg,
                });
                if out.len() >= MAX_MATCHES_PER_LINE {
                    return true;
                }
            }
            false
        };
        if let Some(set) = &self.highlight_set {
            let matches = set.matches(line);
            if !matches.matched_any() {
                return out;
            }
            for pat_idx in matches.iter() {
                if let Some(&rule_idx) = self.highlight_rule_indices.get(pat_idx) {
                    if let Some(rule) = self.rules.get(rule_idx) {
                        if collect_rule(rule, &mut out) {
                            return out;
                        }
                    }
                }
            }
            return out;
        }
        for &rule_idx in &self.highlight_rule_indices {
            if let Some(rule) = self.rules.get(rule_idx) {
                if collect_rule(rule, &mut out) {
                    return out;
                }
            }
        }
        out
    }

    /// Check whether any alert rule (`notify` or `bell`) matches `line` (at most once per rule).
    pub fn alert_matches(&self, line: &str) -> Vec<AlertMatch> {
        if !self.has_alerts || line.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        let check_rule = |rule: &CompiledRule, out: &mut Vec<AlertMatch>| {
            if rule.regex.find_iter(line).any(|m| m.start() < m.end()) {
                out.push(AlertMatch {
                    rule_id: rule.id.clone(),
                    rule_name: rule.name.clone(),
                    notify: rule.notify,
                    bell: rule.bell,
                });
            }
        };
        if let Some(set) = &self.alert_set {
            let matches = set.matches(line);
            if !matches.matched_any() {
                return out;
            }
            for pat_idx in matches.iter() {
                if let Some(&rule_idx) = self.alert_rule_indices.get(pat_idx) {
                    if let Some(rule) = self.rules.get(rule_idx) {
                        check_rule(rule, &mut out);
                    }
                }
            }
            return out;
        }
        for &rule_idx in &self.alert_rule_indices {
            if let Some(rule) = self.rules.get(rule_idx) {
                check_rule(rule, &mut out);
            }
        }
        out
    }

    #[cfg(test)]
    fn without_sets(&self) -> Self {
        let mut clone = self.clone();
        clone.highlight_set = None;
        clone.alert_set = None;
        clone
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_rule(id: &str, pattern: &str) -> TriggerRule {
        TriggerRule {
            id: id.into(),
            name: "Errors".into(),
            enabled: true,
            pattern: pattern.into(),
            is_regex: false,
            case_sensitive: false,
            highlight_fg: Some("#ff4444".into()),
            highlight_bg: Some("#331111".into()),
            notify: true,
            bell: false,
        }
    }

    #[test]
    fn literal_and_regex_case_sensitivity_and_spans() {
        let mut r1 = sample_rule("t-1", "error");
        r1.case_sensitive = false;
        let mut r2 = sample_rule("t-2", r"\bWARN\d+\b");
        r2.is_regex = true;
        r2.case_sensitive = true;
        r2.highlight_fg = Some("#ffaa00".into());
        r2.highlight_bg = None;
        r2.notify = false;
        r2.bell = true;

        let matcher = TriggerMatcher::compile(&[r1, r2]);
        assert!(matcher.has_highlights());
        assert!(matcher.has_alerts());

        let spans = matcher.highlight_spans("ERROR: WARN42 and warn99");
        assert_eq!(spans.len(), 2);
        assert_eq!((spans[0].byte_start, spans[0].byte_end), (0, 5));
        assert_eq!(spans[0].fg, Some(Color::new(0xff, 0x44, 0x44)));
        assert_eq!((spans[1].byte_start, spans[1].byte_end), (7, 13));
        assert_eq!(spans[1].fg, Some(Color::new(0xff, 0xaa, 0x00)));
        assert_eq!(spans[1].bg, None);

        let alerts = matcher.alert_matches("ERROR: WARN42");
        assert_eq!(alerts.len(), 2);
        assert!(alerts[0].notify && !alerts[0].bell);
        assert!(!alerts[1].notify && alerts[1].bell);
    }

    #[test]
    fn redos_size_limit_rejects_oversized_patterns() {
        // Huge repetition quantifier exceeds the 64 KiB compiled regex size limit.
        let huge = "a{1000}{1000}";
        let err = compile_pattern(huge, true, true).unwrap_err();
        assert!(err.contains("Invalid pattern"), "{err}");

        // Overlong pattern > 256 chars is rejected before compiling.
        let long = "a".repeat(MAX_PATTERN_CHARS + 1);
        assert!(compile_pattern(&long, false, true).is_err());

        // Control chars rejected.
        assert!(compile_pattern("foo\nbar", false, true).is_err());
    }

    #[test]
    fn match_count_per_line_is_capped_and_empty_matches_skipped() {
        let mut r = sample_rule("t-cap", "a*");
        r.is_regex = true;
        let m = TriggerMatcher::compile(&[r]);
        let line = "a".repeat(100);
        // "a*" matches the full 100-byte run once (non-empty); literal "x" repeated 100 times caps at 32.
        assert_eq!(m.highlight_spans(&line).len(), 1);

        let r_many = sample_rule("t-many", "x");
        let m_many = TriggerMatcher::compile(&[r_many]);
        let line_x = "x".repeat(100);
        assert_eq!(m_many.highlight_spans(&line_x).len(), MAX_MATCHES_PER_LINE);
    }

    #[test]
    fn serde_round_trip_and_bounds_enforced() {
        let rules = vec![
            sample_rule("t-a", "panic"),
            TriggerRule {
                id: "t-b".into(),
                name: "Timeout".into(),
                enabled: false,
                pattern: "timed out".into(),
                is_regex: false,
                case_sensitive: true,
                highlight_fg: None,
                highlight_bg: Some("#442200".into()),
                notify: false,
                bell: true,
            },
        ];
        let val = to_setting(&rules);
        assert!(list_shape_ok(&val));
        assert_eq!(load_rules(Some(&val)), rules);

        // Disabled rules are not compiled into matcher.
        let matcher = TriggerMatcher::compile(&rules);
        assert_eq!(matcher.highlight_spans("timed out").len(), 0);
        assert_eq!(matcher.highlight_spans("PANIC").len(), 1);

        // More than MAX_RULES are capped on load and rejected by shape check.
        let many: Vec<Value> = (0..80)
            .map(|i| json!(sample_rule(&format!("t-{i}"), "err")))
            .collect();
        let arr = Value::Array(many);
        assert!(!list_shape_ok(&arr));
        assert_eq!(load_rules(Some(&arr)).len(), MAX_RULES);
    }

    #[test]
    fn nullable_regex_still_alerts_on_non_empty_later_match() {
        let mut r = sample_rule("t-null", "^|FATAL");
        r.is_regex = true;
        let matcher = TriggerMatcher::compile(&[r]);
        // At index 0, `^` matches an empty span, while `FATAL` matches later on the line.
        let alerts = matcher.alert_matches("prefix FATAL suffix");
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].rule_id, "t-null");
        // Line without FATAL only has the empty `^` match and must NOT alert.
        assert!(matcher.alert_matches("prefix ok suffix").is_empty());
    }

    #[test]
    fn regex_set_matches_per_rule_fallback_exactly() {
        let mut r_ci_lit = sample_rule("t-ci-lit", "error");
        r_ci_lit.case_sensitive = false;
        r_ci_lit.is_regex = false;
        r_ci_lit.highlight_fg = Some("#ff0000".into());
        r_ci_lit.highlight_bg = None;
        r_ci_lit.notify = true;
        r_ci_lit.bell = false;

        let mut r_cs_re = sample_rule("t-cs-re", r"\bWARN\d+\b");
        r_cs_re.case_sensitive = true;
        r_cs_re.is_regex = true;
        r_cs_re.highlight_fg = Some("#ffaa00".into());
        r_cs_re.highlight_bg = Some("#221100".into());
        r_cs_re.notify = false;
        r_cs_re.bell = true;

        let mut r_ci_re_alt = sample_rule("t-ci-alt", "foo|bar");
        r_ci_re_alt.case_sensitive = false;
        r_ci_re_alt.is_regex = true;
        r_ci_re_alt.highlight_fg = Some("#00ff00".into());
        r_ci_re_alt.highlight_bg = None;
        r_ci_re_alt.notify = true;
        r_ci_re_alt.bell = true;

        let mut r_inline_override = sample_rule("t-override", "(?-i)Exact");
        r_inline_override.case_sensitive = false;
        r_inline_override.is_regex = true;
        r_inline_override.highlight_fg = Some("#00aaff".into());
        r_inline_override.highlight_bg = None;
        r_inline_override.notify = false;
        r_inline_override.bell = false;

        let mut r_nullable = sample_rule("t-null", "^|BOOM");
        r_nullable.case_sensitive = true;
        r_nullable.is_regex = true;
        r_nullable.highlight_fg = Some("#ff00ff".into());
        r_nullable.highlight_bg = None;
        r_nullable.notify = true;
        r_nullable.bell = false;

        let mut r_alert_only = sample_rule("t-alert-only", "ALERT");
        r_alert_only.case_sensitive = true;
        r_alert_only.is_regex = false;
        r_alert_only.highlight_fg = None;
        r_alert_only.highlight_bg = None;
        r_alert_only.notify = true;
        r_alert_only.bell = false;

        let mut r_many = sample_rule("t-many", "z");
        r_many.case_sensitive = false;
        r_many.is_regex = false;
        r_many.highlight_fg = Some("#aaaaaa".into());
        r_many.highlight_bg = None;
        r_many.notify = false;
        r_many.bell = false;

        let matcher = TriggerMatcher::compile(&[
            r_ci_lit,
            r_cs_re,
            r_ci_re_alt,
            r_inline_override,
            r_nullable,
            r_alert_only,
            r_many,
        ]);
        assert!(matcher.highlight_set.is_some());
        assert!(matcher.alert_set.is_some());
        let fallback = matcher.without_sets();

        let many_z = format!("ERROR WARN12 BAR Exact BOOM ALERT {}", "z".repeat(80));
        let lines = [
            "",
            "completely clean line with no matches",
            "ERROR: warn12 WARN42 foo BAR exact Exact BOOM",
            "alert ALERT boom",
            "日本語 ERROR BAR",
            many_z.as_str(),
        ];
        for line in lines {
            assert_eq!(
                matcher.highlight_spans(line),
                fallback.highlight_spans(line),
                "highlight mismatch on {line:?}"
            );
            assert_eq!(
                matcher.alert_matches(line),
                fallback.alert_matches(line),
                "alert mismatch on {line:?}"
            );
        }
        assert_eq!(matcher.highlight_spans(&many_z).len(), MAX_MATCHES_PER_LINE);
    }

    #[test]
    fn regex_set_handles_extended_comment_patterns_safely() {
        let mut r_comment = sample_rule("t-x", "(?x)needle # ) trailing comment");
        r_comment.is_regex = true;
        r_comment.case_sensitive = false;

        let mut r_alt = sample_rule("t-alt", "foo|bar");
        r_alt.is_regex = true;
        r_alt.case_sensitive = false;

        let mut r_empty_branch = sample_rule("t-tail", "|tail");
        r_empty_branch.is_regex = true;
        r_empty_branch.case_sensitive = false;

        let mut r_override = sample_rule("t-override", "(?-i)Exact");
        r_override.is_regex = true;
        r_override.case_sensitive = false;

        let mut r_cs = sample_rule("t-cs", "OTHER");
        r_cs.is_regex = false;
        r_cs.case_sensitive = true;

        let matcher =
            TriggerMatcher::compile(&[r_comment, r_alt, r_empty_branch, r_override, r_cs]);
        assert!(
            matcher.highlight_set.is_some(),
            "RegexSet must stay enabled with (?x) comments and mixed case sensitivity"
        );
        assert!(
            matcher.alert_set.is_some(),
            "alert RegexSet must stay enabled with (?x) comments and mixed case sensitivity"
        );
        let fallback = matcher.without_sets();
        for line in [
            "NEEDLE",
            "OTHER",
            "other",
            "FOO",
            "BAR",
            "TAIL",
            "exact",
            "Exact",
            "NEEDLE BAR TAIL Exact OTHER",
            "nothing",
        ] {
            assert_eq!(
                matcher.highlight_spans(line),
                fallback.highlight_spans(line),
                "mismatch on {line:?}"
            );
            assert_eq!(
                matcher.alert_matches(line),
                fallback.alert_matches(line),
                "alert mismatch on {line:?}"
            );
        }
    }
}
