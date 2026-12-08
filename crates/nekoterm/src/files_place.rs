//! Where the docked Server view was for each SSH terminal, so that switching terminals and back
//! finds the browser where that terminal left it. Plain data and functions; the window side is
//! `root/left.rs` (`server_place_check`) and the browser side is `FilesView::place` /
//! `FilesView::restore_place`.
//!
//! Decisions:
//! * One docked browser (one SFTP connection) stays per host. A place (folder, scroll offset,
//!   selection by name, filter text) is kept per SSH terminal pane, keyed by pane id and host key,
//!   so a pane id that came back with another host never finds a record of the old host.
//! * Each docked browser has an owner: the terminal whose place it shows. When the active pane is
//!   an SSH terminal of that host and not the owner, the owner's place is saved and the new
//!   terminal's place is restored. A terminal seen for the first time keeps the folder shown, with
//!   no selection or filter ("Follow terminal folder" then moves it as before).
//! * Focus inside the dock does not change the active pane, and a Files pane in a tab is not a
//!   terminal: neither changes the owner.
//! * The switch waits only while the browser is not connected or a dialog of it is open
//!   (`browser_ready`); the owner stays until then, the check runs again when a dialog of it
//!   closes and when it connects, and "Follow terminal folder" does not look meanwhile
//!   (`follow_may_look`). A path being typed is ended by the switch (its text dropped, as a click
//!   elsewhere drops it); a hidden browser switches too. The filter text is part of the place:
//!   it is saved, and the box is emptied for the next terminal even with the keyboard in it.
//! * A restored folder that can no longer be listed falls back to its parent, up to the root, then
//!   the home folder once (`restore_fallback`), with the reason shown.
//! * Records of panes that are gone are dropped when a pane or tab closes. Nothing is saved to
//!   disk. A tab moved to another window takes the records of its panes along (`tab_move`).

use nekoterm_core::ssh::sftp::RemotePath;
use std::collections::HashMap;
use std::hash::Hash;

/// What to do about a docked browser when the active pane is a terminal of its host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Switch<P> {
    /// The browser already shows this terminal's place.
    Same,
    /// Not now (the browser is not ready); the owner stays and the check runs again later.
    Wait,
    /// Save the browser's place into `save_into`'s record (None: no live owner to save for),
    /// make the active terminal the owner, and restore its record (`restore`) or start it fresh.
    Change { save_into: Option<P>, restore: bool },
}

/// `owner`: the terminal the browser shows the place of (None for a browser that has not shown
/// one yet). `owner_alive`: that pane still exists. `has_record`: the active pane has a record
/// for this host.
pub fn on_active<P: Copy + Eq>(
    owner: Option<P>,
    active: P,
    ready: bool,
    owner_alive: bool,
    has_record: bool,
) -> Switch<P> {
    if owner == Some(active) {
        return Switch::Same;
    }
    if !ready {
        return Switch::Wait;
    }
    Switch::Change {
        save_into: owner.filter(|_| owner_alive),
        restore: has_record,
    }
}

/// What the switch looks at in the host's docked browser.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BrowserFacts {
    pub connected: bool,
    /// One of its dialogs (permissions, compare, conflicts) is open.
    pub dialog_open: bool,
    /// The user is typing a path in it. Does not hold the switch: the edit ends only once focus
    /// has left the field, after the check ran, and nothing would run it again. The switch ends
    /// the edit (the typed text is dropped, as a click elsewhere drops it).
    pub editing_path: bool,
    /// The panel shows it. Does not hold the switch either (showing the view does not always run
    /// the check; switching a hidden browser's place only lists a folder).
    pub shown: bool,
}

/// Can the browser change places now? Not while it is not connected or a dialog of it is open
/// (the root runs the check again when one of its dialogs closes and when it connects).
pub fn browser_ready(f: BrowserFacts) -> bool {
    f.connected && !f.dialog_open
}

/// May "Follow terminal folder" look at the active terminal now? Not while the switch to it
/// waits: the browser still shows another terminal's place, and a look noted now would count as
/// that terminal's first visit.
pub fn follow_may_look<P>(s: &Switch<P>) -> bool {
    !matches!(s, Switch::Wait)
}

