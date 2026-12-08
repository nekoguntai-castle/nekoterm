//! The transfer strip drawn at the bottom of a docked file list (This computer, Server): the
//! window's transfers whose recorded route is that list (`transfer_strip`), one or two lines a
//! row with Pause / Resume / Cancel / Retry (the History view's row actions) and an x on a row
//! that does not run any more. It takes no space when it has nothing to show.
//!
//! [`StripData`] is the window's one copy of what the strips hold. It looks at the window's live
//! transfers when the root says they changed and every 250 ms while one runs or a finished one
//! is waiting to leave, whether or not a strip is on screen. Each list draws its own
//! [`TransferStrip`], which only filters and draws.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, App, Context, Entity, InteractiveElement, IntoElement, ParentElement, Render,
    StatefulInteractiveElement, Styled, Subscription, Task, WeakEntity, Window, div, px,
};
use nekoterm_store::TransferStatus;

use crate::files::board::RowState;
use crate::root::Root;
use crate::transfer_strip::{
    Gone, Owner, Placement, Seen, StripFooter, StripList, StripState, Tracked, expanded_max_h,
    is_running, keeps_expanded, layout,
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
    pub owner: Owner,
}

/// What a look at the window finds: its live transfers and its open panes.
#[derive(Clone, Default)]
pub struct StripLook {
    pub rows: Vec<StripRow>,
    pub alive: HashSet<PaneId>,
}

/// Where the looks come from (the window's root; a fixed list in tests). None: the window is gone.
/// The second argument says which keys left the strip for good: a finished row with one of those
/// keys may be left out of the look (it would only be skipped).
pub type StripSource = Rc<dyn Fn(&App, &dyn Fn(&str) -> bool) -> Option<StripLook>>;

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

/// Can the bytes of `row` move now: an SFTP transfer running, or retrying with its link up; an
/// in-band one that is not paused. The rest (queued, paused, waiting for an answer, offline)
/// changes only by an event, so the strip does not keep looking for them.
fn moving(row: &UnifiedTransferRow) -> bool {
    match &row.live {
        Some(LiveSource::Sftp {
            row_state, online, ..
        }) => match row_state {
            RowState::Running => true,
            RowState::Retrying => *online,
            _ => false,
        },
        Some(LiveSource::Inband { .. }) => row.status == TransferStatus::Active,
        None => false,
    }
}

/// The parts of a row a strip draws (its text, its bar, its buttons), into `h`.
fn row_hash(row: &UnifiedTransferRow, h: &mut impl Hasher) {
    row.id.hash(h);
    row.name.hash(h);
    row.host_label.hash(h);
    std::mem::discriminant(&row.direction).hash(h);
    row.done_bytes.hash(h);
    row.total_bytes.hash(h);
    row.rate_bps.to_bits().hash(h);
    row.eta.hash(h);
    row.error_text.hash(h);
    match &row.live {
        Some(LiveSource::Sftp {
            row_state,
            online,
            skipped,
            resume_text,
            ..
        }) => {
            std::mem::discriminant(row_state).hash(h);
            online.hash(h);
            skipped.is_some().hash(h);
            resume_text.hash(h);
        }
        Some(LiveSource::Inband { cancelling, .. }) => cancelling.hash(h),
        None => {}
    }
}

pub struct StripData {
    source: StripSource,
    state: StripState<UnifiedTransferRow>,
    alive: HashSet<PaneId>,
    /// The browsers that ran the rows seen: what left the strip is kept until its browser is
    /// released, not only while a look sees it.
    runners: HashMap<u64, WeakEntity<crate::files::FilesView>>,
    /// What the strips drew from last (`drawn_hash`): a look that changes nothing they show does
    /// not draw the window again.
    drawn: u64,
    _tick: Option<Task<()>>,
}

/// What a window's strips held for browsers and terminals that move to another window with a tab
/// (`StripData::take_owners` / `absorb`): their rows, what left, and the browsers to ask whether
/// they are still open.
pub struct MovedStrip {
    state: StripState<UnifiedTransferRow>,
    runners: HashMap<u64, WeakEntity<crate::files::FilesView>>,
}

