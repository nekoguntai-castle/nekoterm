//! History, the Files place's tab (`View::Transfers`, stored as `transfers`): the transfers that
//! do not run any more (finished, skipped, failed, cancelled, interrupted), newest first, from
//! the ledger and the live lists. What runs is in the strips under the file lists, not here.
//! Rows offer Show in folder, Resume (interrupted), Retry (failed) and remove; the header has
//! Clear finished; chips filter by outcome when there is more than one kind; the list draws
//! `HISTORY_PAGE` rows at a time with "Show N more" below. The data and the row actions are
//! `TransfersData` and `transfers_view::row_actions`; this file only draws them narrow.

use crate::ui::scale::{R_CONTROL, T_CAPTION, T_SMALL};
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    AnyElement, AppContext, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement, IntoElement, KeyDownEvent, ListAlignment, ListState, ParentElement, Render,
    StatefulInteractiveElement, Styled, Subscription, WeakEntity, Window, div, list, px,
};
use nekoterm_store::TransferStatus;

use crate::root::Root;
use crate::transfers_data::TransfersData;
use crate::transfers_view::{
    HistoryView, RowAction, TransferFilter, UnifiedTransferRow, action_key, detail_line,
    history_counts, history_list, is_orphan, more_text, panel_detail_line, progress_fraction,
    small_btn, status_color,
};
use crate::ui::flex::LayoutExt;
use crate::ui::list::{SCROLLBAR_GUTTER, list_thumb_overlay, sync_list_state_keys};
use crate::ui::palette::{self, Palette, hsla, text_on};
use crate::ui::tooltip::chrome_tooltip;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransfersEvent {
    Escape,
}

/// Pure selection step over `len` drawn history rows (`delta`: `-1` for Up, `+1` for Down).
pub fn move_selection(current: Option<usize>, len: usize, delta: isize) -> Option<usize> {
    if len == 0 {
        return None;
    }
    match current {
        None => Some(if delta >= 0 { 0 } else { len - 1 }),
        Some(i) => Some((i as isize + delta).clamp(0, (len - 1) as isize) as usize),
    }
}

/// Pure clamp keeping `current` inside `0..len`, or `None` when the list is empty.
pub fn clamp_selection(current: Option<usize>, len: usize) -> Option<usize> {
    if len == 0 {
        None
    } else {
        current.map(|i| i.min(len - 1))
    }
}

/// Non-destructive action invoked by pressing Enter on a selected History row: prefers a primary
/// continuation action (`Resume`/`Retry`/`ResumeSaved`/`RetrySaved`), then `ShowInFolder`, and
/// never invokes destructive actions (`Remove`, `Cancel`) or `Pause`.
pub fn enter_action(offered: &[RowAction]) -> Option<RowAction> {
    offered
        .iter()
        .copied()
        .find(|a| a.is_primary())
        .or_else(|| {
            offered
                .iter()
                .copied()
                .find(|a| matches!(a, RowAction::ShowInFolder))
        })
}

pub struct TransfersPanel {
    data: Entity<TransfersData>,
    /// The chip and the rows drawn, shared with the window's root so they survive this panel
    /// being dropped while History is not drawn (`Root::history_view`).
    view: Rc<Cell<HistoryView>>,
    focus: FocusHandle,
    selected: Option<usize>,
    list_state: ListState,
    rendered_keys: Vec<(String, bool)>,
    _data_sub: Subscription,
}

impl EventEmitter<TransfersEvent> for TransfersPanel {}

impl Focusable for TransfersPanel {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl TransfersPanel {
    pub fn new(
        root: WeakEntity<Root>,
        initial_live: Vec<UnifiedTransferRow>,
        view: Rc<Cell<HistoryView>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let data = cx.new(|cx| TransfersData::new(root, initial_live, cx));
        let sub = cx.observe(&data, |this, _data, cx| {
            this.clamp_view(cx);
            cx.notify();
        });
        let mut panel = Self {
            data,
            view,
            focus: cx.focus_handle(),
            selected: None,
            list_state: ListState::new(0, ListAlignment::Top, px(200.0)),
            rendered_keys: Vec::new(),
            _data_sub: sub,
        };
        panel.clamp_view(cx);
        panel
    }

    pub fn has_focus(&self, window: &Window, cx: &gpui::App) -> bool {
        self.focus.contains_focused(window, cx)
    }

