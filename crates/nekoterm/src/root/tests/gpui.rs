//! GPUI integration and regression tests for `Root`.

mod cmd_f_routing_tests {
    use crate::root::*;
    use crate::session::{EventSource, Session, SessionEvent};
    use gpui::{KeyDownEvent, Keystroke, Modifiers, TestAppContext, VisualTestContext, size};
    use nekoterm_core::ssh::sftp::TransferQueue;
    use std::sync::mpsc::{Receiver, channel};

    struct NullSession;
    impl Session for NullSession {
        fn write(&self, _data: &[u8]) {}
        fn resize(&self, _cols: u16, _rows: u16) {}
        fn close(&self) {}
    }

    struct NullEvents(Receiver<SessionEvent>);
    impl EventSource for NullEvents {
        fn recv(&mut self) -> Option<SessionEvent> {
            self.0.recv().ok()
        }
    }

    #[gpui::test]
    fn cmd_f_routes_to_focused_files_filter_and_not_terminal_find(cx: &mut TestAppContext) {
        let (root, cx): (_, &mut VisualTestContext) = cx.add_window_view(Root::new_for_test);
        cx.simulate_resize(size(px(1000.0), px(640.0)));
        cx.run_until_parked();

        // 1. Add a terminal tab, docked LocalView, and a tabbed Files pane.
        let (_tx, rx) = channel();
        let (term, local_view, tabbed_files, tabbed_files_pane_id, term_pane_id) =
            cx.update(|window, cx| {
                let term = cx.new(|cx| {
                    TerminalView::from_connected_with(
                        crate::view::TermSettings::default(),
                        Arc::new(Theme::default()),
                        "term".into(),
                        Connected {
                            session: Arc::new(NullSession),
                            events: Box::new(NullEvents(rx)),
                        },
                        None,
                        80,
                        24,
                        cx,
                    )
                });
                let queue = TransferQueue::new(Default::default()).expect("queue");
                let tabbed_files = cx.new(|cx| {
                    crate::files::FilesView::new("tab-host".into(), queue, false, None, cx)
                });
                let start = SshStart::from_args_in(
                    &SshArgs {
                        target: "tab-host".into(),
                        ..Default::default()
                    },
                    || Ok(Arc::new(nekoterm_core::ssh::SshConfig::default())),
                )
                .expect("ssh start");
                let ssh_files =
                    cx.new(|cx| SshView::new_files_for_test(start, tabbed_files.clone(), cx));

                let (term_id, files_id, local_view) = root.update(cx, |r, cx| {
                    let term_id = PaneId::alloc();
                    let t_sub = cx.subscribe(&term, |_, _, _, _| {});
                    r.push_tab(
                        term_id,
                        Pane::Local(term.clone()),
                        "term".into(),
                        None,
                        Layers::default(),
                        LogMeta::default(),
                        None,
                        t_sub,
                        Placement::NewTab,
                        window,
                        cx,
                    );
                    let files_id = PaneId::alloc();
                    let f_sub = cx.subscribe(&ssh_files, |_, _, _, _| {});
                    r.push_tab(
                        files_id,
                        Pane::Ssh(ssh_files.clone()),
                        "files".into(),
                        None,
                        Layers::default(),
                        LogMeta::default(),
                        None,
                        f_sub,
                        Placement::NewTab,
                        window,
                        cx,
                    );
                    r.panel.sides = crate::left_panel::Sides {
                        left: Some(crate::left_panel::PanelMode::LOCAL_FILES),
                        right: None,
                        bottom: None,
                    };
                    r.sidebar_visible = true;
                    r.ensure_local(window, cx);
                    let local_view = r.local.as_ref().expect("local view").0.clone();
                    (term_id, files_id, local_view)
                });
                window.refresh();
                (term, local_view, tabbed_files, files_id, term_id)
            });
        cx.run_until_parked();

        let cmd_f = || KeyDownEvent {
            keystroke: Keystroke {
                modifiers: if cfg!(target_os = "macos") {
                    Modifiers::command()
                } else {
                    Modifiers {
                        control: true,
                        shift: true,
                        ..Modifiers::none()
                    }
                },
                key: "f".into(),
                key_char: None,
            },
            is_held: false,
        };

        // Case A: Docked LocalView focused -> Find action focuses LocalView filter, NOT terminal Find.
        cx.update(|window, cx| {
            let term_tab = root
                .read(cx)
                .ws
                .tab_index_of(term_pane_id)
                .expect("term tab");
            root.update(cx, |r, cx| {
                r.select(term_tab, window, cx);
                r.focus_dock(window, cx);
            });
            window.refresh();
        });
        cx.run_until_parked();

        cx.simulate_event(cmd_f());
        cx.run_until_parked();
        cx.update(|window, cx| {
            let local_filter = local_view.read(cx).filter_focus(cx);
            assert!(
                local_filter.is_focused(window),
                "Find in docked LocalView must focus its filter field"
            );
            assert!(
                !term.read(cx).find_open(),
                "Terminal Find must stay closed when dock LocalView is focused"
            );
            assert!(
                root.read(cx).toasts.read(cx).items().is_empty(),
                "No 'no terminal text' toast should appear"
            );
        });

        // Case B: Tabbed Files pane active & focused -> Find action focuses tabbed Files filter.
        cx.update(|window, cx| {
            let files_tab = root
                .read(cx)
                .ws
                .tab_index_of(tabbed_files_pane_id)
                .expect("files tab");
            root.update(cx, |r, cx| {
                r.select(files_tab, window, cx);
                r.intent = Some(Intent::ActivePane);
                r.sync_focus(window, cx);
            });
            window.refresh();
        });
        cx.run_until_parked();

        cx.simulate_event(cmd_f());
        cx.run_until_parked();
        cx.update(|window, cx| {
            let files_filter = tabbed_files.read(cx).filter_focus(cx);
            assert!(
                files_filter.is_focused(window),
                "Find in tabbed Files pane must focus its filter field"
            );
            assert!(!term.read(cx).find_open());
            assert!(
                root.read(cx).toasts.read(cx).items().is_empty(),
                "No 'no terminal text' toast should appear in tabbed Files pane"
            );
        });

        // Case C: Terminal tab active & focused -> Find action opens terminal Find.
        cx.update(|window, cx| {
            let term_tab = root
                .read(cx)
                .ws
                .tab_index_of(term_pane_id)
                .expect("term tab");
            root.update(cx, |r, cx| {
                r.select(term_tab, window, cx);
                r.intent = Some(Intent::ActivePane);
                r.sync_focus(window, cx);
            });
            window.refresh();
        });
        cx.run_until_parked();

        cx.simulate_event(cmd_f());
        cx.run_until_parked();
        cx.update(|_, cx| {
            assert!(
                term.read(cx).find_open(),
                "Find in a terminal tab must still open terminal Find"
            );
        });
    }
}

mod gpui_regressions {
    use crate::app::{KeymapGlobal, ProfilesGlobal, SettingsGlobal, ThemesGlobal};
    use crate::root::*;
    use crate::session::{EventSource, Session, SessionEvent};
    use alacritty_terminal::grid::Dimensions;
    use std::sync::mpsc::{Receiver, Sender, channel};

    struct NullSession;
    impl Session for NullSession {
        fn write(&self, _data: &[u8]) {}
        fn resize(&self, _cols: u16, _rows: u16) {}
        fn close(&self) {}
    }

    struct Events(Receiver<SessionEvent>);
    impl EventSource for Events {
        fn recv(&mut self) -> Option<SessionEvent> {
            self.0.recv().ok()
        }
    }

    fn make_test_root(
        cx: &mut gpui::TestAppContext,
    ) -> (Entity<Root>, &mut gpui::VisualTestContext) {
        let store = nekoterm_store::Store::open_in_memory().expect("in-memory store");
        let services = Services::new(store);
        let themes = Arc::new(nekoterm_store::theme::builtin_themes());
        let palette = Palette::from_theme(&themes[0]);
        cx.update(|cx| {
            cx.set_global(services);
            cx.set_global(palette);
            cx.set_global(SettingsGlobal(Arc::new(AppSettings::default())));
            cx.set_global(ThemesGlobal(themes.clone()));
            cx.set_global(ProfilesGlobal(Arc::new(Vec::new())));
            cx.set_global(KeymapGlobal(Keymap::default()));
        });
        let (root, vcx): (Entity<Root>, &mut gpui::VisualTestContext) =
            cx.add_window_view(Root::new_for_test);
        vcx.simulate_resize(gpui::size(px(1000.0), px(640.0)));
        vcx.update(|w, _| w.activate_window());
        vcx.run_until_parked();
        (root, vcx)
    }

    fn add_null_terminal_tab(
        root: &Entity<Root>,
        vcx: &mut gpui::VisualTestContext,
        title: &str,
    ) -> (PaneId, Entity<TerminalView>, Sender<SessionEvent>) {
        let (tx, rx) = channel();
        let mut term_out = None;
        let pane_id = PaneId::alloc();
        root.update_in(vcx, |r, window, cx| {
            let settings = r.term_settings(&Layers::default(), cx);
            let theme = r.renderer_theme(&r.settings.theme_id.clone(), &settings);
            let view = cx.new(|cx| {
                TerminalView::from_connected_with(
                    settings,
                    theme,
                    title.into(),
                    crate::session::Connected {
                        session: Arc::new(NullSession),
                        events: Box::new(Events(rx)),
                    },
                    None,
                    80,
                    24,
                    cx,
                )
            });
            term_out = Some(view.clone());
            let sub = cx.subscribe_in(&view, window, move |this, _v, ev, window, cx| match ev {
                ViewEvent::TitleChanged => this.pane_title_changed(pane_id, window, cx),
                ViewEvent::ScrollChanged
                    if this.ws.is_active(pane_id) && this.status_bar_visible() =>
                {
                    this.notify_status_bar(cx);
                }
                _ => {}
            });
            r.push_tab(
                pane_id,
                Pane::Local(view),
                title.into(),
                None,
                Layers::default(),
                LogMeta::default(),
                None,
                sub,
                Placement::NewTab,
                window,
                cx,
            );
        });
        (pane_id, term_out.expect("term"), tx)
    }

    fn split_null_terminal_pane(
        root: &Entity<Root>,
        vcx: &mut gpui::VisualTestContext,
        target: PaneId,
        title: &str,
    ) -> (PaneId, Sender<SessionEvent>) {
        let (tx, rx) = channel();
        let pane_id = PaneId::alloc();
        root.update_in(vcx, |r, window, cx| {
            let settings = r.term_settings(&Layers::default(), cx);
            let theme = r.renderer_theme(&r.settings.theme_id.clone(), &settings);
            let view = cx.new(|cx| {
                TerminalView::from_connected_with(
                    settings,
                    theme,
                    title.into(),
                    crate::session::Connected {
                        session: Arc::new(NullSession),
                        events: Box::new(Events(rx)),
                    },
                    None,
                    80,
                    24,
                    cx,
                )
            });
            let sub = cx.subscribe_in(&view, window, move |_this, _v, _ev, _w, _cx| {});
            r.push_tab(
                pane_id,
                Pane::Local(view),
                title.into(),
                None,
                Layers::default(),
                LogMeta::default(),
                None,
                sub,
                Placement::Split {
                    target,
                    axis: Axis::Horizontal,
                },
                window,
                cx,
            );
        });
        (pane_id, tx)
    }

    #[gpui::test]
    fn pane_close_on_unfocused_pane_in_broadcast_keeps_active_and_broadcast(
        cx: &mut gpui::TestAppContext,
    ) {
        let (root, vcx) = make_test_root(cx);
        let (a, _, _tx_a) = add_null_terminal_tab(&root, vcx, "A");
        let (b, _tx_b) = split_null_terminal_pane(&root, vcx, a, "B");
        let (c, _tx_c) = split_null_terminal_pane(&root, vcx, b, "C");
        root.update_in(vcx, |r, window, cx| {
            r.pane_clicked(a, window, cx);
            r.toggle_broadcast(crate::ui::broadcast::Scope::Tab, window, cx);
            assert_eq!(r.ws.active_pane_id(), Some(a));
            assert_eq!(
                crate::window_hub::global_broadcast(cx).scope(),
                Some(crate::ui::broadcast::Scope::Tab)
            );
            // Disable confirm_on_close so clicking pane-close closes B directly.
            let mut s = (*r.settings).clone();
            s.confirm_on_close = false;
            r.set_settings(Arc::new(s));
        });
        vcx.run_until_parked();
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();

        let close_b = vcx
            .debug_bounds(Box::leak(
                format!("pane-close-{}", b.raw()).into_boxed_str(),
            ))
            .expect("pane-close button bounds for B");
        vcx.simulate_click(close_b.center(), gpui::Modifiers::none());
        vcx.run_until_parked();

        root.read_with(vcx, |r, app| {
            assert!(r.ws.pane(b).is_none(), "pane B should be closed");
            assert!(r.ws.pane(c).is_some(), "pane C should remain");
            assert_eq!(
                r.ws.active_pane_id(),
                Some(a),
                "active pane A must not lose focus when closing unfocused B"
            );
            assert_eq!(
                crate::window_hub::global_broadcast(app).scope(),
                Some(crate::ui::broadcast::Scope::Tab),
                "broadcast must remain running"
            );
        });
    }

    #[gpui::test]
    fn pane_zoom_on_unfocused_pane_while_prompt_active_refuses_without_stealing_focus(
        cx: &mut gpui::TestAppContext,
    ) {
        let (root, vcx) = make_test_root(cx);
        let a = PaneId::alloc();
        root.update_in(vcx, |r, window, cx| {
            let ssh = cx.new(|cx| SshView::new_with_prompt_for_test("host-a", window, cx));
            let sub = cx.subscribe_in(&ssh, window, |_, _, _, _, _| {});
            r.push_tab(
                a,
                Pane::Ssh(ssh),
                "A".into(),
                None,
                Layers::default(),
                LogMeta::default(),
                None,
                sub,
                Placement::NewTab,
                window,
                cx,
            );
        });
        let (b, _tx_b) = split_null_terminal_pane(&root, vcx, a, "B");
        root.update_in(vcx, |r, window, cx| {
            r.pane_clicked(a, window, cx);
            assert_eq!(r.ws.active_pane_id(), Some(a));
        });
        vcx.run_until_parked();
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();

        let zoom_b = vcx
            .debug_bounds(Box::leak(format!("pane-zoom-{}", b.raw()).into_boxed_str()))
            .expect("pane-zoom button bounds for B");
        vcx.simulate_click(zoom_b.center(), gpui::Modifiers::none());
        vcx.run_until_parked();

        root.read_with(vcx, |r, _| {
            assert_eq!(
                r.ws.active_pane_id(),
                Some(a),
                "refused zoom on B must not steal focus from prompt pane A"
            );
            assert_eq!(r.ws.tabs[r.ws.active].zoomed, None);
        });
    }

    #[gpui::test]
    fn tab_zoom_pill_unzooms_active_tab_and_selects_inactive_tab_without_unzooming(
        cx: &mut gpui::TestAppContext,
    ) {
        let (root, vcx) = make_test_root(cx);
        let (a, _term_a, _tx_a) = add_null_terminal_tab(&root, vcx, "one");
        let (_b, _tx_b) = split_null_terminal_pane(&root, vcx, a, "one-b");
        let tab1_id = root.update_in(vcx, |r, window, cx| {
            r.toggle_zoom(window, cx);
            assert!(r.ws.tabs[0].zoomed.is_some());
            r.ws.tabs[0].id
        });
        // Add a second tab so tab 1 becomes inactive while still zoomed.
        let (_c, _term_c, _tx_c) = add_null_terminal_tab(&root, vcx, "two");
        vcx.run_until_parked();
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();

        root.read_with(vcx, |r, _| {
            assert_eq!(r.ws.active, 1);
            assert!(r.ws.tabs[0].zoomed.is_some());
        });

        // Clicking the pill on the inactive tab selects that tab without unzooming it.
        let selector: &'static str = Box::leak(format!("tab-zoomed-{tab1_id}").into_boxed_str());
        let pill_inactive = vcx
            .debug_bounds(selector)
            .expect("inactive zoomed tab pill bounds");
        vcx.simulate_click(pill_inactive.center(), gpui::Modifiers::none());
        vcx.run_until_parked();
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();

        root.read_with(vcx, |r, _| {
            assert_eq!(
                r.ws.active, 0,
                "clicking inactive tab pill must select the tab"
            );
            assert!(
                r.ws.tabs[0].zoomed.is_some(),
                "clicking inactive tab pill must not mutate its zoom state"
            );
        });

        // Now that tab 1 is active, clicking the pill unzooms it.
        let pill_active = vcx
            .debug_bounds(selector)
            .expect("active zoomed tab pill bounds");
        vcx.simulate_click(pill_active.center(), gpui::Modifiers::none());
        vcx.run_until_parked();

        root.read_with(vcx, |r, _| {
            assert_eq!(r.ws.active, 0);
            assert_eq!(
                r.ws.tabs[0].zoomed, None,
                "clicking active tab pill must unzoom the tab"
            );
        });
    }

    #[gpui::test]
    fn tab_zoom_pill_is_blocked_while_palette_is_open(cx: &mut gpui::TestAppContext) {
        let (root, vcx) = make_test_root(cx);
        let (a, _term_a, _tx_a) = add_null_terminal_tab(&root, vcx, "one");
        let (_b, _tx_b) = split_null_terminal_pane(&root, vcx, a, "one-b");
        let tab_id = root.update_in(vcx, |r, window, cx| {
            r.toggle_zoom(window, cx);
            assert!(r.ws.tabs[0].zoomed.is_some());
            r.open_palette(window, cx);
            r.ws.tabs[0].id
        });
        vcx.run_until_parked();
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();

        let selector: &'static str = Box::leak(format!("tab-zoomed-{tab_id}").into_boxed_str());
        let pill = vcx.debug_bounds(selector).expect("zoomed tab pill bounds");
        vcx.simulate_click(pill.center(), gpui::Modifiers::none());
        vcx.run_until_parked();

        root.read_with(vcx, |r, _| {
            assert!(
                r.ws.tabs[0].zoomed.is_some(),
                "clicking tab unzoom pill while palette is open must be blocked"
            );
        });
    }

    #[gpui::test]
    fn tab_picker_updates_keyboard_gate_on_open_and_escape(cx: &mut gpui::TestAppContext) {
        let (root, vcx) = make_test_root(cx);
        let (_id, _term, _tx) = add_null_terminal_tab(&root, vcx, "one");
        vcx.run_until_parked();
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();

        vcx.update(|window, cx| {
            assert!(crate::ui::focus::terminal_accepts_input(window, cx));
            assert!(crate::ui::focus::terminal_accepts_click(window, cx));
        });

        root.update_in(vcx, |r, window, cx| {
            r.open_tab_picker(gpui::point(px(20.0), px(20.0)), window, cx);
        });
        vcx.run_until_parked();
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();

        vcx.update(|window, cx| {
            assert!(
                !crate::ui::focus::terminal_accepts_click(window, cx),
                "terminal must not accept clicks while tab picker is open"
            );
        });

        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();

        vcx.update(|window, cx| {
            assert!(
                crate::ui::focus::terminal_accepts_input(window, cx),
                "terminal must accept input immediately after Escape closes tab picker"
            );
            assert!(
                crate::ui::focus::terminal_accepts_click(window, cx),
                "terminal must accept clicks immediately after Escape closes tab picker"
            );
        });
    }

    #[gpui::test]
    fn a_dialog_publishes_its_own_windows_gate_and_closing_it_clears_it(
        cx: &mut gpui::TestAppContext,
    ) {
        let (root, vcx) = make_test_root(cx);
        let (_id, _term, _tx) = add_null_terminal_tab(&root, vcx, "one");
        vcx.run_until_parked();
        root.update_in(vcx, |r, window, cx| {
            r.open_dialog(DialogKind::About, window, cx);
        });
        vcx.update(|window, cx| {
            let (owner, modals_open, dialog_open) =
                crate::ui::focus::WindowGates::read(window, cx, |g| {
                    let g = g.expect("this window published a gate");
                    (g.owner, g.modals_open, g.dialog_open)
                });
            assert!(matches!(owner, Some(Layer::Modal(_))));
            assert!(modals_open && dialog_open);
            assert!(!crate::ui::focus::terminal_accepts_input(window, cx));
            // Another window's gate is not this one's: a window that never published accepts.
            let other =
                crate::ui::focus::WindowGates::read_id(gpui::WindowId::from(u64::MAX), cx, |g| {
                    g.is_none()
                });
            assert!(other);
        });
        let id = root.read_with(vcx, |r, _| r.modals[0].id);
        root.update_in(vcx, |r, window, cx| r.remove_modal(id, window, cx));
        vcx.update(|window, cx| {
            assert!(crate::ui::focus::terminal_accepts_input(window, cx));
            let open = crate::ui::focus::WindowGates::read(window, cx, |g| {
                g.is_some_and(|g| g.modals_open || g.dialog_open)
            });
            assert!(!open);
        });
    }

    #[gpui::test]
    fn a_press_in_the_panes_takes_the_keyboard_from_the_sidebar_even_when_it_focuses_nothing(
        cx: &mut gpui::TestAppContext,
    ) {
        let (root, vcx) = make_test_root(cx);
        let (_id, _term, _tx) = add_null_terminal_tab(&root, vcx, "one");
        vcx.run_until_parked();
        root.update_in(vcx, |r, window, cx| {
            // The user has the keyboard in the sidebar (a click or the focus-sidebar shortcut).
            r.sidebar_visible = true;
            r.key_home = Home::Sidebar;
            assert_eq!(r.focus_state(window, cx).owner(), Layer::Sidebar);
            // A press on a divider or a float header: no view takes gpui focus.
            r.pointer_in(Region::Panes, window, cx);
            assert_eq!(r.key_home, Home::Panes);
            assert_eq!(r.focus_state(window, cx).owner(), Layer::Terminal);
            // A press on a label in the AI drawer puts it there; one in the panes takes it back.
            r.ai_panel_visible = true;
            r.pointer_in(Region::AiPanel, window, cx);
            assert_eq!(r.focus_state(window, cx).owner(), Layer::AiPanel);
            r.pointer_in(Region::Panes, window, cx);
            assert_eq!(r.focus_state(window, cx).owner(), Layer::Terminal);
        });
        vcx.run_until_parked();
        root.read_with(vcx, |r, _| assert_eq!(r.key_home, Home::Panes));
    }

    #[gpui::test]
    fn a_press_in_the_panes_under_a_dialog_leaves_the_home_alone(cx: &mut gpui::TestAppContext) {
        let (root, vcx) = make_test_root(cx);
        let (_id, _term, _tx) = add_null_terminal_tab(&root, vcx, "one");
        vcx.run_until_parked();
        root.update_in(vcx, |r, window, cx| {
            r.sidebar_visible = true;
            r.key_home = Home::Sidebar;
            r.open_dialog(DialogKind::About, window, cx);
            let before = r.key_home;
            r.pointer_in(Region::Panes, window, cx);
            assert_eq!(r.key_home, before, "the dialog keeps the keyboard");
            assert!(matches!(r.focus_state(window, cx).owner(), Layer::Modal(_)));
        });
    }

    #[gpui::test]
    fn focus_state_reads_the_shown_home_not_the_raw_one(cx: &mut gpui::TestAppContext) {
        let (root, vcx) = make_test_root(cx);
        let (_id, _term, _tx) = add_null_terminal_tab(&root, vcx, "one");
        vcx.run_until_parked();
        root.update_in(vcx, |r, window, cx| {
            r.key_home = Home::Sidebar;
            r.sidebar_visible = false;
            assert_eq!(
                r.focus_state(window, cx).owner(),
                Layer::Terminal,
                "a hidden sidebar cannot keep the keyboard"
            );
            r.ai_panel_visible = false;
            r.key_home = Home::AiPanel;
            assert_eq!(r.focus_state(window, cx).owner(), Layer::Terminal);
        });
    }

    #[gpui::test]
    fn status_bar_updates_scrollback_and_clears_on_bottom(cx: &mut gpui::TestAppContext) {
        let (root, vcx) = make_test_root(cx);
        let (id, term, tx) = add_null_terminal_tab(&root, vcx, "scroll");
        root.update_in(vcx, |r, window, cx| {
            let mut s = (*r.settings).clone();
            crate::status_bar::set_enabled(&mut s, true);
            r.set_settings(Arc::new(s));
            r.pane_clicked(id, window, cx);
            cx.notify();
        });
        vcx.run_until_parked();
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();
        // Feed enough lines so the terminal builds scrollback history.
        let mut payload = String::new();
        for i in 0..80 {
            payload.push_str(&format!("line {i}\r\n"));
        }
        let _ = tx.send(SessionEvent::Output(payload.into_bytes().into()));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let ready = term.read_with(vcx, |t, _| {
                t.terminal()
                    .is_some_and(|tv| tv.term.lock().grid().history_size() >= 20)
            });
            if ready {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "scrollback history did not arrive"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
            vcx.executor()
                .advance_clock(std::time::Duration::from_millis(50));
            vcx.run_until_parked();
        }
        vcx.run_until_parked();
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();

        root.read_with(vcx, |r, cx| {
            let m = r.status_bar_model(cx).expect("status bar enabled");
            assert_eq!(m.scrollback, None);
        });
        assert!(vcx.debug_bounds("sb-scrollback").is_none());

        // Scroll up via Shift+PageUp -> ViewEvent::ScrollChanged triggers status bar update
        // without any manual refresh.
        vcx.simulate_keystrokes("shift-pageup");
        vcx.run_until_parked();

        let off = term.read_with(vcx, |t, _| t.scrollback_offset());
        assert!(off > 0, "expected positive scrollback offset, got {off}");
        root.read_with(vcx, |r, cx| {
            let m = r.status_bar_model(cx).expect("status bar enabled");
            assert_eq!(
                m.scrollback.as_deref(),
                Some(format!("\u{2191}{off}").as_str())
            );
        });
        assert!(
            vcx.debug_bounds("sb-scrollback").is_some(),
            "scrollback badge must render in status bar after scrolling up"
        );

        // Return to bottom by sending a key -> scrollback badge clears.
        vcx.simulate_keystrokes("a");
        vcx.run_until_parked();

        assert_eq!(term.read_with(vcx, |t, _| t.scrollback_offset()), 0);
        root.read_with(vcx, |r, cx| {
            let m = r.status_bar_model(cx).expect("status bar enabled");
            assert_eq!(m.scrollback, None);
        });
    }

    #[gpui::test]
    fn scroll_changed_rerenders_status_bar_without_notifying_root(cx: &mut gpui::TestAppContext) {
        let (root, vcx) = make_test_root(cx);
        let root_notifies = Rc::new(Cell::new(0usize));
        let root_notifies_obs = root_notifies.clone();
        let _obs = vcx.update(|_w, app| {
            app.observe(&root, move |_, _| {
                root_notifies_obs.set(root_notifies_obs.get() + 1);
            })
        });
        let (tx, rx) = channel();
        let pane_id = PaneId::alloc();
        let mut term_out = None;
        root.update_in(vcx, |r, window, cx| {
            let settings = r.term_settings(&Layers::default(), cx);
            let theme = r.renderer_theme(&r.settings.theme_id.clone(), &settings);
            let view = cx.new(|cx| {
                TerminalView::from_connected_with(
                    settings,
                    theme,
                    "scroll-iso".into(),
                    crate::session::Connected {
                        session: Arc::new(NullSession),
                        events: Box::new(Events(rx)),
                    },
                    None,
                    80,
                    24,
                    cx,
                )
            });
            term_out = Some(view.clone());
            // Use the production `subscribe_pane` wiring so the real `ViewEvent::ScrollChanged`
            // arm is exercised end-to-end.
            let pane = Pane::Local(view);
            let sub = r.subscribe_pane(pane_id, &pane, None, window, cx);
            r.push_tab(
                pane_id,
                pane,
                "scroll-iso".into(),
                None,
                Layers::default(),
                LogMeta::default(),
                None,
                sub,
                Placement::NewTab,
                window,
                cx,
            );
            let mut s = (*r.settings).clone();
            crate::status_bar::set_enabled(&mut s, true);
            r.set_settings(Arc::new(s));
            r.pane_clicked(pane_id, window, cx);
            cx.notify();
        });
        let term = term_out.expect("term");
        vcx.run_until_parked();
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();

        // Populate scrollback history.
        let mut payload = String::new();
        for i in 0..80 {
            payload.push_str(&format!("line {i}\r\n"));
        }
        let _ = tx.send(SessionEvent::Output(payload.into_bytes().into()));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let ready = term.read_with(vcx, |t, _| {
                t.terminal()
                    .is_some_and(|tv| tv.term.lock().grid().history_size() >= 20)
            });
            if ready {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "scrollback history did not arrive"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
            vcx.executor()
                .advance_clock(std::time::Duration::from_millis(50));
            vcx.run_until_parked();
        }
        vcx.run_until_parked();
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();

        // 1. Plain TerminalView notify (simulating high-frequency PTY output without scrolling)
        //    must reuse the cached StatusBarView without re-rendering it or notifying Root.
        let notifies_before_pty = root_notifies.get();
        let sb_before_pty = root.read_with(vcx, |r, cx| r.status_bar_render_count_for_test(cx));
        term.update(vcx, |_, cx| cx.notify());
        vcx.run_until_parked();
        let sb_after_pty = root.read_with(vcx, |r, cx| r.status_bar_render_count_for_test(cx));
        assert_eq!(
            sb_after_pty, sb_before_pty,
            "cached StatusBarView must skip render on unrelated TerminalView output frames"
        );
        assert_eq!(
            root_notifies.get(),
            notifies_before_pty,
            "TerminalView output must not notify Root"
        );

        // 2. Scroll up: ViewEvent::ScrollChanged notifies and re-renders StatusBarView with the
        //    new scrollback offset while Root itself is NOT notified.
        let notifies_before_scroll = root_notifies.get();
        let sb_before_scroll = sb_after_pty;
        vcx.simulate_keystrokes("shift-pageup");
        vcx.run_until_parked();

        let off = term.read_with(vcx, |t, _| t.scrollback_offset());
        assert!(off > 0, "expected positive scrollback offset, got {off}");
        let sb_after_scroll = root.read_with(vcx, |r, cx| {
            let m = r.status_bar_model(cx).expect("status bar enabled");
            assert_eq!(
                m.scrollback.as_deref(),
                Some(format!("\u{2191}{off}").as_str())
            );
            r.status_bar_render_count_for_test(cx)
        });
        assert!(
            vcx.debug_bounds("sb-scrollback").is_some(),
            "scrollback badge must render in StatusBarView"
        );
        assert!(
            sb_after_scroll > sb_before_scroll,
            "StatusBarView must re-render on ScrollChanged (before={sb_before_scroll}, after={sb_after_scroll})"
        );
        assert_eq!(
            root_notifies.get(),
            notifies_before_scroll,
            "Root must NOT be notified on ScrollChanged"
        );
    }

