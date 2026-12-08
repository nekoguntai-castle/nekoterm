//! The transfer strip at the bottom of a file list (the owner's design): a running transfer is
//! shown under the list its files go to, as plain data here so the rules can be tested without a
//! window. The drawing and the clock are in `transfer_strip_view.rs`.
//!
//! - Where a transfer belongs ([`StripRoute`]) is recorded on the transfer when it starts (the
//!   board row of an SFTP transfer, `files::board::Row::route`; for an in-band transfer it follows
//!   from its terminal and direction, [`inband_route`]). It is never worked out from what has focus
//!   when the strip is drawn.
//! - Which strip shows it is [`shows_in`]: This computer's list, or the Server list while it shows
//!   that transfer's terminal. One window draws one list of each kind, and the two kinds never
//!   take the same route, so a transfer is never in two strips.
//! - What the strip still holds ([`StripState`]): a finished transfer leaves 5 s after it was
//!   first seen finished, a failed one stays until it is dismissed. Both are kept apart from the
//!   lists being drawn: the state is updated whether or not a list is on screen, so a transfer
//!   that finished while its list was hidden does not come back when the list is shown later.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use nekoterm_store::{TransferDirection, TransferStatus};

use crate::ui::panes::PaneId;

/// How long a finished transfer stays in the strip.
pub const LEAVE_AFTER: Duration = Duration::from_secs(5);
/// The most rows a strip draws until "+N more" is clicked; the rest are counted on one line.
pub const STRIP_ROWS: usize = 3;

/// The file list a transfer's files go to, recorded when it starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StripRoute {
    /// This computer (the docked local list).
    Local,
    /// The Server list while it shows this terminal. None: the list of the browser that runs the
    /// transfer, whichever terminal it shows (a docked browser that had no terminal yet).
    Server(Option<PaneId>),
    /// A Files pane in the tabs: its own transfer list shows it, no strip does.
    FilesPane,
}

/// A docked file list a strip is drawn under.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CountList {
    Local,
    Server,
}

/// The list the status bar's running count brings up: the one whose strip shows a running
/// transfer, by the route recorded on it. With several, the Server list of the focused
/// terminal when one of them goes there, else the first. None when nothing that runs goes to a
/// docked list (only Files panes run): the count then brings up History.
pub fn count_list(running: &[StripRoute], focused: Option<PaneId>) -> Option<CountList> {
    if focused.is_some()
        && running
            .iter()
            .any(|r| matches!(r, StripRoute::Server(Some(p)) if Some(*p) == focused))
    {
        return Some(CountList::Server);
    }
    running.iter().find_map(|r| match r {
        StripRoute::Local => Some(CountList::Local),
        StripRoute::Server(_) => Some(CountList::Server),
        StripRoute::FilesPane => None,
    })
}

/// Where an in-band transfer (ZMODEM and the like) goes: a download lands on this computer, an
/// upload goes to the server of the terminal it runs in.
pub fn inband_route(direction: TransferDirection, terminal: PaneId) -> StripRoute {
    match direction {
        TransferDirection::Download => StripRoute::Local,
        TransferDirection::Upload => StripRoute::Server(Some(terminal)),
    }
}

/// What a running transfer needs at draw time: its recorded route and the browser that runs it
/// (the file browser entity's number; None for an in-band transfer).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Placement {
    pub route: StripRoute,
    pub runner: Option<u64>,
}

/// What runs a transfer: a browser (its entity) or, for an in-band transfer, a terminal pane.
/// What the strip remembers of a transfer that left or was dismissed is kept until its owner is
/// released (closed), not only while a look sees it: a look that misses a browser for a moment
/// (a reconnect) does not bring its rows back.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Owner {
    Browser(u64),
    Terminal(PaneId),
}

/// What the Server list shows now: the active terminal (any kind of pane) and the docked browser
/// drawn for its host, if any.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ServerShown {
    pub terminal: Option<PaneId>,
    pub browser: Option<u64>,
}

/// One list a strip is drawn under.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StripList {
    Local,
    Server(ServerShown),
    /// The one strip under This computer and Server side by side (the owner's design, step 5):
    /// the rows of either list, in one list with one row limit.
    Both(ServerShown),
}

/// Does the strip of `list` show a transfer placed at `p`? `alive`: is that terminal still open.
/// A transfer whose terminal closed (or that never had one) shows under the Server list of the
/// browser that runs it.
pub fn shows_in(p: Placement, alive: &dyn Fn(PaneId) -> bool, list: StripList) -> bool {
    match (p.route, list) {
        (_, StripList::Both(s)) => {
            shows_in(p, alive, StripList::Local) || shows_in(p, alive, StripList::Server(s))
        }
        (StripRoute::Local, StripList::Local) => true,
        (StripRoute::Server(Some(t)), StripList::Server(s)) if alive(t) => s.terminal == Some(t),
        (StripRoute::Server(_), StripList::Server(s)) => {
            p.runner.is_some() && p.runner == s.browser
        }
        _ => false,
    }
}

/// Active or paused: it still runs.
pub fn is_running(s: TransferStatus) -> bool {
    matches!(s, TransferStatus::Active | TransferStatus::Paused)
}

/// Finished in a way that leaves the strip by itself (after [`LEAVE_AFTER`]).
pub fn leaves_by_itself(s: TransferStatus) -> bool {
    matches!(
        s,
        TransferStatus::Completed | TransferStatus::Skipped | TransferStatus::Cancelled
    )
}

/// The count on the Files rail icon: running transfers that belong to the Server list but are not
/// in it now (their terminal is not the focused one). They show when it is focused again.
pub fn unfocused_count(
    running: &[Placement],
    alive: &dyn Fn(PaneId) -> bool,
    shown: ServerShown,
) -> usize {
    running
        .iter()
        .filter(|p| matches!(p.route, StripRoute::Server(_)))
        .filter(|p| !shows_in(**p, alive, StripList::Server(shown)))
        .count()
}

/// What the Server rail icon counts: transfers of the Server list waiting for their terminal to
/// be focused, the running ones and the failed ones not yet dismissed (nothing else shows those
/// while their list is not on screen).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Unfocused {
    pub running: usize,
    pub failed: usize,
}

impl Unfocused {
    pub fn of(
        running: &[Placement],
        failed: &[Placement],
        alive: &dyn Fn(PaneId) -> bool,
        shown: ServerShown,
    ) -> Unfocused {
        Unfocused {
            running: unfocused_count(running, alive, shown),
            failed: unfocused_count(failed, alive, shown),
        }
    }
}