/// Where to go when a restored folder could not be listed (it was removed, or is no longer
/// readable): its parent, and from the root the home folder once (`home_tried`). None: give up
/// (the folder shown stays, with the error).
pub fn restore_fallback(
    failed: &RemotePath,
    home: Option<&RemotePath>,
    home_tried: bool,
) -> Option<RemotePath> {
    if let Some(p) = failed.parent().filter(|p| p != failed) {
        return Some(p);
    }
    match home {
        Some(h) if !home_tried && h != failed => Some(h.clone()),
        _ => None,
    }
}

/// The saved places, keyed by (pane, host).
#[derive(Debug)]
pub struct Places<P, H, T> {
    map: HashMap<(P, H), T>,
}

impl<P, H, T> Default for Places<P, H, T> {
    fn default() -> Self {
        Places {
            map: HashMap::new(),
        }
    }
}

impl<P: Copy + Eq + Hash, H: Clone + Eq + Hash, T> Places<P, H, T> {
    pub fn save(&mut self, pane: P, host: H, place: T) {
        self.map.insert((pane, host), place);
    }

    pub fn get(&self, pane: P, host: &H) -> Option<&T> {
        self.map.get(&(pane, host.clone()))
    }

    pub fn has(&self, pane: P, host: &H) -> bool {
        self.get(pane, host).is_some()
    }

    /// Keep only the records of terminals that exist now with the host they have now. Returns how
    /// many were dropped.
    pub fn retain_live(&mut self, live: &[(P, H)]) -> usize {
        let before = self.map.len();
        self.map
            .retain(|(p, h), _| live.iter().any(|(lp, lh)| lp == p && lh == h));
        before - self.map.len()
    }

    /// Take out the records of `panes` (a tab moving to another window takes them along).
    pub fn take_panes(&mut self, panes: &[P]) -> Vec<((P, H), T)> {
        let keys: Vec<(P, H)> = self
            .map
            .keys()
            .filter(|(p, _)| panes.contains(p))
            .cloned()
            .collect();
        keys.into_iter()
            .filter_map(|k| self.map.remove_entry(&k))
            .collect()
    }

