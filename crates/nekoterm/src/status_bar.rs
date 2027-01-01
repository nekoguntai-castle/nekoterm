//! Optional compact bottom status bar (`ui.status_bar`, default `false`).
//!
//! Displays the active pane's protocol and destination (sanitized), terminal `cols×rows`,
//! scrollback offset (`↑N`), logging indicator (`LOG`), broadcast scope badge, and active
//! transfer count (SFTP + in-band).

use crate::sync_auto::{SyncBadgeKind, SyncStatusBadge};
use crate::ui::broadcast;
use crate::ui::display::display_text;
use crate::ui::flex::LayoutExt;
use crate::ui::palette::{Palette, hsla, text_on};
use crate::ui::scale::{R_CONTROL, T_CAPTION};
use gpui::{
    ElementId, InteractiveElement, IntoElement, ParentElement, SharedString, Stateful,
    StatefulInteractiveElement, Styled, div, px,
};
use nekoterm_store::settings::AppSettings;

/// Stored setting key under `AppSettings::extra`.
pub const KEY: &str = "ui.status_bar";

/// Fixed height of the bottom status bar in pixels when enabled.
pub const HEIGHT: f32 = 22.0;

pub fn enabled(s: &AppSettings) -> bool {
    s.extra.get(KEY).and_then(|v| v.as_bool()).unwrap_or(false)
}

pub fn set_enabled(s: &mut AppSettings, on: bool) {
    if on {
        s.extra.insert(KEY.to_string(), true.into());
    } else {
        s.extra.remove(KEY);
    }
}

/// Compact pill in the bottom status bar whenever the Live MCP Bridge is active (`Read` or `Act`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpStatusBadge {
    pub label: String,
    pub tooltip: String,
    pub active_clients: bool,
    pub pending_approval: bool,
}

/// Build the status-bar MCP pill (`None` when `BridgeMode::Off`).
pub fn mcp_status_badge(
    mode: nekoterm_ipc::mcp_bridge::BridgeMode,
    clients: usize,
    pending_approvals: usize,
) -> Option<McpStatusBadge> {
    use nekoterm_ipc::mcp_bridge::BridgeMode;
    let base = match mode {
        BridgeMode::Off => return None,
        BridgeMode::Read => "MCP \u{00b7} Read",
        BridgeMode::Act => "MCP \u{00b7} Act",
    };
    let label = if pending_approvals > 0 {
        format!("{base} ({pending_approvals} pending)")
    } else if clients > 0 {
        format!("{base} ({clients})")
    } else {
        base.to_string()
    };
    let tooltip = if pending_approvals > 0 {
        format!(
            "{base}: {pending_approvals} approval prompt(s) waiting. Click for activity or Kill Switch."
        )
    } else if clients > 0 {
        format!(
            "{base}: {clients} client(s) connected. Click for activity, session grants, or Kill Switch."
        )
    } else {
        format!("{base}: listening locally. Click for activity, session grants, or Kill Switch.")
    };
    Some(McpStatusBadge {
        label,
        tooltip,
        active_clients: clients > 0,
        pending_approval: pending_approvals > 0,
    })
}

/// Raw inputs gathered from the active pane and window state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StatusBarInput {
    pub protocol: String,
    pub destination: String,
    pub grid: Option<(u16, u16)>,
    pub scrollback: usize,
    pub logging: bool,
    /// Logging was stopped for this tab although the settings would log it (`LOG OFF`, a click starts it).
    pub logging_stopped: bool,
    /// The pane records an asciicast: that beats a "log off" mark, as on the tab.
    pub casting: bool,
    pub broadcast: Option<broadcast::Scope>,
    pub transfers: crate::transfers_view::TransferCounts,
    pub sync_indicator: Option<SyncStatusBadge>,
    pub mcp_bridge: Option<McpStatusBadge>,
    /// Active transient terminal overlay badge (`"COPY"`, `"VISUAL"`, `"V-LINE"`, `"V-BLOCK"`, `"HINTS"`).
    pub mode_badge: Option<&'static str>,
}

/// Sanitized, display-ready fields for the status bar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusBarModel {
    pub protocol: String,
    pub destination: String,
    pub dimensions: Option<String>,
    pub scrollback: Option<String>,
    pub logging: Option<&'static str>,
    pub logging_stopped: Option<&'static str>,
    pub broadcast: Option<&'static str>,
    pub transfers: Option<String>,
    pub sync_indicator: Option<SyncStatusBadge>,
    pub mcp_bridge: Option<McpStatusBadge>,
    pub mode_badge: Option<&'static str>,
}

