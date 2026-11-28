//! The rules of the update notice, with no UI and no network: when an automatic check is due, how
//! one check at a time works, what a result means for the notice, and what a skipped version does.
//! Pure and tested; the controller (`mod.rs`) only runs what this says.

use nekoterm_core::update::{CheckOutcome, NoUpdate, Offer, UpdateError, Version};

/// The automatic check runs about once in this time (seconds).
pub const INTERVAL_SECS: u64 = 24 * 60 * 60;
/// After a failed automatic check, the next one waits this long (seconds).
pub const RETRY_SECS: u64 = 60 * 60;
/// How long after start-up the first automatic check waits.
pub const START_DELAY: std::time::Duration = std::time::Duration::from_secs(20);
/// How often the schedule looks at the clock while the app runs.
pub const TICK: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// Is an automatic check due? `last` is the stored time of the last completed check (seconds
/// since the epoch). A time in the future (the clock was set back) counts as due.
pub fn due(now: u64, last: Option<u64>) -> bool {
    match last {
        None => true,
        Some(l) => l > now || now - l >= INTERVAL_SECS,
    }
}

/// What the controller is doing. One of these at a time: that is "one check at a time".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Idle,
    /// A check is running. `manual`: a person asked (a manual request during an automatic check
    /// joins it and turns this on, so its result is reported).
    Checking {
        manual: bool,
    },
    Downloading,
    /// The verified installer is held, waiting for the app to quit.
    Ready,
}

/// What asking for a check did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Start {
    /// A new check must be started.
    Started,
    /// One is already running; this request joined it (no second request goes out).
    Joined,
    /// A download or a verified installer is in hand: no check now.
    Busy,
}

/// What a finished check means for the UI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    /// A message for a toast: level and text. Never for an automatic check that failed or found
    /// nothing.
    pub toast: Option<(Level, String)>,
    /// Show the notice strip for this offer.
    pub announce: bool,
    /// Open the details dialog (a manual check that found a version).
    pub open_details: bool,
    /// The check completed (not an error): store the time.
    pub completed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Info,
    Error,
}

#[derive(Debug)]
pub struct Machine {
    pub phase: Phase,
    pub offer: Option<Offer>,
    pub skipped: Option<Version>,
}

impl Default for Machine {
    fn default() -> Self {
        Machine {
            phase: Phase::Idle,
            offer: None,
            skipped: None,
        }
    }
}

impl Machine {
    pub fn start_check(&mut self, manual: bool) -> Start {
        match self.phase {
            Phase::Idle => {
                self.phase = Phase::Checking { manual };
                Start::Started
            }
            Phase::Checking { manual: m } => {
                self.phase = Phase::Checking {
                    manual: m || manual,
                };
                Start::Joined
            }
            Phase::Downloading | Phase::Ready => Start::Busy,
        }
    }

    /// A check ended. Returns what to show. Only meaningful while `Checking`; anything else is
    /// ignored (a stale result).
    pub fn finish_check(
        &mut self,
        running: &Version,
        result: Result<CheckOutcome, UpdateError>,
    ) -> Option<Report> {
        let Phase::Checking { manual } = self.phase else {
            return None;
        };
        self.phase = Phase::Idle;
        Some(match result {
            Err(e) => Report {
                toast: manual.then(|| (Level::Error, format!("Could not check for updates. {e}"))),
                announce: false,
                open_details: false,
                completed: false,
            },
            Ok(CheckOutcome::NoUpdate(why)) => {
                self.offer = None;
                Report {
                    toast: manual.then(|| (Level::Info, up_to_date_text(running, why))),
                    announce: false,
                    open_details: false,
                    completed: true,
                }
            }
            Ok(CheckOutcome::Available(offer)) => {
                let skipped = self.skipped == Some(offer.version);
                let show = manual || !skipped;
                self.offer = Some(offer);
                Report {
                    toast: None,
                    announce: show,
                    open_details: manual,
                    completed: true,
                }
            }
        })
    }

    /// The user chose "Skip this version" for the offered one.
    pub fn skip_offered(&mut self) -> Option<Version> {
        let v = self.offer.as_ref()?.version;
        self.skipped = Some(v);
        Some(v)
    }
}

