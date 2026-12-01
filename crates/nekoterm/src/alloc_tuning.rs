//! Allocator tuning, one seam per OS.
//!
//! Why: with 5,000 bookmarks, typing a search made the resident set grow by about 20 MB and it
//! never came back (`scripts/perf-sidebar.sh`). It was not a leak: the sidebar rebuilds its row
//! list on a background worker and the UI thread frees it, and glibc keeps a separate arena per
//! thread (up to 8 per core, and gpui starts a pool of worker threads), so every worker that
//! happened to build a result kept its own high-water mark. Limiting glibc to two arenas cuts
//! single-mutex contention across UI, parser, and SSH runtime threads while still bounding arena
//! RSS tightly.
//!
//! Fixing `M_MMAP_THRESHOLD` to 512 KiB and `M_TRIM_THRESHOLD` to 128 KiB disables glibc's
//! dynamic 32 MiB threshold expansion: 512 KiB sits above the 256 KiB PTY/forward I/O arenas so
//! steady-state terminal traffic avoids `mmap`/`munmap` churn, while large transient buffers
//! (Argon2id's 64 MiB KDF memory, 4K images, large import/export payloads) are `mmap`ped and
//! immediately `munmap`ped back to the OS on free.
//!
//! `tune()` is called first thing in `main`, before any thread exists. `trim()` can be called
//! after large transient allocations complete off-thread.

#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn tune() {
    /// Number of malloc arenas glibc may create.
    const ARENAS: i32 = 2;
    /// Fixed mmap threshold (512 KiB): above the 256 KiB PTY/forward I/O arenas to avoid
    /// `mmap`/`munmap` TLB shootdowns during terminal bursts, while disabling glibc's dynamic
    /// 32 MiB threshold expansion so Argon2id (64 MiB), 4K images, and large imports unmap at once.
    const MMAP_THRESHOLD: i32 = 512 * 1024;
    /// Fixed trim threshold (128 KiB).
    const TRIM_THRESHOLD: i32 = 128 * 1024;
    // SAFETY: `mallopt` only sets allocator parameters; it is called before other threads start.
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, ARENAS);
        libc::mallopt(libc::M_MMAP_THRESHOLD, MMAP_THRESHOLD);
        libc::mallopt(libc::M_TRIM_THRESHOLD, TRIM_THRESHOLD);
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub fn tune() {}

/// Ask the allocator to return freed heap pages at the top of arenas back to the OS.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn trim() {
    // SAFETY: `malloc_trim(0)` is safe to call from any thread at any time.
    unsafe {
        libc::malloc_trim(0);
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub fn trim() {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trim_does_not_panic() {
        // Note: `mallopt` in `tune()` is MT-Unsafe and must only run in `main` before threads
        // start, so only `trim()` (`malloc_trim(0)`, MT-Safe) is called in multi-threaded tests.
        trim();
    }
}