    pub fn owns_handle(&self, h: &FocusHandle, window: &Window) -> bool {
        *h == self.focus || self.focus.contains(h, window)
    }

    fn drawn_rows(&self, cx: &gpui::App) -> (Vec<(usize, UnifiedTransferRow)>, usize, bool) {
        let d = self.data.read(cx);
        let v = self.view.get();
        let (idx, more) = history_list(&d.merged, v.filter, v.limit);
        let rows: Vec<(usize, UnifiedTransferRow)> = idx
            .into_iter()
            .filter_map(|i| d.merged.get(i).map(|r| (i, r.clone())))
            .collect();
        (rows, more, d.loading)
    }

    fn row_has_progress_bar(row: &UnifiedTransferRow) -> bool {
        matches!(
            row.status,
            TransferStatus::Active | TransferStatus::Paused | TransferStatus::Interrupted
        ) && progress_fraction(row).is_some()
    }

    fn sync_list_state(&mut self, rows: &[(usize, UnifiedTransferRow)], more: usize) {
        let mut keys = Vec::with_capacity(rows.len() + usize::from(more > 0));
        for (_, row) in rows {
            keys.push((row.id.clone(), Self::row_has_progress_bar(row)));
        }
        if more > 0 {
            keys.push(("__tp_more__".to_string(), false));
        }
        sync_list_state_keys(&self.list_state, &self.rendered_keys, &keys);
        self.rendered_keys = keys;
    }

    /// The list changed: a page limit past what is listed now shrinks (`HistoryView::clamped`).
    fn clamp_view(&mut self, cx: &mut Context<Self>) {
        let v = self.view.get();
        let (n, drawn_len) = {
            let d = self.data.read(cx);
            let total = history_counts(&d.merged).of(v.filter);
            let clamped = v.clamped(total);
            let (idx, _) = history_list(&d.merged, clamped.filter, clamped.limit);
            (total, idx.len())
        };
        self.view.set(v.clamped(n));
        self.selected = clamp_selection(self.selected, drawn_len);
        let (rows, more, _) = self.drawn_rows(cx);
        self.sync_list_state(&rows, more);
    }

    fn on_key_down(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let m = ev.keystroke.modifiers;
        if m.control || m.alt || m.platform {
            return;
        }
        match ev.keystroke.key.as_str() {
            "up" if !m.shift => {
                let (rows, more, _) = self.drawn_rows(cx);
                self.sync_list_state(&rows, more);
                self.selected = move_selection(self.selected, rows.len(), -1);
                if let Some(pos) = self.selected {
                    self.list_state.scroll_to_reveal_item(pos);
                }
                cx.stop_propagation();
                cx.notify();
            }
            "down" if !m.shift => {
                let (rows, more, _) = self.drawn_rows(cx);
                self.sync_list_state(&rows, more);
                self.selected = move_selection(self.selected, rows.len(), 1);
                if let Some(pos) = self.selected {
                    self.list_state.scroll_to_reveal_item(pos);
                }
                cx.stop_propagation();
                cx.notify();
            }
            "enter" if !m.shift && !ev.is_held => {
                let (rows, _, _) = self.drawn_rows(cx);
                if let Some((_, row)) = self.selected.and_then(|pos| rows.get(pos)).cloned() {
                    let offered = self.data.read(cx).actions_of(&row);
                    if let Some(action) = enter_action(&offered) {
                        self.data
                            .update(cx, |d, cx| d.perform(action, &row, window, cx));
                    }
                    cx.stop_propagation();
                }
            }
            "escape" if !m.shift => {
                cx.stop_propagation();
                cx.emit(TransfersEvent::Escape);
            }
            _ => {}
        }
    }

    #[cfg(all(test, not(windows)))]
    pub fn view(&self) -> HistoryView {
        self.view.get()
    }

    /// The live rows changed somewhere (another window, a Files view): read them again.
    pub fn refresh_live(&mut self, cx: &mut Context<Self>) {
        self.data.update(cx, |d, cx| d.refresh_live(cx));
    }

    pub fn set_filter(&mut self, filter: TransferFilter, cx: &mut Context<Self>) {
        let v = self.view.get();
        if v.filter != filter {
            self.view.set(v.with_filter(filter));
            self.rendered_keys.clear();
            self.list_state.reset(0);
            self.clamp_view(cx);
            cx.notify();
        }
    }

    pub fn show_more(&mut self, cx: &mut Context<Self>) {
        self.view.set(self.view.get().more());
        let (rows, more, _) = self.drawn_rows(cx);
        self.sync_list_state(&rows, more);
        cx.notify();
    }