/// The text of the badge on the Server rail icon: the running count, with "!" when a failure
/// waits (the badge is then drawn in the failure color).
pub fn badge_text(u: Unfocused) -> Option<String> {
    let running = crate::transfers_view::badge_text(u.running);
    match (running, u.failed) {
        (None, 0) => None,
        (Some(t), 0) => Some(t),
        (None, _) => Some("!".to_string()),
        (Some(t), _) => Some(format!("{t}!")),
    }
}

/// The badge of the Files icon: `running` (the transfers running in every window, History.s
/// count) and, from `u`, only whether a failure waits (the transfers of unfocused terminals that
/// run are among `running`; one badge, never two numbers).
pub fn files_badge_text(running: usize, u: Unfocused) -> Option<String> {
    badge_text(Unfocused {
        running,
        failed: u.failed,
    })
}

/// The sentence added to the Files icon's tooltip for the transfers of unfocused terminals.
pub fn badge_note(u: Unfocused) -> Option<String> {
    let running = match u.running {
        0 => None,
        1 => Some(
            " 1 transfer runs for a terminal that is not focused; it shows in the Server list when that terminal is focused."
                .to_string(),
        ),
        n => Some(format!(
            " {n} transfers run for terminals that are not focused; each shows in the Server list when its terminal is focused."
        )),
    };
    let failed = match u.failed {
        0 => None,
        1 => Some(
            " 1 transfer failed for a terminal that is not focused; it shows in the Server list when that terminal is focused."
                .to_string(),
        ),
        n => Some(format!(
            " {n} transfers failed for terminals that are not focused; each shows in the Server list when its terminal is focused."
        )),
    };
    match (running, failed) {
        (None, None) => None,
        (a, b) => Some(format!(
            "{}{}",
            a.unwrap_or_default(),
            b.unwrap_or_default()
        )),
    }
}

/// Where This computer's strip is drawn: under its own list (on a side or in its own window);
/// else under the Server list when that is drawn (a download to This computer is not left
/// unseen); else nowhere.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalStripAt {
    Local,
    Server,
    Nowhere,
}

pub fn local_strip_at(local_drawn: bool, server_drawn: bool) -> LocalStripAt {
    if local_drawn {
        LocalStripAt::Local
    } else if server_drawn {
        LocalStripAt::Server
    } else {
        LocalStripAt::Nowhere
    }
}

/// What a strip draws below its rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StripFooter {
    /// Every row is drawn and there are no more than `STRIP_ROWS`.
    None,
    /// "+N more": these rows are only counted; a click shows them all.
    More(usize),
    /// All rows are drawn though there are more than `STRIP_ROWS`: "Show less".
    Less,
}

/// `(drawn, footer)`: how many of `n` rows the strip draws, and what is below them. `expanded`:
/// "+N more" was clicked; it only counts while there are more than `STRIP_ROWS` rows (a strip
/// that shrank to three or fewer is plain again, see [`keeps_expanded`]).
pub fn layout(n: usize, expanded: bool) -> (usize, StripFooter) {
    if n <= STRIP_ROWS {
        (n, StripFooter::None)
    } else if expanded {
        (n, StripFooter::Less)
    } else {
        (STRIP_ROWS, StripFooter::More(n - STRIP_ROWS))
    }
}

/// Does an expanded strip stay expanded with `n` rows: no once they fit in the plain strip, so a
/// later burst of transfers starts collapsed again.
pub fn keeps_expanded(n: usize) -> bool {
    n > STRIP_ROWS
}

/// About the height of one strip row (two lines and a bar); for the expanded strip's bound.
pub const STRIP_ROW_H: f32 = 44.0;
/// The most rows an expanded strip shows before its rows scroll.
pub const EXPANDED_ROWS: usize = 6;
/// The most of the window's height an expanded strip takes, so the list above keeps most of
/// its room on a short window.
pub const EXPANDED_WINDOW_SHARE: f32 = 0.3;

/// The height an expanded strip's rows may take in a window `window_h` tall: about
/// [`EXPANDED_ROWS`] rows or [`EXPANDED_WINDOW_SHARE`] of the window, whichever is smaller (and
/// never under one row). The window, not the list, sets it: the list's own height shrinks as
/// the strip grows.
pub fn expanded_max_h(window_h: f32) -> f32 {
    (EXPANDED_ROWS as f32 * STRIP_ROW_H)
        .min(window_h * EXPANDED_WINDOW_SHARE)
        .max(STRIP_ROW_H)
}

/// One transfer as the live lists show it now.
#[derive(Clone, Debug)]
pub struct Seen<R> {
    pub id: String,
    pub status: TransferStatus,
    pub place: Placement,
    pub owner: Owner,
    /// Its bytes can move now (running, or retrying with the link up): the strip keeps looking.
    /// A paused, waiting or offline transfer changes only by an event.
    pub moving: bool,
    pub row: R,
}

/// What became of a transfer that is no longer among the live ones.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gone {
    /// It ended this way (an in-band transfer's outcome, an SFTP row cleared after it finished).
    Ended(TransferStatus),
    /// It went away unfinished or its outcome is unknown (its browser or terminal closed): it
    /// leaves at once.
    Dropped,
}

/// A transfer the strip holds.
#[derive(Clone, Debug)]
pub struct Tracked<R> {
    pub id: String,
    /// As recorded when the strip first saw it.
    pub place: Placement,
    pub owner: Owner,
    pub moving: bool,
    pub status: TransferStatus,
    /// The last row seen for it.
    pub row: R,
    /// Still among the live transfers (its buttons act on it); false once it went away.
    pub live: bool,
    /// When it was first seen finished (Completed, Skipped, Cancelled).
    pub ended_at: Option<Instant>,
}

impl<R> Tracked<R> {
    fn gone_by(&self, now: Instant) -> bool {
        self.ended_at.is_some_and(|t| now >= t + LEAVE_AFTER)
    }

    /// The order rows are drawn in: running, then failed, then the ones leaving.
    fn rank(&self) -> u8 {
        if is_running(self.status) {
            0
        } else if self.status == TransferStatus::Failed {
            1
        } else {
            2
        }
    }
}

/// Everything the strips of one window hold: the transfers seen, and the ids that left (timed out,
/// dismissed, or cleared after they finished), each with its owner, so they do not come back
/// while that owner lives.
#[derive(Clone, Debug)]
pub struct StripState<R> {
    tracked: Vec<Tracked<R>>,
    left: HashMap<String, Owner>,
}

impl<R> Default for StripState<R> {
    fn default() -> Self {
        StripState {
            tracked: Vec::new(),
            left: HashMap::new(),
        }
    }
}

