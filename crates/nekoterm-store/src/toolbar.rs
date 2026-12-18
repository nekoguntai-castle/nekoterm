//! Customizable global toolbar configuration (`ui.toolbar`), UI-free and strictly bounded.
//!
//! Stored in [`AppSettings::extra`] under [`SETTING_KEY`] so it requires no schema migration and
//! is exchanged via [`crate::exchange`]. Unknown action strings in [`ToolbarItemKind::Button`] are
//! preserved verbatim on load/save so configurations from newer builds degrade to "Unavailable"
//! rather than losing user buttons.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::settings::AppSettings;
use crate::util::{has_control_chars, is_unsafe_id_char, new_id, valid_id};

/// Settings key in `AppSettings::extra`.
pub const SETTING_KEY: &str = "ui.toolbar";

/// Current schema version of [`ToolbarConfig`].
pub const TOOLBAR_VERSION: u32 = 1;

/// Maximum top-level items on the toolbar.
pub const MAX_ITEMS: usize = 64;
/// Maximum items inside a single dropdown [`ToolbarItemKind::Menu`].
pub const MAX_MENU_ITEMS: usize = 32;
/// Maximum nesting depth for dropdown menus (1 = top-level menu holding flat buttons/separators).
pub const MAX_MENU_DEPTH: usize = 1;

pub const MAX_ACTION_CHARS: usize = 16 * 1024;
pub const MAX_ICON_CHARS: usize = 64;
pub const MAX_LABEL_CHARS: usize = 80;
pub const MAX_TOOLTIP_CHARS: usize = 240;

/// Where the global toolbar sits. Defaults to [`ToolbarPosition::Hidden`] so existing layouts and
/// coordinates stay unchanged unless the user turns the toolbar on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ToolbarPosition {
    #[default]
    Hidden,
    Top,
}

/// How buttons and menus show their icon and label.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ToolbarLabelMode {
    Icons,
    #[default]
    IconsAndLabels,
    Labels,
}

/// Live status widgets built into the toolbar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolbarWidgetKind {
    BroadcastIndicator,
    SessionStatus,
    LoggingToggle,
}

/// What one entry on the toolbar is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolbarItemKind {
    Button {
        action: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        icon: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tooltip: Option<String>,
    },
    Menu {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        icon: Option<String>,
        label: String,
        #[serde(default)]
        items: Vec<ToolbarItem>,
    },
    Widget(ToolbarWidgetKind),
    Separator,
    Spacer,
}

/// One item on the toolbar (or inside a dropdown menu).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolbarItem {
    pub id: String,
    pub kind: ToolbarItemKind,
}

/// Persisted global toolbar configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolbarConfig {
    pub version: u32,
    pub position: ToolbarPosition,
    pub label_mode: ToolbarLabelMode,
    pub items: Vec<ToolbarItem>,
}

impl Default for ToolbarConfig {
    fn default() -> Self {
        ToolbarConfig {
            version: TOOLBAR_VERSION,
            position: ToolbarPosition::Hidden,
            label_mode: ToolbarLabelMode::IconsAndLabels,
            items: default_items(),
        }
    }
}

/// Sensible default items shipped with NekoTerm.
pub fn default_items() -> Vec<ToolbarItem> {
    let btn = |id: &str, action: &str, icon: &str, label: &str| ToolbarItem {
        id: id.to_string(),
        kind: ToolbarItemKind::Button {
            action: action.to_string(),
            icon: Some(icon.to_string()),
            label: Some(label.to_string()),
            tooltip: None,
        },
    };
    vec![
        btn("default-new-tab", "new_tab", "new_tab", "New tab"),
        btn(
            "default-quick-connect",
            "quick_connect",
            "quick_connect",
            "Quick connect...",
        ),
        btn(
            "default-split-right",
            "split_right",
            "split_right",
            "Split right",
        ),
        btn(
            "default-split-down",
            "split_down",
            "split_down",
            "Split down",
        ),
        btn("default-files", "open_files", "files", "Open files"),
        btn("default-find", "find_in_terminal", "find", "Find"),
        ToolbarItem {
            id: "default-broadcast".to_string(),
            kind: ToolbarItemKind::Widget(ToolbarWidgetKind::BroadcastIndicator),
        },
        ToolbarItem {
            id: "default-logging".to_string(),
            kind: ToolbarItemKind::Widget(ToolbarWidgetKind::LoggingToggle),
        },
        ToolbarItem {
            id: "default-spacer".to_string(),
            kind: ToolbarItemKind::Spacer,
        },
        btn("default-settings", "settings", "settings", "Settings..."),
    ]
}

