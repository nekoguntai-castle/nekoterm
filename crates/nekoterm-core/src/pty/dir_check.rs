//! The bounded directory and PATH checks (`is_dir_bounded`, `find_executable_bounded`) and the bookkeeping behind them.
//!
//! `stat` on a path under a dead network mount can wait for minutes, so the check runs on a
//! helper thread and is given up on after a short wait. The helper stays stuck, so the number of
//! stuck helpers has to be bounded, but never in a way that makes later, unrelated paths look
//! wrong. Compiled everywhere so its tests run on every target; the Unix spawn path and the app
//! (start folders of tabs, `--dir`) use it at run time.

use std::path::{Path, PathBuf};
use std::time::Duration;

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
pub enum DirCheck {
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
    pub fn keep(self) -> bool {
        matches!(self, DirCheck::Dir)
    }
}

/// Paths of the checks that are still stuck.
#[derive(Debug)]
pub(crate) struct StuckChecks {
    paths: Vec<PathBuf>,
    /// Whether paths are compared without regard to case (Windows file names are).
    case_insensitive: bool,
}

impl Default for StuckChecks {
    fn default() -> Self {
        Self::with_case_insensitive(cfg!(windows))
    }
}

impl StuckChecks {
    pub(crate) fn with_case_insensitive(case_insensitive: bool) -> Self {
        StuckChecks {
            paths: Vec::new(),
            case_insensitive,
        }
    }

    /// The form a path is compared in.
    fn key(&self, p: &Path) -> PathBuf {
        if self.case_insensitive {
            PathBuf::from(p.to_string_lossy().to_lowercase())
        } else {
            p.to_path_buf()
        }
    }

    pub(crate) fn admit(&self, path: &Path) -> Admission {
        // A dead mount hangs everything below its mount point, so a stuck check at a path or above
        // it means this one would hang as well. (Paths above a stuck one are fine: `stat` of a
        // parent does not touch the mount.)
        let path = self.key(path);
        if self.paths.iter().any(|stuck| path.starts_with(stuck)) {
            return Admission::Covered;
        }
        if self.is_full() {
            return Admission::Full;
        }
        Admission::Check
    }

    /// No more checks are started, except for a path that is surely local.
    pub(crate) fn is_full(&self) -> bool {
        self.paths.len() >= MAX_STUCK_CHECKS
    }

    pub(crate) fn add(&mut self, path: PathBuf) {
        let key = self.key(&path);
        self.paths.push(key);
    }

    /// One stuck check at `path` ended.
    pub(crate) fn remove(&mut self, path: &Path) {
        let key = self.key(path);
        if let Some(i) = self.paths.iter().position(|p| *p == key) {
            self.paths.swap_remove(i);
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.paths.len()
    }
}

/// The checks abandoned on a hung mount that are still stuck, by path (see `dir_check`).
fn stuck_checks() -> &'static std::sync::Mutex<StuckChecks> {
    static STUCK: std::sync::OnceLock<std::sync::Mutex<StuckChecks>> = std::sync::OnceLock::new();
    STUCK.get_or_init(|| std::sync::Mutex::new(StuckChecks::default()))
}

/// A start folder that was asked for and not used: where the shell started instead, and why.
/// One value per spawn; the spawn carries it out ([`Session::cwd_fallback`]) and the app shows it
/// once, as a notice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CwdFallback {
    /// The folder that was asked for.
    pub folder: PathBuf,
    /// What the check of it said (never `Dir`).
    pub reason: DirCheck,
    /// The folder the shell starts in instead (`None`: the one this process was started from).
    pub used: Option<PathBuf>,
}

impl CwdFallback {
    /// The sentence for the user. Pure.
    pub fn notice_text(&self) -> String {
        let folder = self.folder.display();
        let instead = match &self.used {
            Some(u) => format!("The shell started in {} instead.", u.display()),
            None => "The shell started in the default folder instead.".to_string(),
        };
        let why = match self.reason {
            DirCheck::Hung => format!("The start folder {folder} did not answer in time."),
            DirCheck::NotDir => format!("The start folder {folder} is missing or not a folder."),
            DirCheck::Unknown | DirCheck::Dir => {
                format!("The start folder {folder} could not be checked.")
            }
        };
        format!("{why} {instead}")
    }
}