impl<R> Tracked<R> {
    /// A transfer seen for the first time (or a reused key: a new transfer in its place).
    fn fresh(now: Instant, s: Seen<R>) -> Self {
        Tracked {
            ended_at: leaves_by_itself(s.status).then_some(now),
            id: s.id,
            place: s.place,
            owner: s.owner,
            moving: s.moving,
            status: s.status,
            row: s.row,
            live: true,
        }
    }
}

impl<R> StripState<R> {
    /// Take in the live transfers as they are at `now`. `gone` says what became of a held one that
    /// is not among them any more; `released` whether an owner (a browser, a terminal) is closed.
    pub fn observe(
        &mut self,
        now: Instant,
        seen: Vec<Seen<R>>,
        gone: impl Fn(&Tracked<R>) -> Gone,
        released: impl Fn(Owner) -> bool,
    ) {
        // What left stays left while its owner lives, whether or not this look saw it.
        self.left.retain(|_, o| !released(*o));
        let ids: HashSet<String> = seen.iter().map(|s| s.id.clone()).collect();
        let mut index: HashMap<String, usize> = self
            .tracked
            .iter()
            .enumerate()
            .map(|(i, t)| (t.id.clone(), i))
            .collect();
        for s in seen {
            if let Some(&i) = index.get(&s.id) {
                let t = &mut self.tracked[i];
                if !t.live {
                    // It had ended (an in-band transfer kept for its outcome) and the key is seen
                    // again: a new transfer took it (in-band numbers start again after a
                    // reconnect). It gets its own place and timers.
                    self.tracked[i] = Tracked::fresh(now, s);
                    continue;
                }
                t.status = s.status;
                t.row = s.row;
                t.moving = s.moving;
                if is_running(s.status) || s.status == TransferStatus::Failed {
                    // Running again (a retry) or failed: no leave time.
                    t.ended_at = None;
                } else if leaves_by_itself(s.status) && t.ended_at.is_none() {
                    t.ended_at = Some(now);
                }
                continue;
            }
            if self.left.contains_key(&s.id) {
                if !is_running(s.status) {
                    continue;
                }
                // It runs again (a retry of a dismissed failure): shown again.
                self.left.remove(&s.id);
            }
            index.insert(s.id.clone(), self.tracked.len());
            self.tracked.push(Tracked::fresh(now, s));
        }
        let mut dropped: HashSet<String> = HashSet::new();
        for t in self
            .tracked
            .iter_mut()
            .filter(|t| t.live && !ids.contains(&t.id))
        {
            t.live = false;
            t.moving = false;
            match gone(t) {
                Gone::Ended(st) => {
                    t.status = st;
                    if leaves_by_itself(st) {
                        t.ended_at.get_or_insert(now);
                    } else {
                        // Failed stays until dismissed; anything else has nothing left to show
                        // (an in-band transfer that never got an outcome).
                        t.ended_at = None;
                        if st != TransferStatus::Failed {
                            dropped.insert(t.id.clone());
                        }
                    }
                }
                Gone::Dropped => {
                    // Cleared from its browser, or the look missed it: a finished one does not
                    // come back for another 5 s while its owner lives.
                    if leaves_by_itself(t.status) && !released(t.owner) {
                        self.left.insert(t.id.clone(), t.owner);
                    }
                    dropped.insert(t.id.clone());
                }
            }
        }
        // A transfer that ended is not kept past its owner: a failed in-band upload whose
        // terminal closed has no list to show in and no one to dismiss it.
        self.tracked
            .retain(|t| !dropped.contains(&t.id) && (t.live || !released(t.owner)));
        self.prune(now);
    }

    /// Drop the rows whose 5 s are over (a live one is remembered so it does not come back).
    pub fn prune(&mut self, now: Instant) {
        let left = &mut self.left;
        self.tracked.retain(|t| {
            if t.gone_by(now) {
                if t.live {
                    left.insert(t.id.clone(), t.owner);
                }
                false
            } else {
                true
            }
        });
    }

    /// Take out everything held for the owners `of` names: their rows and what left with them. A
    /// browser or terminal moving to another window takes this along (`tab_move`), so a row
    /// dismissed or timed out here does not show again there.
    pub fn take_owners(&mut self, of: impl Fn(Owner) -> bool) -> StripState<R> {
        let (moved, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut self.tracked)
            .into_iter()
            .partition(|t| of(t.owner));
        self.tracked = kept;
        let mut left = HashMap::new();
        self.left.retain(|k, o| {
            if of(*o) {
                left.insert(k.clone(), *o);
                false
            } else {
                true
            }
        });
        StripState {
            tracked: moved,
            left,
        }
    }

    /// Hold what another window's strip held for owners that came here (`take_owners`). A row
    /// this strip already holds keeps its own state.
    pub fn absorb(&mut self, other: StripState<R>) {
        for t in other.tracked {
            if !self.tracked.iter().any(|h| h.id == t.id) {
                self.tracked.push(t);
            }
        }
        for (k, o) in other.left {
            self.left.entry(k).or_insert(o);
        }
    }

    /// Dismiss a row that does not run (its x). True when there was one.
    pub fn dismiss(&mut self, id: &str) -> bool {
        let Some(i) = self.tracked.iter().position(|t| t.id == id) else {
            return false;
        };
        if is_running(self.tracked[i].status) {
            return false;
        }
        let t = self.tracked.remove(i);
        if t.live {
            self.left.insert(t.id, t.owner);
        }
        true
    }

    /// Left, dismissed or cleared and not to be shown again: a look may leave it out when it is
    /// finished (it would only be skipped).
    pub fn has_left(&self, id: &str) -> bool {
        self.left.contains_key(id)
    }

    /// The rows the strip of `list` draws at `now`, in drawing order.
    pub fn visible(
        &self,
        list: StripList,
        alive: &dyn Fn(PaneId) -> bool,
        now: Instant,
    ) -> Vec<&Tracked<R>> {
        let mut out: Vec<&Tracked<R>> = self
            .tracked
            .iter()
            .filter(|t| !t.gone_by(now) && shows_in(t.place, alive, list))
            .collect();
        out.sort_by_key(|t| t.rank());
        out
    }

    /// The rows held at `now` (not yet gone), in no order.
    pub fn held(&self, now: Instant) -> impl Iterator<Item = &Tracked<R>> {
        self.tracked.iter().filter(move |t| !t.gone_by(now))
    }

    /// Is any held transfer moving bytes (the strip keeps looking while one is)?
    pub fn any_moving(&self) -> bool {
        self.tracked.iter().any(|t| t.live && t.moving)
    }

