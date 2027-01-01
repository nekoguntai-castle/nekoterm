//! Tests of the Settings dialog's reactions that need a window (Linux and macOS only, like the
//! layout sweep: gpui's test support is not built on Windows).

use super::*;
use crate::ui::modal::backdrop;
use gpui::{TestAppContext, VisualTestContext, size};

struct Host {
    dialog: Entity<SettingsDialog>,
}

impl Render for Host {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .relative()
            .child(backdrop(self.dialog.clone(), 0))
    }
}

fn open(
    cx: &mut TestAppContext,
    section: SettingsSection,
) -> (Entity<SettingsDialog>, &mut VisualTestContext) {
    let (host, cx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
        let dialog = cx.new(|cx| SettingsDialog::new(section, window, cx));
        Host { dialog }
    });
    cx.simulate_resize(size(px(1000.0), px(640.0)));
    cx.run_until_parked();
    let dialog = host.read_with(cx, |h, _| h.dialog.clone());
    (dialog, cx)
}

fn redraw(cx: &mut VisualTestContext) {
    cx.run_until_parked();
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
}

/// Services over an in-memory store, as the app has: the open dialog reads the stored settings
/// when they change, so a test that changes settings writes the store first.
fn with_services(cx: &mut TestAppContext) {
    cx.update(|app| {
        app.set_global(crate::app::Services::new(
            nekoterm_store::Store::open_in_memory().unwrap(),
        ));
    });
}

/// Change the settings the way the app does: written to the store, then published.
fn publish_settings(cx: &mut VisualTestContext, updated: nekoterm_store::AppSettings) {
    cx.update(|_, app| {
        let svc = crate::app::services(app).expect("services");
        let stored = updated.clone();
        svc.store()
            .update_settings(move |s| *s = stored.clone())
            .unwrap();
        app.set_global(crate::app::SettingsGlobal(std::sync::Arc::new(updated)));
    });
}

#[gpui::test]
fn a_preview_the_root_drops_takes_the_chosen_theme_with_it(cx: &mut TestAppContext) {
    let (dialog, cx) = open(cx, SettingsSection::Appearance);
    dialog.update(cx, |d, cx| {
        d.preview_theme("builtin:neko-light".into(), cx);
        assert!(d.pick.pending(&d.s.theme_id), "a theme is chosen");
    });
    // The root switched tabs and dropped its preview.
    cx.update(|_, app| app.set_global(crate::app::PreviewDropped));
    redraw(cx);
    dialog.read_with(cx, |d, _| {
        assert!(!d.pick.pending(&d.s.theme_id), "the choice went with it");
    });
}

#[gpui::test]
fn a_search_hit_on_the_window_effect_shows_its_row_until_the_page_is_left(cx: &mut TestAppContext) {
    let (dialog, cx) = open(cx, SettingsSection::Window);
    let row = format!("setting-row:{}", crate::bg_effect::EFFECT_KEY);
    let row: &'static str = Box::leak(row.into_boxed_str());
    dialog.update(cx, |d, cx| {
        d.show_row(
            SettingsSection::Background,
            crate::bg_effect::EFFECT_KEY,
            cx,
        )
    });
    redraw(cx);
    // The page scrolls to the row; walk down until it is drawn.
    let mut seen = cx.debug_bounds(row).is_some();
    for step in 1..40 {
        if seen {
            break;
        }
        dialog.update(cx, |d, _| {
            d.scroll
                .set_offset(gpui::point(px(0.0), px(-60.0 * step as f32)))
        });
        redraw(cx);
        seen = cx.debug_bounds(row).is_some();
    }
    assert!(seen, "the window effect row was drawn for the hit");
    dialog.update(cx, |d, cx| d.switch_section(SettingsSection::Logging, cx));
    dialog.read_with(cx, |d, _| {
        assert_eq!(d.bg.wanted, crate::bg_effect::Wanted::default());
    });
}

#[gpui::test]
fn a_reset_of_a_look_value_ends_what_a_search_hit_asked_to_see(cx: &mut TestAppContext) {
    let (dialog, cx) = open(cx, SettingsSection::Background);
    dialog.update(cx, |d, cx| {
        d.bg.wanted = crate::bg_effect::Wanted {
            picture: true,
            effect: true,
            tint: true,
        };
        d.bg.tint_open = true;
        d.sync_widgets(&[crate::bg_effect::OPACITY_KEY], cx);
        assert_eq!(d.bg.wanted, crate::bg_effect::Wanted::default());
        assert!(!d.bg.tint_open, "a reset closes the tint picker");
        d.bg.tint_open = true;
        d.sync_widgets(&[crate::bg_effect::TINT_KEY], cx);
        assert!(!d.bg.tint_open, "so does a reset of the tint itself");
    });
}

#[gpui::test]
fn the_tint_picker_closes_when_the_page_is_left_or_the_row_hides(cx: &mut TestAppContext) {
    let (dialog, cx) = open(cx, SettingsSection::Background);
    dialog.update(cx, |d, cx| {
        d.bg.tint_open = true;
        d.bg.tint_drag
            .set(Some(crate::ui::color_picker::Part::Square));
        d.switch_section(SettingsSection::Logging, cx);
        assert!(!d.bg.tint_open);
        assert_eq!(d.bg.tint_drag.get(), None);
        d.switch_section(SettingsSection::Background, cx);
        // Solid look: the row is not drawn, and an open picker is closed when drawing.
        d.bg.tint_open = true;
    });
    redraw(cx);
    dialog.read_with(cx, |d, _| assert!(!d.bg.tint_open));
}

#[gpui::test]
fn a_reset_to_the_saved_theme_previews_nothing(cx: &mut TestAppContext) {
    let (dialog, cx) = open(cx, SettingsSection::Appearance);
    dialog.update(cx, |d, cx| {
        d.preview_theme("builtin:neko-light".into(), cx);
        d.sync_widgets(&["theme_id"], cx);
        assert!(!d.pick.pending(&d.s.theme_id));
        assert_eq!(d.pick.preview(&d.s.theme_id), None);
    });
}

