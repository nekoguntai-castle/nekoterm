//! The `open_files` action as a toggle, per tab and host: the decision, as a pure function over
//! the panes of the active tab (the root gathers the facts and acts on the answer).
//!
//! * No Files pane for the host in the tab: **open** one (beside the pane, as before).
//! * One exists and the keyboard is not in it: **focus** it, open nothing.
//! * The keyboard is in it (or the action comes from it): **close** it and give the keyboard back
//!   to the terminal pane it belongs to.
//!
//! "Same host" is a [`HostKey`]: the same bookmark id when the pane was opened from a bookmark
//! (so two bookmarks for one machine are two hosts), otherwise the same connection target, which
//! is user, host name and port (a different user, or another port, on the same machine is a
//! different host). A Files pane copies the key of the terminal it was opened for.
//!
//! Nothing here is remembered between presses: which Files pane belongs to which terminal is
//! worked out from the panes' ids and keys each time, so a pane that moved, closed or was split
//! cannot leave a stale link behind.

use crate::ui::panes::PaneId;

/// What makes two SSH panes "the same host" for the Files toggle.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum HostKey {
    /// Opened from this bookmark.
    Bookmark(String),
    /// No bookmark (quick connect): the connection target.
    Target {
        user: String,
        host: String,
        port: u16,
        /// A private quick connect is never the same host as the same address without Private
        /// (it has its own trust and its own saved state).
        private: bool,
    },
}

/// What the decision needs to know about one pane of the active tab.
#[derive(Clone, Debug)]
pub struct PaneFacts {
    pub id: PaneId,
    /// A Files pane (an SSH view in files mode).
    pub files: bool,
    /// The pane's host; `None` for local, telnet and serial panes.
    pub host: Option<HostKey>,
    /// The pane's session ended or failed. A Files pane in that state is not focused (a new one
    /// opens), but it can still be closed when the keyboard is in it.
    pub ended: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FilesToggle {
    /// Open a new Files pane.
    Open,
    /// Move the keyboard to this existing Files pane.
    Focus(PaneId),
    /// Close this Files pane; `back_to` is the terminal pane of the same host that gets the
    /// keyboard (`None`: no such pane, the workspace's own neighbour rule applies).
    Close {
        files: PaneId,
        back_to: Option<PaneId>,
    },
}

/// May this press close a Files pane? Only when it came from the panes (a terminal or a prompt
/// holds the keyboard, and the Files pane is the active pane) and not from a bookmark's menu. A
/// press made from the sidebar, the quick-connect bar, the palette or a dialog opens or focuses.
pub fn may_close(owner: crate::ui::focus::Layer, from_bookmark_menu: bool) -> bool {
    use crate::ui::focus::Layer;
    !from_bookmark_menu && matches!(owner, Layer::Terminal | Layer::SshPrompt)
}

/// Does moving the keyboard to the Files pane `to` end the tab's zoom? Not when it already has
/// the keyboard: a zoomed Files pane stays zoomed when "Open files" is chosen for it again.
pub fn focus_ends_zoom(to: PaneId, active: PaneId) -> bool {
    to != active
}

/// Decide for `host` in a tab whose panes (layout order) are `panes`, with the keyboard in
/// `active`. `allow_close` is false for entries the keyboard did not come through (the sidebar's
/// bookmark menu): they open or focus, never close.
pub fn decide(
    panes: &[PaneFacts],
    host: &HostKey,
    active: Option<PaneId>,
    allow_close: bool,
) -> FilesToggle {
    let is_mine = |p: &&PaneFacts| p.files && p.host.as_ref() == Some(host);
    // Several (older sessions can have more than one): the one that holds the keyboard wins,
    // else the first that is still usable (an ended or failed one is not worth focusing).
    let pick = panes
        .iter()
        .filter(is_mine)
        .find(|p| Some(p.id) == active)
        .or_else(|| panes.iter().filter(is_mine).find(|p| !p.ended));
    let Some(files) = pick else {
        return FilesToggle::Open;
    };
    if allow_close && Some(files.id) == active {
        let back_to = panes
            .iter()
            .find(|p| !p.files && p.host.as_ref() == Some(host))
            .map(|p| p.id);
        return FilesToggle::Close {
            files: files.id,
            back_to,
        };
    }
    FilesToggle::Focus(files.id)
}

/// What a tab that was just placed means to a waiting bookmark "Open files" request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PendingFiles {
    /// The tab is the one waited for: show its Server view, and the request is done.
    Mine,
    /// Another bookmark's tab: the request keeps waiting.
    Other,
    /// Asked too long ago: it is dropped, whatever this tab is.
    Stale,
}