    #[gpui::test]
    fn transfer_update_with_unchanged_rail_badge_skips_root_notification(
        cx: &mut gpui::TestAppContext,
    ) {
        use nekoterm_core::inband::{Direction, Protocol};

        let (root, vcx) = super::gpui_tests::open_test_root(cx);
        let root_notifies = Rc::new(Cell::new(0usize));
        let root_notifies_obs = root_notifies.clone();
        let _obs = vcx.update(|_w, app| {
            app.observe(&root, move |_, _| {
                root_notifies_obs.set(root_notifies_obs.get() + 1);
            })
        });
        let (pane_id, term, _tx) = add_null_terminal_tab(&root, vcx, "xfer");
        root.update_in(vcx, |r, window, cx| {
            r.pane_clicked(pane_id, window, cx);
            assert!(!r.status_bar_visible());
            assert!(!r.widgets_panel_visible);
            cx.notify();
        });
        vcx.run_until_parked();
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();

        // Settle initial StripData snapshot for the newly added pane.
        root.update(vcx, |r, cx| r.refresh_transfers_from_other_window(cx));
        vcx.run_until_parked();

        // 1. Status bar hidden, widgets panel hidden, rail badge unchanged (0 -> 0):
        //    neither Root notify nor Root render runs.
        let notifies_0 = root_notifies.get();
        let renders_0 = root.read_with(vcx, |r, _| r.render_count_for_test());
        root.update(vcx, |r, cx| r.refresh_transfers_from_other_window(cx));
        vcx.run_until_parked();
        assert_eq!(
            root_notifies.get(),
            notifies_0,
            "Root must NOT be notified when rail badge is unchanged and widgets panel is hidden"
        );
        assert_eq!(
            root.read_with(vcx, |r, _| r.render_count_for_test()),
            renders_0,
            "Root must NOT re-render when status bar is hidden and rail badge is unchanged"
        );

        // 2. Enable status bar: unchanged rail badge (0 -> 0) with widgets panel closed notifies
        //    and re-renders StatusBarView without notifying Root.
        root.update(vcx, |r, cx| {
            let mut s = (*r.settings).clone();
            crate::status_bar::set_enabled(&mut s, true);
            r.set_settings(Arc::new(s));
            cx.notify();
        });
        vcx.run_until_parked();
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();

        let notifies_before = root_notifies.get();
        let sb_before = root.read_with(vcx, |r, cx| r.status_bar_render_count_for_test(cx));
        root.update(vcx, |r, cx| r.refresh_transfers_from_other_window(cx));
        vcx.run_until_parked();
        let sb_after_noop = root.read_with(vcx, |r, cx| r.status_bar_render_count_for_test(cx));
        assert!(
            sb_after_noop > sb_before,
            "StatusBarView must re-render on transfer update"
        );
        assert_eq!(
            root_notifies.get(),
            notifies_before,
            "Root must NOT be notified when rail badge state is unchanged and widgets panel is hidden"
        );

        // 3. Starting an active in-band transfer changes the running count (0 -> 1) before the
        //    next frame paints: Root MUST be notified to update the Files rail icon badge.
        vcx.update(|_w, app| {
            term.update(app, |tv, _| {
                tv.inband.state.start_manual(
                    1,
                    Direction::Download,
                    Protocol::Ymodem { g: false },
                    None,
                );
            });
            root.update(app, |r, cx| r.refresh_transfers_from_other_window(cx));
        });
        vcx.run_until_parked();
        let notifies_after_start = root_notifies.get();
        let sb_after_start = root.read_with(vcx, |r, cx| r.status_bar_render_count_for_test(cx));
        assert!(
            notifies_after_start > notifies_before,
            "Root must be notified when rail transfer count changes (0 -> 1)"
        );
        assert!(sb_after_start > sb_after_noop);

        // 4. Subsequent progress tick while count stays 1 -> 1 (widgets panel closed):
        //    StatusBarView re-renders while Root is NOT notified.
        root.update(vcx, |r, cx| r.refresh_transfers_from_other_window(cx));
        vcx.run_until_parked();
        let sb_after_tick = root.read_with(vcx, |r, cx| r.status_bar_render_count_for_test(cx));
        assert!(
            sb_after_tick > sb_after_start,
            "StatusBarView must re-render on progress tick"
        );
        assert_eq!(
            root_notifies.get(),
            notifies_after_start,
            "Root must NOT be notified on steady-state transfer progress tick (1 -> 1)"
        );

        // 5. With Widgets panel open and unchanged rail badge (1 -> 1), Root is still NOT
        //    notified (WidgetsPanel refreshes its own fleet summary on its 1s timer), while
        //    StatusBarView still re-renders.
        root.update_in(vcx, |r, window, cx| {
            r.toggle_widgets_panel(window, cx);
        });
        vcx.run_until_parked();
        let notifies_with_widgets = root_notifies.get();
        let sb_before_widgets_tick =
            root.read_with(vcx, |r, cx| r.status_bar_render_count_for_test(cx));
        root.update(vcx, |r, cx| r.refresh_transfers_from_other_window(cx));
        vcx.run_until_parked();
        assert_eq!(
            root_notifies.get(),
            notifies_with_widgets,
            "WidgetsPanel refreshes on its own timer; unchanged rail badge must not notify Root"
        );
        assert!(
            root.read_with(vcx, |r, cx| r.status_bar_render_count_for_test(cx))
                > sb_before_widgets_tick,
            "StatusBarView must still re-render on transfer update"
        );
    }

    #[gpui::test]
    fn font_zoom_and_bounds_resize_update_cached_status_bar_dimensions(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::actions::FontChange;

        let (root, vcx) = make_test_root(cx);
        let root_notifies = Rc::new(Cell::new(0usize));
        let root_notifies_obs = root_notifies.clone();
        let _obs = vcx.update(|_w, app| {
            app.observe(&root, move |_, _| {
                root_notifies_obs.set(root_notifies_obs.get() + 1);
            })
        });

        let (tx, rx) = channel();
        let _tx = tx;
        let pane_id = PaneId::alloc();
        let mut ssh_out = None;
        let mut term_out = None;
        root.update_in(vcx, |r, window, cx| {
            let settings = r.term_settings(&Layers::default(), cx);
            let theme = r.renderer_theme(&r.settings.theme_id.clone(), &settings);
            let tv = cx.new(|cx| {
                TerminalView::from_connected_with(
                    settings,
                    theme,
                    "zoom-resize".into(),
                    crate::session::Connected {
                        session: Arc::new(NullSession),
                        events: Box::new(Events(rx)),
                    },
                    None,
                    80,
                    24,
                    cx,
                )
            });
            let ssh = cx.new(|cx| SshView::new_with_prompt_for_test("zoom.example", window, cx));
            ssh.update(cx, |s, cx| {
                s.attach_term_and_establish_for_test(tv.clone(), cx)
            });
            ssh_out = Some(ssh.clone());
            term_out = Some(tv);
            let pane = Pane::Ssh(ssh);
            let sub = r.subscribe_pane(pane_id, &pane, None, window, cx);
            r.push_tab(
                pane_id,
                pane,
                "zoom-resize".into(),
                None,
                Layers::default(),
                LogMeta::default(),
                None,
                sub,
                Placement::NewTab,
                window,
                cx,
            );
            let mut s = (*r.settings).clone();
            crate::status_bar::set_enabled(&mut s, true);
            r.set_settings(Arc::new(s));
            r.pane_clicked(pane_id, window, cx);
            cx.notify();
        });
        let ssh = ssh_out.expect("ssh");
        let term = term_out.expect("term");
        vcx.run_until_parked();
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();

        // (a) Per-pane font zoom updates StatusBarView's `cols×rows` without notifying Root.
        let dims_before_zoom = root.read_with(vcx, |r, cx| {
            r.status_bar_model(cx)
                .expect("status bar enabled")
                .dimensions
        });
        let notifies_before_zoom = root_notifies.get();
        let sb_before_zoom = root.read_with(vcx, |r, cx| r.status_bar_render_count_for_test(cx));
        term.update_in(vcx, |tv, window, cx| {
            for _ in 0..4 {
                tv.zoom(FontChange::Increase, window, cx);
            }
        });
        vcx.run_until_parked();
        let (dims_after_zoom, sb_after_zoom) = root.read_with(vcx, |r, cx| {
            (
                r.status_bar_model(cx)
                    .expect("status bar enabled")
                    .dimensions,
                r.status_bar_render_count_for_test(cx),
            )
        });
        assert_ne!(
            dims_after_zoom, dims_before_zoom,
            "font zoom must change grid dimensions"
        );
        assert!(
            sb_after_zoom > sb_before_zoom,
            "StatusBarView must re-render on font zoom (before={sb_before_zoom}, after={sb_after_zoom})"
        );
        assert_eq!(
            root_notifies.get(),
            notifies_before_zoom,
            "per-pane font zoom must not notify Root"
        );

        // (b) Showing `ssh-resource-bar` inside `SshView` (without notifying Root) shrinks the
        //     embedded `TerminalView` bounds during prepaint; deferred `ViewEvent::GridResized`
        //     must schedule a redraw and update StatusBarView's `cols×rows`.
        let dims_before_bar = dims_after_zoom;
        let notifies_before_bar = root_notifies.get();
        let sb_before_bar = sb_after_zoom;
        ssh.update(vcx, |s, cx| s.show_resource_bar_for_test(cx));
        vcx.run_until_parked();
        let (dims_after_bar, sb_after_bar) = root.read_with(vcx, |r, cx| {
            (
                r.status_bar_model(cx)
                    .expect("status bar enabled")
                    .dimensions,
                r.status_bar_render_count_for_test(cx),
            )
        });
        assert_ne!(
            dims_after_bar, dims_before_bar,
            "ssh-resource-bar must shrink terminal grid rows"
        );
        assert!(
            sb_after_bar > sb_before_bar,
            "StatusBarView must re-render after prepaint bounds resize (before={sb_before_bar}, after={sb_after_bar})"
        );
        assert_eq!(
            root_notifies.get(),
            notifies_before_bar,
            "internal child resize must not notify Root"
        );
    }

    #[gpui::test]
    fn established_refreshes_cached_status_bar_dimensions_and_log(cx: &mut gpui::TestAppContext) {
        let (root, vcx) = make_test_root(cx);
        let log_dir = tempfile::tempdir().expect("log dir");
        let pane_id = PaneId::alloc();
        let mut ssh_out = None;
        root.update_in(vcx, |r, window, cx| {
            let ssh = cx.new(|cx| SshView::new_with_prompt_for_test("est.example", window, cx));
            ssh_out = Some(ssh.clone());
            let pane = Pane::Ssh(ssh);
            let sub = r.subscribe_pane(pane_id, &pane, None, window, cx);
            r.push_tab(
                pane_id,
                pane,
                "est".into(),
                None,
                Layers::default(),
                LogMeta::default(),
                None,
                sub,
                Placement::NewTab,
                window,
                cx,
            );
            let mut s = (*r.settings).clone();
            crate::status_bar::set_enabled(&mut s, true);
            r.set_settings(Arc::new(s));
            r.pane_clicked(pane_id, window, cx);
            cx.notify();
        });
        let ssh = ssh_out.expect("ssh");
        vcx.run_until_parked();
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();

        // While connecting/prompting, there is no terminal yet (no dimensions, no LOG).
        let sb_before = root.read_with(vcx, |r, cx| {
            let m = r.status_bar_model(cx).expect("status bar enabled");
            assert_eq!(m.dimensions, None);
            assert_eq!(m.logging, None);
            r.status_bar_render_count_for_test(cx)
        });

        // Attach a logging terminal and emit `SshEvent::Established` without any `TitleChanged`.
        let (_tx, rx) = channel();
        let log_path = log_dir.path().to_path_buf();
        root.update_in(vcx, |r, _window, cx| {
            let settings = r.term_settings(&Layers::default(), cx);
            let theme = r.renderer_theme(&r.settings.theme_id.clone(), &settings);
            let tv = cx.new(|cx| {
                let mut tv = TerminalView::from_connected_with(
                    settings,
                    theme,
                    "est".into(),
                    crate::session::Connected {
                        session: Arc::new(NullSession),
                        events: Box::new(Events(rx)),
                    },
                    None,
                    80,
                    24,
                    cx,
                );
                let log_cfg = nekoterm_store::model::LogSettings {
                    mode: nekoterm_store::model::LogKind::Text,
                    directory: log_path.to_string_lossy().into_owned(),
                    ..Default::default()
                };
                let spec = crate::streams::logging::LogSpec {
                    eff: crate::streams::logging::effective(&log_cfg, None),
                    host: "est.example".into(),
                    title: "est".into(),
                    kind: "ssh",
                };
                tv.start_logging(&spec).expect("start logging");
                tv
            });
            ssh.update(cx, |s, cx| s.attach_term_and_establish_for_test(tv, cx));
        });
        vcx.run_until_parked();

        let (dims, logging, sb_after) = root.read_with(vcx, |r, cx| {
            let m = r.status_bar_model(cx).expect("status bar enabled");
            (
                m.dimensions,
                m.logging,
                r.status_bar_render_count_for_test(cx),
            )
        });
        assert!(
            dims.is_some(),
            "StatusBarView must show terminal dimensions after Established"
        );
        assert_eq!(
            logging,
            Some("LOG"),
            "StatusBarView must show LOG badge after Established"
        );
        assert!(
            sb_after > sb_before,
            "StatusBarView must re-render on Established (before={sb_before}, after={sb_after})"
        );
    }

    #[gpui::test]
    fn non_clean_exit_clears_log_badge_in_cached_status_bar(cx: &mut gpui::TestAppContext) {
        let (root, vcx) = make_test_root(cx);
        let log_dir = tempfile::tempdir().expect("log dir");
        let (tx, rx) = channel();
        let pane_id = PaneId::alloc();
        let mut term_out = None;
        let log_path = log_dir.path().to_path_buf();
        root.update_in(vcx, |r, window, cx| {
            let settings = r.term_settings(&Layers::default(), cx);
            let theme = r.renderer_theme(&r.settings.theme_id.clone(), &settings);
            let view = cx.new(|cx| {
                let mut tv = TerminalView::from_connected_with(
                    settings,
                    theme,
                    "exit-log".into(),
                    crate::session::Connected {
                        session: Arc::new(NullSession),
                        events: Box::new(Events(rx)),
                    },
                    None,
                    80,
                    24,
                    cx,
                );
                let log_cfg = nekoterm_store::model::LogSettings {
                    mode: nekoterm_store::model::LogKind::Text,
                    directory: log_path.to_string_lossy().into_owned(),
                    ..Default::default()
                };
                let spec = crate::streams::logging::LogSpec {
                    eff: crate::streams::logging::effective(&log_cfg, None),
                    host: "localhost".into(),
                    title: "exit-log".into(),
                    kind: "local",
                };
                tv.start_logging(&spec).expect("start logging");
                tv
            });
            term_out = Some(view.clone());
            let pane = Pane::Local(view);
            let sub = r.subscribe_pane(pane_id, &pane, None, window, cx);
            r.push_tab(
                pane_id,
                pane,
                "exit-log".into(),
                None,
                Layers::default(),
                LogMeta::default(),
                None,
                sub,
                Placement::NewTab,
                window,
                cx,
            );
            let mut s = (*r.settings).clone();
            crate::status_bar::set_enabled(&mut s, true);
            r.set_settings(Arc::new(s));
            r.pane_clicked(pane_id, window, cx);
            cx.notify();
        });
        let term = term_out.expect("term");
        vcx.run_until_parked();
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();

        let sb_before = root.read_with(vcx, |r, cx| {
            let m = r.status_bar_model(cx).expect("status bar enabled");
            assert_eq!(m.logging, Some("LOG"));
            r.status_bar_render_count_for_test(cx)
        });

        // Non-clean exit (status 1) keeps the pane open with broadcast off and stops logging.
        // Wait for `session_token() == 0` (the UI-thread `ViewLifecycle::Ended` transition that
        // emits `ViewEvent::Ended`), not `is_running()` which flips as soon as the reader thread
        // sets `shared.exited` before the wake task runs on the UI thread.
        let _ = tx.send(SessionEvent::End(crate::session::SessionEnd::Exited(1)));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if term.read_with(vcx, |t, _| t.session_token() == 0) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "terminal did not transition to Ended"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
            vcx.executor()
                .advance_clock(std::time::Duration::from_millis(50));
            vcx.run_until_parked();
        }
        vcx.run_until_parked();

        let (logging_after, sb_after) = root.read_with(vcx, |r, cx| {
            let m = r.status_bar_model(cx).expect("status bar enabled");
            (m.logging, r.status_bar_render_count_for_test(cx))
        });
        assert_eq!(
            logging_after, None,
            "LOG badge must clear after non-clean exit"
        );
        assert!(
            sb_after > sb_before,
            "StatusBarView must re-render after non-clean exit (before={sb_before}, after={sb_after})"
        );
    }

    #[gpui::test]
    fn inband_failure_and_dismiss_on_background_tab_notifies_root(cx: &mut gpui::TestAppContext) {
        use crate::session::InbandMsg;
        use nekoterm_core::inband::{Direction, FailReason, Protocol, TransferEvent};

        let (root, vcx) = super::gpui_tests::open_test_root(cx);
        let root_notifies = Rc::new(Cell::new(0usize));
        let root_notifies_obs = root_notifies.clone();
        let _obs = vcx.update(|_w, app| {
            app.observe(&root, move |_, _| {
                root_notifies_obs.set(root_notifies_obs.get() + 1);
            })
        });

        let (tx1, rx1) = channel();
        let (tx2, rx2) = channel();
        let (_tx1, _tx2) = (tx1, tx2);
        let p1 = PaneId::alloc();
        let p2 = PaneId::alloc();
        let mut bg_term_out = None;
        root.update_in(vcx, |r, window, cx| {
            let settings = r.term_settings(&Layers::default(), cx);
            let theme = r.renderer_theme(&r.settings.theme_id.clone(), &settings);
            let make_tv = |title: &str, rx, cx: &mut Context<Root>| {
                cx.new(|cx| {
                    TerminalView::from_connected_with(
                        settings.clone(),
                        theme.clone(),
                        title.into(),
                        crate::session::Connected {
                            session: Arc::new(NullSession),
                            events: Box::new(Events(rx)),
                        },
                        None,
                        80,
                        24,
                        cx,
                    )
                })
            };
            let tv1 = make_tv("fg", rx1, cx);
            let pane1 = Pane::Local(tv1);
            let sub1 = r.subscribe_pane(p1, &pane1, None, window, cx);
            r.push_tab(
                p1,
                pane1,
                "fg".into(),
                None,
                Layers::default(),
                LogMeta::default(),
                None,
                sub1,
                Placement::NewTab,
                window,
                cx,
            );
            let tv2 = make_tv("bg", rx2, cx);
            bg_term_out = Some(tv2.clone());
            let pane2 = Pane::Local(tv2);
            let sub2 = r.subscribe_pane(p2, &pane2, None, window, cx);
            r.push_tab(
                p2,
                pane2,
                "bg".into(),
                None,
                Layers::default(),
                LogMeta::default(),
                None,
                sub2,
                Placement::NewTab,
                window,
                cx,
            );
            // Focus tab 0 so tab 1 (`bg`) is in the background.
            r.select(0, window, cx);
            cx.notify();
        });
        let bg_term = bg_term_out.expect("bg term");
        vcx.run_until_parked();
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();

        // Transition background tab's in-band transfer straight to Failed (running stays 0 -> 0
        // across the transition because `start_manual` + `Failed` happen before `Root` sees it).
        let notifies_before_fail = root_notifies.get();
        vcx.update(|_w, app| {
            bg_term.update(app, |tv, cx| {
                tv.inband.state.start_manual(
                    1,
                    Direction::Upload,
                    Protocol::Ymodem { g: false },
                    None,
                );
                tv.handle_inband_msg(
                    InbandMsg::Transfer {
                        id: 1,
                        event: TransferEvent::Failed(FailReason::Stalled),
                    },
                    cx,
                );
                assert!(tv.inband_needs_you());
            });
        });
        vcx.run_until_parked();
        let notifies_after_fail = root_notifies.get();
        assert!(
            notifies_after_fail > notifies_before_fail,
            "background tab in-band failure must notify Root even when running count stays 0"
        );

        // Dismissing the failed banner must emit InbandTransferChanged and notify Root so the
        // tab/pane attention mark clears immediately.
        bg_term.update(vcx, |tv, cx| tv.dismiss_inband_done(cx));
        vcx.run_until_parked();
        assert!(!bg_term.read_with(vcx, |tv, _| tv.inband_needs_you()));
        assert!(
            root_notifies.get() > notifies_after_fail,
            "dismiss_inband_done must notify Root to clear the attention mark"
        );
    }

    #[gpui::test]
    fn batch_close_aborts_when_anchor_tab_closes_before_confirm(cx: &mut gpui::TestAppContext) {
        let (root, vcx) = make_test_root(cx);
        let (_p1, _, _tx1) = add_null_terminal_tab(&root, vcx, "T1");
        let (_p2, _, _tx2) = add_null_terminal_tab(&root, vcx, "T2");
        let (_p3, _, _tx3) = add_null_terminal_tab(&root, vcx, "T3");

        let t1_id = root.read_with(vcx, |r, _| r.ws.tabs[0].id);
        let t2_id = root.read_with(vcx, |r, _| r.ws.tabs[1].id);
        let t3_id = root.read_with(vcx, |r, _| r.ws.tabs[2].id);

        // Open confirm dialog for closing others while keeping T1.
        root.update_in(vcx, |r, window, cx| {
            r.request_close_tabs(t1_id, vec![t2_id, t3_id], "Close other tabs", window, cx);
            assert_eq!(r.modals.len(), 1);
            // T1 closes before user confirms.
            r.close_tab(0, window, cx);
            assert_eq!(r.ws.tabs.len(), 2);
        });
        vcx.run_until_parked();

        // User confirms the stale dialog (Enter confirms the ConfirmDialog).
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();

        root.read_with(vcx, |r, _| {
            assert_eq!(
                r.ws.tabs.len(),
                2,
                "remaining tabs must not be closed if anchor tab T1 vanished"
            );
        });
        vcx.read(|cx| {
            assert!(!crate::window_hub::is_quitting(cx), "app must not quit");
        });
    }
}

pub(crate) mod gpui_tests {
    use crate::root::*;
    use gpui::{MouseButton, TestAppContext, VisualTestContext, point, size};

    pub(crate) fn open_test_root(
        cx: &mut TestAppContext,
    ) -> (Entity<Root>, &mut VisualTestContext) {
        let (root, cx): (_, &mut VisualTestContext) =
            cx.add_window_view(|w, cx| Root::new_shell_init(w, cx, true));
        let store = Store::open_in_memory().expect("store");
        let svc = Services::new(store);
        cx.update(|window, app| {
            app.set_global(svc);
            root.update(app, |r, cx| {
                r.phase = Phase::Ready;
                r.sync_focus(window, cx);
            });
        });
        cx.simulate_resize(size(px(1000.0), px(640.0)));
        cx.run_until_parked();
        (root, cx)
    }

    #[gpui::test]
    fn dialogs_open_matches_backdrop_dismisses_policy(cx: &mut TestAppContext) {
        let (root, cx) = open_test_root(cx);
        let confirm = DialogKind::Confirm(app::ConfirmSpec {
            title: "Confirm".into(),
            message: "Proceed?".into(),
            confirm_label: "OK".into(),
            cancel_label: None,
            danger: false,
            starts_on_confirm: false,
            unattended: false,
            quiet_period: false,
            alt: None,
            details: Vec::new(),
            require_phrase: None,
            then: Rc::new(|_, _| {}),
        });
        let unlock = DialogKind::Unlock {
            reason: "Unlock".into(),
        };
        let editor = DialogKind::Editor(EditTarget::New {
            group_id: None,
            prefill: None,
        });
        let about = DialogKind::About;
        let settings = DialogKind::Settings(SettingsSection::Appearance);
        let settings_quick_new = DialogKind::SettingsQuickNew;
        let drop_upload = DialogKind::DropUpload(crate::drop_upload_dialog::DropUploadSpec {
            host_label: "web-01".into(),
            summary: "notes.txt".into(),
            folder_count: 0,
            initial_dir: crate::drop_escape::DropTargetDir {
                path: "/tmp".into(),
                source: crate::drop_escape::DropDirSource::ReportedCwd,
            },
            on_upload: Rc::new(|_, _, _| {}),
            on_paste: Rc::new(|_, _| {}),
        });

        for (label, expected, kind) in [
            (
                "confirm",
                crate::dialogs::backdrop_dismisses(&confirm),
                confirm,
            ),
            (
                "unlock",
                crate::dialogs::backdrop_dismisses(&unlock),
                unlock,
            ),
            (
                "editor",
                crate::dialogs::backdrop_dismisses(&editor),
                editor,
            ),
            ("about", crate::dialogs::backdrop_dismisses(&about), about),
            (
                "settings",
                crate::dialogs::backdrop_dismisses(&settings),
                settings,
            ),
            (
                "settings-quick-new",
                crate::dialogs::backdrop_dismisses(&settings_quick_new),
                settings_quick_new,
            ),
            (
                "drop-upload",
                crate::dialogs::backdrop_dismisses(&drop_upload),
                drop_upload,
            ),
        ] {
            cx.update(|window, app| {
                root.update(app, |r, cx| {
                    r.open_dialog(kind, window, cx);
                    let top = r.modals.last().expect(label);
                    assert_eq!(
                        top.dismiss.is_some(),
                        expected,
                        "{label} dismiss hook mismatch"
                    );
                    let id = top.id;
                    r.remove_modal(id, window, cx);
                });
            });
            cx.run_until_parked();
        }
    }