fn check_text_field(
    s: &str,
    max_chars: usize,
    field: &str,
    allow_empty: bool,
) -> std::result::Result<(), String> {
    if !allow_empty && s.trim().is_empty() {
        return Err(format!("{field} cannot be empty"));
    }
    if s.chars().count() > max_chars {
        return Err(format!("{field} exceeds {max_chars} characters"));
    }
    if s.chars().any(is_unsafe_id_char) {
        return Err(format!("{field} contains disallowed characters"));
    }
    Ok(())
}

fn validate_item(
    item: &ToolbarItem,
    depth: usize,
    seen_ids: &mut HashSet<String>,
) -> std::result::Result<(), String> {
    if !valid_id(&item.id) || item.id.chars().any(char::is_whitespace) {
        return Err("toolbar item has an invalid id".into());
    }
    if !seen_ids.insert(item.id.clone()) {
        return Err("toolbar contains duplicate item ids".into());
    }
    match &item.kind {
        ToolbarItemKind::Button {
            action,
            icon,
            label,
            tooltip,
        } => {
            if action.is_empty() || action.len() > MAX_ACTION_CHARS {
                return Err("toolbar button action is empty or too long".into());
            }
            if has_control_chars(action) {
                return Err("toolbar button action contains control characters".into());
            }
            if let Some(ic) = icon {
                check_text_field(ic, MAX_ICON_CHARS, "icon", false)?;
            }
            if let Some(lb) = label {
                check_text_field(lb, MAX_LABEL_CHARS, "label", true)?;
            }
            if let Some(tt) = tooltip {
                check_text_field(tt, MAX_TOOLTIP_CHARS, "tooltip", true)?;
            }
        }
        ToolbarItemKind::Menu { icon, label, items } => {
            if depth >= MAX_MENU_DEPTH {
                return Err("toolbar dropdown menus cannot be nested".into());
            }
            if let Some(ic) = icon {
                check_text_field(ic, MAX_ICON_CHARS, "icon", false)?;
            }
            check_text_field(label, MAX_LABEL_CHARS, "menu label", false)?;
            if items.len() > MAX_MENU_ITEMS {
                return Err(format!(
                    "toolbar menu cannot contain more than {MAX_MENU_ITEMS} items"
                ));
            }
            for child in items {
                match child.kind {
                    ToolbarItemKind::Button { .. } | ToolbarItemKind::Separator => {}
                    _ => {
                        return Err("toolbar menus may only contain buttons and separators".into());
                    }
                }
                validate_item(child, depth + 1, seen_ids)?;
            }
        }
        ToolbarItemKind::Separator => {
            if depth > MAX_MENU_DEPTH {
                return Err("toolbar dropdown menus cannot be nested".into());
            }
        }
        ToolbarItemKind::Widget(_) | ToolbarItemKind::Spacer => {
            if depth > 0 {
                return Err("toolbar widgets and spacers cannot live inside a menu".into());
            }
        }
    }
    Ok(())
}