/// The folders a shell may start in, in order (the one asked for, then `home`), and the asked-for
/// one when it was dropped. `first_only` stops at the first that passes `check` (the others are
/// not asked). Pure.
pub(crate) fn choose_cwds(
    requested: Option<PathBuf>,
    home: Option<PathBuf>,
    first_only: bool,
    mut check: impl FnMut(&Path) -> DirCheck,
) -> (Vec<PathBuf>, Option<CwdFallback>) {
    let mut kept = Vec::new();
    let mut dropped: Option<(PathBuf, DirCheck)> = None;
    for (i, dir) in requested.iter().chain(home.iter()).enumerate() {
        if first_only && !kept.is_empty() {
            break;
        }
        let answer = check(dir);
        if answer.keep() {
            kept.push(dir.clone());
        } else if i == 0 && requested.is_some() {
            dropped = Some((dir.clone(), answer));
        }
    }
    let fallback = dropped.map(|(folder, reason)| CwdFallback {
        folder,
        reason,
        used: kept.first().cloned(),
    });
    (kept, fallback)
}

/// Whether the list of stuck checks is full right now.
pub fn stuck_checks_full() -> bool {
    stuck_checks()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .is_full()
}
/// Is `dir` a directory? This runs on the thread that opens the tab (the UI thread), and `stat`
/// on a path under a dead network mount can wait for minutes, so it is asked on a helper thread
/// and given up on after `wait`: the answer is then `Hung` and the next candidate (the home
/// directory) is used. Stuck helpers are counted per path: a path at or below one that hung is
/// not asked again (`Hung`), any other path is still checked, and only when many helpers are
/// stuck at once is a check skipped (`Unknown`). Only `Dir` keeps the folder: an unchecked one is
/// not passed on, because the child's `chdir` on a dead mount would block the tab being opened.
/// (Canonicalising the path first would be a blocking `stat` itself, so it is not done.)
pub fn is_dir_bounded(dir: &Path, wait: Duration) -> DirCheck {
    let path = dir.to_path_buf();
    answer_within(dir, wait, move || path.is_dir())
}

/// `probe`'s answer for `key`, or what could be said without it.
pub fn answer_within(
    key: &Path,
    wait: Duration,
    probe: impl FnOnce() -> bool + Send + 'static,
) -> DirCheck {
    answer_within_in(
        stuck_checks(),
        key,
        wait,
        (is_clearly_local, LOCAL_WAIT),
        probe,
    )
}

/// How long a path that is surely on a local disk may take to answer. Longer than the wait for a path
/// that may be on a share (a slow disk after boot or sleep is not a dead mount), but still bounded:
/// a dying disk, a stalled USB or VHD device, or a link under a fixed drive that leads to a share must
/// not freeze the thread that opens the tab.
pub(crate) const LOCAL_WAIT: Duration = Duration::from_secs(5);