    #[gpui::test]
    fn reveal_dock_files_preserves_saved_preferences(cx: &mut TestAppContext) {
        let (root, cx) = open_test_root(cx);
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.sidebar_pref = false;
                r.sidebar_visible = false;
                let local_with_bookmarks = crate::left_panel::PanelMode::pair(
                    crate::left_panel::View::Bookmarks,
                    crate::left_panel::View::LocalFiles,
                );
                let saved = crate::left_panel::Sides {
                    left: Some(local_with_bookmarks),
                    right: None,
                    bottom: None,
                };
                r.panel.sides = saved;
                r.panel_saved = saved;
                r.prefer_bookmarks = true;

                r.reveal_dock_files(window, cx);

                assert!(r.sidebar_visible);
                assert!(r.files_reveal_opened_sidebar);
                assert!(!r.sidebar_pref, "saved sidebar_pref must stay false");
                // This computer stays on screen with Server under it, for now only.
                assert_eq!(
                    r.panel.sides.left,
                    Some(crate::left_panel::PanelMode::BOTH_BROWSERS)
                );
                assert_eq!(r.panel_saved, saved);
                assert!(
                    !r.prefer_bookmarks,
                    "Files must not be folded in short windows"
                );
            });
        });
    }

    #[gpui::test]
    fn pending_drop_uploads_surface_in_close_decisions_and_last_tab_check(cx: &mut TestAppContext) {
        let (root, cx) = open_test_root(cx);
        let host = files_toggle::HostKey::Target {
            user: "ops".into(),
            host: "web.example".into(),
            port: 22,
            private: false,
        };
        let dest = nekoterm_store::Destination::new("web.example", 22, "ops");

        cx.update(|_window, app| {
            root.update(app, |r, cx| {
                // Baseline: nothing queued -> Close / false / None.
                assert_eq!(
                    board::CloseDecision::merge(r.transfer_close_decisions(cx)),
                    board::CloseDecision::Close
                );
                assert!(!r.has_active_docked_transfers_on_last_tab(cx));
                assert!(r.transfers_note(&[], cx).is_none());

                // 1) A PendingDropUpload queued in Root::pending_drop_uploads blocks silent close
                //    in quit/window-close decisions, last-tab transfer check, and transfers_note.
                r.pending_drop_uploads
                    .entry(host.clone())
                    .or_default()
                    .push(left::PendingDropUpload {
                        expected_dest: dest.clone(),
                        target_dir: Some("/tmp".into()),
                        paths: vec![std::path::PathBuf::from("/local/file.txt")],
                        route: crate::transfer_strip::StripRoute::Server(None),
                    });
                assert_eq!(
                    board::CloseDecision::merge(r.transfer_close_decisions(cx)),
                    board::CloseDecision::Ask {
                        running: 0,
                        queued: 1,
                        paused: 0,
                        waiting: 0,
                        failed: 0,
                        edits: 0,
                        unsent: Vec::new(),
                        places: Vec::new(),
                    }
                );
                assert!(r.has_active_docked_transfers_on_last_tab(cx));
                assert!(
                    r.transfers_note(&[], cx)
                        .is_some_and(|s| s.contains("1 waiting"))
                );

                // Clear Root::pending_drop_uploads and attach a connecting dock whose FilesView
                // has not attached yet (`files: None`) with a queued PendingSshDropUpload.
                r.pending_drop_uploads.clear();
                let dock_ssh = cx.new(move |cx| {
                    let mut v = SshView::new_connecting_files_for_test("web.example", "ops", cx);
                    assert!(v.queue_drop_upload_for_reconnect(
                        dest,
                        Some("/tmp".into()),
                        vec![std::path::PathBuf::from("/local/file2.txt")],
                        crate::transfer_strip::StripRoute::Server(None),
                        cx,
                    ));
                    v
                });
                let dock_id = PaneId::alloc();
                r.docks.push(left::Dock {
                    id: dock_id,
                    owner: None,
                    host,
                    state: PaneState {
                        view: Pane::Ssh(dock_ssh.clone()),
                        title: "web.example".into(),
                        osc: String::new(),
                        opened_from: OpenedFrom::new(None),
                        fingerprint: None,
                        layers: Layers::default(),
                        log: LogMeta::default(),
                        private: false,
                        quick_text: None,
                        open_label: "web.example".into(),
                        activity: Default::default(),
                        history_target: None,
                        broadcast_opt_out: false,
                        origin: LocalOrigin::DefaultShell,
                        _sub: None,
                        flight: Default::default(),
                    },
                });
                assert!(dock_ssh.read(cx).files_view().is_none());
                assert_eq!(
                    board::CloseDecision::merge(r.transfer_close_decisions(cx)),
                    board::CloseDecision::Ask {
                        running: 0,
                        queued: 1,
                        paused: 0,
                        waiting: 0,
                        failed: 0,
                        edits: 0,
                        unsent: Vec::new(),
                        places: Vec::new(),
                    }
                );
                assert!(r.has_active_docked_transfers_on_last_tab(cx));
                assert!(
                    r.transfers_note(&[dock_id], cx)
                        .is_some_and(|s| s.contains("1 waiting"))
                );

                // Cancelling the queued upload restores clean close decisions.
                dock_ssh.update(cx, |v, cx| v.cancel_pending_drop_uploads(cx));
                assert_eq!(
                    board::CloseDecision::merge(r.transfer_close_decisions(cx)),
                    board::CloseDecision::Close
                );
                assert!(!r.has_active_docked_transfers_on_last_tab(cx));
                assert!(r.transfers_note(&[dock_id], cx).is_none());
            });
        });
    }

    #[gpui::test]
    fn left_click_inside_dismissable_modal_touches_idle_timer(cx: &mut TestAppContext) {
        let (root, cx) = open_test_root(cx);
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.open_dialog(DialogKind::About, window, cx);
            });
            crate::window_hub::set_idle_state_for_test(
                Instant::now() - Duration::from_secs(120),
                true,
                app,
            );
        });
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();

        // Click near the center of the 1000x640 window (inside modal-dialog-wrap, which calls stop_propagation).
        cx.simulate_mouse_down(
            point(px(500.0), px(320.0)),
            MouseButton::Left,
            gpui::Modifiers::none(),
        );
        cx.simulate_mouse_up(
            point(px(500.0), px(320.0)),
            MouseButton::Left,
            gpui::Modifiers::none(),
        );
        cx.run_until_parked();

        cx.read(|app| {
            let (last_activity, idle_locked) = crate::window_hub::idle_state_for_test(app);
            assert!(!idle_locked, "left click inside modal must call touch()");
            assert!(
                last_activity.elapsed() < Duration::from_secs(5),
                "last_activity must be refreshed"
            );
        });
        root.read_with(cx, |r, _| {
            assert_eq!(
                r.modals.len(),
                1,
                "click inside modal wrap must not dismiss modal"
            );
        });
    }

    #[gpui::test]
    fn files_lock_matches_detects_add_remove_rename_and_host_change(cx: &mut TestAppContext) {
        let (root, cx) = open_test_root(cx);
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.sync_files_prod_locks(cx);
                assert!(r.files_lock_matches(cx), "empty state must match");

                // Add an SSH tab directly to the workspace (before sync) -> mismatch until synced.
                let id = PaneId::alloc();
                let ssh = cx.new(|cx| SshView::new_with_prompt_for_test("web-1.prod", window, cx));
                let sub = cx.subscribe_in(&ssh, window, |_, _, _, _, _| {});
                r.ws.push_tab(
                    panes::alloc_tab_id(),
                    "web-1".into(),
                    id,
                    PaneState {
                        view: Pane::Ssh(ssh.clone()),
                        title: "web-1".into(),
                        osc: String::new(),
                        opened_from: OpenedFrom::new(None),
                        fingerprint: None,
                        layers: Layers::default(),
                        log: LogMeta::default(),
                        private: false,
                        quick_text: None,
                        open_label: "web-1".into(),
                        activity: Default::default(),
                        history_target: None,
                        broadcast_opt_out: false,
                        origin: LocalOrigin::DefaultShell,
                        _sub: Some(sub),
                        flight: Default::default(),
                    },
                );
                assert!(
                    !r.files_lock_matches(cx),
                    "adding an SSH pane must be detected before sync"
                );
                r.sync_files_prod_locks(cx);
                assert!(
                    r.files_lock_matches(cx),
                    "must match immediately after sync"
                );

                // Rename the tab -> mismatch until synced.
                let ti = r.ws.tab_index_of(id).expect("tab index");
                r.ws.tabs[ti].title = "web-1-renamed".into();
                assert!(!r.files_lock_matches(cx), "tab rename must be detected");
                r.sync_files_prod_locks(cx);
                assert!(r.files_lock_matches(cx));

                // Change the SSH pane's host key (simulating retarget / host change) -> mismatch.
                r.files_lock_seen[0].host =
                    crate::files_toggle::HostKey::Bookmark("other-bm".into());
                assert!(!r.files_lock_matches(cx), "host change must be detected");
                r.sync_files_prod_locks(cx);
                assert!(r.files_lock_matches(cx));

                // Remove the SSH tab -> mismatch until synced.
                r.ws.take_tab(ti);
                assert!(!r.files_lock_matches(cx), "pane removal must be detected");
                r.sync_files_prod_locks(cx);
                assert!(r.files_lock_matches(cx));
            });
        });
    }

    #[gpui::test]
    fn connect_request_closes_quick_connect_underneath(cx: &mut TestAppContext) {
        let (root, cx) = open_test_root(cx);
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.open_quick_connect(None, window, cx);
                assert!(r.quick.is_some());
                r.open_dialog(
                    DialogKind::Editor(EditTarget::New {
                        group_id: None,
                        prefill: None,
                    }),
                    window,
                    cx,
                );
                r.handle_request(
                    AppRequest::Connect {
                        bookmark_id: "nonexistent".into(),
                        new_tab: true,
                    },
                    None,
                    window,
                    cx,
                );
                r.handle_request(AppRequest::CloseDialog, None, window, cx);
                assert!(
                    r.quick.is_none(),
                    "Quick Connect underneath must close on Connect"
                );
                assert_ne!(
                    r.focus_state(window, cx).owner(),
                    Layer::QuickConnect,
                    "Quick Connect must no longer own focus"
                );
            });
        });
    }

    #[gpui::test]
    fn e2e_paths_click_coordinates_hit_targets_at_1000x640(cx: &mut TestAppContext) {
        let (root, cx) = open_test_root(cx);
        let refresh = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
        };

        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.open_dialog(
                    DialogKind::Settings(SettingsSection::Appearance),
                    window,
                    cx,
                );
            });
        });
        refresh(cx);
        // The page list positions the end-to-end scripts click before the list is scrolled
        // (e2e-paths, e2e-bindings, e2e-logging, e2e-quick-commands).
        for (name, x, y) in [
            ("Appearance", 159.0, 151.0),
            ("Background", 159.0, 184.0),
            ("Terminal", 159.0, 217.0),
            ("Shell", 159.0, 250.0),
            ("Window", 159.0, 283.0),
            ("Connections", 159.0, 316.0),
            ("Quick commands", 165.0, 392.0),
            ("Profiles", 159.0, 436.0),
            ("Logging", 161.0, 469.0),
            ("Security", 159.0, 502.0),
        ] {
            let at = cx
                .debug_bounds(Box::leak(format!("sec-{name}").into_boxed_str()))
                .unwrap_or_else(|| panic!("sec-{name} drawn"));
            assert!(at.contains(&point(px(x), px(y))), "sec-{name} {at:?}");
        }
        let kb = cx.debug_bounds("sec-Keybindings").expect("sec-Keybindings");
        assert!(kb.contains(&point(px(173.0), px(349.0))));

        cx.simulate_click(point(px(173.0), px(349.0)), gpui::Modifiers::none());
        refresh(cx);

        let chg_new_tab = cx
            .debug_bounds("key-change-new_tab")
            .expect("key-change-new_tab");
        assert!(chg_new_tab.contains(&point(px(756.0), px(293.0))));

        cx.simulate_click(point(px(756.0), px(293.0)), gpui::Modifiers::none());
        refresh(cx);
        cx.simulate_keystrokes("ctrl-shift-w");
        refresh(cx);
        let keep = cx.debug_bounds("key-keep").expect("key-keep");
        assert!(keep.contains(&point(px(577.0), px(223.0))));
        cx.simulate_click(point(px(577.0), px(223.0)), gpui::Modifiers::none());
        refresh(cx);

        let chg_new_tab2 = cx
            .debug_bounds("key-change-new_tab")
            .expect("key-change-new_tab after keep");
        assert!(chg_new_tab2.contains(&point(px(756.0), px(293.0))));
        cx.simulate_click(point(px(756.0), px(293.0)), gpui::Modifiers::none());
        refresh(cx);
        cx.simulate_keystrokes("alt-x");
        refresh(cx);
        let anyway = cx.debug_bounds("key-anyway").expect("key-anyway");
        assert!(anyway.contains(&point(px(327.0), px(242.0))));
        cx.simulate_click(point(px(327.0), px(242.0)), gpui::Modifiers::none());
        refresh(cx);

        let reset = cx
            .debug_bounds("key-reset-new_tab")
            .expect("key-reset-new_tab");
        assert!(reset.contains(&point(px(833.0), px(318.0))));
        cx.simulate_click(point(px(833.0), px(318.0)), gpui::Modifiers::none());
        refresh(cx);

        let wheel_pos = point(px(560.0), px(400.0));
        for _ in 0..60 {
            cx.simulate_event(gpui::ScrollWheelEvent {
                position: wheel_pos,
                delta: gpui::ScrollDelta::Lines(point(0.0, -3.0)),
                modifiers: gpui::Modifiers::none(),
                touch_phase: gpui::TouchPhase::Moved,
            });
        }
        refresh(cx);
        // The areas are folded (only the first is open): open the last one to reach its rows.
        let app_fold = cx
            .debug_bounds("key-fold-Application")
            .expect("key-fold-Application");
        cx.simulate_click(app_fold.center(), gpui::Modifiers::none());
        refresh(cx);
        for _ in 0..60 {
            cx.simulate_event(gpui::ScrollWheelEvent {
                position: wheel_pos,
                delta: gpui::ScrollDelta::Lines(point(0.0, -3.0)),
                modifiers: gpui::Modifiers::none(),
                touch_phase: gpui::TouchPhase::Moved,
            });
        }
        refresh(cx);
        let chg_settings = cx
            .debug_bounds("key-change-settings")
            .expect("key-change-settings");
        assert!(chg_settings.size.width > px(0.0) && chg_settings.size.height > px(0.0));
        cx.simulate_click(chg_settings.center(), gpui::Modifiers::none());
        refresh(cx);
        cx.simulate_keystrokes("backspace");
        refresh(cx);
        for _ in 0..60 {
            cx.simulate_event(gpui::ScrollWheelEvent {
                position: wheel_pos,
                delta: gpui::ScrollDelta::Lines(point(0.0, -3.0)),
                modifiers: gpui::Modifiers::none(),
                touch_phase: gpui::TouchPhase::Moved,
            });
        }
        refresh(cx);
        let chg_palette = cx
            .debug_bounds("key-change-command_palette")
            .expect("key-change-command_palette");
        assert!(chg_palette.size.width > px(0.0) && chg_palette.size.height > px(0.0));

        cx.update(|window, app| {
            root.update(app, |r, cx| {
                if let Some(id) = r.modals.last().map(|m| m.id) {
                    r.remove_modal(id, window, cx);
                }
                if let Some(svc) = app::services(cx) {
                    let _ = svc.store().record_quick_connect("tester@127.0.0.1:2201");
                }
                r.open_quick_connect(None, window, cx);
            });
        });
        refresh(cx);
        let qc_save = cx.debug_bounds("qc-save").expect("qc-save");
        let qc_close = cx.debug_bounds("qc-close").expect("qc-close");
        assert!(qc_save.contains(&point(px(887.0), px(52.0))));
        assert!(qc_save.contains(&point(px(925.0), px(51.0))));
        assert!(!qc_close.contains(&point(px(925.0), px(51.0))));
    }

    /// The owner's report: on the right side, an icon dragged onto the lower half of the view
    /// there replaced it instead of stacking below it. Dragged with the mouse, as on screen. With
    /// tabs the lower quarter of a view stacks below it (the middle half makes a tab or replaces).
    #[gpui::test]
    fn an_icon_dropped_on_the_lower_quarter_of_a_right_view_stacks_below_it(
        cx: &mut TestAppContext,
    ) {
        use crate::left_panel::{PanelMode, Sides, View};
        let (root, cx) = open_test_root(cx);
        let refresh = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
        };
        let none = gpui::Modifiers::none;
        let drag =
            |icon: &'static str, to: gpui::Point<gpui::Pixels>, cx: &mut VisualTestContext| {
                let from = cx.debug_bounds(icon).expect("icon drawn").center();
                cx.simulate_mouse_down(from, MouseButton::Left, none());
                cx.simulate_mouse_move(
                    point(from.x + px(20.0), from.y),
                    Some(MouseButton::Left),
                    none(),
                );
                refresh(cx);
                let mid = point((from.x + to.x) / 2.0, to.y);
                cx.simulate_mouse_move(mid, Some(MouseButton::Left), none());
                refresh(cx);
                cx.simulate_mouse_move(to, Some(MouseButton::Left), none());
                refresh(cx);
                cx.simulate_mouse_up(to, MouseButton::Left, none());
                refresh(cx);
            };
        // The file views have no icon of their own (the Files icon stands for all three): one of
        // them is dragged by its tab, from a place on the left where it has a sibling tab.
        let file_view = |v: View| v.family() == crate::left_panel::Family::Files;
        let left_of = |dragged: View, from_left: bool| {
            if file_view(dragged) {
                let sib = if dragged == View::Transfers {
                    View::LocalFiles
                } else {
                    View::Transfers
                };
                Some(
                    PanelMode::alone(sib)
                        .with_tab(sib, dragged)
                        .activate(dragged),
                )
            } else {
                from_left.then(|| PanelMode::alone(dragged))
            }
        };
        for (alone, dragged, from_left) in [
            (View::LocalFiles, View::Files, true),
            (View::Files, View::LocalFiles, true),
            (View::Bookmarks, View::Transfers, true),
            (View::Bookmarks, View::QuickCommands, true),
            (View::Bookmarks, View::QuickCommands, false),
        ] {
            cx.update(|window, app| {
                root.update(app, |r, cx| {
                    r.set_sides(
                        Sides {
                            left: left_of(dragged, from_left),
                            right: Some(PanelMode::alone(alone)),
                            bottom: None,
                        },
                        window,
                        cx,
                    )
                })
            });
            refresh(cx);
            let (vw, top, h) = cx.update(|window, app| {
                let r = root.read(app);
                let b = r.body_rect(window);
                (f32::from(window.viewport_size().width), b.y, b.h)
            });
            let (_, rw) = cx.update(|window, app| root.read(app).drawn_side_widths(window));
            assert!(rw > 150.0, "right side drawn ({rw})");
            // The middle of the right view's lower quarter (stack below; the middle half makes a
            // tab or replaces), clear of the 56 px edge strip.
            let x = vw - left_panel_strip() - (rw - left_panel_strip()) / 2.0;
            let y = top + h * 0.875;
            let icon: &'static str = Box::leak(
                if file_view(dragged) {
                    format!("panel-tab-{}", dragged.key())
                } else {
                    format!("rail-{}", dragged.key())
                }
                .into_boxed_str(),
            );
            drag(icon, point(px(x), px(y)), cx);
            let browsers = alone == View::LocalFiles || alone == View::Files;
            root.read_with(cx, |r, _| {
                assert_eq!(
                    r.panel.sides.right,
                    Some(PanelMode::pair(alone, dragged)),
                    "{dragged:?} dropped below {alone:?} on the right (from the left: {from_left})"
                );
            });
            // Both browsers drawn, one above the other (not one at a time behind a switch).
            if browsers {
                let local = cx
                    .debug_bounds("files-local-side")
                    .expect("This computer drawn");
                let remote = cx.debug_bounds("files-remote-side").expect("Server drawn");
                assert!(
                    cx.debug_bounds("files-short-switch").is_none(),
                    "one at a time"
                );
                assert!(local.size.height > px(100.0) && remote.size.height > px(100.0));
                assert_eq!(local.origin.x, remote.origin.x, "stacked");
                assert!(local.origin.y != remote.origin.y, "stacked");
            }
            // The owner's steps: the same view let go on the right edge strip (which overlaps
            // the side) is added alongside instead of replacing.
            cx.update(|window, app| {
                root.update(app, |r, cx| {
                    r.set_sides(
                        Sides {
                            left: left_of(dragged, from_left),
                            right: Some(PanelMode::alone(alone)),
                            bottom: None,
                        },
                        window,
                        cx,
                    )
                })
            });
            refresh(cx);
            let ins = cx.update(|_, app| root.read(app).rail_insets());
            let strip_x = vw - ins.right - left_panel_strip() / 2.0;
            drag(icon, point(px(strip_x), px(y)), cx);
            root.read_with(cx, |r, _| {
                // The two browsers side by side (the arrangement is the side's); anything else
                // stacked.
                let arrange = if browsers {
                    crate::left_panel::Arrange::SideBySide
                } else {
                    crate::left_panel::Arrange::Stacked
                };
                assert_eq!(
                    r.panel.sides.right,
                    Some(PanelMode::pair(alone, dragged).arranged(arrange)),
                    "{dragged:?} dropped on the right edge strip next to {alone:?}"
                );
                if browsers {
                    assert!(r.right_width >= crate::left_panel::side_by_side_width());
                }
            });
            // Side by side: the dropped one to the right of the other, both drawn.
            if browsers {
                let local = cx
                    .debug_bounds("files-local-side")
                    .expect("This computer drawn");
                let remote = cx.debug_bounds("files-remote-side").expect("Server drawn");
                assert_eq!(local.origin.y, remote.origin.y, "side by side");
                let (outer, inner) = if dragged == View::Files {
                    (remote, local)
                } else {
                    (local, remote)
                };
                assert!(outer.origin.x > inner.origin.x, "the dropped one outermost");
            }
        }
    }

    /// Panel tabs (the owner's design): an icon let go on the middle of a docked view of its
    /// family joins it as a tab; the tab row shows both, a click on a tab draws it, its x hides
    /// it. Dragged with the mouse, as on screen. (A gpui test: runs on Linux, not on Windows.)
    #[gpui::test]
    fn an_icon_dropped_on_the_middle_of_a_view_of_its_family_joins_it_as_a_tab(
        cx: &mut TestAppContext,
    ) {
        use crate::left_panel::{Browsers, PanelMode, Side, Sides, Slot, View};
        let (root, cx) = open_test_root(cx);
        let refresh = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
        };
        let none = gpui::Modifiers::none;
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.set_sides(
                    Sides {
                        // This computer is dragged by its tab (the Files icon stands for the
                        // three file views; a tab moves one alone).
                        left: Some(
                            PanelMode::alone(View::Transfers)
                                .with_tab(View::Transfers, View::LocalFiles)
                                .activate(View::LocalFiles),
                        ),
                        right: Some(PanelMode::alone(View::Files)),
                        bottom: None,
                    },
                    window,
                    cx,
                )
            })
        });
        refresh(cx);
        let (vw, top, h) = cx.update(|window, app| {
            let r = root.read(app);
            let b = r.body_rect(window);
            (f32::from(window.viewport_size().width), b.y, b.h)
        });
        let (_, rw) = cx.update(|window, app| root.read(app).drawn_side_widths(window));
        assert!(rw > 150.0, "right side drawn ({rw})");
        // The middle of the right view, clear of the edge strip.
        let to = point(
            px(vw - left_panel_strip() - (rw - left_panel_strip()) / 2.0),
            px(top + h * 0.5),
        );
        let from = cx
            .debug_bounds("panel-tab-local_files")
            .expect("This computer's tab drawn")
            .center();
        cx.simulate_mouse_down(from, MouseButton::Left, none());
        cx.simulate_mouse_move(
            point(from.x + px(20.0), from.y),
            Some(MouseButton::Left),
            none(),
        );
        refresh(cx);
        cx.simulate_mouse_move(
            point((from.x + to.x) / 2.0, to.y),
            Some(MouseButton::Left),
            none(),
        );
        refresh(cx);
        cx.simulate_mouse_move(to, Some(MouseButton::Left), none());
        refresh(cx);
        cx.simulate_mouse_up(to, MouseButton::Left, none());
        refresh(cx);
        let tabs = PanelMode::alone(View::Files).with_tab(View::Files, View::LocalFiles);
        root.read_with(cx, |r, _| {
            assert_eq!(r.panel.sides.right, Some(tabs), "a tab with Server");
        });
        assert!(cx.debug_bounds("tab-row-local_files").is_some(), "tab row");
        assert!(
            cx.debug_bounds("files-local-side").is_some(),
            "This computer drawn"
        );
        // Debug bounds outlive the frame that drew them: what is not drawn is read from state.
        root.read_with(cx, |r, _| {
            let m = r.panel.sides.right.expect("right side");
            assert_eq!(m.browsers(), Some(Browsers::Local), "one browser at a time");
            let plan = r.side_plan(Side::Right).expect("right side planned");
            assert!(!plan.remote.is_shown(), "Server not drawn");
        });
        // A click on the Server tab draws it.
        let tab = cx.debug_bounds("panel-tab-files").expect("Server tab");
        cx.simulate_click(tab.center(), none());
        refresh(cx);
        root.read_with(cx, |r, _| {
            assert_eq!(r.panel.sides.right, Some(tabs.activate(View::Files)));
        });
        // The x on This computer's tab hides it: Server alone, no tab row.
        let x = cx
            .debug_bounds("panel-tab-close-local_files")
            .expect("x on This computer");
        cx.simulate_click(x.center(), none());
        refresh(cx);
        root.read_with(cx, |r, _| {
            assert_eq!(r.panel.sides.right, Some(PanelMode::alone(View::Files)));
            assert!(!r.panel.sides.holds(View::LocalFiles));
        });
        root.read_with(cx, |r, _| {
            let m = r.panel.sides.right.expect("right side");
            assert!(
                m.tab_rows(Slot::Files).is_empty(),
                "no tab row for one view"
            );
        });
    }

    /// Any two places side by side (the owner's design, step 4): an icon let go on the left
    /// quarter of a docked view goes beside it on its left, on the right quarter on its right;
    /// the side is widened to fit both, and gets its width back when the pair breaks. Dragged
    /// with the mouse, as on screen. (A gpui test: runs on Linux, not on Windows.)
    #[gpui::test]
    fn an_icon_dropped_on_a_side_quarter_of_a_view_sits_beside_it(cx: &mut TestAppContext) {
        use crate::left_panel::{Arrange, PanelMode, Side, Sides, View};
        let (root, cx) = open_test_root(cx);
        let refresh = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
        };
        let none = gpui::Modifiers::none;
        let drag =
            |icon: &'static str, to: gpui::Point<gpui::Pixels>, cx: &mut VisualTestContext| {
                let from = cx.debug_bounds(icon).expect("icon drawn").center();
                cx.simulate_mouse_down(from, MouseButton::Left, none());
                cx.simulate_mouse_move(
                    point(from.x + px(20.0), from.y),
                    Some(MouseButton::Left),
                    none(),
                );
                refresh(cx);
                cx.simulate_mouse_move(
                    point((from.x + to.x) / 2.0, to.y),
                    Some(MouseButton::Left),
                    none(),
                );
                refresh(cx);
                cx.simulate_mouse_move(to, Some(MouseButton::Left), none());
                refresh(cx);
                cx.simulate_mouse_up(to, MouseButton::Left, none());
                refresh(cx);
            };
        let need = crate::left_panel::side_by_side_width();

        // The left quarter of Bookmarks on the right side, the Files icon: the file views as one
        // place on its left.
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.set_sides(
                    Sides {
                        left: None,
                        right: Some(PanelMode::alone(View::Bookmarks)),
                        bottom: None,
                    },
                    window,
                    cx,
                )
            })
        });
        refresh(cx);
        let (sx, sy, sw, sh) = root
            .read_with(cx, |r, _| r.right_stack.get())
            .expect("right side drawn");
        assert!(
            sw < need,
            "the right side starts narrower than two lists ({sw})"
        );
        let before_w = root.read_with(cx, |r, _| r.right_width);
        drag(
            "rail-files",
            point(px(sx + sw * 0.1), px(sy + sh * 0.5)),
            cx,
        );
        root.read_with(cx, |r, _| {
            let m = r.panel.sides.right.expect("right side");
            assert_eq!(m.arrange(), Arrange::SideBySide, "{m:?}");
            assert_eq!(m.second(), Some(View::Bookmarks), "{m:?}");
            for v in [View::LocalFiles, View::Files, View::Transfers] {
                assert_eq!(m.cell_of(v), Some(0), "{v:?} in the first place: {m:?}");
            }
            assert!(r.right_width >= need, "widened ({})", r.right_width);
        });
        let (a, b) = (
            cx.debug_bounds("right-beside-0").expect("first column"),
            cx.debug_bounds("right-beside-1").expect("second column"),
        );
        assert_eq!(a.origin.y, b.origin.y, "side by side");
        assert!(a.origin.x < b.origin.x, "the first column on the left");
        assert!(a.size.width > px(150.0) && b.size.width > px(150.0));
        let (t, bm) = (
            cx.debug_bounds("left-files").expect("the file views drawn"),
            cx.debug_bounds("left-bookmarks").expect("Bookmarks drawn"),
        );
        assert!(t.origin.x < bm.origin.x, "the dropped one on the left");
        assert!(t.size.height > px(200.0) && bm.size.height > px(200.0));

        // The right quarter of Server on the left side: Quick commands on its right.
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.set_sides(
                    Sides {
                        left: Some(PanelMode::alone(View::Files)),
                        right: None,
                        bottom: None,
                    },
                    window,
                    cx,
                )
            })
        });
        refresh(cx);
        // The pair on the right broke: its side has its width back.
        root.read_with(cx, |r, _| {
            assert_eq!(r.right_width, before_w, "the right side's width given back");
        });
        let left_before = root.read_with(cx, |r, _| r.sidebar_width);
        let (sx, sy, sw, sh) = root
            .read_with(cx, |r, _| r.left_stack.get())
            .expect("left side drawn");
        drag(
            "rail-quick_commands",
            point(px(sx + sw * 0.9), px(sy + sh * 0.5)),
            cx,
        );
        root.read_with(cx, |r, _| {
            assert_eq!(
                r.panel.sides.left,
                Some(
                    PanelMode::pair(View::Files, View::QuickCommands).arranged(Arrange::SideBySide)
                ),
                "Quick commands beside Server, on its right"
            );
            assert!(r.sidebar_width >= need, "widened ({})", r.sidebar_width);
        });
        let (files, quick) = (
            cx.debug_bounds("left-files").expect("Server drawn"),
            cx.debug_bounds("left-quick-commands-body")
                .expect("Quick commands drawn"),
        );
        assert!(
            files.origin.x < quick.origin.x,
            "the dropped one on the right"
        );
        assert_eq!(files.origin.y, quick.origin.y, "side by side");
        // A click on Quick commands shows it alone: the pair breaks, stacked, and the left side
        // is as wide as it was.
        let icon = cx
            .debug_bounds("rail-quick_commands")
            .expect("icon drawn")
            .center();
        cx.simulate_click(icon, none());
        refresh(cx);
        root.read_with(cx, |r, _| {
            let m = r.panel.sides.left.expect("left side");
            assert_eq!(m.arrange(), Arrange::Stacked);
            assert_eq!(
                r.sidebar_width, left_before,
                "the left side's width given back"
            );
            assert_eq!(r.panel.sides.get(Side::Right), None);
        });
        // The Quick commands shortcut (review finding 1): with a pair side by side on the left,
        // the drawer comes up alone in its place and the side gets its width back; off again,
        // the pair is back and the side is widened again.
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.set_sides(
                    Sides::left_only(
                        PanelMode::pair(View::Bookmarks, View::Files).arranged(Arrange::SideBySide),
                    ),
                    window,
                    cx,
                )
            })
        });
        refresh(cx);
        root.read_with(cx, |r, _| {
            assert!(r.sidebar_width >= need, "widened ({})", r.sidebar_width);
        });
        let toggle = |cx: &mut VisualTestContext| {
            cx.update(|window, app| root.update(app, |r, cx| r.toggle_quick_commands(window, cx)));
            refresh(cx);
        };
        toggle(cx);
        root.read_with(cx, |r, _| {
            assert_eq!(r.panel.sides.left, Some(PanelMode::QUICK_COMMANDS));
            assert_eq!(r.sidebar_width, left_before, "narrow again");
        });
        toggle(cx);
        root.read_with(cx, |r, _| {
            let m = r.panel.sides.left.expect("left side");
            assert_eq!(m.arrange(), Arrange::SideBySide, "the pair is back");
            assert!(
                r.sidebar_width >= need,
                "widened again ({})",
                r.sidebar_width
            );
        });
    }

    /// The bottom dock (the owner's design, step 5): a rail icon dragged onto the band along the
    /// window's bottom edge docks its view there, drawn under the terminal area from the toolbar
    /// (attached left, the default) to the window's right edge; its grip changes its height (saved); dragged back to the left edge strip it
    /// leaves the bottom. Dragged with the mouse, as on screen. (A gpui test: runs on Linux, not
    /// on Windows.) `debug_bounds` keeps entries of earlier frames, so what is gone is checked in
    /// the state.
    #[gpui::test]
    fn an_icon_dropped_on_the_bottom_band_docks_along_the_bottom(cx: &mut TestAppContext) {
        use crate::left_panel::{PanelMode, Side, View};
        let (root, cx) = open_test_root(cx);
        let refresh = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
        };
        let none = gpui::Modifiers::none;
        // Press on `from`, move a little (the drag starts), then to `to`, and let go there.
        // `to` is asked for once the drag is under way (the bands are drawn only then).
        let drag = |from: gpui::Point<gpui::Pixels>,
                    to: &dyn Fn(&mut VisualTestContext) -> gpui::Point<gpui::Pixels>,
                    cx: &mut VisualTestContext| {
            cx.simulate_mouse_down(from, MouseButton::Left, none());
            cx.simulate_mouse_move(
                point(from.x + px(20.0), from.y + px(4.0)),
                Some(MouseButton::Left),
                none(),
            );
            refresh(cx);
            let to = to(cx);
            cx.simulate_mouse_move(
                point((from.x + to.x) / 2.0, (from.y + to.y) / 2.0),
                Some(MouseButton::Left),
                none(),
            );
            refresh(cx);
            cx.simulate_mouse_move(to, Some(MouseButton::Left), none());
            refresh(cx);
            cx.simulate_mouse_up(to, MouseButton::Left, none());
            refresh(cx);
        };
        let vw = cx.update(|window, _| f32::from(window.viewport_size().width));
        root.read_with(cx, |r, _| {
            assert_eq!(r.panel.sides.bottom, None, "empty at first")
        });

        // Quick commands onto the band along the bottom.
        let icon = cx
            .debug_bounds("rail-quick_commands")
            .expect("icon drawn")
            .center();
        drag(
            icon,
            &|cx| {
                cx.debug_bounds("dock-bottom-band")
                    .expect("the bottom band is drawn while an icon is dragged")
                    .center()
            },
            cx,
        );
        root.read_with(cx, |r, _| {
            assert_eq!(r.panel.sides.bottom, Some(PanelMode::QUICK_COMMANDS));
            assert_eq!(
                r.panel_saved.bottom,
                Some(PanelMode::QUICK_COMMANDS),
                "saved"
            );
            assert_eq!(
                r.panel.sides.side_of(View::QuickCommands),
                Some(Side::Bottom)
            );
        });
        let dock = cx.debug_bounds("side-bottom").expect("bottom dock drawn");
        let bm = cx
            .debug_bounds("left-bookmarks")
            .expect("Bookmarks still on the left");
        // The toolbar is attached left (the default): it runs the whole height beside the dock,
        // which goes from it to the window's right edge.
        let ins = cx.update(|_, app| root.read(app).rail_insets());
        assert!(ins.left > 0.0, "{ins:?}");
        assert!(
            (f32::from(dock.origin.x) - ins.left).abs() < 0.5,
            "from the toolbar ({:?})",
            dock.origin.x
        );
        assert!(
            (f32::from(dock.size.width) - (vw - ins.left)).abs() < 1.0,
            "to the window's right edge ({:?})",
            dock.size.width
        );
        let rail = cx.debug_bounds("left-rail").expect("toolbar drawn");
        assert!(
            rail.origin.y + rail.size.height >= dock.origin.y + dock.size.height - px(0.5),
            "the toolbar beside the dock: {rail:?} / {dock:?}"
        );
        assert!(
            dock.origin.y >= bm.origin.y + bm.size.height,
            "under the left side"
        );
        let h0 = f32::from(dock.size.height);
        assert!(
            (h0 - crate::left_panel::BOTTOM_DEFAULT_H).abs() < 1.0,
            "its default height ({h0})"
        );
        let quick = cx
            .debug_bounds("left-quick-commands-body")
            .expect("Quick commands drawn");
        assert!(quick.origin.y >= dock.origin.y, "drawn in the dock");
        // The terminal area gave up the dock's height.
        let tile_bottom = cx.update(|window, app| {
            root.update(app, |r, _| {
                let t = r.tile_rect(window);
                t.y + t.h
            })
        });
        assert!(tile_bottom <= f32::from(dock.origin.y), "{tile_bottom}");

        // The grip on its top edge: 60 px up makes the dock 60 px taller, and is saved.
        let grip = cx
            .debug_bounds("bottom-dock-grip")
            .expect("grip drawn")
            .center();
        cx.simulate_mouse_down(grip, MouseButton::Left, none());
        cx.simulate_mouse_move(
            point(grip.x, grip.y - px(30.0)),
            Some(MouseButton::Left),
            none(),
        );
        refresh(cx);
        cx.simulate_mouse_move(
            point(grip.x, grip.y - px(60.0)),
            Some(MouseButton::Left),
            none(),
        );
        refresh(cx);
        cx.simulate_mouse_up(point(grip.x, grip.y - px(60.0)), MouseButton::Left, none());
        refresh(cx);
        let h1 = root.read_with(cx, |r, _| r.bottom_height);
        assert!((h1 - (h0 + 60.0)).abs() < 3.0, "{h0} -> {h1}");
        let dock = cx.debug_bounds("side-bottom").expect("bottom dock drawn");
        assert!((f32::from(dock.size.height) - h1).abs() < 1.0);
        let stored = cx.update(|_, app| {
            app.global::<Services>()
                .store()
                .settings()
                .ok()
                .and_then(|s| {
                    s.extra
                        .get(crate::left_panel::keys::BOTTOM_HEIGHT)
                        .and_then(|v| v.as_f64())
                })
        });
        assert!(
            stored.is_some_and(|s| (s as f32 - h1).abs() < 1.0),
            "saved: {stored:?}"
        );

        // Back to the left edge strip: off the bottom, onto the left side.
        let icon = cx
            .debug_bounds("rail-quick_commands")
            .expect("icon drawn")
            .center();
        let left_strip = cx.update(|window, app| {
            root.update(app, |r, _| {
                let ins = r.rail_insets();
                let body = r.body_rect(window);
                point(px(ins.left + 10.0), px(body.y + 80.0))
            })
        });
        drag(icon, &|_| left_strip, cx);
        root.read_with(cx, |r, _| {
            assert_eq!(r.panel.sides.bottom, None, "left the bottom");
            assert!(
                r.panel
                    .sides
                    .left
                    .is_some_and(|m| m.holds(View::QuickCommands)),
                "{:?}",
                r.panel.sides
            );
        });
        // The terminal has its height back.
        let tile_h = cx.update(|window, app| root.update(app, |r, _| r.tile_rect(window).h));
        assert!(tile_h > h1, "{tile_h}");
    }

    /// Helpers for the bottom dock's tests: draw again, and put `bottom` along the bottom
    /// (Bookmarks on the left) at the stored height `h`.
    fn bottom_refresh(cx: &mut VisualTestContext) {
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
    }

    fn with_bottom_dock(
        root: &Entity<Root>,
        bottom: crate::left_panel::PanelMode,
        h: f32,
        cx: &mut VisualTestContext,
    ) {
        use crate::left_panel::{PanelMode, Sides};
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.bottom_height = h;
                r.set_sides(
                    Sides {
                        left: Some(PanelMode::BOOKMARKS),
                        right: None,
                        bottom: Some(bottom),
                    }
                    .normalized(),
                    window,
                    cx,
                );
                r.resize_all(window, cx);
            })
        });
        bottom_refresh(cx);
    }

    /// The owner's layout: a toolbar attached left or right runs the body's whole height (from
    /// under the tab bar down to the status bar) and the bottom dock sits between it and the
    /// other edge; the dock's height no longer leaves the toolbar's length above it. With names
    /// on the buttons (the wider, longer toolbar) and the dock as tall as it goes, on the left
    /// and on the right: every button and the grip are drawn, the toolbar takes its drops (none)
    /// beside the dock, the dock's zones start at the toolbar, the sides keep their height.
    #[gpui::test]
    fn a_side_toolbar_runs_the_whole_height_beside_the_bottom_dock(cx: &mut TestAppContext) {
        use crate::left_panel::{BOTTOM_KEEP_ABOVE, Icon, PanelMode, Side, View, Zone};
        use crate::rail_place::{Edge, Place};
        let (root, cx) = open_test_root(cx);
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                let mut s = (*r.settings).clone();
                s.extra
                    .insert(crate::rail_place::keys::LABELS.to_string(), true.into());
                r.set_settings(Arc::new(s));
                assert!(r.rail_labels());
                r.resize_all(window, cx);
            })
        });
        let vw = cx.update(|window, _| f32::from(window.viewport_size().width));
        let labelled = crate::rail_place::length(
            crate::rail_place::Orientation::Vertical,
            true,
            &crate::rail_window::names(),
        );
        for edge in [Edge::Left, Edge::Right] {
            cx.update(|window, app| {
                root.update(app, |r, cx| r.rail_moved(Place::Attached(edge), window, cx))
            });
            with_bottom_dock(&root, PanelMode::QUICK_COMMANDS, 100_000.0, cx);
            let (body, ins, side_h) = cx.update(|window, app| {
                let r = root.read(app);
                let b = r.body_rect(window);
                let side_h = b.h - r.bottom_taken(window);
                (b, r.rail_insets(), side_h)
            });
            let t = if edge == Edge::Left {
                ins.left
            } else {
                ins.right
            };
            assert_eq!(t, crate::rail_place::metrics::LABELED_W, "{edge:?}");
            // As tall as it goes: the terminal's share above it, not the toolbar's length.
            let room = body.h - crate::ui::split::GRIP_WIDTH;
            let h = cx.update(|window, app| root.read(app).bottom_drawn_height(window));
            assert_eq!(h, room - BOTTOM_KEEP_ABOVE, "{edge:?}");
            assert!(h > room - labelled, "{edge:?}: {h}");
            // The toolbar: the body's whole height, at its edge.
            let rail = cx.debug_bounds("left-rail").expect("toolbar drawn");
            assert!((f32::from(rail.origin.y) - body.y).abs() < 0.5, "{rail:?}");
            assert!(
                (f32::from(rail.size.height) - body.h).abs() < 0.5,
                "{rail:?}"
            );
            assert!((f32::from(rail.size.width) - t).abs() < 0.5, "{rail:?}");
            let rail_x = if edge == Edge::Left { 0.0 } else { vw - t };
            assert!((f32::from(rail.origin.x) - rail_x).abs() < 0.5, "{rail:?}");
            for icon in Icon::RAIL {
                let b = cx
                    .debug_bounds(Box::leak(format!("rail-{}", icon.key()).into_boxed_str()))
                    .unwrap_or_else(|| panic!("{icon:?} drawn"));
                assert!(b.origin.y + b.size.height <= rail.origin.y + rail.size.height);
            }
            let grip = cx
                .debug_bounds("rail-more")
                .expect("More button, the drag handle");
            assert!(grip.origin.y + grip.size.height <= rail.origin.y + rail.size.height);
            // The dock: from the toolbar to the other edge, under the sides.
            let dock = cx.debug_bounds("side-bottom").expect("dock drawn");
            let dock_x = if edge == Edge::Left { t } else { 0.0 };
            assert!((f32::from(dock.origin.x) - dock_x).abs() < 0.5, "{dock:?}");
            assert!(
                (f32::from(dock.size.width) - (vw - t)).abs() < 0.5,
                "{edge:?}: {dock:?}"
            );
            assert!((f32::from(dock.size.height) - h).abs() < 0.5, "{dock:?}");
            let bm = cx
                .debug_bounds("left-bookmarks")
                .expect("Bookmarks on the left");
            assert!(
                dock.origin.y >= bm.origin.y + bm.size.height,
                "under the left side"
            );
            // The left side keeps the body's height less the dock's.
            let side = cx.debug_bounds("side-left").expect("left side");
            assert!(
                (f32::from(side.size.height) - side_h).abs() < 0.5,
                "{side:?} / {side_h}"
            );
            // Drops: on the toolbar beside the dock, nothing; in the dock, its quarters and
            // middle counted from where it is drawn (a fifth of its width in from either end
            // is beside its view; counted across the whole window it would be its middle);
            // the edge strip of the body row inside the toolbar.
            let y_dock = f32::from(dock.origin.y) + h / 2.0;
            let zone = |x: f32, y: f32, cx: &mut VisualTestContext| {
                cx.update(|window, app| root.read(app).zone_at((x, y), window))
            };
            assert_eq!(zone(rail_x + t / 2.0, y_dock, cx), None, "{edge:?}");
            let (dx, dw) = (f32::from(dock.origin.x), f32::from(dock.size.width));
            assert_eq!(
                zone(dx + dw * 0.2, y_dock, cx),
                Some(Zone::Left(View::QuickCommands)),
                "{edge:?}"
            );
            assert_eq!(
                zone(dx + dw * 0.8, y_dock, cx),
                Some(Zone::Right(View::QuickCommands)),
                "{edge:?}"
            );
            assert_eq!(
                zone(dx + dw * 0.5, y_dock, cx),
                Some(Zone::Middle(View::QuickCommands)),
                "{edge:?}"
            );
            let strip_y = body.y + 40.0;
            assert_eq!(
                zone(
                    if edge == Edge::Left {
                        t + 10.0
                    } else {
                        vw - t - 10.0
                    },
                    strip_y,
                    cx
                ),
                Some(Zone::Edge(if edge == Edge::Left {
                    Side::Left
                } else {
                    Side::Right
                })),
                "{edge:?}"
            );
        }
        // At the bottom or floating: across the whole width again.
        for place in [Place::Attached(Edge::Bottom), Place::Floating] {
            cx.update(|window, app| root.update(app, |r, cx| r.rail_moved(place, window, cx)));
            bottom_refresh(cx);
            let dock = cx.debug_bounds("side-bottom").expect("dock drawn");
            assert_eq!(dock.origin.x, px(0.0), "{place:?}");
            assert!(
                (f32::from(dock.size.width) - vw).abs() < 0.5,
                "{place:?}: {dock:?}"
            );
            if place == Place::Attached(Edge::Bottom) {
                // The toolbar at the bottom stays under the dock.
                let rail = cx.debug_bounds("left-rail").expect("toolbar drawn");
                assert!(
                    dock.origin.y + dock.size.height <= rail.origin.y + px(0.5),
                    "dock above the toolbar: {dock:?} / {rail:?}"
                );
            }
        }
    }

    /// Review hardening: the band along the bottom and the side edge strips are drawn in the
    /// column beside a toolbar attached left or right (placed from window x less the toolbar),
    /// while `zone_at` hit-tests in window x. With the toolbar on the left and on the right, names
    /// on, no dock along the bottom: points inside each drawn band get that band's zone, and a
    /// point just outside the bottom band does not.
    #[gpui::test]
    fn the_drawn_bands_beside_a_side_toolbar_match_their_drop_zones(cx: &mut TestAppContext) {
        use crate::left_panel::{PanelMode, Side, Sides, Zone};
        use crate::rail_place::{Edge, Place};
        let (root, cx) = open_test_root(cx);
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                let mut s = (*r.settings).clone();
                s.extra
                    .insert(crate::rail_place::keys::LABELS.to_string(), true.into());
                r.set_settings(Arc::new(s));
                r.set_sides(Sides::left_only(PanelMode::BOOKMARKS), window, cx);
                r.resize_all(window, cx);
            })
        });
        bottom_refresh(cx);
        let none = gpui::Modifiers::none;
        let zone = |p: (f32, f32), cx: &mut VisualTestContext| {
            cx.update(|window, app| root.read(app).zone_at(p, window))
        };
        for edge in [Edge::Left, Edge::Right] {
            cx.update(|window, app| {
                root.update(app, |r, cx| r.rail_moved(Place::Attached(edge), window, cx))
            });
            bottom_refresh(cx);
            assert_eq!(
                cx.update(|window, app| root.read(app).bottom_drawn_height(window)),
                0.0
            );
            // An icon held and moved: the bands are drawn.
            let icon = cx
                .debug_bounds("rail-quick_commands")
                .expect("icon drawn")
                .center();
            cx.simulate_mouse_down(icon, MouseButton::Left, none());
            let away = if edge == Edge::Left {
                px(30.0)
            } else {
                px(-30.0)
            };
            cx.simulate_mouse_move(
                point(icon.x + away, icon.y + px(4.0)),
                Some(MouseButton::Left),
                none(),
            );
            bottom_refresh(cx);
            let checks = [
                ("dock-bottom-band", Zone::Edge(Side::Bottom)),
                ("dock-edge-left", Zone::Edge(Side::Left)),
                ("dock-edge-right", Zone::Edge(Side::Right)),
            ];
            for (name, want) in checks {
                let b = cx
                    .debug_bounds(name)
                    .unwrap_or_else(|| panic!("{name} drawn ({edge:?})"));
                let (x0, y0) = (f32::from(b.origin.x), f32::from(b.origin.y));
                let (x1, y1) = (x0 + f32::from(b.size.width), y0 + f32::from(b.size.height));
                for (x, y) in [
                    ((x0 + x1) / 2.0, (y0 + y1) / 2.0),
                    (x0 + 2.0, y1 - 2.0),
                    (x1 - 2.0, y1 - 2.0),
                    (x0 + 2.0, y0 + 2.0),
                ] {
                    assert_eq!(
                        zone((x, y), cx),
                        Some(want),
                        "{edge:?}: {name} {b:?} at ({x}, {y})"
                    );
                }
                if want == Zone::Edge(Side::Bottom) {
                    for x in [x0 - 2.0, x1 + 2.0] {
                        assert_ne!(
                            zone((x, y1 - 2.0), cx),
                            Some(want),
                            "{edge:?}: just outside the band at {x}"
                        );
                    }
                }
            }
            // Let go over the toolbar: nothing happens.
            let on_rail = cx.debug_bounds("left-rail").expect("toolbar").center();
            cx.simulate_mouse_move(on_rail, Some(MouseButton::Left), none());
            cx.simulate_mouse_up(on_rail, MouseButton::Left, none());
            bottom_refresh(cx);
            root.read_with(cx, |r, _| {
                assert_eq!(r.panel.sides.bottom, None, "{edge:?}");
                assert!(r.rail_drag.is_none(), "{edge:?}");
            });
        }
    }

    /// Review finding: the band along the bottom stole other zones. Over the sides it is gone
    /// (the lower quarter of a short lowest place stacks below it), and over a drawn dock the
    /// dock's own zones take the drop.
    #[gpui::test]
    fn the_bottom_band_leaves_the_sides_and_a_drawn_dock_their_zones(cx: &mut TestAppContext) {
        use crate::left_panel::{PanelMode, Sides, View, Zone};
        let (root, cx) = open_test_root(cx);
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.set_sides(
                    Sides {
                        left: Some(PanelMode::pair(View::Bookmarks, View::QuickCommands)),
                        right: None,
                        bottom: None,
                    },
                    window,
                    cx,
                )
            })
        });
        bottom_refresh(cx);
        let (x, y) = cx.update(|window, app| {
            let r = root.read(app);
            let ins = r.rail_insets();
            let body = r.body_rect(window);
            let (l, _) = r.drawn_side_widths(window);
            (ins.left + l * 0.6, body.y + body.h - ins.bottom - 10.0)
        });
        let z = cx.update(|window, app| root.read(app).zone_at((x, y), window));
        assert_eq!(z, Some(Zone::Below(View::QuickCommands)), "lower quarter");

        // A dock 120 px high: its own zones all the way down, the band is not drawn over it.
        with_bottom_dock(&root, PanelMode::QUICK_COMMANDS, 120.0, cx);
        let dock = cx.debug_bounds("side-bottom").expect("dock drawn");
        assert!((f32::from(dock.size.height) - 120.0).abs() < 1.0);
        let cx_ = f32::from(dock.origin.x + dock.size.width / 2.0);
        for fy in [0.1, 0.5, 0.95] {
            let y = f32::from(dock.origin.y) + 120.0 * fy;
            let z = cx.update(|window, app| root.read(app).zone_at((cx_, y), window));
            assert_eq!(z, Some(Zone::Middle(View::QuickCommands)), "at {fy}");
        }
        let span = cx.update(|window, app| root.read(app).bottom_band_span(window));
        assert_eq!(span, None, "no band over a drawn dock");
    }

    /// Audit 2 H6: whether the bottom dock is drawn was a flag written by `render` and read by
    /// the keyboard and Files-key decisions, so between a change and the next drawing they saw
    /// the old answer. It is worked out from the state it comes from, at once.
    #[gpui::test]
    fn the_bottom_dock_is_on_screen_as_soon_as_it_is_set(cx: &mut TestAppContext) {
        use crate::left_panel::{PanelMode, Sides, View};
        let (root, cx) = open_test_root(cx);
        let sides = |bottom: Option<PanelMode>| {
            Sides {
                left: Some(PanelMode::FILES),
                right: None,
                bottom,
            }
            .normalized()
        };
        cx.update(|window, app| root.update(app, |r, cx| r.set_sides(sides(None), window, cx)));
        bottom_refresh(cx);
        // In one go, with no drawing in between: docked along the bottom of a tall window is
        // on screen, and taken away again is not.
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.set_sides(sides(Some(PanelMode::LOCAL_FILES)), window, cx);
                assert!(
                    r.view_on_screen(View::LocalFiles),
                    "on screen right after it is docked"
                );
            })
        });
        bottom_refresh(cx);
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.set_sides(sides(None), window, cx);
                assert!(!r.view_on_screen(View::LocalFiles));
                r.set_sides(sides(Some(PanelMode::LOCAL_FILES)), window, cx);
                assert!(r.view_on_screen(View::LocalFiles));
            })
        });
        // A window too short for the dock: not on screen, also before it is drawn again.
        cx.simulate_resize(size(px(1000.0), px(170.0)));
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.set_sides(sides(None), window, cx);
                r.set_sides(sides(Some(PanelMode::LOCAL_FILES)), window, cx);
                assert!(!r.view_on_screen(View::LocalFiles), "too short to draw it");
            })
        });
    }

    /// Review finding: a dock a very short window draws at 0 px still counted as on screen, so
    /// This computer's strip went under a list that was not drawn. Not drawn: not on screen, and
    /// its strip goes under the Server list.
    #[gpui::test]
    fn a_dock_drawn_at_no_height_holds_nothing_on_screen(cx: &mut TestAppContext) {
        use crate::left_panel::{PanelMode, Sides, View};
        use crate::transfer_strip::LocalStripAt;
        let (root, cx) = open_test_root(cx);
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.set_sides(
                    Sides {
                        left: Some(PanelMode::FILES),
                        right: None,
                        bottom: Some(PanelMode::LOCAL_FILES),
                    }
                    .normalized(),
                    window,
                    cx,
                )
            })
        });
        bottom_refresh(cx);
        root.read_with(cx, |r, _| {
            assert!(r.view_on_screen(View::LocalFiles));
            assert_eq!(r.local_strip_at(), LocalStripAt::Local);
        });
        cx.simulate_resize(size(px(1000.0), px(170.0)));
        bottom_refresh(cx);
        let h = cx.update(|window, app| root.read(app).bottom_drawn_height(window));
        assert_eq!(h, 0.0, "too short to draw the dock");
        root.read_with(cx, |r, _| {
            assert!(!r.view_on_screen(View::LocalFiles));
            assert!(r.view_on_screen(View::Files));
            assert_eq!(r.local_strip_at(), LocalStripAt::Server);
        });
        // Taller again: drawn, on screen.
        cx.simulate_resize(size(px(1000.0), px(640.0)));
        bottom_refresh(cx);
        root.read_with(cx, |r, _| {
            assert!(r.view_on_screen(View::LocalFiles));
            assert_eq!(r.local_strip_at(), LocalStripAt::Local);
        });
    }

    /// Second review of item 14, finding 1: a view shown only for now that the user then makes
    /// the saved choice carries the memory it caused. Saved left: This computer | Server side
    /// by side; a bookmark shortcut in window 2 shows the bookmarks there for now (This computer
    /// gives way and is remembered as hidden from the pair); window 2's user then keeps what is
    /// shown. The app value must remember it: the Files icon in window 1 (hide the file views,
    /// then bring them back) brings the pair back side by side, and window 2 follows. Before,
    /// the record stayed in window 2 and the icon brought Server back alone. (A gpui test: runs
    /// on Linux, not on Windows.)
    #[gpui::test]
    fn a_view_shown_for_now_made_permanent_keeps_what_it_hid(cx: &mut TestAppContext) {
        use crate::left_panel::{Arrange, Icon, PanelMode, Sides, View};
        let w1 = cx.add_window(|w, cx| Root::new_shell_init(w, cx, true));
        cx.update(|app| app.set_global(Services::new(Store::open_in_memory().expect("store"))));
        let w2 = cx.add_window(|w, cx| Root::new_shell_init(w, cx, true));
        for w in [w1, w2] {
            let _ = w.update(cx, |r, window, cx| {
                r.phase = Phase::Ready;
                r.sync_focus(window, cx);
            });
        }
        cx.run_until_parked();
        let settle = |cx: &mut TestAppContext| {
            cx.run_until_parked();
            cx.update(|app| crate::window_hub::reload_all(false, None, app));
            cx.run_until_parked();
        };
        let pair = PanelMode::alone(View::LocalFiles).next_to(
            View::LocalFiles,
            View::Files,
            false,
            Arrange::SideBySide,
        );
        let _ = w1.update(cx, |r, window, cx| {
            r.set_sides(
                Sides {
                    left: Some(pair),
                    right: None,
                    bottom: None,
                },
                window,
                cx,
            )
        });
        settle(cx);
        let _ = w2.update(cx, |r, window, cx| r.ensure_bookmarks_visible(window, cx));
        cx.run_until_parked();
        let shown = w2
            .update(cx, |r, _, _| {
                assert!(r.panel.sides.holds(View::Bookmarks), "{:?}", r.panel.sides);
                assert!(
                    !r.panel.sides.holds(View::LocalFiles),
                    "{:?}",
                    r.panel.sides
                );
                r.panel.sides
            })
            .expect("window");
        // The user keeps what is shown.
        let _ = w2.update(cx, |r, window, cx| r.set_sides(shown, window, cx));
        settle(cx);
        for _ in 0..2 {
            let _ = w1.update(cx, |r, window, cx| r.rail_pick(Icon::Files, window, cx));
            settle(cx);
        }
        for (n, w) in [(1, w1), (2, w2)] {
            let _ = w.update(cx, |r, _, _| {
                let side = r.panel.sides.side_of(View::Files).expect("Server is back");
                let m = r.panel.sides.get(side).expect("its side");
                assert_eq!(m.arrange(), Arrange::SideBySide, "window {n}: {m:?}");
                assert_eq!(m.cell_of(View::LocalFiles), Some(0), "window {n}: {m:?}");
                assert_eq!(m.cell_of(View::Files), Some(1), "window {n}: {m:?}");
            });
        }
    }

    /// Second review of item 14, finding 6: a rail click before the window first read the panel
    /// (the store still opening) was a change from the default layout, and replaced the whole
    /// saved side. It is now the click itself, done again on the layout read: the Files icon
    /// on the saved pair (all that is shown) collapses the sides to the rail and keeps the pair
    /// (on the default layout it would have put the file views beside the bookmarks, and that
    /// side replaced the pair), and a second click opens the pair side by side again.
    #[gpui::test]
    fn a_rail_click_before_the_first_read_acts_on_the_saved_layout(cx: &mut TestAppContext) {
        use crate::left_panel::{Arrange, Docking, Icon, PanelMode, Sides, View};
        let w1 = cx.add_window(|w, cx| Root::new_shell_init(w, cx, true));
        let pair = PanelMode::alone(View::LocalFiles).next_to(
            View::LocalFiles,
            View::Files,
            false,
            Arrange::SideBySide,
        );
        let saved = Docking {
            sides: Sides {
                left: Some(pair),
                right: None,
                bottom: None,
            },
            ..Docking::default()
        };
        let store = Store::open_in_memory().expect("store");
        store
            .update_settings(|st| {
                for (k, v) in saved.to_settings() {
                    if let Some(v) = v {
                        st.extra.insert(k.to_string(), v);
                    }
                }
                st.extra.insert(
                    crate::app::ui_keys::SIDEBAR_VISIBLE.to_string(),
                    serde_json::json!(true),
                );
            })
            .expect("stored");
        let _ = w1.update(cx, |r, window, cx| {
            assert!(!r.panel_loaded);
            assert!(matches!(r.phase, Phase::Opening), "the store still opens");
            r.rail_pick(Icon::Files, window, cx);
            assert_eq!(r.panel_early.len(), 1, "kept for the read");
        });
        cx.update(|app| app.set_global(Services::new(store.clone())));
        cx.update(|app| crate::window_hub::reload_all(false, None, app));
        cx.run_until_parked();
        let _ = w1.update(cx, |r, _, _| {
            assert!(r.panel_early.is_empty());
            assert!(!r.sidebar_visible, "collapsed by the click");
            assert_eq!(r.panel_saved, saved.sides, "the pair is kept");
        });
        let (v, _) = cx.update(|app| crate::window_hub::panel(app).expect("read"));
        assert_eq!(
            v.layout.sides, saved.sides,
            "the app's value keeps the pair"
        );
        let _ = w1.update(cx, |r, window, cx| r.rail_pick(Icon::Files, window, cx));
        cx.run_until_parked();
        let _ = w1.update(cx, |r, _, _| {
            assert!(r.sidebar_visible);
            let m = r.panel.sides.left.expect("the left side");
            assert_eq!(m.arrange(), Arrange::SideBySide, "{m:?}");
            assert_eq!(m.cell_of(View::LocalFiles), Some(0), "{m:?}");
            assert_eq!(m.cell_of(View::Files), Some(1), "{m:?}");
        });
    }

    /// Third review of item 14, finding 1: a window that follows a new app value while a view
    /// is shown for now keeps what that view hid. The scenario of
    /// `a_view_shown_for_now_made_permanent_keeps_what_it_hid`, with a divider dragged between
    /// the reveal and the keep, in window `dragger` (1: another window changes the value; 2: the
    /// window showing for now sends a change of its own). The follow rebuilt the overlay's
    /// memory from the new value and dropped "This computer hidden from the pair", so the Files
    /// icon brought Server back alone.
    fn for_now_survives_a_follow(cx: &mut TestAppContext, dragger: usize) {
        use crate::left_panel::{Arrange, Icon, PanelMode, Sides, View};
        let w1 = cx.add_window(|w, cx| Root::new_shell_init(w, cx, true));
        cx.update(|app| app.set_global(Services::new(Store::open_in_memory().expect("store"))));
        let w2 = cx.add_window(|w, cx| Root::new_shell_init(w, cx, true));
        for w in [w1, w2] {
            let _ = w.update(cx, |r, window, cx| {
                r.phase = Phase::Ready;
                r.sync_focus(window, cx);
            });
        }
        cx.run_until_parked();
        let settle = |cx: &mut TestAppContext| {
            cx.run_until_parked();
            cx.update(|app| crate::window_hub::reload_all(false, None, app));
            cx.run_until_parked();
        };
        let pair = PanelMode::alone(View::LocalFiles).next_to(
            View::LocalFiles,
            View::Files,
            false,
            Arrange::SideBySide,
        );
        let _ = w1.update(cx, |r, window, cx| {
            r.set_sides(
                Sides {
                    left: Some(pair),
                    right: None,
                    bottom: None,
                },
                window,
                cx,
            )
        });
        settle(cx);
        let _ = w2.update(cx, |r, window, cx| r.ensure_bookmarks_visible(window, cx));
        cx.run_until_parked();
        let w = if dragger == 1 { w1 } else { w2 };
        let _ = w.update(cx, |r, _, cx| {
            r.panel.split = 0.61;
            r.send_panel([None, None], cx);
        });
        settle(cx);
        let shown = w2
            .update(cx, |r, _, _| {
                assert!((r.panel.split - 0.61).abs() < 1e-6, "window 2 followed");
                assert!(r.panel.sides.holds(View::Bookmarks), "{:?}", r.panel.sides);
                assert!(
                    !r.panel.sides.holds(View::LocalFiles),
                    "{:?}",
                    r.panel.sides
                );
                r.panel.sides
            })
            .expect("window");
        let _ = w2.update(cx, |r, window, cx| r.set_sides(shown, window, cx));
        settle(cx);
        for _ in 0..2 {
            let _ = w1.update(cx, |r, window, cx| r.rail_pick(Icon::Files, window, cx));
            settle(cx);
        }
        for (n, w) in [(1, w1), (2, w2)] {
            let _ = w.update(cx, |r, _, _| {
                let side = r.panel.sides.side_of(View::Files).expect("Server is back");
                let m = r.panel.sides.get(side).expect("its side");
                assert_eq!(m.arrange(), Arrange::SideBySide, "window {n}: {m:?}");
                assert_eq!(m.cell_of(View::LocalFiles), Some(0), "window {n}: {m:?}");
                assert_eq!(m.cell_of(View::Files), Some(1), "window {n}: {m:?}");
            });
        }
    }

    #[gpui::test]
    fn a_view_shown_for_now_keeps_what_it_hid_when_another_window_drags_a_divider(
        cx: &mut TestAppContext,
    ) {
        for_now_survives_a_follow(cx, 1);
    }

    #[gpui::test]
    fn a_view_shown_for_now_keeps_what_it_hid_when_its_window_drags_a_divider(
        cx: &mut TestAppContext,
    ) {
        for_now_survives_a_follow(cx, 2);
    }

    /// A window whose store still opens, the panel saved as `saved` with `extra` keys: the user
    /// clicks the Files icon before the read, then the store opens and every window reads it.
    fn files_click_while_opening(
        cx: &mut TestAppContext,
        saved: crate::left_panel::Docking,
        extra: Vec<(&'static str, serde_json::Value)>,
    ) -> gpui::WindowHandle<Root> {
        use crate::left_panel::Icon;
        let w1 = cx.add_window(|w, cx| Root::new_shell_init(w, cx, true));
        let store = Store::open_in_memory().expect("store");
        store
            .update_settings(|st| {
                for (k, v) in saved.to_settings() {
                    if let Some(v) = v {
                        st.extra.insert(k.to_string(), v);
                    }
                }
                for (k, v) in extra {
                    st.extra.insert(k.to_string(), v);
                }
            })
            .expect("stored");
        let _ = w1.update(cx, |r, window, cx| {
            assert!(matches!(r.phase, Phase::Opening));
            r.rail_pick(Icon::Files, window, cx);
        });
        cx.update(|app| app.set_global(Services::new(store.clone())));
        cx.update(|app| crate::window_hub::reload_all(false, None, app));
        cx.run_until_parked();
        w1
    }

    /// Third review of item 14, finding 2: an early click was replayed before the window's
    /// sidebar visibility was read. Saved: the pair on the left, the panel collapsed. The Files
    /// icon on collapsed sides that hold file views opens them as they were; replayed while
    /// the window still had its default (open) panel, it collapsed them instead.
    #[gpui::test]
    fn an_early_click_is_replayed_on_the_saved_collapsed_panel(cx: &mut TestAppContext) {
        use crate::left_panel::{Arrange, Docking, PanelMode, Sides, View};
        let pair = PanelMode::alone(View::LocalFiles).next_to(
            View::LocalFiles,
            View::Files,
            false,
            Arrange::SideBySide,
        );
        let saved = Docking {
            sides: Sides {
                left: Some(pair),
                right: None,
                bottom: None,
            },
            ..Docking::default()
        };
        let w = files_click_while_opening(
            cx,
            saved,
            vec![(
                crate::app::ui_keys::SIDEBAR_VISIBLE,
                serde_json::json!(false),
            )],
        );
        let _ = w.update(cx, |r, _, _| {
            assert!(r.sidebar_visible, "the click opened the saved panel");
            assert_eq!(r.panel.sides, saved.sides);
        });
    }

    /// Third review of item 14, finding 2: an early click was replayed before the views in
    /// their own windows were read. Saved: Bookmarks on the left, This computer in its own
    /// window. The Files icon brings up the docked file views only; replayed on the default
    /// (no view in a window) it put This computer on a side too.
    #[gpui::test]
    fn an_early_click_is_replayed_with_the_saved_view_windows(cx: &mut TestAppContext) {
        use crate::left_panel::{Docking, Floats, PanelMode, Sides, View};
        let saved = Docking {
            sides: Sides {
                left: Some(PanelMode::BOOKMARKS),
                right: None,
                bottom: None,
            },
            ..Docking::default()
        };
        let w = files_click_while_opening(
            cx,
            saved,
            vec![
                (
                    crate::app::ui_keys::SIDEBAR_VISIBLE,
                    serde_json::json!(true),
                ),
                (
                    crate::left_panel::keys::VIEW_WINDOWS,
                    serde_json::json!(Floats::NONE.with(View::LocalFiles).to_list()),
                ),
            ],
        );
        let _ = w.update(cx, |r, _, cx| {
            assert!(r.panel.sides.holds(View::Files), "{:?}", r.panel.sides);
            assert!(
                !r.panel.sides.holds(View::LocalFiles),
                "{:?}",
                r.panel.sides
            );
            assert!(crate::view_window::floats(cx).holds(View::LocalFiles));
        });
        let (v, _) = cx.update(|app| crate::window_hub::panel(app).expect("read"));
        assert!(
            !v.layout.sides.holds(View::LocalFiles),
            "{:?}",
            v.layout.sides
        );
    }

    /// A view shown only for now in a window that then closes: nothing of it is sent.
    #[gpui::test]
    fn a_view_shown_for_now_in_a_closing_window_sends_nothing(cx: &mut TestAppContext) {
        use crate::left_panel::{PanelMode, Sides};
        let w1 = cx.add_window(|w, cx| Root::new_shell_init(w, cx, true));
        cx.update(|app| app.set_global(Services::new(Store::open_in_memory().expect("store"))));
        let w2 = cx.add_window(|w, cx| Root::new_shell_init(w, cx, true));
        for w in [w1, w2] {
            let _ = w.update(cx, |r, window, cx| {
                r.phase = Phase::Ready;
                r.sync_focus(window, cx);
            });
        }
        cx.run_until_parked();
        let _ = w1.update(cx, |r, window, cx| {
            r.set_sides(
                Sides {
                    left: Some(PanelMode::BOOKMARKS),
                    right: None,
                    bottom: None,
                },
                window,
                cx,
            )
        });
        cx.run_until_parked();
        cx.update(|app| crate::window_hub::reload_all(false, None, app));
        cx.run_until_parked();
        let before = cx.update(|app| crate::window_hub::panel(app).expect("read"));
        let _ = w2.update(cx, |r, window, cx| r.reveal_dock_files(window, cx));
        let _ = w2.update(cx, |_, window, _| window.remove_window());
        cx.run_until_parked();
        let after = cx.update(|app| crate::window_hub::panel(app).expect("read"));
        assert_eq!(after, before, "nothing of the view shown for now was sent");
    }

    /// Review finding 5 of item 14: a window showing a view only for now (Server revealed for
    /// a drop) never puts it in the app's memory, and a send of anything else (a width drag)
    /// never rolls back what another window changed in the memory. (A gpui test: runs on
    /// Linux, not on Windows.)
    #[gpui::test]
    fn a_view_shown_for_now_never_reaches_the_apps_memory(cx: &mut TestAppContext) {
        use crate::left_panel::{Arrange, PanelMode, Side, Sides, View};
        let w1 = cx.add_window(|w, cx| Root::new_shell_init(w, cx, true));
        cx.update(|app| app.set_global(Services::new(Store::open_in_memory().expect("store"))));
        let w2 = cx.add_window(|w, cx| Root::new_shell_init(w, cx, true));
        for w in [w1, w2] {
            let _ = w.update(cx, |r, window, cx| {
                r.phase = Phase::Ready;
                r.sync_focus(window, cx);
            });
        }
        cx.run_until_parked();
        let settle = |cx: &mut TestAppContext| {
            cx.run_until_parked();
            cx.update(|app| crate::window_hub::reload_all(false, None, app));
            cx.run_until_parked();
        };
        let app_memory = |cx: &mut TestAppContext| {
            cx.update(|app| crate::window_hub::panel(app).expect("read").0)
                .memory
        };
        let pair = PanelMode::alone(View::LocalFiles).next_to(
            View::LocalFiles,
            View::Files,
            false,
            Arrange::SideBySide,
        );
        let _ = w1.update(cx, |r, window, cx| {
            r.set_sides(
                Sides {
                    left: Some(pair),
                    right: None,
                    bottom: None,
                },
                window,
                cx,
            )
        });
        settle(cx);
        assert_ne!(
            app_memory(cx).widened,
            Default::default(),
            "the pair widened"
        );
        // Window 2 shows the bookmarks for now (a bookmark shortcut).
        let _ = w2.update(cx, |r, window, cx| r.ensure_bookmarks_visible(window, cx));
        settle(cx);
        let _ = w2.update(cx, |r, _, _| {
            assert!(r.panel.sides.holds(View::Bookmarks), "{:?}", r.panel.sides);
            assert!(!r.panel_saved.holds(View::Bookmarks));
        });
        // In one turn: window 1 drags the left edge (the width to give back is forgotten), and
        // window 2, which has not followed yet, drags its right edge.
        let _ = w1.update(cx, |r, window, cx| {
            r.set_side_width(Side::Left, 520.0, window, cx);
            r.save_side_widths(cx);
        });
        let _ = w2.update(cx, |r, window, cx| {
            r.set_side_width(Side::Right, 300.0, window, cx);
            r.save_side_widths(cx);
        });
        settle(cx);
        let mine = w1
            .update(cx, |r, _, _| (r.view_last, r.widened))
            .expect("window");
        let m = app_memory(cx);
        assert_eq!(m.widened, mine.1, "window 1's change survives");
        assert_eq!(
            m.last, mine.0,
            "window 2's view for now is not in the app's memory"
        );
    }

    /// H2 (decision 1, option a): the panel layout and the Files icon's memory are one value
    /// for the whole app. Two windows: the Files icon in window 1 hides the pair, the only views
    /// on screen (the sides collapse and keep their views, so only the memory changes); window 2
    /// knows where the pair was, and its Bookmarks then Files clicks bring the pair back side by
    /// side, as window 1 would; window 1 follows. Settings reloads as the app runs them. (A gpui
    /// test: runs on Linux, not on Windows.)
    #[gpui::test]
    fn two_windows_share_the_panel_and_the_files_icon_memory(cx: &mut TestAppContext) {
        use crate::left_panel::{Arrange, Icon, PanelMode, Sides, View};
        let w1 = cx.add_window(|w, cx| Root::new_shell_init(w, cx, true));
        cx.update(|app| app.set_global(Services::new(Store::open_in_memory().expect("store"))));
        let w2 = cx.add_window(|w, cx| Root::new_shell_init(w, cx, true));
        for w in [w1, w2] {
            let _ = w.update(cx, |r, window, cx| {
                r.phase = Phase::Ready;
                r.sync_focus(window, cx);
            });
        }
        cx.run_until_parked();
        // Every write is followed by a settings read in every window, as in the app.
        let settle = |cx: &mut TestAppContext| {
            cx.run_until_parked();
            cx.update(|app| crate::window_hub::reload_all(false, None, app));
            cx.run_until_parked();
        };
        let memory = |w: gpui::WindowHandle<Root>, cx: &mut TestAppContext| {
            w.update(cx, |r, _, _| (r.panel_saved, r.view_last, r.widened))
                .expect("window open")
        };
        let pair = PanelMode::alone(View::LocalFiles).next_to(
            View::LocalFiles,
            View::Files,
            false,
            Arrange::SideBySide,
        );
        let _ = w1.update(cx, |r, window, cx| {
            r.set_sides(
                Sides {
                    left: None,
                    right: Some(pair),
                    bottom: None,
                },
                window,
                cx,
            )
        });
        settle(cx);
        assert_eq!(memory(w1, cx), memory(w2, cx), "the layout is the app's");
        // The pair widened the right side; a drag of its edge forgets the width to give back:
        // only the memory changes, the sides stay. Window 2 knows it too.
        let had = w1.update(cx, |r, _, _| r.widened).expect("window open");
        assert_ne!(had, Default::default(), "the pair widened the right side");
        let _ = w1.update(cx, |r, window, cx| {
            r.set_side_width(crate::left_panel::Side::Right, 400.0, window, cx);
            r.save_side_widths(cx);
        });
        settle(cx);
        assert_eq!(
            memory(w1, cx),
            memory(w2, cx),
            "a width set by hand is the app's"
        );
        let _ = w1.update(cx, |r, window, cx| r.rail_pick(Icon::Files, window, cx));
        settle(cx);
        assert_eq!(
            memory(w1, cx),
            memory(w2, cx),
            "where the Files icon hid the pair is known in both windows"
        );
        let _ = w2.update(cx, |r, window, cx| {
            r.rail_pick(Icon::One(View::Bookmarks), window, cx)
        });
        settle(cx);
        let _ = w2.update(cx, |r, window, cx| r.rail_pick(Icon::Files, window, cx));
        settle(cx);
        let _ = w2.update(cx, |r, _, _| {
            let m = r.panel.sides.right.expect("the right side");
            assert_eq!(m.arrange(), Arrange::SideBySide, "{m:?}");
            assert_eq!(m.cell_of(View::LocalFiles), Some(0), "{m:?}");
            assert_eq!(m.cell_of(View::Files), Some(1), "{m:?}");
        });
        assert_eq!(memory(w1, cx), memory(w2, cx), "window 1 follows");
    }

    /// The Files icon's memory is saved with the panel: what the settings hold is what the
    /// window knows (also after a placement on purpose, `show_local_instead`, which forgets
    /// where the file views were hidden from), and a fresh window that reads it brings the pair
    /// back side by side on the right with the bookmarks staying left. (A gpui test: runs on
    /// Linux, not on Windows.)
    #[gpui::test]
    fn the_files_icon_memory_is_saved_with_the_panel_and_read_by_a_fresh_window(
        cx: &mut TestAppContext,
    ) {
        use crate::left_panel::{
            Arrange, Docking, PanelMemory, PanelMode, Side, Sides, View, keys,
        };
        let (root, cx) = open_test_root(cx);
        let refresh = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
        };
        let stored = |cx: &mut VisualTestContext| {
            cx.update(|_, app| {
                app.global::<Services>()
                    .store()
                    .settings()
                    .expect("settings")
            })
        };
        // The memory in the settings, read for the sides in the settings.
        let saved_memory = |cx: &mut VisualTestContext| {
            let s = stored(cx);
            let sides = Docking::from_settings(
                |k| s.extra.get(k).and_then(|v| v.as_str()).map(str::to_string),
                |k| s.extra.get(k).and_then(|v| v.as_f64()),
            )
            .sides;
            let word = s
                .extra
                .get(keys::MEMORY)
                .and_then(|v| v.as_str())?
                .to_string();
            PanelMemory::parse(&word, sides)
        };
        // The settings are read first, as the app does when its store opens: the panel's one
        // writer never writes before a read (it would drop what the settings hold).
        let first = stored(cx);
        cx.update(|window, app| root.update(app, |r, cx| r.load_panel(&first, None, window, cx)));
        let pair = PanelMode::alone(View::LocalFiles).next_to(
            View::LocalFiles,
            View::Files,
            false,
            Arrange::SideBySide,
        );
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.set_sides(
                    Sides {
                        left: Some(PanelMode::BOOKMARKS),
                        right: Some(pair),
                        bottom: None,
                    },
                    window,
                    cx,
                )
            })
        });
        refresh(cx);
        // The Files icon hides the pair: the settings hold where it was.
        let at = cx.debug_bounds("rail-files").expect("icon drawn").center();
        cx.simulate_click(at, gpui::Modifiers::none());
        refresh(cx);
        let (live, widened) = root.read_with(cx, |r, _| {
            assert!(!r.panel.sides.holds(View::Files), "{:?}", r.panel.sides);
            (r.view_last, r.widened)
        });
        let m = saved_memory(cx).expect("the memory is saved with the sides");
        assert_eq!(m.last, live);
        assert_eq!(m.widened, widened);
        // A fresh window (nothing remembered, nothing loaded yet) reads the settings.
        let s = stored(cx);
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.view_last = Default::default();
                r.widened = Default::default();
                r.panel_loaded = false;
                r.load_panel(&s, None, window, cx);
            })
        });
        refresh(cx);
        root.read_with(cx, |r, _| assert_eq!(r.view_last, live));
        let at = cx.debug_bounds("rail-files").expect("icon drawn").center();
        cx.simulate_click(at, gpui::Modifiers::none());
        refresh(cx);
        root.read_with(cx, |r, _| {
            let m = r.panel.sides.right.expect("the right side");
            assert_eq!(m.arrange(), Arrange::SideBySide, "{m:?}");
            assert_eq!(m.cell_of(View::LocalFiles), Some(0), "{m:?}");
            assert_eq!(m.cell_of(View::Files), Some(1), "{m:?}");
            assert_eq!(r.panel.sides.left, Some(PanelMode::BOOKMARKS));
            assert_eq!(r.view_last.get(View::Bookmarks), Side::Left);
        });
        // A placement on purpose: what the window decided is what is saved.
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.set_sides(
                    Sides {
                        left: Some(PanelMode::BOOKMARKS),
                        right: Some(PanelMode::FILES),
                        bottom: None,
                    },
                    window,
                    cx,
                );
                r.show_local_instead(window, cx);
            })
        });
        refresh(cx);
        let live = root.read_with(cx, |r, _| r.view_last);
        let m = saved_memory(cx).expect("the memory is saved with the sides");
        assert_eq!(m.last, live, "the disk keeps what the window dropped");
    }

    /// The owner's report (rc.9): This computer and Server side by side on the right, then the
    /// rail clicked around (Files, Bookmarks, Recent); the pair came back as one place with the
    /// two as tabs. The Files icon hid the only views on screen (the sides collapse and keep
    /// them), the settings reload that follows recorded the collapsed sides and forgot where the
    /// icon had hidden them, and the Bookmarks icon then opened the list alone, so the next
    /// Files click built its first-time place of tabs. Clicked with the mouse, a reload between
    /// every click. (A gpui test: runs on Linux, not on Windows.)
    #[gpui::test]
    fn a_pair_side_by_side_survives_clicks_on_the_rail_and_reloads(cx: &mut TestAppContext) {
        use crate::left_panel::{Arrange, PanelMode, Sides, View};
        let (root, cx) = open_test_root(cx);
        let refresh = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
        };
        // What the store holds, read back as a settings reload does: each read numbered after
        // every write so far (the hub takes it: a read with no generation after the first one
        // would be refused and the reloads would not reach the hub's read path).
        let read_no = std::cell::Cell::new(1_000_000u64);
        let reload = |cx: &mut VisualTestContext| {
            refresh(cx);
            read_no.set(read_no.get() + 1);
            let g = read_no.get();
            cx.update(|window, app| {
                root.update(app, |r, cx| {
                    let s = crate::app::services(cx)
                        .expect("store")
                        .store()
                        .settings()
                        .expect("settings");
                    r.load_panel(&s, Some(g), window, cx);
                })
            });
            refresh(cx);
        };
        let click = |icon: &'static str, cx: &mut VisualTestContext| {
            let at = cx.debug_bounds(icon).expect("icon drawn").center();
            cx.simulate_click(at, gpui::Modifiers::none());
            refresh(cx);
        };
        let pair = PanelMode::alone(View::LocalFiles).next_to(
            View::LocalFiles,
            View::Files,
            false,
            Arrange::SideBySide,
        );
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.set_sides(
                    Sides {
                        left: None,
                        right: Some(pair),
                        bottom: None,
                    },
                    window,
                    cx,
                )
            })
        });
        refresh(cx);
        let kept = |cx: &mut VisualTestContext, step: &str| {
            root.read_with(cx, |r, _| {
                // This computer left of Server, each in its own place (History, which the Files
                // icon always brings, may join This computer's place as a tab).
                let m = r.panel.sides.right.expect("the right side");
                assert_eq!(m.arrange(), Arrange::SideBySide, "{step}: {m:?}");
                assert_eq!(m.cell_of(View::LocalFiles), Some(0), "{step}: {m:?}");
                assert_eq!(m.cell_of(View::Files), Some(1), "{step}: {m:?}");
            });
        };
        kept(cx, "start");
        for (i, icon) in [
            "rail-files",
            "rail-bookmarks",
            "rail-files",
            "rail-recent",
            "rail-recent",
            "rail-files",
            "rail-bookmarks",
            "rail-files",
            "rail-files",
        ]
        .into_iter()
        .enumerate()
        {
            click(icon, cx);
            reload(cx);
            let shown = root.read_with(cx, |r, _| {
                r.sidebar_visible && r.panel.sides.holds(View::Files)
            });
            if shown {
                kept(cx, &format!("click {i} ({icon})"));
            }
        }
        // Collapsed with Ctrl+Shift+B, then the Recent icon: the list opens alone; the Files
        // icon brings the pair back beside each other.
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.set_sides(
                    Sides {
                        left: None,
                        right: Some(pair),
                        bottom: None,
                    },
                    window,
                    cx,
                );
                r.set_sidebar_visible(false, window, cx);
            })
        });
        refresh(cx);
        reload(cx);
        click("rail-recent", cx);
        reload(cx);
        click("rail-files", cx);
        kept(cx, "after the sides were collapsed");
    }

    /// Review finding: one rail change is recorded twice in the app (`RailState::with`, then
    /// `show_sides` from the sides it had), and the second pass forgot what the first had
    /// merged. Bookmarks on the left (the sides never collapse), the pair on the right: This
    /// computer's tab x, then the Files icon twice; History twice, then the Files icon twice;
    /// Server revealed for a file drop while hidden, then the Files icon twice. The pair comes
    /// back side by side each time. (A gpui test: runs on Linux, not on Windows.)
    #[gpui::test]
    fn a_pair_hidden_bit_by_bit_beside_bookmarks_comes_back_side_by_side(cx: &mut TestAppContext) {
        use crate::left_panel::{Arrange, PanelMode, Sides, View};
        let (root, cx) = open_test_root(cx);
        let refresh = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
        };
        let click = |id: &'static str, cx: &mut VisualTestContext| {
            let at = cx.debug_bounds(id).expect("drawn").center();
            cx.simulate_click(at, gpui::Modifiers::none());
            refresh(cx);
        };
        let set = |right: PanelMode, cx: &mut VisualTestContext| {
            cx.update(|window, app| {
                root.update(app, |r, cx| {
                    r.set_sides(
                        Sides {
                            left: Some(PanelMode::BOOKMARKS),
                            right: Some(right),
                            bottom: None,
                        },
                        window,
                        cx,
                    )
                })
            });
            refresh(cx);
        };
        let kept = |cx: &mut VisualTestContext, step: &str| {
            root.read_with(cx, |r, _| {
                let m = r.panel.sides.right.expect("the right side");
                assert_eq!(m.arrange(), Arrange::SideBySide, "{step}: {m:?}");
                assert_eq!(m.cell_of(View::LocalFiles), Some(0), "{step}: {m:?}");
                assert_eq!(m.cell_of(View::Files), Some(1), "{step}: {m:?}");
                assert_eq!(r.panel.sides.left, Some(PanelMode::BOOKMARKS), "{step}");
            });
        };
        let with_history = PanelMode::alone(View::LocalFiles)
            .with_tab(View::LocalFiles, View::Transfers)
            .activate(View::LocalFiles)
            .next_to(View::LocalFiles, View::Files, false, Arrange::SideBySide);
        // This computer's tab x, then the Files icon twice.
        set(with_history, cx);
        click("panel-tab-close-local_files", cx);
        root.read_with(cx, |r, _| {
            assert!(
                !r.panel.sides.holds(View::LocalFiles),
                "{:?}",
                r.panel.sides
            )
        });
        click("rail-files", cx);
        root.read_with(cx, |r, _| {
            assert!(!r.panel.sides.holds(View::Files), "{:?}", r.panel.sides)
        });
        click("rail-files", cx);
        kept(cx, "after the tab's x");
        // History twice (its place hidden, Server stays), then the Files icon twice.
        let toggle_history = |cx: &mut VisualTestContext| {
            cx.update(|window, app| root.update(app, |r, cx| r.toggle_transfers_view(window, cx)));
            refresh(cx);
        };
        set(with_history, cx);
        toggle_history(cx);
        toggle_history(cx);
        click("rail-files", cx);
        click("rail-files", cx);
        kept(cx, "after History");
        // Hidden by the Files icon, Server revealed for a file drop, then the Files icon twice.
        set(with_history, cx);
        click("rail-files", cx);
        cx.update(|window, app| root.update(app, |r, cx| r.reveal_dock_files(window, cx)));
        refresh(cx);
        root.read_with(cx, |r, _| {
            assert!(r.panel.sides.holds(View::Files), "{:?}", r.panel.sides)
        });
        click("rail-files", cx);
        click("rail-files", cx);
        kept(cx, "after a reveal");
    }

    /// The owner's decision: the Files icon's hide, then its show, brings back exactly what was
    /// on screen at the hide. Bookmarks on the left, the pair side by side on the right: This
    /// computer's tab x, then "Show local files" on Server (a placement on purpose), then the
    /// Files icon twice: what was on screen comes back (History beside This computer), not the
    /// places remembered from before.
    /// Then three tabs in one place, Server drawn: the same tabs and drawn tab come back. (A
    /// gpui test: runs on Linux, not on Windows.)
    #[gpui::test]
    fn the_files_icon_brings_back_exactly_what_was_on_screen(cx: &mut TestAppContext) {
        use crate::left_panel::{Arrange, PanelMode, Sides, View};
        let (root, cx) = open_test_root(cx);
        let refresh = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
        };
        let click = |id: &'static str, cx: &mut VisualTestContext| {
            let Some(at) = cx.debug_bounds(id) else {
                panic!("{id} is not drawn");
            };
            let at = at.center();
            cx.simulate_click(at, gpui::Modifiers::none());
            refresh(cx);
        };
        let set = |right: PanelMode, cx: &mut VisualTestContext| {
            cx.update(|window, app| {
                root.update(app, |r, cx| {
                    r.set_sides(
                        Sides {
                            left: Some(PanelMode::BOOKMARKS),
                            right: Some(right),
                            bottom: None,
                        },
                        window,
                        cx,
                    )
                })
            });
            refresh(cx);
        };
        let sides = |cx: &mut VisualTestContext| root.read_with(cx, |r, _| r.panel.sides);
        // History a tab of This computer's place (a tab row: its x is drawn).
        let with_history = PanelMode::alone(View::LocalFiles)
            .with_tab(View::LocalFiles, View::Transfers)
            .activate(View::LocalFiles)
            .next_to(View::LocalFiles, View::Files, false, Arrange::SideBySide);
        set(with_history, cx);
        click("panel-tab-close-local_files", cx);
        click("files-show-local", cx);
        let shown = sides(cx);
        let m = shown.right.expect("the right side");
        assert_eq!(m.cell_of(View::LocalFiles), Some(1), "{shown:?}");
        assert!(!m.holds(View::Files), "{shown:?}");
        click("rail-files", cx);
        assert!(!sides(cx).holds(View::LocalFiles), "{:?}", sides(cx));
        click("rail-files", cx);
        assert_eq!(sides(cx), shown, "after Show local files");
        // Three tabs in one place, Server drawn.
        let tabs = PanelMode::alone(View::LocalFiles)
            .with_tab(View::LocalFiles, View::Files)
            .with_tab(View::LocalFiles, View::Transfers)
            .activate(View::Files);
        set(tabs, cx);
        let shown = sides(cx);
        click("rail-files", cx);
        click("rail-files", cx);
        assert_eq!(sides(cx), shown, "tabs");
    }

    /// Review finding: a file view whose own window the user closed was lost for good (the Files
    /// icon brought back only what was docked). Closing a window is a side effect, as a tab's x:
    /// the view comes back with the Files icon, as a tab. (A gpui test: runs on Linux.)
    #[gpui::test]
    fn a_closed_file_window_comes_back_with_the_files_icon(cx: &mut TestAppContext) {
        use crate::left_panel::{Arrange, Icon, PanelMode, Sides, View, Zone};
        let (root, cx) = open_test_root(cx);
        let refresh = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
        };
        let click = |id: &'static str, cx: &mut VisualTestContext| {
            let Some(at) = cx.debug_bounds(id) else {
                panic!("{id} is not drawn");
            };
            let at = at.center();
            cx.simulate_click(at, gpui::Modifiers::none());
            refresh(cx);
        };
        let sides = |cx: &mut VisualTestContext| root.read_with(cx, |r, _| r.panel.sides);
        let pair = PanelMode::alone(View::LocalFiles).next_to(
            View::LocalFiles,
            View::Files,
            false,
            Arrange::SideBySide,
        );
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.set_sides(
                    Sides {
                        left: Some(PanelMode::BOOKMARKS),
                        right: Some(pair),
                        bottom: None,
                    },
                    window,
                    cx,
                )
            })
        });
        refresh(cx);
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.rail_drop(Icon::One(View::Files), Zone::OwnWindow, window, cx)
            })
        });
        refresh(cx);
        assert!(
            root.read_with(cx, |r, _| r.panel.floats.holds(View::Files)),
            "Server in its own window"
        );
        cx.update(|_, app| crate::view_window::close_by_user(View::Files, app));
        refresh(cx);
        let closed = sides(cx);
        assert!(!closed.holds(View::Files), "{closed:?}");
        assert!(closed.holds(View::LocalFiles), "{closed:?}");
        click("rail-files", cx);
        assert!(!sides(cx).holds(View::LocalFiles), "{:?}", sides(cx));
        click("rail-files", cx);
        let back = sides(cx);
        assert!(back.holds(View::LocalFiles), "{back:?}");
        assert!(back.holds(View::Files), "Server back: {back:?}");
    }

    /// Round 2 review: a file view that leaves the app-wide list of own windows for another
    /// reason than its window closed by the user (another window docked it, or put This
    /// computer in its window) was marked closed in every window, and their next Files icon
    /// brought it back as a tab though nobody closed it. Only `close_by_user` marks it.
    #[gpui::test]
    fn a_file_window_left_by_another_way_is_not_closed_by_the_user(cx: &mut TestAppContext) {
        use crate::left_panel::{Arrange, Icon, PanelMode, Sides, View, Zone};
        let (root, cx) = open_test_root(cx);
        let refresh = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
        };
        let click = |id: &'static str, cx: &mut VisualTestContext| {
            let Some(at) = cx.debug_bounds(id) else {
                panic!("{id} is not drawn");
            };
            let at = at.center();
            cx.simulate_click(at, gpui::Modifiers::none());
            refresh(cx);
        };
        let sides = |cx: &mut VisualTestContext| root.read_with(cx, |r, _| r.panel.sides);
        let pair = PanelMode::alone(View::LocalFiles).next_to(
            View::LocalFiles,
            View::Files,
            false,
            Arrange::SideBySide,
        );
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.set_sides(
                    Sides {
                        left: Some(PanelMode::BOOKMARKS),
                        right: Some(pair),
                        bottom: None,
                    },
                    window,
                    cx,
                )
            })
        });
        refresh(cx);
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.rail_drop(Icon::One(View::Files), Zone::OwnWindow, window, cx)
            })
        });
        refresh(cx);
        assert!(root.read_with(cx, |r, _| r.panel.floats.holds(View::Files)));
        // Another window takes Server out of its own window (as a dock there does): the list
        // changes, nobody closed the window.
        cx.update(|_, app| {
            let cur = crate::view_window::floats(app);
            crate::view_window::change(cur, cur.without(View::Files), app)
        });
        refresh(cx);
        let now = sides(cx);
        assert!(!now.holds(View::Files), "{now:?}");
        click("rail-files", cx);
        click("rail-files", cx);
        let back = sides(cx);
        assert!(back.holds(View::LocalFiles), "{back:?}");
        assert!(
            !back.holds(View::Files),
            "Server not closed by the user: {back:?}"
        );
    }

    /// Review finding: a settings reload read before the bottom height's own write put the old
    /// height back. A reload older than that write is not taken; a newer one is.
    #[gpui::test]
    fn an_older_reload_does_not_put_the_bottom_height_back(cx: &mut TestAppContext) {
        use crate::left_panel::{PanelMode, keys};
        let (root, cx) = open_test_root(cx);
        with_bottom_dock(&root, PanelMode::QUICK_COMMANDS, 240.0, cx);
        let before = cx.update(|_, app| crate::window_hub::current_read_gen(app));
        cx.update(|_, app| {
            root.update(app, |r, cx| {
                r.bottom_height = 300.0;
                r.save_bottom_height(cx);
            })
        });
        bottom_refresh(cx);
        let written = root
            .read_with(cx, |r, _| r.bottom_written_gen)
            .expect("the write landed");
        let with_h = |h: f64| {
            let mut s = AppSettings::default();
            s.extra.insert(keys::BOTTOM_HEIGHT.to_string(), h.into());
            s
        };
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.load_panel(&with_h(240.0), Some(before.min(written)), window, cx)
            })
        });
        root.read_with(cx, |r, _| assert_eq!(r.bottom_height, 300.0, "older read"));
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.load_panel(&with_h(260.0), Some(written + 1), window, cx)
            })
        });
        root.read_with(cx, |r, _| assert_eq!(r.bottom_height, 260.0, "newer read"));
    }

    /// The sides collapsed (Ctrl+Shift+B) or a narrow window: the dock goes with them and the
    /// terminal gets its height back.
    #[gpui::test]
    fn collapsing_the_sides_gives_the_terminal_the_docks_height(cx: &mut TestAppContext) {
        use crate::left_panel::PanelMode;
        let (root, cx) = open_test_root(cx);
        let tile_h = |cx: &mut VisualTestContext| {
            cx.update(|window, app| root.read(app).tile_rect(window).h)
        };
        let open = tile_h(cx);
        with_bottom_dock(&root, PanelMode::QUICK_COMMANDS, 240.0, cx);
        let docked = tile_h(cx);
        assert!(open - docked >= 240.0, "{open} -> {docked}");
        cx.update(|window, app| root.update(app, |r, cx| r.set_sidebar_visible(false, window, cx)));
        bottom_refresh(cx);
        assert_eq!(tile_h(cx), open, "collapsed");
        let h = cx.update(|window, app| root.read(app).bottom_drawn_height(window));
        assert_eq!(h, 0.0);
        root.read_with(cx, |r, _| {
            assert_eq!(
                r.panel.sides.bottom,
                Some(PanelMode::QUICK_COMMANDS),
                "kept"
            )
        });
        cx.update(|window, app| root.update(app, |r, cx| r.set_sidebar_visible(true, window, cx)));
        bottom_refresh(cx);
        assert_eq!(tile_h(cx), docked, "back");
        // A window under 900 px: collapsed too.
        cx.simulate_resize(size(px(850.0), px(640.0)));
        bottom_refresh(cx);
        let h = cx.update(|window, app| root.read(app).bottom_drawn_height(window));
        assert_eq!(h, 0.0, "narrow");
    }

    /// A shorter window draws the dock lower; the stored height stays, and comes back when the
    /// window is taller again.
    #[gpui::test]
    fn a_shorter_window_keeps_the_stored_bottom_height(cx: &mut TestAppContext) {
        use crate::left_panel::PanelMode;
        let (root, cx) = open_test_root(cx);
        with_bottom_dock(&root, PanelMode::QUICK_COMMANDS, 400.0, cx);
        let drawn = |cx: &mut VisualTestContext| {
            cx.update(|window, app| root.read(app).bottom_drawn_height(window))
        };
        assert_eq!(drawn(cx), 400.0);
        cx.simulate_resize(size(px(1000.0), px(420.0)));
        bottom_refresh(cx);
        assert!(drawn(cx) < 400.0 && drawn(cx) > 0.0, "{}", drawn(cx));
        root.read_with(cx, |r, _| assert_eq!(r.bottom_height, 400.0));
        cx.simulate_resize(size(px(1000.0), px(900.0)));
        bottom_refresh(cx);
        assert_eq!(drawn(cx), 400.0);
        root.read_with(cx, |r, _| assert_eq!(r.bottom_height, 400.0));
    }

    /// A toolbar attached at the bottom: the dock sits above it, across the window.
    #[gpui::test]
    fn the_dock_sits_above_a_toolbar_attached_at_the_bottom(cx: &mut TestAppContext) {
        use crate::left_panel::{Icon, PanelMode};
        use crate::rail_place::{Edge, Place};
        let (root, cx) = open_test_root(cx);
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.rail_moved(Place::Attached(Edge::Bottom), window, cx)
            })
        });
        with_bottom_dock(&root, PanelMode::QUICK_COMMANDS, 200.0, cx);
        let dock = cx.debug_bounds("side-bottom").expect("dock drawn");
        let vw = cx.update(|window, _| f32::from(window.viewport_size().width));
        assert_eq!(dock.origin.x, px(0.0));
        assert!((f32::from(dock.size.width) - vw).abs() < 1.0);
        let icon = cx
            .debug_bounds(Box::leak(
                format!("rail-{}", Icon::RAIL[0].key()).into_boxed_str(),
            ))
            .expect("toolbar drawn");
        assert!(
            icon.origin.y >= dock.origin.y + dock.size.height - px(0.5),
            "toolbar under the dock: {icon:?} / {dock:?}"
        );
    }

    /// The Files icon (the owner's design, step 3a): a click opens This computer, Server and
    /// History as tabs of one place, in that order; dragged to the right edge, the three move
    /// there as that one place; a click hides them and the next brings them back there. Driven
    /// with the mouse, as on screen. (A gpui test: runs on Linux, not on Windows.)
    #[gpui::test]
    fn the_files_icon_opens_the_three_file_tabs_and_drags_them_as_one_place(
        cx: &mut TestAppContext,
    ) {
        use crate::left_panel::{PanelMode, Sides, View};
        let (root, cx) = open_test_root(cx);
        let refresh = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
        };
        let none = gpui::Modifiers::none;
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.set_sides(Sides::left_only(PanelMode::BOOKMARKS), window, cx)
            })
        });
        refresh(cx);
        let three = |active: View| {
            PanelMode::alone(View::LocalFiles)
                .with_tab(View::LocalFiles, View::Files)
                .with_tab(View::LocalFiles, View::Transfers)
                .activate(active)
        };
        // A click: the three as tabs on the left, This computer drawn.
        let icon = cx.debug_bounds("rail-files").expect("Files icon").center();
        cx.simulate_click(icon, none());
        refresh(cx);
        root.read_with(cx, |r, _| {
            assert_eq!(r.panel.sides.left, Some(three(View::LocalFiles)));
            assert_eq!(r.panel.sides.right, None);
        });
        assert!(cx.debug_bounds("tab-row-local_files").is_some(), "tab row");
        let tab = |k: &str, cx: &mut VisualTestContext| {
            cx.debug_bounds(Box::leak(format!("panel-tab-{k}").into_boxed_str()))
                .unwrap_or_else(|| panic!("tab {k} drawn"))
        };
        let (l, s, h) = (
            tab("local_files", cx),
            tab("files", cx),
            tab("transfers", cx),
        );
        assert!(
            l.origin.x < s.origin.x && s.origin.x < h.origin.x,
            "This computer, Server, History"
        );
        assert_eq!(
            (l.origin.y, s.origin.y),
            (h.origin.y, h.origin.y),
            "one row"
        );
        // Dragged to the right edge strip: the three move there as one place.
        let (vw, top, hgt) = cx.update(|window, app| {
            let r = root.read(app);
            let b = r.body_rect(window);
            (f32::from(window.viewport_size().width), b.y, b.h)
        });
        let ins = cx.update(|_, app| root.read(app).rail_insets());
        let to = point(
            px(vw - ins.right - left_panel_strip() / 2.0),
            px(top + hgt * 0.5),
        );
        cx.simulate_mouse_down(icon, MouseButton::Left, none());
        cx.simulate_mouse_move(
            point(icon.x + px(20.0), icon.y),
            Some(MouseButton::Left),
            none(),
        );
        refresh(cx);
        cx.simulate_mouse_move(
            point((icon.x + to.x) / 2.0, to.y),
            Some(MouseButton::Left),
            none(),
        );
        refresh(cx);
        cx.simulate_mouse_move(to, Some(MouseButton::Left), none());
        refresh(cx);
        cx.simulate_mouse_up(to, MouseButton::Left, none());
        refresh(cx);
        root.read_with(cx, |r, _| {
            assert_eq!(r.panel.sides.right, Some(three(View::LocalFiles)));
            assert_eq!(r.panel.sides.left, None, "nothing left behind");
            assert!(r.sidebar_visible);
        });
        // Drawn on the right now: the tabs' latest bounds are there.
        let h = tab("transfers", cx);
        assert!(h.origin.x > px(vw / 2.0), "History's tab on the right");
        // A click hides them (all the sides showed: they collapse and keep them); the next
        // brings them back on the right.
        cx.simulate_click(icon, none());
        refresh(cx);
        root.read_with(cx, |r, _| assert!(!r.sidebar_visible));
        cx.simulate_click(icon, none());
        refresh(cx);
        root.read_with(cx, |r, _| {
            assert!(r.sidebar_visible);
            assert_eq!(r.panel.sides.right, Some(three(View::LocalFiles)));
        });
    }

    fn left_panel_strip() -> f32 {
        crate::left_panel::EDGE_STRIP
    }

    #[gpui::test]
    fn the_toolbar_keeps_its_first_place_and_moves_to_any_edge(cx: &mut TestAppContext) {
        use crate::left_panel::{View, Zone};
        use crate::rail_place::{Edge, Place};
        let (root, cx) = open_test_root(cx);
        let refresh = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
        };
        refresh(cx);
        // Its first place: the 38 px rail at the left edge, icon for icon where the end-to-end
        // scripts click it; the grip comes after the last icon.
        let rail = cx.debug_bounds("left-rail").expect("toolbar drawn");
        assert_eq!((rail.origin.x, rail.size.width), (px(0.0), px(38.0)));
        let bm = cx.debug_bounds("rail-bookmarks").expect("bookmarks icon");
        // Full width inside the rail's 1 px right border, as on main.
        assert_eq!((bm.size.width, bm.size.height), (px(37.0), px(38.0)));
        assert_eq!(bm.origin.y, rail.origin.y + px(4.0));
        let qc = cx
            .debug_bounds("rail-quick_commands")
            .expect("quick commands icon");
        assert_eq!(qc.origin.y, bm.origin.y + px(3.0 * 40.0));
        let grip = cx
            .debug_bounds("rail-more")
            .expect("More button, the drag handle");
        assert!(grip.origin.y >= qc.origin.y + qc.size.height);
        // An icon let go over the drop zones from the floating toolbar lands where they are
        // drawn: the left strip, the docked list, the terminal; on the toolbar nothing.
        cx.update(|window, app| {
            let r = root.read(app);
            assert_eq!(
                r.zone_at((60.0, 300.0), window),
                Some(Zone::Edge(crate::left_panel::Side::Left))
            );
            assert_eq!(r.zone_at((10.0, 300.0), window), None);
            assert_eq!(r.zone_at((700.0, 300.0), window), Some(Zone::OwnWindow));
            // Over the docked list (when the left side is drawn at this size): one of its zones.
            if r.drawn_side_widths(window).0 > 200.0 {
                assert!(matches!(
                    r.zone_at((200.0, 300.0), window),
                    Some(
                        Zone::Above(View::Bookmarks)
                            | Zone::Middle(View::Bookmarks)
                            | Zone::Below(View::Bookmarks)
                    )
                ));
            }
        });
        let tile =
            |cx: &mut VisualTestContext| cx.update(|window, app| root.read(app).tile_rect(window));
        let left_tile = tile(cx);
        let put = |p: Place, cx: &mut VisualTestContext| {
            cx.update(|window, app| {
                crate::rail_window::on_settings(p, None, app);
                root.update(app, |r, cx| r.rail_moved(p, window, cx));
            });
            refresh(cx);
        };
        // Top: horizontal, across the window, height taken from the terminal.
        put(Place::Attached(Edge::Top), cx);
        let rail = cx.debug_bounds("left-rail").expect("toolbar on top");
        assert_eq!((rail.origin.x, rail.size.height), (px(0.0), px(38.0)));
        let (bm, srv) = (
            cx.debug_bounds("rail-bookmarks").expect("bookmarks"),
            cx.debug_bounds("rail-files").expect("server"),
        );
        assert_eq!(srv.origin.y, bm.origin.y);
        assert!(srv.origin.x > bm.origin.x);
        let top_tile = tile(cx);
        assert_eq!(top_tile.y, left_tile.y + 38.0);
        assert_eq!(top_tile.x, left_tile.x - 38.0);
        // Right: vertical, at the window's right edge; the left side starts at the left edge.
        put(Place::Attached(Edge::Right), cx);
        let rail = cx.debug_bounds("left-rail").expect("toolbar on the right");
        assert_eq!(rail.origin.x + rail.size.width, px(1000.0));
        assert_eq!(tile(cx).x, left_tile.x - 38.0);
        // Floating: not drawn in the terminal window, which gets the whole body.
        cx.update(|window, app| {
            root.update(app, |r, cx| r.rail_moved(Place::Floating, window, cx))
        });
        refresh(cx);
        // (gpui keeps an element's debug bounds after it stops being drawn, so this is checked
        // by the layout: no inset, the terminal starts where the left toolbar's width was.)
        cx.update(|_, app| {
            let ins = root.read(app).rail_insets();
            assert_eq!(
                (ins.left, ins.right, ins.top, ins.bottom),
                (0.0, 0.0, 0.0, 0.0)
            );
        });
        let float_tile = tile(cx);
        assert_eq!(
            (float_tile.x, float_tile.y),
            (left_tile.x - 38.0, left_tile.y)
        );
        // The grip let go near the bottom edge attaches the toolbar there, app-wide.
        put(Place::default(), cx);
        cx.update(|window, app| {
            root.update(app, |r, cx| r.grip_let_go_at((500.0, 630.0), window, cx))
        });
        cx.run_until_parked();
        cx.update(|_, app| {
            assert_eq!(
                crate::rail_window::place(app),
                Place::Attached(Edge::Bottom)
            );
        });
    }

    /// The transfer strip (the owner's design): a running transfer that goes to This computer is
    /// drawn under that list; finished, it stays 5 s by the window's clock and leaves, also
    /// without a redraw in between. The window's transfers are a fixed list here (nothing can
    /// run a real transfer in a test). (A gpui test: runs on Linux, not on Windows.)
    #[gpui::test]
    fn a_strip_row_shows_under_this_computer_and_leaves_five_seconds_after_it_finished(
        cx: &mut TestAppContext,
    ) {
        use crate::left_panel::{PanelMode, Sides, View};
        use crate::transfer_strip::{Placement, StripList, StripRoute};
        use crate::transfer_strip_view::{StripLook, StripRow};
        use nekoterm_store::{TransferDirection, TransferProtocol, TransferStatus};
        let (root, cx) = open_test_root(cx);
        let refresh = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
        };
        let row = |status: TransferStatus| {
            crate::transfers_view::row_from_ledger(&nekoterm_store::TransferLedgerEntry {
                id: "sftp:strip-test".into(),
                protocol: TransferProtocol::Sftp,
                direction: TransferDirection::Download,
                host_key: String::new(),
                host_label: "srv.example".into(),
                name: "report.pdf".into(),
                local_path: "/tmp/report.pdf".into(),
                remote_path: "/srv/report.pdf".into(),
                total_bytes: Some(1000),
                done_bytes: 400,
                checkpoint_acked: 0,
                is_dir: false,
                status,
                error_text: String::new(),
                partial_name: String::new(),
                local_dev: None,
                local_ino: None,
                write_seq: 0,
                created_at: 1,
                updated_at: 1,
            })
        };
        let live: Rc<std::cell::RefCell<Vec<StripRow>>> = Rc::default();
        let feed = live.clone();
        let data = root.read_with(cx, |r, _| r.strips.data.clone());
        cx.update(|window, app| {
            data.update(app, |d, _| {
                d.set_source(Rc::new(move |_, _| {
                    Some(StripLook {
                        rows: feed.borrow().clone(),
                        alive: Default::default(),
                    })
                }))
            });
            root.update(app, |r, cx| {
                r.set_sides(
                    Sides {
                        left: Some(PanelMode::alone(View::LocalFiles)),
                        right: None,
                        bottom: None,
                    },
                    window,
                    cx,
                )
            });
        });
        refresh(cx);
        assert!(
            cx.debug_bounds("files-local-side").is_some(),
            "This computer"
        );
        assert!(
            cx.debug_bounds("transfer-strip-local").is_none(),
            "no strip while nothing runs"
        );
        let set = |status, cx: &mut VisualTestContext| {
            *live.borrow_mut() = vec![StripRow {
                row: row(status),
                place: Placement {
                    route: StripRoute::Local,
                    runner: Some(1),
                },
                owner: crate::transfer_strip::Owner::Browser(1),
            }];
            root.update(cx, |r, cx| r.refresh_transfers_from_other_window(cx));
        };
        set(TransferStatus::Active, cx);
        refresh(cx);
        assert!(cx.debug_bounds("transfer-strip-local").is_some(), "strip");
        assert!(
            cx.debug_bounds("strip-row-sftp:strip-test").is_some(),
            "the running row is drawn"
        );
        // It finished: still there for a moment, then gone 5 s later.
        set(TransferStatus::Completed, cx);
        refresh(cx);
        let shown = |cx: &mut VisualTestContext| {
            cx.update(|_, app| {
                let now = app.background_executor().now();
                data.read(app).rows_for(StripList::Local, now).len()
            })
        };
        assert_eq!(shown(cx), 1, "finished, still shown");
        cx.executor().advance_clock(Duration::from_millis(4_900));
        refresh(cx);
        assert_eq!(shown(cx), 1, "not yet 5 s");
        cx.executor().advance_clock(Duration::from_millis(200));
        refresh(cx);
        assert_eq!(shown(cx), 0, "left after 5 s");
        // The tick took it out by itself (no new look was asked for), and the board still holding
        // the finished row does not bring it back.
        cx.update(|_, app| assert!(data.read(app).state().tracked().is_empty()));
        root.update(cx, |r, cx| r.refresh_transfers_from_other_window(cx));
        refresh(cx);
        assert_eq!(shown(cx), 0, "it does not come back");
    }

    /// This computer's strip is drawn under the Server list when This computer is not drawn: a
    /// download there is not left unseen.
    #[gpui::test]
    fn this_computers_strip_shows_under_the_server_list_when_this_computer_is_hidden(
        cx: &mut TestAppContext,
    ) {
        use crate::left_panel::{PanelMode, Sides, View};
        use crate::transfer_strip::{LocalStripAt, Owner, Placement, StripRoute};
        use crate::transfer_strip_view::{StripLook, StripRow};
        use nekoterm_store::{TransferDirection, TransferProtocol, TransferStatus};
        let (root, cx) = open_test_root(cx);
        let row = crate::transfers_view::row_from_ledger(&nekoterm_store::TransferLedgerEntry {
            id: "sftp:down".into(),
            protocol: TransferProtocol::Sftp,
            direction: TransferDirection::Download,
            host_key: String::new(),
            host_label: "srv.example".into(),
            name: "report.pdf".into(),
            local_path: "/tmp/report.pdf".into(),
            remote_path: "/srv/report.pdf".into(),
            total_bytes: Some(1000),
            done_bytes: 400,
            checkpoint_acked: 0,
            is_dir: false,
            status: TransferStatus::Active,
            error_text: String::new(),
            partial_name: String::new(),
            local_dev: None,
            local_ino: None,
            write_seq: 0,
            created_at: 1,
            updated_at: 1,
        });
        let data = root.read_with(cx, |r, _| r.strips.data.clone());
        cx.update(|window, app| {
            data.update(app, |d, _| {
                d.set_source(Rc::new(move |_, _| {
                    Some(StripLook {
                        rows: vec![StripRow {
                            row: row.clone(),
                            place: Placement {
                                route: StripRoute::Local,
                                runner: Some(1),
                            },
                            owner: Owner::Browser(1),
                        }],
                        alive: Default::default(),
                    })
                }))
            });
            root.update(app, |r, cx| {
                r.set_sides(
                    Sides {
                        left: Some(PanelMode::alone(View::Files)),
                        right: None,
                        bottom: None,
                    },
                    window,
                    cx,
                );
                r.refresh_transfers_from_other_window(cx);
            });
        });
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        assert!(cx.debug_bounds("files-remote-side").is_some(), "Server");
        assert!(cx.debug_bounds("files-local-side").is_none());
        root.read_with(cx, |r, _| {
            assert_eq!(r.local_strip_at(), LocalStripAt::Server)
        });
        assert!(
            cx.debug_bounds("transfer-strip-local").is_some(),
            "the download shows under the Server list"
        );
        assert!(cx.debug_bounds("strip-row-sftp:down").is_some());
    }

    /// The two lists side by side (here along the bottom) draw ONE strip under the pair (the
    /// owner's design, step 5): the rows of either list in one list with one row limit and one
    /// "+N more"; neither list draws a strip of its own.
    #[gpui::test]
    fn the_lists_side_by_side_draw_one_strip_with_the_rows_of_both(cx: &mut TestAppContext) {
        use crate::left_panel::{PanelMode, Sides, View};
        use crate::transfer_strip::{Owner, Placement, StripList, StripRoute};
        use crate::transfer_strip_view::{StripLook, StripRow};
        use nekoterm_store::{TransferDirection, TransferProtocol, TransferStatus};
        let (root, cx) = open_test_root(cx);
        // The test window has no terminal for the Server list to show, so every row here goes to
        // This computer; that the merged list holds the rows of either list is the pure test
        // `the_strip_under_both_lists_shows_the_rows_of_either` (transfer_strip.rs).
        let row = |id: &str, direction| {
            crate::transfers_view::row_from_ledger(&nekoterm_store::TransferLedgerEntry {
                id: id.into(),
                protocol: TransferProtocol::Sftp,
                direction,
                host_key: String::new(),
                host_label: "srv.example".into(),
                name: format!("{id}.bin"),
                local_path: "/tmp/x".into(),
                remote_path: "/srv/x".into(),
                total_bytes: Some(1000),
                done_bytes: 400,
                checkpoint_acked: 0,
                is_dir: false,
                status: TransferStatus::Active,
                error_text: String::new(),
                partial_name: String::new(),
                local_dev: None,
                local_ino: None,
                write_seq: 0,
                created_at: 1,
                updated_at: 1,
            })
        };
        // Five downloads to This computer.
        let mut rows = Vec::new();
        for i in 0..5 {
            rows.push(StripRow {
                row: row(&format!("sftp:down{i}"), TransferDirection::Download),
                place: Placement {
                    route: StripRoute::Local,
                    runner: Some(1),
                },
                owner: Owner::Browser(1),
            });
        }
        let data = root.read_with(cx, |r, _| r.strips.data.clone());
        cx.update(|window, app| {
            data.update(app, |d, _| {
                d.set_source(Rc::new(move |_, _| {
                    Some(StripLook {
                        rows: rows.clone(),
                        alive: Default::default(),
                    })
                }))
            });
            root.update(app, |r, cx| {
                r.set_sides(
                    Sides {
                        left: Some(PanelMode::BOOKMARKS),
                        right: None,
                        bottom: Some(PanelMode::pair(View::LocalFiles, View::Files)),
                    }
                    .normalized(),
                    window,
                    cx,
                );
                r.refresh_transfers_from_other_window(cx);
            });
        });
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("files-local-side").is_some(),
            "This computer"
        );
        assert!(cx.debug_bounds("files-remote-side").is_some(), "Server");
        let band = cx.debug_bounds("files-merged-strip").expect("one strip");
        let local = cx.debug_bounds("files-local-side").expect("This computer");
        let server = cx.debug_bounds("files-remote-side").expect("Server");
        assert!(band.origin.x <= local.origin.x.min(server.origin.x) + px(1.0));
        assert!(
            band.origin.x + band.size.width + px(1.0)
                >= (local.origin.x + local.size.width).max(server.origin.x + server.size.width),
            "across both lists"
        );
        assert!(cx.debug_bounds("transfer-strip-both").is_some());
        // Never drawn in this test: the lists' own strips.
        assert!(cx.debug_bounds("transfer-strip-local").is_none());
        assert!(cx.debug_bounds("transfer-strip-server").is_none());
        // One list of five rows; three drawn and one "+2 more".
        let shown = cx.update(|_, app| {
            let now = app.background_executor().now();
            let shown = root.read(app).server_shown(app);
            data.read(app).rows_for(StripList::Both(shown), now)
        });
        assert_eq!(shown.len(), 5);
        assert!(
            cx.debug_bounds("transfer-strip-more-both").is_some(),
            "+N more"
        );
        assert!(cx.debug_bounds("transfer-strip-more-local").is_none());
        assert!(cx.debug_bounds("transfer-strip-more-server").is_none());
        let drawn = shown
            .iter()
            .filter(|(r, _)| {
                cx.debug_bounds(Box::leak(format!("strip-row-{}", r.id).into_boxed_str()))
                    .is_some()
            })
            .count();
        assert_eq!(drawn, 3, "one row limit for the two lists");
    }

    /// A docked browser's own starts go to the Server list from the moment it is attached (a
    /// ledger resume before it was ever drawn included), and the strips leave out a Files pane's
    /// own transfers (its list shows them).
    #[gpui::test]
    fn a_dock_routes_to_the_server_list_before_it_is_drawn(cx: &mut TestAppContext) {
        use crate::files::board::{Direction, Row};
        use crate::transfer_strip::StripRoute;
        use nekoterm_core::ssh::sftp::{TransferId, TransferQueue};
        let (root, cx) = open_test_root(cx);
        cx.update(|_window, app| {
            let queue = TransferQueue::new(Default::default()).expect("queue");
            let files = app
                .new(|cx| crate::files::FilesView::new("dock-host".into(), queue, false, None, cx));
            let start = SshStart::from_args_in(
                &SshArgs {
                    target: "dock-host".into(),
                    ..Default::default()
                },
                || Ok(Arc::new(nekoterm_core::ssh::SshConfig::default())),
            )
            .expect("ssh start");
            let ssh = app.new(|cx| SshView::new_files_for_test(start, files.clone(), cx));
            root.update(app, |r, cx| {
                let id = PaneId::alloc();
                r.docks.push(left::Dock {
                    id,
                    owner: None,
                    host: files_toggle::HostKey::Target {
                        user: String::new(),
                        host: "dock-host".into(),
                        port: 22,
                        private: false,
                    },
                    state: PaneState {
                        view: Pane::Ssh(ssh.clone()),
                        title: "dock-host".into(),
                        osc: String::new(),
                        opened_from: OpenedFrom::new(None),
                        fingerprint: None,
                        layers: Layers::default(),
                        log: LogMeta::default(),
                        private: false,
                        quick_text: None,
                        open_label: "dock-host".into(),
                        activity: Default::default(),
                        history_target: None,
                        broadcast_opt_out: false,
                        origin: LocalOrigin::DefaultShell,
                        _sub: None,
                        flight: Default::default(),
                    },
                });
                assert_eq!(files.read(cx).list_route(), StripRoute::FilesPane);
                r.sync_dock_list_route(id, cx);
                assert_eq!(files.read(cx).list_route(), StripRoute::Server(None));
                files.update(cx, |f, _| {
                    f.add_row_for_test(
                        Row::new(TransferId(1), 1, "pane.txt".into(), Direction::Upload)
                            .with_route(StripRoute::FilesPane),
                    );
                    f.add_row_for_test(
                        Row::new(TransferId(2), 1, "here.txt".into(), Direction::Download)
                            .with_route(StripRoute::Local),
                    );
                });
                let look = r.strip_look(&|_| false, cx);
                let names: Vec<&str> = look.rows.iter().map(|s| s.row.name.as_str()).collect();
                assert_eq!(names, ["here.txt"]);
                assert_eq!(look.rows[0].place.route, StripRoute::Local);
            });
        });
    }

    #[gpui::test]
    fn mcp_approval_lifecycle_queue_deferral_observe_and_shutdown_never_double_borrow(
        cx: &mut TestAppContext,
    ) {
        use nekoterm_ipc::mcp_bridge::{BridgeErrorCode, BridgeResponse};

        let (root, vcx) = open_test_root(cx);

        // Save a non-PROD bookmark and turn Live MCP Bridge to Act mode.
        let bm_id = vcx.update(|_window, app| {
            let svc = crate::app::services(app).expect("services");
            let bm = svc
                .store()
                .create_bookmark(nekoterm_store::Bookmark::ssh(
                    "Demo",
                    "demo.example.invalid",
                    "ops",
                ))
                .expect("create bookmark");
            let mut settings = crate::app::settings(app).as_ref().clone();
            settings.extra.insert(
                crate::mcp_bridge::MCP_BRIDGE_MODE_KEY.into(),
                serde_json::json!("act"),
            );
            crate::window_hub::update_settings_optimistic(Arc::new(settings), app);
            bm.id
        });
        vcx.run_until_parked();

        let wait_resp = |rx: &std::sync::mpsc::Receiver<BridgeResponse>,
                         vcx: &mut VisualTestContext| {
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                vcx.run_until_parked();
                if let Ok(resp) = rx.try_recv() {
                    return resp;
                }
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for MCP bridge response"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        };

        // 1. Enqueue 2 approvals: confirming #1 must NOT decline as UserDeclined, must NOT
        //    double-borrow Root, and must promote #2; cancelling #2 responds UserDeclined.
        let (rx1, rx2) = vcx.update(|_window, app| {
            let r1 = crate::mcp_bridge::enqueue_open_session_approval_for_test(&bm_id, "Demo", app);
            let r2 = crate::mcp_bridge::enqueue_open_session_approval_for_test(&bm_id, "Demo", app);
            assert_eq!(crate::mcp_bridge::pending_approvals_count_for_test(app), 2);
            (r1, r2)
        });
        vcx.run_until_parked();

        vcx.update(|window, app| {
            let dialog1 = root
                .read(app)
                .modals
                .iter()
                .find(|m| matches!(m.role, ModalRole::McpApproval(_)))
                .expect("approval #1 modal")
                .view
                .clone()
                .downcast::<crate::confirm::ConfirmDialog>()
                .unwrap_or_else(|_| panic!("ConfirmDialog"));
            dialog1.update(app, |d, cx| {
                assert!(!d.is_accepted());
                d.confirm_for_test(window, cx);
                assert!(d.is_accepted());
            });
        });
        let resp1 = wait_resp(&rx1, vcx);
        assert!(
            matches!(resp1, BridgeResponse::OpenSession(_)),
            "confirming #1 must resolve OpenSession (not UserDeclined), got {resp1:?}"
        );

        // #2 must now be promoted and visible in root.modals; cancelling it must not double-borrow.
        vcx.update(|window, app| {
            root.update(app, |r, cx| {
                let m2_id = r
                    .modals
                    .iter()
                    .find(|m| matches!(m.role, ModalRole::McpApproval(_)))
                    .expect("promoted approval #2 modal")
                    .id;
                r.remove_modal(m2_id, window, cx);
            });
        });
        let resp2 = wait_resp(&rx2, vcx);
        assert!(
            matches!(
                resp2,
                BridgeResponse::Error(ref e) if e.code == BridgeErrorCode::UserDeclined
            ),
            "cancelling #2 must return UserDeclined, got {resp2:?}"
        );

        // 2. Open DialogKind::About while enqueueing approval #3: must defer (never stack or fail
        //    closed), then pump cleanly when About closes; choosing Alt installs the session grant.
        let rx3 = vcx.update(|window, app| {
            root.update(app, |r, cx| {
                r.open_dialog(DialogKind::About, window, cx);
                assert!(!r.can_show_mcp_approval());
            });
            crate::mcp_bridge::enqueue_open_session_approval_for_test(&bm_id, "Demo", app)
        });
        vcx.run_until_parked();
        root.read_with(vcx, |r, _| {
            assert_eq!(r.modals.len(), 1, "approval #3 must not stack over About");
            assert!(
                !r.modals
                    .iter()
                    .any(|m| matches!(m.role, ModalRole::McpApproval(_)))
            );
        });
        assert!(
            rx3.try_recv().is_err(),
            "deferred approval #3 must remain pending while About is open"
        );
        vcx.update(|window, app| {
            root.update(app, |r, cx| {
                let about_id = r.modals.last().expect("About").id;
                r.remove_modal(about_id, window, cx);
            });
        });
        vcx.run_until_parked();

        vcx.update(|window, app| {
            let dialog3 = root
                .read(app)
                .modals
                .iter()
                .find(|m| matches!(m.role, ModalRole::McpApproval(_)))
                .expect("pumped approval #3 modal")
                .view
                .clone()
                .downcast::<crate::confirm::ConfirmDialog>()
                .unwrap_or_else(|_| panic!("ConfirmDialog"));
            dialog3.update(app, |d, cx| {
                d.choose_alt_for_test(window, cx);
                assert!(d.is_accepted());
            });
        });
        let resp3 = wait_resp(&rx3, vcx);
        assert!(
            matches!(resp3, BridgeResponse::OpenSession(_)),
            "alt on #3 must resolve OpenSession, got {resp3:?}"
        );
        vcx.read(|app| {
            assert!(
                crate::mcp_bridge::has_grant_for_test(
                    crate::mcp_bridge::GrantScope::OpenSession,
                    None,
                    Some(&bm_id),
                    app,
                ),
                "alt must install session grant for bookmark"
            );
        });

        // 3. toggle_observe_pane on a pane with an active grant invalidates without double-borrow.
        let ssh_pane_id = vcx.update(|window, app| {
            let ssh_view =
                app.new(|cx| SshView::new_connecting_files_for_test("web.example", "ops", cx));
            let pid = root.update(app, |r, cx| {
                let pid = PaneId::alloc();
                let sub = cx.subscribe(&ssh_view, |_, _, _, _| {});
                r.push_tab(
                    pid,
                    Pane::Ssh(ssh_view),
                    "web".into(),
                    None,
                    Layers::default(),
                    LogMeta::default(),
                    None,
                    sub,
                    Placement::NewTab,
                    window,
                    cx,
                );
                pid
            });
            crate::mcp_bridge::grant_for_test(
                crate::mcp_bridge::SessionGrantKey::pane(
                    crate::mcp_bridge::GrantScope::SshExec,
                    pid.raw(),
                ),
                "web.example",
                app,
            );
            assert!(crate::mcp_bridge::has_grant_for_test(
                crate::mcp_bridge::GrantScope::SshExec,
                Some(pid.raw()),
                None,
                app
            ));
            root.update(app, |r, cx| {
                r.toggle_observe_pane(pid, window, cx);
            });
            pid
        });
        vcx.run_until_parked();
        vcx.read(|app| {
            assert!(
                !crate::mcp_bridge::has_grant_for_test(
                    crate::mcp_bridge::GrantScope::SshExec,
                    Some(ssh_pane_id.raw()),
                    None,
                    app
                ),
                "enabling Observe must invalidate pane session grant without double-borrow"
            );
        });

        // 4. begin_window_shutdown with active approval #4 + queued #5 drains cleanly without panic.
        let (rx4, rx5) = vcx.update(|_window, app| {
            let r4 = crate::mcp_bridge::enqueue_open_session_approval_for_test(&bm_id, "Demo", app);
            let r5 = crate::mcp_bridge::enqueue_open_session_approval_for_test(&bm_id, "Demo", app);
            (r4, r5)
        });
        vcx.run_until_parked();
        vcx.update(|_window, app| {
            root.update(app, |r, cx| {
                let _ = r.begin_window_shutdown(cx);
                assert!(r.is_closing_window());
                assert!(!r.can_show_mcp_approval());
                assert!(
                    !r.modals
                        .iter()
                        .any(|m| matches!(m.role, ModalRole::McpApproval(_)))
                );
            });
        });
        let resp4 = wait_resp(&rx4, vcx);
        let resp5 = wait_resp(&rx5, vcx);
        assert!(
            matches!(
                resp4,
                BridgeResponse::Error(ref e) if e.code == BridgeErrorCode::UserDeclined
            ),
            "shutdown must fail closed hosted approval #4 with UserDeclined, got {resp4:?}"
        );
        assert!(
            matches!(
                resp5,
                BridgeResponse::Error(ref e) if e.code == BridgeErrorCode::NotConnected
            ),
            "shutdown with no other window must fail closed queued #5 with NotConnected, got {resp5:?}"
        );
        vcx.read(|app| {
            assert_eq!(crate::mcp_bridge::pending_approvals_count_for_test(app), 0);
        });
    }
}