    /// The ids of the rows drawn now, in order, and how many more there are (tests).
    #[cfg(all(test, not(windows)))]
    pub fn drawn_ids(&self, cx: &gpui::App) -> (Vec<String>, usize) {
        let d = self.data.read(cx);
        let v = self.view.get();
        let (idx, more) = history_list(&d.merged, v.filter, v.limit);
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
        let summary_text = summary.panel_text();
        // Nothing to say and nothing to clear: no second row (no blank strip under the title).
        let show_second = !summary_text.is_empty() || can_clear;
        let mut second = div().hbox_center().justify_between().gap(px(6.0)).child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(T_CAPTION))
                .text_color(hsla(p.text_dim))
                .child(summary_text),
        );
        if can_clear {
            second = second.child(small_btn(
                ("tp-clear", 0),
                crate::files::CLEAR_FINISHED_LABEL,
                false,
                p,
                cx.listener(|this, _e, _w, cx| {
                    this.data.update(cx, |d, cx| d.clear_finished(cx));
                }),
            ));
        }
        let mut head = div()
            .flex_none()
            .vbox()
            .gap(px(4.0))
            .px(px(8.0))
            .py(px(6.0))
            .border_b_1()
            .border_color(hsla(p.border))
            .child(
                div()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.text))
                    .child("Transfer history"),
            )
            .children(show_second.then_some(second));
        let chips = counts.chips(self.view.get().filter);
        if !chips.is_empty() {
            let mut row = div().hbox().flex_wrap().items_center().gap(px(4.0));
            for f in chips {
                let selected = self.view.get().filter == f;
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
                        .rounded(px(R_CONTROL))
                        .bg(hsla(bg))
                        .hover(move |s| if selected { s } else { s.bg(hsla(hover_bg)) })
                        .text_size(px(T_CAPTION))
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

    #[allow(clippy::too_many_arguments)]
    fn render_row_el(
        pos: usize,
        idx: usize,
        row: &UnifiedTransferRow,
        selected: bool,
        data: &Entity<TransfersData>,
        me: &Entity<Self>,
        p: &Palette,
        cx: &gpui::App,
    ) -> AnyElement {
        // An orphan (`is_orphan`) in the colour of what waits, not of what runs.
        let color = if is_orphan(row.live.is_some(), row.status) {
            p.warn
        } else {
            status_color(row.status, p)
        };
        let mut actions = div().hbox_center().gap(px(3.0)).flex_none();
        let offered = data.read(cx).actions_of(row);
        for action in offered {
            let row = row.clone();
            let data_act = data.clone();
            actions = actions.child(small_btn(
                ("tp-action", action_key(&row.id, action)),
                action.label(),
                action.is_primary(),
                p,
                move |_e, window, cx| {
                    data_act.update(cx, |d, cx| d.perform(action, &row, window, cx));
                },
            ));
        }
        let first = div()
            .hbox_center()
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
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.text))
                    .child(row.name.clone()),
            )
            .child(actions);
        let mut col = div().vbox().gap(px(2.0)).w_full().child(first);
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
                .text_size(px(T_CAPTION))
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
        let me_click = me.clone();
        let mut el = div()
            .id(("tp-row", idx))
            .w_full()
            .pl(px(8.0))
            .pr(px(SCROLLBAR_GUTTER))
            .py(px(5.0))
            .border_b_1()
            .border_color(hsla(p.border))
            .tooltip(chrome_tooltip(tip, *p))
            .on_click(move |_e, window, cx| {
                me_click.update(cx, |this, cx| {
                    window.focus(&this.focus);
                    this.selected = Some(pos);
                    cx.notify();
                });
            })
            .child(col);
        if selected {
            el = el.bg(hsla(p.selected));
        }
        el.into_any_element()
    }
}

