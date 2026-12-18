//! A test-only dump of every Settings row: page, section, fold, control kind, scope tag, and an
//! estimate of how tall the page is. `#[ignore]`d, so it costs nothing in a normal run.
//!
//! ```text
//! NEKOTERM_SETTINGS_MAP_OUT=settings.csv cargo test --release -p nekoterm --lib settings_ui::ui_map -- --ignored
//! ```
//!
//! The rows of the registry come from `settings_registry::all()` and the folds and sections from
//! `page_plan::PLAN`, so they follow the code. The *control* a row is drawn with is not recorded
//! anywhere as data (it is decided in `settings_ui.rs`), so it comes from the registry's `Kind`
//! plus the `CONTROL_OVERRIDES` table below, which was read from the page code (the `src` column
//! says where). Rows that are not in the registry (the theme list and editor, quick commands,
//! profiles, environment labels, the buttons that open a dialog) are in `EXTRAS`, also read from
//! code. Those two tables can go stale; the guard test at the bottom fails when a registry key
//! with a `Text` kind is not accounted for in `CONTROL_OVERRIDES`.
//!
//! Columns: `page,section,fold,key,title,kind,control,typed,scope,sync,profile_scope,src`.
//! `typed` is `command`, `path`, `colour`, `url`, `name`, `secret`, `filter` or `number` for a
//! row that is drawn as a typed field, `list` for a row that opens a list window, else empty.
//! (Owner's rule R3: no typed command-line fields; freeform text goes in its own window.)

use super::page_plan::{PLAN, fold_of_row};
use super::sync_tag::sync_tag;
use nekoterm_store::settings_registry::{self as reg, Kind, Page, Scope};
use std::fmt::Write as _;

/// How a `Text` (or other non-obvious) registry key is drawn: `(key, control, typed, src)`.
const CONTROL_OVERRIDES: &[(&str, &str, &str, &str)] = &[
    (
        "font_family",
        "combo (type to filter, pick from list)",
        "name",
        "settings_ui.rs: Combo `font`",
    ),
    (
        "default_shell",
        "select (list of discovered shells)",
        "",
        "settings_ui.rs:4913 `shell_select`",
    ),
    (
        "default_shell_args",
        "list window (Edit button)",
        "list",
        "settings_ui/lists.rs ARGS_RULES; settings_ui.rs:4974",
    ),
    (
        "ui.bg_image",
        "typed path + Browse + built-in pictures",
        "path",
        "settings_ui/background.rs:132 `settings-bg-image`",
    ),
    (
        "ui.window_tint",
        "typed hex colour + colour picker",
        "colour",
        "settings_ui/background.rs:147 `settings-bg-tint-hex`",
    ),
    (
        "ui.sync_path",
        "typed path + Browse",
        "path",
        "settings_ui.rs:1275 `settings-sync-path`",
    ),
    (
        "ui.ai_endpoint",
        "typed text (URL)",
        "url",
        "settings_ui.rs:1289 `settings-ai-endpoint`",
    ),
    (
        "ui.ai_model",
        "typed text (model name)",
        "name",
        "settings_ui.rs:1306 `settings-ai-model`",
    ),
    (
        "ui.discovery_aws_profile",
        "select",
        "",
        "settings_ui.rs `aws_profile_select`",
    ),
    (
        "ui.discovery_aws_region",
        "select",
        "",
        "settings_ui.rs `aws_region_select`",
    ),
    (
        "ui.prod_shield_custom_rules",
        "list window (Edit button)",
        "list",
        "settings_ui/lists.rs PATTERN_RULES",
    ),
    (
        "ui.mcp_servers",
        "button that opens the MCP servers window",
        "",
        "settings_ui.rs:4242",
    ),
    (
        "ui.triggers",
        "count + button that opens the triggers window",
        "",
        "settings_ui.rs:5145",
    ),
    (
        "ui.toolbar",
        "button that opens the toolbar editor",
        "",
        "settings_ui.rs:3596",
    ),
    (
        "ui.trusted_x11_hosts",
        "list of hosts with Revoke buttons",
        "",
        "settings_ui.rs:6497 area",
    ),
    (
        "ui.trusted_agent_hosts",
        "list of hosts with Revoke buttons",
        "",
        "settings_ui.rs:6497 area",
    ),
    (
        "ui.rdp_cert_pins",
        "list of pins with Forget buttons",
        "",
        "settings_ui.rs:6497 area",
    ),
    (
        "theme_id",
        "theme list (click a theme) + theme editor below",
        "",
        "settings_ui.rs:5354 render_themes",
    ),
    (
        "session_log.directory",
        "one-line summary + folder picker + Open folder",
        "",
        "settings_ui/logging.rs:183-240",
    ),
    (
        "session_log.pattern",
        "one-line summary + Edit... (own window with parts)",
        "list",
        "settings_ui/logging.rs:226-241",
    ),
    ("ui.locale", "select", "", "settings_ui.rs `locale_select`"),
    (
        "ui.startup_layout_id",
        "select",
        "",
        "settings_ui.rs `startup_layout`",
    ),
];

