//! What happens to a tab's window-side state when the tab moves to another window (dragged onto
//! it, or torn off into a new one). Plain data and functions; the window side is
//! `Root::detach_tab_for_transfer` / `Root::adopt_detached_tab` (with `Root::take_moved_files` /
//! `Root::adopt_moved_files`) and the hub's `transfer_tab_to_window` /
//! `tear_off_tab_to_new_window`. The drop overlay asks the same refusal (`Root::tab_move_refusal`).
//!
//! Decisions:
//! * A tab that hosts a tmux gateway does not move: the gateway's tmux tabs are in this window
//!   and its tmux state is this window's. With tmux attached (or attaching) the user is told to
//!   detach tmux first; with the tmux question still open, to answer it first (the question and
//!   the output tmux holds back meanwhile belong to this window). A tmux tab itself stays in the
//!   window of its gateway, and says so.
//! * What the Files view keeps for the moved panes (their Server view places, what "Follow
//!   terminal folder" saw) goes with them, in the same move. The place a docked browser shows for
//!   its owner terminal is only in the browser: it is written into those records first, whenever
//!   the owner moves (`owner_on_move`).
//! * The docked Server view of a host goes with the tab when no pane of that host is left in this
//!   window: a move is not a close, so its listing, transfers and strip rows go along and nothing
//!   is asked. When a pane of the host stays, the browser stays with it. A move never touches any
//!   other browser (closing an orphaned one is for closes, which may ask).
//! * Drop uploads queued for a browser still opening cannot follow their terminal: when the host's
//!   last pane leaves, they are dropped with a message that says so (`QUEUED_UPLOAD_MOVED`).
//! * The receiving window keeps its own docked browser of that host if it has one: the arriving
//!   one is closed. While the arriving one has transfers running, or a question open (a password
//!   or host-key prompt, one of its dialogs), the move is refused instead (checked before the
//!   move starts).

/// Why a tab may not move to another window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// The tab hosts a tmux gateway that is attached or attaching.
    TmuxGateway,
    /// The tab hosts a tmux gateway whose question (attach or keep raw) is not answered.
    TmuxQuestion,
    /// The tab is a tmux tab (mirrored from a tmux window).
    TmuxTab,
    /// A docked Server view would come along with running transfers, and the receiving window
    /// has its own for that host.
    DockBusy,
    /// A docked Server view would come along with a question open, and the receiving window has
    /// its own for that host.
    DockAsking,
}

impl Refused {
    /// The toast that says why.
    pub fn message(self) -> &'static str {
        match self {
            Refused::TmuxGateway => "Detach tmux first",
            Refused::TmuxQuestion => {
                "Answer the tmux question first: Attach native tabs, or Detach / Keep raw"
            }
            Refused::TmuxTab => "A tmux tab stays in the window of its tmux gateway",
            Refused::DockBusy => {
                "Finish or cancel the file transfers of this host first: the other window has \
                 its own Server view for it"
            }
            Refused::DockAsking => {
                "Answer the question in this host's Server view first: the other window has its \
                 own Server view for it"
            }
        }
    }
}

/// The part a tab plays in tmux.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TabTmux {
    /// None.
    None,
    /// One of its panes is a gateway with the tmux question open (nothing attached yet).
    Question,
    /// One of its panes is a gateway that is attaching or attached.
    Gateway,
    /// It is a tmux tab.
    TmuxTab,
}

/// May this tab leave its window?
pub fn refusal(tmux: TabTmux) -> Option<Refused> {
    match tmux {
        TabTmux::None => None,
        TabTmux::Question => Some(Refused::TmuxQuestion),
        TabTmux::Gateway => Some(Refused::TmuxGateway),
        TabTmux::TmuxTab => Some(Refused::TmuxTab),
    }
}

/// What the window a tab leaves does with its docked Server view of a host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DockOnMove {
    /// A pane of the host stays in this window: so does the browser.
    Stay,
    /// The host's panes all left with the tab: the browser goes with them.
    Travel,
    /// No pane of the host here or in the tab: the move leaves it alone.
    Untouched,
}

/// `host_stays`: a pane of the host is still in this window; `host_in_moved_tab`: a pane of the
/// moved tab is of the host.
pub fn dock_on_move(host_stays: bool, host_in_moved_tab: bool) -> DockOnMove {
    if host_stays {
        DockOnMove::Stay
    } else if host_in_moved_tab {
        DockOnMove::Travel
    } else {
        DockOnMove::Untouched
    }
}

/// What a move does with a docked browser's owner (the terminal whose place it shows).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OwnerOnMove {
    /// The owner did not move.
    Unaffected,
    /// The owner moved and the browser stays: the owner's place is written into its records (they
    /// move with it) and the browser has no owner any more.
    LeavesBrowser,
    /// The owner moved with the browser: its place is written into its records too, for a
    /// receiving window that keeps its own browser (`DockArrival::Retire`).
    WithBrowser,
}

