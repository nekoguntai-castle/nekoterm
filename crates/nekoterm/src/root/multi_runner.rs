//! What the multi-host runner needs from a window: its panes as the run's checks see them, the
//! drawer for a finished run, and stopping runs when the window goes.

use gpui::{Context, Window};

use super::{Pane, Root};
use crate::multi_runner::OpenPane;
use crate::multi_runner_ui::MultiRunnerDialog;
use crate::ui::fleet_diff::FleetRound;
use crate::ui::toast::ToastLevel;

impl Root {
    /// Every pane of this window: whose bookmark, host and connection it is, whether it is
    /// Watch only and whether it is marked PROD.
    pub(crate) fn multi_runner_panes(&self, cx: &gpui::App) -> Vec<OpenPane> {
        let mut out = Vec::new();
        for (id, ps) in self.ws.panes() {
            let (conn, bookmark_id, _, env) = self.mcp_pane_ssh_identity(id, ps, false, cx);
            let pane = OpenPane {
                bookmark_id,
                conn_id: conn.map(|c| c.id()),
                host: match &ps.view {
                    Pane::Ssh(v) => Some(v.read(cx).options().target.host.clone()),
                    _ => None,
                },
                port: match &ps.view {
                    Pane::Ssh(v) => v.read(cx).options().target.port,
                    _ => 0,
                },
                watch_only: ps.view.is_observe(cx),
                is_prod: env.is_production,
            };
            // A tmux window is its gateway's host too.
            if let Some(gateway) = self.tmux_gateway_of_pane(id)
                && let Some(gw) = self.ws.pane(gateway)
                && let Pane::Ssh(v) = &gw.view
            {
                out.push(OpenPane {
                    host: Some(v.read(cx).options().target.host.clone()),
                    port: v.read(cx).options().target.port,
                    ..pane.clone()
                });
            }
            out.push(pane);
        }
        out
    }

    /// Add a finished multi-host run to the Fleet Diff drawer and show it.
    pub(super) fn show_fleet_round(
        &mut self,
        round: FleetRound,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let first = round.source_pane;
        if !crate::window_hub::push_finished_fleet_round(round, cx) {
            self.toast(
                ToastLevel::Info,
                "Stop broadcasting to add this run to Fleet diff.".to_string(),
                cx,
            );
            return;
        }
        self.fleet_diff_panel
            .update(cx, |p, cx| p.select_latest_pane(first, cx));
        if self.bottom_drawer != Some(super::BottomDrawer::FleetDiff) {
            // The other drawer may hold the keyboard: it stays with the drawer.
            let had_keyboard = self.any_fleet_diff_has_focus(window, cx);
            self.bottom_drawer = Some(super::BottomDrawer::FleetDiff);
            self.resize_all(window, cx);
            if had_keyboard {
                self.intent = Some(super::Intent::FleetDiff);
            }
            self.sync_focus(window, cx);
        }
        self.toast(
            ToastLevel::Info,
            "Added to the Fleet diff drawer.".to_string(),
            cx,
        );
        cx.notify();
    }

    /// Stop the runs of this window's multi-host runner dialogs.
    pub(super) fn cancel_multi_runs(&self, cx: &mut gpui::App) {
        for m in &self.modals {
            if let Ok(d) = m.view.clone().downcast::<MultiRunnerDialog>() {
                d.update(cx, |d, _| d.abandon());
            }
        }
    }
}

#[cfg(all(test, not(windows)))]
impl Root {
    /// Run the action and return the dialog it opened.
    pub(crate) fn open_multi_runner_for_test(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Entity<MultiRunnerDialog>> {
        self.run_action(crate::actions::Action::MultiHostRunner, window, cx);
        let top = self.modals.last()?;
        top.view.clone().downcast::<MultiRunnerDialog>().ok()
    }

    pub(crate) fn close_top_modal_for_test(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = self.modals.last().map(|m| m.id) {
            self.remove_modal(id, window, cx);
        }
    }

    /// A local tab that counts as opened from bookmark `id`, Watch only.
    pub(crate) fn watch_only_tab_for_test(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.new_local_tab(window, cx);
        let Some(pane) = self.ws.active_pane_id() else {
            return;
        };
        if let Some(ps) = self.ws.pane_mut(pane) {
            ps.opened_from = super::opened_from::OpenedFrom::new(Some(id.to_string()));
        }
        self.toggle_observe_pane(pane, window, cx);
    }

    /// The close button with "minimise to tray" on: the window is hidden.
    pub(crate) fn close_to_tray_for_test(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        crate::window_hub::set_tray_active_for_test(cx);
        let settings = std::sync::Arc::make_mut(&mut self.settings);
        crate::visor::set_minimize_to_tray(settings, true);
        self.request_close_window(window, cx);
    }

    /// Flip Watch only on the active pane.
    pub(crate) fn toggle_watch_only_for_test(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(pane) = self.ws.active_pane_id() {
            self.toggle_observe_pane(pane, window, cx);
        }
    }

    pub(crate) fn fleet_diff_shown_for_test(&self) -> bool {
        self.bottom_drawer == Some(super::BottomDrawer::FleetDiff)
    }

    pub(crate) fn shut_down_for_test(&mut self, cx: &mut Context<Self>) {
        self.begin_window_shutdown(cx);
    }
}
