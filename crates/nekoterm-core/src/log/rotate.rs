//! The file shift behind log rotation: `name` becomes `name.1`, `name.1` becomes `name.2`, and so
//! on, `keep` files at most. It is all-or-nothing: if any step fails (after brief retries on
//! sharing errors) the steps already done are undone, so a failed rotation never leaves a gap
//! such as a missing `name.1`, and never loses the oldest file.
//!
//! The file system is reached through [`ShiftOps`], so the retry and rollback logic is tested
//! with an in-memory fake on every OS. The one OS-specific piece is [`sharing_retry_class`].

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Pauses between attempts at one rename that failed with a transient error.
const RETRY_PAUSES_MS: [u64; 5] = [10, 20, 40, 80, 120];
/// Most time spent waiting in the whole shift: the steps forward, and the undo after a failure.
/// Together at most 300 ms.
const FORWARD_BUDGET: Duration = Duration::from_millis(200);
const UNDO_BUDGET: Duration = Duration::from_millis(100);

/// Whether, and how often, a failed rename is worth trying again.
/// Only the Windows classifier produces the retrying variants; elsewhere they exist for the
/// shared shift logic and its tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
pub(super) enum Retry {
    /// Not a sharing problem.
    No,
    /// Might be a real access denial: one more try.
    Once,
    /// Another program holds the file; it may let go soon.
    Yes,
}

/// The operations a shift needs. [`RealOps`] is the file system; tests supply a fake.
pub(super) trait ShiftOps {
    fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()>;
    fn remove(&mut self, p: &Path) -> io::Result<()>;
    fn exists(&mut self, p: &Path) -> bool;
    fn pause(&mut self, d: Duration);
    fn retry_class(&self, e: &io::Error) -> Retry;
}

pub(super) struct RealOps;

impl ShiftOps for RealOps {
    fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()> {
        std::fs::rename(from, to)
    }
    fn remove(&mut self, p: &Path) -> io::Result<()> {
        std::fs::remove_file(p)
    }
    fn exists(&mut self, p: &Path) -> bool {
        std::fs::symlink_metadata(p).is_ok()
    }
    fn pause(&mut self, d: Duration) {
        std::thread::sleep(d);
    }
    fn retry_class(&self, e: &io::Error) -> Retry {
        sharing_retry_class(e)
    }
}

/// Windows: a sharing violation (32) or a lock violation (33) is what a program holding the file
/// open without delete sharing causes. Access denied (5, PermissionDenied) looks the same in
/// some cases but can be a real ACL denial, so it gets one retry only.
#[cfg(windows)]
fn sharing_retry_class(e: &io::Error) -> Retry {
    match e.raw_os_error() {
        Some(32 | 33) => Retry::Yes,
        Some(5) => Retry::Once,
        _ if e.kind() == io::ErrorKind::PermissionDenied => Retry::Once,
        _ => Retry::No,
    }
}

/// Elsewhere an open file can be renamed, so a failure is not a sharing problem that passes.
#[cfg(not(windows))]
fn sharing_retry_class(_e: &io::Error) -> Retry {
    Retry::No
}

/// `path` with `.n` appended: `name.log` -> `name.log.1`.
pub(super) fn numbered(path: &Path, n: usize) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(format!(".{n}"));
    PathBuf::from(s)
}

/// Where the oldest file waits during a shift.
pub(super) fn parked(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".rotating");
    PathBuf::from(s)
}

fn retry<T>(
    ops: &mut dyn ShiftOps,
    budget: &mut Duration,
    mut f: impl FnMut(&mut dyn ShiftOps) -> io::Result<T>,
) -> io::Result<T> {
    let mut pauses = RETRY_PAUSES_MS.iter();
    let mut once_used = false;
    loop {
        match f(ops) {
            Err(e) => {
                let again = match ops.retry_class(&e) {
                    Retry::No => false,
                    Retry::Once => !std::mem::replace(&mut once_used, true),
                    Retry::Yes => true,
                };
                let wait = pauses
                    .next()
                    .map(|ms| Duration::from_millis(*ms).min(*budget))
                    .filter(|d| again && !d.is_zero());
                match wait {
                    Some(d) => {
                        *budget -= d;
                        ops.pause(d);
                    }
                    None => return Err(e),
                }
            }
            r => return r,
        }
    }
}