fn up_to_date_text(running: &Version, why: NoUpdate) -> String {
    match why {
        NoUpdate::Older => format!(
            "NekoTerm {running} is newer than the latest release. There is nothing to update."
        ),
        _ => format!("NekoTerm {running} is up to date."),
    }
}

/// The setup waits this long for the app to exit; a second installer is not started inside it.
pub const INSTALLER_WAIT_SECS: u64 = 70;

/// May an installer be started now, `since` seconds after the last one was started (None: never)?
/// One apply at a time: while an earlier one may still be waiting for this process, no second one.
pub fn may_start_installer(since: Option<u64>) -> bool {
    since.is_none_or(|s| s >= INSTALLER_WAIT_SECS)
}

/// What the stored `update.pending_version` means at start-up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pending {
    /// Nothing stored.
    Nothing,
    /// Clear the row, say nothing (the update happened, or the value is not a version).
    ClearSilently,
    /// The update to this version was started but the running version is lower: say so, clear the row.
    NotInstalled(Version),
}

/// The row holds a version only, parsed strictly; anything else is cleared without a notice.
pub fn pending_outcome(stored: Option<&str>, running: &Version) -> Pending {
    let Some(text) = stored else {
        return Pending::Nothing;
    };
    match Version::parse(text) {
        None => Pending::ClearSilently,
        Some(v) if *running < v => Pending::NotInstalled(v),
        Some(_) => Pending::ClearSilently,
    }
}

