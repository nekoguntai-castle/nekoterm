//! The file shift behind log rotation: `name` becomes `name.1`, `name.1` becomes `name.2`, and so
//! on, `keep` files at most. It is all-or-nothing: if any step fails (after brief retries on
//! sharing errors) the steps already done are undone, so a failed rotation never leaves a gap
//! such as a missing `name.1`, and never loses the oldest file.
//!
//! The file system is reached through [`ShiftOps`], so the retry and rollback logic is tested
//! with an in-memory fake on every OS. The one OS-specific piece is
//! [`is_transient_sharing_error`].

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Pauses between attempts at one rename that failed with a transient sharing error: at most
/// six attempts and 270 ms of waiting per rename.
const RETRY_PAUSES_MS: [u64; 5] = [10, 20, 40, 80, 120];

/// The operations a shift needs. [`RealOps`] is the file system; tests supply a fake.
pub(super) trait ShiftOps {
    fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()>;
    fn remove(&mut self, p: &Path) -> io::Result<()>;
    fn exists(&mut self, p: &Path) -> bool;
    fn pause(&mut self, d: Duration);
    /// Is this error probably another program holding the file open, and gone soon?
    fn is_transient(&self, e: &io::Error) -> bool;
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
    fn is_transient(&self, e: &io::Error) -> bool {
        is_transient_sharing_error(e)
    }
}

/// Windows: a sharing violation (32), a lock violation (33) or access denied (5), which is what a
/// program holding the file open without delete sharing causes.
#[cfg(windows)]
fn is_transient_sharing_error(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(5 | 32 | 33)) || e.kind() == io::ErrorKind::PermissionDenied
}

/// Elsewhere an open file can be renamed, so a failure is not a sharing problem that passes.
#[cfg(not(windows))]
fn is_transient_sharing_error(_e: &io::Error) -> bool {
    false
}

/// `path` with `.n` appended: `name.log` -> `name.log.1`.
pub(super) fn numbered(path: &Path, n: usize) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(format!(".{n}"));
    PathBuf::from(s)
}

fn parked(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".rotating");
    PathBuf::from(s)
}

fn retry<T>(
    ops: &mut dyn ShiftOps,
    mut f: impl FnMut(&mut dyn ShiftOps) -> io::Result<T>,
) -> io::Result<T> {
    let mut pauses = RETRY_PAUSES_MS.iter();
    loop {
        match f(ops) {
            Err(e) if ops.is_transient(&e) => match pauses.next() {
                Some(ms) => ops.pause(Duration::from_millis(*ms)),
                None => return Err(e),
            },
            r => return r,
        }
    }
}

/// Shift `path` -> `path.1` -> ... -> `path.keep`, dropping what was in `path.keep`. `path` is
/// closed by the caller. On error nothing has changed.
pub(super) fn shift(path: &Path, keep: usize, ops: &mut dyn ShiftOps) -> io::Result<()> {
    if keep == 0 {
        return retry(ops, |o| o.remove(path));
    }
    let mut done: Vec<(PathBuf, PathBuf)> = Vec::new();
    match shift_steps(path, keep, ops, &mut done) {
        Ok(()) => {
            // The oldest file, parked until now so that a failure could bring it back.
            let _ = ops.remove(&parked(path));
            Ok(())
        }
        Err(e) => {
            let mut stuck = 0;
            for (from, to) in done.iter().rev() {
                if retry(ops, |o| o.rename(to, from)).is_err() {
                    stuck += 1;
                }
            }
            if stuck > 0 {
                Err(io::Error::new(
                    e.kind(),
                    format!("{e}; {stuck} rotated file(s) could not be put back"),
                ))
            } else {
                Err(e)
            }
        }
    }
}

fn shift_steps(
    path: &Path,
    keep: usize,
    ops: &mut dyn ShiftOps,
    done: &mut Vec<(PathBuf, PathBuf)>,
) -> io::Result<()> {
    let mut step = |ops: &mut dyn ShiftOps, from: PathBuf, to: PathBuf| -> io::Result<()> {
        retry(ops, |o| o.rename(&from, &to))?;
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
    /// (`u32::MAX`: always). Failures are `Other`-kind errors; `transient_msg` marks them transient.
    #[derive(Default)]
    struct Fake {
        files: BTreeSet<PathBuf>,
        fail: HashMap<PathBuf, u32>,
        transient: bool,
        slept: Duration,
        renames: usize,
    }

    impl Fake {
        fn with(names: &[&str]) -> Fake {
            Fake {
                files: names.iter().map(PathBuf::from).collect(),
                transient: true,
                ..Fake::default()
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
            self.renames += 1;
            if let Some(n) = self.fail.get_mut(from)
                && *n > 0
            {
                if *n != u32::MAX {
                    *n -= 1;
                }
                return Err(io::Error::other("held"));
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
        fn is_transient(&self, _e: &io::Error) -> bool {
            self.transient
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
    fn retrying_is_bounded_under_half_a_second() {
        let mut fs = Fake::with(&["a.log"]);
        fs.fail.insert(p("a.log"), u32::MAX);
        assert!(shift(&p("a.log"), 2, &mut fs).is_err());
        assert!(fs.slept < Duration::from_millis(500), "{:?}", fs.slept);
        assert!(fs.slept > Duration::ZERO);
    }

    #[test]
    fn a_failure_that_is_not_transient_is_not_retried() {
        let mut fs = Fake::with(&["a.log"]);
        fs.transient = false;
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
    fn a_rollback_that_fails_is_reported() {
        let mut fs = Fake::with(&["a.log", "a.log.1"]);
        fs.fail.insert(p("a.log"), u32::MAX);
        // Moving .1 up works, but putting it back does not.
        fs.fail.insert(p("a.log.2"), u32::MAX);
        let e = shift(&p("a.log"), 2, &mut fs).unwrap_err();
        assert!(e.to_string().contains("could not be put back"), "{e}");
    }
}
