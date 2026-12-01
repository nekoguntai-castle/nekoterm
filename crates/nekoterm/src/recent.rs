//! The sidebar's one "Recent" list, without a window: bookmarks that were opened and quick
//! connects (not Private ones: those are never recorded) merged into one history, newest first.
//!
//! A row is history, not a second bookmark list: it shows when it happened ("5 min ago",
//! "yesterday") and a mark, icon and words together, that tells a bookmark from a quick connect.
//! The same destination appears once: a quick connect to a place that is a bookmark shows as the
//! bookmark.

use crate::quick_form;
use nekoterm_store::history::QuickConnectEntry;
use nekoterm_store::{Bookmark, BookmarkSummary, Session};
use std::collections::{HashMap, HashSet};

/// Rows the Recent section lists.
pub const LIMIT: usize = 8;

/// What a row is, told by an icon and a word (never colour alone).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mark {
    Bookmark,
    QuickConnect,
}

impl Mark {
    pub fn icon(self) -> &'static str {
        match self {
            Mark::Bookmark => "\u{2605}",
            Mark::QuickConnect => "\u{bb}",
        }
    }
    pub fn text(self) -> &'static str {
        match self {
            Mark::Bookmark => "Bookmark",
            Mark::QuickConnect => "Quick connect",
        }
    }
}

/// What a row acts on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    /// A saved bookmark (its id).
    Bookmark(String),
    /// A quick-connect address (the stored text): Connect, Save as bookmark and Remove act on it.
    Quick(String),
}

/// A used bookmark with the place it goes to (`destination_of_bookmark`), read together so the
/// merge can tell that a quick connect went to the same place.
#[derive(Clone, Debug)]
pub struct BookmarkUse {
    pub summary: BookmarkSummary,
    pub dest: Option<String>,
}

/// One line of the Recent section.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub source: Source,
    pub mark: Mark,
    /// The first line: a bookmark's title, or a quick connect's target.
    pub label: String,
    /// The second line, after the mark: the user and host, or the protocol.
    pub detail: String,
    /// When it was last used, as `relative_time` words.
    pub when: String,
    pub when_ms: i64,
    /// Entries folded into this row (see `sources`).
    pub also: Vec<Source>,
}

impl Item {
    /// Every entry this row stands for: its own and the ones folded into it (a quick connect to a
    /// bookmarked place, another spelling of one address). Remove takes all of them out, or the
    /// folded ones would come back as rows of their own.
    pub fn sources(&self) -> Vec<Source> {
        let mut v = vec![self.source.clone()];
        v.extend(self.also.iter().cloned());
        v
    }
}

/// "just now", "5 min ago", "3 h ago", "yesterday", "5 days ago", from two millisecond clocks.
/// A time in the future (a clock that moved back) reads as "just now". "Yesterday" is the day
/// after the first 24 hours, not a calendar day, so the words never depend on a time zone.
pub fn relative_time(now_ms: i64, then_ms: i64) -> String {
    let s = (now_ms - then_ms).max(0) / 1000;
    match s {
        0..=44 => "just now".to_string(),
        45..=3_599 => format!("{} min ago", (s / 60).max(1)),
        3_600..=86_399 => format!("{} h ago", s / 3_600),
        86_400..=172_799 => "yesterday".to_string(),
        _ => format!("{} days ago", s / 86_400),
    }
}

/// The place a session connects to, as one comparable string; `None` for a session with no
/// network or device address (a local shell, a type this build does not know).
pub fn destination_of_session(s: &Session) -> Option<String> {
    match s {
        Session::Ssh(x) => Some(format!(
            "ssh|{}|{}|{}",
            x.host.to_lowercase(),
            x.port,
            x.username.to_lowercase()
        )),
        Session::Telnet(x) => Some(format!("telnet|{}|{}", x.host.to_lowercase(), x.port)),
        Session::Serial(x) => Some(format!("serial|{}|{}", x.port.to_lowercase(), x.baud)),
        Session::Rdp(x) => Some(format!(
            "rdp|{}|{}|{}",
            x.host.to_lowercase(),
            x.port,
            x.username.to_lowercase()
        )),
        Session::Vnc(x) => Some(format!(
            "vnc|{}|{}|{}",
            x.host.to_lowercase(),
            x.port,
            x.username.to_lowercase()
        )),
        Session::Local(_) | Session::Unknown(_) => None,
    }
}