mod menu_and_pane_header_gpui_tests {
    use super::super::super::*;
    use ::gpui::{TestAppContext, VisualTestContext, point, px, size};

    #[gpui::test]
    fn check_active_menu_clears_stale_menus_across_rules(cx: &mut TestAppContext) {
        let (root, vcx): (_, &mut VisualTestContext) = cx.add_window_view(Root::new_ready_for_test);
        vcx.update(|w, _| w.activate_window());
        vcx.simulate_resize(size(px(1000.0), px(650.0)));
        vcx.run_until_parked();

        // 1. PaneInActiveTab (snap menu): stays open while pane is in active tab, closes on tab switch.
        root.update_in(vcx, |r, window, cx| {
            let p1 = r
                .open_notice_tab(NoticeKind::Welcome, window, cx)
                .expect("tab 1");
            let _p2 = r
                .open_notice_tab(NoticeKind::Welcome, window, cx)
                .expect("tab 2");
            let tab1_idx = r.ws.tab_index_of(p1).expect("tab 1 idx");
            r.select(tab1_idx, window, cx);
            r.open_snap_menu(p1, point(px(100.0), px(100.0)), window, cx);
            assert!(r.active_menu.is_some());

            r.check_active_menu(window, cx);
            assert!(
                r.active_menu.is_some(),
                "snap menu stays open while its pane is in the active tab"
            );

            // Switch to another tab: PaneInActiveTab becomes stale.
            let other_idx = if tab1_idx == 0 { 1 } else { 0 };
            r.select(other_idx, window, cx);
            r.check_active_menu(window, cx);
            assert!(
                r.active_menu.is_none(),
                "snap menu must close when active tab changes"
            );
        });
        vcx.run_until_parked();

        // 2. TabPresent (tab menu): closes when its tab closes.
        root.update_in(vcx, |r, window, cx| {
            let tab_idx = r.ws.active;
            let tab_id = r.ws.tabs[tab_idx].id;
            r.open_tab_menu(tab_id, point(px(60.0), px(24.0)), window, cx);
            assert!(r.active_menu.is_some());

            r.check_active_menu(window, cx);
            assert!(r.active_menu.is_some());

            r.close_tab(tab_idx, window, cx);
            r.check_active_menu(window, cx);
            assert!(
                r.active_menu.is_none(),
                "tab menu must close when its target tab closes"
            );
        });
        vcx.run_until_parked();

        // 3. WindowAndOverlays (shell menu): closes when a modal opens.
        root.update_in(vcx, |r, window, cx| {
            r.open_shell_menu(
                gpui::Bounds::default(),
                point(px(40.0), px(30.0)),
                window,
                cx,
            );
            assert!(r.active_menu.is_some());
            r.run_action(Action::ShowAbout, window, cx);
            r.check_active_menu(window, cx);
            assert!(
                r.active_menu.is_none(),
                "shell menu must close when a modal dialog opens"
            );
        });
    }

