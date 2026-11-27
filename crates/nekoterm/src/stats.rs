//! Process-wide counters used by the self-test (and cheap enough to keep always on).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

static START: OnceLock<Instant> = OnceLock::new();
static FIRST_PAINT_NS: AtomicU64 = AtomicU64::new(0);
#[cfg(windows)]
static UI_TID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static FRAMES: AtomicU64 = AtomicU64::new(0);
static LAST_PAINT_NS: AtomicU64 = AtomicU64::new(0);

/// `NEKOTERM_PERF=1` prints `PERF <label> <ms since start>` lines to stderr (the performance run
/// reads them). Off by default; one cached environment lookup otherwise.
pub fn trace(label: &str) {
    if enabled() {
        eprintln!("PERF {label} {:.2}", now_ns() as f64 / 1e6);
    }
}

/// Is `NEKOTERM_PERF` set (so that building a label is worth it)?
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("NEKOTERM_PERF").is_some())
}

/// Call first thing in `main`.
pub fn mark_process_start() {
    let _ = START.set(Instant::now());
    #[cfg(windows)]
    {
        // SAFETY: GetCurrentThreadId has no preconditions.
        UI_TID.store(
            unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() },
            Ordering::Relaxed,
        );
    }
}

/// Nanoseconds since `mark_process_start` (0 before it).
pub fn now_ns() -> u64 {
    START.get().map_or(0, |s| s.elapsed().as_nanos() as u64)
}

/// When the most recent grid paint started, in `now_ns` time.
pub fn last_paint_ns() -> u64 {
    LAST_PAINT_NS.load(Ordering::Relaxed)
}

/// Called at the start of every grid paint.
pub fn note_paint() {
    LAST_PAINT_NS.store(now_ns(), Ordering::Relaxed);
    if FRAMES.fetch_add(1, Ordering::Relaxed) == 0
        && let Some(s) = START.get()
    {
        trace("first-terminal-frame");
        FIRST_PAINT_NS.store(s.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }
}

pub fn frames() -> u64 {
    FRAMES.load(Ordering::Relaxed)
}

/// Milliseconds from `mark_process_start` to the first painted grid (0 if none yet).
pub fn first_paint_ms() -> f64 {
    FIRST_PAINT_NS.load(Ordering::Relaxed) as f64 / 1e6
}

/// Process CPU time (user + system) in seconds.
#[cfg(windows)]
pub fn cpu_seconds() -> f64 {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut create, mut exit, mut kernel, mut user) = (zero, zero, zero, zero);
    // SAFETY: GetCurrentProcess returns a pseudo handle; the four out pointers are valid FILETIMEs.
    let ok = unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut create,
            &mut exit,
            &mut kernel,
            &mut user,
        )
    };
    if ok == 0 {
        return 0.0;
    }
    // FILETIME counts 100 ns units.
    let secs = |t: FILETIME| {
        ((u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime)) as f64 / 1e7
    };
    secs(kernel) + secs(user)
}

/// Process CPU time (user + system) in seconds.
#[cfg(unix)]
pub fn cpu_seconds() -> f64 {
    let mut ru = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: getrusage fills the provided struct; we only read it on success.
    let r = unsafe { libc::getrusage(libc::RUSAGE_SELF, ru.as_mut_ptr()) };
    if r != 0 {
        return 0.0;
    }
    // SAFETY: initialised by the successful call above.
    let ru = unsafe { ru.assume_init() };
    let tv = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
    tv(ru.ru_utime) + tv(ru.ru_stime)
}

/// Memory of this process in KiB. `field` uses the /proc names: `"VmRSS:"` is the current
/// resident set, `"VmHWM:"` its peak. 0 if unavailable.
#[cfg(unix)]
pub fn proc_status_kib(field: &str) -> u64 {
    // Linux reads /proc/self/status; elsewhere on Unix the file is missing and this is 0.
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with(field))
                .and_then(|l| l.split_whitespace().nth(1).and_then(|v| v.parse().ok()))
        })
        .unwrap_or(0)
}

/// See the Unix variant: `"VmHWM:"` is `PeakWorkingSetSize`, anything else `WorkingSetSize`.
#[cfg(windows)]
pub fn proc_status_kib(field: &str) -> u64 {
    use windows_sys::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: PROCESS_MEMORY_COUNTERS is plain integers, so all-zero is valid.
    let mut c: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
    c.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    // SAFETY: GetCurrentProcess returns a pseudo handle that needs no closing; `c` is a valid out
    // buffer and `cb` is its size.
    let ok = unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    if ok == 0 {
        return 0;
    }
    let bytes = if field == "VmHWM:" {
        c.PeakWorkingSetSize
    } else {
        c.WorkingSetSize
    };
    (bytes / 1024) as u64
}

/// CPU time (user + system, seconds) per thread of this process, keyed by thread id,
/// with the thread's name. Linux (reads /proc/self/task) and Windows (thread snapshot); empty elsewhere.
/// Linux accounts in clock ticks (10 ms), so only totals of a second or more are meaningful there.
#[cfg(not(any(unix, windows)))]
pub fn thread_cpu() -> Vec<(u32, String, f64)> {
    Vec::new()
}