/// Shift `path` -> `path.1` -> ... -> `path.keep`, dropping what was in `path.keep`. `path` is
/// closed by the caller. On error the files are as they were, unless the error text says that
/// some could not be put back (and says where they are).
pub(super) fn shift(path: &Path, keep: usize, ops: &mut dyn ShiftOps) -> io::Result<()> {
    let mut forward = FORWARD_BUDGET;
    if keep == 0 {
        return retry(ops, &mut forward, |o| o.remove(path));
    }
    // A leftover from a crash during an earlier shift: the oldest file, which is dropped anyway.
    let stale = parked(path);
    if ops.exists(&stale) {
        let _ = ops.remove(&stale);
    }
    let mut done: Vec<(PathBuf, PathBuf)> = Vec::new();
    match shift_steps(path, keep, ops, &mut forward, &mut done) {
        Ok(()) => {
            // The oldest file, parked until now so that a failure could bring it back. If this
            // fails, the next shift removes it.
            let _ = ops.remove(&stale);
            Ok(())
        }
        Err(e) => {
            let mut undo = UNDO_BUDGET;
            // Undo newest first, and stop at the first step that cannot be undone: going on
            // could overwrite a file that is still in the slot.
            let mut undone = 0;
            for (from, to) in done.iter().rev() {
                if retry(ops, &mut undo, |o| o.rename(to, from)).is_err() {
                    break;
                }
                undone += 1;
            }
            let left = &done[..done.len() - undone];
            if left.is_empty() {
                Err(e)
            } else {
                let places: Vec<String> = left
                    .iter()
                    .rev()
                    .map(|(from, to)| format!("{} is at {}", from.display(), to.display()))
                    .collect();
                Err(io::Error::new(
                    e.kind(),
                    format!("{e}; could not be put back: {}", places.join(", ")),
                ))
            }
        }
    }
}