impl Render for TransfersPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        let focused = self.has_focus(window, cx);
        let (rows, more, loading) = self.drawn_rows(cx);
        self.selected = clamp_selection(self.selected, rows.len());
        self.sync_list_state(&rows, more);
        let list_area = if rows.is_empty() {
            div()
                .id("transfers-panel-list")
                .flex_1()
                .min_h(px(0.0))
                .vbox()
                .child(
                    div()
                        .px(px(8.0))
                        .py(px(10.0))
                        .text_size(px(T_SMALL))
                        .text_color(hsla(p.text_dim))
                        .child(if loading {
                            "Loading transfers..."
                        } else {
                            self.view.get().filter.empty_text()
                        }),
                )
        } else {
            let rows_arc = Arc::new(rows);
            let data = self.data.clone();
            let me = cx.entity();
            let selected = self.selected;
            let list_el = list(self.list_state.clone(), move |ix, _w, cx| {
                if let Some((idx, row)) = rows_arc.get(ix) {
                    TransfersPanel::render_row_el(
                        ix,
                        *idx,
                        row,
                        selected == Some(ix),
                        &data,
                        &me,
                        &p,
                        cx,
                    )
                } else if more > 0 && ix == rows_arc.len() {
                    let hover = p.hover;
                    let me_more = me.clone();
                    div()
                        .id("tp-more")
                        .debug_selector(|| "history-show-more".to_string())
                        .w_full()
                        .px(px(8.0))
                        .py(px(4.0))
                        .text_size(px(T_CAPTION))
                        .text_color(hsla(p.accent_fg))
                        .hover(move |s| s.bg(hsla(hover)))
                        .cursor_pointer()
                        .on_click(move |_e, _w, cx| {
                            me_more.update(cx, |this, cx| this.show_more(cx));
                        })
                        .child(more_text(more))
                        .into_any_element()
                } else {
                    div().into_any_element()
                }
            })
            .size_full();
            div()
                .id("transfers-panel-list")
                .relative()
                .flex_1()
                .min_h(px(0.0))
                .w_full()
                .child(list_el)
                .child(list_thumb_overlay(self.list_state.clone(), p))
        };
        let mut root = div()
            .id("transfers-panel")
            .track_focus(&self.focus)
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(|this, _e, window, _| {
                    window.focus(&this.focus);
                }),
            )
            .on_key_down(cx.listener(Self::on_key_down))
            .size_full()
            .vbox()
            // Docked in a side area that is filled with the chrome step: none of its own while the
            // chrome is see-through, so the two do not add up (a window of its own fills it solid).
            .bg(p.chrome_inner(p.panel))
            .child(self.header(&p, cx))
            .children(crate::lasting_status::ledger_line(cx).map(|line| {
                div()
                    .id("history-ledger-write-failed")
                    .px(px(8.0))
                    .py(px(4.0))
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(p.danger))
                    .child(line)
            }))
            .child(list_area);
        if focused {
            root = root.border_1().border_color(hsla(p.accent));
        }
        root
    }
}

#[cfg(test)]
mod selection_tests {
    use super::*;

    #[test]
    fn selection_movement_and_clamping_stay_in_bounds() {
        assert_eq!(move_selection(None, 0, 1), None);
        assert_eq!(move_selection(None, 0, -1), None);
        assert_eq!(move_selection(None, 3, 1), Some(0));
        assert_eq!(move_selection(None, 3, -1), Some(2));
        assert_eq!(move_selection(Some(0), 3, -1), Some(0));
        assert_eq!(move_selection(Some(0), 3, 1), Some(1));
        assert_eq!(move_selection(Some(2), 3, 1), Some(2));
        assert_eq!(clamp_selection(Some(5), 3), Some(2));
        assert_eq!(clamp_selection(Some(0), 0), None);
        assert_eq!(clamp_selection(None, 3), None);
    }

    #[test]
    fn enter_action_never_triggers_destructive_remove_or_cancel() {
        assert_eq!(enter_action(&[]), None);
        assert_eq!(enter_action(&[RowAction::Remove]), None);
        assert_eq!(enter_action(&[RowAction::Cancel, RowAction::Remove]), None);
        assert_eq!(enter_action(&[RowAction::Pause, RowAction::Cancel]), None);
        assert_eq!(
            enter_action(&[RowAction::ShowInFolder, RowAction::Remove]),
            Some(RowAction::ShowInFolder)
        );
        assert_eq!(
            enter_action(&[
                RowAction::ShowInFolder,
                RowAction::RetrySaved,
                RowAction::Remove
            ]),
            Some(RowAction::RetrySaved)
        );
        assert_eq!(
            enter_action(&[RowAction::ResumeSaved, RowAction::Remove]),
            Some(RowAction::ResumeSaved)
        );
        assert_eq!(
            enter_action(&[RowAction::Resume, RowAction::Cancel]),
            Some(RowAction::Resume)
        );
        assert_eq!(
            enter_action(&[RowAction::Retry, RowAction::Remove]),
            Some(RowAction::Retry)
        );
    }
}