/// `waiting_for` asked `age` ago (the limit `ttl`); a tab of bookmark `placed` was placed.
pub fn pending_files(
    waiting_for: &str,
    age: std::time::Duration,
    ttl: std::time::Duration,
    placed: &str,
) -> PendingFiles {
    if age >= ttl {
        PendingFiles::Stale
    } else if waiting_for == placed {
        PendingFiles::Mine
    } else {
        PendingFiles::Other
    }
}

/// The terminal pane a bookmark's "Open files" shows the Server view for: a live terminal pane
/// (not a Files pane, not one whose session ended) opened from `bookmark`, the active pane first.
/// The Server view shows the host of the active tab, so the answer is the pane to bring up; with
/// none, the bookmark has no tab and "Open files" opens one (a normal connect).
pub fn bookmark_pane(
    panes: &[PaneFacts],
    bookmark: &str,
    active: Option<PaneId>,
) -> Option<PaneId> {
    let host = HostKey::Bookmark(bookmark.to_string());
    let mine = |p: &&PaneFacts| !p.files && !p.ended && p.host.as_ref() == Some(&host);
    panes
        .iter()
        .filter(mine)
        .find(|p| Some(p.id) == active)
        .or_else(|| panes.iter().find(mine))
        .map(|p| p.id)
}

/// Does the docked browser, connected to `dock`, serve a pane connected to `pane`? A dock is
/// found by [`HostKey`] (the bookmark's id), but what it is connected to can differ: the bookmark
/// was edited (another host or port) after the dock opened, and a tab opened since goes to the
/// new place. Such a dock is not that tab's Server view; the host key alone must not decide.
pub fn dock_serves(dock: &nekoterm_store::Destination, pane: &nekoterm_store::Destination) -> bool {
    same_place(dock, pane)
}

/// What a bookmark reload does about a dock that may be stale, given whether the question to
/// close it was already asked (and not answered by a close, or the dock matching again).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StaleDock {
    /// Ask now, and remember that it was asked.
    Ask,
    /// Asked already: the question stands (or was declined), do not ask again.
    Wait,
    /// Not stale: forget that it was asked.
    Forget,
}

pub fn stale_dock_step(outdated: bool, asked: bool) -> StaleDock {
    match (outdated, asked) {
        (true, false) => StaleDock::Ask,
        (true, true) => StaleDock::Wait,
        (false, _) => StaleDock::Forget,
    }
}

/// The same host and port: the user name is not part of a place (it may be asked for, typed in the
/// tab, or come from ssh_config).
fn same_place(a: &nekoterm_store::Destination, b: &nekoterm_store::Destination) -> bool {
    let (ah, ap, _) = a.parts();
    let (bh, bp, _) = b.parts();
    ah == bh && ap == bp
}

