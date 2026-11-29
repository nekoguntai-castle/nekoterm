//! "Save as bookmark" after a quick connect, without a window: when to offer it, to which tab,
//! and how to tell that the place is a bookmark already.
//!
//! A quick connect that logged in offers once, in a small bar (not a modal), to save what was
//! typed as a bookmark. Never in a Private tab (a private connection is not even tracked), never
//! for a place that already is a bookmark, and "Not now" ends it for that tab; a reconnect of the
//! same tab does not offer again.

use crate::quick_form;
use crate::recent;
use nekoterm_store::{Bookmark, BookmarkSummary};
use std::collections::HashMap;
use std::hash::Hash;

/// Where one tab stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// Not logged in yet.
    Connecting,
    /// Logged in; the bookmarks are being compared with the place.
    Checking,
    /// The bar is up.
    Offered,
    /// "Not now".
    Dismissed,
    /// "Save as bookmark" was pressed: the editor is open (or was); the new bookmark is waited for.
    Saving,
    /// Nothing more to do (already a bookmark, or the bookmark was made).
    Done,
}

struct Entry {
    text: String,
    phase: Phase,
}

/// The tabs whose connection came from quick connect, and what each one's offer is doing. `K` is
/// the tab (pane) id.
pub struct Tracker<K> {
    map: HashMap<K, Entry>,
}

impl<K> Default for Tracker<K> {
    fn default() -> Self {
        Tracker {
            map: HashMap::new(),
        }
    }
}

impl<K: Copy + Eq + Hash> Tracker<K> {
    /// A tab was opened from quick-connect `text`. A private one is not tracked at all, so no bar
    /// can ever be shown for it; the answer says whether it is tracked.
    pub fn track(&mut self, key: K, text: &str, private: bool) -> bool {
        if private {
            self.map.remove(&key);
            return false;
        }
        self.map.insert(
            key,
            Entry {
                text: text.trim().to_string(),
                phase: Phase::Connecting,
            },
        );
        true
    }

    /// The tab logged in. Returns the address to compare with the bookmarks, once: a reconnect
    /// of the same tab, or a tab that was not tracked, gives `None`.
    pub fn established(&mut self, key: K) -> Option<String> {
        let e = self.map.get_mut(&key)?;
        if e.phase != Phase::Connecting {
            return None;
        }
        e.phase = Phase::Checking;
        Some(e.text.clone())
    }

    /// The comparison with the bookmarks is done: offer, unless the place already is one.
    pub fn checked(&mut self, key: K, already_bookmarked: bool) {
        if let Some(e) = self.map.get_mut(&key)
            && e.phase == Phase::Checking
        {
            e.phase = if already_bookmarked {
                Phase::Done
            } else {
                Phase::Offered
            };
        }
    }

    /// The address the bar is up for, if it is.
    pub fn offer(&self, key: K) -> Option<&str> {
        let e = self.map.get(&key)?;
        (e.phase == Phase::Offered).then_some(e.text.as_str())
    }

    /// "Not now": no more offers for this tab.
    pub fn dismiss(&mut self, key: K) {
        if let Some(e) = self.map.get_mut(&key)
            && e.phase == Phase::Offered
        {
            e.phase = Phase::Dismissed;
        }
    }

    /// "Save as bookmark": the bar goes, the editor opens on this address (returned).
    pub fn accept(&mut self, key: K) -> Option<String> {
        let e = self.map.get_mut(&key)?;
        if e.phase != Phase::Offered {
            return None;
        }
        e.phase = Phase::Saving;
        Some(e.text.clone())
    }

    /// Tabs waiting for the bookmark their editor makes (with the address they were opened from).
    pub fn saving(&self) -> Vec<(K, String)> {
        self.map
            .iter()
            .filter(|(_, e)| e.phase == Phase::Saving)
            .map(|(k, e)| (*k, e.text.clone()))
            .collect()
    }

    /// The bookmark was made.
    pub fn saved(&mut self, key: K) {
        if let Some(e) = self.map.get_mut(&key)
            && e.phase == Phase::Saving
        {
            e.phase = Phase::Done;
        }
    }

