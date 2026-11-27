//! The settings registry: one static table that describes every setting (key, type, default,
//! scope, page, label, help). Data and accessors only, no UI, so the settings window, a JSON view
//! and import/export can all read the same description (`docs/ui-design.md`, "Settings registry").
//!
//! `AppSettings` stays the storage format: the registry describes it, it does not replace it.
//! The tests at the bottom fail when a field is added to `AppSettings` (or a key is renamed)
//! without a matching entry here. To add a setting, see the "Settings registry" section of
//! `docs/ui-design.md`.

use serde_json::{json, Value};

use crate::settings::DEFAULT_AUTO_LOCK_MINUTES;
use crate::stream_model::DEFAULT_LOG_PATTERN;
use crate::theme::DEFAULT_DARK_ID;

/// The settings page a setting shows on today (the sections of the Settings window).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    General,
    Terminal,
    Logging,
    Themes,
    Keybindings,
    Secrets,
}

/// Where a value can be set. Only `Global` has a UI today; `Connection` marks the settings that a
/// bookmark's `TerminalOverrides` can already override. `Profile` arrives with named profiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Global,
    Profile,
    Connection,
}

/// One allowed value of a [`Kind::Choice`]: the stored text and its label in the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Choice {
    pub value: &'static str,
    pub label: &'static str,
}

/// The type of a value, with its limits.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    Bool,
    /// Whole number, both ends allowed.
    Int {
        min: i64,
        max: i64,
    },
    Float {
        min: f64,
        max: f64,
    },
    Text,
    /// One of a fixed list of stored strings.
    Choice(&'static [Choice]),
    /// A JSON array of strings.
    TextList,
    /// Object of strings to strings (action name to key chord).
    ChordMap,
}

/// The default, in a form a `static` can hold. `Null` means "unset" (an optional value) and also
/// "absent" for settings that have no stored default.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DefaultValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(&'static str),
    EmptyList,
    EmptyMap,
}