/// Rows that are not registry rows: `(page, section, label, control, typed, scope, src)`.
/// Read from the page code. `typed` as in the module docs. `scope` is `synced` or `local`.
const EXTRAS: &[(&str, &str, &str, &str, &str, &str, &str)] = &[
    // Appearance
    (
        "Appearance",
        "theme",
        "Theme list (built-in and custom)",
        "list of themes with Edit/Duplicate/Delete",
        "",
        "synced",
        "settings_ui.rs:5354 render_themes",
    ),
    (
        "Appearance",
        "theme",
        "Theme editor: colours",
        "one typed hex field per colour slot (about 20) + swatches",
        "colour",
        "synced",
        "settings_ui/theme_editor.rs:82 `theme-color-<slot>`",
    ),
    (
        "Appearance",
        "theme",
        "Theme editor: name",
        "typed text",
        "name",
        "synced",
        "settings_ui.rs:2992 prompt",
    ),
    // Connections
    (
        "Connections",
        "envlabels",
        "Environment labels (per label: name, colour)",
        "typed field per label",
        "name",
        "synced",
        "settings_ui/env_labels.rs:313 `env-<tag>-<id>`",
    ),
    // Keybindings
    (
        "Keybindings",
        "keys",
        "One row per action (about 90): chord capture, Reset",
        "chord capture button per row",
        "",
        "synced",
        "settings_ui.rs:5676 render_key_row",
    ),
    (
        "Keybindings",
        "keys",
        "Filter shortcuts",
        "typed text",
        "filter",
        "local",
        "settings_ui.rs:1589 `settings-kb-filter`",
    ),
    (
        "Keybindings",
        "quick",
        "Quick commands (a fold at the end of this page)",
        "list of quick commands with their keys",
        "",
        "synced",
        "settings_ui/page_plan.rs FoldId::KeyQuick",
    ),
    // Quick commands
    (
        "Quick commands",
        "list",
        "Search commands",
        "typed text",
        "filter",
        "local",
        "settings_ui/quick_commands.rs:239",
    ),
    (
        "Quick commands",
        "editor",
        "Name",
        "typed text",
        "name",
        "synced",
        "settings_ui/quick_commands.rs:243",
    ),
    (
        "Quick commands",
        "editor",
        "Command text",
        "typed text (a command line, may be several lines)",
        "command",
        "synced",
        "settings_ui/quick_commands.rs:248 `quick-text`",
    ),
    (
        "Quick commands",
        "editor",
        "Description",
        "typed text",
        "name",
        "synced",
        "settings_ui/quick_commands.rs:253",
    ),
    (
        "Quick commands",
        "editor",
        "Folder",
        "combo (typed or picked)",
        "name",
        "synced",
        "settings_ui/quick_commands.rs:258-263",
    ),
    (
        "Quick commands",
        "editor",
        "Scope",
        "select",
        "",
        "synced",
        "settings_ui/quick_commands.rs:268",
    ),
    // Profiles
    (
        "Profiles",
        "editor",
        "Name",
        "typed text",
        "name",
        "synced",
        "settings_ui/profiles.rs:603",
    ),
    (
        "Profiles",
        "editor",
        "Font, size, theme, cursor and other overrides",
        "selects and number fields",
        "number",
        "synced",
        "settings_ui/profiles.rs:608-650",
    ),
    // Logging
    (
        "Logging",
        "log",
        "Size and file count",
        "number fields",
        "number",
        "local",
        "settings_ui/logging.rs:55-66",
    ),
    // Security
    (
        "Security",
        "passwords",
        "Open saved passwords...",
        "button that opens a window",
        "",
        "local",
        "settings_ui.rs:6451",
    ),
    (
        "Security",
        "keys",
        "Generate SSH key... / View keys...",
        "two buttons that open windows",
        "",
        "local",
        "settings_ui.rs:6467-6482",
    ),
    (
        "Security",
        "knownhosts",
        "Manage known hosts...",
        "button that opens a window",
        "",
        "local",
        "settings_ui.rs:6497",
    ),
    // Updates
    (
        "Updates and sync",
        "about",
        "Show About / Show report",
        "two buttons that open windows",
        "",
        "local",
        "settings_ui.rs:3821-3835",
    ),
    (
        "Updates and sync",
        "sync",
        "Sync now... / Disconnect sync / Dismiss",
        "buttons",
        "",
        "local",
        "settings_ui.rs:4458-4500",
    ),
    // AI
    (
        "AI assistant",
        "ai",
        "API key",
        "typed text (secret, shown masked)",
        "secret",
        "local",
        "settings_ui.rs:1311 `settings-ai-key`",
    ),
    // Shell
    (
        "Shell",
        "integration",
        "Show shell integration setup",
        "button that opens a window",
        "",
        "local",
        "settings_ui.rs:4951",
    ),
];

