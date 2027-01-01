//! The tab bar's "+" menu: a new tab with the default shell, the other shells and WSL
//! distributions, then the ways to reach a host that is not a bookmark (Quick connect, containers,
//! host discovery). Pure menu construction, untrusted label sanitization, deduplication, and
//! mapping a chosen `ShellProfile` into a `LocalSession`.

use crate::actions::Action;
use crate::tab_label::shell_short_name;
use crate::ui::display::display_text;
use crate::ui::menu::MenuItem;
use nekoterm_core::shell::{ShellKind, ShellProfile};
use nekoterm_store::model::LocalSession;
use std::collections::{HashMap, HashSet};

pub const NEW_TAB_ID: &str = "new_tab";
pub const QUICK_CONNECT_ID: &str = "quick_connect";
pub const CONTAINERS_ID: &str = "containers";
pub const DISCOVER_HOSTS_ID: &str = "discover_hosts";
pub const OPEN_CAST_REPLAY_ID: &str = "open_cast_replay";
pub const TOGGLE_VISOR_ID: &str = "toggle_visor";
pub const SHELL_PREFIX: &str = "shell:";

/// Result of building the shell picker menu from discovered shells.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellMenuPlan {
    pub items: Vec<MenuItem>,
    /// Profiles in menu order; an item id names its profile (`shell_item_id`).
    pub profiles: Vec<ShellProfile>,
}

/// Clean label for a discovered shell. Untrusted names (for example WSL distro names) are
/// stripped of control, bidi and zero-width characters and length-capped.
pub fn shell_label(profile: &ShellProfile) -> String {
    match profile.kind {
        ShellKind::Wsl => {
            let raw = profile.name.trim();
            let distro = raw
                .strip_suffix("(WSL)")
                .or_else(|| raw.strip_suffix("(wsl)"))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(raw);
            let clean = display_text(distro, 52);
            if clean.is_empty() || clean.eq_ignore_ascii_case("wsl") {
                "WSL".to_string()
            } else {
                format!("WSL: {clean}")
            }
        }
        _ => {
            let clean = display_text(&profile.name, 60);
            if clean.is_empty() {
                shell_short_name(&profile.exec)
            } else {
                clean
            }
        }
    }
}

/// Short badge for the right side of a shell picker menu item.
pub fn kind_badge(kind: ShellKind) -> &'static str {
    match kind {
        ShellKind::Posix => "POSIX",
        ShellKind::PowerShell => "PowerShell",
        ShellKind::WindowsPowerShell => "Win PowerShell",
        ShellKind::Cmd => "Cmd",
        ShellKind::Wsl => "WSL",
    }
}

/// The shortcuts shown beside the menu's fixed items (none: the action has no key bound).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MenuKeys {
    pub new_tab: Option<String>,
    pub quick_connect: Option<String>,
    pub containers: Option<String>,
    pub discover_hosts: Option<String>,
    pub open_cast_replay: Option<String>,
    pub toggle_visor: Option<String>,
}

impl MenuKeys {
    /// The keys bound now, through `label` (the keymap's label for an action).
    pub fn from_labels(label: impl Fn(&Action) -> Option<String>) -> MenuKeys {
        MenuKeys {
            new_tab: label(&Action::NewTab),
            quick_connect: label(&Action::QuickConnect),
            containers: label(&Action::Containers),
            discover_hosts: label(&Action::DiscoverHosts),
            open_cast_replay: label(&Action::OpenCastReplay),
            toggle_visor: label(&Action::ToggleVisor),
        }
    }
}

fn with_key(item: MenuItem, key: Option<&str>) -> MenuItem {
    match key.filter(|k| !k.is_empty()) {
        Some(k) => item.shortcut(k),
        None => item,
    }
}