    /// Add records taken from another window's `Places`.
    pub fn absorb(&mut self, records: Vec<((P, H), T)>) {
        self.map.extend(records);
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.map.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_owner_again_changes_nothing_even_when_not_ready() {
        assert_eq!(on_active(Some(1), 1, true, true, true), Switch::Same);
        assert_eq!(on_active(Some(1), 1, false, true, false), Switch::Same);
    }

    #[test]
    fn another_terminal_waits_for_a_ready_browser() {
        assert_eq!(on_active(Some(1), 2, false, true, true), Switch::Wait);
        assert_eq!(on_active(None, 2, false, false, false), Switch::Wait);
    }

    #[test]
    fn another_terminal_saves_the_owner_and_restores_or_starts_fresh() {
        assert_eq!(
            on_active(Some(1), 2, true, true, true),
            Switch::Change {
                save_into: Some(1),
                restore: true
            }
        );
        // First time seen: nothing to restore, the folder shown stays.
        assert_eq!(
            on_active(Some(1), 2, true, true, false),
            Switch::Change {
                save_into: Some(1),
                restore: false
            }
        );
        // A closed owner gets no record; a new browser has no owner to save for.
        assert_eq!(
            on_active(Some(1), 2, true, false, true),
            Switch::Change {
                save_into: None,
                restore: true
            }
        );
        assert_eq!(
            on_active(None, 2, true, false, false),
            Switch::Change {
                save_into: None,
                restore: false
            }
        );
    }

    fn facts() -> BrowserFacts {
        BrowserFacts {
            connected: true,
            dialog_open: false,
            editing_path: false,
            shown: true,
        }
    }

    #[test]
    fn typing_a_path_or_a_hidden_view_does_not_hold_the_switch() {
        // Review finding: the path edit ends only after focus has moved, and nothing ran the
        // check again, so a switch made while typing waited until some later focus change.
        assert!(browser_ready(BrowserFacts {
            editing_path: true,
            ..facts()
        }));
        // Showing the view again does not always run the check either: switch while hidden.
        assert!(browser_ready(BrowserFacts {
            shown: false,
            ..facts()
        }));
        assert!(browser_ready(facts()));
    }

    #[test]
    fn not_connected_or_a_dialog_holds_the_switch() {
        assert!(!browser_ready(BrowserFacts {
            connected: false,
            ..facts()
        }));
        assert!(!browser_ready(BrowserFacts {
            dialog_open: true,
            ..facts()
        }));
    }

    #[test]
    fn following_does_not_look_while_the_switch_waits() {
        // Review finding: a look noted while the browser still showed the old terminal's place
        // made the new terminal's first visit never follow.
        assert!(!follow_may_look(&Switch::<u32>::Wait));
        assert!(follow_may_look(&Switch::<u32>::Same));
        assert!(follow_may_look(&Switch::Change {
            save_into: Some(1u32),
            restore: true
        }));
    }

    #[test]
    fn a_failed_restore_falls_back_to_the_parent_then_home_once() {
        let rp = |s: &str| RemotePath::from(s);
        let home = rp("/home/u");
        assert_eq!(
            restore_fallback(&rp("/srv/gone/deeper"), Some(&home), false),
            Some(rp("/srv/gone"))
        );
        assert_eq!(
            restore_fallback(&rp("/srv"), Some(&home), false),
            Some(rp("/"))
        );
        // The root failed: home, once.
        assert_eq!(
            restore_fallback(&rp("/"), Some(&home), false),
            Some(home.clone())
        );
        assert_eq!(restore_fallback(&rp("/"), Some(&home), true), None);
        assert_eq!(restore_fallback(&rp("/"), None, false), None);
        // Home itself is not tried again as its own fallback.
        assert_eq!(restore_fallback(&rp("/"), Some(&rp("/")), false), None);
        // The whole chain ends: from a deep path every step goes up, then home, then stops.
        let (mut p, mut tried, mut steps) = (rp("/a/b/c"), false, 0);
        while let Some(next) = restore_fallback(&p, Some(&home), tried) {
            tried |= next == home;
            p = next;
            steps += 1;
            assert!(steps < 20, "the fallback chain must end");
        }
        assert!(tried);
    }

    #[test]
    fn records_are_per_pane_and_host() {
        let mut p: Places<u32, &str, &str> = Places::default();
        p.save(1, "a", "/a1");
        p.save(2, "a", "/a2");
        p.save(3, "b", "/b3");
        assert_eq!(p.get(1, &"a"), Some(&"/a1"));
        assert_eq!(p.get(2, &"a"), Some(&"/a2"));
        assert_eq!(p.get(3, &"b"), Some(&"/b3"));
        // The same pane id with another host has no record.
        assert!(!p.has(1, &"b"));
        p.save(1, "a", "/a1/sub");
        assert_eq!(p.get(1, &"a"), Some(&"/a1/sub"));
        assert_eq!(p.len(), 3);
    }

    #[test]
    fn records_of_closed_or_retargeted_panes_are_dropped() {
        let mut p: Places<u32, &str, &str> = Places::default();
        p.save(1, "a", "/a1");
        p.save(2, "a", "/a2");
        p.save(3, "b", "/b3");
        // Pane 2 closed; pane 3 now belongs to host c (an id reused or a retarget).
        let dropped = p.retain_live(&[(1, "a"), (3, "c")]);
        assert_eq!(dropped, 2);
        assert!(p.has(1, &"a"));
        assert!(!p.has(2, &"a"));
        assert!(!p.has(3, &"b"));
        assert!(!p.has(3, &"c"));
        assert_eq!(p.retain_live(&[]), 1);
        assert_eq!(p.len(), 0);
    }

    #[test]
    fn records_of_moved_panes_go_to_the_other_window() {
        // Review finding H3: a tab moved to another window lost its Server view places (the old
        // window dropped them as panes that were gone).
        let mut here: Places<u32, &str, &str> = Places::default();
        here.save(1, "a", "/a1");
        here.save(2, "a", "/a2");
        here.save(3, "b", "/b3");
        let mut moved = here.take_panes(&[2, 3]);
        moved.sort();
        assert_eq!(moved, vec![((2, "a"), "/a2"), ((3, "b"), "/b3")]);
        assert_eq!(here.len(), 1);
        assert!(here.has(1, &"a"));
        let mut there: Places<u32, &str, &str> = Places::default();
        there.absorb(moved);
        assert_eq!(there.get(2, &"a"), Some(&"/a2"));
        assert_eq!(there.get(3, &"b"), Some(&"/b3"));
    }
}
