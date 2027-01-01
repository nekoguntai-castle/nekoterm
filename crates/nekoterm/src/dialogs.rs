//! Builds the dialog for a `DialogKind` and hands it to the root as the topmost modal.
//! The one place that knows every dialog type.

use crate::app::{AppRequest, DialogKind, SettingsSection};
use crate::confirm::{ConfirmDialog, PromptDialog};
use crate::editor::BookmarkEditor;
use crate::import_export::{ImportExportDialog, StartTab};
use crate::root::{ModalRole, Root};
use crate::secrets_ui::{SecretsManagerDialog, UnlockDialog};
use crate::settings_ui::SettingsDialog;
use gpui::{
    AppContext, Context, Div, ElementId, Entity, EventEmitter, FocusHandle, Focusable,
    KeyDownEvent, Render, Stateful, Window,
};

/// Standard dialog root for modals whose only root-level key handling is
/// `ModalKey::Cancel => AppRequest::CloseDialog` (plus Tab/Shift+Tab trapping via
/// [`crate::ui::modal::dialog_key`]).
pub(crate) fn dialog_root_close<V: EventEmitter<AppRequest> + 'static>(
    id: impl Into<ElementId>,
    focus: &FocusHandle,
    cx: &mut Context<V>,
) -> Stateful<Div> {
    crate::ui::modal::dialog_root(
        id,
        focus,
        cx.listener(|_this, ev: &KeyDownEvent, window, cx| {
            if crate::ui::modal::dialog_key(ev, window, cx)
                == Some(crate::ui::modal::ModalKey::Cancel)
            {
                cx.emit(AppRequest::CloseDialog);
                cx.stop_propagation();
            }
        }),
    )
}

trait VaultAwareDialog: Sized + 'static {
    fn on_vault_unlocked(&mut self, cx: &mut Context<Self>);
    fn on_vault_locked(&mut self, cx: &mut Context<Self>);
}

impl VaultAwareDialog for SecretsManagerDialog {
    fn on_vault_unlocked(&mut self, cx: &mut Context<Self>) {
        self.vault_unlocked(cx);
    }
    fn on_vault_locked(&mut self, cx: &mut Context<Self>) {
        self.vault_locked(cx);
    }
}

impl VaultAwareDialog for ImportExportDialog {
    fn on_vault_unlocked(&mut self, cx: &mut Context<Self>) {
        self.vault_unlocked(cx);
    }
    fn on_vault_locked(&mut self, cx: &mut Context<Self>) {
        self.vault_locked(cx);
    }
}

impl VaultAwareDialog for crate::sync_ui::SyncDialog {
    fn on_vault_unlocked(&mut self, cx: &mut Context<Self>) {
        self.vault_unlocked(cx);
    }
    fn on_vault_locked(&mut self, cx: &mut Context<Self>) {
        self.vault_locked(cx);
    }
}

fn push_vault_modal<D>(
    root: &mut Root,
    dialog: Entity<D>,
    role: ModalRole,
    prev: Option<FocusHandle>,
    window: &mut Window,
    cx: &mut Context<Root>,
) -> u64
where
    D: VaultAwareDialog + Focusable + EventEmitter<AppRequest> + Render,
{
    let id = root.push_modal(dialog.clone(), role, prev, window, cx);
    let d2 = dialog.clone();
    root.on_unlock_for(
        id,
        std::rc::Rc::new(move |_w, cx| dialog.update(cx, |d, cx| d.on_vault_unlocked(cx))),
    );
    root.on_lock_for(
        id,
        std::rc::Rc::new(move |cx| d2.update(cx, |d, cx| d.on_vault_locked(cx))),
    );
    id
}

fn open_settings(
    root: &mut Root,
    section: SettingsSection,
    prev: Option<FocusHandle>,
    window: &mut Window,
    cx: &mut Context<Root>,
    init: impl FnOnce(&mut SettingsDialog, &mut Window, &mut Context<SettingsDialog>),
) -> (u64, Entity<SettingsDialog>) {
    let ctl = root.update_controller();
    let d = cx.new(|cx| {
        let mut d = SettingsDialog::new(section, window, cx);
        d.attach_update(ctl, cx);
        init(&mut d, window, cx);
        d
    });
    let id = root.push_modal(d.clone(), ModalRole::Settings, prev, window, cx);
    (id, d)
}

