//! What happens to a tab's window-side state when the tab moves to another window (dragged onto
//! it, or torn off into a new one). Plain data and functions; the window side is
//! `Root::detach_tab_for_transfer` / `Root::adopt_detached_tab` (with `Root::take_moved_files` /
//! `Root::adopt_moved_files`) and the hub's `transfer_tab_to_window` /
//! `tear_off_tab_to_new_window`. The drop overlay asks the same refusal (`Root::tab_move_refusal`).
//!
//! Decisions:
//! * A tab that hosts a tmux gateway does not move: the gateway's tmux tabs are in this window
//!   and its tmux state is this window's. With tmux attached (or attaching) the user is told to
//!   detach tmux first, with how many tmux windows a move would close; with the tmux question still open, to answer it first (the question and
//!   the output tmux holds back meanwhile belong to this window). A tmux tab itself stays in the
//!   window of its gateway, and says so.
//! * What the Files view keeps for the moved panes (their Server view places, what "Follow
//!   terminal folder" saw) goes with them, in the same move. The place a docked browser shows for
//!   its owner terminal is only in the browser: it is written into those records first, whenever
//!   the owner moves (`owner_on_move`). A browser that goes while its owner stays (the owner's
//!   host changed since) arrives without an owner: nothing of a pane of another window is kept.
//! * The docked Server view of a host goes with the tab when no pane of that host is left in this
//!   window: a move is not a close, so its listing, transfers and strip rows go along and nothing
//!   is asked. When a pane of the host stays, the browser stays with it. A move never touches any
//!   other browser (closing an orphaned one is for closes, which may ask).
//! * Drop uploads queued for a browser still opening, and the opening itself, travel with the tab
//!   (`MovedQueue` in `Root::take_moved_files`): a move rolled back puts them back as they were;
//!   once another window has the tab they are dropped there, with a message that says so
//!   (`QUEUED_UPLOAD_MOVED`), because the connection was being opened by the window left.
//! * The receiving window keeps its own docked browser of that host if it has one: the arriving
//!   one is closed. While the arriving one has transfers running, or a question open (a password
//!   or host-key prompt, one of its dialogs), the move is refused instead (checked before the
//!   move starts).

/// Why a tab may not move to another window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// The tab hosts a tmux gateway that is attached (`windows`: its tmux windows, each a tab
    /// here) or still attaching.
    TmuxGateway { windows: usize, attaching: bool },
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
    /// Connects that wait for their turn to ask about password manager entries may be for panes
    /// of this tab, and would not find them in the other window.
    ConnectsWaiting,
}

