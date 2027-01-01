//! Serial Hex / ASCII split view rendered with `crate::ui::list::virtual_list` (`uniform_list`).
//!
//! Strictly in-RAM (reads directly from `HexTap`), O(visible rows) paint even at `MAX_HEX_ROWS`,
//! and strictly printable ASCII in the right column so untrusted device bytes cannot spoof layout.

use super::pro::SerialViewMode;
use super::view::StreamView;
use crate::ui::flex::LayoutExt;
use crate::ui::list::virtual_list;
use crate::ui::palette::{Palette, hsla};
use crate::ui::scale::{R_CONTROL, T_CAPTION, T_SMALL};
use gpui::{
    AnyElement, Context, InteractiveElement, IntoElement, MouseButton, ParentElement,
    ScrollStrategy, SharedString, StatefulInteractiveElement, Styled, UniformListScrollHandle, div,
    px,
};
use nekoterm_core::serial::{HexFilter, HexTap, WireDir, format_hex_row};
use std::sync::Arc;

type StreamClick = Box<dyn Fn(&mut StreamView, &mut Context<StreamView>) + 'static>;

/// Fixed monospace row height for `uniform_list` virtualization.
const HEX_ROW_HEIGHT: f32 = 18.0;
const HEX_HEADER_HEIGHT: f32 = 24.0;

pub(crate) struct HexViewState {
    pub mode: SerialViewMode,
    pub filter: HexFilter,
    pub follow: bool,
    pub scroll: UniformListScrollHandle,
    pub last_gen: u64,
    pub last_count: usize,
}

impl Default for HexViewState {
    fn default() -> Self {
        HexViewState {
            mode: SerialViewMode::Terminal,
            filter: HexFilter::All,
            follow: true,
            scroll: UniformListScrollHandle::new(),
            last_gen: 0,
            last_count: 0,
        }
    }
}

impl HexViewState {
    /// Scroll to the newest row when `follow` is active and new rows arrived.
    pub fn sync_follow(&mut self, tap: Option<&Arc<HexTap>>) {
        let Some(tap) = tap else {
            self.last_count = 0;
            return;
        };
        let cur_gen = tap.generation();
        let count = tap.filtered_len(self.filter);
        let grew = cur_gen != self.last_gen || count != self.last_count;
        self.last_gen = cur_gen;
        self.last_count = count;
        if self.follow && grew && count > 0 {
            self.scroll
                .scroll_to_item(count - 1, ScrollStrategy::Bottom);
        }
    }

    pub fn scroll_to_bottom(&self, count: usize) {
        if count > 0 {
            self.scroll
                .scroll_to_item(count - 1, ScrollStrategy::Bottom);
        }
    }
}

