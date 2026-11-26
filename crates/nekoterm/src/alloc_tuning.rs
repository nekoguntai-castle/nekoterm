//! Allocator tuning, one seam per OS.
//!
//! Why: with 5,000 bookmarks, typing a search made the resident set grow by about 20 MB and it
//! never came back (`scripts/perf-sidebar.sh`). It was not a leak: the sidebar rebuilds its row
//! list on a background worker and the UI thread frees it, and glibc keeps a separate arena per
//! thread (up to 8 per core, and gpui starts a pool of worker threads), so every worker that
//! happened to build a result kept its own high-water mark. Limiting glibc to one arena removed
//! the growth entirely (+2 MB instead of +20 MB, flat over repeated searches) and did not change
//! the terminal numbers from `scripts/selftest.sh` (see the README).
//!
//! Called first thing in `main`, before any thread exists.

#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn tune() {
    /// Number of malloc arenas glibc may create.
    const ARENAS: i32 = 1;
    // SAFETY: `mallopt` only sets an allocator parameter; it is called before other threads start.
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, ARENAS);
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub fn tune() {}
