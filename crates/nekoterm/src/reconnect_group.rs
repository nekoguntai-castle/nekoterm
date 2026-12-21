//! Scrub 3 B1-6 and F4: panes that go down together reconnect together, and the questions that
//! belong to one destination are asked once.
//!
//! * B1-6: panes of one tab that shared a connection drop together. One Reconnect on one of them
//!   (the *leader*) reconnects it; the others (*followers*) reconnect as soon as the leader is
//!   signed in, over that connection, so there is one connection and one set of questions.
//!   Panes of one tab that belong to the same bookmark also go together when they were on two
//!   connections (a quick connect saved as a bookmark signed in with a typed password, its split
//!   with the saved one).
//! * F4: "Reconnect all" connects one placeholder per destination first; the others of that
//!   destination follow when it is signed in.
//!
//! This module is the state and the rules, with no window: what waits for what, when it is let
//! go, and when it is dropped (the leader failed, was cancelled, or went away). `root.rs` drives it.

use std::time::{Duration, Instant};

/// How long followers wait for their leader. A question the user never answers must not leave
/// them armed for a connection that opens in the same place hours later.
pub const STAGE_LIFETIME: Duration = Duration::from_secs(3 * 60);

/// What a staged group waits for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Trigger<Id, D> {
    /// This pane's connection (it was asked to reconnect).
    Pane(Id),
    /// Some pane signing in to this destination (a placeholder that was asked to connect: the
    /// pane that replaces it does not exist yet).
    Dest(D),
}

#[derive(Clone, Debug)]
struct Staged<Id, D> {
    trigger: Trigger<Id, D>,
    followers: Vec<Id>,
    at: Instant,
}

/// Every group that waits for a leader, in one place.
#[derive(Clone, Debug)]
pub struct Waiting<Id, D> {
    groups: Vec<Staged<Id, D>>,
}

impl<Id, D> Default for Waiting<Id, D> {
    fn default() -> Self {
        Waiting { groups: Vec::new() }
    }
}

impl<Id: Copy + PartialEq, D: PartialEq + Clone> Waiting<Id, D> {
    /// `followers` wait for `trigger`. A group already waiting for the same trigger is replaced.
    pub fn stage(&mut self, trigger: Trigger<Id, D>, followers: Vec<Id>, now: Instant) {
        self.groups.retain(|g| g.trigger != trigger);
        if !followers.is_empty() {
            self.groups.push(Staged {
                trigger,
                followers,
                at: now,
            });
        }
    }

    /// `pane` signed in to `dest`: the followers of the groups waiting for it (by pane or by
    /// destination) are let go, once, and the groups end. Groups past their lifetime are dropped.
    pub fn released_by(&mut self, pane: Id, dest: &D, now: Instant) -> Vec<Id> {
        let mut out = Vec::new();
        self.groups.retain(|g| {
            let fresh = now.saturating_duration_since(g.at) < STAGE_LIFETIME;
            let mine = match &g.trigger {
                Trigger::Pane(p) => *p == pane,
                Trigger::Dest(d) => d == dest,
            };
            if mine && fresh {
                out.extend(g.followers.iter().copied());
            }
            fresh && !mine
        });
        out
    }

    /// `pane` (signed in to `dest`, if known) failed, was declined or ended without signing in:
    /// the groups waiting for it end and their followers stay as they are.
    /// Returns the followers that stopped waiting, so their banner line can go.
    pub fn leader_failed(&mut self, pane: Id, dest: Option<&D>) -> Vec<Id> {
        let mut out = Vec::new();
        self.groups.retain(|g| {
            let mine = match &g.trigger {
                Trigger::Pane(p) => *p == pane,
                Trigger::Dest(d) => dest == Some(d),
            };
            if mine {
                out.extend(g.followers.iter().copied());
            }
            !mine
        });
        out
    }

