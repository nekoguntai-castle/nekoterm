//! History, the Files place's tab (`View::Transfers`, stored as `transfers`): the transfers that
//! do not run any more (finished, skipped, failed, cancelled, interrupted), newest first, from
//! the ledger and the live lists. What runs is in the strips under the file lists, not here.
//! Rows offer Show in folder, Resume (interrupted), Retry (failed) and remove; the header has
//! Clear finished; chips filter by outcome when there is more than one kind; the list draws
//! `HISTORY_PAGE` rows at a time with "Show N more" below. The data and the row actions are
//! `TransfersData` and `transfers_view::row_actions`; this file only draws them narrow.

use gpui::{
    AnyElement, AppContext, Context, Entity, InteractiveElement, IntoElement, ParentElement,
    Render, StatefulInteractiveElement, Styled, Subscription, WeakEntity, Window, div, px,
};
use nekoterm_store::TransferStatus;

use crate::root::Root;
use crate::transfers_data::TransfersData;
use crate::transfers_view::{
    HISTORY_PAGE, TransferFilter, UnifiedTransferRow, action_key, detail_line, history_counts,
    history_list, more_text, panel_detail_line, progress_fraction, small_btn, status_color,
};
use crate::ui::palette::{self, Palette, hsla, text_on};
use crate::ui::tooltip::chrome_tooltip;

pub struct TransfersPanel {
    data: Entity<TransfersData>,
    filter: TransferFilter,
    /// How many rows of the filtered list are drawn (a multiple of `HISTORY_PAGE`); back to one
    /// page when the chip changes.
    limit: usize,
    _data_sub: Subscription,
}

impl TransfersPanel {
    pub fn new(
        root: WeakEntity<Root>,
        initial_live: Vec<UnifiedTransferRow>,
        cx: &mut Context<Self>,
    ) -> Self {
        let data = cx.new(|cx| TransfersData::new(root, initial_live, cx));
        let sub = cx.observe(&data, |_this, _data, cx| cx.notify());
        Self {
            data,
            filter: TransferFilter::All,
            limit: HISTORY_PAGE,
            _data_sub: sub,
        }
    }

    /// The live rows changed somewhere (another window, a Files view): read them again.
    pub fn refresh_live(&mut self, cx: &mut Context<Self>) {
        self.data.update(cx, |d, cx| d.refresh_live(cx));
    }

    pub fn set_filter(&mut self, filter: TransferFilter, cx: &mut Context<Self>) {
        if self.filter != filter {
            self.filter = filter;
            self.limit = HISTORY_PAGE;
            cx.notify();
        }
    }

    pub fn show_more(&mut self, cx: &mut Context<Self>) {
        self.limit = self.limit.saturating_add(HISTORY_PAGE);
        cx.notify();
    }

    /// The ids of the rows drawn now, in order, and how many more there are (tests).
    #[cfg(all(test, not(windows)))]
    pub fn drawn_ids(&self, cx: &gpui::App) -> (Vec<String>, usize) {
        let d = self.data.read(cx);
        let (idx, more) = history_list(&d.merged, self.filter, self.limit);
        (idx.iter().map(|&i| d.merged[i].id.clone()).collect(), more)
    }

    #[cfg(all(test, not(windows)))]
    pub fn data(&self) -> &Entity<TransfersData> {
        &self.data
    }

    fn header(&self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let (summary, can_clear, counts) = {
            let d = self.data.read(cx);
            (d.summary, d.has_clearable(), history_counts(&d.merged))
        };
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
        let mut head = div()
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
                    .text_size(px(12.0))
                    .text_color(hsla(p.text))
                    .child("History"),
            )
            .child(second);
        let chips = counts.chips(self.filter);
        if !chips.is_empty() {
            let mut row = div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(4.0));
            for f in chips {
                let selected = self.filter == f;
                let (bg, fg) = if selected {
                    (p.accent, text_on(p.accent))
                } else {
                    (p.hover, p.text_dim)
                };
                let hover_bg = p.border;
                row = row.child(
                    div()
                        .id(("tp-chip", f as usize))
                        .debug_selector(move || format!("history-chip-{}", f.label()))
                        .px(px(6.0))
                        .py(px(1.0))
                        .rounded(px(4.0))
                        .bg(hsla(bg))
                        .hover(move |s| if selected { s } else { s.bg(hsla(hover_bg)) })
                        .text_size(px(11.0))
                        .text_color(hsla(fg))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _e, _w, cx| this.set_filter(f, cx)))
                        .child(format!("{} {}", f.label(), counts.of(f))),
                );
            }
            head = head.child(row);
        }
        head.into_any_element()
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
        let (rows, more, loading) = {
            let d = self.data.read(cx);
            let (idx, more) = history_list(&d.merged, self.filter, self.limit);
            let rows: Vec<(usize, UnifiedTransferRow)> = idx
                .into_iter()
                .filter_map(|i| d.merged.get(i).map(|r| (i, r.clone())))
                .collect();
            (rows, more, d.loading)
        };
        let mut list = div()
            .id("transfers-panel-list")
            .flex_1()
            .min_h(px(0.0))
            .overflow_y_scroll()
            .flex()
            .flex_col();
        if rows.is_empty() {
            list = list.child(
                div()
                    .px(px(8.0))
                    .py(px(10.0))
                    .text_size(px(12.0))
                    .text_color(hsla(p.text_dim))
                    .child(if loading {
                        "Loading transfers..."
                    } else {
                        self.filter.empty_text()
                    }),
            );
        }
        for (i, row) in &rows {
            list = list.child(self.render_row(*i, row, &p, cx));
        }
        if more > 0 {
            let hover = p.hover;
            list = list.child(
                div()
                    .id("tp-more")
                    .debug_selector(|| "history-show-more".to_string())
                    .w_full()
                    .px(px(8.0))
                    .py(px(4.0))
                    .text_size(px(11.0))
                    .text_color(hsla(p.accent_fg))
                    .hover(move |s| s.bg(hsla(hover)))
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _e, _w, cx| this.show_more(cx)))
                    .child(more_text(more)),
            );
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

