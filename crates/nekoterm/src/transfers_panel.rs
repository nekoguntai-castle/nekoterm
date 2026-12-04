//! The Transfers view of the left panel: a compact list of what runs (name, direction, host,
//! progress, rate, Pause / Resume / Cancel) and the recent finished, failed and interrupted ones
//! from the ledger (Resume / Retry, remove, Clear finished), with a button that opens the full
//! Transfers window. The data and the row actions are the ones of the window (`TransfersData`,
//! `transfers_view::row_actions`); this file only draws them narrow, one or two lines a row.

use gpui::{
    AnyElement, AppContext, Context, Entity, InteractiveElement, IntoElement, ParentElement,
    Render, StatefulInteractiveElement, Styled, Subscription, WeakEntity, Window, div, px,
};
use nekoterm_store::TransferStatus;

use crate::root::Root;
use crate::transfers_data::TransfersData;
use crate::transfers_view::{
    PanelItem, UnifiedTransferRow, action_key, detail_line, more_text, panel_detail_line,
    panel_items, progress_fraction, small_btn, status_color,
};
use crate::ui::palette::{self, Palette, hsla};
use crate::ui::tooltip::chrome_tooltip;

pub struct TransfersPanel {
    root: WeakEntity<Root>,
    data: Entity<TransfersData>,
    _data_sub: Subscription,
}

impl TransfersPanel {
    pub fn new(
        root: WeakEntity<Root>,
        initial_live: Vec<UnifiedTransferRow>,
        cx: &mut Context<Self>,
    ) -> Self {
        let weak = root.clone();
        let data = cx.new(|cx| TransfersData::new(weak, initial_live, cx));
        let sub = cx.observe(&data, |_this, _data, cx| cx.notify());
        Self {
            root,
            data,
            _data_sub: sub,
        }
    }

    /// The live rows changed somewhere (another window, a Files view): read them again.
    pub fn refresh_live(&mut self, cx: &mut Context<Self>) {
        self.data.update(cx, |d, cx| d.refresh_live(cx));
    }

    fn header(&self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let (summary, can_clear) = {
            let d = self.data.read(cx);
            (d.summary, d.has_clearable())
        };
        let root = self.root.clone();
        let mut second = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(6.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(px(11.0))
                    .text_color(hsla(p.text_dim))
                    .child(summary.panel_text()),
            );
        if can_clear {
            second = second.child(small_btn(
                ("tp-clear", 0),
                "Clear finished",
                false,
                p,
                cx.listener(|this, _e, _w, cx| {
                    this.data.update(cx, |d, cx| d.clear_finished(cx));
                }),
            ));
        }
        div()
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .px(px(8.0))
            .py(px(6.0))
            .border_b_1()
            .border_color(hsla(p.border))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(hsla(p.text))
                            .child("History"),
                    )
                    .child(small_btn(
                        ("tp-window", 0),
                        "Open history window",
                        false,
                        p,
                        cx.listener(move |_this, _e, window, cx| {
                            if let Some(r) = root.upgrade() {
                                r.update(cx, |r, cx| r.open_transfers_window(window, cx));
                            }
                        }),
                    )),
            )
            .child(second)
            .into_any_element()
    }

    fn render_row(
        &self,
        idx: usize,
        row: &UnifiedTransferRow,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let color = status_color(row.status, p);
        let mut actions = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(3.0))
            .flex_none();
        let offered = self.data.read(cx).actions_of(row);
        for action in offered {
            let row = row.clone();
            actions = actions.child(small_btn(
                ("tp-action", action_key(&row.id, action)),
                action.label(),
                action.is_primary(),
                p,
                cx.listener(move |this, _e, window, cx| {
                    this.data
                        .update(cx, |d, cx| d.perform(action, &row, window, cx));
                }),
            ));
        }
        let first = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .w_full()
            .child(
                div()
                    .flex_none()
                    .text_color(hsla(color))
                    .text_size(px(12.0))
                    .child(row.direction.arrow()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(px(12.0))
                    .text_color(hsla(p.text))
                    .child(row.name.clone()),
            )
            .child(actions);
        let mut col = div().flex().flex_col().gap(px(2.0)).w_full().child(first);
        if matches!(
            row.status,
            TransferStatus::Active | TransferStatus::Paused | TransferStatus::Interrupted
        ) && let Some(frac) = progress_fraction(row)
        {
            col = col.child(
                div()
                    .w_full()
                    .h(px(3.0))
                    .rounded(px(2.0))
                    .bg(hsla(p.border))
                    .overflow_hidden()
                    .child(div().h_full().w(gpui::relative(frac)).bg(hsla(color))),
            );
        }
        col = col.child(
            div()
                .w_full()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(11.0))
                .text_color(if row.status == TransferStatus::Failed {
                    hsla(p.danger)
                } else {
                    hsla(p.text_dim)
                })
                .child(panel_detail_line(row)),
        );
        // The whole of it, for what the ellipsis cuts off.
        let mut tip = row.name.clone();
        if !row.host_label.is_empty() {
            tip.push('\n');
            tip.push_str(&row.host_label);
        }
        tip.push('\n');
        tip.push_str(&detail_line(row));
        div()
            .id(("tp-row", idx))
            .w_full()
            .px(px(8.0))
            .py(px(5.0))
            .border_b_1()
            .border_color(hsla(p.border))
            .tooltip(chrome_tooltip(tip, *p))
            .child(col)
            .into_any_element()
    }
}

impl Render for TransfersPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        let (items, loading) = {
            let d = self.data.read(cx);
            let items: Vec<(PanelItem, Option<UnifiedTransferRow>)> = panel_items(&d.merged)
                .into_iter()
                .map(|it| match it {
                    PanelItem::Row(i) => (it, d.merged.get(i).cloned()),
                    other => (other, None),
                })
                .collect();
            (items, d.loading)
        };
        let mut list = div()
            .id("transfers-panel-list")
            .flex_1()
            .min_h(px(0.0))
            .overflow_y_scroll()
            .flex()
            .flex_col();
        if items.is_empty() {
            list = list.child(
                div()
                    .px(px(8.0))
                    .py(px(10.0))
                    .text_size(px(12.0))
                    .text_color(hsla(p.text_dim))
                    .child(if loading {
                        "Loading transfers..."
                    } else {
                        "No file transfers yet."
                    }),
            );
        }
        for (item, row) in items {
            match item {
                PanelItem::Header { title, count } => {
                    list = list.child(
                        div()
                            .w_full()
                            .px(px(8.0))
                            .py(px(3.0))
                            .bg(hsla(p.hover))
                            .text_size(px(11.0))
                            .text_color(hsla(p.text_dim))
                            .child(format!("{title} ({count})")),
                    );
                }
                PanelItem::Row(i) => {
                    if let Some(row) = &row {
                        list = list.child(self.render_row(i, row, &p, cx));
                    }
                }
                PanelItem::More(n) => {
                    list = list.child(
                        div()
                            .w_full()
                            .px(px(8.0))
                            .py(px(4.0))
                            .text_size(px(11.0))
                            .text_color(hsla(p.text_dim))
                            .child(more_text(n)),
                    );
                }
            }
        }
        div()
            .id("transfers-panel")
            .size_full()
            .flex()
            .flex_col()
            .bg(hsla(p.panel))
            .child(self.header(&p, cx))
            .child(list)
    }
}