pub fn destination_of_bookmark(b: &Bookmark) -> Option<String> {
    destination_of_session(&b.session)
}

/// The place a quick-connect address goes to (the same reading "Save as bookmark" uses).
pub fn destination_of_text(text: &str) -> Option<String> {
    quick_form::bookmark_for(text)
        .ok()
        .and_then(|b| destination_of_bookmark(&b))
}

/// The merged list: used bookmarks and quick connects, newest first, at most `limit`.
///
/// * A bookmark for which `is_live` says no (deleted since the list was read) is left out.
/// * The same destination is listed once, at the time it was last used; where a bookmark and a
///   quick connect share a destination the row is the bookmark's.
/// * Equal times keep bookmarks before quick connects, so the order never flickers.
pub fn merge(
    bookmarks: &[BookmarkUse],
    quick: &[QuickConnectEntry],
    now_ms: i64,
    limit: usize,
    is_live: impl Fn(&str) -> bool,
) -> Vec<Item> {
    // (row, destination key). Bookmarks first, so a stable sort lets them win ties.
    let mut items: Vec<(Item, Option<String>)> = Vec::new();
    for b in bookmarks {
        let Some(at) = b.summary.last_used_at else {
            continue;
        };
        if !is_live(&b.summary.id) {
            continue;
        }
        let who = match (b.summary.username.is_empty(), b.summary.host.is_empty()) {
            (_, true) => String::new(),
            (true, false) => b.summary.host.clone(),
            (false, false) => format!("{}@{}", b.summary.username, b.summary.host),
        };
        items.push((
            Item {
                source: Source::Bookmark(b.summary.id.clone()),
                mark: Mark::Bookmark,
                label: b.summary.title.clone(),
                detail: who,
                when: relative_time(now_ms, at),
                when_ms: at,
                also: Vec::new(),
            },
            b.dest.clone(),
        ));
    }
    for q in quick {
        let (p, target) = quick_form::describe(&q.text);
        items.push((
            Item {
                source: Source::Quick(q.text.clone()),
                mark: Mark::QuickConnect,
                label: target,
                detail: p.label().to_string(),
                when: relative_time(now_ms, q.used_at),
                when_ms: q.used_at,
                also: Vec::new(),
            },
            // An address that cannot be read is its own destination.
            destination_of_text(&q.text).or_else(|| Some(format!("text|{}", q.text))),
        ));
    }
    // Destinations that are shown as a bookmark: quick connects to them fold into that row, which
    // takes the later of its own time and theirs.
    let saved: HashSet<String> = items
        .iter()
        .filter(|(i, _)| i.mark == Mark::Bookmark)
        .filter_map(|(_, d)| d.clone())
        .collect();
    let mut latest_quick: HashMap<String, i64> = HashMap::new();
    // Entries that do not get a row of their own, with the destination of the row they went into.
    let mut folded: Vec<(Source, String)> = Vec::new();
    for (item, dest) in &items {
        if let (Mark::QuickConnect, Some(d)) = (item.mark, dest)
            && saved.contains(d)
        {
            let t = latest_quick.entry(d.clone()).or_insert(item.when_ms);
            *t = (*t).max(item.when_ms);
            folded.push((item.source.clone(), d.clone()));
        }
    }
    let mut items: Vec<(Item, Option<String>)> = items
        .into_iter()
        .filter(|(i, d)| {
            !(i.mark == Mark::QuickConnect && d.as_ref().is_some_and(|d| saved.contains(d)))
        })
        .collect();
    for (item, dest) in &mut items {
        if let Some(t) = dest.as_ref().and_then(|d| latest_quick.get(d))
            && *t > item.when_ms
        {
            item.when_ms = *t;
            item.when = relative_time(now_ms, *t);
        }
    }
    // Newest first (a stable sort: at equal times a bookmark stays before a quick connect), then
    // the first row of each destination is the one kept; the others are folded into it.
    items.sort_by_key(|a| std::cmp::Reverse(a.0.when_ms));
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<(Item, Option<String>)> = Vec::new();
    for (item, dest) in items {
        match dest {
            Some(d) if !seen.insert(d.clone()) => folded.push((item.source, d)),
            dest => out.push((item, dest)),
        }
    }
    for (source, d) in folded {
        if let Some((row, _)) = out.iter_mut().find(|(_, rd)| rd.as_deref() == Some(&d)) {
            row.also.push(source);
        }
    }
    let mut out: Vec<Item> = out.into_iter().map(|(i, _)| i).collect();
    out.truncate(limit);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_store::Store;

    const NOW: i64 = 1_000_000_000;
    const MIN: i64 = 60_000;
    const HOUR: i64 = 3_600_000;
    const DAY: i64 = 86_400_000;

    fn summary(
        id: &str,
        title: &str,
        host: &str,
        user: &str,
        used: Option<i64>,
    ) -> BookmarkSummary {
        BookmarkSummary {
            id: id.into(),
            title: title.into(),
            group_id: None,
            kind: "ssh".into(),
            host: host.into(),
            username: user.into(),
            tags: vec![],
            color: None,
            sort_order: 0,
            last_used_at: used,
            use_count: 1,
            env_label: None,
            profile_id: None,
        }
    }

    fn used(id: &str, host: &str, user: &str, port: u16, at: i64) -> BookmarkUse {
        BookmarkUse {
            summary: summary(id, &format!("title-{id}"), host, user, Some(at)),
            dest: Some(format!("ssh|{host}|{port}|{user}")),
        }
    }

    fn quick(text: &str, at: i64) -> QuickConnectEntry {
        QuickConnectEntry {
            text: text.into(),
            used_at: at,
            use_count: 1,
        }
    }

    fn live(_: &str) -> bool {
        true
    }

    fn sources(v: &[Item]) -> Vec<Source> {
        v.iter().map(|i| i.source.clone()).collect()
    }

    #[test]
    fn relative_times_read_as_words() {
        assert_eq!(relative_time(NOW, NOW - 10_000), "just now");
        assert_eq!(
            relative_time(NOW, NOW + 5_000),
            "just now",
            "a clock that moved back"
        );
        assert_eq!(relative_time(NOW, NOW - 44_000), "just now");
        assert_eq!(relative_time(NOW, NOW - 45_000), "1 min ago");
        assert_eq!(relative_time(NOW, NOW - 5 * MIN), "5 min ago");
        assert_eq!(relative_time(NOW, NOW - 59 * MIN - 59_000), "59 min ago");
        assert_eq!(relative_time(NOW, NOW - HOUR), "1 h ago");
        assert_eq!(relative_time(NOW, NOW - 23 * HOUR), "23 h ago");
        assert_eq!(relative_time(NOW, NOW - DAY), "yesterday");
        assert_eq!(relative_time(NOW, NOW - 47 * HOUR), "yesterday");
        assert_eq!(relative_time(NOW, NOW - 2 * DAY), "2 days ago");
        assert_eq!(relative_time(NOW, NOW - 30 * DAY), "30 days ago");
    }

    #[test]
    fn bookmarks_and_quick_connects_share_one_list_newest_first() {
        let b = [
            used("b1", "alpha", "me", 22, NOW - 2 * HOUR),
            used("b2", "beta", "me", 22, NOW - 5 * MIN),
        ];
        let q = [
            quick("telnet://router:2323", NOW - 30_000),
            quick("carol@gamma", NOW - DAY),
        ];
        let v = merge(&b, &q, NOW, LIMIT, live);
        assert_eq!(
            sources(&v),
            vec![
                Source::Quick("telnet://router:2323".into()),
                Source::Bookmark("b2".into()),
                Source::Bookmark("b1".into()),
                Source::Quick("carol@gamma".into()),
            ]
        );
        assert_eq!(
            v.iter().map(|i| i.when.as_str()).collect::<Vec<_>>(),
            ["just now", "5 min ago", "2 h ago", "yesterday"]
        );
    }

    #[test]
    fn a_row_says_what_it_is_in_icon_and_words() {
        let v = merge(
            &[used("b1", "alpha", "me", 22, NOW - MIN)],
            &[quick("serial:COM3?baud=9600", NOW - 2 * MIN)],
            NOW,
            LIMIT,
            live,
        );
        assert_eq!(v[0].mark, Mark::Bookmark);
        assert_eq!(
            (v[0].label.as_str(), v[0].detail.as_str()),
            ("title-b1", "me@alpha")
        );
        assert_eq!(v[1].mark, Mark::QuickConnect);
        assert_eq!(
            (v[1].label.as_str(), v[1].detail.as_str()),
            ("COM3 @ 9600", "Serial")
        );
        // Icon and word differ for each kind, so colour is never the only difference.
        assert_ne!(Mark::Bookmark.icon(), Mark::QuickConnect.icon());
        assert_ne!(Mark::Bookmark.text(), Mark::QuickConnect.text());
        assert!(!Mark::Bookmark.icon().is_empty() && !Mark::QuickConnect.icon().is_empty());
    }

    #[test]
    fn the_same_destination_is_listed_once() {
        // Two spellings of one quick connect: the newer one stays.
        let v = merge(
            &[],
            &[
                quick("alice@host", NOW - MIN),
                quick("alice@host:22", NOW - HOUR),
            ],
            NOW,
            LIMIT,
            live,
        );
        assert_eq!(sources(&v), vec![Source::Quick("alice@host".into())]);
        // A different port or user is a different destination.
        let v = merge(
            &[],
            &[
                quick("alice@host:2222", NOW - MIN),
                quick("alice@host", NOW - 2 * MIN),
                quick("bob@host", NOW - 3 * MIN),
            ],
            NOW,
            LIMIT,
            live,
        );
        assert_eq!(v.len(), 3);
        // Host names compare without case.
        let v = merge(
            &[],
            &[
                quick("alice@HOST", NOW - MIN),
                quick("alice@host", NOW - HOUR),
            ],
            NOW,
            LIMIT,
            live,
        );
        assert_eq!(v.len(), 1);
    }

    #[test]
    fn a_quick_connect_to_a_bookmarked_place_shows_as_the_bookmark() {
        let b = [used("b1", "host", "alice", 22, NOW - 3 * HOUR)];
        let v = merge(
            &b,
            &[
                quick("alice@host", NOW - MIN),
                quick("other@host", NOW - 2 * MIN),
            ],
            NOW,
            LIMIT,
            live,
        );
        assert_eq!(
            sources(&v),
            vec![
                Source::Bookmark("b1".into()),
                Source::Quick("other@host".into())
            ],
            "one row for the destination, as the bookmark, at the later time"
        );
        assert_eq!(v[0].when, "1 min ago");
        // Older quick connect: the bookmark keeps its own time.
        let v = merge(&b, &[quick("alice@host", NOW - DAY)], NOW, LIMIT, live);
        assert_eq!(sources(&v), vec![Source::Bookmark("b1".into())]);
        assert_eq!(v[0].when, "3 h ago");
    }

    #[test]
    fn two_bookmarks_for_one_place_list_the_newer() {
        let b = [
            used("old", "host", "me", 22, NOW - HOUR),
            used("new", "host", "me", 22, NOW - MIN),
        ];
        let v = merge(&b, &[], NOW, LIMIT, live);
        assert_eq!(sources(&v), vec![Source::Bookmark("new".into())]);
    }

    #[test]
    fn a_deleted_bookmark_drops_out_and_an_unused_one_is_not_recent() {
        let b = [
            used("gone", "alpha", "me", 22, NOW - MIN),
            used("kept", "beta", "me", 22, NOW - 2 * MIN),
            BookmarkUse {
                summary: summary("never", "n", "h", "u", None),
                dest: None,
            },
        ];
        let v = merge(&b, &[], NOW, LIMIT, |id| id != "gone");
        assert_eq!(sources(&v), vec![Source::Bookmark("kept".into())]);
        // Its quick connects stay: the deleted bookmark no longer hides them.
        let v = merge(&b, &[quick("me@alpha", NOW - HOUR)], NOW, LIMIT, |id| {
            id != "gone"
        });
        assert_eq!(
            sources(&v),
            vec![
                Source::Bookmark("kept".into()),
                Source::Quick("me@alpha".into())
            ]
        );
    }

    #[test]
    fn the_list_is_capped_and_ties_are_stable() {
        let q: Vec<QuickConnectEntry> = (0..20)
            .map(|i| quick(&format!("u@h{i}"), NOW - i * MIN))
            .collect();
        let v = merge(&[], &q, NOW, 8, live);
        assert_eq!(v.len(), 8);
        assert_eq!(v[0].source, Source::Quick("u@h0".into()));
        assert_eq!(v[7].source, Source::Quick("u@h7".into()));
        let v = merge(
            &[used("b", "x", "u", 22, NOW - MIN)],
            &[quick("u@y", NOW - MIN)],
            NOW,
            8,
            live,
        );
        assert_eq!(
            v[0].source,
            Source::Bookmark("b".into()),
            "equal times: the bookmark first"
        );
        assert!(merge(&[], &[], NOW, 8, live).is_empty());
        assert!(merge(&[used("b", "x", "u", 22, NOW)], &[], NOW, 0, live).is_empty());
    }

    #[test]
    fn destinations_agree_between_a_bookmark_and_an_address() {
        let b = quick_form::bookmark_for("alice@Host:2222").unwrap();
        assert_eq!(
            destination_of_bookmark(&b),
            destination_of_text("alice@host:2222")
        );
        assert_ne!(
            destination_of_text("alice@host"),
            destination_of_text("alice@host:2222")
        );
        assert_eq!(
            destination_of_text("alice@host"),
            destination_of_text("alice@host:22")
        );
        let t = destination_of_text("telnet://router").unwrap();
        assert_eq!(Some(t), destination_of_text("telnet://router:23"));
        assert_eq!(destination_of_text(""), None);
    }

    /// What the lists hold after `gone` was removed from them.
    fn without(
        b: &[BookmarkUse],
        q: &[QuickConnectEntry],
        gone: &[Source],
    ) -> (Vec<BookmarkUse>, Vec<QuickConnectEntry>) {
        let b = b
            .iter()
            .filter(|x| !gone.contains(&Source::Bookmark(x.summary.id.clone())))
            .cloned()
            .collect();
        let q = q
            .iter()
            .filter(|x| !gone.contains(&Source::Quick(x.text.clone())))
            .cloned()
            .collect();
        (b, q)
    }

    #[test]
    fn removing_a_bookmark_row_removes_the_quick_connects_folded_into_it() {
        let b = [used("b1", "host", "alice", 22, NOW - 3 * HOUR)];
        let q = [
            quick("alice@host", NOW - MIN),
            quick("alice@host:22", NOW - 2 * MIN),
            quick("other@host", NOW - 5 * MIN),
        ];
        let v = merge(&b, &q, NOW, LIMIT, live);
        assert_eq!(v.len(), 2);
        let gone = v[0].sources();
        assert_eq!(gone.len(), 3, "the bookmark and both spellings: {gone:?}");
        let (b2, q2) = without(&b, &q, &gone);
        let v = merge(&b2, &q2, NOW, LIMIT, live);
        assert_eq!(sources(&v), vec![Source::Quick("other@host".into())]);
    }

    #[test]
    fn removing_a_quick_row_removes_the_other_spellings_of_its_address() {
        let q = [
            quick("alice@host", NOW - MIN),
            quick("alice@host:22", NOW - HOUR),
        ];
        let v = merge(&[], &q, NOW, LIMIT, live);
        assert_eq!(v.len(), 1);
        let (b2, q2) = without(&[], &q, &v[0].sources());
        assert!(merge(&b2, &q2, NOW, LIMIT, live).is_empty());
    }

    #[test]
    fn a_row_with_nothing_folded_removes_only_itself() {
        let v = merge(&[], &[quick("alice@host", NOW - MIN)], NOW, LIMIT, live);
        assert_eq!(v[0].sources(), vec![Source::Quick("alice@host".into())]);
    }

    #[test]
    fn ipv6_literals_compare_by_address_and_port() {
        let a = destination_of_text("alice@[2001:db8::1]").expect("a destination");
        let b = destination_of_text("alice@[2001:db8::1]:22").expect("a destination");
        let c = destination_of_text("alice@[2001:db8::1]:2222").expect("a destination");
        assert_eq!(a, b, "the default port is port 22");
        assert_ne!(a, c);
        assert_ne!(
            destination_of_text("alice@[2001:db8::2]:2222"),
            Some(c.clone())
        );
        let bm = quick_form::bookmark_for("alice@[2001:db8::1]:2222").unwrap();
        assert_eq!(destination_of_bookmark(&bm), Some(c));
        // Two spellings of one IPv6 address are one row.
        let v = merge(
            &[],
            &[
                quick("alice@[2001:db8::1]", NOW - MIN),
                quick("alice@[2001:db8::1]:22", NOW - HOUR),
            ],
            NOW,
            LIMIT,
            live,
        );
        assert_eq!(v.len(), 1);
    }
    #[test]
    fn private_sessions_never_appear_in_the_list() {
        // The window records a connection through the prepared connection's own history write,
        // and a private one has none. Build the list from what the store holds afterwards, the way
        // the sidebar does: nothing private is in it, however the same text looks when not private.
        let s = Store::open_in_memory().unwrap();
        let no_config = || Ok(std::sync::Arc::new(nekoterm_core::ssh::SshConfig::default()));
        for t in ["alice@host", "telnet://router", "serial:COM3?baud=9600"] {
            let p = quick_form::prepare_in(t, true, no_config).expect("prepared");
            assert!(p.is_private());
            if let Some(w) = p.history_write(t) {
                w.run(&s);
            }
        }
        let list = |s: &Store| {
            let b: Vec<BookmarkUse> = s
                .recent_bookmarks(LIMIT)
                .unwrap()
                .into_iter()
                .map(|summary| BookmarkUse {
                    summary,
                    dest: None,
                })
                .collect();
            merge(
                &b,
                &s.recent_quick_connects(LIMIT).unwrap(),
                NOW,
                LIMIT,
                live,
            )
        };
        assert!(list(&s).is_empty(), "private connections leave no row");
        // The same address, not private, does.
        let p = quick_form::prepare_in("alice@host", false, no_config).expect("prepared");
        p.history_write("alice@host").expect("recorded").run(&s);
        let v = list(&s);
        assert_eq!(sources(&v), vec![Source::Quick("alice@host".into())]);
        assert_eq!(v[0].mark, Mark::QuickConnect);
    }
}
