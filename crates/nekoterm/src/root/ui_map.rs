//! A test-only dump of every way into every action: one CSV row per (action, place it can be
//! reached from, label shown there). It costs nothing in a normal run (the test is `#[ignore]`d).
//!
//! ```text
//! NEKOTERM_UI_MAP_OUT=ways-in.csv cargo test --release -p nekoterm --lib ui_map -- --ignored
//! ```
//!
//! Where a place has a pure builder (menu item functions, label constants, the default toolbar,
//! the Welcome cards) the rows come from that builder, so the dump follows the code. A place that
//! is drawn inline (a button in a view's `render`) has no builder: its rows are written here with
//! a `src` that says the file and line they were read from, and `built` set to `code`. Those
//! rows can go stale; the `src` is the thing to re-read.
//!
//! Columns:
//!
//! - `action`: the `Action` text form (`new_tab`, `split_right`, ...), or `~name` for a menu entry
//!   or button that is not an `Action` (an `AppRequest`, a dialog button, a file-browser verb).
//! - `like`: for a `~name` row, the `Action` it is the nearest twin of, so labels can be compared.
//! - `place`: where it is (`tabbar`, `tabbar/+menu`, `tabmenu`, `termmenu`, `rail`, ...).
//! - `vis`: how it is reached from there. `always` (a control that is on screen), `menu` (needs a
//!   click or right-click to open), `state` (only while something is true: a dead session, a
//!   selection, a serial tab), `welcome` (the Welcome tab, which is closed after first use),
//!   `optin` (the top toolbar, which is off by default), `settings` (a button on a Settings
//!   page), `key`, `palette`, `catalog` (the toolbar editor's list of things to add).
//! - `label`: the words shown. `shortcut`: the chord shown next to it, if any.
//! - `opens`: `dialog` when choosing it opens a window, prompt or file picker that asks for more
//!   (such a label should end in "..."), `menu` when it opens another list.
//! - `built`: `builder` or `code`.
//! - `src`: the file and line, for `code` rows.

mod guards;

use super::tab_menu::{arrange_items, ui_map_hooks};
use crate::actions::{self, Action, Keymap};
use crate::shell_picker::{self, MenuKeys};
use crate::ui::menu::MenuItem;
use nekoterm_core::shell::{ShellKind, ShellProfile};
use std::collections::BTreeMap;
use std::fmt::Write as _;

/// One row of the dump.
struct Row {
    action: String,
    like: String,
    place: &'static str,
    vis: &'static str,
    label: String,
    shortcut: String,
    opens: &'static str,
    built: &'static str,
    src: String,
}

struct Dump {
    rows: Vec<Row>,
    /// Places built by a pure menu builder (`Dump::menu`), for the menu length guard.
    menus: Vec<&'static str>,
    keymap: Keymap,
}

/// `Action` kinds whose choice opens a window, prompt, list or file picker that asks for more.
/// Read from `Root::run_action` (`root.rs`, the arms that call `open_dialog`, a prompt or a
/// picker). A label for one of these should end in "...".
const OPENS_DIALOG: &[&str] = &[
    "quick_connect",
    "new_tab_with_shell",
    "split_with_tab",
    "new_bookmark",
    "new_group",
    "settings",
    "open_profiles",
    "themes",
    "import_export",
    "sync_now",
    "import_ssh_config",
    "secrets",
    "manage_known_hosts",
    "rename_tab",
    "save_layout",
    "port_forwards",
    "show_shell_integration",
    "report_problem",
    "show_shortcuts",
    "show_about",
    "manage_triggers",
    "generate_ssh_key",
    "containers",
    "discover_hosts",
    "manage_mcp_servers",
    "export_asciinema",
    "save_output_text",
    "inband_send_file",
    "inband_receive_file",
];

impl Dump {
    fn new() -> Dump {
        Dump {
            rows: Vec::new(),
            menus: Vec::new(),
            keymap: Keymap::from_overrides(&BTreeMap::new()),
        }
    }