#[gpui::test]
fn sync_resync_updates_both_sync_path_and_sync_auto_check(cx: &mut TestAppContext) {
    with_services(cx);
    let (dialog, cx) = open(cx, SettingsSection::Updates);
    let mut updated = nekoterm_store::AppSettings::default();
    updated.extra.insert(
        crate::sync_ui::SYNC_PATH_KEY.to_string(),
        serde_json::json!("/tmp/remote.nekosync"),
    );
    updated.extra.insert(
        crate::sync_ui::SYNC_AUTO_CHECK_KEY.to_string(),
        serde_json::json!(true),
    );
    updated.extra.insert(
        crate::sync_ui::SYNC_AUTO_SYNC_KEY.to_string(),
        serde_json::json!(true),
    );
    publish_settings(cx, updated);
    redraw(cx);
    dialog.read_with(cx, |d, app| {
        assert_eq!(crate::sync_ui::sync_path_of(&d.s), "/tmp/remote.nekosync");
        assert!(crate::sync_ui::sync_auto_check_of(&d.s));
        assert!(crate::sync_ui::sync_auto_sync_of(&d.s));
        assert_eq!(d.sync_path.read(app).text(), "/tmp/remote.nekosync");
    });
}

#[gpui::test]
fn rebinding_send_text_in_settings_does_not_auto_trust(cx: &mut TestAppContext) {
    cx.update(|app| {
        app.set_global(crate::app::Services::new(
            nekoterm_store::Store::open_in_memory().unwrap(),
        ));
    });
    let (dialog, cx) = open(cx, SettingsSection::Keybindings);
    dialog.read_with(cx, |d, app| {
        let act = Action::SendText {
            text: "rm -rf /tmp/test".into(),
            enter: true,
        };
        assert_eq!(
            d.fingerprint_of(&act, app),
            None,
            "SendText bindings must require first-run full-text review"
        );
    });
}

#[gpui::test]
fn resetting_toolbar_setting_prunes_stale_binding_trust_records(cx: &mut TestAppContext) {
    let (dialog, cx) = open(cx, SettingsSection::Window);
    dialog.update(cx, |d, cx| {
        let mut cfg = nekoterm_store::toolbar::ToolbarConfig {
            position: nekoterm_store::toolbar::ToolbarPosition::Top,
            ..Default::default()
        };
        let act = Action::SendText {
            text: "echo hi".into(),
            enter: true,
        };
        cfg.add_item(
            nekoterm_store::toolbar::ToolbarItem {
                id: "st".into(),
                kind: nekoterm_store::toolbar::ToolbarItemKind::Button {
                    action: act.text(),
                    icon: None,
                    label: Some("Hi".into()),
                    tooltip: None,
                },
            },
            None,
        );
        nekoterm_store::toolbar::save_to_settings(&mut d.s, &cfg);
        let key = crate::binding_trust::TrustKey::ephemeral();
        let fp = key.send_text_fingerprint("echo hi", true);
        let rec = crate::binding_trust::toolbar_record(&act, &fp);
        crate::binding_trust::apply(&mut d.s, &[rec]);
        assert_eq!(crate::binding_trust::records(&d.s).len(), 1);

        d.reset_setting(nekoterm_store::toolbar::SETTING_KEY, cx);
        assert!(
            crate::binding_trust::records(&d.s).is_empty(),
            "resetting ui.toolbar must prune stale toolbar trust records"
        );
    });
}

#[gpui::test]
fn unfocused_pane_dim_row_appears_on_the_background_page(cx: &mut TestAppContext) {
    let (dialog, cx) = open(cx, SettingsSection::Background);
    // The row is in the page's Advanced fold: closed until opened (or until a search hit opens it).
    dialog.update(cx, |d, _| {
        d.folds.reveal_row(crate::ui::tiles::UNFOCUSED_DIM_KEY)
    });
    redraw(cx);
    let row = format!("setting-row:{}", crate::ui::tiles::UNFOCUSED_DIM_KEY);
    let row: &'static str = Box::leak(row.into_boxed_str());
    let mut seen = cx.debug_bounds(row).is_some();
    for step in 1..40 {
        if seen {
            break;
        }
        dialog.update(cx, |d, _| {
            d.scroll
                .set_offset(gpui::point(px(0.0), px(-60.0 * step as f32)))
        });
        redraw(cx);
        seen = cx.debug_bounds(row).is_some();
    }
    assert!(
        seen,
        "ui.unfocused_pane_dim row must render on the Background page"
    );
    dialog.read_with(cx, |d, _| {
        assert_eq!(crate::ui::tiles::unfocused_dim_percent(&d.s), 0);
    });
}

#[gpui::test]
fn settings_dialog_syncs_mcp_servers_live_from_settings_global(cx: &mut TestAppContext) {
    with_services(cx);
    let (dialog, cx) = open(cx, SettingsSection::Ai);
    dialog.read_with(cx, |d, _| {
        assert!(crate::mcp_modal::load_servers(&d.s).is_empty());
    });

    let srv_json = serde_json::to_string(&vec![nekoterm_core::mcp::McpServerConfig {
        id: "srv-1".into(),
        name: "Local".into(),
        transport: nekoterm_core::mcp::McpTransportKind::Stdio,
        command: "nekoterm".into(),
        args: vec!["--mcp".into()],
        cwd: None,
        env: std::collections::BTreeMap::new(),
        enabled: true,
        confirmed: true,
        disabled_tools: std::collections::BTreeSet::new(),
    }])
    .unwrap();
    let mut updated = nekoterm_store::AppSettings::default();
    updated.extra.insert(
        crate::mcp_modal::MCP_SERVERS_KEY.into(),
        serde_json::Value::String(srv_json),
    );
    publish_settings(cx, updated);
    redraw(cx);

    dialog.read_with(cx, |d, _| {
        let servers = crate::mcp_modal::load_servers(&d.s);
        assert_eq!(servers.len(), 1);
        assert!(servers[0].may_spawn());
    });
}

