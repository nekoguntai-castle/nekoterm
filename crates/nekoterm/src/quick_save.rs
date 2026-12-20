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
    /// "Save as bookmark" was pressed: the editor (modal `modal`, once known) is open and the
    /// bookmark it makes is waited for. Only a bookmark created at or after `since_ms` counts.
    Saving { modal: Option<u64>, since_ms: i64 },
    /// Nothing more to do (already a bookmark, or the bookmark was made).
    Done,
}

struct Entry {
    text: String,
    phase: Phase,
}

/// An entry extracted during a tab transfer between windows.
pub struct TakenEntry {
    entry: Entry,
    recheck: bool,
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

    /// A tab opened as a split of `source` to the same address: it starts where the source stands
    /// and never makes an offer of its own. "Not now" and "already a bookmark" carry over; while
    /// the source still has its own offer coming or showing, the split is `Dismissed` (one place,
    /// one bar). An untracked source (a private tab, or none) leaves the split untracked.
    pub fn inherit(&mut self, key: K, source: K) -> bool {
        let Some(src) = self.map.get(&source) else {
            self.map.remove(&key);
            return false;
        };
        let phase = match src.phase {
            Phase::Done => Phase::Done,
            _ => Phase::Dismissed,
        };
        let text = src.text.clone();
        self.map.insert(key, Entry { text, phase });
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

    /// The tabs whose bar is up now, with the address each offers.
    pub fn offered_texts(&self) -> Vec<(K, String)> {
        self.map
            .iter()
            .filter(|(_, e)| e.phase == Phase::Offered)
            .map(|(k, e)| (*k, e.text.clone()))
            .collect()
    }

    /// The address of a tab whose bar is up turned out to be a bookmark (saved from here or from
    /// anywhere else): the offer is done, the bar goes.
    pub fn bookmarked(&mut self, key: K) {
        if let Some(e) = self.map.get_mut(&key)
            && e.phase == Phase::Offered
        {
            e.phase = Phase::Done;
        }
    }

    /// "Not now": no more offers for this tab.
    pub fn dismiss(&mut self, key: K) {
        if let Some(e) = self.map.get_mut(&key)
            && e.phase == Phase::Offered
        {
            e.phase = Phase::Dismissed;
        }
    }

    /// "Save as bookmark" at `now_ms`: the bar goes, the editor opens on this address (returned).
    pub fn accept(&mut self, key: K, now_ms: i64) -> Option<String> {
        let e = self.map.get_mut(&key)?;
        if e.phase != Phase::Offered {
            return None;
        }
        e.phase = Phase::Saving {
            modal: None,
            since_ms: now_ms,
        };
        Some(e.text.clone())
    }

    /// The editor `accept` asked for is `modal`; `None` when it could not be opened, which puts
    /// the bar back.
    pub fn editing(&mut self, key: K, modal: Option<u64>) {
        if let Some(e) = self.map.get_mut(&key)
            && let Phase::Saving { since_ms, .. } = e.phase
        {
            e.phase = match modal {
                Some(_) => Phase::Saving { modal, since_ms },
                None => Phase::Offered,
            };
        }
    }

    /// The dialog `modal` was closed (saved or cancelled): the tabs that were waiting on it, with
    /// their address and the time they pressed the button. Each gets `resolved` once the bookmarks
    /// were looked at.
    pub fn editor_closed(&mut self, modal: u64) -> Vec<(K, String, i64)> {
        let mut out = Vec::new();
        for (k, e) in &mut self.map {
            if let Phase::Saving {
                modal: Some(m),
                since_ms,
            } = e.phase
                && m == modal
            {
                // Closed once: not reported again.
                e.phase = Phase::Saving {
                    modal: None,
                    since_ms,
                };
                out.push((*k, e.text.clone(), since_ms));
            }
        }
        out
    }

    /// The look at the bookmarks after the editor closed: the bookmark it saved was found (done), or
    /// none was (the editor was cancelled: the bar is offered again).
    pub fn resolved(&mut self, key: K, found: bool) {
        if let Some(e) = self.map.get_mut(&key)
            && matches!(e.phase, Phase::Saving { modal: None, .. })
        {
            e.phase = if found { Phase::Done } else { Phase::Offered };
        }
    }

    /// The bar's Save (no editor) ended: the bookmark was made (`created`, the tab is done, so a
    /// second Save cannot make another whatever the look for it finds) or was not (offered again).
    pub fn finish_direct(&mut self, key: K, created: bool) {
        if let Some(e) = self.map.get_mut(&key)
            && matches!(e.phase, Phase::Saving { modal: None, .. })
        {
            e.phase = if created { Phase::Done } else { Phase::Offered };
        }
    }

    /// Keep only the tabs `alive` says are still open.
    pub fn retain(&mut self, alive: impl Fn(&K) -> bool) {
        self.map.retain(|k, _| alive(k));
    }

    /// Take and return entries belonging to `keys` (for transferring a tab to another window).
    /// In-flight `Checking` and `Saving` states belong to the source window's async store lookup /
    /// modal ID and are sanitized so they never strand the target window.
    pub fn take_entries(&mut self, keys: &[K]) -> Vec<(K, TakenEntry)> {
        keys.iter()
            .filter_map(|k| {
                let Entry { text, phase } = self.map.remove(k)?;
                let (phase, recheck) = match phase {
                    Phase::Checking => (Phase::Connecting, true),
                    Phase::Saving { .. } => (Phase::Offered, false),
                    other => (other, false),
                };
                Some((
                    *k,
                    TakenEntry {
                        entry: Entry { text, phase },
                        recheck,
                    },
                ))
            })
            .collect()
    }

    /// Insert entries previously taken from another window's tracker. Returns keys that were
    /// mid-check in the source window and should re-run bookmark matching in the new window.
    pub fn insert_entries(&mut self, entries: Vec<(K, TakenEntry)>) -> Vec<K> {
        let mut recheck = Vec::new();
        for (k, taken) in entries {
            if taken.recheck {
                recheck.push(k);
            }
            self.map.insert(k, taken.entry);
        }
        recheck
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
#[cfg(test)]
pub fn matching_bookmark<'a>(text: &str, candidates: &'a [Bookmark]) -> Option<&'a Bookmark> {
    matching_bookmark_since(text, candidates, i64::MIN)
}

/// Like [`matching_bookmark`], but only a bookmark created at or after `since_ms`: the one the
/// editor just saved, not one that was there before or that another window made earlier.
pub fn matching_bookmark_since<'a>(
    text: &str,
    candidates: &'a [Bookmark],
    since_ms: i64,
) -> Option<&'a Bookmark> {
    let want = recent::destination_of_text(text)?;
    candidates.iter().find(|b| {
        b.created_at >= since_ms
            && recent::destination_of_bookmark(b).as_deref() == Some(want.as_str())
    })
}