    fn opens_of(action: &str) -> &'static str {
        if action == "new_tab_with_shell" {
            return "menu";
        }
        if OPENS_DIALOG
            .iter()
            .any(|k| action == *k || action.strip_prefix(k).is_some_and(|r| r.starts_with(' ')))
        {
            "dialog"
        } else {
            ""
        }
    }

    /// A row for a real `Action`, label from a builder.
    fn act(
        &mut self,
        a: &Action,
        place: &'static str,
        vis: &'static str,
        label: &str,
        key: Option<String>,
    ) {
        let text = a.text();
        let kind = text.split(' ').next().unwrap_or("").to_string();
        self.rows.push(Row {
            like: String::new(),
            opens: Self::opens_of(&kind),
            action: text,
            place,
            vis,
            label: label.to_string(),
            shortcut: key.unwrap_or_default(),
            built: "builder",
            src: String::new(),
        });
    }

    /// A row read from code (no pure builder for it).
    fn code(&mut self, a: &Action, place: &'static str, vis: &'static str, label: &str, src: &str) {
        let text = a.text();
        let kind = text.split(' ').next().unwrap_or("").to_string();
        self.rows.push(Row {
            like: String::new(),
            opens: Self::opens_of(&kind),
            action: text,
            place,
            vis,
            label: label.to_string(),
            shortcut: self.keymap.label(a).unwrap_or_default(),
            built: "code",
            src: src.to_string(),
        });
    }

    /// A row for something that is not an `Action`; `like` names its nearest twin.
    fn other(
        &mut self,
        name: &str,
        like: &str,
        place: &'static str,
        vis: &'static str,
        label: &str,
        opens: &'static str,
        built: &'static str,
        src: &str,
    ) {
        self.rows.push(Row {
            action: format!("~{name}"),
            like: like.to_string(),
            place,
            vis,
            label: label.to_string(),
            shortcut: String::new(),
            opens,
            built,
            src: src.to_string(),
        });
    }

    /// A menu from a builder: `map` turns a menu item id into an `Action` (or `~name`, `like`).
    fn menu(
        &mut self,
        place: &'static str,
        vis: &'static str,
        items: &[MenuItem],
        map: impl Fn(&str) -> Option<(Result<Action, String>, String, &'static str)>,
    ) {
        self.menus.push(place);
        for it in items {
            let Some((what, like, opens)) = map(&it.id) else {
                self.rows.push(Row {
                    action: format!("~unmapped:{}", it.id),
                    like: String::new(),
                    place,
                    vis,
                    label: it.label.clone(),
                    shortcut: it.shortcut.clone().unwrap_or_default(),
                    opens: "",
                    built: "builder",
                    src: "UNMAPPED menu id".into(),
                });
                continue;
            };
            match what {
                Ok(a) => {
                    let text = a.text();
                    let kind = text.split(' ').next().unwrap_or("").to_string();
                    let opens = if opens.is_empty() {
                        Self::opens_of(&kind)
                    } else {
                        opens
                    };
                    self.rows.push(Row {
                        action: text,
                        like: String::new(),
                        place,
                        vis,
                        label: it.label.clone(),
                        shortcut: it.shortcut.clone().unwrap_or_default(),
                        opens,
                        built: "builder",
                        src: String::new(),
                    });
                }
                Err(name) => self.rows.push(Row {
                    action: format!("~{name}"),
                    like,
                    place,
                    vis,
                    label: it.label.clone(),
                    shortcut: it.shortcut.clone().unwrap_or_default(),
                    opens,
                    built: "builder",
                    src: String::new(),
                }),
            }
        }
    }

    /// The rows in the shape the guards read.
    fn ways(&self) -> guards::Ways {
        guards::Ways {
            rows: self
                .rows
                .iter()
                .map(|r| guards::Way {
                    action: r.action.clone(),
                    like: r.like.clone(),
                    place: r.place.to_string(),
                    vis: r.vis.to_string(),
                    label: r.label.clone(),
                    opens: r.opens.to_string(),
                })
                .collect(),
            menus: self.menus.iter().map(|m| m.to_string()).collect(),
        }
    }

    fn csv(&self) -> String {
        let q = |s: &str| {
            if s.contains([',', '"', '\n']) {
                format!("\"{}\"", s.replace('"', "\"\""))
            } else {
                s.to_string()
            }
        };
        let mut out = String::from("action,like,place,vis,label,shortcut,opens,built,src\n");
        for r in &self.rows {
            let _ = writeln!(
                out,
                "{},{},{},{},{},{},{},{},{}",
                q(&r.action),
                q(&r.like),
                r.place,
                r.vis,
                q(&r.label),
                q(&r.shortcut),
                r.opens,
                r.built,
                q(&r.src)
            );
        }
        out
    }
}

fn ok(a: Action) -> Option<(Result<Action, String>, String, &'static str)> {
    Some((Ok(a), String::new(), ""))
}

fn non(
    name: &str,
    like: &str,
    opens: &'static str,
) -> Option<(Result<Action, String>, String, &'static str)> {
    Some((Err(name.to_string()), like.to_string(), opens))
}

/// The first listed action that matches (by its meaning, not its text).
fn find(p: impl Fn(&Action) -> bool) -> Action {
    actions::listed()
        .into_iter()
        .find(|a| p(a))
        .expect("an action of this shape is listed")
}

fn split(dir: crate::ui::tiles::SplitDirection) -> Action {
    Action::SplitPane { direction: dir }
}

fn prof(id: &str, name: &str, exec: &str, kind: ShellKind) -> ShellProfile {
    ShellProfile {
        id: id.into(),
        name: name.into(),
        exec: exec.into(),
        args: vec![],
        kind,
    }
}

