//! "Follow terminal folder": when to move the docked remote browser to the folder the active SSH
//! terminal's shell reports (OSC 7 / OSC 9;9), as a plain function (the window side is
//! `root/left.rs`).
//!
//! The reported folder is untrusted server text: it is accepted only when
//! [`crate::drop_escape::normalize_remote_abs_dir`] accepts it (absolute, no `..`, no NUL or
//! invisible characters, bounded length). Nothing here connects a browser; a browser that is not
//! connected is waited for, not started.
//!
//! Decisions:
//! * The browser moves only when the active terminal's reported folder differs from what was last
//!   looked at for that terminal (the caller keeps one look per pane), so the user can browse
//!   elsewhere until the shell's folder changes next, and switching back to a terminal keeps the
//!   place kept for it (`files_place`).
//! * A pending listing does not hold the move back: the shell's newest folder wins, and the
//!   ordinary navigation supersedes the listing in flight (history and the listing generation are
//!   the navigation function's own).
//! * A path being typed in the browser is not interrupted; that change is not replayed.
//! * A browser that is not ready (no dock yet, no connected view, hidden, a dialog open) is waited
//!   for: the look is not noted, so opening the dock later goes to the terminal's folder.
//! * Reports from another host than the pane's own server (nested ssh) are ignored (`Followed`). The
//!   home is kept with the connection it was learned on, so a pane pointed at another server
//!   (Edit and retry, a bookmark whose host changed) learns its new home from its next report.

/// What the terminal reported at one look: which pane it was and its folder, as reported.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Seen<P> {
    pub pane: P,
    pub folder: Option<String>,
}

impl<P> Seen<P> {
    /// The reported folder if it is a valid absolute folder.
    fn valid(&self) -> Option<String> {
        self.folder
            .as_deref()
            .and_then(crate::drop_escape::normalize_remote_abs_dir)
    }
}

/// Facts about the docked remote browser of the active tab's host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DockFacts<'a> {
    /// A dock exists for the host (it may still be connecting).
    pub has_dock: bool,
    /// Its file browser view exists (it is made once the session is up).
    pub has_view: bool,
    pub connected: bool,
    /// The left panel shows the remote browser right now.
    pub shown: bool,
    /// One of its dialogs (permissions, compare, conflicts) is open.
    pub dialog_open: bool,
    /// The user is typing a path in it.
    pub editing_path: bool,
    /// The folder it shows.
    pub cwd: Option<&'a str>,
}

/// What the docked remote browser is like right now, as far as following goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Browser<'a> {
    /// No dock for this host yet.
    NoDock,
    /// A dock without a connected browser yet.
    NotReady,
    /// The panel does not show it.
    Hidden,
    /// A dialog of it is open.
    Busy,
    /// The user is typing a path.
    Typing,
    Ready {
        cwd: Option<&'a str>,
    },
}

