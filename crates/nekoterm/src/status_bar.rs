//! Optional compact bottom status bar (`ui.status_bar`, default `false`).
//!
//! Displays the active pane's protocol and destination (sanitized), terminal `cols×rows`,
//! scrollback offset (`↑N`), logging indicator (`REC`), broadcast scope badge, and active SFTP
//! transfer count.

use crate::ui::broadcast;
use crate::ui::display::display_text;
use crate::ui::palette::{Palette, hsla, text_on};
use gpui::{InteractiveElement, ParentElement, Stateful, Styled, div, px};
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

/// Raw inputs gathered from the active pane and window state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StatusBarInput {
    pub protocol: String,
    pub destination: String,
    pub grid: Option<(u16, u16)>,
    pub scrollback: usize,
    pub logging: bool,
    pub broadcast: Option<broadcast::Scope>,
    pub active_transfers: usize,
}

/// Sanitized, display-ready fields for the status bar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusBarModel {
    pub protocol: String,
    pub destination: String,
    pub dimensions: Option<String>,
    pub scrollback: Option<String>,
    pub logging: Option<&'static str>,
    pub broadcast: Option<&'static str>,
    pub transfers: Option<String>,
}

impl StatusBarModel {
    pub fn build(input: StatusBarInput) -> Self {
        let protocol = display_text(input.protocol.trim(), 24);
        let destination = display_text(input.destination.trim(), 96);
        let dimensions = input
            .grid
            .map(|(cols, rows)| format!("{cols}\u{00d7}{rows}"));
        let scrollback = (input.scrollback > 0).then(|| format!("\u{2191}{}", input.scrollback));
        let logging = input.logging.then_some("REC");
        let broadcast = input.broadcast.map(|s| match s {
            broadcast::Scope::Tab => "BROADCAST TAB",
            broadcast::Scope::All => "BROADCAST ALL",
        });
        let transfers = (input.active_transfers > 0)
            .then(|| format!("SFTP: {} active", input.active_transfers));
        Self {
            protocol,
            destination,
            dimensions,
            scrollback,
            logging,
            broadcast,
            transfers,
        }
    }
}

/// Render the 22 px bottom status bar.
pub fn render_status_bar(model: &StatusBarModel, p: &Palette) -> Stateful<gpui::Div> {
    let mut left = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .flex_1()
        .min_w_0();
    if !model.protocol.is_empty() {
        left = left.child(
            div()
                .flex_none()
                .px(px(5.0))
                .py(px(1.0))
                .rounded(px(3.0))
                .bg(hsla(p.hover))
                .text_size(px(10.0))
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
                .text_size(px(11.0))
                .text_color(hsla(p.text_dim))
                .child(model.destination.clone()),
        );
    }

    let mut right = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .flex_none();
    if let Some(rec) = model.logging {
        right = right.child(
            div()
                .px(px(5.0))
                .py(px(1.0))
                .rounded(px(3.0))
                .bg(hsla(p.danger))
                .text_size(px(10.0))
                .text_color(hsla(text_on(p.danger)))
                .child(rec),
        );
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
                .rounded(px(3.0))
                .bg(hsla(bc_col))
                .text_size(px(10.0))
                .text_color(hsla(text_on(bc_col)))
                .child(bc),
        );
    }
    if let Some(tr) = &model.transfers {
        right = right.child(
            div()
                .px(px(5.0))
                .py(px(1.0))
                .rounded(px(3.0))
                .bg(hsla(p.hover))
                .text_size(px(10.0))
                .text_color(hsla(p.text))
                .child(tr.clone()),
        );
    }
    if let Some(sb) = &model.scrollback {
        right = right.child(
            div()
                .debug_selector(|| "sb-scrollback".to_string())
                .text_size(px(11.0))
                .text_color(hsla(p.warn))
                .child(sb.clone()),
        );
    }
    if let Some(dim) = &model.dimensions {
        right = right.child(
            div()
                .text_size(px(11.0))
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
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .px(px(8.0))
        .bg(hsla(p.panel))
        .border_t_1()
        .border_color(hsla(p.border))
        .child(left)
        .child(right)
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
            broadcast: Some(broadcast::Scope::Tab),
            active_transfers: 2,
        });
        assert_eq!(m.protocol, "SSH");
        assert!(!m.destination.contains('\n') && !m.destination.contains('\x1b'));
        assert_eq!(m.dimensions.as_deref(), Some("132\u{00d7}43"));
        assert_eq!(m.scrollback.as_deref(), Some("\u{2191}18"));
        assert_eq!(m.logging, Some("REC"));
        assert_eq!(m.broadcast, Some("BROADCAST TAB"));
        assert_eq!(m.transfers.as_deref(), Some("SFTP: 2 active"));
    }

    #[test]
    fn model_omits_inactive_badges_and_zero_scrollback() {
        let m = StatusBarModel::build(StatusBarInput {
            protocol: "Local".into(),
            destination: "zsh".into(),
            grid: None,
            scrollback: 0,
            logging: false,
            broadcast: Some(broadcast::Scope::All),
            active_transfers: 0,
        });
        assert_eq!(m.dimensions, None);
        assert_eq!(m.scrollback, None);
        assert_eq!(m.logging, None);
        assert_eq!(m.broadcast, Some("BROADCAST ALL"));
        assert_eq!(m.transfers, None);
    }
}