/// Every bookmark in `tree` that goes to the place `text` names, read in full.
pub fn bookmarks_for(
    store: &nekoterm_store::Store,
    tree: &nekoterm_store::model::Tree,
    text: &str,
) -> Vec<Bookmark> {
    let Some(want) = recent::destination_of_text(text) else {
        return Vec::new();
    };
    fn collect(
        groups: &[nekoterm_store::model::GroupNode],
        bookmarks: &[nekoterm_store::BookmarkSummary],
        text: &str,
        out: &mut Vec<String>,
    ) {
        for g in groups {
            collect(&g.groups, &g.bookmarks, text, out);
        }
        for b in bookmarks {
            if could_match(text, b) {
                out.push(b.id.clone());
            }
        }
    }
    let mut ids = Vec::new();
    collect(&tree.groups, &tree.bookmarks, text, &mut ids);
    let Ok(mut by_id) = store.get_bookmarks(&ids) else {
        return Vec::new();
    };
    ids.into_iter()
        .filter_map(|id| by_id.remove(&id))
        .filter(|b| recent::destination_of_bookmark(b).as_deref() == Some(want.as_str()))
        .collect()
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
    fn a_bar_that_is_up_goes_when_the_address_becomes_a_bookmark() {
        let mut t = T::default();
        offered(&mut t, 1, "me@host");
        offered(&mut t, 2, "me@other");
        assert_eq!(t.offered_texts().len(), 2);
        t.bookmarked(1);
        assert_eq!(t.offer(1), None, "saved: no second offer");
        assert_eq!(t.offer(2), Some("me@other"), "another tab keeps its bar");
        assert_eq!(t.offered_texts(), vec![(2, "me@other".to_string())]);
        // After Save in the editor the bar stays gone, and "Not now" is not turned into Done.
        let mut s = T::default();
        offered(&mut s, 1, "me@host");
        assert!(s.accept(1, 10).is_some());
        s.editing(1, Some(5));
        assert_eq!(s.offer(1), None, "hidden while the editor is open");
        assert_eq!(s.editor_closed(5).len(), 1);
        s.resolved(1, true);
        assert_eq!(s.offer(1), None);
        s.bookmarked(1);
        assert_eq!(s.offer(1), None);
    }

    /// Scrub 3 B5-2: the bar's Save makes the bookmark without an editor. Once it was created the
    /// tab is done, even when the look for the bookmark afterwards finds nothing (`resolved(false)`
    /// would offer again and a second Save would make a duplicate); a failed save offers again.
    #[test]
    fn a_created_bookmark_ends_the_offer_even_if_the_look_for_it_finds_nothing() {
        let mut t = T::default();
        offered(&mut t, 1, "me@host.example");
        assert_eq!(t.accept(1, 10).as_deref(), Some("me@host.example"));
        assert_eq!(t.offer(1), None, "the bar goes at once");
        t.finish_direct(1, true);
        t.resolved(1, false);
        assert_eq!(t.offer(1), None, "no second Save after a created bookmark");
        assert_eq!(t.accept(1, 20), None);

        let mut f = T::default();
        offered(&mut f, 2, "me@host.example");
        assert!(f.accept(2, 10).is_some());
        f.finish_direct(2, false);
        assert_eq!(
            f.offer(2),
            Some("me@host.example"),
            "a failed save asks again"
        );
        // Not saving at the moment: nothing changes.
        f.finish_direct(2, true);
        assert_eq!(f.offer(2), Some("me@host.example"));
    }
    /// Scrub 3 B5-2: what the bar saves is complete without the editor: the address names the
    /// host, port and user, and the title is the host (what the editor would have shown).
    #[test]
    fn the_prefill_alone_is_a_saveable_bookmark() {
        let b = prefill("me@host.example:2222").expect("prefill");
        assert_eq!(b.title, "host.example");
        match &b.session {
            Session::Ssh(s) => {
                assert_eq!(s.host, "host.example");
                assert_eq!(s.port, 2222);
                assert_eq!(s.username, "me");
            }
            _ => panic!("not ssh"),
        }
    }
    #[test]
    fn a_split_of_a_quick_pane_makes_no_offer_of_its_own() {
        // The source is still connecting, or has the bar up: the split stays quiet.
        let mut t = T::default();
        assert!(t.track(1, "me@host", false));
        assert!(t.inherit(2, 1));
        assert_eq!(
            t.established(2),
            None,
            "the split never reaches the comparison"
        );
        assert_eq!(t.offer(2), None);
        t.established(1);
        t.checked(1, false);
        assert_eq!(t.offer(1), Some("me@host"), "the source keeps its bar");
        assert!(t.inherit(3, 1));
        assert_eq!(t.offer(3), None);
        // "Not now" and "already a bookmark" carry over: no bar later either.
        t.dismiss(1);
        assert!(t.inherit(4, 1));
        assert_eq!(t.accept(4, 0), None);
        let mut d = T::default();
        assert!(d.track(1, "a@b", false));
        d.established(1);
        d.checked(1, true);
        assert!(d.inherit(2, 1));
        assert_eq!(d.offer(2), None);
        // An untracked source (private) leaves the split untracked.
        let mut p = T::default();
        assert!(!p.track(1, "a@b", true));
        assert!(!p.inherit(2, 1));
        assert_eq!(p.established(2), None);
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
            assert_eq!(t.accept(7, 100), None);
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
        assert_eq!(t.accept(1, 100), None);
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
    fn saving_waits_for_the_editor_and_adopts_what_it_saved() {
        let mut t = T::default();
        offered(&mut t, 1, "alice@host:2222");
        assert_eq!(t.accept(1, 100).as_deref(), Some("alice@host:2222"));
        assert_eq!(t.offer(1), None, "the bar goes");
        assert_eq!(t.accept(1, 101), None, "not twice");
        t.editing(1, Some(9));
        assert!(t.editor_closed(8).is_empty(), "another dialog closing");
        assert_eq!(
            t.editor_closed(9),
            vec![(1, "alice@host:2222".to_string(), 100)]
        );
        assert!(t.editor_closed(9).is_empty(), "reported once");
        t.resolved(1, true);
        assert_eq!(t.offer(1), None);
        assert_eq!(t.accept(1, 102), None, "done for good");
    }

    #[test]
    fn a_cancelled_editor_puts_the_bar_back() {
        let mut t = T::default();
        offered(&mut t, 1, "alice@host");
        t.accept(1, 100);
        t.editing(1, Some(4));
        assert_eq!(t.editor_closed(4).len(), 1);
        t.resolved(1, false);
        assert_eq!(t.offer(1), Some("alice@host"), "offered again");
        // Not now still ends it.
        t.dismiss(1);
        assert_eq!(t.offer(1), None);
        // An editor that could not be opened puts the bar back at once.
        offered(&mut t, 2, "bob@host");
        t.accept(2, 100);
        t.editing(2, None);
        assert_eq!(t.offer(2), Some("bob@host"));
        // A late answer for a tab that is not waiting changes nothing.
        t.resolved(2, true);
        assert_eq!(t.offer(2), Some("bob@host"));
    }

    #[test]
    fn two_tabs_wait_on_their_own_editors() {
        let mut t = T::default();
        offered(&mut t, 1, "a@h");
        offered(&mut t, 2, "b@h");
        t.accept(1, 10);
        t.accept(2, 20);
        t.editing(1, Some(1));
        t.editing(2, Some(2));
        assert_eq!(t.editor_closed(2), vec![(2, "b@h".to_string(), 20)]);
        t.resolved(2, false);
        assert_eq!(t.offer(2), Some("b@h"));
        assert_eq!(t.offer(1), None, "tab 1 still waits for its own editor");
    }

    #[test]
    fn only_a_bookmark_made_after_the_button_counts() {
        let mut old = prefill("alice@host").unwrap();
        old.created_at = 50;
        let mut new = prefill("alice@host").unwrap();
        new.created_at = 150;
        let list = [old.clone(), new.clone()];
        let id = |b: Option<&Bookmark>| b.map(|b| b.id.clone());
        assert_eq!(
            id(matching_bookmark_since("alice@host", &list, 100)),
            Some(new.id.clone())
        );
        assert_eq!(id(matching_bookmark_since("alice@host", &[old], 100)), None);
        assert!(id(matching_bookmark_since("alice@host", &[new], 100)).is_some());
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
            env_label: None,
            profile_id: None,
        };
        assert!(could_match("alice@Host", &s("ssh", "host")));
        assert!(!could_match("alice@host", &s("telnet", "host")));
        assert!(!could_match("alice@host", &s("ssh", "other")));
        assert!(could_match("telnet://router", &s("telnet", "router")));
        assert!(could_match("serial:COM3", &s("serial", "COM3")));
        assert!(!could_match("", &s("ssh", "")));
    }

    #[test]
    fn take_entries_sanitizes_in_flight_checking_and_saving_phases() {
        let mut src = T::default();
        // 1. Checking -> downgraded to Connecting with recheck = true.
        assert!(src.track(1, "alice@checking", false));
        assert_eq!(src.established(1).as_deref(), Some("alice@checking"));
        // 2. Saving { modal: Some(42), .. } -> downgraded to Offered (no stale modal ID).
        offered(&mut src, 2, "bob@saving");
        assert_eq!(src.accept(2, 1_000).as_deref(), Some("bob@saving"));
        src.editing(2, Some(42));
        // 3. Offered -> preserved.
        offered(&mut src, 3, "carol@offered");

        let taken = src.take_entries(&[1, 2, 3]);
        assert_eq!(taken.len(), 3);
        assert_eq!(src.offer(3), None);

        let mut dst = T::default();
        let recheck = dst.insert_entries(taken);
        assert_eq!(recheck, vec![1]);
        assert_eq!(dst.offer(1), None);
        assert_eq!(dst.established(1).as_deref(), Some("alice@checking"));
        assert_eq!(dst.offer(2), Some("bob@saving"));
        assert!(dst.editor_closed(42).is_empty());
        assert_eq!(dst.offer(3), Some("carol@offered"));
    }
}
