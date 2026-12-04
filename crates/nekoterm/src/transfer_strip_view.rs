//! The transfer strip drawn at the bottom of a docked file list (This computer, Server): the
//! window's transfers whose recorded route is that list (`transfer_strip`), one or two lines a
//! row with Pause / Resume / Cancel / Retry (the Transfers view's row actions) and an x on a row
//! that does not run any more. It takes no space when it has nothing to show.
//!
//! [`StripData`] is the window's one copy of what the strips hold. It looks at the window's live
//! transfers when the root says they changed and every 250 ms while one runs or a finished one
//! is waiting to leave, whether or not a strip is on screen. Each list draws its own
//! [`TransferStrip`], which only filters and draws.

use std::collections::HashSet;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, App, Context, Entity, InteractiveElement, IntoElement, ParentElement, Render,
    StatefulInteractiveElement, Styled, Subscription, Task, WeakEntity, Window, div, px,
};
use nekoterm_store::TransferStatus;

use crate::root::Root;
use crate::transfer_strip::{
    Gone, Placement, STRIP_ROWS, Seen, StripList, StripState, Tracked, is_running, layout,
};
use crate::transfers_view::{
    LiveSource, RowAction, UnifiedTransferRow, action_key, detail_line, panel_detail_line,
    progress_fraction, row_actions, small_btn, status_color,
};
use crate::ui::palette::{self, Palette, hsla};
use crate::ui::panes::PaneId;
use crate::ui::tooltip::chrome_tooltip;

/// How often the live transfers are looked at while one runs.
const TICK: Duration = Duration::from_millis(250);

/// One live transfer of the window, with where it belongs.
#[derive(Clone)]
pub struct StripRow {
    pub row: UnifiedTransferRow,
    pub place: Placement,
}

/// What a look at the window finds: its live transfers and its open panes.
#[derive(Clone, Default)]
pub struct StripLook {
    pub rows: Vec<StripRow>,
    pub alive: HashSet<PaneId>,
}

/// Where the looks come from (the window's root; a fixed list in tests). None: the window is gone.
pub type StripSource = Rc<dyn Fn(&App) -> Option<StripLook>>;

/// What became of a held transfer that is not live any more: an in-band transfer's terminal says
/// how it ended (its live row goes when it ends). An SFTP row goes only when it is cleared from its
/// browser (Clear, Clear finished) or the browser closes: it leaves the strip too.
fn gone_of(t: &Tracked<UnifiedTransferRow>, cx: &App) -> Gone {
    match &t.row.live {
        Some(LiveSource::Inband { term, .. }) => term
            .upgrade()
            .and_then(|tv| tv.read(cx).inband_outcome())
            .map_or(Gone::Dropped, Gone::Ended),
        _ => Gone::Dropped,
    }
}

pub struct StripData {
    source: StripSource,
    state: StripState<UnifiedTransferRow>,
    alive: HashSet<PaneId>,
    _tick: Option<Task<()>>,
}

impl StripData {
    pub fn new(source: StripSource) -> Self {
        StripData {
            source,
            state: StripState::default(),
            alive: HashSet::new(),
            _tick: None,
        }
    }

    /// The window's own transfers, from its root.
    pub fn for_root(root: WeakEntity<Root>) -> Self {
        Self::new(Rc::new(move |cx: &App| {
            root.upgrade().map(|r| r.read(cx).strip_look(cx))
        }))
    }

    /// The transfers changed (or may have): look again, and keep looking while it matters.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.look(cx);
        self.ensure_tick(cx);
    }

    fn look(&mut self, cx: &mut Context<Self>) {
        let now = cx.background_executor().now();
        let Some(found) = (self.source)(cx) else {
            return;
        };
        self.alive = found.alive;
        let seen: Vec<Seen<UnifiedTransferRow>> = found
            .rows
            .into_iter()
            .map(|r| Seen {
                id: r.row.id.clone(),
                status: r.row.status,
                place: r.place,
                row: r.row,
            })
            .collect();
        let app: &App = cx;
        self.state.observe(now, seen, |t| gone_of(t, app));
        cx.notify();
    }

    /// How long until the next look is needed: soon while something runs, at the next leave time
    /// otherwise; None when nothing waits.
    fn wait(&self, now: Instant) -> Option<Duration> {
        let until_leave = self
            .state
            .next_leave()
            .map(|t| t.saturating_duration_since(now));
        if self.state.any_running() {
            Some(until_leave.map_or(TICK, |d| d.min(TICK)))
        } else {
            until_leave
        }
    }

    fn ensure_tick(&mut self, cx: &mut Context<Self>) {
        if self._tick.is_some() {
            return;
        }
        if self.wait(cx.background_executor().now()).is_none() {
            return;
        }
        self._tick = Some(cx.spawn(async move |this, cx| {
            loop {
                let wait = this
                    .update(cx, |d, cx| {
                        let w = d.wait(cx.background_executor().now());
                        if w.is_none() {
                            d._tick = None;
                        }
                        w
                    })
                    .ok()
                    .flatten();
                let Some(wait) = wait else {
                    break;
                };
                cx.background_executor().timer(wait).await;
                if this.update(cx, |d, cx| d.look(cx)).is_err() {
                    break;
                }
            }
        }));
    }

    /// The rows the strip of `list` draws now: the row (its status the held one), and whether it
    /// is still live.
    pub fn rows_for(&self, list: StripList, now: Instant) -> Vec<(UnifiedTransferRow, bool)> {
        let alive = |p: PaneId| self.alive.contains(&p);
        self.state
            .visible(list, &alive, now)
            .into_iter()
            .map(|t| {
                let mut row = t.row.clone();
                row.status = t.status;
                (row, t.live)
            })
            .collect()
    }

    pub fn dismiss(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.state.dismiss(id) {
            cx.notify();
        }
    }

    /// A button of a live row: carried out on the transfer, then looked at again.
    pub fn perform(&mut self, action: RowAction, row: &UnifiedTransferRow, cx: &mut Context<Self>) {
        if crate::transfers_data::perform_live(action, row, cx) {
            self.refresh(cx);
        }
    }

    #[cfg(all(test, not(windows)))]
    pub fn state(&self) -> &StripState<UnifiedTransferRow> {
        &self.state
    }

    /// Tests: look at a given list instead of the window's transfers.
    #[cfg(all(test, not(windows)))]
    pub fn set_source(&mut self, source: StripSource) {
        self.source = source;
    }
}