fn build() -> Dump {
    use crate::ui::arrange::ArrangeMode as AM;
    use crate::ui::tiles::SplitDirection as SD;
    let mut d = Dump::new();
    let km = Keymap::from_overrides(&BTreeMap::new());

    // ---- palette, keys, toolbar editor catalog: every listed action ---------------------------
    let listed = actions::listed();
    for a in &listed {
        d.act(a, "palette", "palette", &a.title(), None);
        for c in km.chords(a) {
            d.act(a, "key", "key", &c.pretty(), None);
        }
        if !matches!(a, Action::CustomizeToolbar) {
            d.act(a, "toolbar-catalog", "catalog", &a.title(), None);
        }
    }

    // ---- tab bar (root.rs: the tab bar, near the "Tooltips of the icon-only buttons" lines) ----
    d.code(
        &Action::NewWindow,
        "tabbar",
        "always",
        "New window",
        "root.rs:18806 (tooltip, icon only)",
    );
    d.code(
        &Action::ShowShortcuts,
        "tabbar",
        "always",
        "Keyboard shortcuts",
        "root.rs:18817 (tooltip, icon only)",
    );
    d.code(
        &Action::CommandPalette,
        "tabbar",
        "always",
        "Command palette",
        "root.rs:18818 (tooltip, icon only)",
    );
    d.code(
        &Action::Settings,
        "tabbar",
        "always",
        "Settings",
        "root.rs:18805 (tooltip, icon only)",
    );
    d.code(
        &Action::NewTabWithShell,
        "tabbar",
        "always",
        "+",
        "ui/tabs.rs:778 (the \"+\" opens the + menu)",
    );
    d.code(
        &Action::CloseTab,
        "tabbar",
        "always",
        "\u{d7}",
        "ui/tabs.rs (the x on a tab)",
    );
    d.other(
        "update-mark",
        "check_for_updates",
        "tabbar",
        "state",
        "(update mark)",
        "",
        "code",
        "root.rs: update::mark::mark_button, shown when an update is ready",
    );
    let split_items: Vec<MenuItem> = crate::entry_menus::SplitEntry::ALL
        .iter()
        .map(|e| {
            let mut it = MenuItem::new(e.id(), e.label());
            if let Some(k) = e.key(&km) {
                it = it.shortcut(k);
            }
            it
        })
        .collect();
    d.rows.push(Row {
        action: "~split-button".into(),
        like: "split_right".into(),
        place: "tabbar",
        vis: "always",
        label: crate::entry_menus::split_tooltip(None, None),
        shortcut: String::new(),
        opens: "menu",
        built: "builder",
        src: String::new(),
    });
    d.menu("tabbar/splitmenu", "menu", &split_items, |id| match id {
        "split-right" => ok(split(SD::Right)),
        "split-down" => ok(split(SD::Down)),
        "split-with-tab" => ok(Action::SplitWithTab),
        _ => None,
    });

    // ---- the "+" menu (shell_picker + layouts) -------------------------------------------------
    let profiles = vec![
        prof("pwsh", "PowerShell", r"C:\pwsh.exe", ShellKind::PowerShell),
        prof("cmd", "Command Prompt", r"C:\cmd.exe", ShellKind::Cmd),
        prof("wsl:Ubuntu", "Ubuntu (WSL)", r"C:\wsl.exe", ShellKind::Wsl),
    ];
    let keys = MenuKeys::from_labels(|a| km.label(a));
    let plan = shell_picker::build_menu(&profiles, &keys);
    let mut plus = plan.items.clone();
    plus.extend(ui_map_hooks::plus_layout_items(&[]));
    d.menu("tabbar/+menu", "menu", &plus, |id| match id {
        shell_picker::NEW_TAB_ID => ok(Action::NewTab),
        shell_picker::QUICK_CONNECT_ID => ok(Action::QuickConnect),
        shell_picker::CONTAINERS_ID => ok(Action::Containers),
        shell_picker::DISCOVER_HOSTS_ID => ok(Action::DiscoverHosts),
        "save_current" => ok(Action::SaveLayout),
        other if other.starts_with(shell_picker::SHELL_PREFIX) => non("plus.shell", "new_tab", ""),
        _ => None,
    });
    // One "Layout: <name>" row per saved layout (root/tab_menu.rs:553); no layout is made here.
    d.other(
        "plus.layout",
        "open_layout",
        "tabbar/+menu",
        "menu",
        "Layout: <name>",
        "",
        "code",
        "root/tab_menu.rs:553",
    );

    // ---- tab right-click menu ------------------------------------------------------------------
    let tab_items = ui_map_hooks::tab_items(1, 3, &km);
    let mut tab_items_full = tab_items.clone();
    if let Some(at) = tab_items_full.iter().position(|i| i.id == "save_layout") {
        tab_items_full.insert(
            at,
            MenuItem::new("open_tmux_session", "Open tmux session as tabs"),
        );
    }
    d.menu("tabmenu", "menu", &tab_items_full, |id| match id {
        "move_left" => ok(find(|a| {
            matches!(
                a,
                Action::MoveTab {
                    direction: crate::actions::TabMove::Left
                }
            )
        })),
        "move_right" => ok(find(|a| {
            matches!(
                a,
                Action::MoveTab {
                    direction: crate::actions::TabMove::Right
                }
            )
        })),
        "move_new_window" => ok(Action::MoveTabToNewWindow),
        "move_to_window" => non("tabmenu.move_to_window", "move_tab_to_new_window", "menu"),
        "split_with_tab" => ok(Action::SplitWithTab),
        "arrange_panes" => non("tabmenu.arrange_panes", "", "menu"),
        "rename" => ok(Action::RenameTab),
        "duplicate" => non("tabmenu.duplicate", "new_tab", ""),
        "reconnect" => ok(Action::Reconnect),
        "open_tmux_session" => ok(Action::OpenTmuxSession),
        "save_layout" => ok(Action::SaveLayout),
        "close" => ok(Action::CloseTab),
        "close_others" => non("tabmenu.close_others", "close_tab", ""),
        "close_right" => non("tabmenu.close_right", "close_tab", ""),
        _ => None,
    });
    d.menu("tabmenu/arrange", "menu", &arrange_items(), |id| {
        let mode = match id {
            "arrange_columns" => AM::EvenColumns,
            "arrange_rows" => AM::EvenRows,
            "arrange_grid" => AM::Grid,
            "arrange_main_stack" => AM::MainStack,
            "arrange_cascade" => AM::Cascade,
            "arrange_tile" => AM::Tile,
            _ => return None,
        };
        ok(Action::Arrange { mode })
    });
    d.menu(
        "tabmenu/tmux-window",
        "menu",
        &ui_map_hooks::tmux_window_items(),
        |id| match id {
            "rename" => ok(Action::RenameTab),
            "duplicate" => non("tabmenu.duplicate", "new_tab", ""),
            "save_layout" => ok(Action::SaveLayout),
            "close" => ok(Action::CloseTab),
            _ => None,
        },
    );

    // ---- terminal right-click menu --------------------------------------------------------------
    let st_full = crate::term_menu::MenuState {
        ssh: true,
        tmux_entry: true,
        panes: 2,
        has_block: true,
        keys: crate::term_menu::PaneKeys::from_keymap(&km),
        ..Default::default()
    };
    let st_sel = crate::term_menu::MenuState {
        selection: Some("some text".into()),
        url: Some("https://example.com".into()),
        keys: crate::term_menu::PaneKeys::from_keymap(&km),
        ..Default::default()
    };
    let term_map = |id: &str| match id {
        "copy" => non("term.copy", "", ""),
        "paste" => non("term.paste", "", ""),
        "select_all" => non("term.select_all", "", ""),
        "find" => ok(Action::FindInTerminal),
        "copy_one_line" => non("term.copy_one_line", "", ""),
        "open_link" => non("term.open_link", "", ""),
        "search_web" => non("term.search_web", "", "dialog"),
        "split_right" => ok(split(SD::Right)),
        "split_down" => ok(split(SD::Down)),
        "zoom_pane" => ok(Action::ToggleZoom),
        "detach_pane" => ok(Action::DetachPane),
        "float_pane" => ok(Action::ToggleFloatPane),
        "open_files" => ok(Action::OpenFiles),
        "port_forwards" => ok(Action::PortForwards),
        "open_tmux_session" => ok(Action::OpenTmuxSession),
        "select_command_output" => non("term.select_command_output", "copy_last_output", ""),
        "copy_command_output" => non("term.copy_command_output", "copy_last_output", ""),
        "copy_last_output" => ok(Action::CopyLastOutput),
        "previous_prompt" => ok(Action::PreviousPrompt),
        "next_prompt" => ok(Action::NextPrompt),
        "save_output_text" => ok(Action::SaveOutputText),
        "clear_scrollback" => ok(Action::ClearScrollback),
        "toggle_asciinema_record" => ok(Action::ToggleAsciinemaRecord),
        "export_asciinema" => ok(Action::ExportAsciinema),
        "toggle_observe" => ok(Action::ToggleObserveMode),
        "toggle_broadcast_opt_out" => non("term.broadcast_opt_out", "", ""),
        "close_pane" => ok(Action::ClosePane),
        _ => None,
    };
    d.menu(
        "termmenu",
        "menu",
        &crate::term_menu::items(&st_full),
        term_map,
    );
    d.menu(
        "termmenu/selection",
        "state",
        &crate::term_menu::items(&st_sel),
        term_map,
    );

    // ---- pane header (root.rs, the pane header builder) ----------------------------------------
    d.code(
        &Action::ToggleFloatPane,
        "paneheader",
        "always",
        "Float",
        "root.rs:17270 (child(\"Float\"); a floating pane shows Dock)",
    );
    d.code(
        &Action::ToggleZoom,
        "paneheader",
        "state",
        "Zoom pane",
        "root.rs:16929 (tooltip, several panes)",
    );
    d.code(
        &Action::ClosePane,
        "paneheader",
        "always",
        "Close pane",
        "root.rs:16930 (tooltip)",
    );
    d.code(
        &Action::ToggleObserveMode,
        "paneheader",
        "always",
        crate::watch_only::button_label(false),
        "root.rs:17230 (watch_only::button_label)",
    );
    d.other(
        "paneheader.options",
        "",
        "paneheader",
        "always",
        "\u{22ee}  (Pane options)",
        "menu",
        "code",
        "root.rs:17250",
    );
    d.rows.push(Row {
        action: Action::ToggleObserveMode.text(),
        like: String::new(),
        place: "paneheader/optionsmenu",
        vis: "menu",
        label: crate::watch_only::menu_label(false).into(),
        shortcut: km.label(&Action::ToggleObserveMode).unwrap_or_default(),
        opens: "",
        built: "code",
        src: "root.rs:14587".into(),
    });
    d.other(
        "term.broadcast_opt_out",
        "",
        "paneheader/optionsmenu",
        "menu",
        "Exclude from broadcast",
        "",
        "code",
        "root.rs:14598",
    );
    for z in crate::ui::floating::SnapZone::ALL {
        d.rows.push(Row {
            action: Action::SnapPane { zone: z }.text(),
            like: String::new(),
            place: "paneheader/snapmenu",
            vis: "menu",
            label: z.label().into(),
            shortcut: String::new(),
            opens: "",
            built: "builder",
            src: "root.rs:14859 (opened from a floating pane's header, root.rs:17786)".into(),
        });
    }

    // ---- bookmark, group and header menus in the sidebar ---------------------------------------
    let bm = crate::sidebar::bookmark_menu_items("ssh", false);
    d.menu("bookmarkmenu", "menu", &bm, |id| match id {
        "connect" => non("bookmark.connect", "open_bookmark", ""),
        "connect_tab" => non("bookmark.connect_tab", "open_bookmark", ""),
        "open_files" => non("bookmark.open_files", "open_files", ""),
        "edit" => non("bookmark.edit", "new_bookmark", "dialog"),
        "duplicate" => non("bookmark.duplicate", "", ""),
        "move_to" => non("bookmark.move_to", "", "dialog"),
        "up" => non("bookmark.move_up", "", ""),
        "down" => non("bookmark.move_down", "", ""),
        "connect_fresh" => non("bookmark.connect_fresh", "reconnect_fresh", ""),
        "delete" => non("bookmark.delete", "", "dialog"),
        _ => None,
    });
    // The group menu is built inline in Sidebar::open_menu_for (sidebar.rs:1987).
    for (n, l, o) in [
        ("group.new_bookmark", "New bookmark here...", "dialog"),
        ("group.new_group", "New subgroup...", "dialog"),
        ("group.rename", "Rename...", "dialog"),
        ("group.env_label", "Environment label...", "dialog"),
        ("group.move_to", "Move to group...", "dialog"),
        ("group.move_up", "Move up", ""),
        ("group.move_down", "Move down", ""),
        ("group.delete", "Delete...", "dialog"),
    ] {
        let like = match n {
            "group.new_bookmark" => "new_bookmark",
            "group.new_group" => "new_group",
            _ => "",
        };
        d.other(
            n,
            like,
            "groupmenu",
            "menu",
            l,
            o,
            "code",
            "sidebar.rs:1987",
        );
    }
    d.other(
        "sidebar.ssh_connect",
        "open_bookmark",
        "sshconfigmenu",
        "menu",
        "Connect",
        "",
        "code",
        "sidebar.rs:2032",
    );
    d.other(
        "sidebar.ssh_import_one",
        "import_ssh_config",
        "sshconfigmenu",
        "menu",
        "Import as bookmark...",
        "dialog",
        "code",
        "sidebar.rs:2033",
    );
    let add = crate::sidebar::ui_map_add_menu_items(Some("Servers"));
    d.menu("sidebar/headerplus", "menu", &add, |id| match id {
        "add_bookmark" => ok(Action::NewBookmark),
        "add_group" => ok(Action::NewGroup),
        _ => None,
    });
    d.other(
        "sidebar.headerplus",
        "new_bookmark",
        "sidebar",
        "always",
        "+ (bookmarks header)",
        "menu",
        "code",
        "sidebar.rs:1415",
    );
    d.other(
        "sidebar.search",
        "focus_search",
        "sidebar",
        "always",
        "(search box)",
        "",
        "code",
        "sidebar.rs:3851",
    );
    d.other(
        "sidebar.filter",
        "",
        "sidebar",
        "always",
        "(filter toggle)",
        "menu",
        "code",
        "sidebar.rs:3818",
    );
    d.code(
        &Action::SaveLayout,
        "sidebar/layouts",
        "always",
        "+ Save",
        "sidebar.rs:3172 (tooltip: Save current tab as a layout)",
    );
    d.code(
        &Action::OpenLayout { id: String::new() },
        "sidebar/layouts",
        "always",
        "<layout name> (row)",
        "sidebar.rs:3222",
    );
    d.other(
        "sidebar.recent_save",
        "new_bookmark",
        "sidebar/recent",
        "always",
        "Save",
        "",
        "code",
        "sidebar.rs:3474",
    );
    d.other(
        "sidebar.ssh_config_import",
        "import_ssh_config",
        "sidebar/sshconfig",
        "always",
        "Import...",
        "dialog",
        "code",
        "sidebar.rs:3535",
    );
    let empty = crate::sidebar::EMPTY_BUTTONS;
    d.other(
        "sidebar.empty_new",
        "new_bookmark",
        "sidebar/empty",
        "always",
        empty[0],
        "dialog",
        "builder",
        "sidebar.rs:5901 EMPTY_BUTTONS[0]",
    );
    d.other(
        "sidebar.empty_import",
        "import_export",
        "sidebar/empty",
        "always",
        empty[1],
        "dialog",
        "builder",
        "sidebar.rs:5901 EMPTY_BUTTONS[1]",
    );
    d.other(
        "sidebar.empty_import_compact",
        "import_export",
        "sidebar/empty-compact",
        "always",
        "Import",
        "dialog",
        "code",
        "sidebar.rs:5905 EMPTY_IMPORT_COMPACT",
    );
    d.other(
        "sidebar.empty_new_compact",
        "new_bookmark",
        "sidebar/empty-compact",
        "always",
        "New",
        "dialog",
        "code",
        "sidebar.rs:3650",
    );
    d.code(
        &Action::QuickConnect,
        "sidebar/recent",
        "state",
        "(empty Recent text names Quick connect)",
        "sidebar.rs:3400",
    );

    // ---- side toolbar (the rail) -----------------------------------------------------------------
    for icon in crate::left_panel::Icon::RAIL {
        let like = match icon {
            crate::left_panel::Icon::One(crate::left_panel::View::QuickCommands) => {
                "toggle_quick_commands"
            }
            crate::left_panel::Icon::Files => "open_files",
            _ => "",
        };
        d.other(
            &format!("rail.{}", icon.key()),
            like,
            "rail",
            "always",
            icon.label(),
            "",
            "builder",
            "left_panel.rs Icon::RAIL",
        );
    }
    d.code(
        &Action::ToggleQuickCommands,
        "rail",
        "always",
        "Quick commands",
        "root/left.rs:4118 (tooltip)",
    );
    d.code(
        &Action::OpenFiles,
        "rail/filestip",
        "always",
        "Server",
        "root/left.rs:4142 (tab of the Files icon)",
    );
    d.code(
        &Action::ToggleTransfers,
        "rail/filestip",
        "always",
        "Transfer history",
        "root/left.rs:4144 (tab of the Files icon)",
    );
    d.other(
        "rail.more",
        "",
        "rail",
        "always",
        "...  (More)",
        "menu",
        "builder",
        "entry_menus.rs MORE_TIP",
    );
    let rail_more: Vec<MenuItem> = crate::entry_menus::RailMore::ALL
        .iter()
        .map(|m| {
            let mut it = MenuItem::new(m.id(), m.label());
            if let Some(k) = m.action().and_then(|a| km.label(&a)) {
                it = it.shortcut(k);
            }
            it
        })
        .collect();
    d.menu("rail/moremenu", "menu", &rail_more, |id| match id {
        "more-ai" => ok(Action::ToggleAiAssistant),
        "more-widgets" => ok(Action::ToggleWidgets),
        "more-fleet-diff" => ok(Action::ToggleFleetDiff),
        "more-move" => non("rail.move_toolbar", "", "dialog"),
        _ => None,
    });
    d.other(
        "rail.grip_menu",
        "",
        "rail",
        "always",
        "(grip, right-click: where to put it)",
        "menu",
        "code",
        "root/left.rs:4393",
    );

    // ---- top toolbar (off by default) ------------------------------------------------------------
    for it in nekoterm_store::toolbar::default_items() {
        use nekoterm_store::toolbar::ToolbarItemKind as K;
        if let K::Button { action, label, .. } = &it.kind
            && let Ok(a) = actions::parse(action)
        {
            d.act(
                &a,
                "toptoolbar",
                "optin",
                label.as_deref().unwrap_or(""),
                None,
            );
        }
    }
    d.code(
        &Action::CustomizeToolbar,
        "toptoolbar/menu",
        "menu",
        "Customize top toolbar...",
        "root/toolbar.rs:953",
    );
    d.code(
        &Action::ToggleToolbar,
        "toptoolbar/menu",
        "menu",
        "Hide top toolbar",
        "root/toolbar.rs:970",
    );

    // ---- Welcome tab -------------------------------------------------------------------------------
    for (id, title, _desc, chord, _primary) in crate::notice_view::ui_map_welcome_cards() {
        let (name, like, opens) = match id {
            "welcome-quick-connect" => ("welcome.quick_connect", "quick_connect", "dialog"),
            "welcome-new-local" => ("welcome.new_local", "new_tab", ""),
            "welcome-import-bookmarks" => ("welcome.import", "import_export", "dialog"),
            "welcome-settings-appearance" => ("welcome.appearance", "settings", "dialog"),
            "welcome-shell-integration" => (
                "welcome.shell_integration",
                "show_shell_integration",
                "dialog",
            ),
            _ => ("welcome.other", "", ""),
        };
        let _ = chord;
        d.other(
            name,
            like,
            "welcome",
            "welcome",
            title,
            opens,
            "builder",
            "notice_view.rs welcome_cards()",
        );
    }
    d.other(
        "welcome.reopen_tabs",
        "",
        "welcome",
        "welcome",
        crate::notice_view::REOPEN_TABS_LABEL,
        "",
        "builder",
        "notice_view.rs REOPEN_TABS_LABEL",
    );
    for b in crate::notice_view::welcome_basics(&km, false) {
        let like = match b.id {
            "welcome-basic-find" => "find_in_terminal",
            "welcome-basic-split" => "split_right",
            _ => "",
        };
        d.other(
            &format!("welcome.basics.{}", b.label.to_lowercase()),
            like,
            "welcome",
            "welcome",
            b.label,
            "",
            "builder",
            "notice_view.rs welcome_basics() (text, not a button)",
        );
    }

    // ---- disconnected pane banner (disconnect.rs) --------------------------------------------------
    for a in crate::disconnect::Action::ALL {
        let (name, like, opens) = match a {
            crate::disconnect::Action::Reconnect => ("banner.reconnect", "reconnect", ""),
            crate::disconnect::Action::Edit => ("banner.edit", "", "dialog"),
            crate::disconnect::Action::Close => ("banner.close", "close_pane", ""),
        };
        d.other(
            name,
            like,
            "banner/disconnected",
            "state",
            &a.button_text(),
            opens,
            "builder",
            "disconnect.rs Action::button_text",
        );
    }
    d.code(
        &Action::Reconnect,
        "banner/disconnected",
        "state",
        "R  Reconnect",
        "disconnect.rs:320, ssh_view.rs:2401, streams/view.rs:1310",
    );
    d.code(
        &Action::CancelKeychainWait,
        "banner/keychain-wait",
        "state",
        "Cancel",
        "root.rs:19683 (bar: \"Waiting for the system keychain...\")",
    );

    // ---- serial / telnet bar (streams/view.rs) -----------------------------------------------------
    d.code(
        &Action::SerialToggleDtr,
        "streambar",
        "state",
        "DTR on/off",
        "streams/view.rs:1854 (serial tabs)",
    );
    d.code(
        &Action::SerialToggleRts,
        "streambar",
        "state",
        "RTS on/off",
        "streams/view.rs:1862 (serial tabs)",
    );
    d.code(
        &Action::SerialSendBreak,
        "streambar",
        "state",
        "BREAK",
        "streams/view.rs:1871 (serial tabs)",
    );
    d.code(
        &Action::TelnetDetails,
        "streambar",
        "state",
        "Details",
        "streams/view.rs:1884 (telnet tabs)",
    );
    d.code(
        &Action::NoticeHistory,
        "streambar",
        "state",
        "Notices (n)",
        "streams/view.rs:1844 (when there are notices)",
    );
    d.other(
        "streambar.baud_menu",
        "serial_baud_up",
        "streambar",
        "state",
        "<n> baud \u{25be}",
        "menu",
        "code",
        "streams/view.rs:1873 (serial tabs; the list sets a speed)",
    );
    d.other(
        "streambar.dismiss_one",
        "dismiss_notices",
        "streambar",
        "state",
        "\u{d7} (one notice)",
        "",
        "code",
        "streams/view.rs:2078 (removes one; Dismiss notices removes all)",
    );

    // ---- Settings page buttons that start an action (settings_ui.rs) -------------------------------
    d.code(
        &Action::ShowAbout,
        "settings/updates",
        "settings",
        "Show About",
        "settings_ui.rs:3821",
    );
    d.code(
        &Action::ReportProblem,
        "settings/updates",
        "settings",
        "Show report",
        "settings_ui.rs:3835",
    );
    d.code(
        &Action::CustomizeToolbar,
        "settings/window",
        "settings",
        "Customize top toolbar...",
        "settings_ui.rs:3596",
    );
    d.code(
        &Action::ManageMcpServers,
        "settings/ai",
        "settings",
        "Manage MCP servers...",
        "settings_ui.rs:4242",
    );
    d.code(
        &Action::SyncNow,
        "settings/updates",
        "settings",
        "Sync now...",
        "settings_ui.rs:4458",
    );
    d.code(
        &Action::ShowShellIntegration,
        "settings/shell",
        "settings",
        "Show shell integration setup",
        "settings_ui.rs:4951",
    );
    d.code(
        &Action::ManageTriggers,
        "settings/terminal",
        "settings",
        "Manage...",
        "settings_ui.rs:5145 (i18n TriggersManageBtn)",
    );
    d.code(
        &Action::Secrets,
        "settings/security",
        "settings",
        "Open saved passwords...",
        "settings_ui.rs:6451",
    );
    d.code(
        &Action::GenerateSshKey,
        "settings/security",
        "settings",
        "Generate SSH key...",
        "settings_ui.rs:6467 (i18n GenerateSshKeyBtn)",
    );
    d.code(
        &Action::ManageKnownHosts,
        "settings/security",
        "settings",
        "Manage known hosts...",
        "settings_ui.rs:6497",
    );
    d.other(
        "settings.view_keys",
        "",
        "settings/security",
        "settings",
        "View keys...",
        "dialog",
        "code",
        "settings_ui.rs:6482 (i18n ViewSshKeysBtn)",
    );
    d.other(
        "settings.themes",
        "themes",
        "settings/appearance",
        "settings",
        "(theme list on the Appearance page)",
        "",
        "code",
        "settings_ui.rs: theme list",
    );
    d.other(
        "settings.font_size",
        "font_increase",
        "settings/appearance",
        "settings",
        "Font size",
        "",
        "code",
        "settings_ui.rs: font_size row",
    );
    d.other(
        "settings.profiles",
        "open_profiles",
        "settings",
        "settings",
        "Profiles (page)",
        "",
        "code",
        "settings_ui.rs: Profiles page",
    );
    d.other(
        "settings.log_folder",
        "open_log_folder",
        "settings/logging",
        "settings",
        "(Logging page folder row)",
        "",
        "code",
        "settings_ui/logging.rs",
    );
    d.other(
        "settings.logging",
        "toggle_logging",
        "settings/logging",
        "settings",
        "(Logging page mode)",
        "",
        "code",
        "settings_ui/logging.rs",
    );

    // ---- dialogs that hold buttons for other actions ---------------------------------------------
    d.code(
        &Action::LockVault,
        "dialog/secrets",
        "state",
        "Lock now",
        "secrets_ui.rs:1839",
    );
    d.code(
        &Action::CheckForUpdates,
        "dialog/about",
        "state",
        "Check",
        "discover_ui.rs:223 (button in About)",
    );
    d.other(
        "importexport.ssh_config",
        "import_ssh_config",
        "dialog/importexport",
        "state",
        "(import from ssh config)",
        "dialog",
        "code",
        "import_export.rs:2031",
    );
    d.other(
        "fleetdiff.shell_setup",
        "show_shell_integration",
        "panel/fleetdiff",
        "state",
        "(Set up shell integration)",
        "dialog",
        "code",
        "fleet_diff_panel.rs:701",
    );
    d.other(
        "ai.manage_mcp",
        "manage_mcp_servers",
        "panel/ai",
        "state",
        "(Manage MCP)",
        "dialog",
        "code",
        "root.rs:12062 (AiPanelEvent::ManageMcp)",
    );
    d.other(
        "files.arrange",
        "files_arrangement",
        "files/bar",
        "menu",
        "Stack the two lists / The two lists side by side",
        "",
        "code",
        "root/left.rs:3389",
    );
    // Files bar "..." menu (root/left.rs:3302-3313, 3389) and other bars.
    d.other(
        "files.follow",
        "files_follow_terminal",
        "files/bar",
        "menu",
        "Follow terminal folder",
        "",
        "code",
        "root/left.rs:3302",
    );
    d.other(
        "files.goto_terminal",
        "files_go_terminal_folder",
        "files/bar",
        "menu",
        "Go to terminal folder",
        "",
        "code",
        "root/left.rs:3313",
    );
    d.code(
        &Action::StopBroadcast,
        "broadcastbar",
        "state",
        "Stop",
        "root.rs:18281 (the bar shown while broadcasting)",
    );
    d.code(
        &Action::SwitchToTab { index: 1 },
        "tabbar/tabs",
        "always",
        "(click a tab)",
        "ui/tabs.rs: the tab strip",
    );
    d.other(
        "toolbar.widget_broadcast",
        "stop_broadcast",
        "toptoolbar",
        "optin",
        "(Broadcast indicator widget)",
        "",
        "code",
        "root/toolbar.rs:1046",
    );
    d.other(
        "toolbar.widget_logging",
        "toggle_logging",
        "toptoolbar",
        "optin",
        "(Logging toggle widget)",
        "",
        "code",
        "nekoterm-store toolbar.rs default_items",
    );
    d.other(
        "tmux.row",
        "next_tmux_window",
        "tabbar/tmux-row",
        "state",
        "(tmux window row under a session tab)",
        "",
        "code",
        "root/tmux.rs; ui/tmux_rows.rs",
    );

    d
}