impl StatusBarModel {
    pub fn build(input: StatusBarInput) -> Self {
        let protocol = display_text(input.protocol.trim(), 24);
        let destination = display_text(input.destination.trim(), 96);
        let dimensions = input
            .grid
            .map(|(cols, rows)| format!("{cols}\u{00d7}{rows}"));
        let scrollback = (input.scrollback > 0).then(|| format!("\u{2191}{}", input.scrollback));
        let logging = input.logging.then_some("LOG");
        // Recording wins: a tab cannot be both.
        let logging_stopped = (input.logging_stopped && !input.logging && !input.casting)
            .then_some(crate::streams::logging::STOPPED_BADGE);
        let broadcast = input.broadcast.map(|s| match s {
            broadcast::Scope::Tab => "BROADCAST TAB",
            broadcast::Scope::All => "BROADCAST ALL",
        });
        let transfers = input
            .transfers
            .in_all_windows()
            .map(|t| format!("Transfers: {t}"));
        let sync_indicator = input.sync_indicator.map(|mut badge| {
            badge.label = display_text(badge.label.trim(), 48);
            badge.tooltip = display_text(badge.tooltip.trim(), 160);
            badge
        });
        let mcp_bridge = input.mcp_bridge.map(|mut badge| {
            badge.label = display_text(badge.label.trim(), 48);
            badge.tooltip = display_text(badge.tooltip.trim(), 160);
            badge
        });
        Self {
            protocol,
            destination,
            dimensions,
            scrollback,
            logging,
            logging_stopped,
            broadcast,
            transfers,
            sync_indicator,
            mcp_bridge,
            mode_badge: input.mode_badge,
        }
    }
}