#[cfg(all(test, not(windows)))]
mod gpui_tests {
    use super::*;
    use gpui::TestAppContext;
    use nekoterm_store::{TransferDirection, TransferLedgerEntry, TransferProtocol};

    fn row(id: &str, status: TransferStatus, at: i64) -> UnifiedTransferRow {
        crate::transfers_view::row_from_ledger(&TransferLedgerEntry {
            id: id.into(),
            protocol: TransferProtocol::Sftp,
            direction: TransferDirection::Download,
            host_key: String::new(),
            host_label: "srv.example".into(),
            name: format!("{id}.bin"),
            local_path: format!("/tmp/{id}.bin"),
            remote_path: format!("/srv/{id}.bin"),
            total_bytes: Some(1000),
            done_bytes: 400,
            checkpoint_acked: 0,
            is_dir: false,
            status,
            error_text: String::new(),
            partial_name: String::new(),
            local_dev: None,
            local_ino: None,
            write_seq: 0,
            created_at: at,
            updated_at: at,
        })
    }

    /// History lists what finished, not what runs; a running row shows there once it finished.
    #[gpui::test]
    fn a_finished_row_appears_in_history(cx: &mut TestAppContext) {
        let (panel, cx): (_, &mut gpui::VisualTestContext) = cx.add_window_view(|_, cx| {
            TransfersPanel::new(
                WeakEntity::new_invalid(),
                vec![
                    row("run", TransferStatus::Active, 5),
                    row("done", TransferStatus::Completed, 3),
                ],
                cx,
            )
        });
        cx.run_until_parked();
        panel.read_with(cx, |p, cx| {
            assert_eq!(p.drawn_ids(cx), (vec!["done".to_string()], 0));
        });
        let data = panel.read_with(cx, |p, _| p.data().clone());
        data.update(cx, |d, cx| {
            d.set_live_rows(
                vec![
                    row("run", TransferStatus::Completed, 6),
                    row("done", TransferStatus::Completed, 3),
                ],
                cx,
            )
        });
        cx.run_until_parked();
        panel.read_with(cx, |p, cx| {
            assert_eq!(
                p.drawn_ids(cx),
                (vec!["run".to_string(), "done".to_string()], 0)
            );
        });
    }

    /// The chips filter by outcome, and "Show N more" reaches past the first page (the whole
    /// ledger can be seen without a separate window).
    #[gpui::test]
    fn chips_filter_and_show_more_reaches_every_row(cx: &mut TestAppContext) {
        let mut rows: Vec<UnifiedTransferRow> = (0..HISTORY_PAGE + 5)
            .map(|i| row(&format!("d{i}"), TransferStatus::Completed, i as i64))
            .collect();
        rows.push(row("bad", TransferStatus::Failed, 1));
        let (panel, cx): (_, &mut gpui::VisualTestContext) = cx
            .add_window_view(move |_, cx| TransfersPanel::new(WeakEntity::new_invalid(), rows, cx));
        // Tall enough that "Show more" is on screen under the first page.
        cx.simulate_resize(gpui::size(px(300.0), px(6000.0)));
        cx.run_until_parked();
        cx.update(|w, _| w.refresh());
        cx.run_until_parked();
        panel.read_with(cx, |p, cx| {
            let (ids, more) = p.drawn_ids(cx);
            assert_eq!((ids.len(), more), (HISTORY_PAGE, 6));
        });
        let failed = cx
            .debug_bounds("history-chip-Failed")
            .expect("the Failed chip is drawn");
        cx.simulate_click(failed.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        panel.read_with(cx, |p, cx| {
            assert_eq!(p.drawn_ids(cx), (vec!["bad".to_string()], 0));
        });
        panel.update(cx, |p, cx| p.set_filter(TransferFilter::All, cx));
        cx.update(|w, _| w.refresh());
        cx.run_until_parked();
        let more = cx
            .debug_bounds("history-show-more")
            .expect("Show more is drawn");
        cx.simulate_click(more.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        panel.read_with(cx, |p, cx| {
            let (ids, more) = p.drawn_ids(cx);
            assert_eq!((ids.len(), more), (HISTORY_PAGE + 6, 0));
        });
    }
}
