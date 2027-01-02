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
mod needles;

use super::tab_menu::{arrange_items, pane_options_items, snap_menu_items, ui_map_hooks};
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

impl Dump {
    fn new() -> Dump {
        Dump {
            rows: Vec::new(),
            menus: Vec::new(),
            keymap: Keymap::from_overrides(&BTreeMap::new()),
        }
    }

    /// `dialog` when choosing the action opens something that asks for more (`discover::opens_dialog`,
    /// exhaustive over the actions), `menu` for the "+" button that opens a list.
    fn opens_of(a: &Action) -> &'static str {
        if matches!(a, Action::NewTabWithShell) {
            "menu"
        } else if crate::discover::opens_dialog(a) {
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
        self.rows.push(Row {
            like: String::new(),
            opens: Self::opens_of(a),
            action: text,
            place,
            vis,
            label: label.to_string(),
            shortcut: key.unwrap_or_default(),
            built: "builder",
            src: String::new(),
        });
    }

    /// A row read from code (no pure builder for it). Its file and the text that must be in it
    /// are in `needles::NEEDLES` under `<action>@<place>` (a test reads the file).
    fn code(&mut self, a: &Action, place: &'static str, vis: &'static str, label: &str) {
        let text = a.text();
        self.rows.push(Row {
            like: String::new(),
            opens: Self::opens_of(a),
            src: needles::file_of(&text, place),
            action: text,
            place,
            vis,
            label: label.to_string(),
            shortcut: self.keymap.label(a).unwrap_or_default(),
            built: "code",
        });
    }

    /// A row for something that is not an `Action`, read from code; `like` names its nearest twin;
    /// `at` is `(place, vis)`. Needle as for `code`.
    fn other(
        &mut self,
        name: &str,
        like: &str,
        at: (&'static str, &'static str),
        label: &str,
        opens: &'static str,
    ) {
        let action = format!("~{name}");
        self.rows.push(Row {
            src: needles::file_of(&action, at.0),
            action,
            like: like.to_string(),
            place: at.0,
            vis: at.1,
            label: label.to_string(),
            shortcut: String::new(),
            opens,
            built: "code",
        });
    }