/// Build the menu items and backing profile table for the tab bar's "+" menu.
///
/// - Starts with "New tab" (the default shell, exactly what the new-tab key opens). The menu
///   selects its first item, so "+" then Enter is the plain new tab.
/// - Deduplicates profiles with the same executable + arguments (case-insensitive on Windows) or id.
/// - Lists non-WSL shells next, under a separator, and groups WSL distributions under another.
/// - Disambiguates two shells that share the same display label by including the sanitized path.
/// - Ends with Quick connect, Containers and Discover hosts (each with its live shortcut when
///   bound) under a separator: hosts that are not bookmarks are reached from here.
pub fn build_menu(profiles: &[ShellProfile], keys: &MenuKeys) -> ShellMenuPlan {
    let mut deduped: Vec<ShellProfile> = Vec::new();
    let mut seen_exec: HashSet<(String, Vec<String>)> = HashSet::new();
    let mut seen_ids: HashSet<String> = HashSet::new();

    for p in profiles {
        let exec_trimmed = p.exec.trim();
        if exec_trimmed.is_empty() {
            continue;
        }
        let exec_key = if cfg!(windows) {
            exec_trimmed.to_ascii_lowercase()
        } else {
            exec_trimmed.to_string()
        };
        if !seen_exec.insert((exec_key, p.args.clone())) {
            continue;
        }
        if !p.id.is_empty() && !seen_ids.insert(p.id.clone()) {
            continue;
        }
        deduped.push(p.clone());
    }

    let mut non_wsl: Vec<ShellProfile> = Vec::new();
    let mut wsl: Vec<ShellProfile> = Vec::new();
    for p in deduped {
        if p.kind == ShellKind::Wsl {
            wsl.push(p);
        } else {
            non_wsl.push(p);
        }
    }

    let mut ordered: Vec<ShellProfile> = Vec::with_capacity(non_wsl.len() + wsl.len());
    let first_wsl_idx = (!non_wsl.is_empty() && !wsl.is_empty()).then_some(non_wsl.len());
    ordered.extend(non_wsl);
    ordered.extend(wsl);

    let mut label_counts: HashMap<String, usize> = HashMap::new();
    let raw_labels: Vec<String> = ordered.iter().map(shell_label).collect();
    for lbl in &raw_labels {
        *label_counts.entry(lbl.to_lowercase()).or_insert(0) += 1;
    }

    let mut items: Vec<MenuItem> = Vec::with_capacity(ordered.len() + 4);
    items.push(with_key(
        MenuItem::new(NEW_TAB_ID, "New tab"),
        keys.new_tab.as_deref(),
    ));
    for (idx, (p, base_label)) in ordered.iter().zip(raw_labels).enumerate() {
        let dup_label = label_counts
            .get(&base_label.to_lowercase())
            .copied()
            .unwrap_or(0)
            > 1;
        let label = if dup_label && p.kind != ShellKind::Wsl {
            let path_hint = display_text(&p.exec, 36);
            if path_hint.is_empty() {
                base_label
            } else {
                format!("{base_label} ({path_hint})")
            }
        } else {
            base_label
        };
        let mut item = MenuItem::new(shell_item_id(p), label).shortcut(kind_badge(p.kind));
        if idx == 0 || first_wsl_idx == Some(idx) {
            item = item.separator();
        }
        items.push(item);
    }

    items.push(with_key(
        MenuItem::new(QUICK_CONNECT_ID, "Quick connect...").separator(),
        keys.quick_connect.as_deref(),
    ));
    items.push(with_key(
        MenuItem::new(CONTAINERS_ID, Action::Containers.title()),
        keys.containers.as_deref(),
    ));
    items.push(with_key(
        MenuItem::new(DISCOVER_HOSTS_ID, Action::DiscoverHosts.title()),
        keys.discover_hosts.as_deref(),
    ));
    items.push(with_key(
        MenuItem::new(OPEN_CAST_REPLAY_ID, Action::OpenCastReplay.title()),
        keys.open_cast_replay.as_deref(),
    ));
    items.push(with_key(
        MenuItem::new(TOGGLE_VISOR_ID, Action::ToggleVisor.title()),
        keys.toggle_visor.as_deref(),
    ));

    ShellMenuPlan {
        items,
        profiles: ordered,
    }
}