    #[gpui::test]
    fn floating_pane_shows_cast_badge_when_recording(cx: &mut TestAppContext) {
        let (root, vcx): (_, &mut VisualTestContext) = cx.add_window_view(Root::new_for_test);
        vcx.update(|w, _| w.activate_window());
        vcx.simulate_resize(size(px(1000.0), px(650.0)));
        vcx.run_until_parked();

        let refresh = |vcx: &mut VisualTestContext| {
            vcx.run_until_parked();
            vcx.update(|w, _| w.refresh());
            vcx.run_until_parked();
        };

        // Open a local pane and float it BEFORE recording starts.
        let pane_id = root.update_in(vcx, |r, window, cx| {
            r.new_local_tab(window, cx);
            let (id, _) = r.ws.active_pane().expect("active local pane");
            r.toggle_float_pane(id, window, cx);
            id
        });
        refresh(vcx);

        let float_sel = Box::leak(format!("float-cast-badge-{}", pane_id.raw()).into_boxed_str());
        let tiled_sel = Box::leak(format!("pane-cast-badge-{}", pane_id.raw()).into_boxed_str());

        // Not recording yet: floating pane must NOT render the CAST badge.
        assert!(
            vcx.debug_bounds(float_sel).is_none(),
            "floating pane should not show CAST badge before recording starts"
        );

        // Start asciinema recording: floating pane header MUST render the CAST badge.
        root.update_in(vcx, |r, window, cx| {
            let ps = r.ws.pane(pane_id).expect("floating pane");
            let tv = ps.view.terminal(cx).expect("local terminal view");
            assert!(tv.read(cx).start_asciinema(Some("float-cast-test")));
            assert!(ps.view.is_casting(cx));
            r.apply_sizes(window, cx);
            cx.notify();
        });
        refresh(vcx);

        let float_bounds = vcx
            .debug_bounds(float_sel)
            .expect("floating pane should show CAST badge while recording");
        assert!(
            f32::from(float_bounds.size.width) > 0.0 && f32::from(float_bounds.size.height) > 0.0,
            "floating CAST badge should have non-zero bounds: {float_bounds:?}"
        );

        // Dock back to tiled while still recording: tiled pane header ALSO shows the CAST badge.
        root.update_in(vcx, |r, window, cx| {
            r.toggle_float_pane(pane_id, window, cx);
        });
        refresh(vcx);

        let tiled_bounds = vcx
            .debug_bounds(tiled_sel)
            .expect("tiled pane should show CAST badge while recording");
        assert!(
            f32::from(tiled_bounds.size.width) > 0.0 && f32::from(tiled_bounds.size.height) > 0.0,
            "tiled CAST badge should have non-zero bounds: {tiled_bounds:?}"
        );

        // Stop recording and verify pane_header_flags clears `casting`.
        root.update_in(vcx, |r, window, cx| {
            let ps = r.ws.pane(pane_id).expect("pane");
            let tv = ps.view.terminal(cx).expect("terminal view");
            assert!(tv.read(cx).stop_asciinema().is_some());
            assert!(!ps.view.is_casting(cx));
            assert!(!r.pane_header_flags(pane_id, ps, cx).casting);
            r.apply_sizes(window, cx);
            cx.notify();
        });
    }

