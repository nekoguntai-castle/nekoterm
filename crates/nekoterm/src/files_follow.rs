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
//! * The browser moves only when the active tab or its reported folder differs from what was last
//!   looked at, so the user can browse elsewhere until the shell's folder changes next.
//! * A pending listing does not hold the move back: the shell's newest folder wins, and the
//!   ordinary navigation supersedes the listing in flight (history and the listing generation are
//!   the navigation function's own).
//! * A path being typed in the browser is not interrupted; that change is not replayed.
//! * A change seen while the browser of the same host is not connected yet is kept for when it
//!   is (`Follow::Wait`); a change for another host, or with no browser, is dropped (`Idle`).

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

/// What the docked remote browser is like right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Browser<'a> {
    /// A browser is docked for the host of the active tab and shown.
    pub same_host: bool,
    pub connected: bool,
    /// The user is typing a path in it.
    pub editing_path: bool,
    /// The folder it shows.
    pub cwd: Option<&'a str>,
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

/// Should the browser move? `on`: the switch. `last`: the last look that was noted (None before
/// the first). `now`: the look now.
pub fn decide<P: PartialEq>(
    on: bool,
    last: Option<&Seen<P>>,
    now: &Seen<P>,
    browser: Browser<'_>,
) -> Follow {
    if !on {
        return Follow::Idle;
    }
    let Some(target) = now.valid() else {
        return Follow::Idle;
    };
    let changed = last.is_none_or(|l| l.pane != now.pane || l.valid().as_deref() != Some(&target));
    if !changed || !browser.same_host || browser.editing_path {
        return Follow::Idle;
    }
    if !browser.connected {
        return Follow::Wait;
    }
    if browser.cwd == Some(target.as_str()) {
        return Follow::Idle;
    }
    Follow::Go(target)
}

/// The folder for the one-shot "Go to terminal folder": the reported one if valid.
pub fn one_shot<P>(now: &Seen<P>) -> Option<String> {
    now.valid()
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
        Browser {
            same_host: true,
            connected: true,
            editing_path: false,
            cwd,
        }
    }

    #[test]
    fn off_never_moves() {
        let n = seen(1, Some("/srv"));
        assert_eq!(decide(false, None, &n, ready(Some("/"))), Follow::Idle);
    }

    #[test]
    fn first_look_with_a_valid_folder_goes() {
        let n = seen(1, Some("/srv/app/"));
        assert_eq!(
            decide(true, None, &n, ready(Some("/home/u"))),
            Follow::Go("/srv/app".into())
        );
    }

    #[test]
    fn a_changed_folder_goes_once() {
        let a = seen(1, Some("/srv"));
        let b = seen(1, Some("/srv/app"));
        assert_eq!(
            decide(true, Some(&a), &b, ready(Some("/srv"))),
            Follow::Go("/srv/app".into())
        );
        // The same folder again (every redraw): nothing, even if the user browsed elsewhere.
        assert_eq!(
            decide(true, Some(&b), &b, ready(Some("/etc"))),
            Follow::Idle
        );
    }

    #[test]
    fn a_trailing_slash_is_not_a_change() {
        let a = seen(1, Some("/srv/app"));
        let b = seen(1, Some("/srv/app/"));
        assert_eq!(
            decide(true, Some(&a), &b, ready(Some("/etc"))),
            Follow::Idle
        );
    }

    #[test]
    fn a_tab_switch_goes_even_with_the_same_folder() {
        let a = seen(1, Some("/srv"));
        let b = seen(2, Some("/srv"));
        assert_eq!(
            decide(true, Some(&a), &b, ready(Some("/etc"))),
            Follow::Go("/srv".into())
        );
    }

    #[test]
    fn already_there_does_not_navigate() {
        let a = seen(1, Some("/srv"));
        let b = seen(1, Some("/srv/app"));
        assert_eq!(
            decide(true, Some(&a), &b, ready(Some("/srv/app"))),
            Follow::Idle
        );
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
            assert_eq!(decide(true, None, &n, ready(None)), Follow::Idle, "{bad:?}");
        }
        let long = format!("/{}", "a".repeat(10_000));
        assert_eq!(
            decide(true, None, &seen(1, Some(&long)), ready(None)),
            Follow::Idle
        );
        assert_eq!(
            decide(true, None, &seen(1, None), ready(None)),
            Follow::Idle
        );
    }

    #[test]
    fn another_host_or_no_browser_is_dropped() {
        let n = seen(1, Some("/srv"));
        let b = Browser {
            same_host: false,
            ..ready(None)
        };
        assert_eq!(decide(true, None, &n, b), Follow::Idle);
    }

    #[test]
    fn a_browser_not_connected_yet_waits() {
        let n = seen(1, Some("/srv"));
        let b = Browser {
            connected: false,
            ..ready(None)
        };
        assert_eq!(decide(true, None, &n, b), Follow::Wait);
        // Nothing valid to wait for: not a wait.
        assert_eq!(decide(true, None, &seen(1, None), b), Follow::Idle);
    }

    #[test]
    fn typing_a_path_is_not_interrupted() {
        let n = seen(1, Some("/srv"));
        let b = Browser {
            editing_path: true,
            ..ready(None)
        };
        assert_eq!(decide(true, None, &n, b), Follow::Idle);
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
}