/// Is a dock connected to `dock` out of date for a bookmark that now says `stored`? Only the host
/// and the port are compared: the user name may be asked for or come from ssh_config, so it
/// says nothing about an edit.
pub fn dock_outdated(
    dock: &nekoterm_store::Destination,
    stored: &nekoterm_store::Destination,
) -> bool {
    let (dh, dp, _) = dock.parts();
    let (sh, sp, _) = stored.parts();
    dh != sh || dp != sp
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_waiting_open_files_request_belongs_to_the_tab_of_its_bookmark_until_it_is_old() {
        use super::{PendingFiles, pending_files};
        use std::time::Duration;
        let ttl = Duration::from_secs(300);
        let s = Duration::from_secs;
        assert_eq!(pending_files("a", s(1), ttl, "a"), PendingFiles::Mine);
        assert_eq!(pending_files("a", s(1), ttl, "b"), PendingFiles::Other);
        assert_eq!(pending_files("a", s(300), ttl, "a"), PendingFiles::Stale);
        assert_eq!(pending_files("a", s(999), ttl, "b"), PendingFiles::Stale);
    }

    use super::*;

    fn bm(s: &str) -> HostKey {
        HostKey::Bookmark(s.into())
    }
    fn target(user: &str, host: &str, port: u16) -> HostKey {
        HostKey::Target {
            user: user.into(),
            host: host.into(),
            port,
            private: false,
        }
    }
    fn term(host: Option<HostKey>) -> PaneFacts {
        PaneFacts {
            id: PaneId::alloc(),
            files: false,
            host,
            ended: false,
        }
    }
    fn files(host: HostKey) -> PaneFacts {
        PaneFacts {
            id: PaneId::alloc(),
            files: true,
            host: Some(host),
            ended: false,
        }
    }

    #[test]
    fn a_private_connection_is_not_the_same_host_as_the_same_address() {
        let t = term(Some(target("u", "h", 22)));
        let mut private = target("u", "h", 22);
        if let HostKey::Target { private: p, .. } = &mut private {
            *p = true;
        }
        let f = files(private.clone());
        assert_eq!(
            decide(&[t.clone(), f], &target("u", "h", 22), Some(t.id), true),
            FilesToggle::Open
        );
        let tp = term(Some(private.clone()));
        let f = files(target("u", "h", 22));
        assert_eq!(
            decide(&[tp.clone(), f], &private, Some(tp.id), true),
            FilesToggle::Open
        );
    }

    #[test]
    fn an_ended_files_pane_is_not_focused_but_can_be_closed_from_inside() {
        let t = term(Some(bm("a")));
        let mut f = files(bm("a"));
        f.ended = true;
        let panes = [t.clone(), f.clone()];
        assert_eq!(
            decide(&panes, &bm("a"), Some(t.id), true),
            FilesToggle::Open
        );
        assert_eq!(
            decide(&panes, &bm("a"), Some(f.id), true),
            FilesToggle::Close {
                files: f.id,
                back_to: Some(t.id)
            }
        );
        // A live one beside the ended one is the one focused.
        let live = files(bm("a"));
        assert_eq!(
            decide(&[t.clone(), f, live.clone()], &bm("a"), Some(t.id), true),
            FilesToggle::Focus(live.id)
        );
    }

    #[test]
    fn only_the_panes_may_close_a_files_pane() {
        use crate::ui::focus::Layer;
        assert!(may_close(Layer::Terminal, false));
        assert!(may_close(Layer::SshPrompt, false));
        for l in [
            Layer::Sidebar,
            Layer::QuickConnect,
            Layer::Palette,
            Layer::Menu,
            Layer::Modal(1),
        ] {
            assert!(!may_close(l, false), "{l:?} must not close");
        }
        assert!(
            !may_close(Layer::Terminal, true),
            "the bookmark menu never closes"
        );
    }

    #[test]
    fn a_bookmarks_open_files_brings_up_its_live_terminal_pane() {
        let other = term(Some(bm("b")));
        let mine = term(Some(bm("a")));
        let mine_active = term(Some(bm("a")));
        let mut ended = term(Some(bm("a")));
        ended.ended = true;
        let f = files(bm("a"));
        // The pane that holds the keyboard wins; else the first live one.
        let all = [
            other.clone(),
            f.clone(),
            ended.clone(),
            mine.clone(),
            mine_active.clone(),
        ];
        assert_eq!(
            bookmark_pane(&all, "a", Some(mine_active.id)),
            Some(mine_active.id)
        );
        assert_eq!(bookmark_pane(&all, "a", Some(other.id)), Some(mine.id));
        // A Files pane, an ended pane and another bookmark's pane are no tab for it.
        assert_eq!(bookmark_pane(&[other, f, ended], "a", None), None);
        assert_eq!(bookmark_pane(&[], "a", None), None);
    }

    #[test]
    fn focusing_the_pane_that_already_has_the_keyboard_keeps_the_zoom() {
        let (a, b) = (PaneId::alloc(), PaneId::alloc());
        assert!(!focus_ends_zoom(a, a));
        assert!(focus_ends_zoom(a, b));
    }

    #[test]
    fn the_first_press_opens() {
        let t = term(Some(bm("a")));
        assert_eq!(
            decide(std::slice::from_ref(&t), &bm("a"), Some(t.id), true),
            FilesToggle::Open
        );
    }

    #[test]
    fn a_second_press_from_the_terminal_focuses_instead_of_opening_another() {
        let t = term(Some(bm("a")));
        let f = files(bm("a"));
        assert_eq!(
            decide(&[t.clone(), f.clone()], &bm("a"), Some(t.id), true),
            FilesToggle::Focus(f.id)
        );
    }

    #[test]
    fn a_press_in_the_files_pane_closes_it_and_returns_to_its_terminal() {
        let other = term(Some(bm("b")));
        let t = term(Some(bm("a")));
        let f = files(bm("a"));
        assert_eq!(
            decide(&[other, t.clone(), f.clone()], &bm("a"), Some(f.id), true),
            FilesToggle::Close {
                files: f.id,
                back_to: Some(t.id)
            }
        );
    }

    #[test]
    fn a_files_pane_alone_in_its_tab_closes_with_nowhere_to_return() {
        let f = files(bm("a"));
        assert_eq!(
            decide(std::slice::from_ref(&f), &bm("a"), Some(f.id), true),
            FilesToggle::Close {
                files: f.id,
                back_to: None
            }
        );
    }

    #[test]
    fn another_hosts_files_pane_does_not_count() {
        let t = term(Some(bm("a")));
        let f = files(bm("b"));
        assert_eq!(
            decide(&[t.clone(), f], &bm("a"), Some(t.id), true),
            FilesToggle::Open
        );
    }

    #[test]
    fn same_host_means_same_user_name_and_port() {
        let t = term(Some(target("u", "h", 22)));
        for other in [
            target("v", "h", 22),
            target("u", "h", 2222),
            target("u", "g", 22),
            bm("h"),
        ] {
            let f = files(other);
            assert_eq!(
                decide(&[t.clone(), f], &target("u", "h", 22), Some(t.id), true),
                FilesToggle::Open
            );
        }
        let f = files(target("u", "h", 22));
        assert_eq!(
            decide(
                &[t.clone(), f.clone()],
                &target("u", "h", 22),
                Some(t.id),
                true
            ),
            FilesToggle::Focus(f.id)
        );
    }

    #[test]
    fn two_terminals_of_one_host_share_the_one_files_pane() {
        let a = term(Some(bm("a")));
        let b = term(Some(bm("a")));
        let f = files(bm("a"));
        let panes = [a.clone(), f.clone(), b.clone()];
        assert_eq!(
            decide(&panes, &bm("a"), Some(b.id), true),
            FilesToggle::Focus(f.id)
        );
        assert_eq!(
            decide(&panes, &bm("a"), Some(f.id), true),
            FilesToggle::Close {
                files: f.id,
                back_to: Some(a.id)
            }
        );
    }

    #[test]
    fn the_menu_entry_never_closes() {
        let f = files(bm("a"));
        assert_eq!(
            decide(std::slice::from_ref(&f), &bm("a"), Some(f.id), false),
            FilesToggle::Focus(f.id)
        );
    }

    #[test]
    fn with_older_duplicates_the_one_holding_the_keyboard_is_the_one_closed() {
        let t = term(Some(bm("a")));
        let f1 = files(bm("a"));
        let f2 = files(bm("a"));
        let panes = [t.clone(), f1.clone(), f2.clone()];
        assert_eq!(
            decide(&panes, &bm("a"), Some(f2.id), true),
            FilesToggle::Close {
                files: f2.id,
                back_to: Some(t.id)
            }
        );
        assert_eq!(
            decide(&panes, &bm("a"), Some(t.id), true),
            FilesToggle::Focus(f1.id)
        );
    }
}