impl DefaultValue {
    pub fn to_json(self) -> Value {
        match self {
            DefaultValue::Null => Value::Null,
            DefaultValue::Bool(b) => json!(b),
            DefaultValue::Int(i) => json!(i),
            DefaultValue::Float(f) => json!(f),
            DefaultValue::Text(t) => json!(t),
            DefaultValue::EmptyList => json!([]),
            DefaultValue::EmptyMap => json!({}),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SettingInfo {
    /// Stable id, also what the UI and a JSON view call the setting: the stored row key, or
    /// `row.field` for one field of a grouped value (`session_log.mode`).
    pub key: &'static str,
    /// The row in the `settings` table (the top-level key of the stored JSON).
    pub row: &'static str,
    /// The field inside that row's JSON object, when the row holds a group of settings.
    pub field: Option<&'static str>,
    pub kind: Kind,
    pub default: DefaultValue,
    /// Scopes the value can be set at; always includes `Global`.
    pub scopes: &'static [Scope],
    /// Exported and imported with the rest of the portable settings (`PORTABLE_SETTINGS`).
    pub portable: bool,
    /// Related to saved passwords or typed input: never log or show the value casually, and treat
    /// an imported value with suspicion.
    pub secret_adjacent: bool,
    /// The page it is on in today's settings window; `None` when it has no control (window state,
    /// internal records).
    pub page: Option<Page>,
    pub title: &'static str,
    pub description: &'static str,
}

impl SettingInfo {
    /// Whether `value` has the right type and is inside the limits. `null` is accepted for a
    /// setting whose default is `null` (unset). The limits are the ones `AppSettings::validate`
    /// enforces.
    pub fn check_value(&self, value: &Value) -> bool {
        if value.is_null() {
            return self.default == DefaultValue::Null;
        }
        match self.kind {
            Kind::Bool => value.is_boolean(),
            Kind::Int { min, max } => value.as_i64().is_some_and(|i| (min..=max).contains(&i)),
            Kind::Float { min, max } => value.as_f64().is_some_and(|f| (min..=max).contains(&f)),
            Kind::Text => value.is_string(),
            Kind::Choice(choices) => value
                .as_str()
                .is_some_and(|s| choices.iter().any(|c| c.value == s)),
            Kind::TextList => value
                .as_array()
                .is_some_and(|a| a.iter().all(Value::is_string)),
            Kind::ChordMap => value
                .as_object()
                .is_some_and(|o| o.values().all(Value::is_string)),
        }
    }
}

/// Every setting, in the order the settings window shows them.
pub fn all() -> &'static [SettingInfo] {
    REGISTRY
}

/// The setting with this stable key (see [`SettingInfo::key`]).
pub fn find(key: &str) -> Option<&'static SettingInfo> {
    REGISTRY.iter().find(|s| s.key == key)
}

/// The settings stored in one row of the `settings` table (several for a grouped row).
pub fn for_row(row: &str) -> impl Iterator<Item = &'static SettingInfo> + '_ {
    REGISTRY.iter().filter(move |s| s.row == row)
}

const GLOBAL: &[Scope] = &[Scope::Global];
const GLOBAL_CONNECTION: &[Scope] = &[Scope::Global, Scope::Connection];

const CURSOR_STYLES: &[Choice] = &[
    Choice {
        value: "block",
        label: "Block",
    },
    Choice {
        value: "beam",
        label: "Beam",
    },
    Choice {
        value: "underline",
        label: "Underline",
    },
];

const SECRET_BACKENDS: &[Choice] = &[
    Choice {
        value: "auto",
        label: "Automatic",
    },
    Choice {
        value: "keychain",
        label: "System keychain",
    },
    Choice {
        value: "vault",
        label: "Encrypted vault",
    },
];

const RESOLVED_BACKENDS: &[Choice] = &[
    Choice {
        value: "keychain",
        label: "System keychain",
    },
    Choice {
        value: "vault",
        label: "Encrypted vault",
    },
];

const LOG_MODES: &[Choice] = &[
    Choice {
        value: "off",
        label: "Off",
    },
    Choice {
        value: "text",
        label: "Text",
    },
    Choice {
        value: "raw",
        label: "Raw",
    },
];

const BACKDROPS: &[Choice] = &[
    Choice {
        value: "none",
        label: "None",
    },
    Choice {
        value: "mica",
        label: "Mica",
    },
    Choice {
        value: "mica_alt",
        label: "Mica Alt",
    },
    Choice {
        value: "acrylic",
        label: "Acrylic",
    },
];

/// A top-level setting.
const fn row(
    key: &'static str,
    kind: Kind,
    default: DefaultValue,
    page: Option<Page>,
    title: &'static str,
    description: &'static str,
) -> SettingInfo {
    SettingInfo {
        key,
        row: key,
        field: None,
        kind,
        default,
        scopes: GLOBAL,
        portable: false,
        secret_adjacent: false,
        page,
        title,
        description,
    }
}

/// One field of a grouped row (`session_log`).
const fn field(
    row: &'static str,
    key: &'static str,
    field: &'static str,
    kind: Kind,
    default: DefaultValue,
    title: &'static str,
    description: &'static str,
) -> SettingInfo {
    SettingInfo {
        key,
        row,
        field: Some(field),
        kind,
        default,
        scopes: GLOBAL,
        portable: false,
        secret_adjacent: false,
        page: Some(Page::Logging),
        title,
        description,
    }
}

impl SettingInfo {
    const fn portable(mut self) -> Self {
        self.portable = true;
        self
    }
    const fn secret(mut self) -> Self {
        self.secret_adjacent = true;
        self
    }
    const fn connection(mut self) -> Self {
        self.scopes = GLOBAL_CONNECTION;
        self
    }
}

static REGISTRY: &[SettingInfo] = &[
    // General page
    row(
        "confirm_on_close",
        Kind::Bool,
        DefaultValue::Bool(true),
        Some(Page::General),
        "Ask before closing a window with open sessions",
        "",
    )
    .portable(),
    row(
        "history_enabled",
        Kind::Bool,
        DefaultValue::Bool(true),
        Some(Page::General),
        "Remember connections and quick-connect entries",
        "",
    )
    .portable(),
    row(
        "history_max_connections",
        Kind::Int {
            min: 0,
            max: 100_000,
        },
        DefaultValue::Int(100),
        Some(Page::General),
        "Connections kept",
        "",
    )
    .portable(),
    row(
        "history_max_quick_connect",
        Kind::Int {
            min: 0,
            max: 100_000,
        },
        DefaultValue::Int(50),
        Some(Page::General),
        "Quick-connect entries kept",
        "",
    )
    .portable(),
    // Terminal page
    row(
        "font_family",
        Kind::Text,
        DefaultValue::Text("monospace"),
        Some(Page::Terminal),
        "Font family",
        "installed fonts; monospace-looking names first",
    )
    .portable()
    .connection(),
    row(
        "font_size",
        Kind::Float {
            min: 1.0,
            max: 200.0,
        },
        DefaultValue::Float(14.0),
        Some(Page::Terminal),
        "Font size",
        "",
    )
    .portable()
    .connection(),
    row(
        "theme_id",
        Kind::Text,
        DefaultValue::Text(DEFAULT_DARK_ID),
        Some(Page::Terminal),
        "Theme",
        "previewed on the active terminal until you press Apply",
    )
    .portable()
    .connection(),
    row(
        "ui.window_backdrop",
        Kind::Choice(BACKDROPS),
        DefaultValue::Null,
        Some(Page::Terminal),
        "Window backdrop",
        "a system material behind a slightly see-through terminal background; absent means None",
    ),
    row(
        "cursor_style",
        Kind::Choice(CURSOR_STYLES),
        DefaultValue::Text("block"),
        Some(Page::Terminal),
        "Cursor",
        "",
    )
    .portable(),
    row(
        "cursor_blink",
        Kind::Bool,
        DefaultValue::Bool(false),
        Some(Page::Terminal),
        "Blinking cursor",
        "",
    )
    .portable(),
    row(
        "scrollback_lines",
        Kind::Int {
            min: 0,
            max: 10_000_000,
        },
        DefaultValue::Int(10_000),
        Some(Page::Terminal),
        "Scrollback lines",
        "the window accepts 0 to 1,000,000",
    )
    .portable(),
    row(
        "copy_on_select",
        Kind::Bool,
        DefaultValue::Bool(false),
        Some(Page::Terminal),
        "Copy selection to the clipboard automatically",
        "",
    )
    .portable(),
    row(
        "default_shell",
        Kind::Text,
        DefaultValue::Null,
        Some(Page::Terminal),
        "Shell",
        "empty uses the system default; this machine only",
    ),
    row(
        "default_shell_args",
        Kind::TextList,
        DefaultValue::EmptyList,
        Some(Page::Terminal),
        "Shell arguments",
        "this machine only",
    ),
    // Logging page: one stored row, `session_log`, holding these fields
    field(
        "session_log",
        "session_log.mode",
        "mode",
        Kind::Choice(LOG_MODES),
        DefaultValue::Text("off"),
        "New sessions",
        "A bookmark can override this",
    ),
    field(
        "session_log",
        "session_log.timestamps",
        "timestamps",
        Kind::Bool,
        DefaultValue::Bool(false),
        "Time stamps",
        "Text logs: start each line with the time it arrived (UTC)",
    ),
    field(
        "session_log",
        "session_log.directory",
        "directory",
        Kind::Text,
        DefaultValue::Text(""),
        "Folder",
        "empty uses the default NekoTerm folder",
    ),
    field(
        "session_log",
        "session_log.pattern",
        "pattern",
        Kind::Text,
        DefaultValue::Text(DEFAULT_LOG_PATTERN),
        "File name",
        "{date} {time} {host} {title} {kind}",
    ),
    field(
        "session_log",
        "session_log.rotate_mib",
        "rotate_mib",
        Kind::Int {
            min: 0,
            max: 100_000,
        },
        DefaultValue::Int(10),
        "Rotate at (MiB)",
        "0 = never",
    ),
    field(
        "session_log",
        "session_log.keep",
        "keep",
        Kind::Int { min: 0, max: 1000 },
        DefaultValue::Int(5),
        "Rotated files kept",
        "At least 1 while rotation is on",
    ),
    field(
        "session_log",
        "session_log.log_input",
        "log_input",
        Kind::Bool,
        DefaultValue::Bool(false),
        "Log what I type",
        "Also write my keystrokes to the log",
    )
    .secret(),
    // Keybindings page
    row(
        "keybindings",
        Kind::ChordMap,
        DefaultValue::EmptyMap,
        Some(Page::Keybindings),
        "Keybindings",
        "action name to key chord; only changes from the built-in keys are stored",
    )
    .portable(),
    // Secrets page
    row(
        "secret_backend",
        Kind::Choice(SECRET_BACKENDS),
        DefaultValue::Text("auto"),
        Some(Page::Secrets),
        "Storage",
        "Automatic prefers the system keychain and falls back to the vault",
    )
    .secret(),
    row(
        "auto_lock_minutes",
        Kind::Int {
            min: 0,
            max: 100_000,
        },
        DefaultValue::Int(DEFAULT_AUTO_LOCK_MINUTES as i64),
        Some(Page::Secrets),
        "Auto-lock the vault after",
        "minutes idle; 0 = never",
    )
    .secret(),
    // No control: decisions and window state
    row(
        "secret_backend_resolved",
        Kind::Choice(RESOLVED_BACKENDS),
        DefaultValue::Null,
        None,
        "Resolved secret storage",
        "the backend Automatic settled on, decided once per machine",
    )
    .secret(),
    row(
        "ui.sidebar_width",
        Kind::Float {
            min: 0.0,
            max: 100_000.0,
        },
        DefaultValue::Null,
        None,
        "Sidebar width",
        "window state; the view clamps it. Absent means 260",
    ),
    row(
        "ui.sidebar_visible",
        Kind::Bool,
        DefaultValue::Null,
        None,
        "Sidebar visible",
        "window state. Absent means visible",
    ),
    row(
        "ui.expanded_groups",
        Kind::TextList,
        DefaultValue::Null,
        None,
        "Expanded sidebar groups",
        "window state: keys of the groups shown open",
    ),
    row(
        "ui.confirmed_bindings",
        Kind::TextList,
        DefaultValue::Null,
        None,
        "Confirmed keyboard shortcuts",
        "keyed records of imported shortcuts the user allowed to open a bookmark",
    )
    .secret(),
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{AppSettings, CursorStyle, SecretBackendChoice, PORTABLE_SETTINGS};
    use crate::stream_model::{LogKind, LogSettings};
    use std::collections::BTreeSet;

    fn defaults_map() -> serde_json::Map<String, Value> {
        match serde_json::to_value(AppSettings::default()).unwrap() {
            Value::Object(m) => m,
            _ => panic!("settings serialise to an object"),
        }
    }

    /// Rows `AppSettings` has a typed field for; the others live in `extra` (`ui.*`).
    fn is_typed_row(info: &SettingInfo) -> bool {
        !info.row.starts_with("ui.")
    }

    #[test]
    fn keys_are_unique_and_match_their_row() {
        let mut seen = BTreeSet::new();
        for s in all() {
            assert!(seen.insert(s.key), "duplicate key {}", s.key);
            let expect = match s.field {
                Some(f) => format!("{}.{f}", s.row),
                None => s.row.to_string(),
            };
            assert_eq!(s.key, expect, "key must be row[.field]");
            assert!(s.scopes.contains(&Scope::Global), "{} has no Global", s.key);
            assert!(!s.title.is_empty(), "{} has no title", s.key);
        }
    }

    /// Catches a new `AppSettings` field with no entry (and an entry for a field that no longer
    /// exists): the serialised defaults list every stored field.
    #[test]
    fn every_app_settings_field_has_exactly_one_entry() {
        let fields: BTreeSet<String> = defaults_map().keys().cloned().collect();
        let registered: BTreeSet<String> = all()
            .iter()
            .filter(|s| is_typed_row(s))
            .map(|s| s.row.to_string())
            .collect();
        assert_eq!(
            fields, registered,
            "AppSettings fields and registry rows differ; add or remove a registry entry"
        );
        // A plain row has one entry; a grouped row has one per field and no plain entry.
        for row in &registered {
            let entries: Vec<_> = for_row(row).collect();
            if entries.iter().any(|e| e.field.is_some()) {
                assert!(
                    entries.iter().all(|e| e.field.is_some()),
                    "{row} mixes forms"
                );
            } else {
                assert_eq!(entries.len(), 1, "{row} has more than one entry");
            }
        }
    }

    #[test]
    fn session_log_fields_are_all_registered() {
        let fields: BTreeSet<String> = match serde_json::to_value(LogSettings::default()).unwrap() {
            Value::Object(m) => m.keys().cloned().collect(),
            _ => panic!("object"),
        };
        let registered: BTreeSet<String> = for_row("session_log")
            .filter_map(|s| s.field.map(str::to_string))
            .collect();
        assert_eq!(fields, registered, "LogSettings fields and registry differ");
    }

    #[test]
    fn defaults_equal_app_settings_default() {
        let d = defaults_map();
        for s in all().iter().filter(|s| is_typed_row(s)) {
            let stored = match s.field {
                Some(f) => d[s.row]
                    .get(f)
                    .unwrap_or_else(|| panic!("{} missing", s.key)),
                None => &d[s.row],
            };
            assert_eq!(&s.default.to_json(), stored, "default of {} differs", s.key);
        }
        // Keys held in `extra` are absent from a default AppSettings, and must stay so:
        // otherwise they would need a typed field and a real default here.
        assert!(AppSettings::default().extra.is_empty());
        for s in all().iter().filter(|s| !is_typed_row(s)) {
            assert_eq!(
                s.default,
                DefaultValue::Null,
                "{} is absent by default",
                s.key
            );
            assert!(s.field.is_none());
        }
    }

    #[test]
    fn defaults_pass_their_own_check() {
        for s in all() {
            assert!(
                s.check_value(&s.default.to_json()),
                "default of {} fails its own check",
                s.key
            );
        }
    }

    #[test]
    fn portable_matches_the_export_allow_list() {
        let flagged: BTreeSet<&str> = all().iter().filter(|s| s.portable).map(|s| s.row).collect();
        let listed: BTreeSet<&str> = PORTABLE_SETTINGS.iter().copied().collect();
        assert_eq!(flagged, listed);
    }

    /// Each choice list names every variant of its enum, and only variants. The `match`es have
    /// no wildcard, so adding a variant is a compile error here until the list is updated.
    #[test]
    fn choice_lists_cover_every_variant() {
        fn values(key: &str) -> Vec<&'static str> {
            match find(key).unwrap().kind {
                Kind::Choice(c) => c.iter().map(|c| c.value).collect(),
                _ => panic!("{key} is not a choice"),
            }
        }
        fn check<T: serde::de::DeserializeOwned + serde::Serialize>(key: &str, variants: usize) {
            let listed = values(key);
            assert_eq!(listed.len(), variants, "{key}: wrong number of choices");
            for v in listed {
                let parsed: T = serde_json::from_value(json!(v))
                    .unwrap_or_else(|_| panic!("{key}: {v} is not a variant"));
                assert_eq!(serde_json::to_value(parsed).unwrap(), json!(v));
            }
        }
        let count_cursor = |c: CursorStyle| match c {
            CursorStyle::Block | CursorStyle::Beam | CursorStyle::Underline => 3,
        };
        let count_backend = |c: SecretBackendChoice| match c {
            SecretBackendChoice::Auto
            | SecretBackendChoice::Keychain
            | SecretBackendChoice::Vault => 3,
        };
        let count_resolved = |c: crate::secrets::BackendKind| match c {
            crate::secrets::BackendKind::Keychain | crate::secrets::BackendKind::Vault => 2,
        };
        let count_log = |c: LogKind| match c {
            LogKind::Off | LogKind::Raw | LogKind::Text => 3,
        };
        check::<CursorStyle>("cursor_style", count_cursor(CursorStyle::default()));
        check::<SecretBackendChoice>("secret_backend", count_backend(Default::default()));
        check::<crate::secrets::BackendKind>(
            "secret_backend_resolved",
            count_resolved(crate::secrets::BackendKind::Vault),
        );
        check::<LogKind>("session_log.mode", count_log(LogKind::default()));
        // `ui.window_backdrop` has no enum here; the app crate tests its list against `Backdrop`.
        assert_eq!(
            values("ui.window_backdrop"),
            ["none", "mica", "mica_alt", "acrylic"]
        );
    }