    /// As `other`, for a control a builder produced (`note` says which).
    fn other_built(
        &mut self,
        name: &str,
        like: &str,
        at: (&'static str, &'static str),
        label: &str,
        opens: &'static str,
        note: &str,
    ) {
        self.rows.push(Row {
            action: format!("~{name}"),
            like: like.to_string(),
            place: at.0,
            vis: at.1,
            label: label.to_string(),
            shortcut: String::new(),
            opens,
            built: "builder",
            src: note.to_string(),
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
                    let opens = if opens.is_empty() {
                        Self::opens_of(&a)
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
                    via: via_of(r.place).to_string(),
                })
                .collect(),
            menus: self.menus.iter().map(|m| m.to_string()).collect(),
            keyboard_only: actions::listed()
                .iter()
                .filter(|a| crate::discover::keyboard_only(a))
                .map(Action::text)
                .collect(),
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
        let mut out = String::from("action,like,place,via,vis,label,shortcut,opens,built,src\n");
        for r in &self.rows {
            let _ = writeln!(
                out,
                "{},{},{},{},{},{},{},{},{},{}",
                q(&r.action),
                q(&r.like),
                r.place,
                via_of(r.place),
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

/// The action whose window or panel a place is inside: a control there is reached only through
/// that action, so it counts as a way in only when the parent has one. A new `dialog/`, `panel/`
/// or `files/` place must be added here (a test fails on `?`).
fn via_of(place: &str) -> &'static str {
    match place {
        "dialog/secrets" => "secrets",
        "dialog/importexport" => "import_export",
        "dialog/about" => "show_about",
        "panel/ai" => "toggle_ai_assistant",
        "panel/fleetdiff" => "toggle_fleet_diff",
        "files/bar" => "open_files",
        p if p.starts_with("dialog/") || p.starts_with("panel/") || p.starts_with("files/") => "?",
        _ => "",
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
    d.code(&Action::NewWindow, "tabbar", "always", "New window");
    d.code(
        &Action::ShowShortcuts,
        "tabbar",
        "always",
        "Keyboard shortcuts",
    );
    d.code(
        &Action::CommandPalette,
        "tabbar",
        "always",
        "Command palette",
    );
    d.code(&Action::Settings, "tabbar", "always", "Settings");
    d.code(&Action::NewTabWithShell, "tabbar", "always", "+");
    d.code(&Action::CloseTab, "tabbar", "always", "\u{d7}");
    d.other(
        "update-mark",
        "check_for_updates",
        ("tabbar", "state"),
        "(update mark)",
        "",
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
        "split-auto" => ok(split(SD::Auto)),
        "split-with-tab" => ok(Action::SplitWithTab),
        "split-right-local" => ok(Action::SplitPaneLocal {
            direction: SD::Right,
        }),
        "split-down-local" => ok(Action::SplitPaneLocal {
            direction: SD::Down,
        }),
        "split-auto-local" => ok(Action::SplitPaneLocal {
            direction: SD::Auto,
        }),
        "rotate-split" => ok(Action::RotateSplit),
        "equalize-splits" => ok(Action::EqualizeSplits),
        "toggle-vertical-tabs" => ok(Action::ToggleVerticalTabs),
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
        shell_picker::OPEN_CAST_REPLAY_ID => ok(Action::OpenCastReplay),
        shell_picker::TOGGLE_VISOR_ID => ok(Action::ToggleVisor),
        "save_current" => ok(Action::SaveLayout),
        other if other.starts_with(shell_picker::SHELL_PREFIX) => non("plus.shell", "new_tab", ""),
        _ => None,
    });
    // One "Layout: <name>" row per saved layout (root/tab_menu.rs:553); no layout is made here.
    d.other(
        "plus.layout",
        "open_layout",
        ("tabbar/+menu", "menu"),
        "Layout: <name>",
        "",
    );

    // ---- the tab bar's menu button (entry_menus::AppMenu) ----------------------------------------
    d.other(
        "app-menu",
        "",
        ("tabbar", "always"),
        "(menu button)",
        "menu",
    );
    for (place, page) in [
        ("tabbar/appmenu", crate::entry_menus::AppMenuPage::Top),
        (
            "tabbar/appmenu/text",
            crate::entry_menus::AppMenuPage::TextSize,
        ),
        (
            "tabbar/appmenu/security",
            crate::entry_menus::AppMenuPage::Security,
        ),
    ] {
        d.menu(
            place,
            "menu",
            &crate::entry_menus::app_menu_items(page, &km, false),
            |id| {
                let m = crate::entry_menus::AppMenu::from_id(id)?;
                match m.action() {
                    Some(a) => ok(a),
                    None => non(&format!("appmenu.{id}"), "", "menu"),
                }
            },
        );
    }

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
        "move_menu" => non("tabmenu.move_menu", "move_tab_to_new_window", "menu"),
        "split_with_tab" => ok(Action::SplitWithTab),
        "arrange_panes" => non("tabmenu.arrange_panes", "", "menu"),
        "toggle_pin" => ok(Action::TogglePinTab),
        "tab_group" => ok(Action::AssignTabGroup),
        "rename" => ok(Action::RenameTab),
        "duplicate" => non("tabmenu.duplicate", "new_tab", ""),
        "reconnect" => ok(Action::Reconnect),
        "open_tmux_session" => ok(Action::OpenTmuxSession),
        "save_layout" => ok(Action::SaveLayout),
        "close" => ok(Action::CloseTab),
        "close_more" => non("tabmenu.close_more", "close_tab", "menu"),
        _ => None,
    });
    d.menu(
        "tabmenu/close",
        "menu",
        &ui_map_hooks::close_more_list_items(&km),
        |id| match id {
            "close_others" => non("tabmenu.close_others", "close_tab", ""),
            "close_right" => non("tabmenu.close_right", "close_tab", ""),
            "reopen_closed_tab" => ok(Action::ReopenClosedTab),
            _ => None,
        },
    );
    d.menu(
        "tabmenu/group",
        "menu",
        &ui_map_hooks::tab_group_list_items(),
        |id| match id {
            "group_new" => non("tabmenu.group_new", "", "dialog"),
            "group_remove" => non("tabmenu.group_remove", "", ""),
            "group_rename" => non("tabmenu.group_rename", "", "dialog"),
            "group_recolor" => non("tabmenu.group_recolor", "", ""),
            "group_collapse" => non("tabmenu.group_collapse", "", ""),
            other if other.starts_with("group_assign:") => {
                non("tabmenu.group_assign", "assign_tab_group", "")
            }
            _ => None,
        },
    );
    d.menu(
        "tabmenu/move",
        "menu",
        &ui_map_hooks::move_list_items(1, 3, &km),
        |id| match id {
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
            "move_to_window" => non("tabmenu.move_to_window", "move_tab_to_new_window", ""),
            _ => None,
        },
    );
    d.menu("tabmenu/arrange", "menu", &arrange_items(), |id| match id {
        "arrange_columns" => ok(Action::Arrange {
            mode: AM::EvenColumns,
        }),
        "arrange_rows" => ok(Action::Arrange { mode: AM::EvenRows }),
        "arrange_grid" => ok(Action::Arrange { mode: AM::Grid }),
        "arrange_main_stack" => ok(Action::Arrange {
            mode: AM::MainStack,
        }),
        "arrange_cascade" => ok(Action::Arrange { mode: AM::Cascade }),
        "arrange_tile" => ok(Action::Arrange { mode: AM::Tile }),
        "rotate_split" => ok(Action::RotateSplit),
        "equalize_splits" => ok(Action::EqualizeSplits),
        _ => None,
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
    // Every field is written out (no `..Default::default()`): a new flag breaks this build. One
    // state with everything on (a superset of the entries, with the "on" wording) and one with
    // everything off (the plain wording), and one with a selection.
    let pane_keys = crate::term_menu::PaneKeys::from_keymap(&km);
    let st_on = crate::term_menu::MenuState {
        selection: None,
        url: None,
        file_link: Some(crate::term_menu::FileLink {
            path: "src/main.rs".into(),
            line: Some(10),
            col: None,
        }),
        ssh: true,
        tmux_entry: true,
        no_forwards: None,
        mosh: false,
        same_host: true,
        same_target: Some("shell"),
        panes: 2,
        zoomed: true,
        floating: true,
        has_block: true,
        block_failed: true,
        recording: true,
        observe: true,
        broadcast_opt_out: true,
        inband: true,
        keys: pane_keys.clone(),
    };
    // With a selection the menu is a short one (copy, link, search): its own build.
    let st_sel = crate::term_menu::MenuState {
        selection: Some("some text".into()),
        url: Some("https://example.com".into()),
        file_link: None,
        ssh: true,
        tmux_entry: true,
        no_forwards: None,
        mosh: false,
        same_host: true,
        same_target: Some("shell"),
        panes: 2,
        zoomed: true,
        floating: true,
        has_block: true,
        block_failed: true,
        recording: true,
        observe: true,
        broadcast_opt_out: true,
        inband: true,
        keys: pane_keys.clone(),
    };
    let st_off = crate::term_menu::MenuState {
        selection: None,
        url: None,
        file_link: None,
        ssh: false,
        tmux_entry: false,
        no_forwards: None,
        mosh: false,
        same_host: false,
        same_target: None,
        panes: 1,
        zoomed: false,
        floating: false,
        has_block: false,
        block_failed: false,
        recording: false,
        observe: false,
        broadcast_opt_out: false,
        inband: false,
        keys: pane_keys,
    };
    let term_map = |id: &str| match id {
        "copy" => non("term.copy", "", ""),
        "paste" => non("term.paste", "", ""),
        "select_all" => non("term.select_all", "", ""),
        "find" => ok(Action::FindInTerminal),
        "search_all_tabs" => ok(Action::SearchAllTabs),
        "copy_mode" => ok(Action::CopyMode),
        "quick_select" => ok(Action::QuickSelect),
        "swap_pane_next" => ok(Action::SwapPaneNext),
        "swap_pane_prev" => ok(Action::SwapPanePrev),
        "copy_one_line" => non("term.copy_one_line", "", ""),
        "open_link" => non("term.open_link", "", ""),
        "open_file" => non("term.open_file", "", ""),
        "search_web" => non("term.search_web", "", "browser"),
        "explain_selection" => non("term.explain_selection", "toggle_ai_assistant", ""),
        "explain_command_error" => non("term.explain_command_error", "toggle_ai_assistant", ""),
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
        "toggle_broadcast_tab" => ok(Action::ToggleBroadcast {
            scope: crate::ui::broadcast::Scope::Tab,
        }),
        "toggle_broadcast_all" => ok(Action::ToggleBroadcast {
            scope: crate::ui::broadcast::Scope::All,
        }),
        "split_right_local" => ok(Action::SplitPaneLocal {
            direction: SD::Right,
        }),
        "split_down_local" => ok(Action::SplitPaneLocal {
            direction: SD::Down,
        }),
        "open_files_pane" => ok(Action::OpenFilesPane),
        "send_file" => ok(Action::InbandSendFile),
        "receive_file" => ok(Action::InbandReceiveFile),
        "sub_pane" => non("term.sub_pane", "", "menu"),
        "sub_output" => non("term.sub_output", "", "menu"),
        "sub_session" => non("term.sub_session", "", "menu"),
        "close_pane" => ok(Action::ClosePane),
        _ => None,
    };
    d.menu(
        "termmenu",
        "menu",
        &crate::term_menu::items(&st_on),
        term_map,
    );
    // The submenus of the full menu, one place each (their rows count against the cap too).
    for (place, sub) in [
        ("termmenu/pane", crate::term_menu::Sub::Pane),
        ("termmenu/output", crate::term_menu::Sub::Output),
        ("termmenu/session", crate::term_menu::Sub::Session),
    ] {
        d.menu(
            place,
            "menu",
            &crate::term_menu::sub_items(sub, &st_on),
            term_map,
        );
    }
    d.menu(
        "termmenu/selection",
        "state",
        &crate::term_menu::items(&st_sel),
        term_map,
    );
    d.menu(
        "termmenu/off",
        "menu",
        &crate::term_menu::items(&st_off),
        term_map,
    );
    // ---- pane header (root.rs, the pane header builder) ----------------------------------------
    d.code(
        &Action::ToggleFloatPane,
        "paneheader",
        "always",
        crate::term_menu::FLOAT_BUTTON_LABEL,
    );
    d.code(&Action::ToggleZoom, "paneheader", "state", "Zoom pane");
    d.code(&Action::ClosePane, "paneheader", "always", "Close pane");
    d.code(
        &Action::ToggleObserveMode,
        "paneheader",
        "always",
        crate::watch_only::button_label(false),
    );
    d.other(
        "paneheader.options",
        "",
        ("paneheader", "always"),
        "\u{22ee}  (Pane options)",
        "menu",
    );
    d.menu(
        "paneheader/optionsmenu",
        "menu",
        &pane_options_items(false, false, km.label(&Action::ToggleObserveMode)),
        |id| match id {
            "pane_toggle_observe" => ok(Action::ToggleObserveMode),
            "pane_toggle_broadcast_opt_out" => non("term.broadcast_opt_out", "", ""),
            "toggle_broadcast_tab" => ok(Action::ToggleBroadcast {
                scope: crate::ui::broadcast::Scope::Tab,
            }),
            "toggle_broadcast_all" => ok(Action::ToggleBroadcast {
                scope: crate::ui::broadcast::Scope::All,
            }),
            _ => None,
        },
    );
    d.menu("paneheader/snapmenu", "menu", &snap_menu_items(), |id| {
        let i: usize = id.strip_prefix("snap_")?.parse().ok()?;
        let zone = crate::ui::floating::SnapZone::ALL.get(i).copied()?;
        ok(Action::SnapPane { zone })
    });
    // ---- bookmark, group and header menus in the sidebar ---------------------------------------
    let bm = crate::sidebar::bookmark_menu_items("ssh", false, true);
    d.menu("bookmarkmenu", "menu", &bm, |id| match id {
        "connect" => non("bookmark.connect", "open_bookmark", ""),
        "connect_tab" => non("bookmark.connect_tab", "open_bookmark", ""),
        "open_files" => non("bookmark.open_files", "open_files", ""),
        "env_label" => non("sidebar.env_label", "", "dialog"),
        "edit" => non("bookmark.edit", "new_bookmark", "dialog"),
        "duplicate" => non("bookmark.duplicate", "", ""),
        "move_to" => non("bookmark.move_to", "", "dialog"),
        "up" => non("bookmark.move_up", "", ""),
        "down" => non("bookmark.move_down", "", ""),
        "connect_fresh" => non("bookmark.connect_fresh", "reconnect_fresh", ""),
        "delete" => non("bookmark.delete", "", "dialog"),
        _ => None,
    });
    d.menu(
        "groupmenu",
        "menu",
        &crate::sidebar::group_menu_items(false),
        |id| match id {
            "new_bookmark" => non("group.new_bookmark", "new_bookmark", "dialog"),
            "new_group" => non("group.new_group", "new_group", "dialog"),
            "rename" => non("group.rename", "", "dialog"),
            "env_label" => non("sidebar.env_label", "", "dialog"),
            "move_to" => non("group.move_to", "", "dialog"),
            "up" => non("group.move_up", "", ""),
            "down" => non("group.move_down", "", ""),
            "delete" => non("group.delete", "", "dialog"),
            _ => None,
        },
    );
    d.menu(
        "sshconfigmenu",
        "menu",
        &crate::sidebar::ssh_config_menu_items(),
        |id| match id {
            "ssh_connect" => non("sidebar.ssh_connect", "open_bookmark", ""),
            "ssh_import_one" => non("sidebar.ssh_import_one", "import_ssh_config", "dialog"),
            _ => None,
        },
    );
    let add = crate::sidebar::ui_map_add_menu_items(Some("Servers"));
    d.menu("sidebar/headerplus", "menu", &add, |id| match id {
        "add_bookmark" => ok(Action::NewBookmark),
        "add_group" => ok(Action::NewGroup),
        "import_bookmarks" => ok(Action::ImportBookmarks),
        _ => None,
    });
    d.other(
        "sidebar.headerplus",
        "new_bookmark",
        ("sidebar", "always"),
        "+ (bookmarks header)",
        "menu",
    );
    d.other(
        "sidebar.search",
        "focus_search",
        ("sidebar", "always"),
        "(search box)",
        "",
    );
    d.other(
        "sidebar.filter",
        "",
        ("sidebar", "always"),
        "(filter toggle)",
        "menu",
    );
    d.code(
        &Action::SaveLayout,
        "sidebar/layouts",
        "always",
        crate::layouts_ui::SAVE_LAYOUT_LABEL,
    );
    d.code(
        &Action::OpenLayout { id: String::new() },
        "sidebar/layouts",
        "always",
        "<layout name> (row)",
    );
    d.other(
        "sidebar.recent_save",
        "new_bookmark",
        ("sidebar/recent", "always"),
        crate::sidebar::RECENT_SAVE_LABEL,
        "",
    );
    d.other(
        "sidebar.ssh_config_import",
        "import_ssh_config",
        ("sidebar/sshconfig", "always"),
        crate::sidebar::SSH_CONFIG_IMPORT_LABEL,
        "dialog",
    );
    let empty = crate::sidebar::EMPTY_BUTTONS;
    d.other_built(
        "sidebar.empty_new",
        "new_bookmark",
        ("sidebar/empty", "always"),
        empty[0],
        "dialog",
        "sidebar.rs:5901 EMPTY_BUTTONS[0]",
    );
    d.other_built(
        "sidebar.empty_import",
        "import_bookmarks",
        ("sidebar/empty", "always"),
        empty[1],
        "dialog",
        "sidebar.rs:5901 EMPTY_BUTTONS[1]",
    );
    d.other(
        "sidebar.empty_import_compact",
        "import_bookmarks",
        ("sidebar/empty-compact", "always"),
        crate::sidebar::EMPTY_IMPORT_COMPACT,
        "dialog",
    );
    d.other(
        "sidebar.empty_new_compact",
        "new_bookmark",
        ("sidebar/empty-compact", "always"),
        crate::sidebar::EMPTY_NEW_COMPACT,
        "dialog",
    );
    d.code(
        &Action::QuickConnect,
        "sidebar/recent",
        "state",
        "(empty Recent text names Quick connect)",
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
        d.other_built(
            &format!("rail.{}", icon.key()),
            like,
            ("rail", "always"),
            icon.label(),
            "",
            "left_panel.rs Icon::RAIL",
        );
    }
    d.code(
        &Action::ToggleQuickCommands,
        "rail",
        "always",
        "Quick commands",
    );
    // The tooltip names the view the action shows ("Server"), a view name, not the action itself.
    d.other(
        "rail.server_view",
        "open_files",
        ("rail/filestip", "always"),
        "Server",
        "",
    );
    d.code(
        &Action::ToggleTransfers,
        "rail/filestip",
        "always",
        "Transfer history",
    );
    d.other_built(
        "rail.more",
        "",
        ("rail", "always"),
        "...  (More)",
        "menu",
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
        "more-multi-runner" => ok(Action::MultiHostRunner),
        "more-flight-recorder" => ok(Action::ToggleFlightRecorder),
        "more-move" => non("rail.move_toolbar", "", "dialog"),
        _ => None,
    });
    let rail_places = super::left::rail_place_items(&crate::rail_place::menu_choices(
        crate::rail_place::Place::default(),
    ));
    d.menu("rail/placemenu", "menu", &rail_places, |id| {
        id.starts_with("rail-place-")
            .then(|| non("rail.place", "", ""))
            .flatten()
    });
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
    );
    d.code(
        &Action::ToggleToolbar,
        "toptoolbar/menu",
        "menu",
        "Hide top toolbar",
    );

    // ---- Welcome tab -------------------------------------------------------------------------------
    for (id, title, _desc, chord, _primary) in crate::notice_view::ui_map_welcome_cards() {
        let (name, like, opens) = match id {
            "welcome-quick-connect" => ("welcome.quick_connect", "quick_connect", "dialog"),
            "welcome-new-local" => ("welcome.new_local", "new_tab", ""),
            "welcome-import-bookmarks" => ("welcome.import", "import_bookmarks", "dialog"),
            "welcome-settings-appearance" => ("welcome.appearance", "settings", "dialog"),
            "welcome-shell-integration" => (
                "welcome.shell_integration",
                "show_shell_integration",
                "dialog",
            ),
            _ => ("welcome.other", "", ""),
        };
        let _ = chord;
        d.other_built(
            name,
            like,
            ("welcome", "welcome"),
            title,
            opens,
            "notice_view.rs welcome_cards()",
        );
    }
    d.other_built(
        "welcome.reopen_tabs",
        "",
        ("welcome", "welcome"),
        crate::notice_view::REOPEN_TABS_LABEL,
        "",
        "notice_view.rs REOPEN_TABS_LABEL",
    );
    for b in crate::notice_view::welcome_basics(&km, false) {
        let like = match b.id {
            "welcome-basic-find" => "find_in_terminal",
            "welcome-basic-split" => "split_right",
            _ => "",
        };
        d.other_built(
            &format!("welcome.basics.{}", b.label.to_lowercase()),
            like,
            ("welcome", "welcome"),
            b.label,
            "",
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
        d.other_built(
            name,
            like,
            ("banner/disconnected", "state"),
            &a.button_text(),
            opens,
            "disconnect.rs Action::button_text",
        );
    }
    d.code(
        &Action::Reconnect,
        "banner/disconnected",
        "state",
        "R  Reconnect",
    );
    d.code(
        &Action::CancelKeychainWait,
        "banner/keychain-wait",
        "state",
        "Cancel",
    );

    // ---- serial / telnet bar (streams/view.rs) -----------------------------------------------------
    d.code(&Action::SerialToggleHexView, "streambar", "state", "Hex");
    d.code(
        &Action::SerialToggleTimestamps,
        "streambar",
        "state",
        "Timestamps",
    );
    d.code(&Action::SerialSendHex, "streambar", "state", "Send hex");
    d.code(&Action::SerialSendFile, "streambar", "state", "Send raw...");
    d.other(
        "streambar.counters",
        "serial_reset_counters",
        ("streambar", "state"),
        "(TX / RX counters, click to reset)",
        "",
    );
    d.code(
        &Action::SerialToggleDtr,
        "streambar",
        "state",
        "DTR on / off",
    );
    d.code(
        &Action::SerialToggleRts,
        "streambar",
        "state",
        "RTS on / off",
    );
    d.code(&Action::SerialSendBreak, "streambar", "state", "BREAK");
    d.code(&Action::TelnetDetails, "streambar", "state", "Details");
    d.code(&Action::NoticeHistory, "streambar", "state", "Notices");
    d.other(
        "streambar.baud_menu",
        "serial_baud_up",
        ("streambar", "state"),
        "<n> baud \u{25be}",
        "menu",
    );
    d.other(
        "streambar.dismiss_one",
        "dismiss_notices",
        ("streambar", "state"),
        "\u{d7} (one notice)",
        "",
    );

    // ---- Settings page buttons that start an action (settings_ui.rs) -------------------------------
    d.code(
        &Action::ShowAbout,
        "settings/updates",
        "settings",
        "About NekoTerm...",
    );
    d.code(
        &Action::ReportProblem,
        "settings/updates",
        "settings",
        "Report a problem...",
    );
    d.code(
        &Action::CustomizeToolbar,
        "settings/window",
        "settings",
        "Customize top toolbar...",
    );
    d.code(
        &Action::ManageMcpServers,
        "settings/ai",
        "settings",
        "Manage MCP servers...",
    );
    d.code(
        &Action::McpBridgeActivity,
        "status-bar",
        "state",
        "MCP live bridge activity...",
    );
    d.code(
        &Action::SyncNow,
        "settings/updates",
        "settings",
        "Sync now...",
    );
    d.code(
        &Action::ShowShellIntegration,
        "settings/shell",
        "settings",
        "Set up shell integration...",
    );
    d.code(
        &Action::ManageTriggers,
        "settings/terminal",
        "settings",
        "Highlights & triggers...",
    );
    d.code(
        &Action::Secrets,
        "settings/security",
        "settings",
        "Saved passwords...",
    );
    d.code(
        &Action::GenerateSshKey,
        "settings/security",
        "settings",
        "Generate SSH key...",
    );
    d.code(
        &Action::ManageKnownHosts,
        "settings/security",
        "settings",
        "Manage known hosts...",
    );
    d.other(
        "settings.view_keys",
        "",
        ("settings/security", "settings"),
        "View keys...",
        "dialog",
    );
    d.other(
        "settings.themes",
        "themes",
        ("settings/appearance", "settings"),
        "(theme list on the Appearance page)",
        "",
    );
    d.other(
        "settings.font_size",
        "font_increase",
        ("settings/appearance", "settings"),
        "Font size",
        "",
    );
    d.other(
        "settings.profiles",
        "open_profiles",
        ("settings", "settings"),
        "Profiles (page)",
        "",
    );
    d.other(
        "settings.log_folder",
        "open_log_folder",
        ("settings/logging", "settings"),
        "(Logging page folder row)",
        "",
    );
    d.other(
        "settings.logging",
        "toggle_logging",
        ("settings/logging", "settings"),
        "(Logging page mode)",
        "",
    );

    // ---- dialogs that hold buttons for other actions ---------------------------------------------
    d.code(&Action::LockVault, "dialog/secrets", "state", "Lock now");
    d.code(
        &Action::CheckForUpdates,
        "dialog/about",
        "state",
        "Check for updates",
    );
    d.other(
        "importexport.ssh_config",
        "import_ssh_config",
        ("dialog/importexport", "state"),
        "(import from ssh config)",
        "dialog",
    );
    d.other(
        "fleetdiff.shell_setup",
        "show_shell_integration",
        ("panel/fleetdiff", "state"),
        "(Set up shell integration)",
        "dialog",
    );
    d.other(
        "ai.manage_mcp",
        "manage_mcp_servers",
        ("panel/ai", "state"),
        "(Manage MCP)",
        "dialog",
    );
    d.other(
        "files.arrange",
        "files_arrangement",
        ("files/bar", "menu"),
        "Stack the two lists / The two lists side by side",
        "",
    );
    // Files bar "..." menu (root/left.rs:3302-3313, 3389) and other bars.
    d.other(
        "files.follow",
        "files_follow_terminal",
        ("files/bar", "menu"),
        "Follow terminal folder",
        "",
    );
    d.other(
        "files.goto_terminal",
        "files_go_terminal_folder",
        ("files/bar", "menu"),
        "Go to terminal folder",
        "",
    );
    d.code(&Action::StopBroadcast, "broadcastbar", "state", "Stop");
    d.code(
        &Action::SwitchToTab { index: 1 },
        "tabbar/tabs",
        "always",
        "(click a tab)",
    );
    d.other(
        "toolbar.widget_broadcast",
        "stop_broadcast",
        ("toptoolbar", "optin"),
        "(Broadcast indicator widget)",
        "",
    );
    d.other(
        "toolbar.widget_logging",
        "toggle_logging",
        ("toptoolbar", "optin"),
        "(Logging toggle widget)",
        "",
    );
    d.other(
        "tmux.row",
        "next_tmux_window",
        ("tabbar/tmux-row", "state"),
        "(tmux window row under a session tab)",
        "",
    );
    // Twins that cover the second action of a pair by name: a click on any tmux window row, any
    // rate in the baud list, a drag of a divider (the mouse's way to resize a pane).
    d.other(
        "tmux.row_prev",
        "previous_tmux_window",
        ("tabbar/tmux-row", "state"),
        "(tmux window row under a session tab)",
        "",
    );
    d.other(
        "streambar.baud_menu_down",
        "serial_baud_down",
        ("streambar", "state"),
        "(baud list, a lower rate)",
        "",
    );
    for (name, like) in [
        ("pane.divider_left", "resize_pane_left"),
        ("pane.divider_right", "resize_pane_right"),
        ("pane.divider_up", "resize_pane_up"),
        ("pane.divider_down", "resize_pane_down"),
    ] {
        d.other(
            name,
            like,
            ("pane/divider", "always"),
            "(drag a divider)",
            "",
        );
    }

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

/// Every hand-recorded row (`built=code`) has an entry in `needles::NEEDLES` and the text of the
/// entry is still in its source file; every entry belongs to a row.
#[test]
fn every_hand_recorded_row_still_matches_its_source() {
    let d = build();
    let mut bad: Vec<String> = Vec::new();
    for r in d.rows.iter().filter(|r| r.built == "code") {
        let key = format!("{}@{}", r.action, r.place);
        match needles::NEEDLES.iter().find(|(k, _, _)| *k == key) {
            None => bad.push(format!(
                "row `{key}` ({}) has no entry in root/ui_map/needles.rs: add its file and a piece of text that is in it",
                r.label
            )),
            Some((_, file, needle)) => match needles::source(file) {
                None => bad.push(format!("`{key}`: file `{file}` is not in needles::source")),
                Some(src) if !src.replace('\r', "").contains(needle) => bad.push(format!(
                    "`{key}`: `{needle}` is no longer in {file}: the control was renamed or moved; re-read it and update the row and needles.rs"
                )),
                Some(_) => {}
            },
        }
    }
    for (k, _, _) in needles::NEEDLES {
        if !d
            .rows
            .iter()
            .any(|r| r.built == "code" && format!("{}@{}", r.action, r.place) == *k)
        {
            bad.push(format!(
                "needles.rs has `{k}` but the dump has no such hand-recorded row"
            ));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// Every `like` names a real action kind, and every `via` a listed action.
#[test]
fn every_like_and_via_names_a_real_action() {
    let d = build();
    let listed: Vec<String> = actions::listed().iter().map(Action::text).collect();
    let kind_ok = |s: &str| {
        actions::parse(s).is_ok()
            || actions::KINDS
                .iter()
                .any(|k| k.id == s.split([':', ' ']).next().unwrap_or(""))
    };
    let mut bad = Vec::new();
    for r in &d.rows {
        if !r.like.is_empty() && !kind_ok(&r.like) {
            bad.push(format!(
                "`{}`@{}: like `{}` is not an action",
                r.action, r.place, r.like
            ));
        }
        let via = via_of(r.place);
        if !via.is_empty() && !listed.iter().any(|a| a == via) {
            bad.push(format!(
                "place `{}`: parent `{via}` is not a listed action (add the place to via_of)",
                r.place
            ));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}
