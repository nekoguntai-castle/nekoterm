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

#[gpui::test]
fn a_preview_the_root_drops_takes_the_chosen_theme_with_it(cx: &mut TestAppContext) {
    let (dialog, cx) = open(cx, SettingsSection::Themes);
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
    let (dialog, cx) = open(cx, SettingsSection::General);
    let row = format!("setting-row:{}", crate::bg_effect::EFFECT_KEY);
    let row: &'static str = Box::leak(row.into_boxed_str());
    dialog.update(cx, |d, cx| {
        d.show_row(SettingsSection::Terminal, crate::bg_effect::EFFECT_KEY, cx)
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
    let (dialog, cx) = open(cx, SettingsSection::Terminal);
    dialog.update(cx, |d, cx| {
        d.bg.wanted = crate::bg_effect::Wanted {
            picture: true,
            effect: true,
        };
        d.sync_widgets(&[crate::bg_effect::OPACITY_KEY], cx);
        assert_eq!(d.bg.wanted, crate::bg_effect::Wanted::default());
    });
}

#[gpui::test]
fn a_reset_to_the_saved_theme_previews_nothing(cx: &mut TestAppContext) {
    let (dialog, cx) = open(cx, SettingsSection::Themes);
    dialog.update(cx, |d, cx| {
        d.preview_theme("builtin:neko-light".into(), cx);
        d.sync_widgets(&["theme_id"], cx);
        assert!(!d.pick.pending(&d.s.theme_id));
        assert_eq!(d.pick.preview(&d.s.theme_id), None);
    });
}

#[gpui::test]
fn sync_resync_updates_both_sync_path_and_sync_auto_check(cx: &mut TestAppContext) {
    let (dialog, cx) = open(cx, SettingsSection::General);
    let mut updated = nekoterm_store::AppSettings::default();
    updated.extra.insert(
        crate::sync_ui::SYNC_PATH_KEY.to_string(),
        serde_json::json!("/tmp/remote.nekosync"),
    );
    updated.extra.insert(
        crate::sync_ui::SYNC_AUTO_CHECK_KEY.to_string(),
        serde_json::json!(true),
    );
    cx.update(|_, app| app.set_global(crate::app::SettingsGlobal(std::sync::Arc::new(updated))));
    redraw(cx);
    dialog.read_with(cx, |d, app| {
        assert_eq!(crate::sync_ui::sync_path_of(&d.s), "/tmp/remote.nekosync");
        assert!(crate::sync_ui::sync_auto_check_of(&d.s));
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
    let (dialog, cx) = open(cx, SettingsSection::General);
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
fn unfocused_pane_dim_row_appears_in_terminal_settings(cx: &mut TestAppContext) {
    let (dialog, cx) = open(cx, SettingsSection::Terminal);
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
        "ui.unfocused_pane_dim row must render on Terminal page"
    );
    dialog.read_with(cx, |d, _| {
        assert_eq!(crate::ui::tiles::unfocused_dim_percent(&d.s), 0);
    });
}

#[gpui::test]
fn settings_dialog_syncs_mcp_servers_live_from_settings_global(cx: &mut TestAppContext) {
    let (dialog, cx) = open(cx, SettingsSection::General);
    dialog.read_with(cx, |d, _| {
        assert!(crate::mcp_modal::load_servers(&d.s).is_empty());
    });

    let srv_json = serde_json::to_string(&vec![nekoterm_core::mcp::McpServerConfig {
        id: "srv-1".into(),
        name: "Local".into(),
        command: "nekoterm".into(),
        args: vec!["--mcp".into()],
        enabled: true,
        confirmed: true,
    }])
    .unwrap();
    let mut updated = nekoterm_store::AppSettings::default();
    updated.extra.insert(
        crate::mcp_modal::MCP_SERVERS_KEY.into(),
        serde_json::Value::String(srv_json),
    );
    cx.update(|_, app| {
        app.set_global(crate::app::SettingsGlobal(std::sync::Arc::new(updated)));
    });
    redraw(cx);

    dialog.read_with(cx, |d, _| {
        let servers = crate::mcp_modal::load_servers(&d.s);
        assert_eq!(servers.len(), 1);
        assert!(servers[0].may_spawn());
    });
}