/// Render the 22 px bottom status bar with optional click handlers for transfers, sync, logging,
/// and the live MCP bridge pill.
pub fn render_status_bar<T, F, L, M>(
    model: &StatusBarModel,
    p: &Palette,
    mut on_transfers_click: Option<T>,
    mut on_sync_click: Option<F>,
    mut on_log_click: Option<L>,
    mut on_mcp_click: Option<M>,
) -> Stateful<gpui::Div>
where
    T: Fn(&mut gpui::Window, &mut gpui::App) + 'static,
    F: Fn(&mut gpui::Window, &mut gpui::App) + 'static,
    L: Fn(&mut gpui::Window, &mut gpui::App) + 'static,
    M: Fn(&mut gpui::Window, &mut gpui::App) + 'static,
{
    let mut left = div().hbox_center().gap(px(6.0)).flex_1().min_w_0();
    if !model.protocol.is_empty() {
        left = left.child(
            div()
                .flex_none()
                .px(px(5.0))
                .py(px(1.0))
                .rounded(px(R_CONTROL))
                .bg(hsla(p.hover))
                .text_size(px(T_CAPTION))
                .text_color(hsla(p.text))
                .child(model.protocol.clone()),
        );
    }
    if !model.destination.is_empty() {
        left = left.child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(T_CAPTION))
                .text_color(hsla(p.text_dim))
                .child(model.destination.clone()),
        );
    }

    let mut right = div().hbox_center().gap(px(8.0)).flex_none();
    if let Some(mode) = model.mode_badge {
        let bg = if mode == "HINTS" { p.accent } else { p.warn };
        right = right.child(
            div()
                .id(ElementId::Name(SharedString::from("sb-mode-badge")))
                .debug_selector(|| "sb-mode-badge".to_string())
                .px(px(5.0))
                .py(px(1.0))
                .rounded(px(R_CONTROL))
                .bg(hsla(bg))
                .text_size(px(T_CAPTION))
                .text_color(hsla(text_on(bg)))
                .child(mode),
        );
    }
    if let Some(rec) = model.logging {
        right = right.child(
            div()
                .px(px(5.0))
                .py(px(1.0))
                .rounded(px(R_CONTROL))
                .bg(hsla(p.danger))
                .text_size(px(T_CAPTION))
                .text_color(hsla(text_on(p.danger)))
                .child(rec),
        );
    }
    if let Some(off) = model.logging_stopped {
        let mut badge = div()
            .id(ElementId::Name(SharedString::from("sb-log-stopped")))
            .debug_selector(|| "sb-log-stopped".to_string())
            .px(px(5.0))
            .py(px(1.0))
            .rounded(px(R_CONTROL))
            .bg(hsla(p.warn))
            .text_size(px(T_CAPTION))
            .text_color(hsla(text_on(p.warn)))
            .cursor_pointer()
            .tooltip(crate::ui::tooltip::tooltip(
                crate::streams::logging::STOPPED_HINT,
                *p,
            ))
            .child(off);
        if let Some(cb) = on_log_click.take() {
            badge = badge.on_click(move |_ev, window, cx| cb(window, cx));
        }
        right = right.child(badge);
    }
    if let Some(bc) = model.broadcast {
        let bc_col = nekoterm_store::Color::new(
            broadcast::COLOUR.0,
            broadcast::COLOUR.1,
            broadcast::COLOUR.2,
        );
        right = right.child(
            div()
                .px(px(5.0))
                .py(px(1.0))
                .rounded(px(R_CONTROL))
                .bg(hsla(bc_col))
                .text_size(px(T_CAPTION))
                .text_color(hsla(text_on(bc_col)))
                .child(bc),
        );
    }
    if let Some(tr) = &model.transfers {
        let mut badge = div()
            .id(ElementId::Name(SharedString::from("sb-transfers")))
            .debug_selector(|| "sb-transfers".to_string())
            .px(px(5.0))
            .py(px(1.0))
            .rounded(px(R_CONTROL))
            .bg(hsla(p.hover))
            .text_size(px(T_CAPTION))
            .text_color(hsla(p.text))
            .cursor_pointer()
            .child(tr.clone());
        if let Some(cb) = on_transfers_click.take() {
            badge = badge.on_click(move |_ev, window, cx| cb(window, cx));
        }
        right = right.child(badge);
    }
    if let Some(mcp) = &model.mcp_bridge {
        let (bg, fg) = if mcp.pending_approval {
            (p.warn, text_on(p.warn))
        } else if mcp.active_clients {
            (p.accent, text_on(p.accent))
        } else {
            (p.hover, p.text)
        };
        let mut badge = div()
            .id(ElementId::Name(SharedString::from("sb-mcp-bridge")))
            .debug_selector(|| "sb-mcp-bridge".to_string())
            .px(px(5.0))
            .py(px(1.0))
            .rounded(px(R_CONTROL))
            .bg(hsla(bg))
            .text_size(px(T_CAPTION))
            .text_color(hsla(fg))
            .cursor_pointer()
            .tooltip(crate::ui::tooltip::tooltip(mcp.tooltip.clone(), *p))
            .child(mcp.label.clone());
        if let Some(cb) = on_mcp_click.take() {
            badge = badge.on_click(move |_ev, window, cx| cb(window, cx));
        }
        right = right.child(badge);
    }
    if let Some(sync) = &model.sync_indicator {
        let (bg, fg) = match sync.kind {
            SyncBadgeKind::Syncing => (p.accent, text_on(p.accent)),
            SyncBadgeKind::Synced => (p.hover, p.text_dim),
            SyncBadgeKind::Conflict => (p.danger, text_on(p.danger)),
            SyncBadgeKind::Attention => (p.warn, text_on(p.warn)),
            SyncBadgeKind::UpdatesWaiting => (p.accent, text_on(p.accent)),
        };
        let mut badge = div()
            .id(ElementId::Name(SharedString::from("sb-sync-status")))
            .debug_selector(|| "sb-sync-status".to_string())
            .px(px(5.0))
            .py(px(1.0))
            .rounded(px(R_CONTROL))
            .bg(hsla(bg))
            .text_size(px(T_CAPTION))
            .text_color(hsla(fg))
            .cursor_pointer()
            .child(sync.label.clone());
        if let Some(cb) = on_sync_click.take() {
            badge = badge.on_click(move |_ev, window, cx| cb(window, cx));
        }
        right = right.child(badge);
    }
    if let Some(sb) = &model.scrollback {
        right = right.child(
            div()
                .debug_selector(|| "sb-scrollback".to_string())
                .text_size(px(T_CAPTION))
                .text_color(hsla(p.warn))
                .child(sb.clone()),
        );
    }
    if let Some(dim) = &model.dimensions {
        right = right.child(
            div()
                .text_size(px(T_CAPTION))
                .text_color(hsla(p.text_dim))
                .child(dim.clone()),
        );
    }

    div()
        .id("status-bar")
        .debug_selector(|| "status-bar".to_string())
        .w_full()
        .h(px(HEIGHT))
        .flex_none()
        .hbox_center()
        .justify_between()
        .gap(px(8.0))
        .px(px(8.0))
        .bg(p.chrome(p.panel))
        .border_t_1()
        .border_color(hsla(p.border))
        .child(left)
        .child(right)
}