#[gpui::test]
fn ssh_connection_settings_sync_and_reset_in_dialog(cx: &mut TestAppContext) {
    let (dialog, cx) = open(cx, SettingsSection::Connections);
    dialog.update(cx, |d, cx| {
        crate::reconnect::set_enabled(&mut d.s, true);
        crate::connect::mapping::set_ssh_connect_timeout_secs(&mut d.s, 45);
        crate::connect::mapping::set_ssh_keepalive_secs(&mut d.s, 10);
        d.sync_widgets(
            &[
                crate::reconnect::AUTO_RECONNECT_KEY,
                crate::connect::mapping::SSH_CONNECT_TIMEOUT_KEY,
                crate::connect::mapping::SSH_KEEPALIVE_KEY,
            ],
            cx,
        );
        assert_eq!(d.ssh_connect_timeout.read(cx).value(cx), Some(45.0));
        assert_eq!(d.ssh_keepalive.read(cx).value(cx), Some(10.0));

        d.reset_setting(crate::reconnect::AUTO_RECONNECT_KEY, cx);
        d.reset_setting(crate::connect::mapping::SSH_CONNECT_TIMEOUT_KEY, cx);
        d.reset_setting(crate::connect::mapping::SSH_KEEPALIVE_KEY, cx);
        assert!(!crate::reconnect::enabled(&d.s));
        assert_eq!(d.ssh_connect_timeout.read(cx).value(cx), Some(15.0));
        assert_eq!(d.ssh_keepalive.read(cx).value(cx), Some(30.0));
    });
}

#[gpui::test]
fn quick_command_keybindings_support_recording_conflicts_trust_and_delete_cleanup(
    cx: &mut TestAppContext,
) {
    use nekoterm_store::{QuickCommand, Store};

    let store = Store::open_in_memory().unwrap();
    cx.update(|app| {
        app.set_global(crate::app::Services::new(store));
    });
    let (dialog, cx) = open(cx, SettingsSection::Keybindings);

    let qc = QuickCommand {
        id: "qc-1".into(),
        name: "Deploy".into(),
        text: "deploy {{env=prod}}".into(),
        enter: true,
        description: "deploy app".into(),
        folder: "Ops".into(),
        bookmark_id: None,
        sort_order: 0,
        reviewed: true,
    };
    let action = Action::RunQuickCommand { id: qc.id.clone() };

    dialog.update(cx, |d, cx| {
        d.set_quick_commands_meta(std::slice::from_ref(&qc));
        assert_eq!(d.action_title(&action), "Run quick command \"Deploy\"");
        assert!(d.fingerprint_of(&action, cx).is_some());

        // Binding a chord already used by NewTab triggers conflict detection.
        assert_eq!(
            d.keymap.rebind(&action, "ctrl-shift-t"),
            Err(BindError::Conflict(Action::NewTab))
        );

        // Binding a chord that terminal programs use warns first.
        assert!(matches!(
            d.keymap.rebind(&action, "alt-9"),
            Err(BindError::TerminalNeeds(_))
        ));

        // Binding a free chord works cleanly.
        assert!(d.keymap.rebind(&action, "ctrl-alt-q").is_ok());
        assert_eq!(d.keymap.label(&action).as_deref(), Some("Ctrl+Alt+Q"));

        // Deleting the quick command removes the chord cleanly with no dangling binding.
        d.unbind_deleted_quick_command(&qc.id, cx);
        assert_eq!(d.keymap.label(&action), None);
        assert!(!d.keymap.overrides().contains_key(&action.text()));
    });
}