pub fn browser_state<'a>(f: DockFacts<'a>) -> Browser<'a> {
    if !f.has_dock {
        Browser::NoDock
    } else if !f.has_view || !f.connected {
        Browser::NotReady
    } else if !f.shown {
        Browser::Hidden
    } else if f.dialog_open {
        Browser::Busy
    } else if f.editing_path {
        Browser::Typing
    } else {
        Browser::Ready { cwd: f.cwd }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Follow {
    /// Navigate the browser to this folder (and note the look as seen).
    Go(String),
    /// Nothing to do now; note the look as seen.
    Idle,
    /// Nothing to do now, and do not note the look: try again when the browser is ready.
    Wait,
}

/// Should the browser move? `last`: the last look that was noted (None before the first).
/// `now`: the look now. The caller has already checked that the switch is on.
pub fn decide<P: PartialEq>(last: Option<&Seen<P>>, now: &Seen<P>, browser: Browser<'_>) -> Follow {
    let Some(target) = now.valid() else {
        return Follow::Idle;
    };
    let changed = last.is_none_or(|l| l.pane != now.pane || l.valid().as_deref() != Some(&target));
    if !changed {
        return Follow::Idle;
    }
    match browser {
        Browser::NoDock | Browser::NotReady | Browser::Hidden | Browser::Busy => Follow::Wait,
        Browser::Typing => Follow::Idle,
        Browser::Ready { cwd } if cwd == Some(target.as_str()) => Follow::Idle,
        Browser::Ready { .. } => Follow::Go(target),
    }
}

/// The folder for the one-shot "Go to terminal folder": the reported one if valid.
pub fn one_shot<P>(now: &Seen<P>) -> Option<String> {
    now.valid()
}

/// Does a settings reload set the switch? Not while its own save is in flight, and not when the
/// read started before that save landed (`written`: the read generation at the last landed save).
pub fn reload_applies(read_gen: Option<u64>, written: Option<u64>, pending: u32) -> bool {
    pending == 0
        && match written {
            None => true,
            Some(w) => read_gen.unwrap_or(u64::MAX) > w,
        }
}

/// What is kept for one pane, all of it for the connection `conn` it was learned on.
#[derive(Clone, Debug)]
struct Record<P, C> {
    conn: C,
    /// The pane's own server: the first host its shell reported on this connection.
    home: Option<String>,
    /// The last look acted on (`decide`'s `last`).
    last: Option<Seen<P>>,
}

/// Per pane: its own server, for telling its reports from those of a nested `ssh` (the first
/// host a pane reports is taken as its server; later reports from another host are not followed;
/// a report without a host is accepted), and the last look acted on. Everything is kept with the
/// connection it was learned on: a pane now connected elsewhere (Edit and retry) starts again.
/// Limit: if the first report already comes from a nested session, that one counts as home.
#[derive(Debug)]
pub struct Followed<P, C> {
    by_pane: std::collections::HashMap<P, Record<P, C>>,
}

impl<P, C> Default for Followed<P, C> {
    fn default() -> Self {
        Followed {
            by_pane: std::collections::HashMap::new(),
        }
    }
}

impl<P: Eq + std::hash::Hash + Clone, C: PartialEq + Clone> Followed<P, C> {
    /// The record of `pane` for the connection `conn`.
    fn record(&mut self, pane: &P, conn: &C) -> &mut Record<P, C> {
        let r = self.by_pane.entry(pane.clone()).or_insert_with(|| Record {
            conn: conn.clone(),
            home: None,
            last: None,
        });
        if r.conn != *conn {
            // Another connection: nothing learned on the old one holds (home and last look).
            *r = Record {
                conn: conn.clone(),
                home: None,
                last: None,
            };
        }
        r
    }

    /// Is a report from `reported` the own server of `pane`, now connected as `conn`?
    pub fn accept(&mut self, pane: &P, conn: &C, reported: Option<&str>) -> bool {
        let Some(h) = reported else {
            return true;
        };
        let r = self.record(pane, conn);
        match &r.home {
            Some(own) => own.eq_ignore_ascii_case(h),
            None => {
                r.home = Some(h.to_string());
                true
            }
        }
    }

    /// The last look acted on for `pane` on the connection `conn`.
    pub fn last(&self, pane: &P, conn: &C) -> Option<&Seen<P>> {
        self.by_pane
            .get(pane)
            .filter(|r| r.conn == *conn)
            .and_then(|r| r.last.as_ref())
    }

    /// Note the look acted on (its pane, connected as `conn`).
    pub fn note(&mut self, conn: &C, seen: Seen<P>) {
        let pane = seen.pane.clone();
        self.record(&pane, conn).last = Some(seen);
    }

    /// Forget every last look (the switch changed): the next look counts as a change.
    pub fn forget_looks(&mut self) {
        for r in self.by_pane.values_mut() {
            r.last = None;
        }
    }

    /// Forget the panes `keep` says no to.
    pub fn retain(&mut self, mut keep: impl FnMut(&P) -> bool) {
        self.by_pane.retain(|p, _| keep(p));
    }

    /// Take the records of `panes` out (their tab moves to another window): home and last look
    /// leave together, with the connection they were learned on.
    pub fn take_panes(&mut self, panes: &[P]) -> Followed<P, C> {
        Followed {
            by_pane: panes
                .iter()
                .filter_map(|p| self.by_pane.remove_entry(p))
                .collect(),
        }
    }

    /// Take in the records that came with a moved tab (`take_panes` in the window it left).
    pub fn absorb(&mut self, moved: Followed<P, C>) {
        self.by_pane.extend(moved.by_pane);
    }
}

/// Why "Go to terminal folder" is not available, in plain words.
pub const NOT_REPORTED: &str =
    "The shell does not report its folder. Turn on shell integration in the remote shell.";

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(pane: u32, f: Option<&str>) -> Seen<u32> {
        Seen {
            pane,
            folder: f.map(str::to_string),
        }
    }

    fn ready<'a>(cwd: Option<&'a str>) -> Browser<'a> {
        Browser::Ready { cwd }
    }

    fn facts<'a>() -> DockFacts<'a> {
        DockFacts {
            has_dock: true,
            has_view: true,
            connected: true,
            shown: true,
            dialog_open: false,
            editing_path: false,
            cwd: Some("/home/u"),
        }
    }

    #[test]
    fn browser_state_picks_the_first_reason_in_order() {
        assert_eq!(browser_state(facts()), ready(Some("/home/u")));
        let f = |g: fn(&mut DockFacts<'static>)| {
            let mut x = facts();
            g(&mut x);
            browser_state(x)
        };
        assert_eq!(f(|x| x.has_dock = false), Browser::NoDock);
        // A dock whose view is not made yet (the first connect) is waited for, not skipped.
        assert_eq!(f(|x| x.has_view = false), Browser::NotReady);
        assert_eq!(f(|x| x.connected = false), Browser::NotReady);
        assert_eq!(f(|x| x.shown = false), Browser::Hidden);
        assert_eq!(f(|x| x.dialog_open = true), Browser::Busy);
        assert_eq!(f(|x| x.editing_path = true), Browser::Typing);
        // Order: no dock beats everything, hidden beats a dialog.
        assert_eq!(
            f(|x| {
                x.has_dock = false;
                x.shown = false;
            }),
            Browser::NoDock
        );
        assert_eq!(
            f(|x| {
                x.shown = false;
                x.dialog_open = true;
            }),
            Browser::Hidden
        );
    }

    #[test]
    fn first_look_with_a_valid_folder_goes() {
        let n = seen(1, Some("/srv/app/"));
        assert_eq!(
            decide(None, &n, ready(Some("/home/u"))),
            Follow::Go("/srv/app".into())
        );
    }

    #[test]
    fn a_changed_folder_goes_once() {
        let a = seen(1, Some("/srv"));
        let b = seen(1, Some("/srv/app"));
        assert_eq!(
            decide(Some(&a), &b, ready(Some("/srv"))),
            Follow::Go("/srv/app".into())
        );
        // The same folder again (every redraw): nothing, even if the user browsed elsewhere.
        assert_eq!(decide(Some(&b), &b, ready(Some("/etc"))), Follow::Idle);
    }

    #[test]
    fn a_trailing_slash_is_not_a_change() {
        let a = seen(1, Some("/srv/app"));
        let b = seen(1, Some("/srv/app/"));
        assert_eq!(decide(Some(&a), &b, ready(Some("/etc"))), Follow::Idle);
    }

    #[test]
    fn a_tab_switch_goes_even_with_the_same_folder() {
        let a = seen(1, Some("/srv"));
        let b = seen(2, Some("/srv"));
        assert_eq!(
            decide(Some(&a), &b, ready(Some("/etc"))),
            Follow::Go("/srv".into())
        );
    }

    #[test]
    fn already_there_does_not_navigate() {
        let a = seen(1, Some("/srv"));
        let b = seen(1, Some("/srv/app"));
        assert_eq!(decide(Some(&a), &b, ready(Some("/srv/app"))), Follow::Idle);
    }

    #[test]
    fn untrusted_folders_are_refused() {
        for bad in [
            "relative/dir",
            "/a/../etc",
            "/a\0b",
            "/a\u{202e}b",
            "",
            "~/x",
        ] {
            let n = seen(1, Some(bad));
            assert_eq!(decide(None, &n, ready(None)), Follow::Idle, "{bad:?}");
        }
        let long = format!("/{}", "a".repeat(10_000));
        assert_eq!(
            decide(None, &seen(1, Some(&long)), ready(None)),
            Follow::Idle
        );
        assert_eq!(decide(None, &seen(1, None), ready(None)), Follow::Idle);
    }

    #[test]
    fn a_browser_that_is_not_ready_waits_and_is_not_recorded() {
        let n = seen(1, Some("/srv"));
        for b in [
            Browser::NoDock,
            Browser::NotReady,
            Browser::Hidden,
            Browser::Busy,
        ] {
            assert_eq!(decide(None, &n, b), Follow::Wait, "{b:?}");
            // Nothing valid to wait for: not a wait.
            assert_eq!(decide(None, &seen(1, None), b), Follow::Idle, "{b:?}");
            // Unchanged since the last look: nothing to wait for either.
            assert_eq!(decide(Some(&n), &n, b), Follow::Idle, "{b:?}");
        }
    }

    #[test]
    fn typing_a_path_is_not_interrupted() {
        let n = seen(1, Some("/srv"));
        assert_eq!(decide(None, &n, Browser::Typing), Follow::Idle);
    }

    #[test]
    fn one_shot_needs_a_valid_folder() {
        assert_eq!(one_shot(&seen(1, Some("/srv/x/"))), Some("/srv/x".into()));
        assert_eq!(one_shot(&seen(1, Some("rel"))), None);
        assert_eq!(one_shot(&seen(1, None)), None);
    }

    #[test]
    fn the_reason_is_plain_text() {
        assert!(!NOT_REPORTED.contains('\n'));
    }

    #[test]
    fn a_reload_older_than_the_save_or_during_it_is_ignored() {
        // First read, nothing written yet: applies, even at generation 0.
        assert!(reload_applies(Some(0), None, 0));
        assert!(reload_applies(None, None, 0));
        // A save in flight.
        assert!(!reload_applies(Some(9), Some(1), 1));
        // A read that started before the save landed (arrives after its done callback).
        assert!(!reload_applies(Some(5), Some(5), 0));
        assert!(!reload_applies(Some(4), Some(5), 0));
        // A newer read (an import) applies; an unknown generation counts as newest.
        assert!(reload_applies(Some(6), Some(5), 0));
        assert!(reload_applies(None, Some(5), 0));
    }

    #[test]
    fn only_the_panes_own_server_is_followed() {
        let mut homes: Followed<u32, &str> = Followed::default();
        assert!(homes.accept(&1, &"conn-a", Some("a.example")));
        assert!(homes.accept(&1, &"conn-a", Some("A.example")));
        // A nested ssh to another machine.
        assert!(!homes.accept(&1, &"conn-a", Some("b.example")));
        assert!(homes.accept(&1, &"conn-a", Some("a.example")));
        // No host given: accepted, and it does not set the home.
        assert!(homes.accept(&2, &"conn-a", None));
        assert!(homes.accept(&2, &"conn-a", Some("c.example")));
        assert!(homes.accept(&1, &"conn-a", None));
        // Another pane learns its own.
        assert!(homes.accept(&3, &"conn-a", Some("b.example")));
    }

    #[test]
    fn a_moved_panes_record_leaves_whole_and_arrives_whole() {
        // The pane's tab moves to another window: its home and its last look go together, and
        // the window it left keeps nothing for it.
        let mut from: Followed<u32, &str> = Followed::default();
        assert!(from.accept(&1, &"host a", Some("a.example")));
        from.note(&"host a", seen(1, Some("/srv/app")));
        assert!(from.accept(&2, &"host a", Some("a.example")));
        let moved = from.take_panes(&[1]);
        assert!(from.last(&1, &"host a").is_none());
        // Pane 2 stayed, and still has its home: a nested host is refused.
        assert!(!from.accept(&2, &"host a", Some("nested.example")));
        let mut to: Followed<u32, &str> = Followed::default();
        to.absorb(moved);
        // The home came along: the nested host is still refused, the home still accepted.
        assert!(!to.accept(&1, &"host a", Some("nested.example")));
        assert!(to.accept(&1, &"host a", Some("a.example")));
        assert_eq!(
            to.last(&1, &"host a").and_then(|s| s.folder.as_deref()),
            Some("/srv/app")
        );
    }

    #[test]
    fn a_retargeted_pane_goes_to_the_same_folder_on_its_new_host() {
        let mut f: Followed<u32, &str> = Followed::default();
        let browser = ready(Some("/elsewhere"));
        // Seen and acted on for the first host.
        assert!(f.accept(&1, &"host a", Some("a.example")));
        let now = seen(1, Some("/srv/app"));
        assert_eq!(
            decide(f.last(&1, &"host a"), &now, browser),
            Follow::Go("/srv/app".into())
        );
        f.note(&"host a", now);
        // Edit and retry to host b, whose shell starts in the same path: the browser of host b
        // has not been there, so it goes.
        assert!(f.accept(&1, &"host b", Some("b.example")));
        let now = seen(1, Some("/srv/app"));
        assert_eq!(
            decide(f.last(&1, &"host b"), &now, browser),
            Follow::Go("/srv/app".into())
        );
        // On the same connection, nothing new.
        f.note(&"host b", now.clone());
        assert_eq!(decide(f.last(&1, &"host b"), &now, browser), Follow::Idle);
        // Turning the switch on again counts as a change.
        f.forget_looks();
        assert!(f.last(&1, &"host b").is_none());
    }

    #[test]
    fn a_retargeted_pane_accepts_its_new_host() {
        let mut homes: Followed<u32, &str> = Followed::default();
        assert!(homes.accept(&1, &"bookmark one", Some("a.example")));
        // "Edit and retry" pointed the pane at another server: its shell is home now.
        assert!(homes.accept(&1, &"edited: b", Some("b.example")));
        assert!(!homes.accept(&1, &"edited: b", Some("a.example")));
        // A reconnect to the same target keeps the home it learned.
        assert!(homes.accept(&1, &"edited: b", Some("B.example")));
        homes.retain(|_| false);
        assert!(homes.accept(&1, &"edited: b", Some("c.example")));
    }
}