    #[gpui::test]
    fn toolbar_editor_expires_menu_and_submenu_replacement_ignores_stale_dismiss(
        cx: &mut TestAppContext,
    ) {
        use crate::ui::menu::{BACK_ID, MenuEvent};

        let (root, vcx): (_, &mut VisualTestContext) = cx.add_window_view(Root::new_ready_for_test);
        vcx.update(|w, _| w.activate_window());
        vcx.simulate_resize(size(px(1000.0), px(650.0)));
        vcx.run_until_parked();

        // (a) Installing toolbar_editor (e.g. when async picker load finishes while a menu is
        // open) expires any open non-toolbar menu via check_active_menu.
        root.update_in(vcx, |r, window, cx| {
            r.open_shell_menu(
                gpui::Bounds::default(),
                point(px(40.0), px(30.0)),
                window,
                cx,
            );
            assert!(r.active_menu.is_some());

            r.install_toolbar_editor(
                nekoterm_store::toolbar::ToolbarConfig::default(),
                Vec::new(),
                Vec::new(),
                window,
                cx,
            );
            assert!(r.toolbar_editor.is_some());
            assert!(r.active_menu.is_some());

            r.check_active_menu(window, cx);
            assert!(
                r.active_menu.is_none(),
                "opening toolbar_editor must expire any open context menu"
            );

            // Close toolbar editor so we can open the app menu below.
            r.toolbar_editor = None;
            r.sync_focus(window, cx);
        });
        vcx.run_until_parked();

        // (b) Submenu replacement (AppMenu::Top -> TextSize -> BACK_ID -> Top)
        // keeps the replacement menu active and ignores a stale Dismissed from the previous menu.
        let top_menu = root.update_in(vcx, |r, window, cx| {
            r.open_app_menu(
                gpui::Bounds::default(),
                point(px(60.0), px(28.0)),
                window,
                cx,
            );
            r.active_menu
                .as_ref()
                .expect("AppMenu::Top opened")
                .menu
                .clone()
        });

        // Choose "Text size..." to replace active_menu with AppMenuPage::TextSize.
        top_menu.update(vcx, |_, cx| {
            cx.emit(MenuEvent::Chosen("app-text-size".into()))
        });
        vcx.run_until_parked();

        let text_size_menu = root.read_with(vcx, |r, _| {
            r.active_menu
                .as_ref()
                .expect("AppMenuPage::TextSize replacement menu must stay active")
                .menu
                .clone()
        });
        assert_ne!(
            text_size_menu.entity_id(),
            top_menu.entity_id(),
            "submenu must be a new ContextMenu entity"
        );

        // A stale Dismissed from the replaced top menu must not clobber the active submenu.
        top_menu.update(vcx, |_, cx| cx.emit(MenuEvent::Dismissed));
        vcx.run_until_parked();
        root.update(vcx, |r, _| {
            assert!(
                r.take_active_menu_if(top_menu.entity_id()).is_none(),
                "stale entity ID must not take replacement submenu"
            );
            assert_eq!(
                r.active_menu.as_ref().map(|m| m.menu.entity_id()),
                Some(text_size_menu.entity_id()),
                "stale Dismissed from previous menu must be ignored"
            );
        });

        // Choose BACK_ID on the submenu to return to AppMenu::Top.
        text_size_menu.update(vcx, |_, cx| cx.emit(MenuEvent::Chosen(BACK_ID.into())));
        vcx.run_until_parked();

        let returned_top_menu = root.read_with(vcx, |r, _| {
            r.active_menu
                .as_ref()
                .expect("BACK_ID must reopen AppMenu::Top")
                .menu
                .clone()
        });
        assert_ne!(
            returned_top_menu.entity_id(),
            text_size_menu.entity_id(),
            "BACK_ID must replace submenu with a fresh Top ContextMenu"
        );

        // A stale Dismissed from the submenu must not clobber the returned Top menu.
        text_size_menu.update(vcx, |_, cx| cx.emit(MenuEvent::Dismissed));
        vcx.run_until_parked();
        root.update(vcx, |r, _| {
            assert!(
                r.take_active_menu_if(text_size_menu.entity_id()).is_none(),
                "stale submenu entity ID must not take returned Top menu"
            );
            assert_eq!(
                r.active_menu.as_ref().map(|m| m.menu.entity_id()),
                Some(returned_top_menu.entity_id()),
                "stale Dismissed from submenu must not clobber returned Top menu"
            );
        });
    }
}

