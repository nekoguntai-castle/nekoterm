//! Paced Raw File Send inline drawer & non-blocking progress strip inside `StreamView`.
//!
//! Files are chosen strictly via the OS picker (`crate::path_pick::browse_path`) and opened off
//! the UI thread by `nekoterm_core::serial::SerialSession::send_file_paced`.

use super::view::StreamView;
use crate::ui::flex::LayoutExt;
use crate::ui::palette::{Palette, hsla};
use crate::ui::scale::{R_CONTROL, T_CAPTION, T_SMALL};
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::widgets::progress_bar;
use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, FocusHandle, Focusable, InteractiveElement,
    IntoElement, MouseButton, ParentElement, StatefulInteractiveElement, Styled, Subscription,
    Task, div, px,
};
use nekoterm_core::serial::{
    Eol, MAX_INTER_BYTE_MS, MAX_INTER_LINE_MS, MAX_RAW_SEND_BYTES, PacedSendConfig, PacedSendHandle,
};
use std::path::PathBuf;
use std::time::Duration;

type StreamClick = Box<dyn Fn(&mut StreamView, &mut Context<StreamView>) + 'static>;

const FILE_SEND_EOLS: [(Eol, &str, &str); 4] = [
    (Eol::Keep, "fsend-eol-keep", "Raw (Keep)"),
    (Eol::LfToCrLf, "fsend-eol-lfcrlf", "LF \u{2192} CRLF"),
    (Eol::CrToCrLf, "fsend-eol-crcrlf", "CR \u{2192} CRLF"),
    (Eol::CrToLf, "fsend-eol-crlf", "CR \u{2192} LF"),
];

pub(crate) struct ActiveFileSend {
    pub display_name: String,
    pub bytes_sent: u64,
    pub total_bytes: Option<u64>,
    pub rate_bps: f64,
    pub handle: PacedSendHandle,
    pub _task: Task<()>,
}

impl ActiveFileSend {
    pub fn cancel(&self) {
        self.handle.cancel();
    }
}

pub(crate) struct FileSendPanelState {
    pub open: bool,
    pub selected_path: Option<PathBuf>,
    pub inter_byte_field: Entity<TextField>,
    pub inter_line_field: Entity<TextField>,
    pub tx_eol: Eol,
    pub error: Option<String>,
    pub focus_first_next: bool,
    _subs: Vec<Subscription>,
}

impl FileSendPanelState {
    pub fn new(cx: &mut Context<StreamView>) -> Self {
        let inter_byte_field = cx.new(|cx| {
            TextField::new("serial-fsend-byte-ms", cx)
                .with_text("0")
                .with_max_chars(4)
        });
        let inter_line_field = cx.new(|cx| {
            TextField::new("serial-fsend-line-ms", cx)
                .with_text("0")
                .with_max_chars(5)
        });
        let s1 = cx.subscribe(&inter_byte_field, |this, _f, ev, cx| match ev {
            FieldEvent::Cancel => this.close_file_send_panel(cx),
            FieldEvent::Submit => this.start_paced_file_send(cx),
            FieldEvent::Changed => this.clear_file_send_error(cx),
        });
        let s2 = cx.subscribe(&inter_line_field, |this, _f, ev, cx| match ev {
            FieldEvent::Cancel => this.close_file_send_panel(cx),
            FieldEvent::Submit => this.start_paced_file_send(cx),
            FieldEvent::Changed => this.clear_file_send_error(cx),
        });
        FileSendPanelState {
            open: false,
            selected_path: None,
            inter_byte_field,
            inter_line_field,
            tx_eol: Eol::Keep,
            error: None,
            focus_first_next: false,
            _subs: vec![s1, s2],
        }
    }

    pub fn handles(&self, cx: &App) -> Vec<FocusHandle> {
        if !self.open {
            return Vec::new();
        }
        vec![
            self.inter_byte_field.read(cx).focus_handle(cx),
            self.inter_line_field.read(cx).focus_handle(cx),
        ]
    }

    pub fn build_config(&self, cx: &App) -> Result<PacedSendConfig, String> {
        let byte_ms = parse_delay_ms(self.inter_byte_field.read(cx).text(), MAX_INTER_BYTE_MS)
            .map_err(|_| format!("Inter-byte delay must be 0..={MAX_INTER_BYTE_MS} ms."))?;
        let line_ms = parse_delay_ms(self.inter_line_field.read(cx).text(), MAX_INTER_LINE_MS)
            .map_err(|_| format!("Inter-line delay must be 0..={MAX_INTER_LINE_MS} ms."))?;
        Ok(PacedSendConfig {
            inter_byte_delay: Duration::from_millis(byte_ms),
            inter_line_delay: Duration::from_millis(line_ms),
            tx_eol: self.tx_eol,
            max_file_bytes: MAX_RAW_SEND_BYTES,
        })
    }
}

fn parse_delay_ms(raw: &str, max_ms: u64) -> Result<u64, ()> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(0);
    }
    let v: u64 = trimmed.parse().map_err(|_| ())?;
    if v > max_ms {
        return Err(());
    }
    Ok(v)
}

