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
fn ssh_connection_settings_sync_and_reset_in_dialog(cx: &mut TestAppContext) {
    let (dialog, cx) = open(cx, SettingsSection::General);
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