    /// `pane` no longer exists: it is no leader and no follower.
    /// Returns the followers that stopped waiting because their leader is the pane.
    pub fn forget_pane(&mut self, pane: Id) -> Vec<Id> {
        let mut out = Vec::new();
        self.groups.retain(|g| {
            let mine = g.trigger == Trigger::Pane(pane);
            if mine {
                out.extend(g.followers.iter().copied());
            }
            !mine
        });
        for g in &mut self.groups {
            g.followers.retain(|f| *f != pane);
        }
        self.groups.retain(|g| !g.followers.is_empty());
        out
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.groups.is_empty()
    }
}

/// May a group reconnect this pane for another one: it is down, a terminal pane (not Files), not
/// private, not retargeted by "Edit and retry", and not already reconnecting (a reconnect asked
/// for and not started, or one that a group released a moment ago).
pub fn may_follow(
    down: bool,
    files: bool,
    private: bool,
    edited: bool,
    reconnecting: bool,
) -> bool {
    down && !files && !private && !edited && !reconnecting
}

/// Does a manual Reconnect on a pane start a group? Not when it is itself a follower being let go
/// (it would stage its siblings a second time), not for an automatic reconnect and not for a
/// "separate connection" one.
pub fn should_stage(releasing: bool, auto: bool, fresh: bool) -> bool {
    !releasing && !auto && !fresh
}

/// The banner line of a pane that waits for another one to sign in.
pub fn waiting_line(leader: &str) -> String {
    format!("Reconnecting when {leader} is back")
}

/// What two panes must have in common to be asked the same questions: the bookmark, or else the
/// user, host and port. Host names compare without case.
pub fn group_key(bookmark: Option<&str>, host: &str, port: u16, user: &str) -> String {
    match bookmark {
        Some(id) => format!("bookmark:{id}"),
        None => format!("quick:{}@{}:{port}", user, host.to_ascii_lowercase()),
    }
}

/// A pane that is down, as the choice of followers sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Down<Id> {
    pub id: Id,
    /// The connection it was on when it dropped (`None`: it never was on one).
    pub conn: Option<u64>,
    /// The tab it is in and its bookmark, when it has one and may share a connection (a pane the
    /// user put on a separate connection has none).
    pub place: Option<(usize, String)>,
    /// May a group reconnect it: a terminal pane that is down, not private, not edited.
    pub eligible: bool,
}

/// The panes that come back with `leader`: the other eligible ones that were on its connection,
/// or that belong to the same bookmark in the same tab. A pane that never connected leads nobody.
pub fn followers_of<Id: Copy + PartialEq>(leader: Id, panes: &[Down<Id>]) -> Vec<Id> {
    let Some(lead) = panes.iter().find(|p| p.id == leader) else {
        return Vec::new();
    };
    let Some(conn) = lead.conn else {
        return Vec::new();
    };
    let together = |p: &Down<Id>| {
        p.conn == Some(conn) || (p.conn.is_some() && p.place.is_some() && p.place == lead.place)
    };
    panes
        .iter()
        .filter(|p| p.id != leader && p.eligible && together(p))
        .map(|p| p.id)
        .collect()
}

/// "Reconnect all": split the waiting placeholders into those that connect now (the first of each
/// destination, and every one that has no known destination) and, for each destination, those
/// that wait for it.
pub fn plan_by_destination<Id: Copy, D: PartialEq + Clone>(
    items: &[(Id, Option<D>)],
) -> (Vec<Id>, Vec<(D, Vec<Id>)>) {
    let mut now = Vec::new();
    let mut later: Vec<(D, Vec<Id>)> = Vec::new();
    let mut leaders: Vec<D> = Vec::new();
    for (id, dest) in items {
        match dest {
            None => now.push(*id),
            Some(d) if !leaders.contains(d) => {
                leaders.push(d.clone());
                now.push(*id);
            }
            Some(d) => match later.iter_mut().find(|(l, _)| l == d) {
                Some((_, v)) => v.push(*id),
                None => later.push((d.clone(), vec![*id])),
            },
        }
    }
    (now, later)
}

#[cfg(test)]
mod tests {
    use super::*;

    type W = Waiting<u32, &'static str>;

    fn down(id: u32, conn: Option<u64>, eligible: bool) -> Down<u32> {
        Down {
            id,
            conn,
            place: None,
            eligible,
        }
    }