mod undo_close_tab_tests {
    use crate::root::*;
    use crate::session::{EventSource, Session, SessionEvent};
    use gpui::{TestAppContext, VisualTestContext, size};
    use std::sync::mpsc::{Receiver, channel};

    struct NullSession;
    impl Session for NullSession {
        fn write(&self, _data: &[u8]) {}
        fn resize(&self, _cols: u16, _rows: u16) {}
        fn close(&self) {}
    }

    struct NullEvents(Receiver<SessionEvent>);
    impl EventSource for NullEvents {
        fn recv(&mut self) -> Option<SessionEvent> {
            self.0.recv().ok()
        }
    }

    fn push_local_tab(
        r: &mut Root,
        title: &str,
        private: bool,
        at: Placement,
        window: &mut Window,
        cx: &mut Context<Root>,
    ) -> PaneId {
        let (_tx, rx) = channel();
        let term = cx.new(|cx| {
            TerminalView::from_connected_with(
                crate::view::TermSettings::default(),
                Arc::new(Theme::default()),
                title.into(),
                Connected {
                    session: Arc::new(NullSession),
                    events: Box::new(NullEvents(rx)),
                },
                None,
                80,
                24,
                cx,
            )
        });
        let id = PaneId::alloc();
        let sub = cx.subscribe(&term, |_, _, _, _| {});
        r.push_tab(
            id,
            Pane::Local(term),
            title.into(),
            None,
            Layers::default(),
            LogMeta::default(),
            None,
            sub,
            at,
            window,
            cx,
        );
        if private && let Some(ps) = r.ws.pane_mut(id) {
            ps.private = true;
        }
        id
    }

    #[gpui::test]
    fn close_tab_and_close_pane_record_for_undo_reopen_restores_and_empty_toasts(
        cx: &mut TestAppContext,
    ) {
        let (root, vcx): (_, &mut VisualTestContext) = cx.add_window_view(Root::new_for_test);
        vcx.simulate_resize(size(px(1000.0), px(640.0)));
        vcx.run_until_parked();

        vcx.update(|window, cx| {
            root.update(cx, |r, cx| {
                // Anchor tab so closing others never quits the window.
                push_local_tab(r, "anchor", false, Placement::NewTab, window, cx);
                let p1 = push_local_tab(r, "work", false, Placement::NewTab, window, cx);
                let t1 = r.ws.tabs[r.ws.tab_index_of(p1).expect("t1")].id;
                r.set_tab_name(t1, "Build Tab", window, cx);

                // Empty stack -> info toast, no new tab added.
                let tabs_before = r.ws.tabs.len();
                r.reopen_closed_tab(window, cx);
                assert_eq!(r.ws.tabs.len(), tabs_before);
                assert!(
                    r.toasts
                        .read(cx)
                        .items()
                        .iter()
                        .any(|t| t.text.contains("No recently closed tabs to reopen.")),
                    "expected empty-stack toast"
                );

                // Close tab via `close_tab` -> captured on stack, reopened with custom name.
                let idx1 = r.ws.tab_index_by_id(t1).expect("idx1");
                r.close_tab(idx1, window, cx);
                assert_eq!(r.closed_tabs.len(), 1);
                assert_eq!(
                    r.closed_tabs.back().unwrap().name.as_deref(),
                    Some("Build Tab")
                );

                r.reopen_closed_tab(window, cx);
                assert!(r.closed_tabs.is_empty());
                assert!(
                    r.ws.tabs
                        .iter()
                        .any(|t| t.name.as_deref() == Some("Build Tab")),
                    "reopened tab must preserve its custom name"
                );

                // Closing the last pane of a tab via `close_pane` also records on `closed_tabs`.
                let p2 = push_local_tab(r, "last-pane", false, Placement::NewTab, window, cx);
                let t2 = r.ws.tabs[r.ws.tab_index_of(p2).expect("t2")].id;
                r.set_tab_name(t2, "Pane Close Tab", window, cx);
                r.close_pane(p2, window, cx);
                assert_eq!(r.closed_tabs.len(), 1);
                assert_eq!(
                    r.closed_tabs.back().unwrap().name.as_deref(),
                    Some("Pane Close Tab")
                );
                r.reopen_closed_tab(window, cx);
                assert!(
                    r.ws.tabs
                        .iter()
                        .any(|t| t.name.as_deref() == Some("Pane Close Tab")),
                    "tab closed via close_pane must reopen"
                );
            });
        });
    }