#[gpui::test]
fn kb_filter_escape_clears_text_then_closes_dialog(cx: &mut TestAppContext) {
    let (dialog, cx) = open(cx, SettingsSection::Keybindings);
    let closed = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let closed2 = closed.clone();
    let _sub = cx.update(|_, app| {
        app.subscribe(&dialog, move |_, ev: &AppRequest, _| {
            if matches!(ev, AppRequest::CloseDialog) {
                closed2.set(closed2.get() + 1);
            }
        })
    });

    cx.update(|window, app| {
        dialog.update(app, |d, cx| {
            d.kb_filter.read(cx).focus(window);
            assert!(d.kb_filter.read(cx).text().is_empty());
        });
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert_eq!(
        closed.get(),
        1,
        "empty kb_filter + Escape must close dialog"
    );

    cx.update(|window, app| {
        dialog.update(app, |d, cx| {
            d.kb_filter.update(cx, |f, cx| f.set_text("new tab", cx));
            d.kb_filter.read(cx).focus(window);
        });
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    dialog.read_with(cx, |d, app| {
        assert!(
            d.kb_filter.read(app).text().is_empty(),
            "first Escape must clear kb_filter text"
        );
    });
    assert_eq!(closed.get(), 1, "first Escape must not close dialog");

    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert_eq!(
        closed.get(),
        2,
        "second Escape on cleared kb_filter must close dialog"
    );
}

#[gpui::test]
fn kb_filter_change_click_captures_backspace_and_unbinds_action(cx: &mut TestAppContext) {
    let store = nekoterm_store::Store::open_in_memory().expect("store");
    let svc = crate::app::Services::new(store);
    cx.update(|app| {
        app.set_global(svc);
    });
    let (dialog, cx) = open(cx, SettingsSection::Keybindings);
    redraw(cx);

    cx.update(|window, app| {
        dialog.update(app, |d, cx| {
            d.kb_filter.read(cx).focus(window);
            d.kb_filter.update(cx, |f, cx| f.set_text("new tab", cx));
        });
    });
    redraw(cx);

    let btn = cx
        .debug_bounds("key-change-new_tab")
        .expect("key-change-new_tab laid out");
    cx.simulate_click(btn.center(), gpui::Modifiers::none());
    redraw(cx);

    dialog.read_with(cx, |d, _| {
        assert_eq!(
            d.key_edit,
            KeyEdit::Capturing(crate::actions::Action::NewTab)
        );
    });
    cx.update(|window, app| {
        dialog.read_with(app, |d, _| {
            assert!(
                d.focus.is_focused(window),
                "clicking Change must move focus to SettingsDialog"
            );
        });
    });

    cx.simulate_keystrokes("backspace");
    cx.run_until_parked();
    dialog.read_with(cx, |d, app| {
        assert_eq!(
            d.keymap.label(&crate::actions::Action::NewTab),
            None,
            "Backspace during capture must unbind action"
        );
        assert_eq!(
            d.kb_filter.read(app).text(),
            "new tab",
            "Backspace must not edit kb_filter"
        );
        assert_eq!(d.key_edit, KeyEdit::Idle);
    });
}

#[gpui::test]
fn unbind_deleted_quick_command_clears_noncanonical_entries_and_conflict_state(
    cx: &mut TestAppContext,
) {
    use nekoterm_store::{QuickCommand, Store};

    let store = Store::open_in_memory().unwrap();
    cx.update(|app| {
        app.set_global(crate::app::Services::new(store));
    });
    let (dialog, cx) = open(cx, SettingsSection::Keybindings);

    let qc = QuickCommand {
        id: "qc-1".into(),
        name: "Deploy".into(),
        text: "deploy".into(),
        enter: true,
        description: String::new(),
        folder: String::new(),
        bookmark_id: None,
        sort_order: 0,
        reviewed: true,
    };
    let action = Action::RunQuickCommand { id: qc.id.clone() };
    let non_canon_bound = "run_quick_command:id=%71c-1".to_string();
    let non_canon_bad = "run_quick_command:id=qc%2D1".to_string();

    dialog.update(cx, |d, cx| {
        d.set_quick_commands_meta(std::slice::from_ref(&qc));
        // Seed a non-canonical keybinding entry + a duplicate/bad entry for the quick command.
        d.s.keybindings
            .insert(non_canon_bound.clone(), "ctrl-alt-q".into());
        d.s.keybindings
            .insert(non_canon_bad.clone(), "not-a-chord".into());
        d.keymap = crate::actions::Keymap::from_overrides(&d.s.keybindings);
        d.kb_base = d.s.keybindings.clone();
        assert!(!d.keymap.problems().is_empty());
        // Also simulate an active Conflict banner referencing the deleted quick command as `other`,
        // verifying that `capture_key` formats the quick command's name rather than raw UUID.
        d.capture_key(
            Action::NewTab,
            &gpui::KeyDownEvent {
                keystroke: gpui::Keystroke::parse("ctrl-alt-q").unwrap(),
                is_held: false,
            },
            cx,
        );
        assert!(
            matches!(d.key_edit, super::KeyEdit::Conflict(_)),
            "expected active conflict banner"
        );
        assert!(
            d.key_msg
                .as_deref()
                .is_some_and(|m| m.contains("Deploy") && !m.contains("qc-1")),
            "conflict message must show command name: {:?}",
            d.key_msg
        );

        // Deleting the quick command clears Conflict, non-canonical keybindings, keymap, and problems.
        d.unbind_deleted_quick_command(&qc.id, cx);
        assert_eq!(d.key_edit, super::KeyEdit::Idle);
        assert_eq!(d.key_msg, None);
        assert!(!d.s.keybindings.contains_key(&non_canon_bound));
        assert!(!d.s.keybindings.contains_key(&non_canon_bad));
        assert_eq!(d.keymap.label(&action), None);
        assert!(d.keymap.problems().is_empty());
        assert!(!d.keymap.overrides().contains_key(&non_canon_bound));
        assert!(!d.keymap.overrides().contains_key(&non_canon_bad));
    });
}

#[gpui::test]
fn browse_export_writes_originally_selected_theme_after_switch(cx: &mut TestAppContext) {
    let (dialog, cx) = open(cx, SettingsSection::Appearance);
    let themes = nekoterm_store::theme::builtin_themes();
    let orig = themes[0].clone();
    let other_id = themes[1].id.clone();
    assert_ne!(orig.id, other_id);
    let out_dir = std::env::temp_dir().join(format!("nekoterm-export-test-{}", std::process::id()));
    std::fs::create_dir_all(&out_dir).expect("dir");
    let out_path = out_dir.join("exported.nekotheme");
    let _ = std::fs::remove_file(&out_path);

    let (tx, rx) = futures::channel::oneshot::channel();
    dialog.update(cx, |d, cx| {
        d.preview_theme(orig.id.clone(), cx);
        d.spawn_browse_export(rx, orig.to_text(), cx);
        d.preview_theme(other_id.clone(), cx);
        assert_eq!(d.pick.chosen(), other_id);
    });
    tx.send(Ok(Some(out_path.clone()))).expect("send path");
    cx.run_until_parked();

    let written = std::fs::read_to_string(&out_path).expect("exported theme file written");
    assert_eq!(written, orig.to_text());
    let _ = std::fs::remove_dir_all(&out_dir);
}

#[gpui::test]
fn backdrop_click_cancels_capture_and_ignores_open_quick_editor(cx: &mut TestAppContext) {
    let (dialog, cx) = open(cx, SettingsSection::Keybindings);
    let closed = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let closed2 = closed.clone();
    let _sub = cx.update(|_, app| {
        app.subscribe(&dialog, move |_, ev: &AppRequest, _| {
            if matches!(ev, AppRequest::CloseDialog) {
                closed2.set(closed2.get() + 1);
            }
        })
    });

    dialog.update(cx, |d, cx| {
        d.key_edit = KeyEdit::Capturing(crate::actions::Action::NewTab);
        d.close_from_backdrop(cx);
        assert_eq!(
            d.key_edit,
            KeyEdit::Idle,
            "backdrop click must cancel capture"
        );
    });
    cx.run_until_parked();
    assert_eq!(closed.get(), 0, "cancelling capture must not close dialog");

    dialog.update(cx, |d, cx| {
        d.switch_section(SettingsSection::QuickCommands, cx);
        d.quick.editing = Some(quick_commands::Editing {
            id: None,
            enter: false,
            err: None,
            base: None,
            stored_changed: false,
        });
        d.close_from_backdrop(cx);
    });
    cx.run_until_parked();
    assert_eq!(
        closed.get(),
        0,
        "backdrop click with open QuickCommand editor must be ignored"
    );

    dialog.update(cx, |d, cx| {
        d.quick.editing = None;
        d.close_from_backdrop(cx);
    });
    cx.run_until_parked();
    assert_eq!(closed.get(), 1, "clean backdrop click closes dialog");
}

#[gpui::test]
fn reset_all_keybindings_wipes_external_entries_and_clears_filter(cx: &mut TestAppContext) {
    let store = nekoterm_store::Store::open_in_memory().expect("store");
    let svc = crate::app::Services::new(store.clone());
    cx.update(|app| {
        app.set_global(svc);
    });
    let (dialog, cx) = open(cx, SettingsSection::Keybindings);
    // Simulate an entry added to the store outside dialog.kb_base.
    store
        .update_settings(|s| {
            s.keybindings
                .insert("open_bookmark:id=ext".into(), "ctrl-alt-k".into());
        })
        .expect("seed external binding");

    dialog.update(cx, |d, cx| {
        d.kb_filter.update(cx, |f, cx| f.set_text("tab", cx));
        d.key_edit = KeyEdit::Capturing(crate::actions::Action::NewTab);
        d.ask_reset_all_keybindings(cx);
        assert_eq!(
            d.key_edit,
            KeyEdit::Idle,
            "opening confirm must clear capture"
        );
        d.reset_all_keybindings(cx);
    });
    cx.run_until_parked();

    dialog.read_with(cx, |d, app| {
        assert!(d.kb_base.is_empty());
        assert!(d.kb_filter.read(app).text().is_empty());
    });
    assert!(
        store.settings().expect("settings").keybindings.is_empty(),
        "reset all must wipe externally added entries"
    );
}

#[gpui::test]
fn leaving_keybindings_clears_capture_and_non_keybindings_on_key_ignores_capture(
    cx: &mut TestAppContext,
) {
    let (dialog, cx) = open(cx, SettingsSection::Keybindings);
    dialog.update(cx, |d, cx| {
        d.key_edit = KeyEdit::WarnTerminal {
            action: crate::actions::Action::NewTab,
            chord: "alt-x".into(),
        };
        d.switch_section(SettingsSection::Window, cx);
        assert_eq!(d.key_edit, KeyEdit::Idle);

        // Even if key_edit were set to Capturing outside Keybindings, on_key must ignore it.
        d.key_edit = KeyEdit::Capturing(crate::actions::Action::NewTab);
    });
    cx.update(|window, app| {
        dialog.update(app, |d, _| window.focus(&d.focus));
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("backspace");
    cx.run_until_parked();
    dialog.read_with(cx, |d, _| {
        assert!(
            d.keymap.label(&crate::actions::Action::NewTab).is_some(),
            "NewTab must not be unbound while on the Window page"
        );
    });
}

#[gpui::test]
fn leaving_themes_clears_dirty_draft_and_unblocks_backdrop_dismiss(cx: &mut TestAppContext) {
    let (dialog, cx) = open(cx, SettingsSection::Appearance);
    let closed = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let closed2 = closed.clone();
    let _sub = cx.update(|_, app| {
        app.subscribe(&dialog, move |_, ev: &AppRequest, _| {
            if matches!(ev, AppRequest::CloseDialog) {
                closed2.set(closed2.get() + 1);
            }
        })
    });

    let mut custom = nekoterm_store::theme::builtin_themes().remove(0);
    custom.id = "custom:test-leave".into();
    let make_dirty_draft = || {
        let mut draft = crate::theme_edit::Draft::open(&custom).expect("open custom draft");
        draft
            .set_hex(crate::theme_edit::Slot::Foreground, "#112233")
            .expect("valid colour");
        assert!(draft.is_dirty());
        draft
    };

    dialog.update(cx, |d, cx| {
        d.te.draft = Some(make_dirty_draft());
        d.close_from_backdrop(cx);
    });
    cx.run_until_parked();
    assert_eq!(
        closed.get(),
        0,
        "dirty theme draft on Themes must block backdrop dismiss"
    );

    dialog.update(cx, |d, cx| {
        d.switch_section(SettingsSection::Window, cx);
        assert!(d.te.draft.is_none());
        d.close_from_backdrop(cx);
    });
    cx.run_until_parked();
    assert_eq!(
        closed.get(),
        1,
        "leaving Themes via switch_section must clear dirty draft and allow backdrop dismiss"
    );

    dialog.update(cx, |d, cx| {
        d.switch_section(SettingsSection::Appearance, cx);
        d.te.draft = Some(make_dirty_draft());
        d.go_to(SettingsSection::Terminal, cx);
        assert!(d.te.draft.is_none());
        d.close_from_backdrop(cx);
    });
    cx.run_until_parked();
    assert_eq!(
        closed.get(),
        2,
        "leaving Themes via go_to must clear dirty draft and allow backdrop dismiss"
    );
}

#[gpui::test]
fn colour_edits_go_to_the_terminal_once_and_are_taken_back_on_leaving_the_page(
    cx: &mut TestAppContext,
) {
    let (dialog, cx) = open(cx, SettingsSection::Appearance);
    let sent = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let sent2 = sent.clone();
    let _sub = cx.update(|_, app| {
        app.subscribe(&dialog, move |_, ev: &AppRequest, _| {
            if let AppRequest::ThemeEdits(t) = ev {
                sent2.borrow_mut().push(t.as_deref().cloned());
            }
        })
    });
    let mut custom = nekoterm_store::theme::builtin_themes().remove(0);
    custom.id = "custom:test-live".into();
    let mut draft = crate::theme_edit::Draft::open(&custom).expect("open custom draft");
    draft
        .set_hex(crate::theme_edit::Slot::Foreground, "#112233")
        .expect("valid colour");
    let edited = draft.theme().clone();

    dialog.update(cx, |d, cx| {
        d.te.draft = Some(draft);
        d.te_push(cx);
        // Nothing changed since: nothing more is sent.
        d.te_push(cx);
    });
    // No redraw in between: the page would drop this draft, its theme not being the chosen one.
    assert_eq!(*sent.borrow(), vec![Some(edited.clone())]);

    dialog.update(cx, |d, cx| d.switch_section(SettingsSection::Window, cx));
    cx.run_until_parked();
    assert_eq!(
        *sent.borrow(),
        vec![Some(edited), None],
        "leaving the page puts the stored colours back on the terminal"
    );
}

#[gpui::test]
fn dragging_the_corner_resizes_the_dialog_and_keeps_the_size(cx: &mut TestAppContext) {
    let (dialog, cx) = open(cx, SettingsSection::Terminal);
    cx.simulate_resize(size(px(1400.0), px(900.0)));
    redraw(cx);
    let before = cx.debug_bounds("settings-frame").expect("dialog drawn");
    let grip = cx
        .debug_bounds("settings-grip-corner")
        .expect("corner grip drawn");
    // The grip sits in the dialog's bottom-right corner (inside its 1 px border).
    assert!(
        (grip.right() - before.right()).abs() <= px(2.0)
            && (grip.bottom() - before.bottom()).abs() <= px(2.0),
        "grip {grip:?}, dialog {before:?}"
    );
    let from = grip.center();
    let to = gpui::point(from.x - px(60.0), from.y - px(40.0));
    cx.simulate_mouse_down(from, gpui::MouseButton::Left, gpui::Modifiers::none());
    cx.simulate_mouse_move(
        gpui::point(from.x - px(10.0), from.y - px(10.0)),
        Some(gpui::MouseButton::Left),
        gpui::Modifiers::none(),
    );
    cx.simulate_mouse_move(to, Some(gpui::MouseButton::Left), gpui::Modifiers::none());
    cx.simulate_mouse_up(to, gpui::MouseButton::Left, gpui::Modifiers::none());
    redraw(cx);
    let after = cx.debug_bounds("settings-frame").expect("dialog drawn");
    // Centred, so it shrinks by twice the pointer's movement on each axis.
    let dw = f32::from(before.size.width - after.size.width);
    let dh = f32::from(before.size.height - after.size.height);
    assert!((dw - 120.0).abs() < 2.0, "width shrank by {dw}");
    assert!((dh - 80.0).abs() < 2.0, "height shrank by {dh}");
    // The size is kept for next time, and the page area followed the dialog.
    let kept = dialog.read_with(cx, |d, _| dialog_size::chosen(&d.s));
    let (Some(w), Some(h)) = kept else {
        panic!("size kept: {kept:?}");
    };
    assert!((w - f32::from(after.size.width)).abs() < 1.0);
    // The kept height is the dialog's height budget (`CHROME_HEIGHT` is a little more than the
    // title, search and footer take), so the frame is drawn at or a little inside it.
    let slack = h - f32::from(after.size.height);
    assert!((-1.0..=25.0).contains(&slack), "{h} vs {:?}", after.size);
    // A double click on the corner goes back to the default.
    let grip = cx
        .debug_bounds("settings-grip-corner")
        .expect("corner grip drawn");
    cx.simulate_click(grip.center(), gpui::Modifiers::none());
    cx.simulate_event(gpui::MouseDownEvent {
        button: gpui::MouseButton::Left,
        position: grip.center(),
        modifiers: gpui::Modifiers::none(),
        click_count: 2,
        first_mouse: false,
    });
    cx.simulate_event(gpui::MouseUpEvent {
        button: gpui::MouseButton::Left,
        position: grip.center(),
        modifiers: gpui::Modifiers::none(),
        click_count: 2,
    });
    redraw(cx);
    assert_eq!(
        dialog.read_with(cx, |d, _| dialog_size::chosen(&d.s)),
        (None, None)
    );
    let reset = cx.debug_bounds("settings-frame").expect("dialog drawn");
    assert!((reset.size.width - before.size.width).abs() < px(1.0));
}

#[gpui::test]
fn the_dialog_grows_with_the_window_and_a_kept_size_fits_a_smaller_one(cx: &mut TestAppContext) {
    let (dialog, cx) = open(cx, SettingsSection::Window);
    redraw(cx);
    let small = cx.debug_bounds("settings-frame").expect("dialog drawn");
    // The 1000 x 640 window of the end-to-end scripts: unchanged (their click positions hold).
    assert!((small.size.width - px(780.0)).abs() < px(1.0), "{small:?}");
    cx.simulate_resize(size(px(1400.0), px(900.0)));
    redraw(cx);
    let big = cx.debug_bounds("settings-frame").expect("dialog drawn");
    assert!(
        big.size.width > px(1000.0) && big.size.height > px(800.0),
        "{big:?}"
    );
    // A size kept from a large window is fitted to a small one.
    dialog.update(cx, |d, _| {
        dialog_size::store(&mut d.s, dialog_size::Grip::Corner, (1300.0, 850.0))
    });
    cx.simulate_resize(size(px(1000.0), px(640.0)));
    redraw(cx);
    let fitted = cx.debug_bounds("settings-frame").expect("dialog drawn");
    assert!(
        fitted.right() <= px(1000.0) && fitted.bottom() <= px(640.0),
        "{fitted:?}"
    );
}

#[gpui::test]
fn a_drag_back_to_the_start_or_along_one_edge_keeps_the_rest_following_the_window(
    cx: &mut TestAppContext,
) {
    let (dialog, cx) = open(cx, SettingsSection::Window);
    cx.simulate_resize(size(px(1400.0), px(900.0)));
    redraw(cx);
    let none = gpui::Modifiers::none;
    let left = gpui::MouseButton::Left;
    // Out and back to where it started: nothing is kept.
    let corner = cx
        .debug_bounds("settings-grip-corner")
        .expect("corner grip");
    let from = corner.center();
    cx.simulate_mouse_down(from, left, none());
    cx.simulate_mouse_move(gpui::point(from.x - px(30.0), from.y), Some(left), none());
    cx.simulate_mouse_move(from, Some(left), none());
    cx.simulate_mouse_up(from, left, none());
    redraw(cx);
    assert_eq!(
        dialog.read_with(cx, |d, _| dialog_size::chosen(&d.s)),
        (None, None)
    );
    // The right edge keeps the width only.
    let edge = cx.debug_bounds("settings-grip-right").expect("right grip");
    let from = edge.center();
    let to = gpui::point(from.x - px(50.0), from.y);
    cx.simulate_mouse_down(from, left, none());
    cx.simulate_mouse_move(gpui::point(from.x - px(10.0), from.y), Some(left), none());
    cx.simulate_mouse_move(to, Some(left), none());
    cx.simulate_mouse_up(to, left, none());
    redraw(cx);
    let (w, h) = dialog.read_with(cx, |d, _| dialog_size::chosen(&d.s));
    assert!(w.is_some() && h.is_none(), "{w:?} {h:?}");
}

#[gpui::test]
fn the_page_list_scrolls_to_the_open_page_in_a_short_window(cx: &mut TestAppContext) {
    // Thirteen pages do not fit the list in the 1000 x 640 window: the last one starts hidden.
    let (dialog, cx) = open(cx, SettingsSection::Appearance);
    redraw(cx);
    let nav = cx.debug_bounds("settings-nav").expect("page list drawn");
    let last = cx
        .debug_bounds("sec-AI assistant")
        .expect("last page drawn");
    assert!(
        last.bottom() > nav.bottom(),
        "the list is expected to overflow: {last:?} {nav:?}"
    );
    // Opening that page (from the AI panel, the arrow keys or a search hit) brings it into view.
    dialog.update(cx, |d, cx| d.switch_section(SettingsSection::Ai, cx));
    redraw(cx);
    redraw(cx);
    let nav = cx.debug_bounds("settings-nav").expect("page list drawn");
    let last = cx
        .debug_bounds("sec-AI assistant")
        .expect("last page drawn");
    assert!(
        last.top() >= nav.top() - px(1.0) && last.bottom() <= nav.bottom() + px(1.0),
        "the open page is in view: {last:?} {nav:?}"
    );
    // A page already in view does not move the list.
    dialog.update(cx, |d, cx| {
        d.switch_section(SettingsSection::Appearance, cx)
    });
    redraw(cx);
    redraw(cx);
    let first = cx.debug_bounds("sec-Appearance").expect("first page drawn");
    let nav = cx.debug_bounds("settings-nav").expect("page list drawn");
    assert!(first.top() >= nav.top() - px(1.0), "{first:?} {nav:?}");
}

#[gpui::test]
fn a_theme_tried_on_appearance_shows_in_its_preview(cx: &mut TestAppContext) {
    let (dialog, cx) = open(cx, SettingsSection::Appearance);
    redraw(cx);
    let saved = dialog.read_with(cx, |d, _| d.s.theme_id.clone());
    let themes = nekoterm_store::theme::builtin_themes();
    let other = themes
        .iter()
        .find(|t| t.id != saved)
        .expect("a second built-in theme")
        .clone();
    dialog.update(cx, |d, cx| d.preview_theme(other.id.clone(), cx));
    redraw(cx);
    let shown = dialog.read_with(cx, |d, cx| d.sample_theme(cx).id);
    assert_eq!(shown, other.id, "the sample follows the theme being tried");
    // Leaving the page puts the saved theme back, in the sample too.
    dialog.update(cx, |d, cx| {
        d.switch_section(SettingsSection::Background, cx)
    });
    let shown = dialog.read_with(cx, |d, cx| d.sample_theme(cx).id);
    assert_eq!(shown, saved);
}

#[gpui::test]
fn font_warning_stays_in_sync_with_typing_combo_pick_and_resync(cx: &mut TestAppContext) {
    with_services(cx);
    let (dialog, cx) = open(cx, SettingsSection::Appearance);
    dialog.update(cx, |d, cx| {
        d.fonts = vec!["Installed Mono".into()];
        // Syncing to a missing font updates the field AND shows the warning.
        d.s.font_family = "MissingFont".into();
        d.sync_widgets(&["font_family"], cx);
        assert!(
            d.font_warn(cx)
                .as_deref()
                .is_some_and(|w| w.contains("MissingFont"))
        );

        // Typing a missing font warns; typing an installed font clears the warning.
        d.font.update(cx, |c, cx| {
            c.field().update(cx, |f, cx| f.set_text("NoSuchFont", cx));
        });
        assert!(
            d.font_warn(cx)
                .as_deref()
                .is_some_and(|w| w.contains("NoSuchFont"))
        );
        d.font.update(cx, |c, cx| {
            c.field()
                .update(cx, |f, cx| f.set_text("Installed Mono", cx));
        });
        assert_eq!(d.font_warn(cx), None);

        // Picking or resetting back to the default sentinel ("monospace") clears the warning.
        d.font.update(cx, |c, cx| {
            c.field().update(cx, |f, cx| f.set_text("StillMissing", cx));
        });
        assert!(d.font_warn(cx).is_some());
        d.s.font_family = "monospace".into();
        d.sync_widgets(&["font_family"], cx);
        assert_eq!(d.font_warn(cx), None);

        // Clearing the field and committing on blur restores `self.s.font_family` so the empty
        // warning never sticks and a held resync is not lost.
        d.s.font_family = "Installed Mono".into();
        d.font.update(cx, |c, cx| {
            c.field().update(cx, |f, cx| f.set_text("   ", cx));
        });
        assert!(d.font_warn(cx).is_some());
        d.commit_font_text(cx);
        assert_eq!(d.font.read(cx).field().read(cx).text(), "Installed Mono");
        assert_eq!(d.font_warn(cx), None);
    });
}

#[gpui::test]
fn mouse_preset_queues_both_keys_and_composes_with_override_and_revert(cx: &mut TestAppContext) {
    use crate::settings_ui::MousePreset;
    use crate::term_menu::{RightClick, chosen};

    with_services(cx);
    let (dialog, cx) = open(cx, SettingsSection::Terminal);
    dialog.update(cx, |d, cx| {
        assert_eq!(MousePreset::of(&d.s), MousePreset::WindowsTerminal);

        // Apply PuTTY preset, then override copy_on_select before flushing -> Custom.
        d.apply_mouse_preset(MousePreset::PuTTY, cx);
        assert_eq!(MousePreset::of(&d.s), MousePreset::PuTTY);
        d.queue("copy_on_select", |s| s.copy_on_select = false, cx);
        d.flush(cx);
        assert!(!d.s.copy_on_select);
        assert_eq!(chosen(&d.s), RightClick::Copy);
        assert_eq!(MousePreset::of(&d.s), MousePreset::Custom);

        // Applying Windows Terminal returns both settings to default.
        d.apply_mouse_preset(MousePreset::WindowsTerminal, cx);
        d.flush(cx);
        assert!(!d.s.copy_on_select);
        assert_eq!(chosen(&d.s), RightClick::Menu);
        assert_eq!(MousePreset::of(&d.s), MousePreset::WindowsTerminal);
    });
}

#[gpui::test]
fn a_message_that_names_a_folded_row_opens_the_fold_and_shows_the_row(cx: &mut TestAppContext) {
    // Security: the pinned RDP certificates are in the closed Advanced fold.
    let (dialog, cx) = open(cx, SettingsSection::Secrets);
    dialog.read_with(cx, |d, _| {
        assert!(
            !d.folds
                .is_open(page_plan::FoldId::Advanced(SettingsSection::Secrets), false)
        );
    });
    dialog.update(cx, |d, cx| d.open_at_row(crate::rdp_pins::SETTING_KEY, cx));
    redraw(cx);
    dialog.read_with(cx, |d, _| {
        assert!(
            d.folds
                .is_open(page_plan::FoldId::Advanced(SettingsSection::Secrets), false)
        );
    });
    assert!(cx.debug_bounds("advanced-fold").is_some());
    // Terminal: a setting row in the fold is drawn once it is revealed.
    let (dialog, cx) = open(cx, SettingsSection::Terminal);
    assert!(cx.debug_bounds("setting-row:ui.tmux_cc_mode").is_none());
    dialog.update(cx, |d, cx| d.open_at_row(crate::tmux_ui::SETTING_KEY, cx));
    redraw(cx);
    assert!(cx.debug_bounds("setting-row:ui.tmux_cc_mode").is_some());
}

/// M1 regression test: changing AI provider or endpoint cancels in-flight model discovery,
/// bumps `ai_models_gen`, and clears stale discovered models and errors.
#[gpui::test]
fn changing_ai_provider_or_endpoint_cancels_and_clears_model_discovery(cx: &mut TestAppContext) {
    with_services(cx);
    let (dialog, cx) = open(cx, SettingsSection::Ai);
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cancel_check = cancel.clone();

    dialog.update(cx, |d, cx| {
        d.ai_discovered_models = vec!["stale-model".into()];
        d.ai_models_err = Some("stale error".into());
        d.ai_models_loading = true;
        d.ai_models_cancel = Some(cancel);
        let gen_before = d.ai_models_gen;

        d.ai_endpoint_changed("http://localhost:11434/v1".into(), cx);
        assert!(cancel_check.load(std::sync::atomic::Ordering::SeqCst));
        assert_ne!(d.ai_models_gen, gen_before);
        assert!(!d.ai_models_loading);
        assert!(d.ai_discovered_models.is_empty());
        assert!(d.ai_models_err.is_none());

        // Provider change via `queue` also resets discovery state.
        let cancel2 = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancel2_check = cancel2.clone();
        d.ai_discovered_models = vec!["ollama-model".into()];
        d.ai_models_loading = true;
        d.ai_models_cancel = Some(cancel2);
        let gen_before2 = d.ai_models_gen;
        d.queue(
            crate::ai_panel::AI_PROVIDER_KEY,
            |s| {
                s.extra
                    .insert(crate::ai_panel::AI_PROVIDER_KEY.into(), "anthropic".into());
            },
            cx,
        );
        assert!(cancel2_check.load(std::sync::atomic::Ordering::SeqCst));
        assert_ne!(d.ai_models_gen, gen_before2);
        assert!(!d.ai_models_loading);
        assert!(d.ai_discovered_models.is_empty());
    });
}