pub fn owner_on_move(owner_moved: bool, dock: DockOnMove) -> OwnerOnMove {
    match (owner_moved, dock) {
        (false, _) => OwnerOnMove::Unaffected,
        (true, DockOnMove::Travel) => OwnerOnMove::WithBrowser,
        (true, DockOnMove::Stay | DockOnMove::Untouched) => OwnerOnMove::LeavesBrowser,
    }
}

/// Said when the host's last pane moved away while drop uploads waited for its browser to open.
pub const QUEUED_UPLOAD_MOVED: &str = "The queued upload was cancelled: its terminal moved to \
     another window. Drop the files on it there again.";

/// What the receiving window does with a docked browser that came with a tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DockArrival {
    /// It has none of that host: this one is docked here.
    Install,
    /// It has its own: the arriving one is closed, after the place it showed for its owner is
    /// written into this window's records (`OwnerOnMove`).
    Retire,
}

pub fn dock_arrival(here_has_dock: bool) -> DockArrival {
    if here_has_dock {
        DockArrival::Retire
    } else {
        DockArrival::Install
    }
}

/// What a browser that would come along is doing (`Root::travelling_docks`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DockActivity {
    /// Transfers run (or wait) in it.
    pub transfers: bool,
    /// A question is open in it: a password or host-key prompt, or one of its dialogs.
    pub asking: bool,
}

/// Checked before a move to an existing window starts: refused when an arriving browser that is
/// doing something would be closed there.
pub fn dock_arrival_refusal(here_has_dock: bool, arriving: DockActivity) -> Option<Refused> {
    if !here_has_dock {
        None
    } else if arriving.transfers {
        Some(Refused::DockBusy)
    } else if arriving.asking {
        Some(Refused::DockAsking)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tmux_gateway_tab_is_refused_with_words_for_its_phase() {
        // Review finding K6: moving a gateway tab detached tmux silently and closed its tmux tabs.
        assert_eq!(refusal(TabTmux::Gateway), Some(Refused::TmuxGateway));
        assert_eq!(Refused::TmuxGateway.message(), "Detach tmux first");
        // The question is open: its banner's buttons are named.
        assert_eq!(refusal(TabTmux::Question), Some(Refused::TmuxQuestion));
        let m = Refused::TmuxQuestion.message();
        assert!(m.contains("Attach native tabs") && m.contains("Detach / Keep raw"));
        // A tmux tab was refused with no word.
        assert_eq!(refusal(TabTmux::TmuxTab), Some(Refused::TmuxTab));
        assert!(!Refused::TmuxTab.message().is_empty());
        assert_eq!(refusal(TabTmux::None), None);
    }

    #[test]
    fn the_docked_browser_goes_with_the_last_panes_of_its_host() {
        // Review finding H3: the browser stayed behind and was closed, or asked about, in the old
        // window, its transfers cancelled. A browser of another host is left alone.
        assert_eq!(dock_on_move(false, true), DockOnMove::Travel);
        assert_eq!(dock_on_move(true, true), DockOnMove::Stay);
        assert_eq!(dock_on_move(true, false), DockOnMove::Stay);
        assert_eq!(dock_on_move(false, false), DockOnMove::Untouched);
    }

    #[test]
    fn a_moved_owner_has_its_place_written_whatever_the_browser_does() {
        assert_eq!(
            owner_on_move(true, DockOnMove::Stay),
            OwnerOnMove::LeavesBrowser
        );
        assert_eq!(
            owner_on_move(true, DockOnMove::Travel),
            OwnerOnMove::WithBrowser
        );
        for d in [DockOnMove::Stay, DockOnMove::Travel, DockOnMove::Untouched] {
            assert_eq!(owner_on_move(false, d), OwnerOnMove::Unaffected);
        }
    }

    #[test]
    fn an_arriving_browser_gives_way_unless_it_is_doing_something() {
        let idle = DockActivity::default();
        let busy = DockActivity {
            transfers: true,
            asking: false,
        };
        let asking = DockActivity {
            transfers: false,
            asking: true,
        };
        assert_eq!(dock_arrival(false), DockArrival::Install);
        assert_eq!(dock_arrival(true), DockArrival::Retire);
        assert_eq!(dock_arrival_refusal(true, busy), Some(Refused::DockBusy));
        assert_eq!(
            dock_arrival_refusal(true, asking),
            Some(Refused::DockAsking)
        );
        assert_eq!(dock_arrival_refusal(true, idle), None);
        assert_eq!(dock_arrival_refusal(false, busy), None);
        assert_eq!(dock_arrival_refusal(false, asking), None);
    }
}