    /// The registry's limits are the ones `AppSettings::validate` enforces.
    #[test]
    fn numeric_limits_match_validate() {
        type Set = fn(&mut AppSettings, u64);
        let cases: [(&str, Set); 5] = [
            ("scrollback_lines", |s, v| s.scrollback_lines = v as u32),
            ("auto_lock_minutes", |s, v| s.auto_lock_minutes = v as u32),
            ("history_max_connections", |s, v| {
                s.history_max_connections = v as u32
            }),
            ("history_max_quick_connect", |s, v| {
                s.history_max_quick_connect = v as u32
            }),
            ("session_log.keep", |s, v| s.session_log.keep = v as u32),
        ];
        for (key, set) in cases {
            let Kind::Int { max, .. } = find(key).unwrap().kind else {
                panic!("{key} is not an int")
            };
            let mut ok = AppSettings::default();
            set(&mut ok, max as u64);
            assert!(ok.validate().is_ok(), "{key} at its maximum is rejected");
            let mut bad = AppSettings::default();
            set(&mut bad, max as u64 + 1);
            assert!(
                bad.validate().is_err(),
                "{key} above its maximum is accepted"
            );
        }
        let Kind::Float { min, max } = find("font_size").unwrap().kind else {
            panic!("font_size is not a float")
        };
        for (v, ok) in [
            (min, true),
            (max, true),
            (min - 0.5, false),
            (max + 0.5, false),
        ] {
            let s = AppSettings {
                font_size: v as f32,
                ..Default::default()
            };
            assert_eq!(s.validate().is_ok(), ok, "font_size {v}");
        }
    }

    #[test]
    fn check_value_rejects_wrong_types() {
        let c = |k: &str, v: Value| find(k).unwrap().check_value(&v);
        assert!(c("cursor_blink", json!(true)));
        assert!(!c("cursor_blink", json!("yes")));
        assert!(!c("cursor_style", json!("star")));
        assert!(c("cursor_style", json!("beam")));
        assert!(!c("scrollback_lines", json!(-1)));
        assert!(!c("scrollback_lines", json!(1.5)));
        assert!(c("default_shell", Value::Null));
        assert!(!c("font_size", Value::Null));
        assert!(c("keybindings", json!({"new_tab": "ctrl-t"})));
        assert!(!c("keybindings", json!({"new_tab": 1})));
    }
}
