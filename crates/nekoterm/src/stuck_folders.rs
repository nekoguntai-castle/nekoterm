//! The "folder checks are stuck" notice: one app-wide, lasting toast per episode.
//!
//! Folder checks run on helper threads that can hang on a dead network share
//! (`nekoterm_core::stuck_checks_full`). While the list of stuck helpers is full no new check is
//! started, so start folders fall back to the home folder. That is a state of the whole app, not
//! of one tab: it is said once when it begins, stays said while it stands, and is said again only
//! after it has ended and begun anew. The decision is pure ([`next`]); the one record of "said"
//! is process-wide ([`poll`]).

use std::sync::Mutex;
use std::time::Duration;

/// What the toast says.
pub const TEXT: &str = "Folder checks are stuck on unreachable locations (a network share that does not answer), so new tabs start in the home folder instead of their start folder until the stuck checks end or NekoTerm is restarted.";
/// The toast's one button (it only dismisses).
pub const ACTION: &str = "OK";
/// How long the toast stays at least.
pub const LIFETIME: Duration = Duration::from_secs(30);

/// Whether the notice for the current stretch of "list is full" was raised.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Episode {
    /// The list is not full, or it is and nothing was said yet.
    Quiet,
    /// Said for the stretch that is still going on.
    Said,
}

/// The next state given whether the list is full now, and whether to raise the notice now. Pure.
pub fn next(state: Episode, full: bool) -> (Episode, bool) {
    match (state, full) {
        (Episode::Quiet, true) => (Episode::Said, true),
        (Episode::Said, true) => (Episode::Said, false),
        (_, false) => (Episode::Quiet, false),
    }
}

static EPISODE: Mutex<Episode> = Mutex::new(Episode::Quiet);

/// Feed the current fullness of the stuck list; true when the notice is to be raised now.
pub fn poll(full: bool) -> bool {
    poll_in(&EPISODE, full)
}

/// [`poll`] on a given record (tests use their own, so parallel tests cannot interleave).
fn poll_in(record: &Mutex<Episode>, full: bool) -> bool {
    let mut g = record
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (state, raise) = next(*g, full);
    *g = state;
    raise
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_notice_is_raised_once_per_episode() {
        let (s, raise) = next(Episode::Quiet, false);
        assert_eq!((s, raise), (Episode::Quiet, false));
        let (s, raise) = next(s, true);
        assert_eq!((s, raise), (Episode::Said, true));
        // Every later spawn and activation while the list stays full: nothing more.
        let (s, raise) = next(s, true);
        assert_eq!((s, raise), (Episode::Said, false));
        // The list emptied: the episode is over; a new one is said again.
        let (s, raise) = next(s, false);
        assert_eq!((s, raise), (Episode::Quiet, false));
        assert_eq!(next(s, true), (Episode::Said, true));
    }

    #[test]
    fn the_process_record_follows_the_same_rule() {
        // A record of its own: the app's record is polled by other tests running in parallel.
        let record = Mutex::new(Episode::Quiet);
        assert!(!poll_in(&record, false));
        assert!(poll_in(&record, true));
        assert!(!poll_in(&record, true));
        assert!(!poll_in(&record, false));
        assert!(poll_in(&record, true));
        assert!(!poll_in(&record, false));
    }
}