    /// Where the failed rows not yet dismissed belong (the rail counts the ones whose list is
    /// not shown).
    pub fn failed_places(&self) -> Vec<Placement> {
        self.tracked
            .iter()
            .filter(|t| t.status == TransferStatus::Failed)
            .map(|t| t.place)
            .collect()
    }

    /// The earliest time a finished row leaves.
    pub fn next_leave(&self) -> Option<Instant> {
        self.tracked
            .iter()
            .filter_map(|t| t.ended_at)
            .min()
            .map(|t| t + LEAVE_AFTER)
    }

    #[cfg(test)]
    pub fn tracked(&self) -> &[Tracked<R>] {
        &self.tracked
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(id: &str, status: TransferStatus, route: StripRoute, runner: Option<u64>) -> Seen<()> {
        Seen {
            id: id.to_string(),
            status,
            place: Placement { route, runner },
            owner: Owner::Browser(runner.unwrap_or(0)),
            moving: status == TransferStatus::Active,
            row: (),
        }
    }

    /// A look in which no owner was closed.
    fn observe(
        s: &mut StripState<()>,
        now: Instant,
        seen: Vec<Seen<()>>,
        gone: impl Fn(&Tracked<()>) -> Gone,
    ) {
        s.observe(now, seen, gone, |_| false);
    }

    fn all_alive(_: PaneId) -> bool {
        true
    }

    #[test]
    fn a_browser_that_moves_takes_its_rows_and_dismissals_along() {
        // Review of item 12: a browser that went to another window showed its dismissed failed
        // rows again there (each window has its own strip state).
        let now = Instant::now();
        let r = StripRoute::Server(None);
        let mut here: StripState<()> = StripState::default();
        observe(
            &mut here,
            now,
            vec![
                seen("bad", TransferStatus::Failed, r, Some(1)),
                seen("run", TransferStatus::Active, r, Some(1)),
                seen("other", TransferStatus::Failed, r, Some(2)),
            ],
            |_| Gone::Dropped,
        );
        assert!(here.dismiss("bad"));
        let moved = here.take_owners(|o| o == Owner::Browser(1));
        assert_eq!(here.tracked().len(), 1, "browser 2's row stays");
        assert!(!here.has_left("bad"));
        let mut there: StripState<()> = StripState::default();
        there.absorb(moved);
        assert!(there.has_left("bad"));
        observe(
            &mut there,
            now,
            vec![
                seen("bad", TransferStatus::Failed, r, Some(1)),
                seen("run", TransferStatus::Active, r, Some(1)),
            ],
            |_| Gone::Dropped,
        );
        let ids: Vec<&str> = there.tracked().iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["run"], "the dismissed row stays dismissed");
    }

    fn ids(v: Vec<&Tracked<()>>) -> Vec<String> {
        v.into_iter().map(|t| t.id.clone()).collect()
    }

    fn server(terminal: PaneId, browser: u64) -> StripList {
        StripList::Server(ServerShown {
            terminal: Some(terminal),
            browser: Some(browser),
        })
    }

    use TransferStatus::{Active, Cancelled, Completed, Failed, Paused, Skipped};

    // ---------------------------------------------------------------- routing

    #[test]
    fn a_transfer_dropped_on_this_computer_shows_only_there() {
        let p = Placement {
            route: StripRoute::Local,
            runner: Some(7),
        };
        let t = PaneId::alloc();
        assert!(shows_in(p, &all_alive, StripList::Local));
        assert!(!shows_in(p, &all_alive, server(t, 7)));
    }

    /// The one strip under the two lists side by side shows what either would, nothing more.
    #[test]
    fn the_strip_under_both_lists_shows_the_rows_of_either() {
        let (t1, t2) = (PaneId::alloc(), PaneId::alloc());
        let both = |t: PaneId, b: u64| {
            StripList::Both(ServerShown {
                terminal: Some(t),
                browser: Some(b),
            })
        };
        let local = Placement {
            route: StripRoute::Local,
            runner: Some(7),
        };
        let up = Placement {
            route: StripRoute::Server(Some(t1)),
            runner: Some(7),
        };
        let pane = Placement {
            route: StripRoute::FilesPane,
            runner: Some(7),
        };
        for p in [local, up, pane] {
            let either =
                shows_in(p, &all_alive, StripList::Local) || shows_in(p, &all_alive, server(t1, 7));
            assert_eq!(shows_in(p, &all_alive, both(t1, 7)), either, "{p:?}");
        }
        assert!(shows_in(local, &all_alive, both(t2, 7)));
        // The Server list shows another terminal: its upload is not in the merged strip either.
        assert!(!shows_in(up, &all_alive, both(t2, 7)));
    }

    #[test]
    fn a_transfer_started_in_the_server_list_shows_there_for_its_terminal_only() {
        let (t1, t2) = (PaneId::alloc(), PaneId::alloc());
        // Drop on the Server list, or its Upload / Download button: the terminal it showed.
        let p = Placement {
            route: StripRoute::Server(Some(t1)),
            runner: Some(7),
        };
        assert!(shows_in(p, &all_alive, server(t1, 7)));
        assert!(!shows_in(p, &all_alive, StripList::Local));
        // The same host's browser shown for another terminal: not there.
        assert!(!shows_in(p, &all_alive, server(t2, 7)));
    }

    #[test]
    fn a_file_dropped_on_a_terminal_shows_under_server_for_that_terminal() {
        let (term, other) = (PaneId::alloc(), PaneId::alloc());
        // Run by whichever browser of the host took it (a Files pane counts too).
        let p = Placement {
            route: StripRoute::Server(Some(term)),
            runner: Some(42),
        };
        assert!(shows_in(p, &all_alive, server(term, 9)));
        assert!(!shows_in(p, &all_alive, server(other, 42)));
    }

    #[test]
    fn a_files_pane_transfer_is_in_no_strip() {
        let p = Placement {
            route: StripRoute::FilesPane,
            runner: Some(3),
        };
        let t = PaneId::alloc();
        assert!(!shows_in(p, &all_alive, StripList::Local));
        assert!(!shows_in(p, &all_alive, server(t, 3)));
    }

    #[test]
    fn in_band_downloads_go_to_this_computer_and_uploads_to_the_terminals_server() {
        let t = PaneId::alloc();
        assert_eq!(
            inband_route(TransferDirection::Download, t),
            StripRoute::Local
        );
        assert_eq!(
            inband_route(TransferDirection::Upload, t),
            StripRoute::Server(Some(t))
        );
        let up = Placement {
            route: inband_route(TransferDirection::Upload, t),
            runner: None,
        };
        assert!(shows_in(
            up,
            &all_alive,
            StripList::Server(ServerShown {
                terminal: Some(t),
                browser: None,
            })
        ));
    }