/// See the first variant: every thread of this process through a Toolhelp snapshot,
/// `GetThreadTimes` for the time and `GetThreadDescription` for the name (Rust sets it from the
/// thread builder's name). A thread that cannot be opened (it exited meanwhile) is skipped.
#[cfg(windows)]
pub fn thread_cpu() -> Vec<(u32, String, f64)> {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, INVALID_HANDLE_VALUE, LocalFree};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcessId, GetThreadDescription, GetThreadTimes, OpenThread,
        THREAD_QUERY_LIMITED_INFORMATION,
    };
    let mut out = Vec::new();
    // SAFETY: plain call; the result is checked and closed below.
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snap == INVALID_HANDLE_VALUE {
        return out;
    }
    // SAFETY: GetCurrentProcessId has no preconditions.
    let pid = unsafe { GetCurrentProcessId() };
    // SAFETY: THREADENTRY32 is plain integers; dwSize must be set before the first call.
    let mut e: THREADENTRY32 = unsafe { std::mem::zeroed() };
    e.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
    // SAFETY: `snap` is a valid snapshot handle and `e` a valid entry with dwSize set.
    let mut more = unsafe { Thread32First(snap, &mut e) } != 0;
    while more {
        if e.th32OwnerProcessID == pid {
            // SAFETY: plain call; a null handle is checked.
            let h = unsafe { OpenThread(THREAD_QUERY_LIMITED_INFORMATION, 0, e.th32ThreadID) };
            if !h.is_null() {
                let zero = FILETIME {
                    dwLowDateTime: 0,
                    dwHighDateTime: 0,
                };
                let (mut create, mut exit, mut kernel, mut user) = (zero, zero, zero, zero);
                // SAFETY: `h` is a valid thread handle; the out pointers are valid FILETIMEs.
                let ok =
                    unsafe { GetThreadTimes(h, &mut create, &mut exit, &mut kernel, &mut user) };
                let mut name = String::new();
                let mut w: windows_sys::core::PWSTR = std::ptr::null_mut();
                // SAFETY: `h` is valid; on success `w` is a NUL-terminated UTF-16 string that we
                // read once and release with LocalFree.
                if unsafe { GetThreadDescription(h, &mut w) } >= 0 && !w.is_null() {
                    let mut len = 0usize;
                    // SAFETY: the string is NUL-terminated, so reading up to the NUL stays in bounds.
                    while unsafe { *w.add(len) } != 0 {
                        len += 1;
                    }
                    // SAFETY: `len` elements were just read from this allocation.
                    name = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(w, len) });
                    // SAFETY: `w` came from GetThreadDescription, which documents LocalFree.
                    unsafe { LocalFree(w.cast()) };
                }
                // SAFETY: `h` was opened above and is closed once.
                unsafe { CloseHandle(h) };
                if ok != 0 {
                    // FILETIME counts 100 ns units.
                    let secs = |t: FILETIME| {
                        ((u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime)) as f64
                            / 1e7
                    };
                    out.push((e.th32ThreadID, name, secs(kernel) + secs(user)));
                }
            }
        }
        // SAFETY: as for Thread32First.
        more = unsafe { Thread32Next(snap, &mut e) } != 0;
    }
    // SAFETY: `snap` is a valid handle, closed once.
    unsafe { CloseHandle(snap) };
    out
}

/// See the first variant: Linux-style per-thread accounting through /proc.
#[cfg(unix)]
pub fn thread_cpu() -> Vec<(u32, String, f64)> {
    // SAFETY: sysconf has no preconditions.
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f64;
    let mut out = Vec::new();
    let Ok(dir) = std::fs::read_dir("/proc/self/task") else {
        return out;
    };
    for e in dir.flatten() {
        let Some(tid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(e.path().join("stat")) else {
            continue;
        };
        // "tid (comm) S ppid ...": comm may contain spaces and parentheses, so split at the last ')'.
        let (Some(open), Some(close)) = (stat.find('('), stat.rfind(')')) else {
            continue;
        };
        let comm = stat[open + 1..close].to_string();
        let rest: Vec<&str> = stat[close + 1..].split_whitespace().collect();
        // rest[0] is the state (field 3); utime and stime are fields 14 and 15.
        let ticks = |i: usize| {
            rest.get(i)
                .and_then(|v| v.parse::<f64>().ok())
                .unwrap_or(0.0)
        };
        out.push((tid, comm, (ticks(11) + ticks(12)) / hz));
    }
    out
}

/// The id `thread_cpu` reports for the UI (main) thread: the process id on Linux, the thread id
/// recorded by `mark_process_start` on Windows.
fn ui_thread_id() -> u32 {
    #[cfg(windows)]
    {
        UI_TID.load(Ordering::Relaxed)
    }
    #[cfg(not(windows))]
    {
        std::process::id()
    }
}

/// Which part of the app a thread belongs to, by name.
pub fn thread_group(tid: u32, comm: &str) -> &'static str {
    if tid == ui_thread_id() {
        "ui"
    } else if comm == "term-parse" {
        "parser"
    } else if comm.starts_with("pty-read") {
        "pty_reader"
    } else if comm.starts_with("pty-write") || comm == "pty-input" {
        "pty_writer"
    } else if comm.starts_with("llvmpipe") || comm.starts_with("lvp") || comm.starts_with("vk") {
        "software_renderer"
    } else {
        "other"
    }
}

/// CPU seconds per thread-group and per thread-name accumulated between two `thread_cpu()` samples.
pub fn cpu_delta(
    before: &[(u32, String, f64)],
    after: &[(u32, String, f64)],
) -> (
    std::collections::BTreeMap<&'static str, f64>,
    std::collections::BTreeMap<String, f64>,
) {
    let mut groups = std::collections::BTreeMap::new();
    let mut names = std::collections::BTreeMap::new();
    for (tid, comm, a) in after {
        let b = before
            .iter()
            .find(|(t, _, _)| t == tid)
            .map_or(0.0, |(_, _, s)| *s);
        let d = (a - b).max(0.0);
        *groups.entry(thread_group(*tid, comm)).or_insert(0.0) += d;
        *names.entry(comm.clone()).or_insert(0.0) += d;
    }
    (groups, names)
}
