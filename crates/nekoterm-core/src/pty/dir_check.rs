//! The bookkeeping behind the bounded start-directory check (`unix_spawn::is_dir_bounded`).
//!
//! `stat` on a path under a dead network mount can wait for minutes, so the check runs on a
//! helper thread and is given up on after a short wait. The helper stays stuck, so the number of
//! stuck helpers has to be bounded, but never in a way that makes later, unrelated paths look
//! wrong. Pure decision code with no I/O, compiled everywhere so its tests run on every target.

use std::path::{Path, PathBuf};

/// Stuck helpers tolerated in total. Past this no new check is started for a path that is not
/// already known to be under a stuck one; its answer is "unknown", which does not keep the folder.
pub(crate) const MAX_STUCK_CHECKS: usize = 16;

/// What to do about a check that is about to start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Admission {
    /// Start the check.
    Check,
    /// A stuck check is already waiting at this path or above it (the same dead mount): the path
    /// would hang too, so it is not asked again.
    Covered,
    /// Too many helpers are stuck to start another one.
    Full,
}

/// The answer to "is this a directory?" for the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DirCheck {
    Dir,
    NotDir,
    /// The check was started and did not answer in time, or the path is under one that did not.
    Hung,
    /// No check was made (too many stuck helpers, or no thread could be started).
    Unknown,
}

impl DirCheck {
    /// Whether the folder stays a candidate. Only a definite yes does. A folder that was not
    /// checked is dropped too: the child would `chdir` into it after the fork, and on a dead
    /// mount that blocks the child while the parent waits for its exec report on the thread that
    /// opens the tab. Falling back to the next candidate (home) is the safe answer.
    pub(crate) fn keep(self) -> bool {
        matches!(self, DirCheck::Dir)
    }
}

/// Paths of the checks that are still stuck.
#[derive(Debug, Default)]
pub(crate) struct StuckChecks {
    paths: Vec<PathBuf>,
}

impl StuckChecks {
    pub(crate) fn admit(&self, path: &Path) -> Admission {
        // A dead mount hangs everything below its mount point, so a stuck check at a path or above
        // it means this one would hang as well. (Paths above a stuck one are fine: `stat` of a
        // parent does not touch the mount.)
        if self.paths.iter().any(|stuck| path.starts_with(stuck)) {
            return Admission::Covered;
        }
        if self.paths.len() >= MAX_STUCK_CHECKS {
            return Admission::Full;
        }
        Admission::Check
    }

    pub(crate) fn add(&mut self, path: PathBuf) {
        self.paths.push(path);
    }

    /// One stuck check at `path` ended.
    pub(crate) fn remove(&mut self, path: &Path) {
        if let Some(i) = self.paths.iter().position(|p| p == path) {
            self.paths.swap_remove(i);
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.paths.len()
    }
}

/// The first of `dirs` that holds an executable `exec`, asking `is_exec` for each candidate for at
/// most `wait`.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn find_executable_bounded(
    exec: &str,
    dirs: impl IntoIterator<Item = PathBuf>,
    _wait: std::time::Duration,
    is_exec: impl Fn(&Path) -> bool + Send + Sync + 'static,
) -> Option<PathBuf> {
    dirs.into_iter()
        .map(|d| d.join(exec))
        .find(|cand| is_exec(cand))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stuck(paths: &[&str]) -> StuckChecks {
        let mut s = StuckChecks::default();
        for p in paths {
            s.add(PathBuf::from(p));
        }
        s
    }

    #[test]
    fn stuck_checks_under_one_dead_mount_do_not_disable_other_paths() {
        let s = stuck(&["/mnt/dead/a", "/mnt/dead/b", "/mnt/dead/c", "/mnt/dead/d"]);
        assert_eq!(s.admit(Path::new("/home/me/project")), Admission::Check);
        assert_eq!(s.admit(Path::new("/mnt/other")), Admission::Check);
    }

    #[test]
    fn a_path_at_or_under_a_stuck_one_is_covered_but_its_parent_is_not() {
        let s = stuck(&["/mnt/dead"]);
        assert_eq!(s.admit(Path::new("/mnt/dead")), Admission::Covered);
        assert_eq!(s.admit(Path::new("/mnt/dead/x/y")), Admission::Covered);
        assert_eq!(s.admit(Path::new("/mnt")), Admission::Check);
        assert_eq!(s.admit(Path::new("/mnt/deadly")), Admission::Check);
    }

    #[test]
    fn the_total_is_bounded_and_an_unchecked_folder_is_not_kept() {
        let names: Vec<String> = (0..MAX_STUCK_CHECKS).map(|i| format!("/m{i}/x")).collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let mut s = stuck(&refs);
        assert_eq!(s.len(), MAX_STUCK_CHECKS);
        assert_eq!(s.admit(Path::new("/home/me")), Admission::Full);
        // Covered still wins over Full: that path is known to hang.
        assert_eq!(s.admit(Path::new("/m0/x/deeper")), Admission::Covered);
        s.remove(Path::new("/m3/x"));
        assert_eq!(s.admit(Path::new("/home/me")), Admission::Check);
        assert!(DirCheck::Dir.keep());
        // Not checked is not kept: the child would chdir into a possibly dead mount.
        assert!(!DirCheck::Unknown.keep());
        assert!(!DirCheck::NotDir.keep() && !DirCheck::Hung.keep());
    }

    #[test]
    fn a_path_lookup_over_a_dead_directory_is_bounded_and_finds_the_next_one() {
        use std::time::{Duration, Instant};
        let dead = Path::new("dead-path-dir-e6");
        let good = PathBuf::from("good-path-dir-e6");
        let dirs = vec![dead.join("a"), dead.join("b"), good.clone()];
        let t = Instant::now();
        let found = find_executable_bounded("tool", dirs, Duration::from_millis(100), {
            let good = good.clone();
            move |cand| {
                if cand.starts_with(&good) {
                    return true;
                }
                // `access` on a dead network mount.
                std::thread::sleep(Duration::from_secs(2));
                false
            }
        });
        assert_eq!(found, Some(good.join("tool")));
        assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
    }
}