#[cfg(all(test, not(windows)))]
mod gpui_tests {
    use super::*;
    use crate::transfers_view::HISTORY_PAGE;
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

    /// `r` with a live handle in this process (an in-band one: no app needed to make it).
    fn here(mut r: UnifiedTransferRow) -> UnifiedTransferRow {
        r.live = Some(crate::transfers_view::LiveSource::Inband {
            term: WeakEntity::new_invalid(),
            cancelling: false,
        });
        r
    }

    fn panel_with(
        rows: Vec<UnifiedTransferRow>,
        view: Rc<Cell<HistoryView>>,
        cx: &mut TestAppContext,
    ) -> Entity<TransfersPanel> {
        cx.new(|cx| TransfersPanel::new(WeakEntity::new_invalid(), rows, view, cx))
    }

    /// History lists what does not run here; a running row shows there once it finished. A
    /// ledger row marked active that nothing here runs (an orphan) is listed too.
    #[gpui::test]
    fn a_finished_row_appears_in_history(cx: &mut TestAppContext) {
        let panel = panel_with(
            vec![
                here(row("run", TransferStatus::Active, 5)),
                row("done", TransferStatus::Completed, 3),
                row("orphan", TransferStatus::Active, 1),
            ],
            Rc::default(),
            cx,
        );
        cx.run_until_parked();
        panel.read_with(cx, |p, cx| {
            assert_eq!(
                p.drawn_ids(cx),
                (vec!["orphan".to_string(), "done".to_string()], 0),
                "the running row is in the strips; the orphan waits first"
            );
        });
        let data = panel.read_with(cx, |p, _| p.data().clone());
        data.update(cx, |d, cx| {
            d.set_live_rows(
                vec![
                    here(row("run", TransferStatus::Completed, 6)),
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

    /// Review finding: History redrew four times a second while anything ran, though it draws
    /// none of the running rows. It has no clock now: a running row changes nothing until a
    /// change notification comes.
    #[gpui::test]
    fn history_does_not_tick_while_something_runs(cx: &mut TestAppContext) {
        let panel = panel_with(
            vec![here(row("run", TransferStatus::Active, 5))],
            Rc::default(),
            cx,
        );
        let data = panel.read_with(cx, |p, _| p.data().clone());
        let notified = Rc::new(Cell::new(0usize));
        let n = notified.clone();
        cx.update(|cx| cx.observe(&data, move |_, _| n.set(n.get() + 1)).detach());
        cx.run_until_parked();
        let before = notified.get();
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(10));
        cx.run_until_parked();
        assert_eq!(notified.get(), before, "no notification without a change");
    }

    /// Review finding: the page limit never came back when the list shrank, so a later burst
    /// was drawn whole. It shrinks to the pages the list needs.
    #[gpui::test]
    fn the_page_limit_shrinks_with_the_list(cx: &mut TestAppContext) {
        let many: Vec<UnifiedTransferRow> = (0..HISTORY_PAGE * 2 + 3)
            .map(|i| row(&format!("d{i}"), TransferStatus::Completed, i as i64))
            .collect();
        let panel = panel_with(many.clone(), Rc::default(), cx);
        panel.update(cx, |p, cx| {
            p.show_more(cx);
            p.show_more(cx);
        });
        assert_eq!(panel.read_with(cx, |p, _| p.view().limit), HISTORY_PAGE * 3);
        let data = panel.read_with(cx, |p, _| p.data().clone());
        data.update(cx, |d, cx| d.set_live_rows(many[..3].to_vec(), cx));
        cx.run_until_parked();
        assert_eq!(panel.read_with(cx, |p, _| p.view().limit), HISTORY_PAGE);
        data.update(cx, |d, cx| d.set_live_rows(many.clone(), cx));
        cx.run_until_parked();
        panel.read_with(cx, |p, cx| {
            let (ids, more) = p.drawn_ids(cx);
            assert_eq!((ids.len(), more), (HISTORY_PAGE, HISTORY_PAGE + 3));
        });
    }

    /// Review finding: the chip and the page went back to All and one page whenever History
    /// was rebuilt (a tab switch drops it). They live with the window's root now.
    #[gpui::test]
    fn the_chip_and_page_survive_a_rebuild(cx: &mut TestAppContext) {
        let mut rows: Vec<UnifiedTransferRow> = (0..HISTORY_PAGE * 2)
            .map(|i| row(&format!("d{i}"), TransferStatus::Completed, i as i64))
            .collect();
        rows.push(row("bad", TransferStatus::Failed, 1));
        let shared: Rc<Cell<HistoryView>> = Rc::default();
        let first = panel_with(rows.clone(), shared.clone(), cx);
        first.update(cx, |p, cx| p.show_more(cx));
        drop(first);
        cx.run_until_parked();
        let second = panel_with(rows.clone(), shared.clone(), cx);
        assert_eq!(
            second.read_with(cx, |p, _| p.view().limit),
            HISTORY_PAGE * 2
        );
        second.update(cx, |p, cx| p.set_filter(TransferFilter::Failed, cx));
        drop(second);
        let third = panel_with(rows, shared, cx);
        third.read_with(cx, |p, cx| {
            assert_eq!(p.view().filter, TransferFilter::Failed);
            assert_eq!(p.drawn_ids(cx), (vec!["bad".to_string()], 0));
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
        let (panel, cx): (_, &mut gpui::VisualTestContext) = cx.add_window_view(move |_, cx| {
            TransfersPanel::new(WeakEntity::new_invalid(), rows, Rc::default(), cx)
        });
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
            assert_eq!(p.list_state.item_count(), HISTORY_PAGE + 6);
        });
    }

    #[gpui::test]
    fn list_state_stays_in_sync_across_filter_show_more_and_keyboard_navigation(
        cx: &mut TestAppContext,
    ) {
        let mut rows: Vec<UnifiedTransferRow> = (0..HISTORY_PAGE + 5)
            .map(|i| row(&format!("d{i}"), TransferStatus::Completed, i as i64))
            .collect();
        rows.push(row("bad", TransferStatus::Failed, 1));
        let panel = panel_with(rows, Rc::default(), cx);
        cx.run_until_parked();

        // First page + "Show more" item.
        panel.read_with(cx, |p, _| {
            assert_eq!(p.list_state.item_count(), HISTORY_PAGE + 1);
        });

        // Filtering to Failed leaves 1 row and no "Show more".
        panel.update(cx, |p, cx| p.set_filter(TransferFilter::Failed, cx));
        panel.read_with(cx, |p, _| {
            assert_eq!(p.list_state.item_count(), 1);
        });

        // Back to All and show_more reveals all rows without a trailing "Show more".
        panel.update(cx, |p, cx| {
            p.set_filter(TransferFilter::All, cx);
            p.show_more(cx);
        });
        panel.read_with(cx, |p, _| {
            assert_eq!(p.list_state.item_count(), HISTORY_PAGE + 6);
        });
    }

    #[gpui::test]
    fn list_state_preserves_scroll_on_top_mutation_and_prepend(cx: &mut TestAppContext) {
        let initial: Vec<UnifiedTransferRow> = (0..15)
            .map(|i| row(&format!("r{i}"), TransferStatus::Completed, i as i64 + 1))
            .collect();
        let panel = panel_with(initial.clone(), Rc::default(), cx);
        cx.run_until_parked();

        panel.update(cx, |p, _| {
            assert_eq!(p.list_state.item_count(), 15);
            p.list_state.scroll_to(gpui::ListOffset {
                item_ix: 10,
                offset_in_item: px(0.0),
            });
            assert_eq!(p.list_state.logical_scroll_top().item_ix, 10);
        });

        let data = panel.read_with(cx, |p, _| p.data().clone());

        // Mutating top row (newest: r14) in place so its progress-bar key flips keeps scroll at 10.
        let mut mutated = initial.clone();
        mutated[14].status = TransferStatus::Interrupted;
        data.update(cx, |d, cx| d.set_live_rows(mutated.clone(), cx));
        cx.run_until_parked();
        panel.read_with(cx, |p, _| {
            assert_eq!(p.list_state.item_count(), 15);
            assert_eq!(p.list_state.logical_scroll_top().item_ix, 10);
        });

        // Prepending a newer finished row shifts scroll top from 10 to 11.
        mutated.push(row("r_new", TransferStatus::Completed, 100));
        data.update(cx, |d, cx| d.set_live_rows(mutated, cx));
        cx.run_until_parked();
        panel.read_with(cx, |p, _| {
            assert_eq!(p.list_state.item_count(), 16);
            assert_eq!(p.list_state.logical_scroll_top().item_ix, 11);
        });
    }
}