    #[gpui::test]
    fn undo_close_tab_never_records_private_tabs_and_scrubs_mixed_tabs(cx: &mut TestAppContext) {
        let (root, vcx): (_, &mut VisualTestContext) = cx.add_window_view(Root::new_for_test);
        vcx.simulate_resize(size(px(1000.0), px(640.0)));
        vcx.run_until_parked();

        vcx.update(|window, cx| {
            root.update(cx, |r, cx| {
                push_local_tab(r, "anchor", false, Placement::NewTab, window, cx);

                // 1. All-private tab must NEVER enter `closed_tabs`.
                let priv_id = push_local_tab(
                    r,
                    "secret@internal.corp",
                    true,
                    Placement::NewTab,
                    window,
                    cx,
                );
                let priv_idx = r.ws.tab_index_of(priv_id).expect("priv tab");
                r.close_tab(priv_idx, window, cx);
                assert!(
                    r.closed_tabs.is_empty(),
                    "all-private tab must never be recorded on undo stack"
                );

                // 2. Mixed tab (private + public split): private pane dropped and private title
                //    scrubbed, public pane kept.
                let priv2 = push_local_tab(
                    r,
                    "secret@internal.corp",
                    true,
                    Placement::NewTab,
                    window,
                    cx,
                );
                push_local_tab(
                    r,
                    "public-shell",
                    false,
                    Placement::Split {
                        target: priv2,
                        axis: Axis::Horizontal,
                    },
                    window,
                    cx,
                );
                let mix_idx = r.ws.tab_index_of(priv2).expect("mix tab");
                r.close_tab(mix_idx, window, cx);
                assert_eq!(r.closed_tabs.len(), 1);
                let saved = r.closed_tabs.back().expect("mixed tab saved");
                assert!(
                    !saved.title.contains("secret@internal.corp"),
                    "private tab title must be scrubbed: {:?}",
                    saved.title
                );
                assert!(
                    matches!(saved.tree, crate::session_restore::RestoredNode::Leaf(_)),
                    "only the single non-private leaf should remain"
                );

                // 3. Stack is strictly bounded at MAX_CLOSED_TABS (LIFO).
                r.closed_tabs.clear();
                for i in 0..(MAX_CLOSED_TABS + 5) {
                    let p = push_local_tab(
                        r,
                        &format!("tab-{i}"),
                        false,
                        Placement::NewTab,
                        window,
                        cx,
                    );
                    let tid = r.ws.tabs[r.ws.tab_index_of(p).expect("t")].id;
                    r.set_tab_name(tid, &format!("N{i}"), window, cx);
                    let idx = r.ws.tab_index_by_id(tid).expect("idx");
                    r.close_tab(idx, window, cx);
                }
                assert_eq!(r.closed_tabs.len(), MAX_CLOSED_TABS);
                assert_eq!(
                    r.closed_tabs.back().unwrap().name.as_deref(),
                    Some(format!("N{}", MAX_CLOSED_TABS + 4).as_str())
                );
                assert_eq!(r.closed_tabs.front().unwrap().name.as_deref(), Some("N5"));
            });
        });
    }

    #[gpui::test]
    fn close_replaced_placeholder_does_not_record_on_undo_stack_and_reopen_skips_unlaunchable(
        cx: &mut TestAppContext,
    ) {
        let (root, vcx): (_, &mut VisualTestContext) = cx.add_window_view(Root::new_for_test);
        vcx.simulate_resize(size(px(1000.0), px(640.0)));
        vcx.run_until_parked();

        vcx.update(|window, cx| {
            root.update(cx, |r, cx| {
                let anchor = push_local_tab(r, "anchor", false, Placement::NewTab, window, cx);

                // Push a Reconnect placeholder tab and close it via `close_replaced`: must NOT
                // pollute `closed_tabs`.
                let placeholder_id = PaneId::alloc();
                let rec = crate::update::restore::TabRecord {
                    kind: crate::update::restore::TabKind::Local,
                    title: "Old Placeholder".into(),
                    name: Some("Placeholder".into()),
                };
                let state = r.build_notice_entry(
                    placeholder_id,
                    NoticeKind::SessionReconnect {
                        record: rec,
                        error: None,
                    },
                    window,
                    cx,
                );
                assert!(r.push_state_tab(placeholder_id, state, Placement::NewTab, window, cx));
                r.close_replaced(&Dest::Replace(placeholder_id), Some(anchor), window, cx);
                assert!(
                    r.closed_tabs.is_empty(),
                    "close_replaced must not push a replaced placeholder onto closed_tabs"
                );

                // Push a valid tab, then an unlaunchable Unknown tab on top: `reopen_closed_tab`
                // must skip the unlaunchable entry and reopen the valid one underneath.
                let valid_p = push_local_tab(r, "valid", false, Placement::NewTab, window, cx);
                let valid_t = r.ws.tabs[r.ws.tab_index_of(valid_p).expect("t")].id;
                r.set_tab_name(valid_t, "Good Tab", window, cx);
                let valid_idx = r.ws.tab_index_by_id(valid_t).expect("idx");
                r.close_tab(valid_idx, window, cx);
                r.closed_tabs
                    .push_back(crate::session_restore::RestoredTab {
                        title: "Unlaunchable".into(),
                        name: None,
                        tree: crate::session_restore::RestoredNode::Split {
                            axis: nekoterm_store::layouts::LayoutAxis::Horizontal,
                            children: Vec::new(),
                        },
                        docked_names: Vec::new(),
                        pinned: false,
                        group: None,
                    });
                r.reopen_closed_tab(window, cx);
                assert!(r.closed_tabs.is_empty());
                assert!(
                    r.ws.tabs
                        .iter()
                        .any(|t| t.name.as_deref() == Some("Good Tab")),
                    "reopen_closed_tab must skip unlaunchable entries and reopen the next valid tab"
                );

                // If only unlaunchable entries exist, draining them shows the info toast.
                r.closed_tabs
                    .push_back(crate::session_restore::RestoredTab {
                        title: "Unlaunchable Only".into(),
                        name: None,
                        tree: crate::session_restore::RestoredNode::Split {
                            axis: nekoterm_store::layouts::LayoutAxis::Horizontal,
                            children: Vec::new(),
                        },
                        docked_names: Vec::new(),
                        pinned: false,
                        group: None,
                    });
                r.reopen_closed_tab(window, cx);
                assert!(r.closed_tabs.is_empty());
                assert!(
                    r.toasts
                        .read(cx)
                        .items()
                        .iter()
                        .any(|t| t.text.contains("No recently closed tabs to reopen.")),
                    "expected info toast when stack drains without launching a tab"
                );
            });
        });
    }

    #[gpui::test]
    fn pane_swap_rotate_and_equalize_actions_work_end_to_end(cx: &mut TestAppContext) {
        let (root, vcx): (_, &mut VisualTestContext) = cx.add_window_view(Root::new_for_test);
        vcx.simulate_resize(size(px(1000.0), px(640.0)));
        vcx.run_until_parked();

        vcx.update(|window, cx| {
            root.update(cx, |r, cx| {
                let p1 = push_local_tab(r, "p1", false, Placement::NewTab, window, cx);
                let p2 = push_local_tab(
                    r,
                    "p2",
                    false,
                    Placement::Split {
                        target: p1,
                        axis: Axis::Horizontal,
                    },
                    window,
                    cx,
                );
                let tab = r.ws.active;
                assert_eq!(r.ws.tabs[tab].tiled_leaves(), vec![p1, p2]);
                assert!(matches!(
                    r.ws.tabs[tab].layout,
                    Some(panes::Layout::Split {
                        axis: Axis::Horizontal,
                        ..
                    })
                ));

                // Swap active pane with next swaps p1 and p2 positions in layout order.
                r.run_action(Action::SwapPaneNext, window, cx);
                assert_eq!(r.ws.tabs[tab].tiled_leaves(), vec![p2, p1]);

                // Swap back with prev restores original order.
                r.run_action(Action::SwapPanePrev, window, cx);
                assert_eq!(r.ws.tabs[tab].tiled_leaves(), vec![p1, p2]);

                // Rotate split flips Horizontal -> Vertical.
                r.run_action(Action::RotateSplit, window, cx);
                assert!(matches!(
                    r.ws.tabs[tab].layout,
                    Some(panes::Layout::Split {
                        axis: Axis::Vertical,
                        ..
                    })
                ));

                // Distort ratio then Equalize splits resets ratios to 0.5 / 0.5.
                if let Some(panes::Layout::Split { children, .. }) = r.ws.tabs[tab].layout.as_mut()
                {
                    children[0].1 = 0.75;
                    children[1].1 = 0.25;
                }
                r.run_action(Action::EqualizeSplits, window, cx);
                if let Some(panes::Layout::Split { children, .. }) = &r.ws.tabs[tab].layout {
                    assert!((children[0].1 - 0.5).abs() < 1e-4);
                    assert!((children[1].1 - 0.5).abs() < 1e-4);
                } else {
                    panic!("expected split layout");
                }
            });
        });
    }

    #[gpui::test]
    fn pinned_tab_close_protection_and_groups_and_vertical_tabs(cx: &mut TestAppContext) {
        let (root, vcx): (_, &mut VisualTestContext) = cx.add_window_view(Root::new_for_test);
        vcx.simulate_resize(size(px(1000.0), px(640.0)));
        vcx.run_until_parked();

        vcx.update(|window, cx| {
            root.update(cx, |r, cx| {
                // Turn confirm_on_close OFF to prove pinned tabs STILL prompt on close.
                let mut s = (*r.settings).clone();
                s.confirm_on_close = false;
                r.set_settings(Arc::new(s));

                let p1 = push_local_tab(r, "t1", false, Placement::NewTab, window, cx);
                let p2 = push_local_tab(r, "t2", false, Placement::NewTab, window, cx);
                let t1 = r.ws.tabs[r.ws.tab_index_of(p1).expect("t1")].id;
                let t2 = r.ws.tabs[r.ws.tab_index_of(p2).expect("t2")].id;

                // Pin t2 -> moves to index 0 (pinned partition).
                r.select(r.ws.tab_index_by_id(t2).expect("idx"), window, cx);
                r.run_action(Action::TogglePinTab, window, cx);
                assert_eq!(r.ws.tabs[0].id, t2);
                assert!(r.ws.tabs[0].pinned);

                // Requesting close on pinned tab opens confirmation modal even with idle shell + confirm_on_close=false.
                let before_tabs = r.ws.tabs.len();
                r.request_close_tab(0, window, cx);
                assert_eq!(
                    r.ws.tabs.len(),
                    before_tabs,
                    "pinned tab must not close silently"
                );
                assert!(
                    !r.modals.is_empty(),
                    "pinned tab close must open confirm dialog"
                );
                let modal_id = r.modals.last().expect("pinned confirm modal").id;
                r.close_modal_by_id(modal_id, window, cx);

                // Tab group creation, assignment, collapse, and tab_specs propagation.
                let gid = r.ws.create_tab_group("Ops".into(), 2);
                r.assign_tab_to_group(t1, Some(gid), cx);
                let specs = r.tab_specs(cx);
                let t1_spec = specs.iter().find(|s| s.id == t1).expect("t1 spec");
                assert_eq!(t1_spec.group.as_ref().map(|g| g.name.as_str()), Some("Ops"));
                assert_eq!(t1_spec.group.as_ref().map(|g| g.count), Some(1));
                r.toggle_tab_group_collapsed(gid, cx);
                assert!(r.ws.tab_group(gid).unwrap().collapsed);

                // Toggle vertical tabs: Top -> Left -> Top, clearing measured cache.
                assert_eq!(
                    crate::ui::tabs::TabBarPosition::chosen(&r.settings),
                    crate::ui::tabs::TabBarPosition::Top
                );
                r.run_action(Action::ToggleVerticalTabs, window, cx);
                assert_eq!(
                    crate::ui::tabs::TabBarPosition::chosen(&r.settings),
                    crate::ui::tabs::TabBarPosition::Left
                );
                assert!(r.measured.get().is_none());
                r.run_action(Action::ToggleVerticalTabs, window, cx);
                assert_eq!(
                    crate::ui::tabs::TabBarPosition::chosen(&r.settings),
                    crate::ui::tabs::TabBarPosition::Top
                );

                // SearchAllTabs opens modal dialog.
                r.run_action(Action::SearchAllTabs, window, cx);
                assert!(!r.modals.is_empty(), "SearchAllTabs must open dialog");
                let modal_id = r.modals.last().expect("pinned confirm modal").id;
                r.close_modal_by_id(modal_id, window, cx);
            });
        });
    }

    #[gpui::test]
    fn vertical_tab_bar_offsets_sidebar_fitting_splitter_drag_and_tile_rect(
        cx: &mut TestAppContext,
    ) {
        use crate::ui::tabs::{TAB_BAR_POSITION_KEY, VERTICAL_TAB_BAR_WIDTH};
        let (root, vcx): (_, &mut VisualTestContext) = cx.add_window_view(Root::new_for_test);
        vcx.simulate_resize(size(px(1000.0), px(640.0)));
        vcx.run_until_parked();

        vcx.update(|window, cx| {
            root.update(cx, |r, cx| {
                r.set_sidebar_visible(true, window, cx);
                let top_rect = r.tile_rect(window);
                let (top_l, _) = r.drawn_side_widths(window);
                assert!(top_l > 0.0);

                // Switch to Left vertical tab bar: tile_rect shifts right by VERTICAL_TAB_BAR_WIDTH
                // and shrinks by VERTICAL_TAB_BAR_WIDTH; set_side_width accounts for left inset.
                let mut s = (*r.settings).clone();
                s.extra
                    .insert(TAB_BAR_POSITION_KEY.into(), serde_json::json!("left"));
                r.set_settings(Arc::new(s));
                let left_rect = r.tile_rect(window);
                assert!(
                    (left_rect.x - (top_rect.x + VERTICAL_TAB_BAR_WIDTH)).abs() < 1.0,
                    "left_rect.x={} top_rect.x={}",
                    left_rect.x,
                    top_rect.x
                );
                assert!(
                    (left_rect.w - (top_rect.w - VERTICAL_TAB_BAR_WIDTH)).abs() < 1.0,
                    "left_rect.w={} top_rect.w={}",
                    left_rect.w,
                    top_rect.w
                );

                // Dragging the left sidebar splitter to x = rail_left + VERTICAL_TAB_BAR_WIDTH + 260
                // must yield sidebar_width ≈ 260 (not 460).
                let rail_l = r.rail_insets().left;
                r.set_side_width(
                    crate::left_panel::Side::Left,
                    rail_l + VERTICAL_TAB_BAR_WIDTH + 260.0,
                    window,
                    cx,
                );
                assert!(
                    (r.sidebar_width - 260.0).abs() < 5.0,
                    "sidebar_width={}",
                    r.sidebar_width
                );

                // Switch to Right vertical tab bar: tile_rect keeps x == top_rect.x and shrinks width.
                let mut s = (*r.settings).clone();
                s.extra
                    .insert(TAB_BAR_POSITION_KEY.into(), serde_json::json!("right"));
                r.set_settings(Arc::new(s));
                let right_rect = r.tile_rect(window);
                assert!((right_rect.x - top_rect.x).abs() < 1.0);
                assert!(right_rect.w >= 1.0);
                assert!(right_rect.w < top_rect.w);

                // Narrow window clamp: tile_rect width stays >= 1.0 and drawn_side_widths shrinks
                // to account for the vertical tab bar.
                r.sidebar_width = 500.0;
                let (drawn_l, _) = r.drawn_side_widths(window);
                assert!(
                    drawn_l + VERTICAL_TAB_BAR_WIDTH <= 1000.0,
                    "sidebar + vertical tab bar must fit viewport"
                );
            });
        });
    }

    #[gpui::test]
    fn restore_window_tabs_selects_saved_active_tab_even_when_pinned_reorders(
        cx: &mut TestAppContext,
    ) {
        use crate::session_restore::{RestoredNode, RestoredPaneKind, RestoredTab, SessionWindow};
        let (root, vcx): (_, &mut VisualTestContext) = cx.add_window_view(Root::new_for_test);
        vcx.simulate_resize(size(px(1000.0), px(640.0)));
        vcx.run_until_parked();

        vcx.update(|window, cx| {
            root.update(cx, |r, cx| {
                // Saved window where tab 0 is unpinned ("First"), tab 1 is unpinned ("ActiveTarget"),
                // and tab 2 is pinned ("PinnedLast") -> pinning moves tab 2 to index 0, shifting
                // "ActiveTarget" to index 2! `restore_window_tabs` must still select "ActiveTarget".
                let saved = SessionWindow {
                    active: 1,
                    bounds: None,
                    tabs: vec![
                        RestoredTab {
                            title: "First".into(),
                            name: Some("First".into()),
                            tree: RestoredNode::Leaf(RestoredPaneKind::Local { cwd: None }),
                            docked_names: Vec::new(),
                            pinned: false,
                            group: None,
                        },
                        RestoredTab {
                            title: "ActiveTarget".into(),
                            name: Some("ActiveTarget".into()),
                            tree: RestoredNode::Leaf(RestoredPaneKind::Local { cwd: None }),
                            docked_names: Vec::new(),
                            pinned: false,
                            group: None,
                        },
                        RestoredTab {
                            title: "PinnedLast".into(),
                            name: Some("PinnedLast".into()),
                            tree: RestoredNode::Leaf(RestoredPaneKind::Local { cwd: None }),
                            docked_names: Vec::new(),
                            pinned: true,
                            group: None,
                        },
                    ],
                };
                r.restore_window_tabs(saved, window, cx);
                assert_eq!(
                    r.ws.tabs[0].name.as_deref(),
                    Some("PinnedLast"),
                    "pinned tab moved to index 0"
                );
                assert_eq!(
                    r.ws.tabs[r.ws.active].name.as_deref(),
                    Some("ActiveTarget"),
                    "saved.active tab must remain active after pinned reordering"
                );
            });
        });
    }

    #[gpui::test]
    fn chrome_scale_scales_rem_and_chrome_heights_without_changing_terminal_font_size(
        cx: &mut TestAppContext,
    ) {
        let (root, vcx): (_, &mut VisualTestContext) = cx.add_window_view(Root::new_for_test);
        vcx.simulate_resize(size(px(1000.0), px(640.0)));
        vcx.run_until_parked();

        // At default chrome_scale == 1.0, measurements are bit-for-bit identical to base constants.
        let (base_rem, base_tab_h, base_sb_h, base_tile_y, base_term_font) =
            vcx.update(|window, cx| {
                let mut s = (*root.read(cx).settings).clone();
                crate::status_bar::set_enabled(&mut s, true);
                let themes = root.read(cx).themes.clone();
                let profiles = root.read(cx).profiles.clone();
                root.update(cx, |r, cx| {
                    r.new_local_tab(window, cx);
                    r.apply_settings(Arc::new(s), themes, profiles, None, window, cx);
                    let font =
                        r.ws.active_pane()
                            .and_then(|(_, ps)| ps.view.terminal(cx))
                            .map(|tv| tv.read(cx).effective_font_size())
                            .expect("active local terminal");
                    (
                        window.rem_size(),
                        r.tab_bar_height(),
                        r.status_bar_height(),
                        r.tile_rect(window).y,
                        font,
                    )
                })
            });
        assert_eq!(base_rem, px(crate::ui::scale::BASE_REM));
        assert_eq!(base_tab_h, crate::ui::tabs::TAB_BAR_HEIGHT);
        assert_eq!(base_sb_h, crate::status_bar::HEIGHT);

        // Increase chrome_scale to 1.25: rem size and chrome heights scale, terminal font stays identical.
        let (scaled_rem, scaled_tab_h, scaled_sb_h, scaled_tile_y, scaled_term_font) =
            vcx.update(|window, cx| {
                let mut s = (*root.read(cx).settings).clone();
                crate::status_bar::set_enabled(&mut s, true);
                crate::ui::scale::set_chrome_scale(&mut s, 1.25);
                let themes = root.read(cx).themes.clone();
                let profiles = root.read(cx).profiles.clone();
                root.update(cx, |r, cx| {
                    r.apply_settings(Arc::new(s), themes, profiles, None, window, cx);
                    let font =
                        r.ws.active_pane()
                            .and_then(|(_, ps)| ps.view.terminal(cx))
                            .map(|tv| tv.read(cx).effective_font_size())
                            .expect("active local terminal");
                    (
                        window.rem_size(),
                        r.tab_bar_height(),
                        r.status_bar_height(),
                        r.tile_rect(window).y,
                        font,
                    )
                })
            });
        assert_eq!(scaled_rem, px(crate::ui::scale::BASE_REM * 1.25));
        assert_eq!(scaled_tab_h, 38.0);
        assert_eq!(scaled_sb_h, 28.0);
        assert!(scaled_tile_y > base_tile_y);
        assert_eq!(
            scaled_term_font, base_term_font,
            "terminal grid font size must remain 100% independent of ui.chrome_scale"
        );
        vcx.run_until_parked();
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();
        let sb_bounds = vcx
            .debug_bounds("status-bar")
            .expect("scaled status bar laid out");
        assert_eq!(
            f32::from(sb_bounds.size.height),
            28.0,
            "cached status-bar wrapper must scale with ui.chrome_scale instead of clipping at 22px"
        );
    }

    #[gpui::test]
    fn status_bar_clock_timer_runs_only_when_visible_and_enabled(cx: &mut TestAppContext) {
        let (root, vcx): (_, &mut VisualTestContext) = cx.add_window_view(Root::new_for_test);
        vcx.simulate_resize(size(px(1000.0), px(640.0)));
        vcx.run_until_parked();

        // Default: status bar off & clock off -> zero clock timer.
        root.read_with(vcx, |r, _| {
            assert!(r.status_bar_clock_task.is_none());
        });

        // Turn on status bar only (clock stays off by default) -> still zero clock timer.
        vcx.update(|window, cx| {
            let mut s = (*root.read(cx).settings).clone();
            crate::status_bar::set_enabled(&mut s, true);
            let themes = root.read(cx).themes.clone();
            let profiles = root.read(cx).profiles.clone();
            root.update(cx, |r, cx| {
                r.apply_settings(Arc::new(s), themes, profiles, None, window, cx);
                assert!(r.status_bar_clock_task.is_none());
                let m = r.status_bar_model(cx).expect("status bar model");
                assert_eq!(m.clock, None);
            });
        });

        // Turn on clock segment -> timer starts and clock renders HH:MM.
        vcx.update(|window, cx| {
            let mut s = (*root.read(cx).settings).clone();
            crate::status_bar::set_enabled(&mut s, true);
            s.extra
                .insert(crate::status_bar::CLOCK_KEY.to_string(), true.into());
            let themes = root.read(cx).themes.clone();
            let profiles = root.read(cx).profiles.clone();
            root.update(cx, |r, cx| {
                r.apply_settings(Arc::new(s), themes, profiles, None, window, cx);
                assert!(r.status_bar_clock_task.is_some());
                let m = r.status_bar_model(cx).expect("status bar model");
                let clk = m.clock.expect("clock shown");
                assert_eq!(clk.len(), 5, "expected HH:MM, got {clk:?}");
                assert_eq!(&clk[2..3], ":");
            });
        });

        // Hiding status bar immediately cancels the clock timer.
        vcx.update(|window, cx| {
            let mut s = (*root.read(cx).settings).clone();
            crate::status_bar::set_enabled(&mut s, false);
            s.extra
                .insert(crate::status_bar::CLOCK_KEY.to_string(), true.into());
            let themes = root.read(cx).themes.clone();
            let profiles = root.read(cx).profiles.clone();
            root.update(cx, |r, cx| {
                r.apply_settings(Arc::new(s), themes, profiles, None, window, cx);
                assert!(
                    r.status_bar_clock_task.is_none(),
                    "clock timer must stop immediately when status bar is hidden"
                );
            });
        });
    }

    #[gpui::test]
    fn palette_mru_excludes_private_tabs_and_opens_settings_closing_palette(
        cx: &mut TestAppContext,
    ) {
        let (root, vcx): (_, &mut VisualTestContext) = cx.add_window_view(Root::new_for_test);
        vcx.simulate_resize(size(px(1000.0), px(640.0)));
        vcx.run_until_parked();

        // Mark active pane Private -> palette execution must NOT record into palette_mru.
        vcx.update(|window, cx| {
            root.update(cx, |r, cx| {
                r.new_local_tab(window, cx);
                let active_id = r.ws.active_pane_id().expect("active pane");
                r.ws.pane_mut(active_id).expect("pane").private = true;
                r.open_palette(window, cx);
                let pal = r.palette_view.as_ref().expect("palette open").0.clone();
                pal.update(cx, |p, cx| {
                    p.run_entry_for_test(
                        crate::palette_view::Entry::Settings(crate::palette_view::SettingsEntry {
                            section: crate::app::SettingsSection::Background,
                            title: "Background",
                        }),
                        cx,
                    );
                });
            });
        });
        vcx.run_until_parked();
        root.read_with(vcx, |r, _| {
            assert!(
                r.palette_view.is_none(),
                "palette must close when dispatching AppRequest::Open(_)"
            );
            assert!(
                r.palette_mru.is_empty(),
                "palette executions from a Private tab must never be recorded in MRU"
            );
        });

        // Clear modals, mark pane non-private -> MRU records Settings: Background.
        vcx.update(|window, cx| {
            root.update(cx, |r, cx| {
                r.modals.clear();
                let active_id = r.ws.active_pane_id().expect("active pane");
                r.ws.pane_mut(active_id).expect("pane").private = false;
                r.open_palette(window, cx);
                let pal = r.palette_view.as_ref().expect("palette open").0.clone();
                pal.update(cx, |p, cx| {
                    p.run_entry_for_test(
                        crate::palette_view::Entry::Settings(crate::palette_view::SettingsEntry {
                            section: crate::app::SettingsSection::Background,
                            title: "Background",
                        }),
                        cx,
                    );
                });
            });
        });
        vcx.run_until_parked();
        root.read_with(vcx, |r, _| {
            assert!(r.palette_view.is_none());
            assert_eq!(r.palette_mru.rank("settings:Background"), Some(0));
        });

        // Disabling history_enabled clears recent:* MRU entries while keeping non-recent MRU entries.
        vcx.update(|window, cx| {
            let mut s = (*root.read(cx).settings).clone();
            s.history_enabled = false;
            let themes = root.read(cx).themes.clone();
            let profiles = root.read(cx).profiles.clone();
            root.update(cx, |r, cx| {
                r.palette_mru.record("recent:ops@staging.example".into());
                assert_eq!(r.palette_mru.rank("recent:ops@staging.example"), Some(0));
                r.apply_settings(Arc::new(s), themes, profiles, None, window, cx);
                assert_eq!(r.palette_mru.rank("recent:ops@staging.example"), None);
                assert_eq!(r.palette_mru.rank("settings:Background"), Some(0));
            });
        });
    }

    #[gpui::test]
    fn cast_replay_tab_opens_headless_and_is_skipped_in_session_restore(cx: &mut TestAppContext) {
        let (root, vcx): (_, &mut VisualTestContext) = cx.add_window_view(Root::new_for_test);
        vcx.simulate_resize(size(px(1000.0), px(640.0)));
        vcx.run_until_parked();

        let raw = "{\"version\":2,\"width\":80,\"height\":24,\"title\":\"incident-replay\"}\n\
                   [0.0,\"o\",\"hello replay\\r\\n\"]\n\
                   [1.0,\"o\",\"bye\\r\\n\"]\n";
        let rec = Arc::new(
            nekoterm_core::terminal::asciinema::parse_cast_reader(raw.as_bytes())
                .expect("valid cast"),
        );

        let pane_id = vcx.update(|window, cx| {
            root.update(cx, |r, cx| {
                r.open_cast_recording(rec, "fallback.cast".into(), window, cx)
                    .expect("replay tab opened")
            })
        });
        vcx.run_until_parked();
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();

        root.read_with(vcx, |r, cx| {
            let ps = r.ws.pane(pane_id).expect("replay pane exists");
            assert_eq!(ps.view.protocol_label(cx), "Replay");
            assert!(!ps.view.needs_close_question(cx));
            assert!(!ps.view.is_live(cx));
            assert!(!ps.view.at_terminal(cx));
            assert_eq!(ps.title, "incident-replay");
            // Session restore skips CastReplay tabs just like WhatsNew.
            let tab = r.ws.tabs.get(r.ws.active).expect("active replay tab");
            let captured = crate::session_restore::capture_tab(
                tab.layout.as_ref().expect("layout"),
                &tab.title,
                tab.name.as_deref(),
                &[],
                &|pid| {
                    r.ws.pane(pid)
                        .map(|p| r.pane_session_source(pid, p, cx))
                        .unwrap_or(crate::session_restore::SessionLeafSource::WhatsNew)
                },
            );
            assert!(
                captured.is_none(),
                "CastReplay tab must never be persisted into session_restore"
            );
        });
    }
}
