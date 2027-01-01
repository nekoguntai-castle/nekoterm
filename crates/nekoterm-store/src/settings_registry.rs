//! The settings registry: one static table that describes every setting (key, type, default,
//! scope, page, label, help). Data and accessors only, no UI, so the settings window, a JSON view
//! and import/export can all read the same description (`docs/ui-design.md`, "Settings registry").
//!
//! `AppSettings` stays the storage format: the registry describes it, it does not replace it.
//! The tests at the bottom fail when a field is added to `AppSettings` (or a key is renamed)
//! without a matching entry here. To add a setting, see the "Settings registry" section of
//! `docs/ui-design.md`.

use serde_json::{json, Value};

use crate::settings::{AppSettings, DEFAULT_AUTO_LOCK_MINUTES, MAX_AUTO_LOCK_MINUTES};
use crate::stream_model::DEFAULT_LOG_PATTERN;
use crate::theme::DEFAULT_DARK_ID;

/// The settings page a setting shows on today (the sections of the Settings window).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    /// Theme, font and cursor (and the theme list).
    Appearance,
    /// Window opacity and effect, background picture, contrast, dimming.
    Background,
    /// How the terminal behaves: scrollback, copy and paste, mouse, bell, notifications.
    Terminal,
    /// Shell integration and the local shell.
    Shell,
    /// Tabs, title bar, status bar, toolbar, closing, start-up, language.
    Window,
    /// SSH defaults, reconnecting, history.
    Connections,
    Keybindings,
    Logging,
    Secrets,
    /// Updates and settings sync.
    Updates,
    /// AI assistant and MCP servers.
    Ai,
}

/// Where a value can be set. Only `Global` has a UI today; `Profile` marks the settings a named profile can
/// set and `Connection` the ones a bookmark's `overrides` can set (see `profiles.rs`).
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

const fn ch(value: &'static str, label: &'static str) -> Choice {
    Choice { value, label }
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
    /// A JSON array of objects; what each object holds is checked by the module that owns the
    /// setting (`env_label`).
    ObjectList,
    /// Global toolbar configuration (`toolbar::ToolbarConfig`).
    Toolbar,
}

impl Kind {
    const fn int(min: i64, max: i64) -> Kind {
        Kind::Int { min, max }
    }
    const fn float(min: f64, max: f64) -> Kind {
        Kind::Float { min, max }
    }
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
    Toolbar,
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
            DefaultValue::Toolbar => serde_json::to_value(crate::toolbar::ToolbarConfig::default())
                .unwrap_or(Value::Null),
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
    /// Holds a path on this machine. It may be set in a profile here, but a profile's export
    /// leaves it out and an import drops it (a path from another PC means nothing, and an
    /// imported file must not choose which local file is opened).
    pub local_path: bool,
    /// The page it is on in today's settings window; `None` when it has no control (window state,
    /// internal records).
    pub page: Option<Page>,
    pub title: &'static str,
    pub description: &'static str,
    /// Extra words the search matches besides the title and description ("transparent" finds
    /// the window backdrop). Lower case.
    pub keywords: &'static [&'static str],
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
            Kind::Text => value.as_str().is_some_and(|s| {
                if matches!(
                    self.key,
                    "ui.discovery_aws_profile" | "ui.discovery_aws_region"
                ) {
                    check_aws_identifier_or_empty(s)
                } else if self.key == "ui.discovery_gcp_project" {
                    check_gcp_project_or_empty(s)
                } else if self.key == "ui.discovery_gcp_zone" {
                    check_gcp_zone_or_empty(s)
                } else if self.key == "ui.discovery_azure_subscription" {
                    check_azure_subscription_or_empty(s)
                } else if self.key == "ui.discovery_azure_resource_group" {
                    check_azure_rg_or_empty(s)
                } else if matches!(
                    self.key,
                    "ui.discovery_proxmox_url" | "ui.discovery_netbox_url"
                ) {
                    check_discovery_url_or_empty(s)
                } else if self.key == EXT_SECRETS_KEY {
                    crate::ext_secrets::ExternalSecretsSettings::parse(s).is_ok()
                } else if self.key == WINDOW_TINT_KEY {
                    // Empty is the theme's own background colour.
                    s.is_empty() || crate::theme::Color::parse_hex6(s).is_some()
                } else if self.key == "ui.panel_memory" {
                    // The app reads the word itself and ignores one it cannot read; here only
                    // its shape: short, printable ASCII.
                    s.len() <= 512 && s.bytes().all(|b| b.is_ascii_graphic())
                } else {
                    true
                }
            }),
            Kind::Choice(choices) => value
                .as_str()
                .is_some_and(|s| choices.iter().any(|c| c.value == s)),
            Kind::TextList => {
                if self.key == "ui.prod_shield_custom_rules" {
                    check_prod_shield_custom_rules(value)
                } else if self.key == "ui.discovery_ansible_paths" {
                    check_discovery_ansible_paths(value)
                } else {
                    value
                        .as_array()
                        .is_some_and(|a| a.iter().all(Value::is_string))
                }
            }
            Kind::ObjectList => {
                if self.key == crate::triggers::SETTING_KEY {
                    crate::triggers::list_shape_ok(value)
                } else {
                    crate::env_label::list_shape_ok(value)
                }
            }
            Kind::ChordMap => value
                .as_object()
                .is_some_and(|o| o.values().all(Value::is_string)),
            Kind::Toolbar => crate::toolbar::validate_value(value).is_ok(),
        }
    }
}

/// The colour of a see-through window (`#rrggbb`; empty or absent: the theme's background).
pub const WINDOW_TINT_KEY: &str = "ui.window_tint";

/// Machine-local JSON object: which external password managers are on and how to reach them
/// (see [`crate::ext_secrets::ExternalSecretsSettings`]).
pub const EXT_SECRETS_KEY: &str = "ui.ext_secrets";

/// Machine-local live MCP bridge mode (`"off"`, `"read"`, or `"act"`; absent means `"off"`).
pub const MCP_BRIDGE_MODE_KEY: &str = "ui.mcp_bridge_mode";

/// Machine-local toggle allowing read-only SFTP tools over active non-Private SSH sessions.
pub const MCP_BRIDGE_SFTP_READ_KEY: &str = "ui.mcp_bridge_sftp_read";

/// Machine-local toggle allowing live ops metadata (host discovery, tunnels, Fleet Diff) over MCP.
pub const MCP_BRIDGE_OPS_META_KEY: &str = "ui.mcp_bridge_ops_meta";

/// Machine-local toggle exposing bookmarks and non-Private live panes as MCP Resources.
pub const MCP_BRIDGE_RESOURCES_KEY: &str = "ui.mcp_bridge_resources";

/// Machine-local toggle blocking Read + Act MCP actions on Production hosts without prompting.
pub const MCP_BRIDGE_BLOCK_PROD_ACT_KEY: &str = "ui.mcp_bridge_block_prod_act";

/// Machine-local toggle allowing `send_to_pane` input into live non-Private terminal panes in Act mode.
pub const MCP_BRIDGE_SEND_TO_PANE_KEY: &str = "ui.mcp_bridge_send_to_pane";

/// Machine-local toggle allowing `sftp_write_file` and `sftp_delete` in Act mode.
pub const MCP_BRIDGE_SFTP_WRITE_KEY: &str = "ui.mcp_bridge_sftp_write";

/// Machine-local JSON string array of individually disabled NekoTerm MCP bridge tool names.
pub const MCP_BRIDGE_DISABLED_TOOLS_KEY: &str = "ui.mcp_bridge_disabled_tools";

/// Settings the typed `AppSettings` has no field for live under keys with this prefix.
pub const EXTRA_PREFIX: &str = "ui.";

/// Whether `key` is a generic (`extra`) key rather than a typed `AppSettings` row.
pub fn is_extra_key(key: &str) -> bool {
    key.starts_with(EXTRA_PREFIX)
}

/// Whether `row` is a typed field of [`AppSettings`] (as opposed to an `extra` key).
pub(crate) fn is_typed_row(row: &str) -> bool {
    !is_extra_key(row) && REGISTRY.iter().any(|s| s.row == row)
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

/// A picture setting that starts with this names a picture of the background pack (a download of
/// the app's release), not a file on this computer: `builtin:aurora`.
pub const BUILTIN_PREFIX: &str = "builtin:";

/// Longest pack picture id accepted.
const BUILTIN_ID_MAX: usize = 32;

/// Is `value` a background pack picture (`builtin:<id>`, the id lower-case letters, digits, `-`
/// or `_`)? Only the shape is checked here (the app knows which ids exist). Such a value is the
/// same on every install, so a profile value of it is kept by a profile export and sync. The
/// app-wide `ui.bg_image` is not portable at all (a path there is machine-local), so a value
/// chosen globally stays on this computer; only a profile value travels.
pub fn is_builtin_picture(value: &str) -> bool {
    value.trim().strip_prefix(BUILTIN_PREFIX).is_some_and(|id| {
        !id.is_empty()
            && id.len() <= BUILTIN_ID_MAX
            && id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
    })
}

/// The setting with this stable key (see [`SettingInfo::key`]).
pub fn find(key: &str) -> Option<&'static SettingInfo> {
    REGISTRY.iter().find(|s| s.key == key)
}

/// The settings stored in one row of the `settings` table (several for a grouped row).
pub fn for_row(row: &str) -> impl Iterator<Item = &'static SettingInfo> + '_ {
    REGISTRY.iter().filter(move |s| s.row == row)
}

impl Page {
    /// The name the settings window shows for the page.
    pub fn label(self) -> &'static str {
        match self {
            Page::Appearance => "Appearance",
            Page::Background => "Background",
            Page::Terminal => "Terminal",
            Page::Shell => "Shell",
            Page::Window => "Window",
            Page::Connections => "Connections",
            Page::Keybindings => "Keybindings",
            Page::Logging => "Logging",
            Page::Secrets => "Security",
            Page::Updates => "Updates and sync",
            Page::Ai => "AI assistant",
        }
    }
}

fn settings_map(s: &AppSettings) -> serde_json::Map<String, Value> {
    match serde_json::to_value(s) {
        Ok(Value::Object(m)) => m,
        _ => serde_json::Map::new(),
    }
}

/// Two stored values are the same; numbers compare by value (`14` and `14.0` are equal).
fn same_json(a: &Value, b: &Value) -> bool {
    match (a.as_f64(), b.as_f64()) {
        (Some(x), Some(y)) => x == y,
        _ => a == b,
    }
}

impl SettingInfo {
    /// The stored value in `map` (a serialised `AppSettings`); `null` when nothing is stored.
    fn stored_in(&self, map: &serde_json::Map<String, Value>) -> Value {
        let row = map.get(self.row).unwrap_or(&Value::Null);
        match self.field {
            Some(f) => row.get(f).cloned().unwrap_or(Value::Null),
            None => row.clone(),
        }
    }

    pub(crate) fn stored_value_in(&self, map: &serde_json::Map<String, Value>) -> Value {
        self.stored_in(map)
    }

    /// The stored value, `null` when nothing is stored (an absent `ui.*` key, an unset option).
    pub fn stored_value(&self, s: &AppSettings) -> Value {
        self.stored_in(&settings_map(s))
    }

    /// Whether the settings window offers "Reset to default" and "Revert" for it: it has a
    /// control, and it is not a value whose change has side effects the window handles itself
    /// (the key bindings list has its own per-action reset; the secret storage choice warns that
    /// saved passwords are not moved, so it is never changed silently).
    pub fn is_resettable(&self) -> bool {
        self.page.is_some() && self.kind != Kind::ChordMap && self.key != "secret_backend"
    }

    pub(crate) fn differs_in(&self, map: &serde_json::Map<String, Value>) -> bool {
        let mut v = self.stored_in(map);
        if v.is_null() {
            v = self.default.effective_json();
        }
        !same_json(&v, &self.default.effective_json())
    }

    /// Whether the value differs from the default (an absent key counts as its effective default).
    pub fn is_changed(&self, s: &AppSettings) -> bool {
        self.differs_in(&settings_map(s))
    }

    /// Write `value` (`None` removes an extra key) into `s`. Returns false and leaves `s`
    /// untouched when the result would not be valid settings.
    fn write(&self, s: &mut AppSettings, value: Option<Value>) -> bool {
        if is_extra_key(self.row) {
            match value {
                None | Some(Value::Null) => {
                    s.extra.remove(self.row);
                }
                Some(v) => {
                    s.extra.insert(self.row.to_string(), v);
                }
            }
            return true;
        }
        let mut map = settings_map(s);
        let v = value.unwrap_or(Value::Null);
        match self.field {
            Some(f) => match map.get_mut(self.row).and_then(Value::as_object_mut) {
                Some(o) => {
                    o.insert(f.to_string(), v);
                }
                None => return false,
            },
            None => {
                map.insert(self.row.to_string(), v);
            }
        }
        match serde_json::from_value::<AppSettings>(Value::Object(map)) {
            Ok(n) => {
                *s = n;
                true
            }
            Err(_) => false,
        }
    }

    /// Put the default back. A key held in `extra` is removed (its default is absence); a typed
    /// row gets the registry default.
    pub fn reset(&self, s: &mut AppSettings) -> bool {
        match self.default {
            DefaultValue::Absent(_) => self.write(s, None),
            d => self.write(s, Some(d.to_json())),
        }
    }

    /// Copy this setting's stored value from `src` into `dst` (an absent value removes the key).
    pub fn copy_from(&self, src: &AppSettings, dst: &mut AppSettings) -> bool {
        let v = self.stored_value(src);
        if v.is_null() && !matches!(self.default, DefaultValue::Absent(_) | DefaultValue::Unset) {
            return false;
        }
        self.write(dst, Some(v))
    }
}

/// The settings that differ between `before` and `now` and can be reverted. Empty when nothing
/// changed, in which case a revert must write nothing.
pub fn changed_between(before: &AppSettings, now: &AppSettings) -> Vec<&'static SettingInfo> {
    let (a, b) = (settings_map(before), settings_map(now));
    all()
        .iter()
        .filter(|i| i.is_resettable() && !same_json(&i.stored_in(&a), &i.stored_in(&b)))
        .collect()
}