    #[test]
    fn a_closed_terminal_leaves_its_transfer_under_the_browser_that_runs_it() {
        let (gone, other) = (PaneId::alloc(), PaneId::alloc());
        let dead = move |p: PaneId| p != gone;
        let sftp = Placement {
            route: StripRoute::Server(Some(gone)),
            runner: Some(5),
        };
        // Shown under that browser, whichever terminal it shows now; not under another browser.
        assert!(shows_in(sftp, &dead, server(other, 5)));
        assert!(!shows_in(sftp, &dead, server(other, 6)));
        // An in-band upload has no browser: its terminal is gone, so is the strip row.
        let inband = Placement {
            route: StripRoute::Server(Some(gone)),
            runner: None,
        };
        assert!(!shows_in(
            inband,
            &dead,
            StripList::Server(ServerShown {
                terminal: Some(other),
                browser: None,
            })
        ));
        // A docked browser without a terminal yet: its own list.
        let unowned = Placement {
            route: StripRoute::Server(None),
            runner: Some(5),
        };
        assert!(shows_in(unowned, &all_alive, server(other, 5)));
    }

    #[test]
    fn no_transfer_shows_in_two_lists_of_one_window() {
        let (t1, t2) = (PaneId::alloc(), PaneId::alloc());
        let routes = [
            StripRoute::Local,
            StripRoute::Server(Some(t1)),
            StripRoute::Server(Some(t2)),
            StripRoute::Server(None),
            StripRoute::FilesPane,
        ];
        for route in routes {
            for runner in [None, Some(1), Some(2)] {
                for shown in [
                    ServerShown::default(),
                    ServerShown {
                        terminal: Some(t1),
                        browser: Some(1),
                    },
                    ServerShown {
                        terminal: Some(t2),
                        browser: Some(2),
                    },
                ] {
                    let p = Placement { route, runner };
                    let n = [StripList::Local, StripList::Server(shown)]
                        .into_iter()
                        .filter(|l| shows_in(p, &all_alive, *l))
                        .count();
                    assert!(n <= 1, "{route:?} {runner:?} {shown:?}");
                }
            }
        }
    }

    // ---------------------------------------------------------------- the rail count

    #[test]
    fn the_rail_counts_running_server_transfers_of_terminals_not_focused() {
        let (t1, t2) = (PaneId::alloc(), PaneId::alloc());
        let running = [
            Placement {
                route: StripRoute::Server(Some(t1)),
                runner: Some(1),
            },
            Placement {
                route: StripRoute::Server(Some(t2)),
                runner: Some(1),
            },
            Placement {
                route: StripRoute::Server(Some(t2)),
                runner: None,
            },
            // Never counted: This computer and Files panes have their own lists.
            Placement {
                route: StripRoute::Local,
                runner: Some(1),
            },
            Placement {
                route: StripRoute::FilesPane,
                runner: Some(1),
            },
        ];
        let focus = |t| ServerShown {
            terminal: Some(t),
            browser: Some(1),
        };
        assert_eq!(unfocused_count(&running, &all_alive, focus(t1)), 2);
        assert_eq!(unfocused_count(&running, &all_alive, focus(t2)), 1);
        // A terminal that is not SSH focused (no browser): all three wait for theirs.
        assert_eq!(
            unfocused_count(
                &running,
                &all_alive,
                ServerShown {
                    terminal: Some(PaneId::alloc()),
                    browser: None
                }
            ),
            3
        );
        let u = |running, failed| Unfocused { running, failed };
        assert_eq!(badge_text(u(0, 0)), None);
        assert_eq!(badge_text(u(2, 0)).as_deref(), Some("2"));
        assert!(badge_note(u(0, 0)).is_none());
        assert!(badge_note(u(1, 0)).is_some_and(|t| t.contains("1 transfer runs")));
    }

    #[test]
    fn a_list_shown_for_another_terminal_moves_the_row_to_the_count() {
        let (t1, t2) = (PaneId::alloc(), PaneId::alloc());
        let mut s = StripState::default();
        let now = Instant::now();
        observe(
            &mut s,
            now,
            vec![seen("a", Active, StripRoute::Server(Some(t1)), Some(1))],
            |_| Gone::Dropped,
        );
        assert_eq!(ids(s.visible(server(t1, 1), &all_alive, now)), ["a"]);
        // The Server list now shows t2 (focus moved): the row is not there, the count has it.
        assert!(s.visible(server(t2, 1), &all_alive, now).is_empty());
        let running: Vec<Placement> = s
            .tracked()
            .iter()
            .filter(|t| is_running(t.status))
            .map(|t| t.place)
            .collect();
        assert_eq!(
            unfocused_count(
                &running,
                &all_alive,
                ServerShown {
                    terminal: Some(t2),
                    browser: Some(1)
                }
            ),
            1
        );
        // Focus back on t1: the row is shown again, the count is empty.
        assert_eq!(ids(s.visible(server(t1, 1), &all_alive, now)), ["a"]);
    }

    // ---------------------------------------------------------------- leaving

    #[test]
    fn a_finished_transfer_leaves_five_seconds_after_it_finished() {
        let mut s = StripState::default();
        let t0 = Instant::now();
        observe(
            &mut s,
            t0,
            vec![seen("a", Active, StripRoute::Local, None)],
            |_| Gone::Dropped,
        );
        let t1 = t0 + Duration::from_secs(10);
        observe(
            &mut s,
            t1,
            vec![seen("a", Completed, StripRoute::Local, None)],
            |_| Gone::Dropped,
        );
        assert_eq!(s.next_leave(), Some(t1 + LEAVE_AFTER));
        let just_before = t1 + LEAVE_AFTER - Duration::from_millis(1);
        assert_eq!(
            ids(s.visible(StripList::Local, &all_alive, just_before)),
            ["a"]
        );
        // Drawn at the deadline without a new look: gone already.
        assert!(
            s.visible(StripList::Local, &all_alive, t1 + LEAVE_AFTER)
                .is_empty()
        );
        // Still on the browser's board (finished rows stay there): it does not come back.
        observe(
            &mut s,
            t1 + LEAVE_AFTER,
            vec![seen("a", Completed, StripRoute::Local, None)],
            |_| Gone::Dropped,
        );
        observe(
            &mut s,
            t1 + LEAVE_AFTER * 3,
            vec![seen("a", Completed, StripRoute::Local, None)],
            |_| Gone::Dropped,
        );
        assert!(s.tracked().is_empty());
        assert!(
            s.visible(StripList::Local, &all_alive, t1 + LEAVE_AFTER * 3)
                .is_empty()
        );
        assert_eq!(s.next_leave(), None);
    }