/// Validate a [`ToolbarConfig`] against version, size, nesting, and character limits.
pub fn validate_config(cfg: &ToolbarConfig) -> std::result::Result<(), String> {
    if cfg.version == 0 || cfg.version > TOOLBAR_VERSION {
        return Err(format!("unsupported toolbar version {}", cfg.version));
    }
    if cfg.items.len() > MAX_ITEMS {
        return Err(format!("toolbar cannot have more than {MAX_ITEMS} items"));
    }
    let mut seen_ids = HashSet::new();
    for item in &cfg.items {
        validate_item(item, 0, &mut seen_ids)?;
    }
    Ok(())
}

/// Parse and validate a JSON value as a [`ToolbarConfig`].
pub fn validate_value(v: &Value) -> std::result::Result<ToolbarConfig, String> {
    if !v.is_object() {
        return Err("toolbar must be a JSON object".into());
    }
    let cfg: ToolbarConfig = serde_json::from_value(v.clone())
        .map_err(|_| "toolbar has an invalid shape".to_string())?;
    validate_config(&cfg)?;
    Ok(cfg)
}

/// Load the toolbar configuration from `settings`, falling back to [`ToolbarConfig::default`]
/// when absent or unreadable.
pub fn load_from_settings(s: &AppSettings) -> ToolbarConfig {
    s.extra
        .get(SETTING_KEY)
        .and_then(|v| validate_value(v).ok())
        .unwrap_or_default()
}

/// Write `cfg` into `settings` (or remove the key when equal to the default).
pub fn save_to_settings(s: &mut AppSettings, cfg: &ToolbarConfig) {
    if *cfg == ToolbarConfig::default() {
        s.extra.remove(SETTING_KEY);
    } else if let Ok(v) = serde_json::to_value(cfg) {
        s.extra.insert(SETTING_KEY.to_string(), v);
    }
}

/// Return whether an action text names an action marked `external` in `nekoterm`.
pub fn action_text_is_external(action: &str) -> bool {
    let id = action.split_once(':').map_or(action, |(id, _)| id);
    matches!(
        id,
        "send_text"
            | "open_bookmark"
            | "run_quick_command"
            | "toggle_broadcast"
            | "toggle_broadcast_tab"
            | "toggle_broadcast_all"
    )
}

impl ToolbarConfig {
    /// Generate a fresh unique item id not present anywhere in this config.
    pub fn next_item_id(&self) -> String {
        loop {
            let candidate = format!("tb-{}", &new_id()[..8]);
            if self.find_item(&candidate).is_none() {
                return candidate;
            }
        }
    }

    pub fn find_item(&self, id: &str) -> Option<&ToolbarItem> {
        for item in &self.items {
            if item.id == id {
                return Some(item);
            }
            if let ToolbarItemKind::Menu { items, .. } = &item.kind {
                if let Some(found) = items.iter().find(|c| c.id == id) {
                    return Some(found);
                }
            }
        }
        None
    }

    pub fn find_item_mut(&mut self, id: &str) -> Option<&mut ToolbarItem> {
        for item in &mut self.items {
            if item.id == id {
                return Some(item);
            }
            if let ToolbarItemKind::Menu { items, .. } = &mut item.kind {
                if let Some(found) = items.iter_mut().find(|c| c.id == id) {
                    return Some(found);
                }
            }
        }
        None
    }

    /// Insert a top-level item at `at` (or append), enforcing [`MAX_ITEMS`].
    pub fn add_item(&mut self, item: ToolbarItem, at: Option<usize>) -> bool {
        if self.items.len() >= MAX_ITEMS || self.find_item(&item.id).is_some() {
            return false;
        }
        let pos = at.unwrap_or(self.items.len()).min(self.items.len());
        self.items.insert(pos, item);
        true
    }

    /// Insert a child item (`Button` or `Separator`) inside menu `menu_id`, enforcing
    /// [`MAX_MENU_ITEMS`] and [`MAX_MENU_DEPTH`].
    pub fn add_menu_item(&mut self, menu_id: &str, item: ToolbarItem, at: Option<usize>) -> bool {
        if !matches!(
            item.kind,
            ToolbarItemKind::Button { .. } | ToolbarItemKind::Separator
        ) {
            return false;
        }
        if self.find_item(&item.id).is_some() {
            return false;
        }
        let Some(ToolbarItem {
            kind: ToolbarItemKind::Menu { items, .. },
            ..
        }) = self.find_item_mut(menu_id)
        else {
            return false;
        };
        if items.len() >= MAX_MENU_ITEMS {
            return false;
        }
        let pos = at.unwrap_or(items.len()).min(items.len());
        items.insert(pos, item);
        true
    }

