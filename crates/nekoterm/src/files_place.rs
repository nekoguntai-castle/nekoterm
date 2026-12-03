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
//! * The switch waits while the browser is not ready: not connected, not shown, a dialog of it
//!   open, or a path being typed in it (the typed text belongs to the terminal it was started for;
//!   Enter or Esc ends it, and so does a click elsewhere, as before). The owner stays until then.
//! * Records of panes that are gone are dropped when a pane or tab closes. Nothing is saved to
//!   disk.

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
}