    #[test]
    fn skipped_and_cancelled_leave_like_completed() {
        for st in [Skipped, Cancelled] {
            let mut s = StripState::default();
            let t0 = Instant::now();
            observe(
                &mut s,
                t0,
                vec![seen("a", st, StripRoute::Local, None)],
                |_| Gone::Dropped,
            );
            assert_eq!(s.visible(StripList::Local, &all_alive, t0).len(), 1);
            s.prune(t0 + LEAVE_AFTER);
            assert!(s.tracked().is_empty(), "{st:?}");
        }
    }

    #[test]
    fn a_transfer_that_finished_while_its_list_was_hidden_does_not_come_back() {
        // Nothing draws the list; the state is still told what runs (the window's tick).
        let mut s = StripState::default();
        let t0 = Instant::now();
        observe(
            &mut s,
            t0,
            vec![seen("a", Active, StripRoute::Local, None)],
            |_| Gone::Dropped,
        );
        observe(
            &mut s,
            t0 + Duration::from_secs(1),
            vec![seen("a", Completed, StripRoute::Local, None)],
            |_| Gone::Dropped,
        );
        // The list is shown a minute later.
        let later = t0 + Duration::from_secs(60);
        observe(
            &mut s,
            later,
            vec![seen("a", Completed, StripRoute::Local, None)],
            |_| Gone::Dropped,
        );
        assert!(s.visible(StripList::Local, &all_alive, later).is_empty());
        // Shown at once, while it still runs or failed: it is there.
        let mut s = StripState::default();
        observe(
            &mut s,
            t0,
            vec![
                seen("run", Active, StripRoute::Local, None),
                seen("bad", Failed, StripRoute::Local, None),
            ],
            |_| Gone::Dropped,
        );
        assert_eq!(
            ids(s.visible(StripList::Local, &all_alive, later)),
            ["run", "bad"]
        );
    }

    #[test]
    fn a_failed_transfer_stays_until_dismissed() {
        let mut s = StripState::default();
        let t0 = Instant::now();
        observe(
            &mut s,
            t0,
            vec![seen("a", Failed, StripRoute::Local, None)],
            |_| Gone::Dropped,
        );
        let much_later = t0 + Duration::from_secs(3600);
        observe(
            &mut s,
            much_later,
            vec![seen("a", Failed, StripRoute::Local, None)],
            |_| Gone::Dropped,
        );
        assert_eq!(
            ids(s.visible(StripList::Local, &all_alive, much_later)),
            ["a"]
        );
        assert_eq!(s.next_leave(), None, "no timer for a failed row");
        assert!(s.dismiss("a"));
        assert!(
            s.visible(StripList::Local, &all_alive, much_later)
                .is_empty()
        );
        // Still failed on the board: it stays dismissed.
        observe(
            &mut s,
            much_later,
            vec![seen("a", Failed, StripRoute::Local, None)],
            |_| Gone::Dropped,
        );
        assert!(
            s.visible(StripList::Local, &all_alive, much_later)
                .is_empty()
        );
        // Retried: it runs again, so it is shown again.
        observe(
            &mut s,
            much_later,
            vec![seen("a", Active, StripRoute::Local, None)],
            |_| Gone::Dropped,
        );
        assert_eq!(
            ids(s.visible(StripList::Local, &all_alive, much_later)),
            ["a"]
        );
    }

    #[test]
    fn a_running_transfer_cannot_be_dismissed() {
        let mut s = StripState::default();
        let t0 = Instant::now();
        observe(
            &mut s,
            t0,
            vec![seen("a", Paused, StripRoute::Local, None)],
            |_| Gone::Dropped,
        );
        assert!(!s.dismiss("a"));
        assert!(!s.dismiss("nothing"));
        assert!(
            !s.any_moving(),
            "a paused transfer does not keep the strip looking"
        );
    }

    #[test]
    fn a_retried_failure_starts_its_timer_again_when_it_finishes() {
        let mut s = StripState::default();
        let t0 = Instant::now();
        let at = |n: u64| t0 + Duration::from_secs(n);
        observe(
            &mut s,
            at(0),
            vec![seen("a", Completed, StripRoute::Local, None)],
            |_| Gone::Dropped,
        );
        observe(
            &mut s,
            at(1),
            vec![seen("a", Active, StripRoute::Local, None)],
            |_| Gone::Dropped,
        );
        assert_eq!(s.next_leave(), None);
        observe(
            &mut s,
            at(20),
            vec![seen("a", Completed, StripRoute::Local, None)],
            |_| Gone::Dropped,
        );
        assert_eq!(s.next_leave(), Some(at(20) + LEAVE_AFTER));
    }

    #[test]
    fn a_transfer_that_went_away_takes_its_outcome_or_leaves_at_once() {
        let t0 = Instant::now();
        let t = PaneId::alloc();
        let mut s = StripState::default();
        observe(
            &mut s,
            t0,
            vec![
                seen("done", Active, StripRoute::Local, None),
                seen("bad", Active, StripRoute::Server(Some(t)), None),
                seen("closed", Active, StripRoute::Local, Some(3)),
            ],
            |_| Gone::Dropped,
        );
        // An in-band transfer ended (its terminal says how), a browser closed with its transfer.
        observe(
            &mut s,
            t0 + Duration::from_secs(1),
            Vec::new(),
            |tr| match tr.id.as_str() {
                "done" => Gone::Ended(Completed),
                "bad" => Gone::Ended(Failed),
                _ => Gone::Dropped,
            },
        );
        let now = t0 + Duration::from_secs(2);
        assert_eq!(ids(s.visible(StripList::Local, &all_alive, now)), ["done"]);
        assert!(s.tracked().iter().all(|t| !t.live));
        assert!(!s.any_moving());
        // The failed upload stays under its terminal's Server list until dismissed.
        let list = StripList::Server(ServerShown {
            terminal: Some(t),
            browser: None,
        });
        assert_eq!(ids(s.visible(list, &all_alive, now + LEAVE_AFTER)), ["bad"]);
        assert!(s.dismiss("bad"));
        // Not live any more: nothing is kept for it.
        assert!(s.tracked().iter().all(|t| t.id != "bad"));
        // "done" leaves 5 s after it ended.
        s.prune(t0 + Duration::from_secs(1) + LEAVE_AFTER);
        assert!(s.tracked().is_empty());
    }