pub(crate) fn render_file_send_panel(
    state: &FileSendPanelState,
    can_start: bool,
    pal: &Palette,
    cx: &mut Context<StreamView>,
) -> AnyElement {
    let p = *pal;
    let btn = |id: &'static str,
               label: &'static str,
               active: bool,
               disabled: bool,
               on_click: StreamClick| {
        let mut d = div()
            .id(id)
            .flex_none()
            .px(px(6.0))
            .h(px(22.0))
            .flex_items_center()
            .rounded(px(R_CONTROL))
            .border_1()
            .border_color(hsla(if active { p.accent } else { p.border }))
            .bg(hsla(if active { p.accent } else { p.raised }))
            .text_color(hsla(if disabled {
                p.text_dim
            } else if active {
                p.accent_text
            } else {
                p.text
            }))
            .text_size(px(T_CAPTION));
        if !disabled {
            d = d
                .cursor_pointer()
                .hover(move |s| s.bg(hsla(if active { p.accent } else { p.hover })))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _e, _w, cx| on_click(this, cx)));
        }
        d.child(label)
    };

    let chosen_label = match &state.selected_path {
        Some(path) => crate::inband_ui::sanitize_path_display(path),
        None => "No file selected (max 16 MiB)".to_string(),
    };

    let mut eol_bar = div().hbox_center().gap(px(3.0)).flex_none();
    for (eol, id, label) in FILE_SEND_EOLS {
        eol_bar = eol_bar.child(btn(
            id,
            label,
            state.tx_eol == eol,
            false,
            Box::new(move |this, cx| this.set_file_send_eol(eol, cx)),
        ));
    }

    let start_ok = can_start && state.selected_path.is_some();

    let row1 = div()
        .hbox_center()
        .gap(px(6.0))
        .w_full()
        .child(btn(
            "fsend-browse",
            "Browse...",
            false,
            false,
            Box::new(|this, cx| this.browse_file_to_send(cx)),
        ))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(px(T_SMALL))
                .text_color(hsla(if state.selected_path.is_some() {
                    p.text
                } else {
                    p.text_dim
                }))
                .child(chosen_label),
        )
        .child(btn(
            "fsend-start",
            "Start send",
            start_ok,
            !start_ok,
            Box::new(|this, cx| this.start_paced_file_send(cx)),
        ))
        .child(btn(
            "fsend-close",
            "\u{00d7}",
            false,
            false,
            Box::new(|this, cx| this.close_file_send_panel(cx)),
        ));

    let mut row2 = div()
        .hbox_center()
        .flex_wrap()
        .gap(px(8.0))
        .w_full()
        .child(
            div()
                .hbox_center()
                .gap(px(4.0))
                .child(
                    div()
                        .text_size(px(T_CAPTION))
                        .text_color(hsla(p.text_dim))
                        .child("Inter-byte (ms):"),
                )
                .child(div().w(px(56.0)).child(state.inter_byte_field.clone())),
        )
        .child(
            div()
                .hbox_center()
                .gap(px(4.0))
                .child(
                    div()
                        .text_size(px(T_CAPTION))
                        .text_color(hsla(p.text_dim))
                        .child("Inter-line (ms):"),
                )
                .child(div().w(px(64.0)).child(state.inter_line_field.clone())),
        )
        .child(
            div()
                .hbox_center()
                .gap(px(4.0))
                .child(
                    div()
                        .text_size(px(T_CAPTION))
                        .text_color(hsla(p.text_dim))
                        .child("Line endings:"),
                )
                .child(eol_bar),
        );

    if let Some(err) = &state.error {
        row2 = row2.child(
            div()
                .text_size(px(T_CAPTION))
                .text_color(hsla(p.danger))
                .child(err.clone()),
        );
    }

    div()
        .id("serial-file-send-panel")
        .vbox()
        .gap(px(6.0))
        .flex_none()
        .w_full()
        .px(px(8.0))
        .py(px(6.0))
        .bg(hsla(p.panel))
        .border_t_1()
        .border_color(hsla(p.border))
        .child(row1)
        .child(row2)
        .into_any_element()
}

pub(crate) fn render_file_send_progress(
    active: &ActiveFileSend,
    pal: &Palette,
    cx: &mut Context<StreamView>,
) -> AnyElement {
    let p = *pal;
    let (progress_text, frac) =
        crate::inband_ui::format_progress(active.bytes_sent, active.total_bytes, active.rate_bps);
    div()
        .id("serial-file-send-progress")
        .vbox()
        .gap(px(4.0))
        .flex_none()
        .w_full()
        .px(px(8.0))
        .py(px(5.0))
        .bg(hsla(p.panel))
        .border_t_1()
        .border_color(hsla(p.border))
        .child(
            div()
                .hbox_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .hbox_center()
                        .gap(px(8.0))
                        .min_w_0()
                        .overflow_hidden()
                        .child(
                            div()
                                .flex_none()
                                .text_size(px(T_CAPTION))
                                .text_color(hsla(p.accent_fg))
                                .child("Sending raw file:"),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(px(T_SMALL))
                                .text_color(hsla(p.text))
                                .child(active.display_name.clone()),
                        )
                        .child(
                            div()
                                .flex_none()
                                .text_size(px(T_CAPTION))
                                .text_color(hsla(p.text_dim))
                                .child(progress_text),
                        ),
                )
                .child(
                    div()
                        .id("fsend-cancel")
                        .flex_none()
                        .px(px(8.0))
                        .h(px(20.0))
                        .flex_items_center()
                        .rounded(px(R_CONTROL))
                        .border_1()
                        .border_color(hsla(p.danger))
                        .bg(hsla(p.raised))
                        .text_size(px(T_CAPTION))
                        .text_color(hsla(p.danger))
                        .cursor_pointer()
                        .hover(move |s| s.bg(hsla(p.hover)))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(|this, _e, _w, cx| this.cancel_paced_file_send(cx)))
                        .child("Cancel"),
                ),
        )
        .child(progress_bar(frac.unwrap_or(0.0), 4.0, p.hover, p.accent))
        .into_any_element()
}