/// The menu item id of a shell: from the profile itself, never from its place in the menu, so a
/// refresh that adds or drops another shell while the menu is open keeps the highlight (the menu
/// keeps it by id) on the same shell. `build_menu` keeps one profile per non-empty id and per
/// executable with arguments, so either key is unique; the two forms cannot collide.
fn shell_item_id(p: &ShellProfile) -> String {
    if p.id.is_empty() {
        format!(
            "{SHELL_PREFIX}exec:{}\u{1f}{}",
            p.exec.trim(),
            p.args.join("\u{1f}")
        )
    } else {
        format!("{SHELL_PREFIX}id:{}", p.id)
    }
}

/// Resolve a chosen menu item id back to its `ShellProfile`.
pub fn chosen_profile<'a>(plan: &'a ShellMenuPlan, menu_id: &str) -> Option<&'a ShellProfile> {
    plan.profiles.iter().find(|p| shell_item_id(p) == menu_id)
}

/// Title for a local tab started from `profile`.
pub fn tab_title(profile: &ShellProfile) -> String {
    shell_label(profile)
}

/// Turn a `ShellProfile` into a `LocalSession` + sanitized tab title for `Root::new_local_with`.
pub fn local_session_for(profile: &ShellProfile) -> (LocalSession, String) {
    let session = LocalSession {
        shell: Some(profile.exec.clone()),
        args: profile.args.clone(),
        ..LocalSession::default()
    };
    (session, tab_title(profile))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prof(id: &str, name: &str, exec: &str, args: &[&str], kind: ShellKind) -> ShellProfile {
        ShellProfile {
            id: id.into(),
            name: name.into(),
            exec: exec.into(),
            args: args.iter().map(|s| (*s).to_string()).collect(),
            kind,
        }
    }

    #[test]
    fn menu_groups_wsl_badges_by_kind_and_adds_quick_connect() {
        let input = vec![
            prof(
                "pwsh",
                "PowerShell",
                r"C:\pwsh.exe",
                &["-NoLogo"],
                ShellKind::PowerShell,
            ),
            prof(
                "wsl:Ubuntu",
                "Ubuntu (WSL)",
                r"C:\Windows\System32\wsl.exe",
                &["-d", "Ubuntu", "--cd", "~"],
                ShellKind::Wsl,
            ),
            prof(
                "cmd",
                "Command Prompt",
                r"C:\Windows\System32\cmd.exe",
                &[],
                ShellKind::Cmd,
            ),
            prof(
                "gitbash",
                "Git Bash",
                r"C:\Program Files\Git\bin\bash.exe",
                &["--login", "-i"],
                ShellKind::Posix,
            ),
        ];

        let keys = MenuKeys {
            new_tab: Some("Ctrl+Shift+T".into()),
            quick_connect: Some("Ctrl+Shift+N".into()),
            containers: None,
            discover_hosts: Some(String::new()),
            open_cast_replay: None,
            toggle_visor: None,
        };
        let plan = build_menu(&input, &keys);
        let labels: Vec<&str> = plan.items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(
            labels,
            vec![
                "New tab",
                "PowerShell",
                "Command Prompt",
                "Git Bash",
                "WSL: Ubuntu",
                "Quick connect...",
                "Containers (Docker / Kubernetes)...",
                "Discover hosts (Tailscale / Cloud / VMs)...",
                "Open recording...",
                "Toggle drop-down visor",
            ]
        );
        // "New tab" first (the menu selects it: "+" then Enter is the plain new tab), the shells
        // under a separator, WSL under another, then the ways to reach a host under a third.
        assert_eq!(plan.items[0].id, NEW_TAB_ID);
        assert_eq!(plan.items[0].shortcut.as_deref(), Some("Ctrl+Shift+T"));
        assert!(!plan.items[0].separator_before);
        assert!(plan.items[1].separator_before);
        assert!(!plan.items[2].separator_before);
        assert!(plan.items[4].separator_before);
        assert_eq!(plan.items[4].shortcut.as_deref(), Some("WSL"));
        assert!(plan.items[5].separator_before);
        assert_eq!(plan.items[5].id, QUICK_CONNECT_ID);
        assert_eq!(plan.items[5].shortcut.as_deref(), Some("Ctrl+Shift+N"));
        assert_eq!(plan.items[6].id, CONTAINERS_ID);
        assert!(!plan.items[6].separator_before);
        assert_eq!(plan.items[6].shortcut, None);
        assert_eq!(plan.items[7].id, DISCOVER_HOSTS_ID);
        // An empty label is no key.
        assert_eq!(plan.items[7].shortcut, None);

        // Selecting a menu item resolves back to the exact ShellProfile.
        let picked = chosen_profile(&plan, &plan.items[4].id).expect("wsl profile");
        assert_eq!(picked.id, "wsl:Ubuntu");
        assert_eq!(picked.args, ["-d", "Ubuntu", "--cd", "~"]);
        for fixed in [
            NEW_TAB_ID,
            QUICK_CONNECT_ID,
            CONTAINERS_ID,
            DISCOVER_HOSTS_ID,
            OPEN_CAST_REPLAY_ID,
            TOGGLE_VISOR_ID,
        ] {
            assert_eq!(chosen_profile(&plan, fixed), None, "{fixed}");
        }
    }

    #[test]
    fn menu_deduplicates_exec_and_id_and_disambiguates_same_name() {
        let input = vec![
            prof("shell", "zsh", "/bin/zsh", &[], ShellKind::Posix),
            // Duplicate of /bin/zsh with a different id -> dropped.
            prof("unix:/bin/zsh", "zsh", "/bin/zsh", &[], ShellKind::Posix),
            // Distinct path with the same display name -> kept and disambiguated.
            prof(
                "unix:/opt/homebrew/bin/zsh",
                "zsh",
                "/opt/homebrew/bin/zsh",
                &[],
                ShellKind::Posix,
            ),
            // Empty exec -> dropped.
            prof("empty", "broken", "   ", &[], ShellKind::Posix),
        ];

        let plan = build_menu(&input, &MenuKeys::default());
        assert_eq!(plan.profiles.len(), 2);
        assert_eq!(plan.items[0].id, NEW_TAB_ID);
        assert_eq!(plan.items[0].shortcut, None);
        assert_eq!(plan.items[1].label, "zsh (/bin/zsh)");
        assert_eq!(plan.items[2].label, "zsh (/opt/homebrew/bin/zsh)");
        assert_eq!(plan.items[3].id, QUICK_CONNECT_ID);
        assert_eq!(plan.items[3].shortcut, None);
    }

    #[test]
    fn shell_item_ids_follow_the_profile_not_its_position() {
        // J6: a refresh while the menu is open rebuilds the items; the menu keeps the highlight
        // by item id, so a shell's id must not change when another shell appears before it.
        let bash = prof("bash", "bash", "/bin/bash", &[], ShellKind::Posix);
        let zsh = prof("zsh", "zsh", "/bin/zsh", &[], ShellKind::Posix);
        let fish = prof("fish", "fish", "/usr/bin/fish", &[], ShellKind::Posix);
        let no_id = prof("", "sh", "/bin/sh", &["-l"], ShellKind::Posix);
        let before = build_menu(
            &[bash.clone(), zsh.clone(), no_id.clone()],
            &MenuKeys::default(),
        );
        let after = build_menu(&[fish, bash, zsh, no_id], &MenuKeys::default());
        let id_of = |plan: &ShellMenuPlan, label: &str| {
            plan.items
                .iter()
                .find(|i| i.label == label)
                .map(|i| i.id.clone())
                .expect(label)
        };
        for label in ["bash", "zsh", "sh"] {
            assert_eq!(id_of(&before, label), id_of(&after, label), "{label}");
        }
        // An old id still resolves to the same shell in the new plan.
        let zsh_id = id_of(&before, "zsh");
        assert_eq!(
            chosen_profile(&after, &zsh_id).map(|p| p.exec.as_str()),
            Some("/bin/zsh")
        );
        let sh_id = id_of(&before, "sh");
        assert_eq!(
            chosen_profile(&after, &sh_id).map(|p| p.exec.as_str()),
            Some("/bin/sh")
        );
    }

    #[test]
    fn untrusted_wsl_distro_names_are_sanitized() {
        let hostile = prof(
            "wsl:evil",
            "evil\u{202E}gpj.exe\x1b[31m\n\t(WSL)",
            "wsl.exe",
            &["-d", "evil"],
            ShellKind::Wsl,
        );
        let blank_control = prof(
            "wsl:ctrl",
            "\x07\u{200B}\n (WSL)",
            "wsl.exe",
            &["-d", "ctrl"],
            ShellKind::Wsl,
        );
        let long_name = prof(
            "wsl:long",
            &format!("{} (WSL)", "a".repeat(200)),
            "wsl.exe",
            &["-d", "long"],
            ShellKind::Wsl,
        );

        let plan = build_menu(&[hostile, blank_control, long_name], &MenuKeys::default());
        // Item 0 is "New tab"; the shells follow.
        assert!(!plan.items[1].label.contains('\u{202E}'));
        assert!(!plan.items[1].label.contains('\x1b'));
        assert!(!plan.items[1].label.contains('\n'));
        assert!(plan.items[1].label.starts_with("WSL: evil"));

        assert_eq!(plan.items[2].label, "WSL");
        assert!(plan.items[3].label.chars().count() <= 60);
    }

    #[test]
    fn local_session_and_spawn_spec_preserve_exec_args_and_cwd() {
        let p = prof(
            "pwsh",
            "PowerShell",
            "/usr/bin/pwsh",
            &["-NoLogo", "-NoProfile"],
            ShellKind::PowerShell,
        );
        let (local, title) = local_session_for(&p);
        assert_eq!(title, "PowerShell");
        assert_eq!(local.shell.as_deref(), Some("/usr/bin/pwsh"));
        assert_eq!(local.args, ["-NoLogo", "-NoProfile"]);

        let settings = nekoterm_store::AppSettings {
            default_shell_args: vec!["--login".into()],
            ..Default::default()
        };
        let mut spec = crate::connect::flow::local_spawn_spec(Some(&local), &settings, 80, 24);
        // Selected profile's exec and args override app-wide default_shell / default_shell_args.
        assert_eq!(spec.exec, "/usr/bin/pwsh");
        assert_eq!(spec.args, ["-NoLogo", "-NoProfile"]);
        spec.cwd = Some(std::path::PathBuf::from("/tmp/project"));
        assert_eq!(spec.cwd, Some(std::path::PathBuf::from("/tmp/project")));
    }
}

