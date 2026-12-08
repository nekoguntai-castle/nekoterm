//! What happens to a tab's window-side state when the tab moves to another window (dragged onto
//! it, or torn off into a new one). Plain data and functions; the window side is
//! `Root::detach_tab_for_transfer` / `Root::adopt_detached_tab` and the hub's
//! `transfer_tab_to_window` / `tear_off_tab_to_new_window`.
//!
//! Decisions:
//! * A tab that hosts a tmux gateway does not move: the gateway's tmux tabs are in this window
//!   and its tmux state is this window's. The user is told to detach tmux first. A tmux tab
//!   itself stays in the window of its gateway, and says so.
//! * What the Files view keeps for the moved panes (their Server view places, what "Follow
//!   terminal folder" saw) goes with them, in the same move.
//! * The docked Server view of a host goes with the tab when no pane of that host is left in this
//!   window: a move is not a close, so its listing and transfers go along and nothing is asked.
//!   When a pane of the host stays, the browser stays with it.
//! * The receiving window keeps its own docked browser of that host if it has one: the arriving
//!   one is closed. While the arriving one has transfers running the move is refused instead
//!   (checked before the move starts).

/// Why a tab may not move to another window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// The tab hosts a tmux gateway.
    TmuxGateway,
    /// The tab is a tmux tab (mirrored from a tmux window).
    TmuxTab,
    /// A docked Server view would come along with running transfers, and the receiving window
    /// has its own for that host.
    DockBusy,
}

impl Refused {
    /// The toast that says why.
    pub fn message(self) -> &'static str {
        match self {
            Refused::TmuxGateway => "Detach tmux first",
            Refused::TmuxTab => "A tmux tab stays in the window of its tmux gateway",
            Refused::DockBusy => {
                "Finish or cancel the file transfers of this host first: the other window has \
                 its own Server view for it"
            }
        }
    }
}

/// May this tab leave its window? `is_tmux_tab`: it is a tmux tab; `hosts_tmux_gateway`: one of
/// its panes is a tmux gateway (in any phase, the question included).
pub fn refusal(is_tmux_tab: bool, hosts_tmux_gateway: bool) -> Option<Refused> {
    if is_tmux_tab {
        Some(Refused::TmuxTab)
    } else if hosts_tmux_gateway {
        Some(Refused::TmuxGateway)
    } else {
        None
    }
}

/// What the window a tab leaves does with its docked Server view of a host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DockOnMove {
    /// A pane of the host stays in this window: so does the browser.
    Stay,
    /// The host's panes all left with the tab: the browser goes with them.
    Travel,
    /// No pane of the host here or in the tab: the usual after-close rules (`dock_fate`).
    Reap,
}

/// `host_stays`: a pane of the host is still in this window; `host_in_moved_tab`: a pane of the
/// moved tab is of the host.
pub fn dock_on_move(host_stays: bool, host_in_moved_tab: bool) -> DockOnMove {
    if host_stays {
        DockOnMove::Stay
    } else if host_in_moved_tab {
        DockOnMove::Travel
    } else {
        DockOnMove::Reap
    }
}

/// What the receiving window does with a docked browser that came with a tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DockArrival {
    /// It has none of that host: this one is docked here.
    Install,
    /// It has its own: the arriving one is closed (its places came along and are restored there).
    Retire,
}

pub fn dock_arrival(here_has_dock: bool) -> DockArrival {
    if here_has_dock {
        DockArrival::Retire
    } else {
        DockArrival::Install
    }
}

/// Checked before a move to an existing window starts: refused when an arriving browser with
/// transfers running would be closed there.
pub fn dock_arrival_refusal(here_has_dock: bool, arriving_busy: bool) -> Option<Refused> {
    (here_has_dock && arriving_busy).then_some(Refused::DockBusy)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tmux_gateway_tab_is_refused_with_detach_tmux_first() {
        // Review finding K6: moving a gateway tab detached tmux silently and closed its tmux tabs.
        assert_eq!(refusal(false, true), Some(Refused::TmuxGateway));
        assert_eq!(Refused::TmuxGateway.message(), "Detach tmux first");
        // A tmux tab was refused with no word.
        assert_eq!(refusal(true, false), Some(Refused::TmuxTab));
        assert!(!Refused::TmuxTab.message().is_empty());
        assert_eq!(refusal(false, false), None);
    }

    #[test]
    fn the_docked_browser_goes_with_the_last_panes_of_its_host() {
        // Review finding H3: the browser stayed behind and was closed, or asked about, in the old
        // window, its transfers cancelled.
        assert_eq!(dock_on_move(false, true), DockOnMove::Travel);
        assert_eq!(dock_on_move(true, true), DockOnMove::Stay);
        assert_eq!(dock_on_move(true, false), DockOnMove::Stay);
        assert_eq!(dock_on_move(false, false), DockOnMove::Reap);
    }

    #[test]
    fn an_arriving_browser_gives_way_to_the_one_already_there_unless_busy() {
        assert_eq!(dock_arrival(false), DockArrival::Install);
        assert_eq!(dock_arrival(true), DockArrival::Retire);
        assert_eq!(dock_arrival_refusal(true, true), Some(Refused::DockBusy));
        assert_eq!(dock_arrival_refusal(true, false), None);
        assert_eq!(dock_arrival_refusal(false, true), None);
    }
}