    /// Remove an item by `id` from top-level or inside any menu.
    pub fn remove_item(&mut self, id: &str) -> bool {
        if let Some(pos) = self.items.iter().position(|i| i.id == id) {
            self.items.remove(pos);
            return true;
        }
        for item in &mut self.items {
            if let ToolbarItemKind::Menu { items, .. } = &mut item.kind {
                if let Some(pos) = items.iter().position(|c| c.id == id) {
                    items.remove(pos);
                    return true;
                }
            }
        }
        false
    }

    /// Move a top-level item to insertion slot `slot` (0..=items.len(), matching `tab_drag::drop_move`).
    pub fn move_item_to_slot(&mut self, id: &str, slot: usize) -> bool {
        let Some(from) = self.items.iter().position(|i| i.id == id) else {
            return false;
        };
        if slot > self.items.len() {
            return false;
        }
        let to = if slot > from { slot - 1 } else { slot };
        if to == from {
            return false;
        }
        let item = self.items.remove(from);
        self.items.insert(to, item);
        true
    }

    /// Move an item one step left/up (`forward == false`) or right/down (`forward == true`)
    /// within its container (top-level bar or parent menu).
    pub fn step_item(&mut self, id: &str, forward: bool) -> bool {
        if let Some(i) = self.items.iter().position(|x| x.id == id) {
            return step_in_vec(&mut self.items, i, forward);
        }
        for item in &mut self.items {
            if let ToolbarItemKind::Menu { items, .. } = &mut item.kind {
                if let Some(i) = items.iter().position(|c| c.id == id) {
                    return step_in_vec(items, i, forward);
                }
            }
        }
        false
    }

    /// All button action strings in the toolbar (top-level and inside menus).
    pub fn all_button_actions(&self) -> Vec<&str> {
        let mut out = Vec::new();
        for item in &self.items {
            match &item.kind {
                ToolbarItemKind::Button { action, .. } => out.push(action.as_str()),
                ToolbarItemKind::Menu { items, .. } => {
                    for child in items {
                        if let ToolbarItemKind::Button { action, .. } = &child.kind {
                            out.push(action.as_str());
                        }
                    }
                }
                _ => {}
            }
        }
        out
    }

    /// Number of buttons whose action does something beyond the window (`send_text`,
    /// `open_bookmark`, `run_quick_command`, `toggle_broadcast`).
    pub fn external_button_count(&self) -> usize {
        self.all_button_actions()
            .into_iter()
            .filter(|a| action_text_is_external(a))
            .count()
    }
}