#[test]
#[ignore = "writes the ways-in CSV: set NEKOTERM_UI_MAP_OUT to a file path"]
fn dump_ui_ways_in() {
    let d = build();
    let csv = d.csv();
    match std::env::var("NEKOTERM_UI_MAP_OUT") {
        Ok(path) => std::fs::write(&path, csv).expect("write the CSV"),
        Err(_) => println!("{csv}"),
    }
}

/// The dump itself must stay correct: every `Action` kind appears under `palette`, and
/// nothing is left unmapped.
#[test]
fn the_ways_in_dump_covers_every_listed_action_and_maps_every_menu_item() {
    let d = build();
    for a in actions::listed() {
        let t = a.text();
        assert!(
            d.rows.iter().any(|r| r.action == t && r.place == "palette"),
            "{t} has no palette row"
        );
    }
    let bad: Vec<_> = d
        .rows
        .iter()
        .filter(|r| r.action.starts_with("~unmapped"))
        .map(|r| (&r.place, &r.label))
        .collect();
    assert!(bad.is_empty(), "menu ids the dump does not know: {bad:?}");
}

/// The allow-list file: one `rule | item | reason` per line.
const ALLOW: &str = include_str!("../ui_guards_allow.txt");

/// Prints every current break as an allow-list line (reason `TODO`), to start or refresh the file:
/// `cargo test --release -p nekoterm --lib print_guard_breaks -- --ignored --nocapture`.
#[test]
#[ignore = "prints allow-list lines for the current breaks"]
fn print_guard_breaks() {
    for b in guards::all_breaks(&build().ways()) {
        println!("{} | {} | TODO", b.rule, b.item);
    }
}

/// The UI guards (see `guards.rs`): every break is in `ui_guards_allow.txt` with a reason, and
/// every line there still matches a break.
#[test]
fn the_ui_guards_pass_with_the_allow_list() {
    let allow = guards::parse_allow(ALLOW).expect("ui_guards_allow.txt parses");
    let (open, stale) = guards::apply_allow(guards::all_breaks(&build().ways()), &allow);
    let mut msg: Vec<String> = open
        .iter()
        .map(|b| format!("[{}] {}", b.rule, b.message))
        .collect();
    msg.extend(stale);
    assert!(msg.is_empty(), "UI guard failures:\n{}", msg.join("\n"));
}
