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

use std::collections::HashSet;
use std::time::{Duration, Instant};

use nekoterm_store::{TransferDirection, TransferStatus};

use crate::ui::panes::PaneId;

/// How long a finished transfer stays in the strip.
pub const LEAVE_AFTER: Duration = Duration::from_secs(5);
/// The most rows a strip draws; the rest are counted on one line.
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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placement {
    pub route: StripRoute,
    pub runner: Option<u64>,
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
}

/// Does the strip of `list` show a transfer placed at `p`? `alive`: is that terminal still open.
/// A transfer whose terminal closed (or that never had one) shows under the Server list of the
/// browser that runs it.
pub fn shows_in(p: Placement, alive: &dyn Fn(PaneId) -> bool, list: StripList) -> bool {
    match (p.route, list) {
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

/// The badge text for that count ("9+" past nine), None for none.
pub fn badge_text(n: usize) -> Option<String> {
    crate::transfers_view::badge_text(n)
}

/// The sentence for the rail icon's tooltip while there is such a count.
pub fn badge_note(n: usize) -> Option<String> {
    match n {
        0 => None,
        1 => Some(
            " 1 transfer runs for a terminal that is not focused; it shows here when that terminal is."
                .to_string(),
        ),
        n => Some(format!(
            " {n} transfers run for terminals that are not focused; each shows here when its terminal is."
        )),
    }
}

/// `(drawn, more)`: how many of `n` rows the strip draws and how many it only counts.
pub fn layout(n: usize) -> (usize, usize) {
    (n.min(STRIP_ROWS), n.saturating_sub(STRIP_ROWS))
}

/// One transfer as the live lists show it now.
#[derive(Clone, Debug)]
pub struct Seen<R> {
    pub id: String,
    pub status: TransferStatus,
    pub place: Placement,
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

/// Everything the strips of one window hold: the transfers seen, and the ids that left (timed out
/// or dismissed) while they are still live, so they do not come back.
#[derive(Clone, Debug)]
pub struct StripState<R> {
    tracked: Vec<Tracked<R>>,
    left: HashSet<String>,
}

impl<R> Default for StripState<R> {
    fn default() -> Self {
        StripState {
            tracked: Vec::new(),
            left: HashSet::new(),
        }
    }
}

impl<R> StripState<R> {
    /// Take in the live transfers as they are at `now`. `gone` says what became of a held one that
    /// is not among them any more.
    pub fn observe(
        &mut self,
        now: Instant,
        seen: Vec<Seen<R>>,
        gone: impl Fn(&Tracked<R>) -> Gone,
    ) {
        let ids: HashSet<String> = seen.iter().map(|s| s.id.clone()).collect();
        // A left id that is no longer live cannot come back as the same transfer.
        self.left.retain(|id| ids.contains(id));
        for s in seen {
            if let Some(t) = self.tracked.iter_mut().find(|t| t.id == s.id) {
                t.status = s.status;
                t.row = s.row;
                t.live = true;
                if is_running(s.status) || s.status == TransferStatus::Failed {
                    // Started again (Retry): it leaves again only when it finishes again.
                    t.ended_at = None;
                } else if leaves_by_itself(s.status) && t.ended_at.is_none() {
                    t.ended_at = Some(now);
                }
                continue;
            }
            if self.left.contains(&s.id) {
                if !is_running(s.status) {
                    continue;
                }
                // A dismissed or finished transfer that runs again (Retry) is shown again.
                self.left.remove(&s.id);
            }
            self.tracked.push(Tracked {
                ended_at: leaves_by_itself(s.status).then_some(now),
                id: s.id,
                place: s.place,
                status: s.status,
                row: s.row,
                live: true,
            });
        }
        let mut dropped: Vec<String> = Vec::new();
        for t in self
            .tracked
            .iter_mut()
            .filter(|t| t.live && !ids.contains(&t.id))
        {
            t.live = false;
            match gone(t) {
                Gone::Ended(st) => {
                    t.status = st;
                    if leaves_by_itself(st) {
                        t.ended_at.get_or_insert(now);
                    } else {
                        // Failed stays until dismissed; anything else (still "running" by the
                        // last look) is not running any more and has no outcome to show.
                        t.ended_at = None;
                        if st != TransferStatus::Failed {
                            dropped.push(t.id.clone());
                        }
                    }
                }
                Gone::Dropped => dropped.push(t.id.clone()),
            }
        }
        self.tracked.retain(|t| !dropped.contains(&t.id));
        self.prune(now);
    }

    /// Take out what has been finished for [`LEAVE_AFTER`].
    pub fn prune(&mut self, now: Instant) {
        let left = &mut self.left;
        self.tracked.retain(|t| {
            if t.gone_by(now) {
                if t.live {
                    left.insert(t.id.clone());
                }
                false
            } else {
                true
            }
        });
    }

    /// The x on a row: a transfer that does not run any more leaves the strip (it stays in the
    /// History). False when there is no such row or it still runs.
    pub fn dismiss(&mut self, id: &str) -> bool {
        let Some(i) = self.tracked.iter().position(|t| t.id == id) else {
            return false;
        };
        if is_running(self.tracked[i].status) {
            return false;
        }
        let t = self.tracked.remove(i);
        if t.live {
            self.left.insert(t.id);
        }
        true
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

    /// Something held still runs (the live lists must be looked at again soon).
    pub fn any_running(&self) -> bool {
        self.tracked.iter().any(|t| t.live && is_running(t.status))
    }

    /// When the next finished row leaves.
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
            row: (),
        }
    }

    fn all_alive(_: PaneId) -> bool {
        true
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
        assert_eq!(badge_text(0), None);
        assert_eq!(badge_text(2).as_deref(), Some("2"));
        assert!(badge_note(0).is_none());
        assert!(badge_note(1).is_some_and(|t| t.contains("1 transfer")));
    }

    #[test]
    fn a_list_shown_for_another_terminal_moves_the_row_to_the_count() {
        let (t1, t2) = (PaneId::alloc(), PaneId::alloc());
        let mut s = StripState::default();
        let now = Instant::now();
        s.observe(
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
        s.observe(t0, vec![seen("a", Active, StripRoute::Local, None)], |_| {
            Gone::Dropped
        });
        let t1 = t0 + Duration::from_secs(10);
        s.observe(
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
        s.observe(
            t1 + LEAVE_AFTER,
            vec![seen("a", Completed, StripRoute::Local, None)],
            |_| Gone::Dropped,
        );
        s.observe(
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
            s.observe(t0, vec![seen("a", st, StripRoute::Local, None)], |_| {
                Gone::Dropped
            });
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
        s.observe(t0, vec![seen("a", Active, StripRoute::Local, None)], |_| {
            Gone::Dropped
        });
        s.observe(
            t0 + Duration::from_secs(1),
            vec![seen("a", Completed, StripRoute::Local, None)],
            |_| Gone::Dropped,
        );
        // The list is shown a minute later.
        let later = t0 + Duration::from_secs(60);
        s.observe(
            later,
            vec![seen("a", Completed, StripRoute::Local, None)],
            |_| Gone::Dropped,
        );
        assert!(s.visible(StripList::Local, &all_alive, later).is_empty());
        // Shown at once, while it still runs or failed: it is there.
        let mut s = StripState::default();
        s.observe(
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
        s.observe(t0, vec![seen("a", Failed, StripRoute::Local, None)], |_| {
            Gone::Dropped
        });
        let much_later = t0 + Duration::from_secs(3600);
        s.observe(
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
        s.observe(
            much_later,
            vec![seen("a", Failed, StripRoute::Local, None)],
            |_| Gone::Dropped,
        );
        assert!(
            s.visible(StripList::Local, &all_alive, much_later)
                .is_empty()
        );
        // Retried: it runs again, so it is shown again.
        s.observe(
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
        s.observe(t0, vec![seen("a", Paused, StripRoute::Local, None)], |_| {
            Gone::Dropped
        });
        assert!(!s.dismiss("a"));
        assert!(!s.dismiss("nothing"));
        assert!(s.any_running());
    }

    #[test]
    fn a_retried_failure_starts_its_timer_again_when_it_finishes() {
        let mut s = StripState::default();
        let t0 = Instant::now();
        let at = |n: u64| t0 + Duration::from_secs(n);
        s.observe(
            at(0),
            vec![seen("a", Completed, StripRoute::Local, None)],
            |_| Gone::Dropped,
        );
        s.observe(
            at(1),
            vec![seen("a", Active, StripRoute::Local, None)],
            |_| Gone::Dropped,
        );
        assert_eq!(s.next_leave(), None);
        s.observe(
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
        s.observe(
            t0,
            vec![
                seen("done", Active, StripRoute::Local, None),
                seen("bad", Active, StripRoute::Server(Some(t)), None),
                seen("closed", Active, StripRoute::Local, Some(3)),
            ],
            |_| Gone::Dropped,
        );
        // An in-band transfer ended (its terminal says how), a browser closed with its transfer.
        s.observe(t0 + Duration::from_secs(1), Vec::new(), |tr| {
            match tr.id.as_str() {
                "done" => Gone::Ended(Completed),
                "bad" => Gone::Ended(Failed),
                _ => Gone::Dropped,
            }
        });
        let now = t0 + Duration::from_secs(2);
        assert_eq!(ids(s.visible(StripList::Local, &all_alive, now)), ["done"]);
        assert!(s.tracked().iter().all(|t| !t.live));
        assert!(!s.any_running());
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
        s.observe(
            t0,
            vec![seen("a", Active, StripRoute::Server(Some(t1)), Some(1))],
            |_| Gone::Dropped,
        );
        // Whatever a later look says, the row stays with the terminal it started for.
        s.observe(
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
        s.observe(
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
        assert_eq!(layout(0), (0, 0));
        assert_eq!(layout(3), (3, 0));
        assert_eq!(layout(5), (3, 2));
    }
}