    #[test]
    fn panes_of_one_bookmark_in_one_tab_follow_across_two_connections() {
        let at = |id, conn, tab, b: &str| Down {
            place: Some((tab, b.to_string())),
            ..down(id, conn, true)
        };
        let panes = [
            at(1, Some(7), 0, "web"),
            at(2, Some(8), 0, "web"),
            at(3, Some(9), 0, "db"),
            at(4, Some(10), 1, "web"),
            at(5, None, 0, "web"),
            down(6, Some(11), true),
        ];
        assert_eq!(followers_of(2, &panes), vec![1]);
        assert_eq!(followers_of(1, &panes), vec![2]);
        assert_eq!(followers_of(4, &panes), Vec::<u32>::new());
        assert_eq!(followers_of(5, &panes), Vec::<u32>::new());
        assert_eq!(followers_of(6, &panes), Vec::<u32>::new());
    }

    #[test]
    fn panes_that_dropped_on_one_connection_follow_the_one_asked() {
        let panes = [
            down(1, Some(7), true),
            down(2, Some(7), true),
            down(3, Some(8), true),
            down(4, None, true),
            down(5, Some(7), false),
            down(6, Some(7), true),
        ];
        assert_eq!(followers_of(1, &panes), vec![2, 6]);
        // The leader may be any of them.
        assert_eq!(followers_of(6, &panes), vec![1, 2]);
        // A pane that never was on a connection has no followers.
        assert_eq!(followers_of(4, &panes), Vec::<u32>::new());
        assert_eq!(followers_of(3, &panes), Vec::<u32>::new());
    }

    #[test]
    fn followers_are_let_go_once_when_the_leader_signs_in() {
        let t0 = Instant::now();
        let mut w = W::default();
        w.stage(Trigger::Pane(1), vec![2, 3], t0);
        // Some other pane signing in releases nothing.
        assert!(w.released_by(9, &"x", t0).is_empty());
        assert_eq!(w.released_by(1, &"h", t0), vec![2, 3]);
        // Once: a second sign-in of the same pane (a later reconnect) releases nothing.
        assert!(w.released_by(1, &"h", t0).is_empty());
        assert!(w.is_empty());
    }

    #[test]
    fn a_group_that_waits_for_a_destination_is_let_go_by_any_pane_signing_in_there() {
        let t0 = Instant::now();
        let mut w = W::default();
        w.stage(Trigger::Dest("a"), vec![2], t0);
        w.stage(Trigger::Dest("b"), vec![3], t0);
        assert_eq!(w.released_by(10, &"a", t0), vec![2]);
        assert_eq!(w.released_by(11, &"b", t0), vec![3]);
    }

    #[test]
    fn a_failed_or_cancelled_leader_drops_its_group_and_nobody_else_is_let_go() {
        let t0 = Instant::now();
        let mut w = W::default();
        w.stage(Trigger::Pane(1), vec![2], t0);
        w.stage(Trigger::Dest("a"), vec![3], t0);
        w.leader_failed(1, Some(&"h"));
        assert_eq!(w.released_by(1, &"h", t0), Vec::<u32>::new());
        w.leader_failed(10, Some(&"a"));
        assert!(w.is_empty());
    }

    #[test]
    fn a_closed_pane_is_no_leader_and_no_follower() {
        let t0 = Instant::now();
        let mut w = W::default();
        w.stage(Trigger::Pane(1), vec![2, 3], t0);
        w.forget_pane(2);
        assert_eq!(w.released_by(1, &"h", t0), vec![3]);
        w.stage(Trigger::Pane(4), vec![5], t0);
        w.forget_pane(4);
        assert!(w.is_empty());
    }