fn shift_steps(
    path: &Path,
    keep: usize,
    ops: &mut dyn ShiftOps,
    budget: &mut Duration,
    done: &mut Vec<(PathBuf, PathBuf)>,
) -> io::Result<()> {
    let mut step = |ops: &mut dyn ShiftOps, from: PathBuf, to: PathBuf| -> io::Result<()> {
        retry(ops, budget, |o| o.rename(&from, &to))?;
        done.push((from, to));
        Ok(())
    };
    // Every rename below goes into a name that is free at that moment: the oldest file is parked
    // first, then each file moves up into the place the one above it left.
    if ops.exists(&numbered(path, keep)) {
        step(ops, numbered(path, keep), parked(path))?;
    }
    for n in (1..keep).rev() {
        if ops.exists(&numbered(path, n)) {
            step(ops, numbered(path, n), numbered(path, n + 1))?;
        }
    }
    step(ops, path.to_path_buf(), numbered(path, 1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeSet, HashMap};

    /// In-memory directory. `fail` maps a rename source to the number of failures left
    /// (`u32::MAX`: always). A rename onto an existing name is refused (the real rename would
    /// overwrite, which the shift must never rely on: that is how files get lost).
    struct Fake {
        files: BTreeSet<PathBuf>,
        fail: HashMap<PathBuf, u32>,
        /// Renames into these names always fail.
        fail_to: BTreeSet<PathBuf>,
        class: Retry,
        slept: Duration,
    }

    impl Fake {
        fn with(names: &[&str]) -> Fake {
            Fake {
                files: names.iter().map(PathBuf::from).collect(),
                fail: HashMap::new(),
                fail_to: BTreeSet::new(),
                class: Retry::Yes,
                slept: Duration::ZERO,
            }
        }
        fn names(&self) -> Vec<String> {
            self.files
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect()
        }
    }

    impl ShiftOps for Fake {
        fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()> {
            if let Some(n) = self.fail.get_mut(from)
                && *n > 0
            {
                if *n != u32::MAX {
                    *n -= 1;
                }
                return Err(io::Error::other("held"));
            }
            if self.fail_to.contains(to) {
                return Err(io::Error::other("held"));
            }
            if self.files.contains(to) {
                return Err(io::Error::from(io::ErrorKind::AlreadyExists));
            }
            if !self.files.remove(from) {
                return Err(io::Error::from(io::ErrorKind::NotFound));
            }
            self.files.insert(to.to_path_buf());
            Ok(())
        }
        fn remove(&mut self, p: &Path) -> io::Result<()> {
            if self.files.remove(p) {
                Ok(())
            } else {
                Err(io::Error::from(io::ErrorKind::NotFound))
            }
        }
        fn exists(&mut self, p: &Path) -> bool {
            self.files.contains(p)
        }
        fn pause(&mut self, d: Duration) {
            self.slept += d;
        }
        fn retry_class(&self, _e: &io::Error) -> Retry {
            self.class
        }
    }

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    #[test]
    fn shifts_everything_up_and_drops_the_oldest() {
        let mut fs = Fake::with(&["a.log", "a.log.1", "a.log.2"]);
        shift(&p("a.log"), 2, &mut fs).unwrap();
        assert_eq!(fs.names(), ["a.log.1", "a.log.2"]);
        assert_eq!(fs.slept, Duration::ZERO);
    }

    #[test]
    fn shift_with_gaps_and_one_kept_file() {
        let mut fs = Fake::with(&["a.log", "a.log.2"]);
        shift(&p("a.log"), 3, &mut fs).unwrap();
        assert_eq!(fs.names(), ["a.log.1", "a.log.3"]);
        let mut fs = Fake::with(&["a.log", "a.log.1"]);
        shift(&p("a.log"), 1, &mut fs).unwrap();
        assert_eq!(fs.names(), ["a.log.1"]);
    }

    #[test]
    fn keep_zero_removes_the_log() {
        let mut fs = Fake::with(&["a.log"]);
        shift(&p("a.log"), 0, &mut fs).unwrap();
        assert!(fs.names().is_empty());
    }

    #[test]
    fn a_transient_failure_is_retried() {
        let mut fs = Fake::with(&["a.log", "a.log.1"]);
        fs.fail.insert(p("a.log.1"), 3);
        shift(&p("a.log"), 2, &mut fs).unwrap();
        assert_eq!(fs.names(), ["a.log.1", "a.log.2"]);
        assert_eq!(fs.slept, Duration::from_millis(10 + 20 + 40));
    }

    #[test]
    fn the_whole_shift_waits_at_most_300_ms() {
        // A step far down a long chain fails: the budget is for the shift, not per rename.
        let mut fs = Fake::with(&["a.log", "a.log.1", "a.log.2", "a.log.3"]);
        fs.fail.insert(p("a.log"), u32::MAX);
        fs.fail.insert(p("a.log.3"), u32::MAX);
        assert!(shift(&p("a.log"), 4, &mut fs).is_err());
        assert!(fs.slept > Duration::ZERO);
        assert!(fs.slept <= Duration::from_millis(300), "{:?}", fs.slept);
        let mut fs = Fake::with(&["a.log"]);
        fs.fail.insert(p("a.log"), u32::MAX);
        assert!(shift(&p("a.log"), 2, &mut fs).is_err());
        assert!(fs.slept <= Duration::from_millis(200), "{:?}", fs.slept);
    }

    #[test]
    fn an_access_denial_is_retried_once_only() {
        let mut fs = Fake::with(&["a.log"]);
        fs.class = Retry::Once;
        fs.fail.insert(p("a.log"), u32::MAX);
        assert!(shift(&p("a.log"), 2, &mut fs).is_err());
        assert_eq!(fs.slept, Duration::from_millis(10));
    }

    #[test]
    fn a_failure_that_is_not_transient_is_not_retried() {
        let mut fs = Fake::with(&["a.log"]);
        fs.class = Retry::No;
        fs.fail.insert(p("a.log"), u32::MAX);
        assert!(shift(&p("a.log"), 2, &mut fs).is_err());
        assert_eq!(fs.slept, Duration::ZERO);
        assert_eq!(fs.names(), ["a.log"]);
    }

    #[test]
    fn a_failure_midway_undoes_the_steps_before_it() {
        // keep 3: the oldest is parked, .2 moves up, then .1 cannot move: all must come back.
        let mut fs = Fake::with(&["a.log", "a.log.1", "a.log.2", "a.log.3"]);
        fs.fail.insert(p("a.log.1"), u32::MAX);
        assert!(shift(&p("a.log"), 3, &mut fs).is_err());
        assert_eq!(fs.names(), ["a.log", "a.log.1", "a.log.2", "a.log.3"]);
    }

    #[test]
    fn a_failure_on_the_last_step_leaves_no_gap() {
        let mut fs = Fake::with(&["a.log", "a.log.1"]);
        fs.fail.insert(p("a.log"), u32::MAX);
        assert!(shift(&p("a.log"), 2, &mut fs).is_err());
        assert_eq!(fs.names(), ["a.log", "a.log.1"]);
    }

    #[test]
    fn a_failed_undo_stops_the_undo_and_says_where_files_are() {
        // keep 3, all present. Forward: .3 -> parked, .2 -> .3, .1 -> .2, then the log cannot
        // move into .1 (it is held). Undo: .2 -> .1 fails, for the same reason. The
        // undo must stop: carrying on with .3 -> .2 would overwrite the old .1 now in .2.
        let mut fs = Fake::with(&["a.log", "a.log.1", "a.log.2", "a.log.3"]);
        fs.fail_to.insert(p("a.log.1"));
        let e = shift(&p("a.log"), 3, &mut fs).unwrap_err();
        let text = e.to_string();
        assert!(text.contains("could not be put back"), "{text}");
        assert!(text.contains("a.log.1 is at a.log.2"), "{text}");
        assert!(text.contains("a.log.2 is at a.log.3"), "{text}");
        assert!(text.contains("a.log.3 is at a.log.rotating"), "{text}");
        // Four files before, four after: none lost, none overwritten.
        assert_eq!(fs.files.len(), 4, "{:?}", fs.names());
        assert!(fs.files.contains(&p("a.log")));
    }

    #[test]
    fn a_stale_parked_file_from_a_crash_is_removed() {
        let mut fs = Fake::with(&["a.log", "a.log.1", "a.log.rotating"]);
        shift(&p("a.log"), 1, &mut fs).unwrap();
        assert_eq!(fs.names(), ["a.log.1"]);
    }

    /// Real directory (so Linux CI runs the rollback against a real file system): fails the
    /// rename of one chosen source.
    struct Faulty(PathBuf);

    impl ShiftOps for Faulty {
        fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()> {
            if from == self.0 {
                return Err(io::Error::other("held"));
            }
            RealOps.rename(from, to)
        }
        fn remove(&mut self, p: &Path) -> io::Result<()> {
            RealOps.remove(p)
        }
        fn exists(&mut self, p: &Path) -> bool {
            RealOps.exists(p)
        }
        fn pause(&mut self, _d: Duration) {}
        fn retry_class(&self, _e: &io::Error) -> Retry {
            Retry::No
        }
    }

    #[test]
    fn a_failed_shift_on_a_real_directory_changes_nothing() {
        let d = tempfile::tempdir().unwrap();
        let log = d.path().join("r.log");
        let state = [("r.log", "0"), ("r.log.1", "1"), ("r.log.2", "2")];
        for (name, text) in state {
            std::fs::write(d.path().join(name), text).unwrap();
        }
        let mut ops = Faulty(numbered(&log, 1));
        assert!(shift(&log, 3, &mut ops).is_err());
        for (name, text) in state {
            assert_eq!(std::fs::read_to_string(d.path().join(name)).unwrap(), text);
        }
        assert!(!d.path().join("r.log.3").exists());
        assert!(!d.path().join("r.log.rotating").exists());
        // And a shift that works moves everything up.
        let mut ops = Faulty(d.path().join("none"));
        shift(&log, 3, &mut ops).unwrap();
        assert_eq!(std::fs::read_to_string(numbered(&log, 3)).unwrap(), "2");
        assert_eq!(std::fs::read_to_string(numbered(&log, 1)).unwrap(), "0");
        assert!(!log.exists());
    }
}