/// Whether `kind` may open right now given whether the store services are ready.
pub fn can_open(kind: &DialogKind, services_ready: bool, temporary: bool) -> bool {
    if temporary && matches!(kind, DialogKind::Sync) {
        return false;
    }
    let needs_store = matches!(
        kind,
        DialogKind::Editor(_)
            | DialogKind::Settings(_)
            | DialogKind::SettingsAt(..)
            | DialogKind::SettingsQuickNew
            | DialogKind::SecretsManager
            | DialogKind::ImportExport
            | DialogKind::ImportBookmarks
            | DialogKind::Sync
            | DialogKind::Triggers
            | DialogKind::SaveLayout(_)
            | DialogKind::SshConfigImport { .. }
            | DialogKind::Unlock { .. }
            | DialogKind::DiscoverySources
            | DialogKind::PasswordManagers
            | DialogKind::McpServers
            | DialogKind::MultiHostRunner
            | DialogKind::Keys
    );
    !needs_store || services_ready
}

/// Whether clicking the dimmed backdrop outside a modal of `kind` should dismiss it.
/// Non-destructive informational/settings dialogs allow backdrop dismissal; dangerous,
/// confirmation, auth/unlock, prompt, editor, and custom dialogs NEVER allow accidental dismissal.
pub fn backdrop_dismisses(kind: &DialogKind) -> bool {
    matches!(
        kind,
        DialogKind::Settings(_)
            | DialogKind::SettingsAt(..)
            | DialogKind::SettingsQuickNew
            | DialogKind::ShellSetup
            | DialogKind::ReportProblem
            | DialogKind::Shortcuts
            | DialogKind::About
            | DialogKind::McpBridgeActivity
            | DialogKind::SearchAllTabs(_)
    )
}

