//! Builds the dialog for a `DialogKind` and hands it to the root as the topmost modal.
//! The one place that knows every dialog type.

use crate::app::DialogKind;
use crate::confirm::{ConfirmDialog, PromptDialog};
use crate::editor::BookmarkEditor;
use crate::import_export::ImportExportDialog;
use crate::root::Root;
use crate::secrets_ui::{SecretsManagerDialog, UnlockDialog};
use crate::settings_ui::SettingsDialog;
use gpui::{AppContext, Context, Window};

pub fn open(root: &mut Root, kind: DialogKind, window: &mut Window, cx: &mut Context<Root>) {
    // Dialogs read and write the store: without it only confirmations make sense.
    let needs_store = matches!(
        kind,
        DialogKind::Editor(_)
            | DialogKind::Settings(_)
            | DialogKind::SecretsManager
            | DialogKind::ImportExport
            | DialogKind::Unlock { .. }
    );
    if needs_store && !root.services_ready() {
        return;
    }
    match kind {
        DialogKind::Editor(t) => {
            let d = cx.new(|cx| BookmarkEditor::new(t, window, cx));
            root.push_modal(d.clone(), window, cx);
            root.on_unlock_for_top(std::rc::Rc::new(move |w, cx| {
                d.update(cx, |d, cx| d.vault_unlocked(w, cx))
            }));
        }
        DialogKind::Settings(s) => {
            let ctl = root.update_controller();
            let d = cx.new(|cx| {
                let mut d = SettingsDialog::new(s, window, cx);
                d.attach_update(ctl, cx);
                d
            });
            root.push_modal(d, window, cx);
            root.mark_settings_modal();
        }
        DialogKind::SecretsManager => {
            let d = cx.new(|cx| SecretsManagerDialog::new(window, cx));
            root.push_modal(d.clone(), window, cx);
            let d2 = d.clone();
            root.on_unlock_for_top(std::rc::Rc::new(move |_w, cx| {
                d.update(cx, |d, cx| d.vault_unlocked(cx))
            }));
            root.on_lock_for_top(std::rc::Rc::new(move |cx| {
                d2.update(cx, |d, cx| d.vault_locked(cx))
            }));
        }
        DialogKind::ImportExport => {
            let d = cx.new(|cx| ImportExportDialog::new(window, cx));
            root.push_modal(d.clone(), window, cx);
            root.on_unlock_for_top(std::rc::Rc::new(move |_w, cx| {
                d.update(cx, |d, cx| d.vault_unlocked(cx))
            }));
        }
        DialogKind::Unlock { reason } => {
            let d = cx.new(|cx| UnlockDialog::new(reason, window, cx));
            root.push_modal(d, window, cx);
        }
        DialogKind::Confirm(spec) => {
            let d = cx.new(|cx| ConfirmDialog::new(spec, window, cx));
            root.push_modal(d, window, cx);
        }
        DialogKind::X11Trust(spec) => {
            let d = cx.new(|cx| crate::x11_dialog::X11TrustDialog::new(spec, window, cx));
            root.push_modal(d, window, cx);
        }
        DialogKind::Paste(spec) => {
            let d = cx.new(|cx| crate::paste_dialog::PasteDialog::new(spec, window, cx));
            root.push_modal(d, window, cx);
        }
        DialogKind::Prompt(spec) => {
            let d = cx.new(|cx| PromptDialog::new(spec, window, cx));
            root.push_modal(d, window, cx);
        }
        DialogKind::ShellSetup => {
            let d = cx.new(crate::shell_ui::ShellSetupDialog::new);
            root.push_modal(d, window, cx);
        }
        DialogKind::ReportProblem => {
            let gpu = window.gpu_specs().map(|g| crate::report_ui::gpu_text(&g));
            let d = cx.new(|cx| crate::report_ui::ReportDialog::new(gpu, cx));
            root.push_modal(d, window, cx);
        }
        DialogKind::Shortcuts => {
            let d = cx.new(|cx| crate::discover_ui::ShortcutsDialog::new(window, cx));
            root.push_modal(d, window, cx);
        }
        DialogKind::About => {
            let info = root.about_info(cx);
            let d = cx.new(|cx| crate::discover_ui::AboutDialog::new(info, window, cx));
            root.push_modal(d, window, cx);
        }
        DialogKind::Custom { view, focus } => root.push_custom_modal(view, focus),
    }
}