fn step_in_vec(v: &mut [ToolbarItem], i: usize, forward: bool) -> bool {
    if forward {
        if i + 1 >= v.len() {
            return false;
        }
        v.swap(i, i + 1);
        true
    } else {
        if i == 0 {
            return false;
        }
        v.swap(i, i - 1);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_is_hidden_and_valid_with_expected_items() {
        let cfg = ToolbarConfig::default();
        assert_eq!(cfg.version, TOOLBAR_VERSION);
        assert_eq!(cfg.position, ToolbarPosition::Hidden);
        assert_eq!(cfg.label_mode, ToolbarLabelMode::IconsAndLabels);
        assert!(validate_config(&cfg).is_ok());
        let actions = cfg.all_button_actions();
        assert_eq!(
            actions,
            vec![
                "new_tab",
                "quick_connect",
                "split_right",
                "split_down",
                "open_files",
                "find_in_terminal",
                "settings",
            ]
        );
        assert!(cfg.items.iter().any(|i| matches!(
            i.kind,
            ToolbarItemKind::Widget(ToolbarWidgetKind::BroadcastIndicator)
        )));
        assert!(cfg.items.iter().any(|i| matches!(
            i.kind,
            ToolbarItemKind::Widget(ToolbarWidgetKind::LoggingToggle)
        )));
        assert!(cfg
            .items
            .iter()
            .any(|i| matches!(i.kind, ToolbarItemKind::Spacer)));
    }

    #[test]
    fn round_trip_preserves_unknown_actions() {
        let mut cfg = ToolbarConfig {
            position: ToolbarPosition::Top,
            ..Default::default()
        };
        cfg.add_item(
            ToolbarItem {
                id: "future-btn".into(),
                kind: ToolbarItemKind::Button {
                    action: "future_v99_command:mode=turbo".into(),
                    icon: None,
                    label: Some("Turbo".into()),
                    tooltip: None,
                },
            },
            None,
        );
        let val = serde_json::to_value(&cfg).unwrap();
        let parsed = validate_value(&val).unwrap();
        assert_eq!(parsed, cfg);
        assert!(parsed
            .all_button_actions()
            .contains(&"future_v99_command:mode=turbo"));
    }

    #[test]
    fn bounds_and_nesting_are_enforced() {
        let mut cfg = ToolbarConfig::default();
        cfg.items.clear();
        for i in 0..MAX_ITEMS {
            assert!(cfg.add_item(
                ToolbarItem {
                    id: format!("b-{i}"),
                    kind: ToolbarItemKind::Separator,
                },
                None
            ));
        }
        assert!(!cfg.add_item(
            ToolbarItem {
                id: "overflow".into(),
                kind: ToolbarItemKind::Separator,
            },
            None
        ));
        // Over limit via JSON is rejected.
        let mut over = cfg.clone();
        over.items.push(ToolbarItem {
            id: "extra".into(),
            kind: ToolbarItemKind::Separator,
        });
        assert!(validate_config(&over).is_err());

        // Nested menu is rejected.
        let nested = ToolbarConfig {
            version: 1,
            position: ToolbarPosition::Top,
            label_mode: ToolbarLabelMode::Icons,
            items: vec![ToolbarItem {
                id: "m1".into(),
                kind: ToolbarItemKind::Menu {
                    icon: None,
                    label: "Outer".into(),
                    items: vec![ToolbarItem {
                        id: "m2".into(),
                        kind: ToolbarItemKind::Menu {
                            icon: None,
                            label: "Inner".into(),
                            items: vec![],
                        },
                    }],
                },
            }],
        };
        assert!(validate_config(&nested).is_err());

        // Control chars in action or label are rejected.
        let bad_ctrl = ToolbarConfig {
            version: 1,
            position: ToolbarPosition::Top,
            label_mode: ToolbarLabelMode::Icons,
            items: vec![ToolbarItem {
                id: "b1".into(),
                kind: ToolbarItemKind::Button {
                    action: "new_tab\x1b".into(),
                    icon: None,
                    label: None,
                    tooltip: None,
                },
            }],
        };
        assert!(validate_config(&bad_ctrl).is_err());
    }

    #[test]
    fn add_reorder_remove_and_menu_operations_work() {
        let mut cfg = ToolbarConfig::default();
        let initial_len = cfg.items.len();
        assert!(cfg.step_item("default-new-tab", true));
        assert_eq!(cfg.items[1].id, "default-new-tab");
        assert!(!cfg.step_item("default-new-tab", true) || cfg.items[2].id == "default-new-tab");
        assert!(cfg.move_item_to_slot("default-new-tab", 0));
        assert_eq!(cfg.items[0].id, "default-new-tab");
        assert!(cfg.remove_item("default-new-tab"));
        assert_eq!(cfg.items.len(), initial_len - 1);

        let menu = ToolbarItem {
            id: "m1".into(),
            kind: ToolbarItemKind::Menu {
                icon: None,
                label: "Tools".into(),
                items: vec![],
            },
        };
        assert!(cfg.add_item(menu, Some(0)));
        assert!(cfg.add_menu_item(
            "m1",
            ToolbarItem {
                id: "c1".into(),
                kind: ToolbarItemKind::Button {
                    action: "send_text:enter=true,text=ls".into(),
                    icon: None,
                    label: Some("List".into()),
                    tooltip: None,
                },
            },
            None
        ));
        assert_eq!(cfg.external_button_count(), 1);
        assert!(!cfg.add_menu_item(
            "m1",
            ToolbarItem {
                id: "bad-spacer".into(),
                kind: ToolbarItemKind::Spacer,
            },
            None
        ));
        assert!(cfg.remove_item("c1"));
        assert_eq!(cfg.external_button_count(), 0);
    }

    #[test]
    fn settings_save_omits_default_and_loads_valid() {
        let mut s = AppSettings::default();
        let mut cfg = ToolbarConfig::default();
        save_to_settings(&mut s, &cfg);
        assert!(!s.extra.contains_key(SETTING_KEY));
        assert_eq!(load_from_settings(&s), cfg);

        cfg.position = ToolbarPosition::Top;
        save_to_settings(&mut s, &cfg);
        assert!(s.extra.contains_key(SETTING_KEY));
        assert_eq!(load_from_settings(&s), cfg);

        // Corrupt JSON falls back to default without panicking.
        s.extra.insert(SETTING_KEY.into(), serde_json::json!(42));
        assert_eq!(load_from_settings(&s), ToolbarConfig::default());
    }

    #[test]
    fn menu_with_separator_validates_and_round_trips() {
        let mut cfg = ToolbarConfig {
            position: ToolbarPosition::Top,
            ..Default::default()
        };
        cfg.add_item(
            ToolbarItem {
                id: "m-sep".into(),
                kind: ToolbarItemKind::Menu {
                    icon: None,
                    label: "Actions".into(),
                    items: vec![
                        ToolbarItem {
                            id: "m-btn-1".into(),
                            kind: ToolbarItemKind::Button {
                                action: "new_tab".into(),
                                icon: None,
                                label: Some("New tab".into()),
                                tooltip: None,
                            },
                        },
                        ToolbarItem {
                            id: "m-div".into(),
                            kind: ToolbarItemKind::Separator,
                        },
                        ToolbarItem {
                            id: "m-btn-2".into(),
                            kind: ToolbarItemKind::Button {
                                action: "close_tab".into(),
                                icon: None,
                                label: Some("Close tab".into()),
                                tooltip: None,
                            },
                        },
                    ],
                },
            },
            None,
        );
        validate_config(&cfg).expect("menu with separator must validate");
        let val = serde_json::to_value(&cfg).unwrap();
        let parsed = validate_value(&val).expect("menu with separator must pass validate_value");
        assert_eq!(parsed, cfg);

        let mut s = AppSettings::default();
        save_to_settings(&mut s, &cfg);
        assert_eq!(load_from_settings(&s), cfg);
    }

    #[test]
    fn button_action_byte_length_limit_is_enforced() {
        // Multi-byte UTF-8 whose char count <= MAX_ACTION_CHARS but byte len > MAX_ACTION_CHARS.
        let multi = "é".repeat(MAX_ACTION_CHARS / 2 + 10);
        assert!(multi.chars().count() < MAX_ACTION_CHARS);
        assert!(multi.len() > MAX_ACTION_CHARS);
        let cfg = ToolbarConfig {
            version: 1,
            position: ToolbarPosition::Top,
            label_mode: ToolbarLabelMode::Icons,
            items: vec![ToolbarItem {
                id: "b-long".into(),
                kind: ToolbarItemKind::Button {
                    action: multi,
                    icon: None,
                    label: None,
                    tooltip: None,
                },
            }],
        };
        assert!(validate_config(&cfg).is_err());
    }
}