/// Should the schedule start an automatic check now?
pub fn auto_check_now(
    enabled: bool,
    eligible: bool,
    phase: Phase,
    now: u64,
    last: Option<u64>,
    retry_after: u64,
) -> bool {
    enabled && eligible && phase == Phase::Idle && now >= retry_after && due(now, last)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_core::update::Offer;

    fn v(a: u32, b: u32, c: u32) -> Version {
        Version {
            major: a,
            minor: b,
            patch: c,
        }
    }

    fn offer(ver: Version) -> Offer {
        Offer {
            version: ver,
            title: String::new(),
            notes: String::new(),
            installer: None,
        }
    }

    #[test]
    fn due_after_a_day_or_when_never_checked_or_the_clock_went_back() {
        assert!(due(1_000, None));
        assert!(!due(1_000 + INTERVAL_SECS - 1, Some(1_000)));
        assert!(due(1_000 + INTERVAL_SECS, Some(1_000)));
        assert!(due(10, Some(1_000)), "a stored time in the future");
    }

    #[test]
    fn the_schedule_needs_the_setting_eligibility_idleness_and_the_retry_wait() {
        let ok = |e, el, ph, now, last, retry| auto_check_now(e, el, ph, now, last, retry);
        assert!(ok(true, true, Phase::Idle, 100_000, None, 0));
        assert!(
            !ok(false, true, Phase::Idle, 100_000, None, 0),
            "setting off"
        );
        assert!(
            !ok(true, false, Phase::Idle, 100_000, None, 0),
            "temporary profile or test dir"
        );
        assert!(!ok(
            true,
            true,
            Phase::Checking { manual: false },
            100_000,
            None,
            0
        ));
        assert!(!ok(true, true, Phase::Downloading, 100_000, None, 0));
        assert!(
            !ok(true, true, Phase::Idle, 100_000, None, 100_001),
            "waiting after a failure"
        );
        assert!(
            !ok(true, true, Phase::Idle, 100_000, Some(99_000), 0),
            "checked an hour ago"
        );
    }

    #[test]
    fn one_check_at_a_time_and_a_manual_request_joins_an_automatic_one() {
        let mut m = Machine::default();
        assert_eq!(m.start_check(false), Start::Started);
        assert_eq!(m.start_check(false), Start::Joined);
        assert_eq!(m.start_check(true), Start::Joined);
        assert_eq!(m.phase, Phase::Checking { manual: true });
        // The joined request is answered when the one check ends.
        let r = m
            .finish_check(&v(0, 1, 0), Ok(CheckOutcome::NoUpdate(NoUpdate::Same)))
            .expect("report");
        assert!(r.toast.is_some());
        assert_eq!(m.phase, Phase::Idle);
        // A result nobody waits for is dropped.
        assert!(
            m.finish_check(&v(0, 1, 0), Ok(CheckOutcome::NoUpdate(NoUpdate::Same)))
                .is_none()
        );
        assert_eq!(m.start_check(false), Start::Started);
    }

    #[test]
    fn no_check_while_a_download_or_a_verified_installer_is_in_hand() {
        for p in [Phase::Downloading, Phase::Ready] {
            let mut m = Machine {
                phase: p,
                ..Machine::default()
            };
            assert_eq!(m.start_check(true), Start::Busy);
            assert_eq!(m.phase, p);
        }
    }

    #[test]
    fn a_failed_automatic_check_is_silent_and_a_failed_manual_one_says_why() {
        let e = || Err(UpdateError::Network("timed out".into()));
        let mut m = Machine::default();
        m.start_check(false);
        let r = m.finish_check(&v(0, 1, 0), e()).expect("report");
        assert_eq!(r.toast, None);
        assert!(!r.announce && !r.completed);
        m.start_check(true);
        let r = m.finish_check(&v(0, 1, 0), e()).expect("report");
        let (level, text) = r.toast.expect("toast");
        assert_eq!(level, Level::Error);
        assert!(text.contains("timed out"), "{text}");
    }

    #[test]
    fn a_skipped_version_is_not_announced_by_the_automatic_check_but_the_manual_one_shows_it() {
        let mut m = Machine {
            skipped: Some(v(0, 2, 0)),
            ..Machine::default()
        };
        m.start_check(false);
        let r = m
            .finish_check(&v(0, 1, 0), Ok(CheckOutcome::Available(offer(v(0, 2, 0)))))
            .expect("report");
        assert!(!r.announce && !r.open_details);
        assert!(
            r.completed,
            "a skipped version still counts as a completed check"
        );
        // The manual check shows it.
        m.start_check(true);
        let r = m
            .finish_check(&v(0, 1, 0), Ok(CheckOutcome::Available(offer(v(0, 2, 0)))))
            .expect("report");
        assert!(r.announce && r.open_details);
        // A newer version than the skipped one is announced again.
        m.start_check(false);
        let r = m
            .finish_check(&v(0, 1, 0), Ok(CheckOutcome::Available(offer(v(0, 3, 0)))))
            .expect("report");
        assert!(r.announce);
    }

    #[test]
    fn the_pending_update_row_at_start_up() {
        let run = v(0, 1, 0);
        assert_eq!(pending_outcome(None, &run), Pending::Nothing);
        assert_eq!(
            pending_outcome(Some("0.2.0"), &run),
            Pending::NotInstalled(v(0, 2, 0))
        );
        assert_eq!(pending_outcome(Some("0.1.0"), &run), Pending::ClearSilently);
        assert_eq!(pending_outcome(Some("0.0.9"), &run), Pending::ClearSilently);
        for bad in [
            "",
            "x",
            "0.2",
            "0.2.0-rc1",
            " 0.2.0",
            "0.2.0\n",
            "9999999.0.0",
        ] {
            assert_eq!(
                pending_outcome(Some(bad), &run),
                Pending::ClearSilently,
                "{bad:?}"
            );
        }
    }

    #[test]
    fn one_installer_at_a_time() {
        assert!(may_start_installer(None));
        assert!(!may_start_installer(Some(0)));
        assert!(!may_start_installer(Some(INSTALLER_WAIT_SECS - 1)));
        assert!(may_start_installer(Some(INSTALLER_WAIT_SECS)));
    }

    #[test]
    fn skip_records_the_offered_version_only() {
        let mut m = Machine::default();
        assert_eq!(m.skip_offered(), None);
        m.offer = Some(offer(v(0, 4, 0)));
        assert_eq!(m.skip_offered(), Some(v(0, 4, 0)));
        assert_eq!(m.skipped, Some(v(0, 4, 0)));
    }
}
