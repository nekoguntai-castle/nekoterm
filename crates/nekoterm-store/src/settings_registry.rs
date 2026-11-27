//! The settings registry: one static table that describes every setting (key, type, default,
//! scope, page, label, help). Data and accessors only, no UI, so the settings window, a JSON view
//! and import/export can all read the same description (`docs/ui-design.md`, "Settings registry").
//!
//! `AppSettings` stays the storage format: the registry describes it, it does not replace it.
//! The tests at the bottom fail when a field is added to `AppSettings` (or a key is renamed)
//! without a matching entry here. To add a setting, see the "Settings registry" section of
//! `docs/ui-design.md`.

use serde_json::{json, Value};

use crate::settings::{AppSettings, DEFAULT_AUTO_LOCK_MINUTES};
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

/// The default, in a form a `static` can hold.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DefaultValue {
    /// An optional value that is unset (stored as `null`).
    Unset,
    /// No row is stored by default (the generic `ui.*` keys); the code behaves as if the row held
    /// the inner value.
    Absent(&'static DefaultValue),
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(&'static str),
    EmptyList,
    EmptyMap,
}

impl DefaultValue {
    /// What a default `AppSettings` serialises for this row: `null` when unset or absent.
    pub fn to_json(self) -> Value {
        match self {
            DefaultValue::Unset | DefaultValue::Absent(_) => Value::Null,
            DefaultValue::Bool(b) => json!(b),
            DefaultValue::Int(i) => json!(i),
            DefaultValue::Float(f) => json!(f),
            DefaultValue::Text(t) => json!(t),
            DefaultValue::EmptyList => json!([]),
            DefaultValue::EmptyMap => json!({}),
        }
    }

    /// The value the app behaves with when nothing is stored: the inner value of `Absent`,
    /// otherwise the same as [`DefaultValue::to_json`].
    pub fn effective_json(self) -> Value {
        match self {
            DefaultValue::Absent(inner) => inner.effective_json(),
            other => other.to_json(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SettingInfo {
    /// Stable id, also what the UI and a JSON view call the setting: the stored row key, or
    /// `row.field` for one field of a grouped value (`session_log.mode`). Keys contain dots
    /// (`ui.window_backdrop`), so never split one: [`find`] is the only place a key is parsed.
    pub key: &'static str,
    /// The row in the `settings` table (the top-level key of the stored JSON).
    pub row: &'static str,
    /// The field inside that row's JSON object, when the row holds a group of settings.
    pub field: Option<&'static str>,
    pub kind: Kind,
    pub default: DefaultValue,
    /// Limits for hand-set values: the range the Settings window offers or the runtime clamps to.
    /// Narrower than the storage limits in `kind`, which are what `AppSettings::validate` accepts.
    pub ui_range: Option<(f64, f64)>,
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
    /// Whether `value` has the right type and is inside the storage range in `kind`. Type and
    /// range only, for this one setting; `null` is accepted for an unset or absent default.
    /// The rules that look at several values or at text content (file name pattern, byte
    /// lengths, "keep at least 1 while rotating") are in [`validate_map`], which calls
    /// `AppSettings::validate` rather than repeating them.
    pub fn check_value(&self, value: &Value) -> bool {
        if value.is_null() {
            return matches!(self.default, DefaultValue::Unset | DefaultValue::Absent(_));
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

/// Settings the typed `AppSettings` has no field for live under keys with this prefix.
pub const EXTRA_PREFIX: &str = "ui.";

/// Whether `key` is a generic (`extra`) key rather than a typed `AppSettings` row.
pub fn is_extra_key(key: &str) -> bool {
    key.starts_with(EXTRA_PREFIX)
}

/// Validate a whole settings document (the map stored in the `settings` table, or a JSON view):
/// every registered row present is checked with [`SettingInfo::check_value`], then the typed
/// fields go through `AppSettings::validate`, so text limits and cross-field rules are the
/// same code the import path uses. Unknown keys are ignored (they are kept verbatim elsewhere).
pub fn validate_map(map: &serde_json::Map<String, Value>) -> Result<(), String> {
    for s in REGISTRY {
        let present = match s.field {
            Some(f) => map.get(s.row).and_then(|v| v.get(f)),
            None => map.get(s.row),
        };
        if let Some(v) = present {
            if !s.check_value(v) {
                return Err(format!("{} has a wrong type or is out of range", s.key));
            }
        }
    }
    let typed: AppSettings = serde_json::from_value(Value::Object(map.clone()))
        .map_err(|_| "a setting has the wrong shape".to_string())?;
    typed.validate()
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
        ui_range: None,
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
        ui_range: None,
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
    const fn ui_range(mut self, min: f64, max: f64) -> Self {
        self.ui_range = Some((min, max));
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
    .ui_range(6.0, 72.0)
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
        DefaultValue::Absent(&DefaultValue::Text("none")),
        Some(Page::Terminal),
        "Window backdrop",
        "a system material behind a slightly see-through terminal background; absent means None",
    ),
    row(
        "ui.shell_new_in_cwd",
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(true)),
        Some(Page::Terminal),
        "New tab and split open in the working directory",
        "a new local tab or split starts in the active local pane's directory when its shell reports one (shell integration). Absent means on",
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
    .ui_range(0.0, 1_000_000.0)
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
        DefaultValue::Unset,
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
    .ui_range(0.0, 1440.0)
    .secret(),
    // No control: decisions and window state
    row(
        "secret_backend_resolved",
        Kind::Choice(RESOLVED_BACKENDS),
        DefaultValue::Unset,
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
        DefaultValue::Absent(&DefaultValue::Float(260.0)),
        None,
        "Sidebar width",
        "window state; the view clamps it. Absent means 260",
    ),
    row(
        "ui.sidebar_visible",
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(true)),
        None,
        "Sidebar visible",
        "window state. Absent means visible",
    ),
    row(
        "ui.expanded_groups",
        Kind::TextList,
        DefaultValue::Absent(&DefaultValue::EmptyList),
        None,
        "Expanded sidebar groups",
        "window state: keys of the groups shown open",
    ),
    row(
        "ui.confirmed_bindings",
        Kind::TextList,
        DefaultValue::Absent(&DefaultValue::EmptyList),
        None,
        "Confirmed keyboard shortcuts",
        "keyed records of imported shortcuts the user allowed to open a bookmark",
    )
    .secret(),
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::BackendKind;
    use crate::settings::{CursorStyle, SecretBackendChoice, PORTABLE_SETTINGS};
    use crate::stream_model::{LogKind, LogSettings};
    use std::collections::BTreeSet;

    fn defaults_map() -> serde_json::Map<String, Value> {
        match serde_json::to_value(AppSettings::default()).unwrap() {
            Value::Object(m) => m,
            _ => panic!("settings serialise to an object"),
        }
    }

    fn is_typed_row(info: &SettingInfo) -> bool {
        !is_extra_key(info.row)
    }

    #[test]
    fn extra_prefix_is_explicit() {
        assert!(is_extra_key("ui.sidebar_width"));
        assert!(!is_extra_key("font_size"));
        assert!(!is_extra_key("session_log"));
        // No typed AppSettings field may use the extra prefix (it would be treated as generic).
        assert!(defaults_map().keys().all(|k| !is_extra_key(k)));
        // Every entry that is not a typed field is generic, and the other way round.
        let typed: BTreeSet<String> = defaults_map().keys().cloned().collect();
        for s in all() {
            assert_eq!(
                typed.contains(s.row),
                !is_extra_key(s.row),
                "{} is neither a field nor a ui.* key",
                s.key
            );
        }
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
            assert!(find(s.key).is_some_and(|f| f == s));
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
            assert!(!matches!(s.default, DefaultValue::Absent(_)), "{}", s.key);
        }
        // Keys held in `extra` are absent from a default AppSettings, and must stay so:
        // otherwise they would need a typed field and a real default here.
        assert!(AppSettings::default().extra.is_empty());
        for s in all().iter().filter(|s| !is_typed_row(s)) {
            assert!(
                matches!(s.default, DefaultValue::Absent(_)),
                "{} is absent by default and needs its effective value",
                s.key
            );
            assert!(s.field.is_none());
        }
    }

    #[test]
    fn effective_defaults_of_extras() {
        let eff = |k: &str| find(k).unwrap().default.effective_json();
        assert_eq!(eff("ui.sidebar_width"), json!(260.0));
        assert_eq!(eff("ui.sidebar_visible"), json!(true));
        assert_eq!(eff("ui.window_backdrop"), json!("none"));
        assert_eq!(eff("ui.expanded_groups"), json!([]));
        assert_eq!(eff("ui.confirmed_bindings"), json!([]));
        assert_eq!(eff("default_shell"), Value::Null);
    }

    #[test]
    fn defaults_pass_their_own_check() {
        for s in all() {
            assert!(
                s.check_value(&s.default.effective_json()),
                "default of {} fails its own check",
                s.key
            );
            assert!(s.check_value(&s.default.to_json()), "{}", s.key);
        }
    }

    #[test]
    fn portable_matches_the_export_allow_list() {
        let flagged: BTreeSet<&str> = all().iter().filter(|s| s.portable).map(|s| s.row).collect();
        let listed: BTreeSet<&str> = PORTABLE_SETTINGS.iter().copied().collect();
        assert_eq!(flagged, listed);
    }

    /// `all` lists every variant in a fixed order and `index` is an exhaustive `match` (no
    /// wildcard) giving each variant its position. A new variant breaks the `match` at compile
    /// time; once it is numbered, the length check fails until `all` and the registry's choice
    /// list include it too.
    fn check_choices<T: serde::Serialize + serde::de::DeserializeOwned>(
        key: &str,
        all: &[T],
        index: impl Fn(&T) -> usize,
    ) {
        let Kind::Choice(choices) = find(key).unwrap().kind else {
            panic!("{key} is not a choice")
        };
        for (i, v) in all.iter().enumerate() {
            assert_eq!(index(v), i, "{key}: `all` is out of order with `index`");
        }
        let top = all.iter().map(&index).max().unwrap();
        assert_eq!(all.len(), top + 1, "{key}: `all` misses a numbered variant");
        let from_enum: Vec<Value> = all
            .iter()
            .map(|v| serde_json::to_value(v).unwrap())
            .collect();
        let listed: Vec<Value> = choices.iter().map(|c| json!(c.value)).collect();
        assert_eq!(listed, from_enum, "{key}: choice list and enum differ");
        for c in choices {
            serde_json::from_value::<T>(json!(c.value)).expect("choice parses");
        }
    }

    #[test]
    fn choice_lists_cover_every_variant() {
        check_choices(
            "cursor_style",
            &[
                CursorStyle::Block,
                CursorStyle::Beam,
                CursorStyle::Underline,
            ],
            |v| match v {
                CursorStyle::Block => 0,
                CursorStyle::Beam => 1,
                CursorStyle::Underline => 2,
            },
        );
        check_choices(
            "secret_backend",
            &[
                SecretBackendChoice::Auto,
                SecretBackendChoice::Keychain,
                SecretBackendChoice::Vault,
            ],
            |v| match v {
                SecretBackendChoice::Auto => 0,
                SecretBackendChoice::Keychain => 1,
                SecretBackendChoice::Vault => 2,
            },
        );
        check_choices(
            "secret_backend_resolved",
            &[BackendKind::Keychain, BackendKind::Vault],
            |v| match v {
                BackendKind::Keychain => 0,
                BackendKind::Vault => 1,
            },
        );
        check_choices(
            "session_log.mode",
            &[LogKind::Off, LogKind::Text, LogKind::Raw],
            |v| match v {
                LogKind::Off => 0,
                LogKind::Text => 1,
                LogKind::Raw => 2,
            },
        );
        // `ui.window_backdrop` is an enum in the app crate, which tests its own list.
    }

    /// The registry's storage limits are the ones `AppSettings::validate` enforces, at both ends.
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
            let info = find(key).unwrap();
            let Kind::Int { min, max } = info.kind else {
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
            assert!(info.check_value(&json!(min)), "{key} minimum");
            assert!(info.check_value(&json!(max)), "{key} maximum");
            assert!(!info.check_value(&json!(min - 1)), "{key} below minimum");
            assert!(!info.check_value(&json!(max + 1)), "{key} above maximum");
        }
        let info = find("font_size").unwrap();
        let Kind::Float { min, max } = info.kind else {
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
            assert_eq!(info.check_value(&json!(v)), ok, "font_size check {v}");
        }
    }

    #[test]
    fn ui_ranges_sit_inside_the_storage_limits() {
        let mut n = 0;
        for s in all() {
            let Some((lo, hi)) = s.ui_range else { continue };
            n += 1;
            assert!(lo <= hi, "{}", s.key);
            let (min, max) = match s.kind {
                Kind::Int { min, max } => (min as f64, max as f64),
                Kind::Float { min, max } => (min, max),
                _ => panic!("{} has a range but is not numeric", s.key),
            };
            assert!(min <= lo && hi <= max, "{} UI range outside storage", s.key);
        }
        assert_eq!(n, 3, "font_size, scrollback_lines, auto_lock_minutes");
    }

    /// Text and cross-field rules come from `AppSettings::validate`, not from this file.
    #[test]
    fn validate_map_shares_the_validate_rules() {
        type Map = serde_json::Map<String, Value>;
        let with = |f: &dyn Fn(&mut Map)| {
            let mut m = defaults_map();
            f(&mut m);
            validate_map(&m)
        };
        fn set_log(m: &mut Map, k: &str, v: Value) {
            m.get_mut("session_log")
                .unwrap()
                .as_object_mut()
                .unwrap()
                .insert(k.to_string(), v);
        }
        assert!(validate_map(&defaults_map()).is_ok());
        assert!(with(&|m| {
            m.insert("font_family".into(), json!("x".repeat(512)));
        })
        .is_ok());
        assert!(with(&|m| {
            m.insert("font_family".into(), json!("x".repeat(513)));
        })
        .is_err());
        assert!(with(&|m| {
            m.insert("theme_id".into(), json!("x".repeat(257)));
        })
        .is_err());
        for bad in ["", "a/b", "a\\b", "..", "x..y"] {
            assert!(
                with(&|m| set_log(m, "pattern", json!(bad))).is_err(),
                "{bad:?}"
            );
        }
        assert!(with(&|m| set_log(m, "pattern", json!("{date}_{host}"))).is_ok());
        assert!(with(&|m| set_log(m, "directory", json!("a\nb"))).is_err());
        // keep = 0 is only wrong while rotation is on.
        assert!(with(&|m| set_log(m, "keep", json!(0))).is_err());
        assert!(with(&|m| {
            set_log(m, "keep", json!(0));
            set_log(m, "rotate_mib", json!(0));
        })
        .is_ok());
        // Type and range, per setting.
        assert!(with(&|m| {
            m.insert("cursor_blink".into(), json!("yes"));
        })
        .is_err());
        assert!(with(&|m| {
            m.insert("scrollback_lines".into(), json!(-1));
        })
        .is_err());
        assert!(with(&|m| {
            m.insert("ui.sidebar_visible".into(), json!(1));
        })
        .is_err());
        assert!(with(&|m| {
            m.insert("ui.something_new".into(), json!(1));
        })
        .is_ok());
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