pub(crate) fn render_hex_panel(
    state: &HexViewState,
    tap: Option<Arc<HexTap>>,
    mono_family: SharedString,
    pal: &Palette,
    cx: &mut Context<StreamView>,
) -> AnyElement {
    let p = *pal;
    let filter = state.filter;
    let count = tap.as_ref().map_or(0, |t| t.filtered_len(filter));

    let chip = |id: &'static str, label: &'static str, active: bool, on_click: StreamClick| {
        div()
            .id(id)
            .flex_none()
            .px(px(6.0))
            .h(px(18.0))
            .flex_items_center()
            .rounded(px(R_CONTROL))
            .border_1()
            .border_color(hsla(if active { p.accent } else { p.border }))
            .bg(hsla(if active { p.accent } else { p.raised }))
            .text_color(hsla(if active { p.accent_text } else { p.text }))
            .text_size(px(T_CAPTION))
            .cursor_pointer()
            .hover(move |s| s.bg(hsla(if active { p.accent } else { p.hover })))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _e, _w, cx| on_click(this, cx)))
            .child(label)
    };

    let header_left = div()
        .hbox_center()
        .gap(px(4.0))
        .child(
            div()
                .text_size(px(T_CAPTION))
                .text_color(hsla(p.text_dim))
                .mr(px(4.0))
                .child("Hex / ASCII"),
        )
        .child(chip(
            "hex-mode-split",
            "Split",
            state.mode == SerialViewMode::Split,
            Box::new(|this, cx| this.set_hex_mode(SerialViewMode::Split, cx)),
        ))
        .child(chip(
            "hex-mode-only",
            "Hex only",
            state.mode == SerialViewMode::HexOnly,
            Box::new(|this, cx| this.set_hex_mode(SerialViewMode::HexOnly, cx)),
        ))
        .child(div().w(px(6.0)))
        .child(chip(
            "hex-filter-all",
            "All",
            filter == HexFilter::All,
            Box::new(|this, cx| this.set_hex_filter(HexFilter::All, cx)),
        ))
        .child(chip(
            "hex-filter-rx",
            "RX",
            filter == HexFilter::Rx,
            Box::new(|this, cx| this.set_hex_filter(HexFilter::Rx, cx)),
        ))
        .child(chip(
            "hex-filter-tx",
            "TX",
            filter == HexFilter::Tx,
            Box::new(|this, cx| this.set_hex_filter(HexFilter::Tx, cx)),
        ));

    let header_right = div()
        .hbox_center()
        .gap(px(4.0))
        .child(chip(
            "hex-follow",
            "Follow",
            state.follow,
            Box::new(|this, cx| this.toggle_hex_follow(cx)),
        ))
        .child(chip(
            "hex-copy",
            "Copy hex",
            false,
            Box::new(|this, cx| this.copy_hex_dump(cx)),
        ))
        .child(chip(
            "hex-clear",
            "Clear",
            false,
            Box::new(|this, cx| this.clear_hex_dump(cx)),
        ));

    let header = div()
        .id("serial-hex-header")
        .hbox_center()
        .justify_between()
        .flex_none()
        .w_full()
        .h(px(HEX_HEADER_HEIGHT))
        .px(px(8.0))
        .bg(hsla(p.panel))
        .border_t_1()
        .border_b_1()
        .border_color(hsla(p.border))
        .child(header_left)
        .child(header_right);

    let body: AnyElement = if count == 0 {
        div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex_items_center()
            .justify_center()
            .text_size(px(T_SMALL))
            .text_color(hsla(p.text_dim))
            .child("No wire bytes captured yet.")
            .into_any_element()
    } else {
        let tap_ref = tap.clone();
        let family = mono_family.clone();
        let rx_color = hsla(p.ok);
        let tx_color = hsla(p.accent_fg);
        let row_fg = hsla(p.text);
        let row_bg_alt = hsla(p.panel);
        let list = virtual_list(
            "serial-hex-rows",
            count,
            &state.scroll,
            pal,
            move |range, _window, _cx| {
                let Some(ref tap) = tap_ref else {
                    return Vec::new();
                };
                let rows = tap.snapshot_range(range.clone(), filter);
                rows.into_iter()
                    .enumerate()
                    .map(|(i, row)| {
                        let idx = range.start + i;
                        let line = format_hex_row(&row);
                        let dir_tag = &line[..2];
                        let rest = &line[2..];
                        let dir_col = match row.dir {
                            WireDir::Rx => rx_color,
                            WireDir::Tx => tx_color,
                        };
                        let mut el = div()
                            .id(("hex-row", idx))
                            .w_full()
                            .h(px(HEX_ROW_HEIGHT))
                            .px(px(8.0))
                            .hbox_center()
                            .font_family(family.clone())
                            .text_size(px(T_SMALL))
                            .whitespace_nowrap()
                            .overflow_hidden();
                        if !idx.is_multiple_of(2) {
                            el = el.bg(row_bg_alt);
                        }
                        el.child(
                            div()
                                .flex_none()
                                .text_color(dir_col)
                                .child(dir_tag.to_string()),
                        )
                        .child(div().flex_none().text_color(row_fg).child(rest.to_string()))
                        .into_any_element()
                    })
                    .collect()
            },
        );
        div()
            .id("serial-hex-body")
            .flex_1()
            .min_h_0()
            .w_full()
            .on_scroll_wheel(cx.listener(|this, ev: &gpui::ScrollWheelEvent, _w, cx| {
                // Scrolling upward pauses sticky Follow so the user can inspect older frames.
                let dy = match ev.delta {
                    gpui::ScrollDelta::Lines(p) => p.y,
                    gpui::ScrollDelta::Pixels(p) => f32::from(p.y),
                };
                if dy > 0.0 && this.hex_follow_active() {
                    this.pause_hex_follow(cx);
                }
            }))
            .child(list)
            .into_any_element()
    };

    div()
        .id("serial-hex-panel")
        .vbox()
        .w_full()
        .h_full()
        .min_h_0()
        .bg(hsla(p.bg))
        .child(header)
        .child(body)
        .into_any_element()
}