    #[test]
    fn the_route_is_the_one_recorded_when_the_strip_first_saw_it() {
        let (t1, t2) = (PaneId::alloc(), PaneId::alloc());
        let mut s = StripState::default();
        let t0 = Instant::now();
        observe(
            &mut s,
            t0,
            vec![seen("a", Active, StripRoute::Server(Some(t1)), Some(1))],
            |_| Gone::Dropped,
        );
        // Whatever a later look says, the row stays with the terminal it started for.
        observe(
            &mut s,
            t0,
            vec![seen("a", Active, StripRoute::Server(Some(t2)), Some(1))],
            |_| Gone::Dropped,
        );
        assert_eq!(s.tracked()[0].place.route, StripRoute::Server(Some(t1)));
    }

    #[test]
    fn rows_are_drawn_running_first_and_capped_at_three() {
        let mut s = StripState::default();
        let t0 = Instant::now();
        observe(
            &mut s,
            t0,
            vec![
                seen("done", Completed, StripRoute::Local, None),
                seen("bad", Failed, StripRoute::Local, None),
                seen("run", Active, StripRoute::Local, None),
            ],
            |_| Gone::Dropped,
        );
        assert_eq!(
            ids(s.visible(StripList::Local, &all_alive, t0)),
            ["run", "bad", "done"]
        );
        assert_eq!(layout(0, false), (0, StripFooter::None));
        assert_eq!(layout(3, false), (3, StripFooter::None));
        assert_eq!(layout(5, false), (3, StripFooter::More(2)));
    }

    /// "+N more" expands the strip to all its rows with "Show less" below; once the rows fit in
    /// the plain strip it is plain again, and stays so when more come later.
    #[test]
    fn more_expands_the_strip_until_its_rows_fit_again() {
        assert_eq!(layout(5, true), (5, StripFooter::Less));
        assert_eq!(layout(40, true), (40, StripFooter::Less));
        // Expanded but only three left: nothing to show less of.
        assert_eq!(layout(3, true), (3, StripFooter::None));
        assert_eq!(layout(0, true), (0, StripFooter::None));
        assert!(keeps_expanded(4));
        assert!(!keeps_expanded(3));
        assert!(!keeps_expanded(0));
    }

    /// Review finding: an expanded strip could take 240 px of a short window. It is bounded by
    /// about six rows or a share of the window, whichever is smaller.
    #[test]
    fn an_expanded_strip_takes_six_rows_or_a_share_of_the_window() {
        let six = EXPANDED_ROWS as f32 * STRIP_ROW_H;
        assert_eq!(expanded_max_h(2000.0), six);
        assert_eq!(expanded_max_h(600.0), 600.0 * EXPANDED_WINDOW_SHARE);
        assert!(expanded_max_h(600.0) < six);
        // A tiny window still shows one row.
        assert_eq!(expanded_max_h(50.0), STRIP_ROW_H);
    }

    // ---------------------------------------------------------------- review round

    #[test]
    fn a_paused_or_waiting_transfer_does_not_keep_the_strip_looking() {
        let mut s = StripState::default();
        let t0 = Instant::now();
        let mut run = seen("run", Active, StripRoute::Local, None);
        observe(&mut s, t0, vec![run.clone()], |_| Gone::Dropped);
        assert!(s.any_moving());
        // Paused (or queued / retrying while offline: the look says it is not moving).
        run.status = Paused;
        run.moving = false;
        observe(&mut s, t0, vec![run.clone()], |_| Gone::Dropped);
        assert!(!s.any_moving());
        assert_eq!(s.next_leave(), None, "nothing to wait for");
        let mut offline = seen("off", Active, StripRoute::Local, None);
        offline.moving = false;
        observe(&mut s, t0, vec![run, offline], |_| Gone::Dropped);
        assert!(!s.any_moving());
    }

    #[test]
    fn the_rail_counts_failed_rows_whose_terminal_is_not_focused() {
        let (t1, t2) = (PaneId::alloc(), PaneId::alloc());
        let mut s = StripState::default();
        let t0 = Instant::now();
        observe(
            &mut s,
            t0,
            vec![
                seen("bad", Failed, StripRoute::Server(Some(t1)), Some(1)),
                seen("run", Active, StripRoute::Server(Some(t1)), Some(1)),
                seen("here", Failed, StripRoute::Server(Some(t2)), Some(1)),
                seen("local", Failed, StripRoute::Local, Some(1)),
            ],
            |_| Gone::Dropped,
        );
        let focus = |t| ServerShown {
            terminal: Some(t),
            browser: Some(1),
        };
        let running = [Placement {
            route: StripRoute::Server(Some(t1)),
            runner: Some(1),
        }];
        let u = Unfocused::of(&running, &s.failed_places(), &all_alive, focus(t2));
        assert_eq!(
            u,
            Unfocused {
                running: 1,
                failed: 1
            }
        );
        assert_eq!(badge_text(u).as_deref(), Some("1!"));
        assert!(badge_note(u).is_some_and(|t| t.contains("1 transfer failed")));
        // The failure alone still shows, as "!".
        assert_eq!(
            badge_text(Unfocused {
                running: 0,
                failed: 2
            })
            .as_deref(),
            Some("!")
        );
        // Dismissed (from its strip when its terminal is focused): not counted any more.
        assert!(s.dismiss("bad"));
        let u = Unfocused::of(&[], &s.failed_places(), &all_alive, focus(t2));
        assert_eq!(u, Unfocused::default());
        assert_eq!(badge_text(u), None);
        // t1 focused: what is left is the failure of t2, which waits for its terminal.
        let u = Unfocused::of(&[], &s.failed_places(), &all_alive, focus(t1));
        assert_eq!(u.failed, 1);
    }

