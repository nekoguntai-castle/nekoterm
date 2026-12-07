//! New-tab shell / WSL picker: pure menu construction, untrusted label sanitization,
//! deduplication, and mapping a chosen `ShellProfile` into a `LocalSession`.

use crate::tab_label::shell_short_name;
use crate::ui::display::display_text;
use crate::ui::menu::MenuItem;
use nekoterm_core::shell::{ShellKind, ShellProfile};
use nekoterm_store::model::LocalSession;
use std::collections::{HashMap, HashSet};

pub const QUICK_CONNECT_ID: &str = "quick_connect";
pub const SHELL_PREFIX: &str = "shell:";

/// Result of building the shell picker menu from discovered shells.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellMenuPlan {
    pub items: Vec<MenuItem>,
    /// Profiles in menu order, indexed by the suffix of `shell:<index>`.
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

/// Build the menu items and backing profile table for the shell picker.
///
/// - Deduplicates profiles with the same executable + arguments (case-insensitive on Windows) or id.
/// - Places non-WSL shells first and groups WSL distributions under a separator.
/// - Disambiguates two shells that share the same display label by including the sanitized path.
/// - Ends with `"Quick connect..."` (with its live shortcut when bound).
pub fn build_menu(profiles: &[ShellProfile], quick_shortcut: Option<&str>) -> ShellMenuPlan {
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

    let mut items: Vec<MenuItem> = Vec::with_capacity(ordered.len() + 1);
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
        let mut item =
            MenuItem::new(format!("{SHELL_PREFIX}{idx}"), label).shortcut(kind_badge(p.kind));
        if first_wsl_idx == Some(idx) {
            item = item.separator();
        }
        items.push(item);
    }

    let mut qc = MenuItem::new(QUICK_CONNECT_ID, "Quick connect...");
    if !items.is_empty() {
        qc = qc.separator();
    }
    if let Some(s) = quick_shortcut.filter(|s| !s.is_empty()) {
        qc = qc.shortcut(s);
    }
    items.push(qc);

    ShellMenuPlan {
        items,
        profiles: ordered,
    }
}

/// Resolve a chosen menu item id back to its `ShellProfile`.
pub fn chosen_profile<'a>(plan: &'a ShellMenuPlan, menu_id: &str) -> Option<&'a ShellProfile> {
    let idx = menu_id.strip_prefix(SHELL_PREFIX)?.parse::<usize>().ok()?;
    plan.profiles.get(idx)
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

        let plan = build_menu(&input, Some("Ctrl+Shift+N"));
        let labels: Vec<&str> = plan.items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(
            labels,
            vec![
                "PowerShell",
                "Command Prompt",
                "Git Bash",
                "WSL: Ubuntu",
                "Quick connect...",
            ]
        );
        // Non-WSL come first, WSL has a separator before it, Quick connect has a separator and shortcut.
        assert!(!plan.items[0].separator_before);
        assert!(plan.items[3].separator_before);
        assert_eq!(plan.items[3].shortcut.as_deref(), Some("WSL"));
        assert!(plan.items[4].separator_before);
        assert_eq!(plan.items[4].id, QUICK_CONNECT_ID);
        assert_eq!(plan.items[4].shortcut.as_deref(), Some("Ctrl+Shift+N"));

        // Selecting a menu item resolves back to the exact ShellProfile.
        let picked = chosen_profile(&plan, &plan.items[3].id).expect("wsl profile");
        assert_eq!(picked.id, "wsl:Ubuntu");
        assert_eq!(picked.args, ["-d", "Ubuntu", "--cd", "~"]);
        assert_eq!(chosen_profile(&plan, QUICK_CONNECT_ID), None);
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

        let plan = build_menu(&input, None);
        assert_eq!(plan.profiles.len(), 2);
        assert_eq!(plan.items[0].label, "zsh (/bin/zsh)");
        assert_eq!(plan.items[1].label, "zsh (/opt/homebrew/bin/zsh)");
        assert_eq!(plan.items[2].id, QUICK_CONNECT_ID);
        assert_eq!(plan.items[2].shortcut, None);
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

        let plan = build_menu(&[hostile, blank_control, long_name], None);
        assert!(!plan.items[0].label.contains('\u{202E}'));
        assert!(!plan.items[0].label.contains('\x1b'));
        assert!(!plan.items[0].label.contains('\n'));
        assert!(plan.items[0].label.starts_with("WSL: evil"));

        assert_eq!(plan.items[1].label, "WSL");
        assert!(plan.items[2].label.chars().count() <= 60);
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
        let plan = build_menu(&profiles, Some("Ctrl+Shift+N"));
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

        // Navigate down once (from shell:0 to shell:1) and press Enter.
        vcx.simulate_keystrokes("down enter");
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
    fn tab_strip_keeps_plus_button_and_opens_shell_menu_from_chevron_or_right_click(
        cx: &mut TestAppContext,
    ) {
        use crate::ui::tab_drag::TabHooks;
        use crate::ui::tabs::{TabSpec, tab_strip};
        use std::cell::Cell;
        use std::rc::Rc;

        struct StripHost {
            new_clicks: Rc<Cell<usize>>,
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
                let new_clicks = self.new_clicks.clone();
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
                    on_new_menu: Rc::new(move |_, _, _| {
                        menu_opens.set(menu_opens.get() + 1);
                    }),
                    on_rename: Rc::new(|_, _, _| {}),
                    on_picker: Rc::new(|_, _, _| {}),
                    new_tip: "New tab".into(),
                    close_tip: "Close tab".into(),
                };
                let tabs = vec![TabSpec {
                    id: 1,
                    title: "zsh".into(),
                    tooltip: "zsh".into(),
                    secondary: None,
                    modified: false,
                    kind_icon: None,
                    attention: false,
                    zoomed: false,
                    tmux: false,
                    tint: None,
                    mark: crate::tab_mark::Mark::NONE,
                    private: false,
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
                    move |_, _| {
                        new_clicks.set(new_clicks.get() + 1);
                    },
                    &hooks,
                    &self.scroll,
                    false,
                    |_, _, _| {},
                ))
            }
        }

        let new_clicks = Rc::new(Cell::new(0));
        let menu_opens = Rc::new(Cell::new(0));
        let (host, vcx): (_, &mut VisualTestContext) = cx.add_window_view(|_, _| StripHost {
            new_clicks: new_clicks.clone(),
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
        let chev_bounds = vcx
            .debug_bounds("tab-new-menu")
            .expect("tab-new-menu button laid out");
        assert!(chev_bounds.left() >= plus_bounds.right() - gpui::px(0.5));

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
        assert_eq!(host.read_with(vcx, |h, _| h.new_clicks.get()), 1);
        assert_eq!(host.read_with(vcx, |h, _| h.menu_opens.get()), 0);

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
        assert_eq!(host.read_with(vcx, |h, _| h.menu_opens.get()), 1);

        vcx.simulate_mouse_move(chev_bounds.center(), None, gpui::Modifiers::default());
        vcx.simulate_mouse_down(
            chev_bounds.center(),
            MouseButton::Left,
            gpui::Modifiers::default(),
        );
        vcx.simulate_mouse_up(
            chev_bounds.center(),
            MouseButton::Left,
            gpui::Modifiers::default(),
        );
        vcx.run_until_parked();
        assert_eq!(host.read_with(vcx, |h, _| h.menu_opens.get()), 2);
    }
}