fn page_name(p: Page) -> &'static str {
    p.label()
}

fn control_of(s: &reg::SettingInfo) -> (String, &'static str, &'static str) {
    if let Some((_, c, t, src)) = CONTROL_OVERRIDES.iter().find(|(k, ..)| *k == s.key) {
        return (c.to_string(), t, src);
    }
    let c = match s.kind {
        Kind::Bool => "toggle".to_string(),
        Kind::Int { .. } | Kind::Float { .. } => "number field".to_string(),
        Kind::Choice(cs) if cs.len() <= 4 => format!("segmented ({} choices)", cs.len()),
        Kind::Choice(cs) => format!("select ({} choices)", cs.len()),
        Kind::Text => "text (control not recorded)".to_string(),
        Kind::TextList => "list (control not recorded)".to_string(),
        Kind::ObjectList => "list (control not recorded)".to_string(),
        Kind::ChordMap => "keybindings page".to_string(),
        Kind::Toolbar => "toolbar editor".to_string(),
    };
    let typed = match s.kind {
        Kind::Int { .. } | Kind::Float { .. } => "number",
        _ => "",
    };
    (c, typed, "")
}

fn kind_name(k: Kind) -> &'static str {
    match k {
        Kind::Bool => "bool",
        Kind::Int { .. } => "int",
        Kind::Float { .. } => "float",
        Kind::Text => "text",
        Kind::Choice(_) => "choice",
        Kind::TextList => "text_list",
        Kind::ChordMap => "chord_map",
        Kind::ObjectList => "object_list",
        Kind::Toolbar => "toolbar",
    }
}

fn scopes(s: &reg::SettingInfo) -> String {
    s.scopes
        .iter()
        .map(|x| match x {
            Scope::Global => "global",
            Scope::Profile => "profile",
            Scope::Connection => "bookmark",
        })
        .collect::<Vec<_>>()
        .join("+")
}

