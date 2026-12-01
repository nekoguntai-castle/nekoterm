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
fn browse_export_writes_originally_selected_theme_after_switch(cx: &mut TestAppContext) {
    let (dialog, cx) = open(cx, SettingsSection::Themes);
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
        d.switch_section(SettingsSection::General, cx);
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
            "NewTab must not be unbound while on General section"
        );
    });
}