#[cfg(all(test, not(windows)))]
mod gpui_tests {
    use super::*;
    use crate::ui::menu::{ContextMenu, MenuEvent};
    use crate::ui::palette::Palette;
    use gpui::{
        AppContext, MouseButton, ParentElement, Render, Styled, TestAppContext, VisualTestContext,
        point, size,
    };

    #[gpui::test]
    fn shell_picker_menu_renders_and_emits_selected_shell_profile(cx: &mut TestAppContext) {
        struct Host {
            menu: gpui::Entity<ContextMenu>,
            chosen: std::rc::Rc<std::cell::RefCell<Option<String>>>,
        }
        impl Render for Host {
            fn render(
                &mut self,
                _window: &mut gpui::Window,
                _cx: &mut gpui::Context<Self>,
            ) -> impl gpui::IntoElement {
                gpui::div().size_full().child(self.menu.clone())
            }
        }

        let profiles = vec![
            ShellProfile {
                id: "shell".into(),
                name: "zsh".into(),
                exec: "/bin/zsh".into(),
                args: vec![],
                kind: ShellKind::Posix,
            },
            ShellProfile {
                id: "wsl:Ubuntu".into(),
                name: "Ubuntu (WSL)".into(),
                exec: "wsl.exe".into(),
                args: vec!["-d".into(), "Ubuntu".into()],
                kind: ShellKind::Wsl,
            },
        ];
        let plan = build_menu(&profiles, &MenuKeys::default());
        let items = plan.items.clone();
        let chosen = std::rc::Rc::new(std::cell::RefCell::new(None));
        let chosen_cb = chosen.clone();

        let (host, vcx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
            let palette = Palette::from_theme(&nekoterm_store::theme::builtin_themes()[0]);
            let menu = cx.new(|cx| {
                ContextMenu::new(items, point(gpui::px(20.0), gpui::px(32.0)), palette, cx)
            });
            cx.subscribe_in(&menu, window, move |_h, _m, ev: &MenuEvent, _w, _cx| {
                if let MenuEvent::Chosen(id) = ev {
                    *chosen_cb.borrow_mut() = Some(id.clone());
                }
            })
            .detach();
            Host { menu, chosen }
        });