    /// Keep only the tabs `alive` says are still open.
    pub fn retain(&mut self, alive: impl Fn(&K) -> bool) {
        self.map.retain(|k, _| alive(k));
    }
}

/// The bookmark editor's starting point for an address: host, port, user, protocol and baud as the
/// address names them (the same reading the Recent list's "Save" uses). Never a password.
pub fn prefill(text: &str) -> Result<Bookmark, String> {
    quick_form::bookmark_for(text)
}

/// Could this bookmark be the place `text` goes to? A cheap look at the summary (kind and host),
/// to know which bookmarks to read in full for [`matching_bookmark`].
pub fn could_match(text: &str, b: &BookmarkSummary) -> bool {
    let Ok(want) = prefill(text) else {
        return false;
    };
    b.kind == want.session.kind_str() && b.host.eq_ignore_ascii_case(want.session.host())
}

/// The bookmark that goes to the place `text` names (same protocol, host, port and, for SSH, user).
pub fn matching_bookmark<'a>(text: &str, candidates: &'a [Bookmark]) -> Option<&'a Bookmark> {
    let want = recent::destination_of_text(text)?;
    candidates
        .iter()
        .find(|b| recent::destination_of_bookmark(b).as_deref() == Some(want.as_str()))
}

/// The bookmarks in `tree` that go to the place `text` names, read in full.
pub fn bookmarks_for(
    store: &nekoterm_store::Store,
    tree: &nekoterm_store::model::Tree,
    text: &str,
) -> Vec<Bookmark> {
    let (_, index) = crate::sidebar::build_nodes(tree);
    let found: Vec<Bookmark> = index
        .values()
        .filter_map(|n| match n {
            crate::sidebar::NodeInfo::Bookmark(b) if could_match(text, b) => {
                store.get_bookmark(&b.id).ok()
            }
            _ => None,
        })
        .collect();
    match matching_bookmark(text, &found) {
        Some(m) => vec![m.clone()],
        None => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_store::Session;

    type T = Tracker<u32>;

    fn offered(t: &mut T, key: u32, text: &str) {
        assert!(t.track(key, text, false));
        assert_eq!(t.established(key).as_deref(), Some(text));
        t.checked(key, false);
    }

    #[test]
    fn a_login_offers_once_after_the_check() {
        let mut t = T::default();
        assert!(t.track(1, "alice@host", false));
        assert_eq!(t.offer(1), None, "not before the login");
        assert_eq!(t.established(1).as_deref(), Some("alice@host"));
        assert_eq!(t.offer(1), None, "not before the bookmarks were compared");
        t.checked(1, false);
        assert_eq!(t.offer(1), Some("alice@host"));
    }

    #[test]
    fn a_private_tab_is_never_tracked_and_never_offered() {
        let mut t = T::default();
        for text in ["alice@host", "telnet://router", "serial:COM3?baud=9600"] {
            assert!(!t.track(7, text, true), "{text}");
            assert_eq!(t.established(7), None);
            t.checked(7, false);
            assert_eq!(t.offer(7), None);
            assert_eq!(t.accept(7), None);
        }
        // A tab id that was tracked and is now reused by a private connection drops the old entry.
        assert!(t.track(8, "alice@host", false));
        assert!(!t.track(8, "alice@host", true));
        assert_eq!(t.established(8), None);
        assert_eq!(t.offer(8), None);
    }

    #[test]
    fn a_place_that_is_a_bookmark_is_not_offered() {
        let mut t = T::default();
        assert!(t.track(1, "alice@host", false));
        t.established(1);
        t.checked(1, true);
        assert_eq!(t.offer(1), None);
        assert_eq!(t.accept(1), None);
        assert!(t.saving().is_empty());
    }

    #[test]
    fn not_now_ends_the_offer_for_that_tab_only() {
        let mut t = T::default();
        offered(&mut t, 1, "alice@host");
        offered(&mut t, 2, "bob@other");
        t.dismiss(1);
        assert_eq!(t.offer(1), None);
        assert_eq!(t.offer(2), Some("bob@other"));
        // A reconnect of the dismissed tab logs in again: no new offer.
        assert_eq!(t.established(1), None);
        t.checked(1, false);
        assert_eq!(t.offer(1), None);
    }

    #[test]
    fn a_reconnect_does_not_offer_again() {
        let mut t = T::default();
        offered(&mut t, 1, "alice@host");
        assert_eq!(t.established(1), None, "the second login of the tab");
        assert_eq!(t.offer(1), Some("alice@host"), "still the one offer");
    }

    #[test]
    fn saving_waits_for_the_bookmark_and_then_is_done() {
        let mut t = T::default();
        offered(&mut t, 1, "alice@host:2222");
        assert_eq!(t.accept(1).as_deref(), Some("alice@host:2222"));
        assert_eq!(t.offer(1), None, "the bar goes");
        assert_eq!(t.accept(1), None, "not twice");
        assert_eq!(t.saving(), vec![(1, "alice@host:2222".to_string())]);
        t.saved(1);
        assert!(t.saving().is_empty());
        assert_eq!(t.offer(1), None);
    }

    #[test]
    fn closed_tabs_are_forgotten() {
        let mut t = T::default();
        offered(&mut t, 1, "a@h");
        offered(&mut t, 2, "b@h");
        t.retain(|k| *k == 2);
        assert_eq!(t.offer(1), None);
        assert_eq!(t.offer(2), Some("b@h"));
    }

    #[test]
    fn the_editor_starts_from_what_was_typed() {
        let b = prefill("alice@web.example:2222").unwrap();
        let Session::Ssh(s) = &b.session else {
            panic!("ssh");
        };
        assert_eq!(
            (s.host.as_str(), s.port, s.username.as_str()),
            ("web.example", 2222, "alice")
        );
        let b = prefill("telnet://router:2323").unwrap();
        let Session::Telnet(s) = &b.session else {
            panic!("telnet");
        };
        assert_eq!((s.host.as_str(), s.port), ("router", 2323));
        let b = prefill("serial:COM3?baud=19200").unwrap();
        let Session::Serial(s) = &b.session else {
            panic!("serial");
        };
        assert_eq!((s.port.as_str(), s.baud), ("COM3", 19200));
        // A password in the address is refused, never carried into the editor.
        assert!(prefill("alice:hunter2@host").is_err());
    }

    #[test]
    fn a_bookmark_for_the_same_place_is_found_and_another_is_not() {
        let bm = |text: &str| prefill(text).unwrap();
        let list = [
            bm("alice@host:2222"),
            bm("bob@host"),
            bm("telnet://host"),
            bm("serial:COM3?baud=9600"),
        ];
        let found = |text: &str| matching_bookmark(text, &list).map(|b| b.id.clone());
        assert_eq!(found("bob@HOST:22"), Some(list[1].id.clone()));
        assert_eq!(found("alice@host:2222"), Some(list[0].id.clone()));
        assert_eq!(found("telnet://host:23"), Some(list[2].id.clone()));
        assert_eq!(found("serial:com3?baud=9600"), Some(list[3].id.clone()));
        assert_eq!(found("alice@host"), None, "another port");
        assert_eq!(found("carol@host"), None, "another user");
        assert_eq!(found("telnet://host:2323"), None, "another port");
        assert_eq!(found("serial:COM3?baud=115200"), None, "another baud rate");
        assert_eq!(found("bob@elsewhere"), None);
        assert_eq!(found(""), None);
    }

    #[test]
    fn candidates_are_picked_by_kind_and_host() {
        let s = |kind: &str, host: &str| BookmarkSummary {
            id: "x".into(),
            title: "t".into(),
            group_id: None,
            kind: kind.into(),
            host: host.into(),
            username: String::new(),
            tags: vec![],
            color: None,
            sort_order: 0,
            last_used_at: None,
            use_count: 0,
        };
        assert!(could_match("alice@Host", &s("ssh", "host")));
        assert!(!could_match("alice@host", &s("telnet", "host")));
        assert!(!could_match("alice@host", &s("ssh", "other")));
        assert!(could_match("telnet://router", &s("telnet", "router")));
        assert!(could_match("serial:COM3", &s("serial", "COM3")));
        assert!(!could_match("", &s("ssh", "")));
    }
}