#[cfg(test)]
mod dock_identity_tests {
    use super::*;
    use nekoterm_store::Destination;

    fn d(host: &str, port: u16, user: &str) -> Destination {
        Destination::new(host, port, user)
    }

    #[test]
    fn a_dock_for_a_bookmark_whose_host_was_edited_is_not_shared_with_a_new_tab() {
        let old = d("old.example", 22, "alice");
        assert!(dock_serves(&old, &d("old.example", 22, "alice")));
        assert!(dock_serves(&old, &d("OLD.example", 22, "alice")));
        assert!(!dock_serves(&old, &d("new.example", 22, "alice")));
        assert!(!dock_serves(&old, &d("old.example", 2222, "alice")));
        // The user name is not compared: a tab at the user prompt, or with another typed user,
        // is still the same place (as `dock_outdated`).
        assert!(dock_serves(&old, &d("old.example", 22, "bob")));
        assert!(dock_serves(&old, &d("old.example", 22, "")));
    }

    #[test]
    fn a_stale_dock_asks_once_until_it_closes_or_matches_again() {
        assert_eq!(stale_dock_step(true, false), StaleDock::Ask);
        assert_eq!(stale_dock_step(true, true), StaleDock::Wait);
        assert_eq!(stale_dock_step(false, true), StaleDock::Forget);
        assert_eq!(stale_dock_step(false, false), StaleDock::Forget);
    }

    #[test]
    fn a_dock_is_retired_when_its_bookmarks_host_or_port_changed() {
        let dock = d("old.example", 22, "alice");
        assert!(!dock_outdated(&dock, &d("old.example", 22, "alice")));
        assert!(dock_outdated(&dock, &d("new.example", 22, "alice")));
        assert!(dock_outdated(&dock, &d("old.example", 2200, "alice")));
        // The user name alone is not an edit of the place (asked for, or from ssh_config).
        assert!(!dock_outdated(&dock, &d("old.example", 22, "")));
        assert!(!dock_outdated(&dock, &d("old.example", 22, "bob")));
    }
}