/// The strip of one list.
pub struct TransferStrip {
    data: Entity<StripData>,
    list: StripList,
    root: WeakEntity<Root>,
    _sub: Subscription,
}

impl TransferStrip {
    pub fn new(
        data: Entity<StripData>,
        list: StripList,
        root: WeakEntity<Root>,
        cx: &mut Context<Self>,
    ) -> Self {
        let sub = cx.observe(&data, |_, _, cx| cx.notify());
        TransferStrip {
            data,
            list,
            root,
            _sub: sub,
        }
    }

    /// What the list shows now (the Server list follows the focused terminal); set when the list
    /// is drawn.
    pub fn set_list(&mut self, list: StripList, cx: &mut Context<Self>) {
        if self.list != list {
            self.list = list;
            cx.notify();
        }
    }

    fn key(&self) -> &'static str {
        match self.list {
            StripList::Local => "local",
            StripList::Server(_) => "server",
        }
    }

    fn render_row(&self, row: &UnifiedTransferRow, live: bool, p: &Palette) -> AnyElement {
        let color = status_color(row.status, p);
        let mut actions = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(3.0))
            .flex_none();
        if live {
            for action in row_actions(row).into_iter().filter(|a| {
                matches!(
                    a,
                    RowAction::Pause | RowAction::Resume | RowAction::Cancel | RowAction::Retry
                )
            }) {
                let r = row.clone();
                let data = self.data.clone();
                actions = actions.child(small_btn(
                    ("strip-action", action_key(&row.id, action)),
                    action.label(),
                    action.is_primary(),
                    p,
                    move |_e, _w, cx| data.update(cx, |d, cx| d.perform(action, &r, cx)),
                ));
            }
        }
        if !is_running(row.status) {
            let hover = p.hover;
            let id = row.id.clone();
            let data = self.data.clone();
            let sel = format!("strip-dismiss-{}", row.id);
            actions = actions.child(
                div()
                    .id(("strip-dismiss", action_key(&row.id, RowAction::Remove)))
                    .debug_selector(move || sel.clone())
                    .px(px(5.0))
                    .rounded(px(4.0))
                    .text_size(px(12.0))
                    .text_color(hsla(p.text_dim))
                    .hover(move |s| s.bg(hsla(hover)))
                    .cursor_pointer()
                    .tooltip(chrome_tooltip(
                        "Take it off this list (it stays in History)",
                        *p,
                    ))
                    .on_click(move |_e, _w, cx| data.update(cx, |d, cx| d.dismiss(&id, cx)))
                    .child("\u{00d7}"),
            );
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
        if is_running(row.status)
            && let Some(frac) = progress_fraction(row)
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
        let mut tip = format!("{} ({})", row.name, row.direction.as_str());
        if !row.host_label.is_empty() {
            tip.push('\n');
            tip.push_str(&row.host_label);
        }
        tip.push('\n');
        tip.push_str(&detail_line(row));
        let sel = format!("strip-row-{}", row.id);
        div()
            .id(("strip-row", action_key(&row.id, RowAction::Pause)))
            .debug_selector(move || sel.clone())
            .w_full()
            .px(px(8.0))
            .py(px(4.0))
            .border_t_1()
            .border_color(hsla(p.border))
            .tooltip(chrome_tooltip(tip, *p))
            .child(col)
            .into_any_element()
    }
}

impl Render for TransferStrip {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let now = cx.background_executor().now();
        let rows = self.data.read(cx).rows_for(self.list, now);
        let key = self.key();
        if rows.is_empty() {
            // No space at all.
            return div().id("transfer-strip-empty").into_any_element();
        }
        let p = palette::current(cx);
        let (drawn, more) = layout(rows.len());
        let mut strip = div()
            .id("transfer-strip")
            .debug_selector(move || format!("transfer-strip-{key}"))
            .flex_none()
            .w_full()
            .flex()
            .flex_col()
            .bg(hsla(p.panel))
            .border_t_1()
            .border_color(hsla(p.border));
        for (row, live) in rows.iter().take(drawn.min(STRIP_ROWS)) {
            strip = strip.child(self.render_row(row, *live, &p));
        }
        if more > 0 {
            let root = self.root.clone();
            strip = strip.child(
                div()
                    .id("strip-more")
                    .debug_selector(move || format!("transfer-strip-more-{key}"))
                    .w_full()
                    .px(px(8.0))
                    .py(px(3.0))
                    .border_t_1()
                    .border_color(hsla(p.border))
                    .text_size(px(11.0))
                    .text_color(hsla(p.accent_fg))
                    .cursor_pointer()
                    .tooltip(chrome_tooltip("Open the Transfers window", p))
                    .on_click(move |_e, window, cx| {
                        if let Some(r) = root.upgrade() {
                            r.update(cx, |r, cx| r.open_transfers_window(window, cx));
                        }
                    })
                    .child(format!("+{more} more")),
            );
        }
        strip.into_any_element()
    }
}