/// Every setting whose stored value differs between `before` and `now`, with or without a
/// control (for a window that keeps its own copy and must follow a change made elsewhere).
pub fn differing(before: &AppSettings, now: &AppSettings) -> Vec<&'static SettingInfo> {
    let (a, b) = (settings_map(before), settings_map(now));
    all()
        .iter()
        .filter(|i| !same_json(&i.stored_in(&a), &i.stored_in(&b)))
        .collect()
}

/// Restore the given settings from `before` into `target`. Returns how many were written.
pub fn restore(
    list: &[&'static SettingInfo],
    before: &AppSettings,
    target: &mut AppSettings,
) -> usize {
    list.iter().filter(|i| i.copy_from(before, target)).count()
}

fn score_text(hay: &str, token: &str, whole: u32, word: u32, any: u32) -> u32 {
    let hay = hay.to_lowercase();
    if hay == token {
        whole
    } else if hay
        .split(|c: char| !c.is_alphanumeric())
        .any(|w| w.starts_with(token))
    {
        word
    } else if hay.contains(token) {
        any
    } else {
        0
    }
}

/// How well one query word matches a setting: title beats keyword beats page name beats
/// description. 0 = no match. Case-insensitive.
fn token_score(i: &SettingInfo, token: &str) -> u32 {
    let t = score_text(i.title, token, 100, 60, 40);
    let k = i
        .keywords
        .iter()
        .map(|k| score_text(k, token, 55, 45, 30))
        .max()
        .unwrap_or(0);
    let p = i.page.map_or(0, |p| score_text(p.label(), token, 10, 8, 5));
    let d = score_text(i.description, token, 0, 12, 10);
    t.max(k).max(p).max(d)
}

/// Settings that have a control and match every word of `query` (in the title, keywords, page
/// name or description), best match first; ties keep the registry order. Empty for a blank query.
pub fn search(query: &str) -> Vec<&'static SettingInfo> {
    let tokens: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    if tokens.is_empty() {
        return Vec::new();
    }
    let mut hits: Vec<(u32, usize, &'static SettingInfo)> = Vec::new();
    for (n, i) in all().iter().enumerate().filter(|(_, i)| i.page.is_some()) {
        let mut total = 0;
        let mut ok = true;
        for t in &tokens {
            let s = token_score(i, t);
            if s == 0 {
                ok = false;
                break;
            }
            total += s;
        }
        if ok {
            hits.push((total, n, i));
        }
    }
    hits.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    hits.into_iter().map(|h| h.2).collect()
}

const GLOBAL: &[Scope] = &[Scope::Global];
const GLOBAL_PROFILE: &[Scope] = &[Scope::Global, Scope::Profile];
const GLOBAL_PROFILE_CONNECTION: &[Scope] = &[Scope::Global, Scope::Profile, Scope::Connection];

const CURSOR_STYLES: &[Choice] = &[
    ch("block", "Block"),
    ch("beam", "Beam"),
    ch("underline", "Underline"),
];

const UPDATE_CHANNELS: &[Choice] = &[
    ch("follow", "Follow this build"),
    ch("stable", "Stable"),
    ch("rc", "Release candidates"),
];

const SECRET_BACKENDS: &[Choice] = &[
    ch("auto", "Automatic"),
    ch("keychain", "System keychain"),
    ch("vault", "Encrypted vault"),
];

const RESOLVED_BACKENDS: &[Choice] = &[
    ch("keychain", "System keychain"),
    ch("vault", "Encrypted vault"),
];

const LEFT_PANEL_MODES: &[Choice] = &[
    ch("bookmarks", "Bookmarks"),
    ch("files", "Files"),
    ch("both", "Both"),
];

const RAIL_PLACES: &[Choice] = &[
    ch("left", "Left edge"),
    ch("right", "Right edge"),
    ch("top", "Top edge"),
    ch("bottom", "Bottom edge"),
    ch("floating", "Own window"),
];

const FILES_ARRANGES: &[Choice] = &[ch("stacked", "Stacked"), ch("side_by_side", "Side by side")];

const FILES_SIDES: &[Choice] = &[
    ch("remote", "Remote"),
    ch("local", "Local"),
    ch("both", "Both"),
];

const LOG_MODES: &[Choice] = &[ch("off", "Off"), ch("text", "Text"), ch("raw", "Raw")];

const STARTUP_RESTORE_CHOICES: &[Choice] = &[
    ch("off", "Off"),
    ch("last_session", "Reopen my tabs"),
    ch("layout", "Saved layout"),
];

/// The window effect used below 100% opacity. `none` and `mica_alt` are older stored values
/// (`none` meant "opaque"; `mica_alt` is shown as Wallpaper tint); the app reads them but no longer
/// offers them. `clear` is plain see-through, shown as None.
const BACKDROPS: &[Choice] = &[
    ch("none", "Solid"),
    ch("mica", "Wallpaper tint"),
    ch("mica_alt", "Wallpaper tint (alt)"),
    ch("acrylic", "Blur"),
    ch("clear", "None"),
];

const IMAGE_FITS: &[Choice] = &[
    ch("fill", "Fill"),
    ch("fit", "Fit"),
    ch("center", "Center"),
    ch("tile", "Tile"),
];

const IMAGE_POSITIONS: &[Choice] = &[
    ch("center", "Center"),
    ch("top", "Top"),
    ch("bottom", "Bottom"),
    ch("left", "Left"),
    ch("right", "Right"),
    ch("top_left", "Top left"),
    ch("top_right", "Top right"),
    ch("bottom_left", "Bottom left"),
    ch("bottom_right", "Bottom right"),
];

const MIN_CONTRASTS: &[Choice] = &[
    ch("auto", "Automatic"),
    ch("off", "Off"),
    ch("3", "3 : 1"),
    ch("4.5", "4.5 : 1"),
    ch("7", "7 : 1"),
];

const RIGHT_CLICK: &[Choice] = &[
    ch("menu", "Show the menu"),
    ch("copy", "Copy, or paste with no selection"),
];

const LOCALES: &[Choice] = &[
    ch("auto", "Automatic"),
    ch("en", "English"),
    ch("ja", "Japanese"),
    ch("zh-CN", "Chinese (Simplified)"),
    ch("es", "Spanish"),
];

const AI_PROVIDERS: &[Choice] = &[
    ch("disabled", "Disabled"),
    ch("openai_compat", "OpenAI-compatible"),
    ch("anthropic", "Anthropic"),
];

const AI_KEY_SOURCES: &[Choice] = &[
    ch("none", "None"),
    ch("vault", "Vault / Keychain"),
    ch("env", "Env variable"),
];

const MCP_BRIDGE_MODES: &[Choice] = &[
    ch("off", "Off"),
    ch("read", "Read-only"),
    ch("act", "Read + Act"),
];

const OSC52_MODES: &[Choice] = &[ch("off", "Off"), ch("write", "Write only")];

const NOTIFICATION_MODES: &[Choice] = &[
    ch("off", "Off"),
    ch("background", "Background tabs"),
    ch("always", "Always"),
];

const BELL_MODES: &[Choice] = &[
    ch("off", "Off"),
    ch("visual", "Visual"),
    ch("audible", "Audible"),
];

const PROD_SHIELD_BROADCAST_GUARDS: &[Choice] = &[
    ch("confirm", "Ask before mixing"),
    ch("block", "Block mixing"),
    ch("off", "Off"),
];

const TMUX_CC_MODES: &[Choice] = &[ch("off", "Off"), ch("ask", "Ask"), ch("auto", "Auto")];

const TAB_BAR_POSITIONS: &[Choice] = &[ch("top", "Top"), ch("left", "Left"), ch("right", "Right")];

const AUTO_ON_OFF: &[Choice] = &[ch("auto", "Automatic"), ch("on", "On"), ch("off", "Off")];

/// Validate `ui.discovery_aws_profile` / `ui.discovery_aws_region`: empty (default) or
/// `^[A-Za-z0-9._-]{1,64}$` with no leading `-`.
fn check_aws_identifier_or_empty(s: &str) -> bool {
    s.is_empty()
        || (s.len() <= 64
            && !s.starts_with('-')
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')))
}

fn check_gcp_project_or_empty(s: &str) -> bool {
    s.is_empty()
        || (s.len() <= 128
            && !s.starts_with('-')
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b':' | b'_' | b'-')))
}

fn check_gcp_zone_or_empty(s: &str) -> bool {
    s.is_empty()
        || (s.len() <= 64
            && !s.starts_with('-')
            && s.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'))
}

fn check_azure_subscription_or_empty(s: &str) -> bool {
    s.is_empty()
        || (s.len() <= 128
            && !s.starts_with('-')
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')))
}

fn check_azure_rg_or_empty(s: &str) -> bool {
    s.is_empty()
        || (s.len() <= 90
            && !s.starts_with('-')
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')))
}

pub(crate) fn check_discovery_url_or_empty(s: &str) -> bool {
    if s.is_empty() {
        return true;
    }
    if s.len() > 2048
        || s.chars()
            .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '?' | '#' | '\\'))
    {
        return false;
    }
    let (scheme, rest) = if let Some(r) = s.strip_prefix("https://") {
        ("https", r)
    } else if let Some(r) = s.strip_prefix("http://") {
        ("http", r)
    } else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    let host_token = if authority.starts_with('[') {
        let Some(end) = authority.find(']') else {
            return false;
        };
        let after = &authority[end + 1..];
        if let Some(p) = after.strip_prefix(':') {
            if p.parse::<u16>().ok().is_none_or(|n| n == 0) {
                return false;
            }
        } else if !after.is_empty() {
            return false;
        }
        &authority[..=end]
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) => {
                if p.parse::<u16>().ok().is_none_or(|n| n == 0) {
                    return false;
                }
                h
            }
            None => authority,
        }
    };
    if host_token.is_empty() {
        return false;
    }
    if scheme == "http" {
        let lower = host_token.to_ascii_lowercase();
        let is_loopback = lower == "localhost"
            || lower
                .strip_prefix('[')
                .and_then(|v| v.strip_suffix(']'))
                .and_then(|v| v.parse::<std::net::Ipv6Addr>().ok())
                .is_some_and(|ip| ip.is_loopback())
            || lower
                .parse::<std::net::Ipv4Addr>()
                .is_ok_and(|ip| ip.is_loopback());
        if !is_loopback {
            return false;
        }
    }
    true
}

fn check_discovery_ansible_paths(value: &Value) -> bool {
    let Some(arr) = value.as_array() else {
        return false;
    };
    if arr.len() > 16 {
        return false;
    }
    arr.iter().all(|v| {
        v.as_str().is_some_and(|s| {
            !s.trim().is_empty() && s.len() <= 4096 && !s.chars().any(char::is_control)
        })
    })
}

/// Validate `ui.prod_shield_custom_rules`: at most 64 non-empty strings, each at most 200
/// characters with no control characters.
fn check_prod_shield_custom_rules(value: &Value) -> bool {
    let Some(arr) = value.as_array() else {
        return false;
    };
    if arr.len() > 64 {
        return false;
    }
    arr.iter().all(|v| {
        v.as_str().is_some_and(|s| {
            !s.trim().is_empty() && s.chars().count() <= 200 && !s.chars().any(char::is_control)
        })
    })
}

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
        local_path: false,
        page,
        title,
        description,
        keywords: &[],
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
        local_path: false,
        page: Some(Page::Logging),
        title,
        description,
        keywords: &[],
    }
}

impl SettingInfo {
    const fn portable(mut self) -> Self {
        self.portable = true;
        self
    }
    const fn local_path(mut self) -> Self {
        self.local_path = true;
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
    const fn keywords(mut self, k: &'static [&'static str]) -> Self {
        self.keywords = k;
        self
    }
    const fn profile(mut self) -> Self {
        self.scopes = GLOBAL_PROFILE;
        self
    }
    const fn connection(mut self) -> Self {
        self.scopes = GLOBAL_PROFILE_CONNECTION;
        self
    }
}