    #[test]
    fn a_failed_leader_hands_back_its_followers_so_their_banner_line_goes() {
        let t0 = Instant::now();
        let mut w = W::default();
        w.stage(Trigger::Pane(1), vec![2, 3], t0);
        w.stage(Trigger::Dest("a"), vec![4], t0);
        // A pane that failed to connect (cancelled, refused, an unlock declined) ends its group
        // at once; a failure of another pane touches nothing.
        assert_eq!(w.leader_failed(9, Some(&"x")), Vec::<u32>::new());
        assert_eq!(w.leader_failed(1, Some(&"h")), vec![2, 3]);
        assert_eq!(w.leader_failed(10, Some(&"a")), vec![4]);
        assert!(w.is_empty());
        // After that a sign-in of the same pane or destination releases nobody.
        assert!(w.released_by(1, &"a", t0).is_empty());
        // A closed leader hands them back too.
        w.stage(Trigger::Pane(5), vec![6, 7], t0);
        assert_eq!(w.forget_pane(5), vec![6, 7]);
        // A closed follower is only removed.
        w.stage(Trigger::Pane(5), vec![6, 7], t0);
        assert_eq!(w.forget_pane(6), Vec::<u32>::new());
        assert_eq!(w.released_by(5, &"h", t0), vec![7]);
    }

    #[test]
    fn a_pane_that_a_group_released_does_not_stage_its_siblings_again() {
        // A manual Reconnect starts a group ...
        assert!(should_stage(false, false, false));
        // ... but not an automatic one, a separate-connection one, or one that is itself being
        // released by a group (siblings would be released twice).
        assert!(!should_stage(true, false, false));
        assert!(!should_stage(false, true, false));
        assert!(!should_stage(false, false, true));
    }

    #[test]
    fn a_pane_already_reconnecting_is_not_taken_along() {
        assert!(may_follow(true, false, false, false, false));
        assert!(!may_follow(true, false, false, false, true), "reconnecting");
        assert!(!may_follow(false, false, false, false, false), "not down");
        assert!(!may_follow(true, true, false, false, false), "Files pane");
        assert!(!may_follow(true, false, true, false, false), "private");
        assert!(!may_follow(true, false, false, true, false), "edited");
    }

    #[test]
    fn the_waiting_banner_line_is_one_short_line() {
        let l = waiting_line("web-1");
        assert_eq!(l, "Reconnecting when web-1 is back");
        assert!(!l.contains('\n') && l.chars().count() < 60);
    }

    #[test]
    fn followers_do_not_wait_forever() {
        let t0 = Instant::now();
        let mut w = W::default();
        w.stage(Trigger::Pane(1), vec![2], t0);
        let late = t0 + STAGE_LIFETIME + Duration::from_secs(1);
        assert!(w.released_by(1, &"h", late).is_empty());
        assert!(w.is_empty());
    }

    #[test]
    fn staging_again_for_the_same_trigger_replaces_the_group() {
        let t0 = Instant::now();
        let mut w = W::default();
        w.stage(Trigger::Pane(1), vec![2], t0);
        w.stage(Trigger::Pane(1), vec![3], t0);
        assert_eq!(w.released_by(1, &"h", t0), vec![3]);
    }

    #[test]
    fn the_group_key_is_the_bookmark_or_else_user_host_and_port() {
        assert_eq!(group_key(Some("b1"), "h", 22, "u"), "bookmark:b1");
        assert_eq!(
            group_key(None, "Host.Example", 22, "u"),
            group_key(None, "host.example", 22, "u")
        );
        assert_ne!(
            group_key(None, "h", 22, "u"),
            group_key(None, "h", 2222, "u")
        );
        assert_ne!(group_key(None, "h", 22, "u"), group_key(None, "h", 22, "v"));
        assert_ne!(
            group_key(None, "h", 22, "u"),
            group_key(Some("b1"), "h", 22, "u")
        );
    }

    #[test]
    fn reconnect_all_asks_once_for_each_destination() {
        let items = [
            (1, Some("a")),
            (2, Some("b")),
            (3, Some("a")),
            (4, None),
            (5, Some("a")),
            (6, None),
        ];
        let (now, later) = plan_by_destination(&items);
        // The first of each destination, and every one with no known destination, go now.
        assert_eq!(now, vec![1, 2, 4, 6]);
        assert_eq!(later, vec![("a", vec![3, 5])]);
        // One destination alone: nothing waits.
        let (now, later) = plan_by_destination(&[(1, Some("a")), (2, Some("b"))]);
        assert_eq!(now, vec![1, 2]);
        assert!(later.is_empty());
    }
}