    #[test]
    fn a_reused_in_band_key_is_a_new_transfer_with_its_own_place_and_timers() {
        let (t1, t2) = (PaneId::alloc(), PaneId::alloc());
        let mut s = StripState::default();
        let t0 = Instant::now();
        let at = |n: u64| t0 + Duration::from_secs(n);
        let inband = |status, route| Seen {
            owner: Owner::Terminal(t1),
            ..seen("inband-live:1@9", status, route, None)
        };
        observe(
            &mut s,
            at(0),
            vec![inband(Active, StripRoute::Server(Some(t1)))],
            |_| Gone::Dropped,
        );
        // It failed (its terminal says so): kept, not live.
        observe(&mut s, at(1), Vec::new(), |_| Gone::Ended(Failed));
        assert!(!s.tracked()[0].live);
        // After a reconnect the numbers start again: transfer 1 is a new download.
        observe(
            &mut s,
            at(2),
            vec![inband(Active, StripRoute::Local)],
            |_| Gone::Dropped,
        );
        assert_eq!(s.tracked().len(), 1);
        let t = &s.tracked()[0];
        assert!(t.live);
        assert_eq!(t.status, Active);
        assert_eq!(t.place.route, StripRoute::Local, "its own place");
        assert_eq!(t.ended_at, None);
        let server = StripList::Server(ServerShown {
            terminal: Some(t1),
            browser: None,
        });
        assert!(s.visible(server, &all_alive, at(2)).is_empty());
        assert_eq!(
            ids(s.visible(StripList::Local, &all_alive, at(2))),
            ["inband-live:1@9"]
        );
        // A completed one kept for its 5 s, then the key comes again: fresh timers.
        observe(&mut s, at(3), Vec::new(), |_| Gone::Ended(Completed));
        assert_eq!(s.next_leave(), Some(at(3) + LEAVE_AFTER));
        observe(
            &mut s,
            at(4),
            vec![inband(Active, StripRoute::Server(Some(t2)))],
            |_| Gone::Dropped,
        );
        assert_eq!(s.next_leave(), None);
        assert_eq!(s.tracked()[0].place.route, StripRoute::Server(Some(t2)));
    }

    #[test]
    fn a_failed_in_band_row_goes_when_its_terminal_closes() {
        let t = PaneId::alloc();
        let mut s = StripState::default();
        let t0 = Instant::now();
        let up = Seen {
            owner: Owner::Terminal(t),
            ..seen("inband-live:4@1", Active, StripRoute::Server(Some(t)), None)
        };
        s.observe(t0, vec![up], |_| Gone::Dropped, |_| false);
        s.observe(t0, Vec::new(), |_| Gone::Ended(Failed), |_| false);
        assert_eq!(s.tracked().len(), 1, "kept while its terminal is open");
        // The terminal closed: no list shows it, and nobody could dismiss it.
        s.observe(
            t0,
            Vec::new(),
            |_| Gone::Dropped,
            |o| o == Owner::Terminal(t),
        );
        assert!(s.tracked().is_empty());
        assert!(s.failed_places().is_empty());
    }

    #[test]
    fn a_look_that_misses_a_browser_does_not_bring_back_what_left() {
        let mut s = StripState::default();
        let t0 = Instant::now();
        let at = |n: u64| t0 + Duration::from_secs(n);
        let browser_open = std::cell::Cell::new(true);
        let released = |o: Owner| o == Owner::Browser(1) && !browser_open.get();
        let rows = |done| {
            vec![
                seen("done", done, StripRoute::Local, Some(1)),
                seen("bad", Failed, StripRoute::Local, Some(1)),
            ]
        };
        s.observe(at(0), rows(Active), |_| Gone::Dropped, released);
        s.observe(at(1), rows(Completed), |_| Gone::Dropped, released);
        assert!(s.dismiss("bad"));
        // "done" leaves after its 5 s.
        s.observe(at(7), rows(Completed), |_| Gone::Dropped, released);
        assert!(s.visible(StripList::Local, &all_alive, at(7)).is_empty());
        // One look without the browser (a reconnect swaps it in), then it is back.
        s.observe(at(8), Vec::new(), |_| Gone::Dropped, released);
        s.observe(at(9), rows(Completed), |_| Gone::Dropped, released);
        assert!(
            s.visible(StripList::Local, &all_alive, at(9)).is_empty(),
            "neither the row that left nor the dismissed failure comes back"
        );
        // A finished row the look missed before its 5 s were over does not get 5 s more.
        let mut s2 = StripState::default();
        s2.observe(at(0), rows(Completed), |_| Gone::Dropped, released);
        s2.observe(at(1), Vec::new(), |_| Gone::Dropped, released);
        s2.observe(at(2), rows(Completed), |_| Gone::Dropped, released);
        assert_eq!(
            ids(s2.visible(StripList::Local, &all_alive, at(2))),
            ["bad"]
        );
        // The browser closed: what it left is forgotten.
        browser_open.set(false);
        s.observe(at(10), Vec::new(), |_| Gone::Dropped, released);
        assert!(!s.has_left("done"));
        assert!(!s.has_left("bad"));
    }

    #[test]
    fn this_computers_strip_shows_with_its_list_else_under_the_server_list() {
        assert_eq!(local_strip_at(true, true), LocalStripAt::Local);
        assert_eq!(local_strip_at(true, false), LocalStripAt::Local);
        // This computer hidden (or folded to a bar) and the Server list drawn.
        assert_eq!(local_strip_at(false, true), LocalStripAt::Server);
        assert_eq!(local_strip_at(false, false), LocalStripAt::Nowhere);
    }

    #[test]
    fn the_files_icon_has_one_badge_the_running_count_marked_when_a_failure_waits() {
        let u = |running, failed| Unfocused { running, failed };
        // The waiting transfers are among the ones running in every window: no second number.
        assert_eq!(files_badge_text(3, u(2, 0)).as_deref(), Some("3"));
        assert_eq!(files_badge_text(0, u(0, 0)), None);
        // A failure of an unfocused terminal marks it.
        assert_eq!(files_badge_text(3, u(2, 1)).as_deref(), Some("3!"));
        assert_eq!(files_badge_text(0, u(0, 2)).as_deref(), Some("!"));
        assert_eq!(files_badge_text(12, u(0, 1)).as_deref(), Some("9+!"));
    }

    /// The status bar's running count brings up the list whose strip shows a running transfer:
    /// the focused terminal's Server list when one goes there, else the first one's list.
    #[test]
    fn the_running_count_goes_to_the_list_of_a_running_transfer() {
        let (t1, t2) = (PaneId::alloc(), PaneId::alloc());
        assert_eq!(count_list(&[], Some(t1)), None);
        assert_eq!(count_list(&[StripRoute::FilesPane], Some(t1)), None);
        assert_eq!(
            count_list(&[StripRoute::FilesPane, StripRoute::Local], None),
            Some(CountList::Local)
        );
        assert_eq!(
            count_list(&[StripRoute::Server(None)], None),
            Some(CountList::Server)
        );
        // Several: the focused terminal's Server list wins over the first one.
        let both = [StripRoute::Local, StripRoute::Server(Some(t2))];
        assert_eq!(count_list(&both, Some(t2)), Some(CountList::Server));
        assert_eq!(count_list(&both, Some(t1)), Some(CountList::Local));
        assert_eq!(count_list(&both, None), Some(CountList::Local));
    }
}