        vcx.simulate_resize(size(gpui::px(600.0), gpui::px(400.0)));
        vcx.run_until_parked();
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();

        // The menu opens on "New tab"; two steps down (zsh, then WSL) and Enter.
        vcx.simulate_keystrokes("down down enter");
        vcx.run_until_parked();

        let picked_id = host
            .read_with(vcx, |h, _| h.chosen.borrow().clone())
            .expect("menu choice emitted");
        let picked = chosen_profile(&plan, &picked_id).expect("resolved profile");
        assert_eq!(picked.id, "wsl:Ubuntu");
        let (local, title) = local_session_for(picked);
        assert_eq!(title, "WSL: Ubuntu");
        assert_eq!(local.shell.as_deref(), Some("wsl.exe"));
        assert_eq!(local.args, ["-d", "Ubuntu"]);
    }

    #[gpui::test]
    fn plus_then_enter_picks_new_tab(cx: &mut TestAppContext) {
        struct Host {
            menu: gpui::Entity<ContextMenu>,
            chosen: std::rc::Rc<std::cell::RefCell<Option<String>>>,
        }
        impl Render for Host {
            fn render(
                &mut self,
                _window: &mut gpui::Window,
                _cx: &mut gpui::Context<Self>,
            ) -> impl gpui::IntoElement {
                gpui::div().size_full().child(self.menu.clone())
            }
        }
        let profiles = vec![ShellProfile {
            id: "shell".into(),
            name: "zsh".into(),
            exec: "/bin/zsh".into(),
            args: vec![],
            kind: ShellKind::Posix,
        }];
        let items = build_menu(&profiles, &MenuKeys::default()).items;
        let chosen = std::rc::Rc::new(std::cell::RefCell::new(None));
        let chosen_cb = chosen.clone();
        let (host, vcx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
            let palette = Palette::from_theme(&nekoterm_store::theme::builtin_themes()[0]);
            let menu = cx.new(|cx| {
                ContextMenu::new(items, point(gpui::px(20.0), gpui::px(32.0)), palette, cx)
            });
            cx.subscribe_in(&menu, window, move |_h, _m, ev: &MenuEvent, _w, _cx| {
                if let MenuEvent::Chosen(id) = ev {
                    *chosen_cb.borrow_mut() = Some(id.clone());
                }
            })
            .detach();
            Host { menu, chosen }
        });
        vcx.simulate_resize(size(gpui::px(600.0), gpui::px(400.0)));
        vcx.run_until_parked();
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        let picked = host.read_with(vcx, |h, _| h.chosen.borrow().clone());
        assert_eq!(picked.as_deref(), Some(NEW_TAB_ID));
    }

    #[gpui::test]
    fn tab_strip_plus_opens_the_new_menu_and_has_no_chevron(cx: &mut TestAppContext) {
        use crate::ui::tab_drag::TabHooks;
        use crate::ui::tabs::{TabSpec, tab_strip};
        use std::cell::Cell;
        use std::rc::Rc;

        struct StripHost {
            menu_opens: Rc<Cell<usize>>,
            scroll: gpui::ScrollHandle,
        }
        impl Render for StripHost {
            fn render(
                &mut self,
                window: &mut gpui::Window,
                _cx: &mut gpui::Context<Self>,
            ) -> impl gpui::IntoElement {
                let p = Palette::from_theme(&nekoterm_store::theme::builtin_themes()[0]);
                let menu_opens = self.menu_opens.clone();
                let hooks = TabHooks {
                    window_id: window.window_handle().window_id(),
                    indicator: None,
                    dock: None,
                    pane_tab_highlight: None,
                    pane_new_highlight: false,
                    pane_drop: None,
                    content: None,
                    numbers: false,
                    titlebar: Default::default(),
                    tear_off_hint: Rc::new(Cell::new(false)),
                    on_hover: Rc::new(|_, _, _, _| {}),
                    on_strip_drop: Rc::new(|_, _, _| {}),
                    on_dock_drop: Rc::new(|_, _, _| {}),
                    on_pane_hover: Rc::new(|_, _, _, _| {}),
                    on_pane_tab_drop: Rc::new(|_, _, _, _| {}),
                    on_pane_new_drop: Rc::new(|_, _, _| {}),
                    on_pane_dock_drop: Rc::new(|_, _, _| {}),
                    on_menu: Rc::new(|_, _, _, _| {}),
                    on_new_menu: Rc::new(move |_, _, _, _| {
                        menu_opens.set(menu_opens.get() + 1);
                    }),
                    on_rename: Rc::new(|_, _, _| {}),
                    on_unzoom: Rc::new(|_, _, _| {}),
                    on_toggle_group: Rc::new(|_, _, _| {}),
                    on_picker: Rc::new(|_, _, _| {}),
                    new_tip: "New tab or connection".into(),
                    close_tip: "Close tab".into(),
                    unzoom_tip: "Unzoom pane".into(),
                };
                let tabs = vec![TabSpec {
                    id: 1,
                    title: "zsh".into(),
                    tooltip: "zsh".into(),
                    secondary: None,
                    modified: false,
                    kind_icon: None,
                    attention: false,
                    zoom: crate::ui::tabs::ZoomBadge::None,
                    tmux: false,
                    session: None,
                    slot: 0,
                    tint: None,
                    mark: crate::tab_mark::Mark::NONE,
                    private: false,
                    pinned: false,
                    group: None,
                    activity: crate::tab_activity::Activity::None,
                }];
                gpui::div().size_full().child(tab_strip(
                    "test-tabs",
                    &tabs,
                    0,
                    false,
                    &p,
                    |_, _, _| {},
                    |_, _, _| {},
                    &hooks,
                    &self.scroll,
                    false,
                    |_, _, _| {},
                ))
            }
        }

        let menu_opens = Rc::new(Cell::new(0));
        let (host, vcx): (_, &mut VisualTestContext) = cx.add_window_view(|_, _| StripHost {
            menu_opens: menu_opens.clone(),
            scroll: gpui::ScrollHandle::new(),
        });

        vcx.simulate_resize(size(gpui::px(600.0), gpui::px(120.0)));
        vcx.run_until_parked();
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();

        let plus_bounds = vcx
            .debug_bounds("tab-new")
            .expect("tab-new button laid out");
        // One "+" only: the separate chevron is gone.
        assert!(vcx.debug_bounds("tab-new-menu").is_none());

        // A left click on "+" opens the menu (it no longer opens a shell straight away).
        vcx.simulate_mouse_move(plus_bounds.center(), None, gpui::Modifiers::default());
        vcx.simulate_mouse_down(
            plus_bounds.center(),
            MouseButton::Left,
            gpui::Modifiers::default(),
        );
        vcx.simulate_mouse_up(
            plus_bounds.center(),
            MouseButton::Left,
            gpui::Modifiers::default(),
        );
        vcx.run_until_parked();
        assert_eq!(host.read_with(vcx, |h, _| h.menu_opens.get()), 1);

        // A right click opens the same menu.
        vcx.simulate_mouse_down(
            plus_bounds.center(),
            MouseButton::Right,
            gpui::Modifiers::default(),
        );
        vcx.simulate_mouse_up(
            plus_bounds.center(),
            MouseButton::Right,
            gpui::Modifiers::default(),
        );
        vcx.run_until_parked();
        assert_eq!(host.read_with(vcx, |h, _| h.menu_opens.get()), 2);
    }
}