/// Dedicated GPUI view entity for the bottom status bar so high-frequency updates (scrollback
/// offsets, transfer progress ticks) redraw only the 22 px bar instead of invalidating all of
/// `Root`. Observes `Root` for general chrome changes while pulling `status_bar_model` and
/// `palette` live on render (zero duplicated or stale state).
pub(crate) struct StatusBarView {
    root: gpui::WeakEntity<crate::root::Root>,
    _root_obs: gpui::Subscription,
    #[cfg(all(test, not(windows)))]
    render_count: std::rc::Rc<std::cell::Cell<usize>>,
}

impl StatusBarView {
    pub(crate) fn new(
        root_entity: &gpui::Entity<crate::root::Root>,
        cx: &mut gpui::Context<Self>,
    ) -> Self {
        let _root_obs = cx.observe(root_entity, |_, _, cx| cx.notify());
        Self {
            root: root_entity.downgrade(),
            _root_obs,
            #[cfg(all(test, not(windows)))]
            render_count: std::rc::Rc::new(std::cell::Cell::new(0)),
        }
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn render_count(&self) -> usize {
        self.render_count.get()
    }
}

impl gpui::Render for StatusBarView {
    fn render(
        &mut self,
        _window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) -> impl gpui::IntoElement {
        #[cfg(all(test, not(windows)))]
        self.render_count.set(self.render_count.get() + 1);

        let Some(root_entity) = self.root.upgrade() else {
            return div().into_any_element();
        };
        let (model, palette) = {
            let root_ref = root_entity.read(cx);
            let Some(model) = root_ref.status_bar_model(cx) else {
                return div().into_any_element();
            };
            (model, root_ref.palette)
        };
        let root_transfers = self.root.clone();
        let root_sync = self.root.clone();
        let root_log = self.root.clone();
        let root_mcp = self.root.clone();
        render_status_bar(
            &model,
            &palette,
            Some(move |window: &mut gpui::Window, cx: &mut gpui::App| {
                // The running count brings up the file list whose strip shows a running
                // transfer (History when only Files panes run); a second click never hides it.
                let _ = root_transfers.update(cx, |this, cx| {
                    this.show_running_transfers(window, cx);
                });
            }),
            Some(move |window: &mut gpui::Window, cx: &mut gpui::App| {
                let _ = root_sync.update(cx, |this, cx| {
                    this.open_dialog(crate::app::DialogKind::Sync, window, cx);
                });
            }),
            Some(move |_window: &mut gpui::Window, cx: &mut gpui::App| {
                let _ = root_log.update(cx, |this, cx| {
                    this.toggle_logging(cx);
                });
            }),
            Some(move |window: &mut gpui::Window, cx: &mut gpui::App| {
                let _ = root_mcp.update(cx, |this, cx| {
                    this.open_dialog(crate::app::DialogKind::McpBridgeActivity, window, cx);
                });
            }),
        )
        .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setting_defaults_off_and_roundtrips() {
        let mut s = AppSettings::default();
        assert!(!enabled(&s));
        set_enabled(&mut s, true);
        assert!(enabled(&s));
        assert_eq!(s.extra.get(KEY), Some(&serde_json::Value::Bool(true)));
        set_enabled(&mut s, false);
        assert!(!enabled(&s));
        assert!(!s.extra.contains_key(KEY));
    }

    #[test]
    fn model_builds_sanitized_fields_and_indicators() {
        let m = StatusBarModel::build(StatusBarInput {
            protocol: "SSH\u{202e}".into(),
            destination: "ops@prod\x1b[31m.example\n22".into(),
            grid: Some((132, 43)),
            scrollback: 18,
            logging: true,
            logging_stopped: true,
            casting: false,
            broadcast: Some(broadcast::Scope::Tab),
            transfers: crate::transfers_view::TransferCounts {
                unfinished: 2,
                paused: 1,
            },
            sync_indicator: Some(SyncStatusBadge {
                kind: SyncBadgeKind::Conflict,
                label: "Sync conflict (1)\x1b\u{202e}".into(),
                tooltip: "Open Sync".into(),
            }),
            mcp_bridge: mcp_status_badge(nekoterm_ipc::mcp_bridge::BridgeMode::Act, 2, 0),
            mode_badge: Some("COPY"),
        });
        assert_eq!(m.protocol, "SSH");
        assert_eq!(m.mode_badge, Some("COPY"));
        assert!(!m.destination.contains('\n') && !m.destination.contains('\x1b'));
        assert_eq!(m.dimensions.as_deref(), Some("132\u{00d7}43"));
        assert_eq!(m.scrollback.as_deref(), Some("\u{2191}18"));
        assert_eq!(m.logging, Some("LOG"));
        assert_eq!(
            m.logging_stopped, None,
            "recording wins over a stopped mark"
        );
        assert_eq!(m.broadcast, Some("BROADCAST TAB"));
        assert_eq!(
            m.transfers.as_deref(),
            Some("Transfers: 2 in all windows (1 paused)")
        );
        assert_eq!(
            m.sync_indicator.as_ref().map(|b| b.label.as_str()),
            Some("Sync conflict (1)")
        );
    }

    #[test]
    fn model_omits_inactive_badges_and_zero_scrollback() {
        let m = StatusBarModel::build(StatusBarInput {
            protocol: "Local".into(),
            destination: "zsh".into(),
            grid: None,
            scrollback: 0,
            logging: false,
            logging_stopped: false,
            casting: false,
            broadcast: Some(broadcast::Scope::All),
            transfers: Default::default(),
            sync_indicator: None,
            mcp_bridge: None,
            mode_badge: None,
        });
        assert_eq!(m.mode_badge, None);
        assert_eq!(m.dimensions, None);
        assert_eq!(m.scrollback, None);
        assert_eq!(m.logging, None);
        assert_eq!(m.broadcast, Some("BROADCAST ALL"));
        assert_eq!(m.transfers, None);
        assert_eq!(m.sync_indicator, None);
        assert_eq!(m.mcp_bridge, None);
    }

    #[test]
    fn mcp_status_badge_formats_modes_clients_and_pending_approvals() {
        use nekoterm_ipc::mcp_bridge::BridgeMode;
        assert_eq!(mcp_status_badge(BridgeMode::Off, 0, 0), None);
        let read = mcp_status_badge(BridgeMode::Read, 0, 0).unwrap();
        assert_eq!(read.label, "MCP \u{00b7} Read");
        assert!(!read.active_clients && !read.pending_approval);

        let act_clients = mcp_status_badge(BridgeMode::Act, 2, 0).unwrap();
        assert_eq!(act_clients.label, "MCP \u{00b7} Act (2)");
        assert!(act_clients.active_clients && !act_clients.pending_approval);

        let pending = mcp_status_badge(BridgeMode::Act, 1, 3).unwrap();
        assert_eq!(pending.label, "MCP \u{00b7} Act (3 pending)");
        assert!(pending.pending_approval);
    }
}

#[cfg(test)]
mod lasting_tests {
    use super::*;

    #[test]
    fn a_casting_pane_does_not_show_log_off() {
        let m = StatusBarModel::build(StatusBarInput {
            logging_stopped: true,
            casting: true,
            ..Default::default()
        });
        assert_eq!(m.logging_stopped, None, "CAST beats LOG OFF, as on the tab");
    }

    #[test]
    fn a_tab_kept_out_of_logging_shows_log_off_until_it_records_again() {
        let stopped = StatusBarModel::build(StatusBarInput {
            logging_stopped: true,
            ..Default::default()
        });
        assert_eq!(stopped.logging, None);
        assert_eq!(stopped.logging_stopped, Some("\u{25cb} LOG OFF"));
        let started = StatusBarModel::build(StatusBarInput {
            logging: true,
            logging_stopped: false,
            ..Default::default()
        });
        assert_eq!(started.logging, Some("LOG"));
        assert_eq!(started.logging_stopped, None);
        assert_eq!(
            StatusBarModel::build(StatusBarInput::default()).logging_stopped,
            None
        );
    }
}