impl StripData {
    pub fn new(source: StripSource) -> Self {
        StripData {
            source,
            state: StripState::default(),
            alive: HashSet::new(),
            runners: HashMap::new(),
            drawn: 0,
            _tick: None,
        }
    }

    /// The window's own transfers, from its root.
    pub fn for_root(root: WeakEntity<Root>) -> Self {
        Self::new(Rc::new(move |cx: &App, skip: &dyn Fn(&str) -> bool| {
            root.upgrade().map(|r| r.read(cx).strip_look(skip, cx))
        }))
    }

    /// The transfers changed (or may have): look again, and keep looking while it matters.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.look(cx);
        self.ensure_tick(cx);
    }

    fn look(&mut self, cx: &mut Context<Self>) {
        let now = cx.background_executor().now();
        let state = &self.state;
        let skip = |key: &str| state.has_left(key);
        let Some(found) = (self.source)(cx, &skip) else {
            return;
        };
        self.alive = found.alive;
        for r in &found.rows {
            if let Some(LiveSource::Sftp { files, .. }) = &r.row.live {
                self.runners
                    .entry(files.entity_id().as_u64())
                    .or_insert_with(|| files.clone());
            }
        }
        // An owner with no browser entity to ask (a fixed list in tests) lives while a look sees it.
        let in_look: HashSet<Owner> = found.rows.iter().map(|r| r.owner).collect();
        let seen: Vec<Seen<UnifiedTransferRow>> = found
            .rows
            .into_iter()
            .map(|r| Seen {
                id: r.row.id.clone(),
                status: r.row.status,
                place: r.place,
                owner: r.owner,
                moving: moving(&r.row),
                row: r.row,
            })
            .collect();
        let app: &App = cx;
        let (runners, alive) = (&self.runners, &self.alive);
        let released = |o: Owner| match o {
            Owner::Browser(id) => match runners.get(&id) {
                Some(w) => w.upgrade().is_none(),
                None => !in_look.contains(&o),
            },
            Owner::Terminal(p) => !alive.contains(&p),
        };
        self.state.observe(now, seen, |t| gone_of(t, app), released);
        self.runners.retain(|_, w| w.upgrade().is_some());
        // Drawn again only when what the strips show changed (a paused row does not redraw
        // the window four times a second).
        let drawn = self.drawn_hash(now);
        if drawn != self.drawn {
            self.drawn = drawn;
            cx.notify();
        }
    }

    /// What the strips draw from, as one number: every held row's shown parts, and the open
    /// panes (a closed terminal moves its rows).
    fn drawn_hash(&self, now: Instant) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        let mut panes: Vec<u64> = self.alive.iter().map(|p| p.raw()).collect();
        panes.sort_unstable();
        panes.hash(&mut h);
        for t in self.state.held(now) {
            t.place.hash(&mut h);
            t.live.hash(&mut h);
            std::mem::discriminant(&t.status).hash(&mut h);
            row_hash(&t.row, &mut h);
        }
        h.finish()
    }

    /// How long until the next look is needed: soon while something runs, at the next leave time
    /// otherwise; None when nothing waits.
    fn wait(&self, now: Instant) -> Option<Duration> {
        let until_leave = self
            .state
            .next_leave()
            .map(|t| t.saturating_duration_since(now));
        if self.state.any_moving() {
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

    /// Where the failed rows not yet dismissed belong (for the count on the rail).
    pub fn failed_places(&self) -> Vec<Placement> {
        self.state.failed_places()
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

    /// What this window's strips hold for `owners` (browsers and terminals moving to another
    /// window with a tab; `tab_move`), taken out to go along.
    pub fn take_owners(&mut self, owners: &[Owner]) -> MovedStrip {
        let state = self.state.take_owners(|o| owners.contains(&o));
        let runners = owners
            .iter()
            .filter_map(|o| match o {
                Owner::Browser(id) => self.runners.remove(id).map(|w| (*id, w)),
                Owner::Terminal(_) => None,
            })
            .collect();
        MovedStrip { state, runners }
    }

    /// Hold what came with a tab from another window (`take_owners`). The caller looks again
    /// once its root is free (`Root::refresh_strips`): a look reads the root.
    pub fn absorb(&mut self, moved: MovedStrip) {
        self.state.absorb(moved.state);
        for (id, w) in moved.runners {
            self.runners.entry(id).or_insert(w);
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
    /// "+N more" was clicked: every row is drawn (scrolling past `expanded_max_h`) with "Show
    /// less" below. Back to plain when the list changes or the rows fit in the plain strip
    /// (`keeps_expanded`), checked whenever the rows change, drawn or not.
    expanded: bool,
    _sub: Subscription,
}

impl TransferStrip {
    pub fn new(data: Entity<StripData>, list: StripList, cx: &mut Context<Self>) -> Self {
        let sub = cx.observe(&data, |this, data, cx| {
            // Here, not only when drawn: a strip that shrank and grew again while not drawn
            // (its list hidden) must not come back expanded.
            let n = data
                .read(cx)
                .rows_for(this.list, cx.background_executor().now())
                .len();
            if !keeps_expanded(n) {
                this.expanded = false;
            }
            cx.notify();
        });
        TransferStrip {
            data,
            list,
            expanded: false,
            _sub: sub,
        }
    }

    /// What the list shows now (the Server list follows the focused terminal); set when the list
    /// is drawn. Another list starts plain.
    pub fn set_list(&mut self, list: StripList, cx: &mut Context<Self>) {
        if self.list != list {
            self.list = list;
            self.expanded = false;
            cx.notify();
        }
    }

    pub fn set_expanded(&mut self, expanded: bool, cx: &mut Context<Self>) {
        if self.expanded != expanded {
            self.expanded = expanded;
            cx.notify();
        }
    }

    #[cfg(all(test, not(windows)))]
    pub fn expanded(&self) -> bool {
        self.expanded
    }

    fn key(&self) -> &'static str {
        match self.list {
            StripList::Local => "local",
            StripList::Server(_) => "server",
            StripList::Both(_) => "both",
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
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let now = cx.background_executor().now();
        let rows = self.data.read(cx).rows_for(self.list, now);
        if !keeps_expanded(rows.len()) {
            // Down to what the plain strip shows: the next burst starts plain (also done when
            // the rows change, in `new`; this is the fallback).
            self.expanded = false;
        }
        let key = self.key();
        if rows.is_empty() {
            // No space at all.
            return div().id("transfer-strip-empty").into_any_element();
        }
        let p = palette::current(cx);
        let (drawn, footer) = layout(rows.len(), self.expanded);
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
        let drawn_rows = rows
            .iter()
            .take(drawn)
            .map(|(row, live)| self.render_row(row, *live, &p));
        if footer == StripFooter::Less {
            // All of them, scrolling inside a bounded strip so the list above keeps its room.
            strip = strip.child(
                div()
                    .id("strip-rows")
                    .w_full()
                    .max_h(px(expanded_max_h(f32::from(window.viewport_size().height))))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .children(drawn_rows),
            );
        } else {
            strip = strip.children(drawn_rows);
        }
        let (text, tip, expand) = match footer {
            StripFooter::None => return strip.into_any_element(),
            StripFooter::More(n) => (format!("+{n} more"), "Show them all here", true),
            StripFooter::Less => ("Show less".to_string(), "Show the first three only", false),
        };
        let hover = p.hover;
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
                .hover(move |s| s.bg(hsla(hover)))
                .cursor_pointer()
                .tooltip(chrome_tooltip(tip, p))
                .on_click(cx.listener(move |this, _e, _w, cx| this.set_expanded(expand, cx)))
                .child(text),
        );
        strip.into_any_element()
    }
}

#[cfg(all(test, not(windows)))]
mod gpui_tests {
    use super::*;
    use crate::transfer_strip::StripRoute;
    use gpui::{AppContext, TestAppContext};
    use nekoterm_store::{TransferDirection, TransferProtocol};
    use std::cell::Cell;

    fn row(status: TransferStatus) -> UnifiedTransferRow {
        crate::transfers_view::row_from_ledger(&nekoterm_store::TransferLedgerEntry {
            id: "sftp:paused".into(),
            protocol: TransferProtocol::Sftp,
            direction: TransferDirection::Upload,
            host_key: String::new(),
            host_label: "srv.example".into(),
            name: "big.iso".into(),
            local_path: "/tmp/big.iso".into(),
            remote_path: "/srv/big.iso".into(),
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
            created_at: 1,
            updated_at: 1,
        })
    }

    /// A paused transfer (or one waiting for an answer, or offline) changes only by an event: the
    /// strip does not keep looking, and a look that finds nothing new does not draw again.
    #[gpui::test]
    fn a_paused_row_stops_the_clock_and_draws_nothing_new(cx: &mut TestAppContext) {
        let source: StripSource = Rc::new(|_, _| {
            Some(StripLook {
                rows: vec![StripRow {
                    row: row(TransferStatus::Paused),
                    place: Placement {
                        route: StripRoute::Local,
                        runner: Some(1),
                    },
                    owner: Owner::Browser(1),
                }],
                alive: Default::default(),
            })
        });
        let data = cx.new(|_| StripData::new(source));
        let notified = Rc::new(Cell::new(0usize));
        let n = notified.clone();
        cx.update(|cx| {
            cx.observe(&data, move |_, _| n.set(n.get() + 1)).detach();
        });
        data.update(cx, |d, cx| d.refresh(cx));
        cx.run_until_parked();
        assert_eq!(notified.get(), 1, "the first look draws the row");
        cx.executor().advance_clock(Duration::from_secs(10));
        cx.run_until_parked();
        assert_eq!(notified.get(), 1, "no redraw while it stays paused");
        data.read_with(cx, |d, cx| {
            assert!(d._tick.is_none(), "no clock runs");
            assert_eq!(d.wait(cx.background_executor().now()), None);
            assert_eq!(
                d.rows_for(StripList::Local, cx.background_executor().now())
                    .len(),
                1
            );
        });
        // The root says the transfers changed, but nothing shown did: no redraw.
        data.update(cx, |d, cx| d.refresh(cx));
        cx.run_until_parked();
        assert_eq!(notified.get(), 1);
    }

    /// "+N more" expands the strip in place to all its rows with "Show less" below (there is no
    /// History window to open any more); "Show less" goes back to three. Once the rows fit in the
    /// plain strip it is plain again, so a later burst starts collapsed.
    #[gpui::test]
    fn more_expands_the_strip_and_show_less_folds_it(cx: &mut TestAppContext) {
        use std::cell::RefCell;
        let ids: Rc<RefCell<Vec<String>>> =
            Rc::new(RefCell::new((0..5).map(|i| format!("sftp:r{i}")).collect()));
        let src_ids = ids.clone();
        let source: StripSource = Rc::new(move |_, _| {
            Some(StripLook {
                rows: src_ids
                    .borrow()
                    .iter()
                    .map(|id| {
                        let mut r = row(TransferStatus::Active);
                        r.id = id.clone();
                        StripRow {
                            row: r,
                            place: Placement {
                                route: StripRoute::Local,
                                runner: Some(1),
                            },
                            owner: Owner::Browser(1),
                        }
                    })
                    .collect(),
                alive: Default::default(),
            })
        });
        let data = cx.new(|_| StripData::new(source));
        let d = data.clone();
        let (strip, cx): (_, &mut gpui::VisualTestContext) =
            cx.add_window_view(move |_, cx| TransferStrip::new(d, StripList::Local, cx));
        cx.simulate_resize(gpui::size(px(400.0), px(600.0)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            data.update(cx, |d, cx| d.refresh(cx));
            cx.run_until_parked();
            cx.update(|w, _| w.refresh());
            cx.run_until_parked();
        };
        // What the strip draws, by the rule its render uses (the test context keeps the bounds
        // of elements drawn in earlier frames, so a row no longer drawn cannot be seen missing).
        let shown = |cx: &mut gpui::VisualTestContext| {
            strip.read_with(cx, |s, cx| {
                let now = cx.background_executor().now();
                layout(s.data.read(cx).rows_for(s.list, now).len(), s.expanded)
            })
        };
        draw(cx);
        assert_eq!(
            shown(cx),
            (3, StripFooter::More(2)),
            "three rows and a count"
        );
        assert!(cx.debug_bounds("strip-row-sftp:r0").is_some());
        let more = cx
            .debug_bounds("transfer-strip-more-local")
            .expect("+2 more laid out");
        cx.simulate_click(more.center(), gpui::Modifiers::none());
        draw(cx);
        assert!(strip.read_with(cx, |s, _| s.expanded()));
        assert_eq!(shown(cx), (5, StripFooter::Less), "all five once expanded");
        assert!(cx.debug_bounds("strip-row-sftp:r4").is_some());
        let less = cx
            .debug_bounds("transfer-strip-more-local")
            .expect("Show less laid out");
        cx.simulate_click(less.center(), gpui::Modifiers::none());
        draw(cx);
        assert!(!strip.read_with(cx, |s, _| s.expanded()));
        assert_eq!(shown(cx), (3, StripFooter::More(2)));

        // Expanded, then the rows shrink to three: plain again; a new burst starts collapsed.
        strip.update(cx, |s, cx| s.set_expanded(true, cx));
        ids.borrow_mut().truncate(3);
        draw(cx);
        assert!(!strip.read_with(cx, |s, _| s.expanded()));
        assert_eq!(shown(cx), (3, StripFooter::None));
        ids.borrow_mut()
            .extend((6..9).map(|i| format!("sftp:r{i}")));
        draw(cx);
        assert_eq!(shown(cx), (3, StripFooter::More(3)));
    }

    /// Review finding: the strip went back to plain only when drawn, so one that shrank and
    /// grew again while its list was hidden came back expanded. The rows' change resets it,
    /// drawn or not (no window here: the strip is never drawn).
    #[gpui::test]
    fn a_strip_that_shrinks_unseen_is_plain_when_it_grows_again(cx: &mut TestAppContext) {
        use std::cell::RefCell;
        let ids: Rc<RefCell<Vec<String>>> =
            Rc::new(RefCell::new((0..5).map(|i| format!("sftp:u{i}")).collect()));
        let src_ids = ids.clone();
        let source: StripSource = Rc::new(move |_, _| {
            Some(StripLook {
                rows: src_ids
                    .borrow()
                    .iter()
                    .map(|id| {
                        let mut r = row(TransferStatus::Active);
                        r.id = id.clone();
                        StripRow {
                            row: r,
                            place: Placement {
                                route: StripRoute::Local,
                                runner: Some(1),
                            },
                            owner: Owner::Browser(1),
                        }
                    })
                    .collect(),
                alive: Default::default(),
            })
        });
        let data = cx.new(|_| StripData::new(source));
        let d = data.clone();
        let strip = cx.new(move |cx| TransferStrip::new(d, StripList::Local, cx));
        data.update(cx, |d, cx| d.refresh(cx));
        cx.run_until_parked();
        strip.update(cx, |s, cx| s.set_expanded(true, cx));
        assert!(strip.read_with(cx, |s, _| s.expanded()));
        ids.borrow_mut().truncate(2);
        data.update(cx, |d, cx| d.refresh(cx));
        cx.run_until_parked();
        assert!(
            !strip.read_with(cx, |s, _| s.expanded()),
            "reset without a draw"
        );
        ids.borrow_mut()
            .extend((5..9).map(|i| format!("sftp:u{i}")));
        data.update(cx, |d, cx| d.refresh(cx));
        cx.run_until_parked();
        assert!(
            !strip.read_with(cx, |s, _| s.expanded()),
            "a new burst starts plain"
        );
    }
}