pub fn open(
    root: &mut Root,
    kind: DialogKind,
    prev: Option<FocusHandle>,
    window: &mut Window,
    cx: &mut Context<Root>,
) {
    // Dialogs read and write the store: without it only confirmations make sense.
    if !can_open(&kind, root.services_ready(), root.is_temporary_session(cx)) {
        return;
    }
    let dismissable = backdrop_dismisses(&kind);
    let mut settings_dismiss = None;
    let pushed: Option<u64>;
    match kind {
        DialogKind::Editor(t) => {
            let d = cx.new(|cx| BookmarkEditor::new(t, window, cx));
            let id = root.push_modal(d.clone(), ModalRole::General, prev, window, cx);
            pushed = Some(id);
            let d2 = d.clone();
            root.on_unlock_for(
                id,
                std::rc::Rc::new(move |w, cx| d.update(cx, |d, cx| d.vault_unlocked(w, cx))),
            );
            root.on_storage_changed_for(
                id,
                std::rc::Rc::new(move |w, cx| d2.update(cx, |d, cx| d.storage_changed(w, cx))),
            );
        }
        DialogKind::Settings(s) => {
            let (id, d) = open_settings(root, s, prev, window, cx, |_, _, _| {});
            settings_dismiss = Some(d);
            pushed = Some(id);
        }
        DialogKind::SettingsAt(s, row) => {
            let (id, d) = open_settings(root, s, prev, window, cx, |d, _, cx| {
                d.open_at_row(row, cx);
            });
            settings_dismiss = Some(d);
            pushed = Some(id);
        }
        DialogKind::SettingsQuickNew => {
            let (id, d) = open_settings(
                root,
                SettingsSection::QuickCommands,
                prev,
                window,
                cx,
                |d, window, cx| d.open_quick_new(window, cx),
            );
            settings_dismiss = Some(d);
            pushed = Some(id);
        }
        DialogKind::SecretsManager => {
            let d = cx.new(|cx| SecretsManagerDialog::new(window, cx));
            pushed = Some(push_vault_modal(
                root,
                d,
                ModalRole::General,
                prev,
                window,
                cx,
            ));
        }
        DialogKind::ImportExport | DialogKind::ImportBookmarks => {
            let start = if matches!(kind, DialogKind::ImportBookmarks) {
                StartTab::Import
            } else {
                StartTab::Export
            };
            let d = cx.new(|cx| ImportExportDialog::new_on(start, window, cx));
            pushed = Some(push_vault_modal(
                root,
                d,
                ModalRole::General,
                prev,
                window,
                cx,
            ));
        }
        DialogKind::Sync => {
            let d = cx.new(|cx| crate::sync_ui::SyncDialog::new(window, cx));
            pushed = Some(push_vault_modal(root, d, ModalRole::Sync, prev, window, cx));
            crate::window_hub::on_sync_dialog_opened(window.window_handle().window_id(), cx);
        }
        DialogKind::SshConfigImport { preselect } => {
            let d =
                cx.new(|cx| crate::ssh_import::SshConfigImportDialog::new(preselect, window, cx));
            pushed = Some(root.push_modal(d, ModalRole::General, prev, window, cx));
        }
        DialogKind::Unlock { reason } => {
            let d = cx.new(|cx| UnlockDialog::new(reason, window, cx));
            let id = root.push_modal(d.clone(), ModalRole::General, prev, window, cx);
            pushed = Some(id);
            root.on_unlock_for(
                id,
                std::rc::Rc::new(move |_w, cx| {
                    d.update(cx, |_, cx| cx.emit(crate::app::AppRequest::CloseDialog));
                }),
            );
        }
        DialogKind::Confirm(spec) => {
            let d = cx.new(|cx| ConfirmDialog::new(spec, window, cx));
            pushed = Some(root.push_modal(d, ModalRole::General, prev, window, cx));
        }
        DialogKind::X11Trust(spec) => {
            let d = cx.new(|cx| crate::x11_dialog::X11TrustDialog::new(spec, window, cx));
            pushed = Some(root.push_modal(d, ModalRole::X11Trust, prev, window, cx));
        }
        DialogKind::AgentFwdTrust(spec) => {
            let d =
                cx.new(|cx| crate::agent_fwd_dialog::AgentFwdTrustDialog::new(spec, window, cx));
            pushed = Some(root.push_modal(d, ModalRole::AgentFwdTrust, prev, window, cx));
        }
        DialogKind::PortForwards(spec) => {
            let d = cx.new(|cx| crate::forwards_dialog::PortForwardsDialog::new(spec, window, cx));
            pushed = Some(root.push_modal(d, ModalRole::PortForwards, prev, window, cx));
        }
        DialogKind::Paste(spec) => {
            let d = cx.new(|cx| crate::paste_dialog::PasteDialog::new(spec, window, cx));
            pushed = Some(root.push_modal(d, ModalRole::General, prev, window, cx));
        }
        DialogKind::DropUpload(spec) => {
            let d = cx.new(|cx| crate::drop_upload_dialog::DropUploadDialog::new(spec, window, cx));
            pushed = Some(root.push_modal(d, ModalRole::General, prev, window, cx));
        }
        DialogKind::QuickPrompt(spec) => {
            let d =
                cx.new(|cx| crate::quick_prompt::QuickCommandPromptDialog::new(spec, window, cx));
            pushed = Some(root.push_modal(d, ModalRole::General, prev, window, cx));
        }
        DialogKind::Prompt(spec) => {
            let d = cx.new(|cx| PromptDialog::new(spec, window, cx));
            pushed = Some(root.push_modal(d, ModalRole::General, prev, window, cx));
        }
        DialogKind::SaveLayout(spec) => {
            let d = cx.new(|cx| {
                crate::layouts_ui::SaveLayoutDialog::new(
                    spec.initial_name,
                    spec.tree,
                    spec.stats,
                    window,
                    cx,
                )
            });
            pushed = Some(root.push_modal(d, ModalRole::General, prev, window, cx));
        }
        DialogKind::LayoutParams(spec) => {
            let d = cx.new(|cx| {
                crate::layouts_ui::LayoutParamsDialog::new(
                    spec.layout_name,
                    spec.params,
                    spec.has_commands,
                    spec.danger,
                    spec.on_submit,
                    window,
                    cx,
                )
            });
            pushed = Some(root.push_modal(d, ModalRole::General, prev, window, cx));
        }
        DialogKind::ShellSetup => {
            let d = cx.new(crate::shell_ui::ShellSetupDialog::new);
            pushed = Some(root.push_modal(d, ModalRole::General, prev, window, cx));
        }
        DialogKind::ReportProblem => {
            let gpu = window.gpu_specs().map(|g| crate::report_ui::gpu_text(&g));
            let d = cx.new(|cx| crate::report_ui::ReportDialog::new(gpu, cx));
            pushed = Some(root.push_modal(d, ModalRole::General, prev, window, cx));
        }
        DialogKind::Shortcuts => {
            let d = cx.new(|cx| crate::discover_ui::ShortcutsDialog::new(window, cx));
            pushed = Some(root.push_modal(d, ModalRole::General, prev, window, cx));
        }
        DialogKind::About => {
            let info = root.about_info(cx);
            let d = cx.new(|cx| crate::discover_ui::AboutDialog::new(info, window, cx));
            pushed = Some(root.push_modal(d, ModalRole::General, prev, window, cx));
        }
        DialogKind::Triggers => {
            let d = cx.new(|cx| crate::triggers_ui::TriggersDialog::new(window, cx));
            pushed = Some(root.push_modal(d, ModalRole::General, prev, window, cx));
        }
        DialogKind::Keygen => {
            let active = root.active_ssh_target(cx);
            let d = cx.new(|cx| crate::keygen_ui::KeygenDialog::new(active, window, cx));
            pushed = Some(root.push_modal(d, ModalRole::General, prev, window, cx));
        }
        DialogKind::Containers => {
            let d = cx.new(|cx| crate::containers_ui::ContainersDialog::new(window, cx));
            pushed = Some(root.push_modal(d, ModalRole::General, prev, window, cx));
        }
        DialogKind::HostDiscovery => {
            let d = cx.new(|cx| crate::host_discovery_ui::HostDiscoveryDialog::new(window, cx));
            let id = root.push_modal(d.clone(), ModalRole::General, prev, window, cx);
            pushed = Some(id);
            let d2 = d.clone();
            root.on_unlock_for(
                id,
                std::rc::Rc::new(move |_w, cx| d.update(cx, |d, cx| d.vault_unlocked(cx))),
            );
            root.on_storage_changed_for(
                id,
                std::rc::Rc::new(move |_w, cx| d2.update(cx, |d, cx| d.storage_changed(cx))),
            );
        }
        DialogKind::DiscoverySources => {
            let d =
                cx.new(|cx| crate::discovery_sources_ui::DiscoverySourcesDialog::new(window, cx));
            let id = root.push_modal(d.clone(), ModalRole::General, prev, window, cx);
            pushed = Some(id);
            let d_lock = d.clone();
            let d_stor = d.clone();
            root.on_unlock_for(
                id,
                std::rc::Rc::new(move |w, cx| d.update(cx, |d, cx| d.vault_unlocked(w, cx))),
            );
            root.on_lock_for(
                id,
                std::rc::Rc::new(move |cx| d_lock.update(cx, |d, cx| d.vault_locked(cx))),
            );
            root.on_storage_changed_for(
                id,
                std::rc::Rc::new(move |w, cx| d_stor.update(cx, |d, cx| d.storage_changed(w, cx))),
            );
        }
        DialogKind::PasswordManagers => {
            let d =
                cx.new(|cx| crate::password_managers_ui::PasswordManagersDialog::new(window, cx));
            let id = root.push_modal(d.clone(), ModalRole::General, prev, window, cx);
            pushed = Some(id);
            let d_lock = d.clone();
            let d_stor = d.clone();
            root.on_unlock_for(
                id,
                std::rc::Rc::new(move |_w, cx| d.update(cx, |d, cx| d.vault_unlocked(cx))),
            );
            root.on_lock_for(
                id,
                std::rc::Rc::new(move |cx| d_lock.update(cx, |d, cx| d.vault_locked(cx))),
            );
            root.on_storage_changed_for(
                id,
                std::rc::Rc::new(move |_w, cx| d_stor.update(cx, |d, cx| d.storage_changed(cx))),
            );
        }
        DialogKind::McpServers => {
            let d = cx.new(|cx| crate::mcp_modal::McpServersDialog::new(window, cx));
            pushed = Some(root.push_modal(d, ModalRole::General, prev, window, cx));
        }
        DialogKind::MultiHostRunner => {
            let d = cx.new(|cx| crate::multi_runner_ui::MultiRunnerDialog::new(window, cx));
            let id = root.push_modal(d.clone(), ModalRole::General, prev, window, cx);
            pushed = Some(id);
            root.on_unlock_for(
                id,
                std::rc::Rc::new(move |_w, cx| d.update(cx, |d, cx| d.vault_unlocked(cx))),
            );
        }
        DialogKind::McpBridgeActivity => {
            let d = cx.new(|cx| crate::mcp_bridge::McpBridgeActivityDialog::new(window, cx));
            pushed = Some(root.push_modal(d, ModalRole::General, prev, window, cx));
        }
        DialogKind::SearchAllTabs(spec) => {
            let d = cx.new(|cx| crate::search_all::SearchAllTabsDialog::new(spec, window, cx));
            pushed = Some(root.push_modal(d, ModalRole::General, prev, window, cx));
        }
        DialogKind::Keys => {
            let d = cx.new(|cx| crate::keys_ui::KeysDialog::new(window, cx));
            pushed = Some(root.push_modal(d, ModalRole::General, prev, window, cx));
        }
        DialogKind::KnownHosts => {
            let d = cx.new(|cx| crate::known_hosts_ui::KnownHostsDialog::new(window, cx));
            pushed = Some(root.push_modal(d, ModalRole::General, prev, window, cx));
        }
        DialogKind::Custom { view, focus } => {
            pushed = Some(root.push_custom_modal(view, focus, prev, window, cx));
        }
    }
    if dismissable && let Some(id) = pushed {
        if let Some(d) = settings_dismiss {
            root.on_backdrop_dismiss_for(
                id,
                std::rc::Rc::new(move |_w, cx| {
                    d.update(cx, |d, cx| d.close_from_backdrop(cx));
                }),
            );
        } else {
            root.allow_backdrop_dismiss_for(id, cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::SettingsSection;

    #[test]
    fn store_backed_dialogs_require_ready_services() {
        assert!(!can_open(
            &DialogKind::Settings(SettingsSection::Appearance),
            false,
            false
        ));
        assert!(can_open(
            &DialogKind::Settings(SettingsSection::Appearance),
            true,
            false
        ));
        assert!(!can_open(&DialogKind::SettingsQuickNew, false, false));
        assert!(can_open(&DialogKind::SettingsQuickNew, true, false));
        assert!(!can_open(&DialogKind::SecretsManager, false, false));
        assert!(!can_open(&DialogKind::ImportExport, false, false));
        assert!(!can_open(&DialogKind::ImportBookmarks, false, false));
        assert!(can_open(&DialogKind::ImportBookmarks, true, false));
        assert!(!can_open(&DialogKind::Sync, false, false));
        assert!(can_open(&DialogKind::Sync, true, false));
        assert!(!can_open(&DialogKind::Sync, true, true));
        assert!(!can_open(&DialogKind::Triggers, false, false));
        assert!(can_open(&DialogKind::Triggers, true, false));
        assert!(can_open(&DialogKind::Keygen, false, false));
        assert!(can_open(&DialogKind::Containers, false, false));
        assert!(can_open(&DialogKind::HostDiscovery, false, false));
        assert!(can_open(&DialogKind::About, false, false));
        assert!(can_open(&DialogKind::Shortcuts, false, false));
        assert!(can_open(&DialogKind::KnownHosts, false, false));
        assert!(!can_open(&DialogKind::Keys, false, false));
        assert!(can_open(&DialogKind::Keys, true, false));
    }

    #[test]
    fn backdrop_dismissal_allows_non_destructive_and_blocks_confirm_and_auth_dialogs() {
        use crate::app::{ConfirmSpec, EditTarget, PromptSpec, SettingsSection};
        use crate::paste_dialog::PasteSpec;
        use crate::x11::{Answer, AskRequest};
        use std::rc::Rc;

        assert!(backdrop_dismisses(&DialogKind::Settings(
            SettingsSection::Appearance
        )));
        assert!(backdrop_dismisses(&DialogKind::SettingsQuickNew));
        assert!(backdrop_dismisses(&DialogKind::SettingsAt(
            SettingsSection::Secrets,
            "ui.rdp_cert_pins"
        )));
        assert!(backdrop_dismisses(&DialogKind::About));
        assert!(backdrop_dismisses(&DialogKind::Shortcuts));
        assert!(backdrop_dismisses(&DialogKind::ReportProblem));
        assert!(backdrop_dismisses(&DialogKind::ShellSetup));

        let confirm = |danger: bool| {
            DialogKind::Confirm(ConfirmSpec {
                title: "Confirm".into(),
                message: "Proceed?".into(),
                confirm_label: "Yes".into(),
                cancel_label: None,
                danger,
                starts_on_confirm: false,
                unattended: false,
                quiet_period: false,
                alt: None,
                details: Vec::new(),
                require_phrase: None,
                then: Rc::new(|_, _| {}),
            })
        };
        assert!(!backdrop_dismisses(&confirm(true)));
        assert!(!backdrop_dismisses(&confirm(false)));

        assert!(!backdrop_dismisses(&DialogKind::Unlock {
            reason: "Unlock".into(),
        }));

        assert!(!backdrop_dismisses(&DialogKind::Paste(PasteSpec {
            title: "Paste".into(),
            question: "Paste 5 lines?".into(),
            preview_text: None,
            password: false,
            offer_dont_ask: true,
            then: Rc::new(|_, _, _| {}),
        })));

        assert!(!backdrop_dismisses(&DialogKind::DropUpload(
            crate::drop_upload_dialog::DropUploadSpec {
                host_label: "web-01".into(),
                summary: "report.pdf".into(),
                folder_count: 0,
                initial_dir: crate::drop_escape::DropTargetDir {
                    path: "/tmp".into(),
                    source: crate::drop_escape::DropDirSource::ReportedCwd,
                },
                on_upload: Rc::new(|_, _, _| {}),
                on_paste: Rc::new(|_, _| {}),
            }
        )));

        let (tx, _rx) = futures::channel::oneshot::channel::<Answer>();
        assert!(!backdrop_dismisses(&DialogKind::X11Trust(
            crate::app::X11TrustSpec {
                ask: AskRequest {
                    key: "k".into(),
                    title: "host".into(),
                    label: "host".into(),
                    reply: crate::x11::AskReply::new(tx),
                },
                allow: Rc::new(|_, _| {}),
            }
        )));

        assert!(!backdrop_dismisses(&DialogKind::Prompt(PromptSpec {
            title: "Prompt".into(),
            label: "Name".into(),
            initial: String::new(),
            confirm_label: "OK".into(),
            allow_empty: false,
            shown: None,
            then: Rc::new(|_, _, _| {}),
        })));

        assert!(!backdrop_dismisses(&DialogKind::Editor(EditTarget::New {
            group_id: None,
            prefill: None,
        })));
        assert!(!backdrop_dismisses(&DialogKind::ImportExport));
        assert!(!backdrop_dismisses(&DialogKind::ImportBookmarks));
        assert!(!backdrop_dismisses(&DialogKind::SecretsManager));
    }
}