static REGISTRY: &[SettingInfo] = &[
    // Window, Connections, Updates and sync, AI assistant (once the one General page)
    row(
        "confirm_on_close",
        Kind::Bool,
        DefaultValue::Bool(true),
        Some(Page::Window),
        "Ask before closing tabs, panes or windows with running sessions",
        "",
    )
    .portable()
    .keywords(&["quit", "exit", "warn", "confirmation", "close window", "close tab", "close pane"]),
    row(
        "ui.locale",
        Kind::Choice(LOCALES),
        DefaultValue::Absent(&DefaultValue::Text("auto")),
        Some(Page::Window),
        "Language",
        "Interface language. Automatic follows your system locale (Japanese covers core labels; Chinese and Spanish currently show English)",
    )
    .keywords(&[
        "language",
        "locale",
        "translation",
        "i18n",
        "japanese",
        "chinese",
        "spanish",
        "english",
    ]),
    row(
        "ui.tab_bar_position",
        Kind::Choice(TAB_BAR_POSITIONS),
        DefaultValue::Absent(&DefaultValue::Text("top")),
        Some(Page::Window),
        "Tab bar position",
        "Show open tabs across the top or in a vertical strip on the left or right. Absent means top",
    )
    .keywords(&[
        "tab",
        "tabs",
        "vertical",
        "left",
        "right",
        "top",
        "position",
        "strip",
    ]),
    row(
        "ui.tab_numbers",
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(true)),
        Some(Page::Window),
        "Show tab numbers",
        "a small number at the start of each tab (the first eight, and 9 on the last tab once there are nine or more), the one Ctrl+Alt+1 to 9 switch to. Absent means on",
    )
    .keywords(&["tab", "number", "switch", "shortcut"]),
    row(
        "ui.tab_activity",
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(true)),
        Some(Page::Window),
        "Show activity on background tabs",
        "a small dot on a tab that is not on screen when it prints output, a small bell when a program rang the bell; it clears when the tab is shown. Absent means on",
    )
    .keywords(&["tab", "activity", "output", "bell", "background", "notify", "mark"]),
    row(
        "ui.custom_titlebar",
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(true)),
        Some(Page::Window),
        "Custom title bar with tabs",
        "Shows tabs inside the title bar to save vertical space; turn off to use the system title bar. Applies to new windows; restart to take effect. Absent means on",
    )
    .keywords(&[
        "titlebar",
        "title bar",
        "system",
        "chrome",
        "window",
        "decorations",
        "tabs",
    ]),
    row(
        crate::toolbar::SETTING_KEY,
        Kind::Toolbar,
        DefaultValue::Absent(&DefaultValue::Toolbar),
        Some(Page::Window),
        "Top toolbar",
        "A bar of quick buttons, dropdown menus and live status widgets below the tab strip",
    )
    .keywords(&[
        "toolbar",
        "buttons",
        "customize",
        "customise",
        "bar",
        "widgets",
        "icons",
        "labels",
    ]),
    row(
        "ui.rail_labels",
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(false)),
        Some(Page::Window),
        "Show names on the side toolbar",
        "the side toolbar (Bookmarks, Server, This computer, Recent, Transfers, Quick commands) shows each name under its icon on the left or right edge and beside it on the top or bottom edge or in its own window. Absent means icons only",
    )
    .keywords(&[
        "toolbar",
        "rail",
        "labels",
        "names",
        "text",
        "icons",
        "views",
        "sidebar",
    ]),
    row(
        "ui.startup_restore",
        Kind::Choice(STARTUP_RESTORE_CHOICES),
        DefaultValue::Absent(&DefaultValue::Text("off")),
        Some(Page::Window),
        "When NekoTerm starts",
        "Opt-in: Off opens one fresh local shell; Last session (shown as Reopen my tabs) restores your tabs and split layouts (remote panes return as Reconnect placeholders); Saved layout opens a chosen layout. Absent means off",
    )
    .keywords(&["startup", "restore", "last session", "reopen", "layout", "start"]),
    row(
        "ui.startup_layout_id",
        Kind::Text,
        DefaultValue::Absent(&DefaultValue::Text("")),
        None,
        "Startup layout",
        "The saved layout opened at startup when the start-up choice is Saved layout",
    ),
    row(
        "ui.status_bar",
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(false)),
        Some(Page::Window),
        "Show bottom status bar",
        "a slim bar along the bottom showing protocol, destination, terminal size, scrollback, recording, broadcast and active SFTP transfers. Absent means off",
    )
    .keywords(&[
        "status bar",
        "footer",
        "dimensions",
        "scrollback",
        "recording",
        "transfers",
    ]),
    row(
        "ui.status_bar_cwd",
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(true)),
        Some(Page::Window),
        "Show working directory in status bar",
        "Display the active pane's current working directory in the bottom status bar. Absent means on",
    )
    .keywords(&["status bar", "cwd", "directory", "folder", "path"]),
    row(
        "ui.status_bar_git",
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(true)),
        Some(Page::Window),
        "Show Git branch in status bar",
        "Display the current Git branch for local shells in the bottom status bar without spawning subprocesses. Absent means on",
    )
    .keywords(&["status bar", "git", "branch", "repo", "vcs"]),
    row(
        "ui.status_bar_command_status",
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(true)),
        Some(Page::Window),
        "Show last command status in status bar",
        "Display the exit code and duration of the last finished shell-integration command in the bottom status bar. Absent means on",
    )
    .keywords(&["status bar", "exit code", "duration", "command", "osc 133"]),
    row(
        "ui.status_bar_clock",
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(false)),
        Some(Page::Window),
        "Show clock in status bar",
        "Display the local time (HH:MM) on the right side of the bottom status bar. Absent means off",
    )
    .keywords(&["status bar", "clock", "time"]),
    row(
        "ui.visor_enabled",
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(false)),
        Some(Page::Window),
        "Drop-down visor window",
        "Allow toggling a top-anchored drop-down terminal window with --toggle-visor or the menu. Absent means off",
    )
    .keywords(&["visor", "quake", "dropdown", "drop-down", "hotkey", "overlay"]),
    row(
        "ui.visor_height_pct",
        Kind::int(20, 90),
        DefaultValue::Absent(&DefaultValue::Int(45)),
        Some(Page::Window),
        "Visor height (%)",
        "Percentage of the screen height occupied by the drop-down visor window (20 to 90). Absent means 45",
    )
    .keywords(&["visor", "quake", "dropdown", "height", "size"]),
    row(
        "ui.minimize_to_tray",
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(false)),
        Some(Page::Window),
        "Minimize to system tray on close",
        "Keep NekoTerm running in the system tray when closing a window instead of exiting. Absent means off",
    )
    .keywords(&["tray", "minimize", "close", "background", "notification area"]),
    row(
        "check_updates",
        Kind::Bool,
        DefaultValue::Bool(true),
        Some(Page::Updates),
        "Check for updates automatically",
        "Checks the GitHub releases page for a newer version; nothing is downloaded or installed without your click.",
    )
    .keywords(&["update", "upgrade", "new version", "release", "download"]),
    row(
        "update_channel",
        Kind::Choice(UPDATE_CHANNELS),
        DefaultValue::Text("follow"),
        Some(Page::Updates),
        "Update channel",
        "Stable offers final releases only. Release candidates also offers newer release candidates. Follow this build uses release candidates in a release-candidate build and Stable otherwise. Only a newer version is ever offered.",
    )
    .keywords(&["update", "channel", "release candidate", "rc", "pre-release", "prerelease", "beta"]),
    row(
        "reopen_tabs_after_update",
        Kind::Bool,
        DefaultValue::Bool(true),
        Some(Page::Updates),
        "Bring my tabs back after an update",
        "Only after an update you installed from inside NekoTerm, once: the tabs that were open come back as Reconnect tabs (nothing connects by itself, no password is kept) and a What's new tab opens. Quick connects made as Private are never brought back. This is not the start-up choice under Window, When NekoTerm starts.",
    )
    .keywords(&["update", "restore", "tabs", "session", "restart", "reconnect", "whats new"]),
    row(
        "history_enabled",
        Kind::Bool,
        DefaultValue::Bool(true),
        Some(Page::Connections),
        "Remember connections and quick-connect entries",
        "When off, nothing new is recorded as recent and the Recent list is hidden.",
    )
    .portable()
    .keywords(&["recent", "remember", "privacy", "suggestions"]),
    row(
        "history_max_connections",
        Kind::int(0, 100_000),
        DefaultValue::Int(100),
        Some(Page::Connections),
        "Connections kept",
        "",
    )
    .portable()
    .keywords(&["recent", "limit", "history"]),
    row(
        "history_max_quick_connect",
        Kind::int(0, 100_000),
        DefaultValue::Int(50),
        Some(Page::Connections),
        "Quick-connect entries kept",
        "",
    )
    .portable()
    .keywords(&["recent", "limit", "history"]),
    row(
        "ui.sync_path",
        Kind::Text,
        DefaultValue::Absent(&DefaultValue::Text("")),
        Some(Page::Updates),
        "Sync file",
        "Path to an encrypted .nekosync file in a synced folder (OneDrive, iCloud Drive, Dropbox, Syncthing, or Git). Stays on this computer",
    )
    .local_path()
    .keywords(&["sync", "cloud", "onedrive", "icloud", "dropbox", "syncthing", "git", "backup"]),
    row(
        "ui.sync_auto_check",
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(false)),
        Some(Page::Updates),
        "Check for sync updates automatically",
        "Checks on startup and periodically whether the sync file has a newer revision, and notifies without overwriting local data",
    )
    .keywords(&["sync", "auto", "check", "update", "cloud"]),
    row(
        "ui.sync_auto_sync",
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(false)),
        Some(Page::Updates),
        "Automatically sync when files or settings change",
        "Watches the sync folder and pushes local changes automatically. Requires a remembered passphrase and unlocked secrets; pauses and asks to review on any conflict. Stays on this computer",
    )
    .keywords(&["sync", "auto", "automatic", "watch", "folder", "cloud"]),
    row(
        "ui.ai_provider",
        Kind::Choice(AI_PROVIDERS),
        DefaultValue::Absent(&DefaultValue::Text("disabled")),
        Some(Page::Ai),
        "AI assistant provider",
        "Disabled by default; choose OpenAI-compatible or Anthropic when ready to use the AI panel. Machine-local",
    )
    .secret()
    .keywords(&["ai", "assistant", "llm", "ollama", "openai", "anthropic"]),
    row(
        "ui.ai_endpoint",
        Kind::Text,
        DefaultValue::Absent(&DefaultValue::Text("")),
        Some(Page::Ai),
        "AI endpoint URL",
        "Base URL for the AI provider (https:// for remote hosts, or http://localhost for local models). Machine-local",
    )
    .secret()
    .keywords(&["ai", "endpoint", "url", "ollama", "llm", "base"]),
    row(
        "ui.ai_model",
        Kind::Text,
        DefaultValue::Absent(&DefaultValue::Text("")),
        Some(Page::Ai),
        "AI model",
        "Model identifier (e.g. llama3.2, gpt-4o-mini, claude-sonnet-4-5). Machine-local",
    )
    .secret()
    .keywords(&["ai", "model", "llm"]),
    row(
        "ui.ai_key_source",
        Kind::Choice(AI_KEY_SOURCES),
        DefaultValue::Absent(&DefaultValue::Text("none")),
        Some(Page::Ai),
        "AI API key source",
        "Where to read the AI API key from (encrypted storage / keychain, or NEKOTERM_AI_API_KEY env var). Machine-local",
    )
    .secret()
    .keywords(&["ai", "api key", "key", "token", "secret", "keychain", "env"]),
    row(
        "ui.mcp_servers",
        Kind::Text,
        DefaultValue::Absent(&DefaultValue::Text("[]")),
        Some(Page::Ai),
        "MCP servers",
        "External stdio MCP servers (disabled and unconfirmed by default; machine-local, never exported)",
    )
    .secret()
    .keywords(&["mcp", "model context protocol", "tools", "servers", "ai"]),
    row(
        EXT_SECRETS_KEY,
        Kind::Text,
        DefaultValue::Absent(&DefaultValue::Text("{}")),
        None,
        "External password managers",
        "Which external password managers are on and how to reach them (all off by default; machine-local, never exported)",
    )
    .secret()
    .keywords(&["password manager", "1password", "bitwarden", "keepassxc", "vault", "pass"]),
    row(
        MCP_BRIDGE_MODE_KEY,
        Kind::Choice(MCP_BRIDGE_MODES),
        DefaultValue::Absent(&DefaultValue::Text("off")),
        Some(Page::Ai),
        "Live MCP bridge",
        "Lets nekoterm --mcp inspect non-Private tabs (Read-only) or request approved session opens and SSH exec commands (Read + Act). Machine-local",
    )
    .secret()
    .keywords(&["mcp", "bridge", "live", "panes", "output", "act", "exec", "ai", "tools"]),
    row(
        MCP_BRIDGE_SFTP_READ_KEY,
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(false)),
        Some(Page::Ai),
        "Allow MCP SFTP read-only access",
        "Lets nekoterm --mcp list directories and read bounded text previews over active non-Private SSH sessions. Machine-local",
    )
    .secret()
    .keywords(&["mcp", "bridge", "sftp", "files", "read", "ssh", "ai"]),
    row(
        MCP_BRIDGE_OPS_META_KEY,
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(false)),
        Some(Page::Ai),
        "Allow MCP live ops metadata (host discovery, tunnels, Fleet Diff)",
        "Lets nekoterm --mcp read discovered hosts, active non-Private SSH tunnels, and Fleet Diff summaries. Machine-local",
    )
    .secret()
    .keywords(&[
        "mcp",
        "bridge",
        "ops",
        "discovery",
        "hosts",
        "tunnels",
        "forwards",
        "fleet",
        "diff",
        "ai",
    ]),
    row(
        MCP_BRIDGE_RESOURCES_KEY,
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(false)),
        Some(Page::Ai),
        "Expose MCP Resources (bookmarks and live panes)",
        "Exposes bookmarks and non-Private live panes as MCP resources via resources/list and resources/read. Machine-local",
    )
    .secret()
    .keywords(&["mcp", "bridge", "resources", "bookmarks", "panes", "uri", "ai"]),
    row(
        MCP_BRIDGE_BLOCK_PROD_ACT_KEY,
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(false)),
        Some(Page::Ai),
        "Block MCP actions on PROD hosts (never prompt)",
        "When on, Read + Act MCP calls targeting Production hosts are blocked automatically without showing an approval prompt. Machine-local",
    )
    .secret()
    .keywords(&["mcp", "bridge", "prod", "production", "shield", "block", "act", "ai"]),
    row(
        MCP_BRIDGE_SEND_TO_PANE_KEY,
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(false)),
        Some(Page::Ai),
        "Allow MCP input into live terminal panes (send_to_pane)",
        "Lets nekoterm --mcp send approval-gated text into live non-Private, non-Watch-only terminal panes in Read + Act mode. Machine-local",
    )
    .secret()
    .keywords(&["mcp", "bridge", "send", "pane", "input", "type", "act", "ai"]),
    row(
        MCP_BRIDGE_SFTP_WRITE_KEY,
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(false)),
        Some(Page::Ai),
        "Allow MCP SFTP file writes and deletes (sftp_write_file, sftp_delete)",
        "Lets nekoterm --mcp write and delete remote regular files over active non-Private SSH sessions after approval in Read + Act mode. Machine-local",
    )
    .secret()
    .keywords(&["mcp", "bridge", "sftp", "write", "delete", "files", "act", "ai"]),
    row(
        MCP_BRIDGE_DISABLED_TOOLS_KEY,
        Kind::Text,
        DefaultValue::Absent(&DefaultValue::Text("[]")),
        Some(Page::Ai),
        "Disabled MCP bridge tools",
        "JSON list of built-in NekoTerm MCP tools disabled on this computer. Machine-local",
    )
    .secret()
    .keywords(&["mcp", "bridge", "tools", "disable", "toggle", "ai"]),
    row(
        "ui.auto_reconnect",
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(false)),
        Some(Page::Connections),
        "Automatically reconnect dropped SSH and telnet sessions",
        "When on, an established SSH or telnet session that drops unexpectedly retries with backoff (2s to 30s, up to 5 attempts). Private tabs, authentication failures, host-key rejections, and normal exits never auto-reconnect",
    )
    .keywords(&[
        "reconnect",
        "auto",
        "retry",
        "drop",
        "disconnect",
        "network",
        "ssh",
        "telnet",
    ]),
    row(
        "ui.ssh_connect_timeout_secs",
        Kind::Int { min: 5, max: 120 },
        DefaultValue::Absent(&DefaultValue::Int(15)),
        Some(Page::Connections),
        "SSH connect timeout (seconds)",
        "Default timeout for TCP connect and SSH handshake (5 to 120 seconds); ssh_config ConnectTimeout takes precedence",
    )
    .keywords(&["ssh", "timeout", "connect", "handshake", "seconds"]),
    row(
        "ui.ssh_keepalive_secs",
        Kind::Int { min: 0, max: 300 },
        DefaultValue::Absent(&DefaultValue::Int(30)),
        Some(Page::Connections),
        "SSH keepalive interval (seconds)",
        "Default keepalive interval in seconds (0 to 300; 0 disables keepalive); bookmark settings and ssh_config ServerAliveInterval take precedence",
    )
    .keywords(&["ssh", "keepalive", "alive", "idle", "heartbeat", "seconds"]),
    row(
        "ssh.connection_sharing",
        Kind::Bool,
        DefaultValue::Bool(true),
        Some(Page::Connections),
        "Share SSH connections across panes and Files",
        "Reuses an already-authenticated SSH transport for splits, matching tabs, and SFTP file browsing when all security and proxy settings match. Private tabs never share.",
    )
    .portable()
    .keywords(&["ssh", "mux", "multiplex", "share", "pool", "reuse", "sftp", "2fa"]),
    row(
        "ui.discovery_tailscale",
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(true)),
        Some(Page::Connections),
        "Discover Tailscale peers",
        "Query the local Tailscale CLI when opening the Discover hosts dialog. Machine-local",
    )
    .keywords(&["discover", "discovery", "hosts", "tailscale", "vpn", "mesh", "tailnet"]),
    row(
        "ui.discovery_local_vms",
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(true)),
        Some(Page::Connections),
        "Discover local VMs (WSL, Multipass, Lima)",
        "Query installed local virtual machine tools when opening the Discover hosts dialog. Machine-local",
    )
    .keywords(&["discover", "discovery", "hosts", "vm", "wsl", "multipass", "lima", "virtual"]),
    row(
        "ui.discovery_aws_ec2",
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(false)),
        Some(Page::Connections),
        "Discover AWS EC2 instances (opt-in)",
        "Run aws ec2 describe-instances when opening the Discover hosts dialog. Off by default; machine-local and never imported",
    )
    .keywords(&["discover", "discovery", "hosts", "aws", "ec2", "cloud", "amazon"]),
    row(
        "ui.discovery_aws_ssm",
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(false)),
        Some(Page::Connections),
        "Discover AWS SSM managed instances (opt-in)",
        "Run aws ssm describe-instance-information when opening the Discover hosts dialog. Off by default; machine-local and never imported",
    )
    .keywords(&["discover", "discovery", "hosts", "aws", "ssm", "session manager", "cloud"]),
    row(
        "ui.discovery_aws_profile",
        Kind::Text,
        DefaultValue::Absent(&DefaultValue::Text("")),
        Some(Page::Connections),
        "AWS CLI profile",
        "Optional --profile passed to AWS CLI host discovery commands (leave empty for default). Machine-local",
    )
    .keywords(&["discover", "discovery", "aws", "profile", "ec2", "ssm", "cloud"]),
    row(
        "ui.discovery_aws_region",
        Kind::Text,
        DefaultValue::Absent(&DefaultValue::Text("")),
        Some(Page::Connections),
        "AWS CLI region",
        "Optional --region passed to AWS CLI host discovery commands (leave empty for default). Machine-local",
    )
    .keywords(&["discover", "discovery", "aws", "region", "ec2", "ssm", "cloud"]),
    row(
        "ui.discovery_gcp",
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(false)),
        Some(Page::Connections),
        "Discover GCP Compute Engine instances (opt-in)",
        "Run gcloud compute instances list when opening Discover hosts. Off by default; machine-local",
    )
    .keywords(&["discover", "discovery", "hosts", "gcp", "google", "gcloud", "cloud"]),
    row(
        "ui.discovery_gcp_project",
        Kind::Text,
        DefaultValue::Absent(&DefaultValue::Text("")),
        Some(Page::Connections),
        "GCP project",
        "Optional --project passed to gcloud host discovery (leave empty for default). Machine-local",
    )
    .keywords(&["discover", "discovery", "gcp", "project", "gcloud", "cloud"]),
    row(
        "ui.discovery_gcp_zone",
        Kind::Text,
        DefaultValue::Absent(&DefaultValue::Text("")),
        Some(Page::Connections),
        "GCP zone",
        "Optional --zones filter passed to gcloud host discovery (leave empty for all zones). Machine-local",
    )
    .keywords(&["discover", "discovery", "gcp", "zone", "gcloud", "cloud"]),
    row(
        "ui.discovery_azure",
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(false)),
        Some(Page::Connections),
        "Discover Azure virtual machines (opt-in)",
        "Run az vm list when opening Discover hosts. Off by default; machine-local",
    )
    .keywords(&["discover", "discovery", "hosts", "azure", "az", "microsoft", "cloud"]),
    row(
        "ui.discovery_azure_subscription",
        Kind::Text,
        DefaultValue::Absent(&DefaultValue::Text("")),
        Some(Page::Connections),
        "Azure subscription",
        "Optional --subscription passed to Azure CLI host discovery. Machine-local",
    )
    .keywords(&["discover", "discovery", "azure", "subscription", "az", "cloud"]),
    row(
        "ui.discovery_azure_resource_group",
        Kind::Text,
        DefaultValue::Absent(&DefaultValue::Text("")),
        Some(Page::Connections),
        "Azure resource group",
        "Optional --resource-group passed to Azure CLI host discovery. Machine-local",
    )
    .keywords(&["discover", "discovery", "azure", "resource group", "az", "cloud"]),
    row(
        "ui.discovery_ansible",
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(false)),
        Some(Page::Connections),
        "Discover hosts from static Ansible inventories (opt-in)",
        "Read configured static INI/YAML Ansible inventory files without executing scripts. Machine-local",
    )
    .keywords(&["discover", "discovery", "hosts", "ansible", "inventory", "ini", "yaml"]),
    row(
        "ui.discovery_ansible_paths",
        Kind::TextList,
        DefaultValue::Absent(&DefaultValue::EmptyList),
        Some(Page::Connections),
        "Ansible inventory files",
        "Local static INI or YAML Ansible inventory file paths (max 16). Machine-local",
    )
    .keywords(&["discover", "discovery", "ansible", "inventory", "files", "paths"]),
    row(
        "ui.discovery_proxmox",
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(false)),
        Some(Page::Connections),
        "Discover Proxmox VE nodes and guests (opt-in)",
        "Query a configured Proxmox VE HTTPS API using a saved API token. Machine-local",
    )
    .keywords(&["discover", "discovery", "hosts", "proxmox", "pve", "qemu", "lxc"]),
    row(
        "ui.discovery_proxmox_url",
        Kind::Text,
        DefaultValue::Absent(&DefaultValue::Text("")),
        Some(Page::Connections),
        "Proxmox VE URL",
        "Base HTTPS URL of your Proxmox VE server (e.g. https://pve.example.com:8006). Machine-local",
    )
    .keywords(&["discover", "discovery", "proxmox", "pve", "url", "endpoint"]),
    row(
        "ui.discovery_netbox",
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(false)),
        Some(Page::Connections),
        "Discover NetBox devices and VMs (opt-in)",
        "Query a configured NetBox HTTPS API using a saved API token. Machine-local",
    )
    .keywords(&["discover", "discovery", "hosts", "netbox", "dcim", "inventory"]),
    row(
        "ui.discovery_netbox_url",
        Kind::Text,
        DefaultValue::Absent(&DefaultValue::Text("")),
        Some(Page::Connections),
        "NetBox URL",
        "Base HTTPS URL of your NetBox server (e.g. https://netbox.example.com). Machine-local",
    )
    .keywords(&["discover", "discovery", "netbox", "url", "endpoint"]),
    // Appearance, Background, Terminal, Shell (once the one Terminal page)
    row(
        "font_family",
        Kind::Text,
        DefaultValue::Text("monospace"),
        Some(Page::Appearance),
        "Font family",
        "Installed fonts are listed with monospace ones first",
    )
    .portable()
    .connection()
    .keywords(&["typeface", "monospace", "text"]),
    row(
        "font_size",
        Kind::float(1.0, 200.0),
        DefaultValue::Float(14.0),
        Some(Page::Appearance),
        "Font size",
        "",
    )
    .ui_range(6.0, 72.0)
    .portable()
    .connection()
    .keywords(&["zoom", "text size", "bigger", "smaller"]),
    row(
        "ui.font_ligatures",
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(false)),
        Some(Page::Appearance),
        "Font ligatures",
        "Render programming ligatures (such as -> and !=) when the chosen font supports them. Absent means off",
    )
    .profile()
    .keywords(&["ligature", "ligatures", "calt", "liga", "font", "arrows"]),
    row(
        "ui.chrome_scale",
        Kind::float(0.85, 1.35),
        DefaultValue::Absent(&DefaultValue::Float(1.0)),
        Some(Page::Appearance),
        "Interface scale",
        "Scale tabs, menus, dialogs and panels independently of the terminal font size. Absent means 100%",
    )
    .keywords(&[
        "scale",
        "zoom",
        "ui",
        "chrome",
        "interface",
        "size",
        "dpi",
        "bigger",
        "smaller",
    ]),
    row(
        "ui.reduced_motion",
        Kind::Choice(AUTO_ON_OFF),
        DefaultValue::Absent(&DefaultValue::Text("auto")),
        Some(Page::Appearance),
        "Reduced motion",
        "Turn off fades, blinking cursors, and visual bell flashes. Automatic follows the operating system setting",
    )
    .keywords(&["accessibility", "a11y", "motion", "animation", "fade", "blink", "reduce"]),
    row(
        "ui.high_contrast",
        Kind::Choice(AUTO_ON_OFF),
        DefaultValue::Absent(&DefaultValue::Text("auto")),
        Some(Page::Appearance),
        "High contrast",
        "Boost chrome borders, focus rings, text contrast (WCAG AAA), and disable window translucency. Automatic follows the operating system setting",
    )
    .keywords(&["accessibility", "a11y", "contrast", "wcag", "aaa", "borders", "vision"]),
    row(
        "ui.always_show_focus_ring",
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(false)),
        Some(Page::Appearance),
        "Always show keyboard focus ring",
        "Keep the focus outline visible after mouse clicks as well as keyboard navigation. Absent means off",
    )
    .keywords(&["accessibility", "a11y", "focus", "ring", "outline", "keyboard"]),
    row(
        "theme_id",
        Kind::Text,
        DefaultValue::Text(DEFAULT_DARK_ID),
        Some(Page::Appearance),
        "Theme",
        "A theme you pick is previewed on the active terminal until you press Apply",
    )
    .portable()
    .connection()
    .keywords(&["colors", "colours", "dark", "light", "palette", "scheme"]),
    row(
        "ui.window_opacity",
        Kind::Int { min: 10, max: 100 },
        DefaultValue::Absent(&DefaultValue::Int(100)),
        Some(Page::Background),
        "Window opacity",
        "100% keeps the window solid. Below 100% the GPU blends the window with what is behind it (more with blur), and what shows behind the window turns on by itself",
    )
    .profile()
    .keywords(&[
        "transparent",
        "transparency",
        "see-through",
        "translucent",
        "opacity",
        "background",
        "frosted",
        "behind the window",
        "wallpaper tint",
    ]),
    row(
        "ui.chrome_opacity",
        // The same floor as the app and the slider (bg_effect::MIN_CHROME_OPACITY).
        Kind::Int { min: 10, max: 100 },
        DefaultValue::Absent(&DefaultValue::Int(100)),
        Some(Page::Background),
        "Sidebar, tabs and toolbar opacity",
        "Separate from the terminal area, 10 to 100%. 100% keeps them solid. Below 100% what shows behind the window turns on by itself and the desktop shows through them",
    )
    .keywords(&[
        "transparent",
        "see-through",
        "opacity",
        "chrome",
        "sidebar",
        "tab bar",
        "toolbar",
        "status bar",
    ]),
    row(
        "ui.window_backdrop",
        Kind::Choice(BACKDROPS),
        DefaultValue::Absent(&DefaultValue::Text("acrylic")),
        Some(Page::Background),
        "Behind the window",
        "What shows behind a see-through window: Blur, Wallpaper tint (desktop colour) or None (plain see-through). Remembered while the window is solid",
    )
    .profile()
    .keywords(&[
        "blur",
        "mica",
        "acrylic",
        "frosted",
        "translucent",
        "behind the window",
        "wallpaper tint",
        "tinted",
        "clear",
        "backdrop",
        "material",
        "window effect",
        "effect",
    ]),
    row(
        WINDOW_TINT_KEY,
        Kind::Text,
        DefaultValue::Absent(&DefaultValue::Text("")),
        Some(Page::Background),
        "Window tint",
        "The colour of the see-through window, as #rrggbb. Empty uses the theme's background colour. Cells with their own colour keep it; a solid window and a picture use the theme's colour",
    )
    .keywords(&[
        "tint",
        "colour",
        "color",
        "background colour",
        "background color",
        "see-through",
        "translucent",
        "transparent",
        "hue",
    ]),
    row(
        "ui.bg_image",
        Kind::Text,
        DefaultValue::Absent(&DefaultValue::Text("")),
        Some(Page::Background),
        "Picture",
        "A picture behind the terminal text (PNG, JPEG, WebP, GIF or BMP, up to 20 MB), or one of the background pack. The path of a file stays on this PC",
    )
    .profile()
    .local_path()
    .keywords(&["wallpaper", "picture", "photo", "background", "image"]),
    row(
        "ui.bg_image_kept",
        Kind::Text,
        DefaultValue::Absent(&DefaultValue::Text("")),
        None,
        "Kept picture",
        "The picture the person chose before switching to a look without one; brought back by the Image look. The path stays on this PC",
    )
    .local_path(),
    row(
        "ui.bg_image_fit",
        Kind::Choice(IMAGE_FITS),
        DefaultValue::Absent(&DefaultValue::Text("fill")),
        Some(Page::Background),
        "Picture fit",
        "Fill covers the area (crops), Fit shows all of it, Center keeps its size, Tile repeats it",
    )
    .profile()
    .keywords(&["background", "image", "stretch", "tile", "cover"]),
    row(
        "ui.bg_image_position",
        Kind::Choice(IMAGE_POSITIONS),
        DefaultValue::Absent(&DefaultValue::Text("center")),
        Some(Page::Background),
        "Picture position",
        "Where the image sits when it does not fill the area",
    )
    .profile()
    .keywords(&["background", "image", "align", "anchor"]),
    row(
        "ui.bg_image_dim",
        Kind::Int { min: 0, max: 90 },
        DefaultValue::Absent(&DefaultValue::Int(60)),
        Some(Page::Background),
        "Picture dimming",
        "How much of the terminal background colour is laid over the image so text stays readable",
    )
    .profile()
    .keywords(&["background", "image", "darken", "dim", "brightness"]),
    row(
        "ui.min_contrast",
        Kind::Choice(MIN_CONTRASTS),
        DefaultValue::Absent(&DefaultValue::Text("auto")),
        Some(Page::Background),
        "Minimum contrast",
        "Adjusts text colours that would be hard to read against their background. Automatic uses 4.5 : 1 when an image is set or the window is see-through, and otherwise leaves colours alone",
    )
    .profile()
    .keywords(&["readable", "legibility", "wcag", "accessibility", "contrast"]),
    row(
        "ui.tab_tint",
        Kind::Text,
        DefaultValue::Absent(&DefaultValue::Text("")),
        None,
        "Tab colour",
        "A colour on the tab strip for tabs that use this profile, so a production host is unmistakable. A bookmark's own colour takes precedence",
    )
    .profile()
    .keywords(&["tint", "colour", "color", "production", "tab"]),
    row(
        "ui.env_label",
        Kind::Text,
        DefaultValue::Absent(&DefaultValue::Text("")),
        None,
        "Environment label",
        "The label (Production, Staging, Development or one of your own) of tabs that use this profile; a folder's or a bookmark's own label takes precedence",
    )
    .profile()
    .keywords(&["environment", "label", "production", "staging", "development"]),
    row(
        "ui.env_labels",
        Kind::ObjectList,
        DefaultValue::Absent(&DefaultValue::EmptyList),
        None,
        "Environment labels",
        "Your own labels (name, badge text, colour) and whether each label shows its badge on the tab",
    ),
    row(
        "ui.right_click",
        Kind::Choice(RIGHT_CLICK),
        DefaultValue::Absent(&DefaultValue::Text("menu")),
        Some(Page::Terminal),
        // Implementation note: absent means the menu; the app crate parses the same words.
        "Right-click",
        "Menu: right click opens a menu with Copy, Paste, Search the web and more (hold Shift to get it while a full-screen program uses the mouse). Copy / paste: with a selection, right click copies it and clears the selection; with none, it pastes",
    )
    .keywords(&[
        "context",
        "menu",
        "right click",
        "copy",
        "paste",
        "clipboard",
        "putty",
        "mouse",
    ]),
    row(
        "ui.osc52",
        Kind::Choice(OSC52_MODES),
        DefaultValue::Absent(&DefaultValue::Text("write")),
        Some(Page::Terminal),
        "Clipboard access (OSC 52)",
        "Write only lets programs such as tmux or Neovim copy text to the clipboard without ever letting remote programs read from it. Absent means write only",
    )
    .keywords(&["osc52", "osc 52", "clipboard", "copy", "yank", "tmux", "neovim", "remote"]),
    row(
        "ui.notifications",
        Kind::Choice(NOTIFICATION_MODES),
        DefaultValue::Absent(&DefaultValue::Text("background")),
        Some(Page::Terminal),
        "Terminal notifications",
        "Show a toast when a program sends an escape notification (OSC 9, 777 or 99), and for a trigger rule with Notify. Background tabs notifies only when the pane is not focused or the window is inactive. Absent means background tabs",
    )
    .keywords(&[
        "notification",
        "notifications",
        "toast",
        "alert",
        "osc9",
        "osc777",
        "osc99",
        "background",
    ]),
    row(
        "ui.bell",
        Kind::Choice(BELL_MODES),
        DefaultValue::Absent(&DefaultValue::Text("visual")),
        Some(Page::Terminal),
        "Bell",
        "What happens when a program rings the terminal bell (BEL). Visual flashes the pane; Audible plays the system alert sound where supported. Absent means visual",
    )
    .keywords(&[
        "bell", "beep", "alert", "flash", "visual", "audible", "sound", "chime",
    ]),
    row(
        "ui.paste_confirm",
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(true)),
        Some(Page::Terminal),
        "Ask before pasting several lines",
        "A paste of two or more lines into one pane first shows the text and asks, so a copied block cannot run commands unseen. A paste to several panes under broadcast always asks. Absent means on",
    )
    .keywords(&["paste", "confirm", "multi-line", "lines", "clipboard", "ask", "warning"]),
    row(
        "ui.inband_transfers",
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(true)),
        Some(Page::Terminal),
        "In-band file transfers (ZMODEM, XMODEM, YMODEM, trzsz)",
        "Detect ZMODEM and trzsz transfer offers in terminal output and prompt before receiving or sending files. Absent means on",
    )
    .keywords(&["zmodem", "xmodem", "ymodem", "trzsz", "rz", "sz", "transfer", "file"]),
    row(
        "ui.tmux_cc_mode",
        Kind::Choice(TMUX_CC_MODES),
        DefaultValue::Absent(&DefaultValue::Text("ask")),
        Some(Page::Terminal),
        "tmux control mode (tmux -CC)",
        "How to handle tmux -CC control mode sequences in terminal output. Ask prompts before opening native tabs; Off passes bytes straight through; Auto attaches immediately. Absent means ask",
    )
    .keywords(&[
        "tmux",
        "cc",
        "control mode",
        "multiplexer",
        "tabs",
        "splits",
        "gateway",
        "dcs",
    ]),
    row(
        "ui.shell_new_in_cwd",
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(true)),
        Some(Page::Shell),
        "New tab and split open in the working directory",
        "a new local tab or split starts in the directory the active local pane is in, as the operating system reports it (Linux today; elsewhere the default directory). Absent means on",
    ),
    row(
        "ui.unfocused_pane_dim",
        Kind::Int { min: 0, max: 50 },
        DefaultValue::Absent(&DefaultValue::Int(0)),
        Some(Page::Background),
        "Unfocused pane dimming",
        "Dim unfocused panes when a tab has two or more panes (0% turns dimming off; capped at 50% so dimmed panes stay readable)",
    )
    .keywords(&["dim", "unfocused", "inactive", "pane", "split", "fade"]),
    row(
        "ui.terminal_graphics",
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(true)),
        Some(Page::Terminal),
        "Show inline terminal images",
        "Render inline graphics sent via Kitty, iTerm2 (OSC 1337), or Sixel protocols. Absent means on",
    )
    .keywords(&["images", "graphics", "kitty", "sixel", "iterm2", "inline"]),
    row(
        "ui.sticky_prompt",
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(true)),
        Some(Page::Shell),
        "Show sticky prompt header",
        "Pin a compact bar at the top of the terminal showing the running or scrolled command when its prompt scrolls out of view. Absent means on",
    )
    .keywords(&["sticky", "prompt", "command", "block", "header", "osc 133"]),
    row(
        "ui.triggers",
        Kind::ObjectList,
        DefaultValue::Absent(&DefaultValue::EmptyList),
        Some(Page::Terminal),
        "Highlights and triggers",
        "Highlight matching terminal text and raise notifications or ring the bell",
    )
    .keywords(&[
        "highlight",
        "trigger",
        "regex",
        "pattern",
        "alert",
        "notify",
        "bell",
    ]),
    row(
        "ui.ssh_resource_bar",
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(false)),
        Some(Page::Terminal),
        "Show SSH server resource bar",
        "Runs a lightweight read-only /proc probe every 5 seconds on live Linux SSH shells (off for Private tabs and Files panes)",
    )
    .keywords(&[
        "ssh",
        "resource",
        "cpu",
        "ram",
        "memory",
        "load",
        "disk",
        "metrics",
        "bar",
    ]),
    row(
        "ui.prod_shield_firewall",
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(true)),
        Some(Page::Connections),
        "Confirm destructive commands on Production panes",
        "Inspects commands before Enter, multi-line paste, quick commands, and toolbar actions on Production panes and asks before running destructive operations. Absent means on",
    )
    .keywords(&[
        "prod",
        "production",
        "shield",
        "firewall",
        "danger",
        "command",
        "confirm",
        "protect",
        "rm",
    ]),
    row(
        "ui.prod_shield_custom_rules",
        Kind::TextList,
        DefaultValue::Absent(&DefaultValue::EmptyList),
        Some(Page::Connections),
        "Extra Production command firewall rules",
        "Additional case-insensitive command substrings to confirm before running on Production panes (up to 64 rules, 200 characters each)",
    )
    .keywords(&[
        "prod",
        "production",
        "shield",
        "firewall",
        "custom",
        "rules",
        "patterns",
        "block",
    ]),
    row(
        "ui.prod_shield_broadcast_guard",
        Kind::Choice(PROD_SHIELD_BROADCAST_GUARDS),
        DefaultValue::Absent(&DefaultValue::Text("confirm")),
        Some(Page::Connections),
        "Cross-environment broadcast guard",
        "Ask before mixing or block broadcast typing when it targets both Production and non-Production panes. Absent means ask before mixing",
    )
    .keywords(&[
        "prod",
        "production",
        "shield",
        "broadcast",
        "guard",
        "mixed",
        "batch",
        "typing",
    ]),
    row(
        "ui.prod_shield_sftp_lock",
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(true)),
        Some(Page::Connections),
        "Protect Production SFTP deletes, overwrites, and edits",
        "Requires extra confirmation before deleting, overwriting, syncing remote changes, or editing remote files on Production hosts. Absent means on",
    )
    .keywords(&[
        "prod",
        "production",
        "shield",
        "sftp",
        "files",
        "lock",
        "delete",
        "overwrite",
        "sync",
    ]),
    row(
        "cursor_style",
        Kind::Choice(CURSOR_STYLES),
        DefaultValue::Text("block"),
        Some(Page::Appearance),
        "Cursor",
        "",
    )
    .portable()
    .profile()
    .keywords(&["block", "beam", "underline", "caret"]),
    row(
        "cursor_blink",
        Kind::Bool,
        DefaultValue::Bool(false),
        Some(Page::Appearance),
        "Blinking cursor",
        "",
    )
    .portable()
    .profile()
    .keywords(&["blink", "flash", "caret"]),
    row(
        "scrollback_lines",
        Kind::int(0, 10_000_000),
        DefaultValue::Int(10_000),
        Some(Page::Terminal),
        "Scrollback lines",
        "How many lines you can scroll back through, 0 to 1,000,000",
    )
    .ui_range(0.0, 1_000_000.0)
    .portable()
    .profile()
    .keywords(&["history", "buffer", "scroll"]),
    row(
        "copy_on_select",
        Kind::Bool,
        DefaultValue::Bool(false),
        Some(Page::Terminal),
        "Copy selection to the clipboard automatically",
        "",
    )
    .portable()
    .profile()
    .keywords(&["clipboard", "copy", "selection", "paste"]),
    row(
        "default_shell",
        Kind::Text,
        DefaultValue::Unset,
        Some(Page::Shell),
        "Shell",
        "Leave empty to use the system default. Applies to this computer only",
    )
    .keywords(&["bash", "zsh", "powershell", "pwsh", "cmd", "program"]),
    row(
        "default_shell_args",
        Kind::TextList,
        DefaultValue::EmptyList,
        Some(Page::Shell),
        "Shell arguments",
        "Applies to this computer only",
    )
    .keywords(&["arguments", "flags", "login", "options"]),
    // Logging page: one stored row, `session_log`, holding these fields
    field(
        "session_log",
        "session_log.mode",
        "mode",
        Kind::Choice(LOG_MODES),
        DefaultValue::Text("off"),
        "New sessions",
        "A bookmark can override this",
    )
    .keywords(&["log", "record", "transcript", "text", "raw"]),
    field(
        "session_log",
        "session_log.timestamps",
        "timestamps",
        Kind::Bool,
        DefaultValue::Bool(false),
        "Time stamps",
        "Text logs: start each line with the time it arrived (UTC)",
    )
    .keywords(&["log", "time", "clock", "date"]),
    field(
        "session_log",
        "session_log.directory",
        "directory",
        Kind::Text,
        DefaultValue::Text(""),
        "Folder",
        "Leave empty to use NekoTerm's own logs folder",
    )
    .keywords(&["log", "folder", "path", "where"]),
    field(
        "session_log",
        "session_log.pattern",
        "pattern",
        Kind::Text,
        DefaultValue::Text(DEFAULT_LOG_PATTERN),
        "File name",
        "Use {date}, {time}, {host}, {title} and {kind} in the name",
    )
    .keywords(&["log", "file name", "template"]),
    field(
        "session_log",
        "session_log.rotate_mib",
        "rotate_mib",
        Kind::int(0, 100_000),
        DefaultValue::Int(10),
        "Rotate at (MiB)",
        "0 means never",
    )
    .keywords(&["log", "size", "limit", "rotation"]),
    field(
        "session_log",
        "session_log.keep",
        "keep",
        Kind::Int { min: 0, max: 1000 },
        DefaultValue::Int(5),
        "Rotated files kept",
        "At least 1 while rotation is on",
    )
    .keywords(&["log", "rotation", "old files", "backups"]),
    field(
        "session_log",
        "session_log.log_input",
        "log_input",
        Kind::Bool,
        DefaultValue::Bool(false),
        "Log what I type",
        "Also write my keystrokes to the log",
    )
    .secret()
    .keywords(&["log", "keystrokes", "typing", "password"]),
    // Keybindings page
    row(
        "keybindings",
        Kind::ChordMap,
        DefaultValue::EmptyMap,
        Some(Page::Keybindings),
        "Keybindings",
        "Your changes to the built-in keyboard shortcuts",
    )
    .portable()
    .keywords(&["shortcuts", "keys", "hotkeys", "chords", "bindings"]),
    // Security page
    row(
        "secret_backend",
        Kind::Choice(SECRET_BACKENDS),
        DefaultValue::Text("auto"),
        Some(Page::Secrets),
        "Storage",
        "Automatic prefers the system keychain and falls back to the built-in vault",
    )
    .secret()
    .keywords(&[
        "password",
        "passwords",
        "keychain",
        "vault",
        "credentials",
        "storage",
    ]),
    row(
        "auto_lock_minutes",
        Kind::int(0, 100_000),
        DefaultValue::Int(DEFAULT_AUTO_LOCK_MINUTES as i64),
        Some(Page::Secrets),
        "Auto-lock the vault after",
        "Minutes idle before the vault locks; 0 means never",
    )
    .ui_range(0.0, MAX_AUTO_LOCK_MINUTES as f64)
    .secret()
    .keywords(&["lock", "idle", "timeout", "password", "vault"]),
    // No control: decisions and window state
    row(
        "keychain_used",
        Kind::Bool,
        DefaultValue::Bool(false),
        None,
        "Has used the system keychain",
        "Whether saved passwords were really kept in the system keychain on this computer (not merely chosen); deleting a bookmark then also removes its keychain copies",
    )
    .secret(),
    row(
        "keychain_purge_pending",
        Kind::TextList,
        DefaultValue::EmptyList,
        None,
        "Old keychain copies not removed yet",
        "Saved passwords of deleted bookmarks that could not be removed from the system keychain yet",
    )
    .secret(),
    row(
        "secret_backend_resolved",
        Kind::Choice(RESOLVED_BACKENDS),
        DefaultValue::Unset,
        None,
        "Resolved secret storage",
        "The storage Automatic chose on this computer",
    )
    .secret(),
    row(
        "ui.sidebar_width",
        Kind::float(180.0, 100_000.0),
        DefaultValue::Absent(&DefaultValue::Float(260.0)),
        None,
        "Sidebar width",
        "Width of the bookmark sidebar",
    ),
    row(
        "ui.sidebar_visible",
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(true)),
        None,
        "Sidebar visible",
        "Whether the bookmark sidebar is shown",
    ),
    row(
        "ui.settings_width",
        Kind::float(0.0, 100_000.0),
        DefaultValue::Absent(&DefaultValue::Float(780.0)),
        None,
        "Settings width",
        "Width the Settings dialog was dragged to (absent: a default that follows the window)",
    ),
    row(
        "ui.settings_height",
        Kind::float(0.0, 100_000.0),
        DefaultValue::Absent(&DefaultValue::Float(589.0)),
        None,
        "Settings height",
        "Height the Settings dialog was dragged to (absent: a default that follows the window)",
    ),
    row(
        "ui.left_panel",
        Kind::Choice(LEFT_PANEL_MODES),
        DefaultValue::Absent(&DefaultValue::Text("bookmarks")),
        None,
        "Left panel view",
        "The older form of Left panel views: bookmarks, files, both (stacked) or quick_commands. When the two disagree this one wins (it was changed last)",
    ),
    row(
        "ui.left_views",
        Kind::Text,
        DefaultValue::Absent(&DefaultValue::Text("bookmarks")),
        None,
        "Left panel views",
        "The views the left panel shows, top to bottom (up to two of bookmarks, files (the Server view), local_files (This computer), recent, transfers, quick_commands, comma separated); an empty list means nothing on the left; the older Left panel view wins when it disagrees",
    ),
    row(
        "ui.left_split",
        Kind::Float { min: 0.0, max: 1.0 },
        DefaultValue::Absent(&DefaultValue::Float(0.4)),
        None,
        "Left panel split",
        "The bookmarks' share of the left panel when both are shown",
    ),
    row(
        "ui.right_views",
        Kind::Text,
        DefaultValue::Absent(&DefaultValue::Text("")),
        None,
        "Right panel views",
        "The views docked on the right side, top to bottom (up to two, the same names as Left panel views, comma separated); empty means nothing on the right; a view listed on both sides stays on the left",
    ),
    row(
        "ui.right_split",
        Kind::Float { min: 0.0, max: 1.0 },
        DefaultValue::Absent(&DefaultValue::Float(0.4)),
        None,
        "Right panel split",
        "The first view's share of the right side when two are stacked there",
    ),
    row(
        "ui.right_width",
        Kind::float(180.0, 100_000.0),
        DefaultValue::Absent(&DefaultValue::Float(260.0)),
        None,
        "Right panel width",
        "Width of the right side when views are docked there",
    ),
    row(
        "ui.view_windows",
        Kind::Text,
        DefaultValue::Absent(&DefaultValue::Text("")),
        None,
        "Views in own windows",
        "The views each shown in a window of their own (the same names as Left panel views, comma separated); empty means none; a view also listed on a side is docked there instead",
    ),
    row(
        "ui.view_window_bounds",
        Kind::Text,
        DefaultValue::Absent(&DefaultValue::Text("")),
        None,
        "View window places",
        "Where each view's own window was last, as name=x,y,width,height separated by semicolons; a place no longer on a screen is not used",
    ),
    row(
        "ui.rail_place",
        Kind::Choice(RAIL_PLACES),
        DefaultValue::Absent(&DefaultValue::Text("left")),
        None,
        "Side toolbar place",
        "Where the side toolbar (the Bookmarks, Server, This computer, Recent, Transfers and Quick commands buttons) is: attached to the left, right, top or bottom edge of every terminal window, or floating in a small window of its own; anything else means the left edge",
    ),
    row(
        "ui.rail_window_bounds",
        Kind::Text,
        DefaultValue::Absent(&DefaultValue::Text("")),
        None,
        "Side toolbar window place",
        "Where the floating side toolbar's window was last, as x,y; a place no longer on a screen is not used",
    ),
    row(
        "ui.main_window_bounds",
        Kind::Text,
        DefaultValue::Absent(&DefaultValue::Text("")),
        None,
        "Main window place",
        "Where the main terminal window was last (x,y,width,height, optionally with maximized); a place no longer on a screen is not used",
    ),
    row(
        "ui.files_side",
        Kind::Choice(FILES_SIDES),
        DefaultValue::Absent(&DefaultValue::Text("remote")),
        None,
        "Files view browsers",
        "Retired (the old Remote / Local / Both switch): read once at start to move an old layout to the Server and This computer views, then removed",
    ),
    row(
        "ui.files_split",
        Kind::Float { min: 0.0, max: 1.0 },
        DefaultValue::Absent(&DefaultValue::Float(0.5)),
        None,
        "Files view split",
        "The upper browser's share of the height when Server and This computer are stacked",
    ),
    row(
        "ui.files_split_side_by_side",
        Kind::Float { min: 0.0, max: 1.0 },
        DefaultValue::Absent(&DefaultValue::Float(0.5)),
        None,
        "Files view split side by side",
        "The left browser's share of the width when Server and This computer are side by side",
    ),
    row(
        "ui.files_arrange",
        Kind::Choice(FILES_ARRANGES),
        DefaultValue::Absent(&DefaultValue::Text("stacked")),
        None,
        "Files view layout",
        "With Server and This computer shown together: stacked (in the order of the views) or side by side; kept while the two are apart, and used for the side that holds them when that side has no layout of its own for them (Left panel layout, Right panel layout)",
    ),
    row(
        "ui.left_arrange",
        Kind::Text,
        DefaultValue::Absent(&DefaultValue::Text("stacked")),
        None,
        "Left panel layout",
        "How the two places on the left side sit: stacked (the first above the second) or side by side (the first left of the second), written with the places it was chosen for after a colon (side_by_side:bookmarks,files; a bare stacked or side_by_side counts for any places); ignored with one place, or when the side holds other places",
    ),
    row(
        "ui.right_arrange",
        Kind::Text,
        DefaultValue::Absent(&DefaultValue::Text("stacked")),
        None,
        "Right panel layout",
        "How the two places on the right side sit, as Left panel layout",
    ),
    row(
        "ui.left_beside_split",
        Kind::Float { min: 0.0, max: 1.0 },
        DefaultValue::Absent(&DefaultValue::Float(0.5)),
        None,
        "Left panel split side by side",
        "The left place's share of the left side's width when its two places sit side by side (Server with This computer use Files view split side by side)",
    ),
    row(
        "ui.right_beside_split",
        Kind::Float { min: 0.0, max: 1.0 },
        DefaultValue::Absent(&DefaultValue::Float(0.5)),
        None,
        "Right panel split side by side",
        "The left place's share of the right side's width when its two places sit side by side",
    ),
    row(
        "ui.bottom_views",
        Kind::Text,
        DefaultValue::Absent(&DefaultValue::Text("")),
        None,
        "Bottom dock views",
        "The views docked along the bottom of the window, left to right (up to two places, the same names as Left panel views, comma separated); empty means nothing there; a view also listed on a side stays on that side",
    ),
    row(
        "ui.bottom_beside_split",
        Kind::Float { min: 0.0, max: 1.0 },
        DefaultValue::Absent(&DefaultValue::Float(0.5)),
        None,
        "Bottom dock split",
        "The left place's share of the bottom dock's width when it holds two places (they always sit side by side there)",
    ),
    row(
        "ui.bottom_split",
        Kind::Float { min: 0.0, max: 1.0 },
        DefaultValue::Absent(&DefaultValue::Float(0.4)),
        None,
        "Bottom dock stacked split",
        "The upper place's share of the bottom dock's height when a window too narrow for side by side draws its two places one above the other",
    ),
    row(
        "ui.bottom_height",
        Kind::float(120.0, 100_000.0),
        DefaultValue::Absent(&DefaultValue::Float(240.0)),
        None,
        "Bottom dock height",
        "Height of the bottom dock when views are docked there; a window too short for it draws it lower",
    ),
    row(
        "ui.panel_memory",
        Kind::Text,
        DefaultValue::Absent(&DefaultValue::Text("")),
        None,
        "Panel memory",
        "Internal, versioned: where the Files icon hid the file views, the file views closed by the user, each view's last side, and the widths the sides had before they were widened for two places side by side. Written with the sides; anything this version cannot read counts as nothing remembered",
    ),
    row(
        "ui.files_follow_terminal",
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(false)),
        None,
        "Files view follows the terminal",
        "The docked remote browser goes to the folder the active SSH terminal's shell reports",
    ),
    row(
        "ui.expanded_groups",
        Kind::TextList,
        DefaultValue::Absent(&DefaultValue::EmptyList),
        None,
        "Expanded sidebar groups",
        "Which bookmark groups are open in the sidebar",
    ),
    row(
        "ui.confirmed_bindings",
        Kind::TextList,
        DefaultValue::Absent(&DefaultValue::EmptyList),
        None,
        "Confirmed keyboard shortcuts",
        "Imported keyboard shortcuts you allowed to open a bookmark",
    )
    .secret(),
    row(
        "ui.shell_integration_hint_shown",
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(false)),
        None,
        "Shell integration hint shown",
        "The one-time hint that points at the shell integration setup was shown. Absent means not yet",
    ),
    row(
        "ui.trusted_x11_hosts",
        Kind::TextList,
        DefaultValue::Absent(&DefaultValue::EmptyList),
        None,
        "Hosts allowed trusted X11 forwarding",
        "records of host keys the user allowed to get trusted X11 forwarding (full access to the local X session)",
    )
    .secret(),
    row(
        "ui.rdp_cert_pins",
        Kind::TextList,
        DefaultValue::Absent(&DefaultValue::EmptyList),
        None,
        "Pinned certificates (RDP, VNC)",
        "records of the certificate fingerprint pinned for each RDP or VNC host and port (accepted self-signed certificates, trust on first use)",
    )
    .secret(),
    row(
        "ui.rdp_last_security",
        Kind::TextList,
        DefaultValue::Absent(&DefaultValue::EmptyList),
        None,
        "Last RDP security per bookmark",
        "records of the security (NLA or plain TLS) each RDP bookmark negotiated at its host and port last, used to say once when a session gets plain TLS after using NLA",
    )
    .secret(),
    row(
        "ui.trusted_agent_hosts",
        Kind::TextList,
        DefaultValue::Absent(&DefaultValue::EmptyList),
        None,
        "Hosts allowed SSH agent forwarding",
        "records of host keys the user allowed to receive SSH agent forwarding",
    )
    .secret(),
    row(
        "last_run_version",
        Kind::Text,
        DefaultValue::Unset,
        None,
        "Last version run",
        "The version of NekoTerm that ran last; decides whether the What's new tab opens by itself",
    ),
    row(
        "ui.welcome_shown",
        Kind::Bool,
        DefaultValue::Absent(&DefaultValue::Bool(false)),
        None,
        "Welcome tab shown",
        "Whether the first-run welcome tab has been shown on this computer",
    ),
    row(
        "default_profile_id",
        Kind::Text,
        DefaultValue::Unset,
        None,
        "Default profile",
        "The profile local tabs and bookmarks that name none use; this computer only",
    ),
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::BackendKind;
    use crate::settings::{CursorStyle, SecretBackendChoice, UpdateChannel, PORTABLE_SETTINGS};
    use crate::stream_model::{LogKind, LogSettings};
    use std::collections::BTreeSet;

    #[test]
    fn the_two_toolbars_have_one_name_each_everywhere() {
        // The icon rail is the side toolbar and the optional bar below the tabs is the top
        // toolbar: no row calls the rail a "view toolbar" or the top bar just "Toolbar".
        for s in all() {
            for t in [s.title, s.description] {
                assert!(!t.to_lowercase().contains("view toolbar"), "{}: {t}", s.key);
            }
        }
        assert_eq!(find("ui.toolbar").map(|s| s.title), Some("Top toolbar"));
        for key in ["ui.rail_labels", "ui.rail_place", "ui.rail_window_bounds"] {
            let t = find(key).map(|s| s.title).unwrap_or_default();
            assert!(
                t.contains("side toolbar") || t.contains("Side toolbar"),
                "{key}: {t}"
            );
        }
    }

    #[test]
    fn pack_pictures_are_recognised_by_shape_only() {
        for ok in ["builtin:aurora", "builtin:a-b_1", " builtin:dawn "] {
            assert!(is_builtin_picture(ok), "{ok}");
        }
        for bad in [
            "",
            "builtin:",
            "builtin:Aurora",
            "builtin:../x",
            "builtin:a b",
            "/pics/builtin:aurora",
            "Builtin:aurora",
            "builtin:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ] {
            assert!(!is_builtin_picture(bad), "{bad}");
        }
        // The picture setting is still a machine-local path for anything else.
        assert!(find("ui.bg_image").unwrap().local_path);
    }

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
    fn the_window_tint_is_an_optional_hex_colour() {
        let t = find(WINDOW_TINT_KEY).expect("registered");
        assert!(matches!(t.kind, Kind::Text));
        assert_eq!(t.page, Some(Page::Background));
        assert_eq!(t.default.effective_json(), json!(""));
        assert!(!t.portable);
        for ok in [json!(""), json!("#1e1e2e"), json!("#ABCDEF"), Value::Null] {
            assert!(t.check_value(&ok), "{ok}");
        }
        for bad in [
            json!("1e1e2e"),
            json!("#123"),
            json!("#12345g"),
            json!(" #123456"),
            json!("#1234567"),
            json!("red"),
            json!("#+12345"),
            json!(3),
            json!(["#123456"]),
        ] {
            assert!(!t.check_value(&bad), "{bad}");
        }
        let mut m = defaults_map();
        m.insert(WINDOW_TINT_KEY.into(), json!("nope"));
        assert!(validate_map(&m).is_err());
        m.insert(WINDOW_TINT_KEY.into(), json!("#102030"));
        assert!(validate_map(&m).is_ok());
    }

    #[test]
    fn searching_tint_or_colour_finds_the_window_tint() {
        for q in ["tint", "colour", "color", "Window tint"] {
            assert!(search(q).iter().any(|i| i.key == WINDOW_TINT_KEY), "{q}");
        }
    }

    #[test]
    fn the_paste_question_setting_is_registered_on_the_terminal_page() {
        let s = find("ui.paste_confirm").expect("registered");
        assert!(matches!(s.kind, Kind::Bool));
        // Absent means on: the question is asked until the owner turns it off.
        assert_eq!(s.default.effective_json(), Value::Bool(true));
        assert_eq!(s.page, Some(Page::Terminal));
        assert!(!s.title.is_empty() && s.description.contains("line"));
    }

    #[test]
    fn prod_shield_settings_are_registered_and_validated() {
        let fw = find("ui.prod_shield_firewall").expect("firewall registered");
        assert!(matches!(fw.kind, Kind::Bool));
        assert_eq!(fw.default.effective_json(), json!(true));
        assert_eq!(fw.page, Some(Page::Connections));
        assert!(fw.check_value(&Value::Null));
        assert!(fw.check_value(&json!(false)));
        assert!(!fw.check_value(&json!("yes")));

        let rules = find("ui.prod_shield_custom_rules").expect("custom rules registered");
        assert!(matches!(rules.kind, Kind::TextList));
        assert_eq!(rules.default.effective_json(), json!([]));
        assert_eq!(rules.page, Some(Page::Connections));
        assert!(rules.check_value(&Value::Null));
        assert!(rules.check_value(&json!([])));
        assert!(rules.check_value(&json!(["redis-cli flushall", "dropdb"])));
        assert!(!rules.check_value(&json!([""])));
        assert!(!rules.check_value(&json!(["   "])));
        assert!(!rules.check_value(&json!(["bad\nrule"])));
        assert!(!rules.check_value(&json!(["bad\x07rule"])));
        let long_rule = "a".repeat(201);
        assert!(!rules.check_value(&json!([long_rule])));
        let max_rule = "a".repeat(200);
        assert!(rules.check_value(&json!([max_rule])));
        let ok_64: Vec<String> = (0..64).map(|i| format!("rule-{i}")).collect();
        assert!(rules.check_value(&json!(ok_64)));
        let too_many: Vec<String> = (0..65).map(|i| format!("rule-{i}")).collect();
        assert!(!rules.check_value(&json!(too_many)));

        let guard = find("ui.prod_shield_broadcast_guard").expect("broadcast guard registered");
        assert_eq!(guard.default.effective_json(), json!("confirm"));
        assert_eq!(guard.page, Some(Page::Connections));
        assert!(guard.check_value(&Value::Null));
        assert!(guard.check_value(&json!("confirm")));
        assert!(guard.check_value(&json!("block")));
        assert!(guard.check_value(&json!("off")));
        assert!(!guard.check_value(&json!("allow")));

        let sftp = find("ui.prod_shield_sftp_lock").expect("sftp lock registered");
        assert!(matches!(sftp.kind, Kind::Bool));
        assert_eq!(sftp.default.effective_json(), json!(true));
        assert_eq!(sftp.page, Some(Page::Connections));
        assert!(sftp.check_value(&Value::Null));
        assert!(sftp.check_value(&json!(false)));
    }

    #[test]
    fn the_bell_setting_is_registered_with_valid_choices() {
        let s = find("ui.bell").expect("registered");
        assert_eq!(s.default.effective_json(), json!("visual"));
        assert_eq!(s.default.to_json(), Value::Null);
        assert_eq!(s.page, Some(Page::Terminal));
        let Kind::Choice(choices) = &s.kind else {
            panic!("ui.bell must be a Choice");
        };
        let values: Vec<&str> = choices.iter().map(|c| c.value).collect();
        assert_eq!(values, ["off", "visual", "audible"]);
        assert!(s.check_value(&Value::Null));
        assert!(s.check_value(&json!("off")));
        assert!(s.check_value(&json!("visual")));
        assert!(s.check_value(&json!("audible")));
        assert!(!s.check_value(&json!("loud")));
        assert!(!s.check_value(&json!(42)));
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
        assert_eq!(eff("ui.window_backdrop"), json!("acrylic"));
        assert_eq!(eff("ui.window_opacity"), json!(100));
        assert_eq!(eff("ui.bg_image_dim"), json!(60));
        assert_eq!(eff("ui.expanded_groups"), json!([]));
        assert_eq!(eff("ui.confirmed_bindings"), json!([]));
        assert_eq!(eff("ui.osc52"), json!("write"));
        assert_eq!(eff("ui.notifications"), json!("background"));
        assert_eq!(eff("ui.font_ligatures"), json!(false));
        assert_eq!(eff("default_shell"), Value::Null);
    }

    #[test]
    fn osc52_and_notifications_are_on_the_terminal_page_ligatures_on_appearance() {
        let osc = find("ui.osc52").expect("ui.osc52 registered");
        assert_eq!(osc.page, Some(Page::Terminal));
        assert!(osc.check_value(&json!("off")));
        assert!(osc.check_value(&json!("write")));
        assert!(!osc.check_value(&json!("read")));

        let notif = find("ui.notifications").expect("ui.notifications registered");
        assert_eq!(notif.page, Some(Page::Terminal));
        assert!(notif.check_value(&json!("off")));
        assert!(notif.check_value(&json!("background")));
        assert!(notif.check_value(&json!("always")));
        assert!(!notif.check_value(&json!("never")));

        let lig = find("ui.font_ligatures").expect("ui.font_ligatures registered");
        assert_eq!(lig.page, Some(Page::Appearance));
        assert!(lig.scopes.contains(&Scope::Profile));
        assert!(matches!(lig.kind, Kind::Bool));
        assert_eq!(lig.default.effective_json(), json!(false));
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
            "update_channel",
            &[
                UpdateChannel::Follow,
                UpdateChannel::Stable,
                UpdateChannel::Rc,
            ],
            |v| match v {
                UpdateChannel::Follow => 0,
                UpdateChannel::Stable => 1,
                UpdateChannel::Rc => 2,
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

#[cfg(test)]
#[allow(clippy::field_reassign_with_default)]
mod search_reset_tests {
    use super::*;

    fn keys(q: &str) -> Vec<&'static str> {
        search(q).iter().map(|i| i.key).collect()
    }

    fn info(key: &str) -> &'static SettingInfo {
        find(key).expect("registered")
    }

    #[test]
    fn search_matches_title_keyword_and_description_case_insensitively() {
        assert_eq!(keys("Font size")[0], "font_size");
        assert_eq!(keys("FONT SIZE")[0], "font_size");
        assert_eq!(keys("transparent")[0], "ui.window_opacity");
        assert_eq!(keys("TRANSPARENT")[0], "ui.window_opacity");
        assert!(keys("rotation").contains(&"session_log.keep"));
        assert!(keys("font zzzz").is_empty());
        assert!(keys("   ").is_empty());
        assert!(keys("nonexistentthing").is_empty());
    }

    #[test]
    fn search_ranks_title_above_keyword_above_description() {
        // Keyword-only hits keep the registry order.
        assert_eq!(keys("caret"), vec!["cursor_style", "cursor_blink"]);
        // A title word beats a keyword or description hit.
        assert_eq!(keys("shell")[0], "default_shell");
        assert_eq!(keys("backdrop")[0], "ui.window_backdrop");
        // Every word has to match.
        assert_eq!(keys("log kept"), vec!["session_log.keep"]);
        // "vault" is a title word of the auto-lock row and only a keyword of the storage row,
        // which comes first in the registry: the title match wins.
        let k = keys("vault");
        assert_eq!(k, vec!["auto_lock_minutes", "secret_backend"]);
    }

    #[test]
    fn panel_memory_accepts_only_a_short_printable_word() {
        let i = find("ui.panel_memory").expect("registered");
        assert!(i.check_value(&json!("v1;s=LLLLLL;c=0;h=0;a=sss;k=-,-,-,-,-,-;w=-,-")));
        assert!(i.check_value(&json!("")));
        assert!(!i.check_value(&json!(3)));
        assert!(!i.check_value(&json!("a b")));
        assert!(!i.check_value(&json!("x".repeat(513))));
    }

    #[test]
    fn search_skips_settings_without_a_control() {
        // The sidebar width, its visibility and the open groups have no control: only the chrome
        // opacity row (whose title names the sidebar) and the view toolbar's names row (a
        // keyword) are found; the toolbar's place and window rows have no control either.
        assert_eq!(keys("sidebar"), vec!["ui.chrome_opacity", "ui.rail_labels"]);
        assert!(!keys("toolbar").contains(&"ui.rail_place"));
        assert!(!keys("toolbar").contains(&"ui.rail_window_bounds"));
        assert!(!keys("resolved").contains(&"secret_backend_resolved"));
    }

    #[test]
    fn default_detection_for_each_kind() {
        let mut s = AppSettings::default();
        for i in all().iter().filter(|i| i.page.is_some()) {
            assert!(!i.is_changed(&s), "{} changed on defaults", i.key);
        }
        s.cursor_blink = true;
        assert!(info("cursor_blink").is_changed(&s), "bool");
        s.scrollback_lines = 5;
        assert!(info("scrollback_lines").is_changed(&s), "int");
        s.font_size = 14.0;
        assert!(!info("font_size").is_changed(&s), "float equal to default");
        s.font_size = 15.5;
        assert!(info("font_size").is_changed(&s), "float");
        s.default_shell = Some("x".into());
        assert!(info("default_shell").is_changed(&s), "text");
        s.default_shell = None;
        assert!(!info("default_shell").is_changed(&s), "unset option");
        s.cursor_style = crate::settings::CursorStyle::Beam;
        assert!(info("cursor_style").is_changed(&s), "choice");
        s.default_shell_args = vec!["-l".into()];
        assert!(info("default_shell_args").is_changed(&s), "list");
        s.keybindings.insert("a".into(), "b".into());
        assert!(info("keybindings").is_changed(&s), "chord map");
        s.session_log.keep = 9;
        assert!(info("session_log.keep").is_changed(&s), "grouped field");
        assert!(!info("session_log.rotate_mib").is_changed(&s));
        // An extra: absent is the default, and so is a stored value equal to the effective one.
        let mut e = AppSettings::default();
        let b = info("ui.window_backdrop");
        assert!(!b.is_changed(&e));
        e.extra
            .insert("ui.window_backdrop".into(), json!("acrylic"));
        assert!(!b.is_changed(&e));
        e.extra.insert("ui.window_backdrop".into(), json!("mica"));
        assert!(b.is_changed(&e));
    }

    #[test]
    fn reset_of_a_typed_field_and_a_grouped_field() {
        let mut s = AppSettings::default();
        s.scrollback_lines = 5;
        s.default_shell = Some("zsh".into());
        s.session_log.keep = 9;
        s.session_log.log_input = true;
        assert!(info("scrollback_lines").reset(&mut s));
        assert_eq!(s.scrollback_lines, 10_000);
        assert!(info("default_shell").reset(&mut s));
        assert_eq!(s.default_shell, None);
        assert!(info("session_log.keep").reset(&mut s));
        assert_eq!(s.session_log.keep, 5);
        assert!(s.session_log.log_input, "a sibling field is untouched");
    }

    #[test]
    fn reset_of_an_extra_removes_the_key() {
        let mut s = AppSettings::default();
        s.extra
            .insert("ui.window_backdrop".into(), json!("acrylic"));
        s.extra.insert("ui.sidebar_width".into(), json!(300.0));
        assert!(info("ui.window_backdrop").reset(&mut s));
        assert!(!s.extra.contains_key("ui.window_backdrop"));
        assert!(s.extra.contains_key("ui.sidebar_width"), "other keys stay");
    }

    #[test]
    fn some_settings_are_not_resettable() {
        assert!(!info("keybindings").is_resettable());
        assert!(!info("secret_backend").is_resettable());
        assert!(!info("ui.sidebar_width").is_resettable());
        assert!(info("font_size").is_resettable());
    }

    #[test]
    fn revert_restores_the_exact_prior_values() {
        let mut before = AppSettings::default();
        before.font_size = 12.0;
        before.default_shell = Some("fish".into());
        before
            .extra
            .insert("ui.window_backdrop".into(), json!("mica"));
        before.keybindings.insert("new_tab".into(), "alt-1".into());
        let mut now = before.clone();
        now.font_size = 20.0;
        now.default_shell = None;
        now.session_log.keep = 2;
        now.extra.remove("ui.window_backdrop");
        now.extra.insert("ui.sidebar_width".into(), json!(400.0));
        now.keybindings.insert("close_tab".into(), "alt-2".into());
        let plan = changed_between(&before, &now);
        let mut names: Vec<_> = plan.iter().map(|i| i.key).collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                "default_shell",
                "font_size",
                "session_log.keep",
                "ui.window_backdrop"
            ]
        );
        let mut target = now.clone();
        assert_eq!(restore(&plan, &before, &mut target), 4);
        assert_eq!(target.font_size, 12.0);
        assert_eq!(target.default_shell.as_deref(), Some("fish"));
        assert_eq!(target.session_log.keep, before.session_log.keep);
        assert_eq!(target.extra["ui.window_backdrop"], json!("mica"));
        assert_eq!(
            target.extra["ui.sidebar_width"],
            json!(400.0),
            "no control: left alone"
        );
        assert!(
            target.keybindings.contains_key("close_tab"),
            "bindings: left alone"
        );
    }

    #[test]
    fn revert_removes_an_extra_that_was_absent_and_writes_nothing_when_unchanged() {
        let before = AppSettings::default();
        let mut now = before.clone();
        assert!(changed_between(&before, &now).is_empty());
        let mut t = now.clone();
        assert_eq!(restore(&changed_between(&before, &now), &before, &mut t), 0);
        assert_eq!(t, now);
        now.extra.insert("ui.window_backdrop".into(), json!("mica"));
        let plan = changed_between(&before, &now);
        assert_eq!(plan.len(), 1);
        restore(&plan, &before, &mut now);
        assert!(now.extra.is_empty());
        assert_eq!(now, before);
    }

    #[test]
    fn toolbar_setting_validates_changes_and_resets() {
        let mut s = AppSettings::default();
        let row = info(crate::toolbar::SETTING_KEY);
        assert!(!row.is_changed(&s));
        assert!(row.is_resettable());
        assert!(row
            .check_value(&serde_json::to_value(crate::toolbar::ToolbarConfig::default()).unwrap()));
        assert!(!row.check_value(&json!({"version": 1, "position": "bottom"})));

        let tb = crate::toolbar::ToolbarConfig {
            position: crate::toolbar::ToolbarPosition::Top,
            ..Default::default()
        };
        crate::toolbar::save_to_settings(&mut s, &tb);
        assert!(row.is_changed(&s));
        assert!(row.reset(&mut s));
        assert!(!row.is_changed(&s));
    }

    #[test]
    fn ssh_reliability_and_connection_defaults_are_registered() {
        let ar = find("ui.auto_reconnect").expect("ui.auto_reconnect");
        assert!(matches!(ar.kind, Kind::Bool));
        assert_eq!(ar.default.effective_json(), json!(false));
        assert_eq!(ar.page, Some(Page::Connections));
        assert!(ar.check_value(&json!(true)));
        assert!(!ar.check_value(&json!(1)));

        let ct = find("ui.ssh_connect_timeout_secs").expect("ui.ssh_connect_timeout_secs");
        assert!(matches!(ct.kind, Kind::Int { min: 5, max: 120 }));
        assert_eq!(ct.default.effective_json(), json!(15));
        assert_eq!(ct.page, Some(Page::Connections));
        assert!(ct.check_value(&json!(5)));
        assert!(ct.check_value(&json!(120)));
        assert!(!ct.check_value(&json!(4)));
        assert!(!ct.check_value(&json!(121)));

        let ka = find("ui.ssh_keepalive_secs").expect("ui.ssh_keepalive_secs");
        assert!(matches!(ka.kind, Kind::Int { min: 0, max: 300 }));
        assert_eq!(ka.default.effective_json(), json!(30));
        assert_eq!(ka.page, Some(Page::Connections));
        assert!(ka.check_value(&json!(0)));
        assert!(ka.check_value(&json!(300)));
        assert!(!ka.check_value(&json!(-1)));
        assert!(!ka.check_value(&json!(301)));
    }

    #[test]
    fn prod_shield_safety_rails_are_not_exchanged_while_custom_rules_are() {
        // Safety-rail toggles stay machine-local so an untrusted import cannot silently disable
        // Prod Shield protections.
        assert!(!crate::settings::is_exchanged("ui.prod_shield_firewall"));
        assert!(!crate::settings::is_exchanged(
            "ui.prod_shield_broadcast_guard"
        ));
        assert!(!crate::settings::is_exchanged("ui.prod_shield_sftp_lock"));
        // Custom rules only tighten matching and remain exchangeable (validated by registry).
        assert!(crate::settings::is_exchanged("ui.prod_shield_custom_rules"));
    }

    #[test]
    fn tmux_cc_mode_setting_is_registered_and_validated() {
        let s = find("ui.tmux_cc_mode").expect("ui.tmux_cc_mode registered");
        assert_eq!(s.default.effective_json(), json!("ask"));
        assert_eq!(s.default.to_json(), Value::Null);
        assert_eq!(s.page, Some(Page::Terminal));
        assert!(s.is_resettable());
        // Machine-local so an untrusted import cannot silently flip Ask -> Auto.
        assert!(!s.portable);
        assert!(!crate::settings::is_exchanged("ui.tmux_cc_mode"));

        let Kind::Choice(choices) = &s.kind else {
            panic!("ui.tmux_cc_mode must be a Choice");
        };
        let values: Vec<&str> = choices.iter().map(|c| c.value).collect();
        assert_eq!(values, ["off", "ask", "auto"]);

        assert!(s.check_value(&Value::Null));
        assert!(s.check_value(&json!("off")));
        assert!(s.check_value(&json!("ask")));
        assert!(s.check_value(&json!("auto")));
        assert!(!s.check_value(&json!("always")));
        assert!(!s.check_value(&json!(true)));
        assert!(!s.check_value(&json!(1)));

        let mut app = AppSettings::default();
        assert!(!s.is_changed(&app));
        app.extra.insert("ui.tmux_cc_mode".into(), json!("auto"));
        assert!(s.is_changed(&app));
        assert!(s.reset(&mut app));
        assert!(!s.is_changed(&app));
        assert!(!app.extra.contains_key("ui.tmux_cc_mode"));
    }

    #[test]
    fn host_discovery_settings_are_registered_validated_and_machine_local() {
        let keys_and_defaults: [(&str, Value); 18] = [
            ("ui.discovery_tailscale", json!(true)),
            ("ui.discovery_local_vms", json!(true)),
            ("ui.discovery_aws_ec2", json!(false)),
            ("ui.discovery_aws_ssm", json!(false)),
            ("ui.discovery_aws_profile", json!("")),
            ("ui.discovery_aws_region", json!("")),
            ("ui.discovery_gcp", json!(false)),
            ("ui.discovery_gcp_project", json!("")),
            ("ui.discovery_gcp_zone", json!("")),
            ("ui.discovery_azure", json!(false)),
            ("ui.discovery_azure_subscription", json!("")),
            ("ui.discovery_azure_resource_group", json!("")),
            ("ui.discovery_ansible", json!(false)),
            ("ui.discovery_ansible_paths", json!([])),
            ("ui.discovery_proxmox", json!(false)),
            ("ui.discovery_proxmox_url", json!("")),
            ("ui.discovery_netbox", json!(false)),
            ("ui.discovery_netbox_url", json!("")),
        ];
        for (key, expected_default) in &keys_and_defaults {
            let info = find(key).unwrap_or_else(|| panic!("{key} must be registered"));
            assert_eq!(info.page, Some(Page::Connections), "{key} page");
            assert!(!info.portable, "{key} must not be portable");
            assert!(
                !crate::settings::is_exchanged(key),
                "{key} must never be exchanged on import/export"
            );
            assert_eq!(info.default.effective_json(), *expected_default, "{key}");
            assert!(info.check_value(&Value::Null), "{key} accepts null");
            assert!(
                info.check_value(expected_default),
                "{key} accepts effective default"
            );
        }

        for key in ["ui.discovery_aws_profile", "ui.discovery_aws_region"] {
            let info = find(key).unwrap();
            assert!(info.check_value(&json!("")));
            assert!(info.check_value(&json!("prod-ops_1.0")));
            assert!(info.check_value(&json!("us-west-2")));
            assert!(!info.check_value(&json!("-leading-dash")));
            assert!(!info.check_value(&json!("has space")));
            assert!(!info.check_value(&json!("bad;cmd")));
            assert!(!info.check_value(&json!("a".repeat(65))));
            assert!(!info.check_value(&json!(42)));
        }

        let gcp_proj = find("ui.discovery_gcp_project").unwrap();
        assert!(gcp_proj.check_value(&json!("my-proj:123")));
        assert!(!gcp_proj.check_value(&json!("-bad")));
        assert!(!gcp_proj.check_value(&json!("a b")));

        let gcp_zone = find("ui.discovery_gcp_zone").unwrap();
        assert!(gcp_zone.check_value(&json!("us-central1-a")));
        assert!(!gcp_zone.check_value(&json!("US-CENTRAL1-A")));

        let az_rg = find("ui.discovery_azure_resource_group").unwrap();
        assert!(az_rg.check_value(&json!("prod-rg_01")));
        assert!(!az_rg.check_value(&json!("rg(1)")));

        for url_key in ["ui.discovery_proxmox_url", "ui.discovery_netbox_url"] {
            let info = find(url_key).unwrap();
            assert!(info.check_value(&json!("")));
            assert!(info.check_value(&json!("https://pve.example.com:8006")));
            assert!(info.check_value(&json!("http://127.0.0.1:8080")));
            assert!(!info.check_value(&json!("http://remote.example.com")));
            assert!(!info.check_value(&json!("https://user:pass@remote.example.com")));
            assert!(!info.check_value(&json!("https://remote.example.com?q=1")));
        }

        let ans_paths = find("ui.discovery_ansible_paths").unwrap();
        assert!(ans_paths.check_value(&json!(["/etc/ansible/hosts"])));
        assert!(!ans_paths.check_value(&json!(["/bad\0path"])));
    }

    #[test]
    fn mcp_bridge_mode_is_registered_machine_local_and_validated() {
        let s = find(MCP_BRIDGE_MODE_KEY).expect("ui.mcp_bridge_mode registered");
        assert_eq!(s.default.effective_json(), json!("off"));
        assert_eq!(s.default.to_json(), Value::Null);
        assert_eq!(s.page, Some(Page::Ai));
        assert!(s.is_resettable());
        assert!(s.secret_adjacent);
        assert!(!s.portable);
        assert!(!crate::settings::is_exchanged(MCP_BRIDGE_MODE_KEY));

        let Kind::Choice(choices) = &s.kind else {
            panic!("ui.mcp_bridge_mode must be a Choice");
        };
        let values: Vec<&str> = choices.iter().map(|c| c.value).collect();
        assert_eq!(values, ["off", "read", "act"]);

        assert!(s.check_value(&Value::Null));
        assert!(s.check_value(&json!("off")));
        assert!(s.check_value(&json!("read")));
        assert!(s.check_value(&json!("act")));
        assert!(!s.check_value(&json!("write")));
        assert!(!s.check_value(&json!(true)));

        let mut app = AppSettings::default();
        assert!(!s.is_changed(&app));
        app.extra.insert(MCP_BRIDGE_MODE_KEY.into(), json!("read"));
        assert!(s.is_changed(&app));
        assert!(s.reset(&mut app));
        assert!(!s.is_changed(&app));
        assert!(!app.extra.contains_key(MCP_BRIDGE_MODE_KEY));
    }

    #[test]
    fn mcp_bridge_optional_module_toggles_are_machine_local_and_default_false() {
        for key in [
            MCP_BRIDGE_SFTP_READ_KEY,
            MCP_BRIDGE_OPS_META_KEY,
            MCP_BRIDGE_RESOURCES_KEY,
            MCP_BRIDGE_BLOCK_PROD_ACT_KEY,
            MCP_BRIDGE_SEND_TO_PANE_KEY,
            MCP_BRIDGE_SFTP_WRITE_KEY,
        ] {
            let s = find(key).unwrap_or_else(|| panic!("{key} must be registered"));
            assert_eq!(s.kind, Kind::Bool, "{key}");
            assert_eq!(s.default.effective_json(), json!(false), "{key}");
            assert_eq!(s.default.to_json(), Value::Null, "{key}");
            assert_eq!(s.page, Some(Page::Ai), "{key}");
            assert!(s.is_resettable(), "{key}");
            assert!(s.secret_adjacent, "{key}");
            assert!(!s.portable, "{key}");
            assert!(!crate::settings::is_exchanged(key), "{key}");

            assert!(s.check_value(&Value::Null), "{key}");
            assert!(s.check_value(&json!(false)), "{key}");
            assert!(s.check_value(&json!(true)), "{key}");
            assert!(!s.check_value(&json!("true")), "{key}");
            assert!(!s.check_value(&json!(1)), "{key}");

            let mut app = AppSettings::default();
            assert!(!s.is_changed(&app), "{key}");
            app.extra.insert(key.into(), json!(true));
            assert!(s.is_changed(&app), "{key}");
            assert!(s.reset(&mut app), "{key}");
            assert!(!s.is_changed(&app), "{key}");
            assert!(!app.extra.contains_key(key), "{key}");
        }
    }

    #[test]
    fn visor_tray_and_accessibility_settings_are_registered_and_validated() {
        let ve = find("ui.visor_enabled").expect("ui.visor_enabled");
        assert_eq!(ve.kind, Kind::Bool);
        assert_eq!(ve.default.effective_json(), json!(false));
        assert_eq!(ve.page, Some(Page::Window));
        assert!(!ve.portable);

        let vh = find("ui.visor_height_pct").expect("ui.visor_height_pct");
        assert_eq!(vh.kind, Kind::Int { min: 20, max: 90 });
        assert_eq!(vh.default.effective_json(), json!(45));
        assert_eq!(vh.page, Some(Page::Window));
        assert!(vh.check_value(&json!(20)));
        assert!(vh.check_value(&json!(90)));
        assert!(!vh.check_value(&json!(19)));
        assert!(!vh.check_value(&json!(91)));

        let mt = find("ui.minimize_to_tray").expect("ui.minimize_to_tray");
        assert_eq!(mt.kind, Kind::Bool);
        assert_eq!(mt.default.effective_json(), json!(false));
        assert_eq!(mt.page, Some(Page::Window));
        assert!(!mt.portable);

        for key in ["ui.reduced_motion", "ui.high_contrast"] {
            let s = find(key).unwrap_or_else(|| panic!("{key} registered"));
            assert_eq!(s.page, Some(Page::Appearance));
            assert_eq!(s.default.effective_json(), json!("auto"));
            assert!(s.check_value(&Value::Null));
            assert!(s.check_value(&json!("auto")));
            assert!(s.check_value(&json!("on")));
            assert!(s.check_value(&json!("off")));
            assert!(!s.check_value(&json!("always")));
        }

        let fr = find("ui.always_show_focus_ring").expect("ui.always_show_focus_ring");
        assert_eq!(fr.kind, Kind::Bool);
        assert_eq!(fr.default.effective_json(), json!(false));
        assert_eq!(fr.page, Some(Page::Appearance));
    }
}
