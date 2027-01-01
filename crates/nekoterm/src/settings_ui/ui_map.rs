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
//! row that is drawn as a typed field, `list` for a row that opens a list window, `window` for a
//! row that opens its own text window, else empty.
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
        "one line + Browse + built-in pictures (a typed path only after the file picker failed)",
        "",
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
        "one line + Browse (a typed path only after the file picker failed)",
        "",
        "settings_ui.rs:1275 `settings-sync-path`",
    ),
    (
        "ui.ai_endpoint",
        "one line + Change... (own window that checks the URL)",
        "window",
        "settings_ui.rs:1289 `settings-ai-endpoint`",
    ),
    (
        "ui.ai_model",
        "one line + Change... (own window) + Discover models button & picker",
        "window",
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
        "ui.discovery_gcp_project",
        "button that opens the discovery sources window",
        "",
        "settings_ui.rs `settings-discovery-sources`",
    ),
    (
        "ui.discovery_gcp_zone",
        "button that opens the discovery sources window",
        "",
        "settings_ui.rs `settings-discovery-sources`",
    ),
    (
        "ui.discovery_azure_subscription",
        "button that opens the discovery sources window",
        "",
        "settings_ui.rs `settings-discovery-sources`",
    ),
    (
        "ui.discovery_azure_resource_group",
        "button that opens the discovery sources window",
        "",
        "settings_ui.rs `settings-discovery-sources`",
    ),
    (
        "ui.discovery_ansible_paths",
        "button that opens the discovery sources window",
        "",
        "settings_ui.rs `settings-discovery-sources`",
    ),
    (
        "ui.discovery_proxmox_url",
        "button that opens the discovery sources window",
        "",
        "settings_ui.rs `settings-discovery-sources`",
    ),
    (
        "ui.discovery_netbox_url",
        "button that opens the discovery sources window",
        "",
        "settings_ui.rs `settings-discovery-sources`",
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
        "ui.mcp_bridge_disabled_tools",
        "button that opens the live MCP bridge activity, tool toggles & client config window",
        "",
        "settings_ui.rs:render_ai_mcp",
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
        "list of hosts with Remove buttons",
        "",
        "settings_ui.rs:6497 area",
    ),
    (
        "ui.trusted_agent_hosts",
        "list of hosts with Remove buttons",
        "",
        "settings_ui.rs:6497 area",
    ),
    (
        "ui.rdp_cert_pins",
        "list of pins with Remove buttons",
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
    (
        "ui.chrome_scale",
        "segmented (5 presets)",
        "",
        "settings_ui.rs `chrome-scale`",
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
        "a swatch per colour slot (about 20); one picker with one hex field for the colour being changed",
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
        "Quick command keys (a fold at the end of this page)",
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
        "one-line summary + Edit... (own window, several lines)",
        "window",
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
        "Saved passwords...",
        "button that opens a window",
        "",
        "local",
        "settings_ui.rs:6451",
    ),
    (
        "Security",
        "passwords",
        "Password managers...",
        "button that opens a window",
        "",
        "local",
        "settings_ui.rs:7345",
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
        "Set up shell integration...",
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
///
/// Two kinds are drawn differently and are measured so: a check box carries its own words and
/// takes one 38 px row whatever the description says (it is shown as a tooltip or not at all), and
/// a short choice (up to four, drawn as a segmented control) is a stacked row: its hint runs the
/// whole page width (about 90 characters a line) and the control sits under it (34 px).
fn row_height(kind: Kind, description: &str, with_hint: bool) -> f32 {
    let chars = (if with_hint {
        description.chars().count()
    } else {
        0
    }) as f32;
    match kind {
        Kind::Bool => 38.0,
        Kind::Choice(cs) if cs.len() <= 4 => 8.0 + 22.0 + 15.0 * (chars / 90.0).ceil() + 34.0,
        _ => 8.0 + (4.0 + 18.0 + 15.0 * (chars / 34.0).ceil()).max(30.0),
    }
}

/// What the estimate says about one page with its folds closed.
#[derive(Clone, Debug)]
struct PageHeight {
    page: &'static str,
    /// Every row 38 px (no hints).
    low: f32,
    /// The registry description as each row's hint (rows wrap in the label column).
    high: f32,
    /// What those rows and the page's other fixed blocks add (`EXTRA_HEIGHTS`, `FIXED_BLOCKS`).
    extra_px: f32,
}

/// What a row of `EXTRAS` takes where it is not the 30 px default: `(label, px)`. Assumed from how
/// the row is built (a list, a grid), not measured.
const EXTRA_HEIGHTS: &[(&str, f32)] = &[("Environment labels (per label: name, colour)", 190.0)];

/// Blocks a page draws that are neither registry rows nor in `EXTRAS`: `(page, what, px)`.
/// Assumed from how they are built, not measured.
const FIXED_BLOCKS: &[(&str, &str, f32)] = &[
    ("Background", "the terminal preview above the page", 136.0),
    ("Background", "Style: the row of preset tiles", 110.0),
    ("Connections", "Clear history buttons", 40.0),
    ("Terminal", "Mouse preset row", 94.0),
];

/// The window the end-to-end scripts use.
const SCRIPT_WINDOW: (f32, f32) = (1000.0, 640.0);

/// How much page a person may scroll through: one and a half page areas of the dialog at a
/// window `vh` tall (the dialog is `modal::max_height_for` high, the page area that minus the
/// fixed chrome, `dialog_size::pane_height`).
fn page_budget(vh: f32) -> f32 {
    super::dialog_size::pane_height(crate::ui::modal::max_height_for(vh)) * 1.5
}

/// Pages the estimate cannot bound: their size follows what the person has made (lists of
/// quick commands and profiles), or it is a long list of one kind of row that the page filters
/// (Keybindings: one closed fold per area). `(page, reason)`.
const UNBOUNDED_PAGES: &[(&str, &str)] = &[
    (
        "Appearance",
        "the theme list grows with the themes the person made or imported (a list with its own scroll area is a follow-up); the estimate does not bound it",
    ),
    (
        "Keybindings",
        "a catalogue of about 90 actions: one fold per area, the first open (the end-to-end scripts click its rows), a filter on top",
    ),
    (
        "Quick commands",
        "the list grows with the commands the person made; the editor opens in place of it",
    ),
    (
        "Profiles",
        "the list grows with the profiles the person made; the editor opens in place of it",
    ),
];

fn build() -> (String, String) {
    let (rows, pages, _) = build_for(750.0);
    (rows, pages)
}

fn build_for(vh: f32) -> (String, String, Vec<PageHeight>) {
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
        e.2 += row_height(s.kind, s.description, false);
        e.3 += row_height(s.kind, s.description, true);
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
    let budget = page_budget(vh);
    let mut heights = Vec::new();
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
        let extra_px: f32 = EXTRAS
            .iter()
            .filter(|e| e.0 == page)
            .map(|e| {
                EXTRA_HEIGHTS
                    .iter()
                    .find(|(l, _)| *l == e.2)
                    .map_or(EXTRA_ROW_PX, |(_, px)| *px)
            })
            .sum::<f32>()
            + FIXED_BLOCKS
                .iter()
                .filter(|b| b.0 == page)
                .map(|b| b.2)
                .sum::<f32>();
        heights.push(PageHeight {
            page,
            low: lo + headers,
            high: hi + headers,
            extra_px,
        });
    }
    (rows, out, heights)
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

/// Rows a page draws without a registry entry: about one row each, but a button row or a
/// picker is smaller than a hinted row, so a page is measured with 30 px per extra row.
const EXTRA_ROW_PX: f32 = 30.0;

/// R3: a Settings page fits in 1.5 page areas at the window the end-to-end scripts use (1000 x 640:
/// dialog 588.8 px, page area 400 px, so 600 px) with its folds closed. The estimate is the one
/// of the dump (`row_height`: 8 px padding + the taller of the label column and a 30 px control,
/// the registry description wrapped at 34 characters as the hint, 41 px per section title, 36 px
/// per closed fold), plus 30 px for every row the page draws without a registry entry. It is
/// the pessimistic one (`high`); it needs no window, so it runs on every system.
#[test]
fn no_settings_page_is_taller_than_one_and_a_half_screens_with_its_folds_closed() {
    let (_, _, heights) = build_for(SCRIPT_WINDOW.1);
    let budget = page_budget(SCRIPT_WINDOW.1);
    let mut over = Vec::new();
    for h in &heights {
        if UNBOUNDED_PAGES.iter().any(|(p, _)| *p == h.page) {
            continue;
        }
        let total = h.high + h.extra_px;
        if total > budget {
            over.push(format!(
                "{}: {:.0} px (low {:.0}) over the {:.0} px budget",
                h.page, total, h.low, budget
            ));
        }
    }
    assert!(over.is_empty(), "pages over the height budget: {over:#?}");
}

/// R3: no typed command line, path, colour or URL on a Settings page. A row that takes one opens a
/// picker or its own window. What is left is listed with the reason.
const TYPED_ALLOWED: &[(&str, &str)] = &[
    (
        "ui.window_tint",
        "the hex sits beside the colour picker, which is the way to choose; the field is for an exact value",
    ),
    (
        "Theme editor: colours",
        "one hex field for the colour being picked, beside its picker; the swatches are the way to choose",
    ),
];

#[test]
fn no_settings_row_is_a_typed_command_path_colour_or_url_field_outside_the_allow_list() {
    let typed = |t: &str| matches!(t, "command" | "path" | "colour" | "url");
    let mut bad: Vec<String> = Vec::new();
    for (key, control, t, _) in CONTROL_OVERRIDES {
        if typed(t) && !TYPED_ALLOWED.iter().any(|(k, _)| k == key) {
            bad.push(format!("{key}: {control} ({t})"));
        }
    }
    for (page, _, label, control, t, _, _) in EXTRAS {
        if typed(t) && !TYPED_ALLOWED.iter().any(|(k, _)| k == label) {
            bad.push(format!("{page} / {label}: {control} ({t})"));
        }
    }
    assert!(bad.is_empty(), "typed fields on Settings pages: {bad:#?}");
    // The allow-list names real rows.
    for (k, why) in TYPED_ALLOWED {
        assert!(!why.is_empty());
        assert!(
            CONTROL_OVERRIDES.iter().any(|(key, ..)| key == k)
                || EXTRAS.iter().any(|(_, _, label, ..)| label == k),
            "{k} is not a row of the dump"
        );
    }
}

/// Every `TextField::new` in the Settings source files, with why it is allowed: `(file, count,
/// reason)`. The table of rows above is built from the registry and a hand-kept list, so a new
/// typed field that nobody listed would pass it; this scan counts the fields in the source
/// itself, so a new one fails here until it is answered for.
#[cfg(test)]
const TEXT_FIELDS: &[(&str, usize, &str)] = &[
    (
        "settings_ui.rs",
        8,
        "import path and export path (typed file names, Browse beside them: follow-up), sync path and AI endpoint/model (state behind the one-line rows, typed only in their windows or after a picker failure), AI key (masked), the search box, the shortcut filter",
    ),
    (
        "settings_ui/background.rs",
        2,
        "the picture path (typed only after the system picker failed) and the one hex field of the colour picker",
    ),
    (
        "settings_ui/env_labels.rs",
        1,
        "the name of an environment label (a short name)",
    ),
    ("settings_ui/profiles.rs", 1, "the profile's name"),
    (
        "settings_ui/quick_commands.rs",
        5,
        "the list search, name, description, folder (short names) and the command text (shown in its own window)",
    ),
    (
        "settings_ui/theme_editor.rs",
        1,
        "the one hex field of the colour picker",
    ),
];

#[test]
fn a_new_typed_field_in_the_settings_files_must_be_answered_for() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = vec![dir.join("settings_ui.rs")];
    for e in std::fs::read_dir(dir.join("settings_ui")).expect("the settings_ui folder") {
        let p = e.expect("a directory entry").path();
        // This file holds the scan itself.
        if p.extension().is_some_and(|x| x == "rs") && !p.ends_with("ui_map.rs") {
            files.push(p);
        }
    }
    let mut found: std::collections::BTreeMap<String, usize> = Default::default();
    for p in files {
        let src = std::fs::read_to_string(&p).expect("a settings source file");
        let src = src.replace("\r\n", "\n");
        // Nothing from the first test module on (the tests name fields in their samples).
        let code = &src[..src.find("\n#[cfg(test)]\nmod ").unwrap_or(src.len())];
        let n = code
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .map(|l| l.split("//").next().unwrap_or(""))
            .map(|l| l.matches("TextField::new(").count())
            .sum::<usize>();
        if n > 0 {
            let rel = p
                .strip_prefix(&dir)
                .expect("under src")
                .to_string_lossy()
                .replace('\\', "/");
            found.insert(rel, n);
        }
    }
    let allowed: std::collections::BTreeMap<String, usize> = TEXT_FIELDS
        .iter()
        .map(|(f, n, why)| {
            assert!(why.len() > 10, "{f}: say why");
            (f.to_string(), *n)
        })
        .collect();
    assert_eq!(
        found, allowed,
        "a typed text field was added or removed in the Settings files: a field for a command, a path, a colour or an address must be a picker or a window (R3); name the new one in TEXT_FIELDS with its reason"
    );
}