/// Whether `path` is surely on a local disk, so that asking about it cannot hang. Windows: a
/// drive-letter path on a fixed drive. Elsewhere nothing is known without reading the mount table.
fn is_clearly_local(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
        // DRIVE_FIXED
        const DRIVE_FIXED: u32 = 3;
        let units: Vec<u16> = path.as_os_str().encode_wide().take(3).collect();
        let [d, 0x3A, sep] = units[..] else {
            return false;
        };
        if !(char::from_u32(u32::from(d)).is_some_and(|c| c.is_ascii_alphabetic())
            && (sep == 0x5C || sep == 0x2F))
        {
            return false;
        }
        let root = [d, 0x3A, 0x5C, 0];
        // SAFETY: `root` is a NUL-terminated UTF-16 string that lives for the call.
        unsafe { GetDriveTypeW(root.as_ptr()) == DRIVE_FIXED }
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

/// [`answer_within`] against a given registry of stuck checks, and with `is_local` telling which
/// paths are known not to be on a network share.
pub(crate) fn answer_within_in(
    stuck: &'static std::sync::Mutex<StuckChecks>,
    key: &Path,
    wait: Duration,
    (is_local, local_wait): (fn(&Path) -> bool, Duration),
    probe: impl FnOnce() -> bool + Send + 'static,
) -> DirCheck {
    let lock_stuck = || {
        stuck
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    };
    match lock_stuck().admit(key) {
        Admission::Covered => return DirCheck::Hung,
        Admission::Full => return DirCheck::Unknown,
        Admission::Check => {}
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("dir-check".into())
        .spawn(move || {
            let _ = tx.send(probe());
        });
    if spawned.is_err() {
        return DirCheck::Unknown;
    }
    // A path that is surely local is most likely not on a dead mount: a slow answer there (the first
    // access after boot or sleep while a scanner reads the disk) is a slow disk, so it gets the
    // longer local_wait. It is otherwise treated like any other path: still bounded (a dying disk
    // or a stalled device must not freeze the caller), marked stuck while its probe is blocked and
    // cleared when the probe returns, and counted in the same limit of blocked helpers.
    let bound = if is_local(key) {
        local_wait.max(wait)
    } else {
        wait
    };
    match rx.recv_timeout(bound) {
        Ok(true) => DirCheck::Dir,
        Ok(false) => DirCheck::NotDir,
        // The helper ended without an answer (it panicked): nothing is stuck, nothing is known.
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => DirCheck::Unknown,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            // Still stuck: remember the path until the helper ends (the sender drops with it).
            let key = key.to_path_buf();
            lock_stuck().add(key.clone());
            let k2 = key.clone();
            let waiter = std::thread::Builder::new()
                .name("dir-check-wait".into())
                .spawn(move || {
                    // Disconnected = the helper finished (a value or not); nothing more to wait on.
                    let _ = rx.recv();
                    stuck
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(&k2);
                });
            if waiter.is_err() {
                lock_stuck().remove(&key);
            }
            DirCheck::Hung
        }
    }
}

/// The first of `dirs` that holds an executable `exec`, asking `is_exec` about each candidate for
/// at most `wait`. `access` on a PATH entry under a dead network mount can wait for minutes, and
/// this runs on the thread that opens the tab, so each directory is asked through
/// [`answer_within`] (keyed by the directory): one that hangs is skipped, and later candidates
/// under the same mount are not asked again.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn find_executable_bounded(
    exec: &str,
    dirs: impl IntoIterator<Item = PathBuf>,
    wait: Duration,
    is_exec: impl Fn(&Path) -> bool + Send + Sync + 'static,
) -> Option<PathBuf> {
    let is_exec = std::sync::Arc::new(is_exec);
    for dir in dirs {
        let cand = dir.join(exec);
        let (ask, probe_path) = (is_exec.clone(), cand.clone());
        if answer_within(&dir, wait, move || ask(&probe_path)).keep() {
            return Some(cand);
        }
    }
    None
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
        use std::time::Instant;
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

    fn check_with(dirs: &'static [(&'static str, DirCheck)]) -> impl FnMut(&Path) -> DirCheck {
        move |p| {
            dirs.iter()
                .find(|(d, _)| Path::new(d) == p)
                .map_or(DirCheck::NotDir, |(_, a)| *a)
        }
    }

    #[test]
    fn a_dropped_start_folder_is_reported_with_where_the_shell_went() {
        let dirs = &[("/gone", DirCheck::Hung), ("/home/me", DirCheck::Dir)];
        let (kept, fb) = choose_cwds(
            Some("/gone".into()),
            Some("/home/me".into()),
            false,
            check_with(dirs),
        );
        assert_eq!(kept, vec![PathBuf::from("/home/me")]);
        let fb = fb.expect("reported");
        assert_eq!(
            (fb.folder, fb.reason, fb.used),
            (
                PathBuf::from("/gone"),
                DirCheck::Hung,
                Some(PathBuf::from("/home/me"))
            )
        );
    }

    #[test]
    fn nothing_is_reported_when_the_folder_is_used_or_none_was_asked() {
        let dirs = &[("/work", DirCheck::Dir), ("/home/me", DirCheck::Dir)];
        let (kept, fb) = choose_cwds(
            Some("/work".into()),
            Some("/home/me".into()),
            false,
            check_with(dirs),
        );
        assert_eq!(kept.len(), 2);
        assert!(fb.is_none());
        // `first_only` does not even ask about home when the folder asked for passes.
        let (kept, fb) = choose_cwds(
            Some("/work".into()),
            Some("/home/me".into()),
            true,
            check_with(dirs),
        );
        assert_eq!(kept, vec![PathBuf::from("/work")]);
        assert!(fb.is_none());
        // No folder asked for: home is used and nothing is dropped, even if home is not a folder.
        let (kept, fb) = choose_cwds(None, Some("/nope".into()), false, check_with(dirs));
        assert!(kept.is_empty() && fb.is_none());
    }

    #[test]
    fn the_notice_text_tells_each_reason_apart() {
        let mk = |reason, used| CwdFallback {
            folder: PathBuf::from("/f"),
            reason,
            used,
        };
        assert!(
            mk(DirCheck::Hung, None)
                .notice_text()
                .contains("did not answer in time")
        );
        assert!(
            mk(DirCheck::NotDir, None)
                .notice_text()
                .contains("missing or not a folder")
        );
        assert!(
            mk(DirCheck::Unknown, None)
                .notice_text()
                .contains("could not be checked")
        );
        let t = mk(DirCheck::NotDir, Some(PathBuf::from("/h"))).notice_text();
        assert!(t.ends_with("The shell started in /h instead."), "{t}");
    }

    #[test]
    fn the_stuck_list_knows_when_it_is_full() {
        let names: Vec<String> = (0..MAX_STUCK_CHECKS).map(|i| format!("/m{i}/x")).collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let mut s = stuck(&refs);
        assert!(s.is_full());
        s.remove(Path::new("/m0/x"));
        assert!(!s.is_full());
    }
    #[test]
    fn stuck_paths_are_compared_without_case_when_the_file_system_is_not_case_sensitive() {
        let mut s = StuckChecks::with_case_insensitive(true);
        s.add(PathBuf::from("/Mnt/Dead"));
        assert_eq!(s.admit(Path::new("/mnt/dead/x")), Admission::Covered);
        s.remove(Path::new("/MNT/DEAD"));
        assert_eq!(s.len(), 0);
        let mut exact = StuckChecks::with_case_insensitive(false);
        exact.add(PathBuf::from("/Mnt/Dead"));
        assert_eq!(exact.admit(Path::new("/mnt/dead/x")), Admission::Check);
    }

    #[test]
    fn a_local_path_is_not_asked_either_when_many_helpers_are_stuck() {
        let registry: &'static std::sync::Mutex<StuckChecks> =
            Box::leak(Box::new(std::sync::Mutex::new(StuckChecks::default())));
        for i in 0..MAX_STUCK_CHECKS {
            registry
                .lock()
                .unwrap()
                .add(PathBuf::from(format!("/full-m{i}/x")));
        }
        let wait = Duration::from_millis(100);
        let local: fn(&Path) -> bool = |p| p.starts_with("/local");
        // The limit counts blocked helpers of local paths too: no new one is started, and an
        // unchecked folder is not kept.
        for p in ["/local/a", "/share/a"] {
            assert_eq!(
                answer_within_in(registry, Path::new(p), wait, (local, LOCAL_WAIT), || true),
                DirCheck::Unknown,
                "{p}"
            );
        }
    }
    #[test]
    fn a_local_path_is_given_longer_bounded_and_marked_only_while_its_probe_is_blocked() {
        use std::time::Instant;
        let registry: &'static std::sync::Mutex<StuckChecks> =
            Box::leak(Box::new(std::sync::Mutex::new(StuckChecks::default())));
        let wait = Duration::from_millis(100);
        let local: fn(&Path) -> bool = |p| p.starts_with("/local");
        let slow = |ms| {
            move || {
                std::thread::sleep(Duration::from_millis(ms));
                true
            }
        };
        // Six times the wait on a local path: a slow disk, still an answer.
        let bound = Duration::from_millis(1500);
        assert_eq!(
            answer_within_in(
                registry,
                Path::new("/local/a"),
                wait,
                (local, bound),
                slow(600)
            ),
            DirCheck::Dir
        );
        assert_eq!(
            registry.lock().unwrap().len(),
            0,
            "an answered check leaves no mark"
        );
        // A disk that does not answer within the local bound must not freeze the caller: it gets
        // "did not answer in time" after the bound, not after the probe.
        let short = Duration::from_millis(300);
        let t = Instant::now();
        let r = answer_within_in(
            registry,
            Path::new("/local/b"),
            wait,
            (local, short),
            slow(1500),
        );
        assert_eq!(r, DirCheck::Hung);
        assert!(
            t.elapsed() < Duration::from_millis(1200),
            "{:?}",
            t.elapsed()
        );
        // While that probe is still blocked its folder is marked, so a lookup under it answers at
        // once instead of waiting the bound again and leaking another blocked helper.
        let t = Instant::now();
        assert_eq!(
            answer_within_in(
                registry,
                Path::new("/local/b/c"),
                wait,
                (local, short),
                || true
            ),
            DirCheck::Hung
        );
        assert!(
            t.elapsed() < Duration::from_millis(100),
            "{:?}",
            t.elapsed()
        );
        // A slow disk recovers: when the probe returns the mark goes and the folder is asked again.
        let mut cleared = false;
        for _ in 0..100 {
            if registry.lock().unwrap().len() == 0 {
                cleared = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(cleared, "the mark outlived its probe");
        assert_eq!(
            answer_within_in(
                registry,
                Path::new("/local/b/c"),
                wait,
                (local, bound),
                || true
            ),
            DirCheck::Dir
        );
        // A path that may be on a share keeps the short bound and is marked as well.
        assert_eq!(
            answer_within_in(
                registry,
                Path::new("/share/a"),
                wait,
                (local, bound),
                slow(600)
            ),
            DirCheck::Hung
        );
    }
}