impl Refused {
    /// The toast that says why. The tmux gateway's is the owner's approved wording (decision 2a)
    /// with the real count.
    pub fn message(self) -> String {
        match self {
            Refused::TmuxGateway {
                attaching: true, ..
            } => "Detach tmux first: tmux is still attaching in this tab".into(),
            Refused::TmuxGateway { windows: 1, .. } => {
                "Detach tmux first: moving this tab would close its 1 tmux window".into()
            }
            Refused::TmuxGateway { windows: 0, .. } => {
                "Detach tmux first: moving this tab would end its tmux session".into()
            }
            Refused::TmuxGateway { windows, .. } => {
                format!("Detach tmux first: moving this tab would close its {windows} tmux windows")
            }
            Refused::TmuxQuestion => {
                "Answer the tmux question first: Attach native tabs, or Detach / Keep raw".into()
            }
            Refused::TmuxTab => "A tmux tab stays in the window of its tmux gateway".into(),
            Refused::DockBusy => "Finish or cancel the file transfers of this host first: the \
                                  other window has its own Server view for it"
                .into(),
            Refused::DockAsking => "Answer the question in this host's Server view first: the \
                                    other window has its own Server view for it"
                .into(),
            Refused::ConnectsWaiting => {
                "Connections are still being prepared in this window. Try again in a moment.".into()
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
    /// One of its panes is a gateway that is attaching or attached; `windows`: the tmux windows
    /// its gateways show as tabs.
    Gateway { windows: usize, attaching: bool },
    /// It is a tmux tab.
    TmuxTab,
}

/// May this tab leave its window?
pub fn refusal(tmux: TabTmux) -> Option<Refused> {
    match tmux {
        TabTmux::None => None,
        TabTmux::Question => Some(Refused::TmuxQuestion),
        TabTmux::Gateway { windows, attaching } => {
            Some(Refused::TmuxGateway { windows, attaching })
        }
        TabTmux::TmuxTab => Some(Refused::TmuxTab),
    }
}

/// Why a tab may not be put beside another tab (docked as a split) inside the window. One rule for
/// the drag, the menu, the palette and the drop; it never says "move out of the window" (that is
/// [`Refused`], for a move to another window). A tab hosting a tmux gateway may be docked: its
/// tmux windows stay where they are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SplitRefusal {
    /// The tab is a tmux window (its panes are mirrored from the tmux server).
    TmuxWindow,
    /// The tab has only floating panes: there is nothing tiled to put a tab beside.
    OnlyFloating,
    /// The tab closed (or moved away) while the choice was open: there is nothing to go beside.
    Gone,
}

impl SplitRefusal {
    /// The few words a disabled list row or menu entry carries.
    pub fn reason(self) -> &'static str {
        match self {
            SplitRefusal::TmuxWindow => "tmux window",
            SplitRefusal::OnlyFloating => "only floating panes",
            SplitRefusal::Gone => "tab closed",
        }
    }

    /// The sentence for a toast or a drag cue.
    pub fn message(self) -> String {
        match self {
            SplitRefusal::TmuxWindow => {
                "A tmux window cannot be split with another tab: it belongs to its tmux session"
                    .into()
            }
            SplitRefusal::OnlyFloating => {
                "This tab has only floating panes: there is nothing to split beside".into()
            }
            SplitRefusal::Gone => "That tab was closed meanwhile".into(),
        }
    }
}

/// May a tab be moved into another tab's split (as the tab that moves)? `tmux_refused`: what
/// `Root::tmux_refuses_move` says for it.
pub fn split_refusal(tmux_refused: bool) -> Option<SplitRefusal> {
    tmux_refused.then_some(SplitRefusal::TmuxWindow)
}

/// May a tab be the one another tab is put beside? As [`split_refusal`], and it needs tiled panes.
pub fn split_target_refusal(tmux_refused: bool, has_tiled: bool) -> Option<SplitRefusal> {
    split_refusal(tmux_refused).or((!has_tiled).then_some(SplitRefusal::OnlyFloating))
}

/// [`split_target_refusal`] for a tab that may have closed meanwhile: `tab` is `None` when it is
/// gone, else `(tmux_refused, has_tiled)`.
pub fn split_target_refusal_of(tab: Option<(bool, bool)>) -> Option<SplitRefusal> {
    match tab {
        Some((tmux_refused, has_tiled)) => split_target_refusal(tmux_refused, has_tiled),
        None => Some(SplitRefusal::Gone),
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

/// Where a docked browser's owner (the terminal whose place it shows) is when a tab moves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Owner {
    /// The browser has none.
    None,
    /// It is one of the moved panes.
    Moved,
    /// It is not (it stays in this window, or is gone).
    NotMoved,
}

/// What a move does with a docked browser's owner (the terminal whose place it shows).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OwnerOnMove {
    /// The owner did not move and neither does the browser (or there is no owner).
    Unaffected,
    /// The browser goes but its owner does not (its host changed since it became owner): the
    /// browser arrives without an owner and no place is written for it.
    LeftBehind,
    /// The owner moved and the browser stays: the owner's place is written into its records (they
    /// move with it) and the browser has no owner any more.
    LeavesBrowser,
    /// The owner moved with the browser: its place is written into its records too, for a
    /// receiving window that keeps its own browser (`DockArrival::Retire`).
    WithBrowser,
}

pub fn owner_on_move(owner: Owner, dock: DockOnMove) -> OwnerOnMove {
    match (owner, dock) {
        (Owner::None, _) => OwnerOnMove::Unaffected,
        (Owner::NotMoved, DockOnMove::Travel) => OwnerOnMove::LeftBehind,
        (Owner::NotMoved, DockOnMove::Stay | DockOnMove::Untouched) => OwnerOnMove::Unaffected,
        (Owner::Moved, DockOnMove::Travel) => OwnerOnMove::WithBrowser,
        (Owner::Moved, DockOnMove::Stay | DockOnMove::Untouched) => OwnerOnMove::LeavesBrowser,
    }
}

/// What a window that adopts a tab does with the drop uploads and browser opening that travelled
/// with it (`MovedQueue`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueArrival {
    /// It is the window they came from (the move was rolled back): they are put back.
    Restore,
    /// Another window: the opening ran in the window left, so the uploads are dropped, saying so.
    Drop,
}

pub fn queue_arrival(back_home: bool) -> QueueArrival {
    if back_home {
        QueueArrival::Restore
    } else {
        QueueArrival::Drop
    }
}

/// Said in the window a tab arrived in when drop uploads waited for its browser to open in the
/// window it left.
pub const QUEUED_UPLOAD_MOVED: &str = "The queued upload was cancelled: its terminal moved to \
     this window before the file transfer connection opened. Drop the files on it again.";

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
        let gw = |windows, attaching| refusal(TabTmux::Gateway { windows, attaching });
        // The owner's approved wording (decision 2a), with the count and its plural right.
        assert_eq!(
            gw(1, false).map(Refused::message).as_deref(),
            Some("Detach tmux first: moving this tab would close its 1 tmux window")
        );
        assert_eq!(
            gw(3, false).map(Refused::message).as_deref(),
            Some("Detach tmux first: moving this tab would close its 3 tmux windows")
        );
        assert_eq!(
            gw(0, true).map(Refused::message).as_deref(),
            Some("Detach tmux first: tmux is still attaching in this tab")
        );
        assert!(gw(0, false).is_some_and(|r| r.message().starts_with("Detach tmux first")));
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
            owner_on_move(Owner::Moved, DockOnMove::Stay),
            OwnerOnMove::LeavesBrowser
        );
        assert_eq!(
            owner_on_move(Owner::Moved, DockOnMove::Travel),
            OwnerOnMove::WithBrowser
        );
        // A browser that goes without its owner leaves the owner behind.
        assert_eq!(
            owner_on_move(Owner::NotMoved, DockOnMove::Travel),
            OwnerOnMove::LeftBehind
        );
        for d in [DockOnMove::Stay, DockOnMove::Travel, DockOnMove::Untouched] {
            assert_eq!(owner_on_move(Owner::None, d), OwnerOnMove::Unaffected);
        }
        assert_eq!(
            owner_on_move(Owner::NotMoved, DockOnMove::Stay),
            OwnerOnMove::Unaffected
        );
    }

    #[test]
    fn queued_uploads_go_back_on_a_rollback_and_are_dropped_elsewhere() {
        assert_eq!(queue_arrival(true), QueueArrival::Restore);
        assert_eq!(queue_arrival(false), QueueArrival::Drop);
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