fn q(s: &str) -> String {
    if s.contains([',', '"', '\n']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

/// Height model (see the findings file): a form row is `8 + max(4 + 18 + 15 * hint_lines, 30)`
/// logical pixels (py 4 top and bottom; label 13 px text; hint 11 px text wrapped in the 190 px
/// label column at about 34 characters per line; a control about 30 px tall). `low` takes no
/// hint (every row 38 px), `high` takes the registry description as the hint. A section title is
/// 41 px (mt 12, mb 4, pb 3, 16 px text + rule). A closed Advanced fold is one 36 px bar.
fn row_height(description: &str, with_hint: bool) -> f32 {
    let lines = if with_hint && !description.is_empty() {
        (description.chars().count() as f32 / 34.0).ceil()
    } else {
        0.0
    };
    8.0 + (4.0 + 18.0 + 15.0 * lines).max(30.0)
}

fn build() -> (String, String) {
    let mut rows = String::from(
        "page,section,fold,key,title,kind,control,typed,scope,sync,profile_scope,src\n",
    );
    // page -> (rows, sections, low, high) with the folds closed
    let mut pages: std::collections::BTreeMap<
        &'static str,
        (
            usize,
            std::collections::BTreeSet<&'static str>,
            f32,
            f32,
            usize,
        ),
    > = Default::default();
    for s in reg::all() {
        let Some(page) = s.page else { continue };
        let plan = PLAN.iter().find(|p| p.keys.contains(&s.key));
        let section = plan.map_or("", |p| p.id);
        let fold = fold_of_row(s.key).is_some();
        let (control, typed, src) = control_of(s);
        let _ = writeln!(
            rows,
            "{},{},{},{},{},{},{},{},{},{},{},{}",
            page_name(page),
            section,
            if fold { "advanced" } else { "" },
            s.key,
            q(s.title),
            kind_name(s.kind),
            q(&control),
            typed,
            if s.scopes.contains(&Scope::Global) {
                "global"
            } else {
                ""
            },
            sync_tag(s.key).label().replace(' ', "_"),
            scopes(s),
            q(src)
        );
        let e = pages.entry(page_name(page)).or_default();
        e.4 += 1;
        if fold {
            continue;
        }
        e.0 += 1;
        e.1.insert(section);
        e.2 += row_height(s.description, false);
        e.3 += row_height(s.description, true);
    }
    for (page, section, label, control, typed, scope, src) in EXTRAS {
        let _ = writeln!(
            rows,
            "{page},{section},,~{},{},extra,{},{},global,{},,{}",
            label
                .to_lowercase()
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                .collect::<String>(),
            q(label),
            q(control),
            typed,
            if *scope == "synced" {
                "Synced"
            } else {
                "This_computer_only"
            },
            q(src)
        );
    }
    // Keybindings is not registry rows: one fold per area (the first open), 38 px per row, a
    // 36 px bar per fold, a filter row. Counted from the live keymap.
    {
        use crate::discover::{Group, group_of};
        let km = crate::actions::Keymap::from_overrides(&Default::default());
        let counts: Vec<usize> = Group::ORDER
            .iter()
            .map(|g| km.rows().iter().filter(|a| group_of(a) == *g).count())
            .filter(|n| *n > 0)
            .collect();
        let first = counts.first().copied().unwrap_or(0) as f32;
        let h = 38.0 + counts.len() as f32 * 36.0 + 36.0 + first * 38.0;
        let e = pages.entry("Keybindings").or_default();
        e.0 = counts.first().copied().unwrap_or(0);
        e.1 = Default::default();
        e.2 = h;
        e.3 = h;
        e.4 = counts.iter().sum();
    }
    // pages.csv: one line per page.
    let mut out = String::from(
        "page,registry_rows_shown,sections,folded_rows,est_low_px,est_high_px,extra_rows,budget_px\n",
    );
    let budget = {
        // 1200x750 window: the dialog is 92% of the height; the page area is that minus the chrome.
        let dialog_h = crate::ui::modal::max_height_for(750.0);
        let pane = super::dialog_size::pane_height(dialog_h);
        pane * 1.5
    };
    let mut names: Vec<&'static str> = pages.keys().copied().collect();
    for (p, ..) in EXTRAS {
        if !names.contains(p) {
            names.push(p);
        }
    }
    for page in names {
        let (n, secs, lo, hi, all) = pages.get(page).cloned().unwrap_or_default();
        let extra = EXTRAS.iter().filter(|e| e.0 == page).count();
        // each section header 41 px; each closed fold bar 36 px
        let fold_bar = if all > n { 36.0 } else { 0.0 };
        let headers = secs.len() as f32 * 41.0 + fold_bar;
        let _ = writeln!(
            out,
            "{page},{n},{},{},{:.0},{:.0},{extra},{:.0}",
            secs.len(),
            all - n,
            lo + headers,
            hi + headers,
            budget
        );
    }
    (rows, out)
}

#[test]
#[ignore = "writes the Settings CSVs: set NEKOTERM_SETTINGS_MAP_OUT to a file path (pages go next to it as <name>-pages.csv)"]
fn dump_settings_map() {
    let (rows, pages) = build();
    match std::env::var("NEKOTERM_SETTINGS_MAP_OUT") {
        Ok(path) => {
            std::fs::write(&path, rows).expect("write settings CSV");
            let p2 = path.replace(".csv", "-pages.csv");
            std::fs::write(&p2, pages).expect("write pages CSV");
        }
        Err(_) => println!("{rows}\n{pages}"),
    }
}

/// A `Text`, `TextList` or `ObjectList` registry row on a page must have its control recorded, so
/// the dump never says "not recorded" for a field that holds a command, a path or a list.
#[test]
fn every_text_like_registry_row_with_a_page_has_its_control_recorded() {
    let missing: Vec<&str> = reg::all()
        .iter()
        .filter(|s| s.page.is_some())
        .filter(|s| matches!(s.kind, Kind::Text | Kind::TextList | Kind::ObjectList))
        .filter(|s| !CONTROL_OVERRIDES.iter().any(|(k, ..)| *k == s.key))
        .map(|s| s.key)
        .collect();
    assert!(missing.is_empty(), "record the control of: {missing:?}");
}
