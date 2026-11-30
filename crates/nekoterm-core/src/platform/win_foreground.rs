//! The foreground of a ConPTY session, and the directory of a process (Windows).
//!
//! Windows has no foreground process group. The rule used instead: the foreground of a shell is
//! its most recently started live descendant that is attached to the same console host (the
//! `conhost.exe` / `OpenConsole.exe` of the pseudoconsole), else the shell itself. A program the
//! shell started in another console, or without one (a GUI program), is not in the foreground.
//!
//! The directory of a process is read from its PEB, the only place Windows keeps it:
//! `NtQueryInformationProcess(ProcessBasicInformation)` gives the PEB, `ProcessParameters` points
//! to the `RTL_USER_PROCESS_PARAMETERS`, whose `CurrentDirectory.DosPath` is a counted UTF-16
//! string. Both reads are `ReadProcessMemory` on a handle opened with
//! `PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ` and nothing more.
//!
//! Bitness. A 32-bit process (x86 under WOW64, also on ARM64) has a second, 32-bit PEB whose
//! address `ProcessWow64Information` returns (0 for every other process); its current directory
//! is kept there, so that one is read with the 32-bit layouts. Every other process uses the
//! 64-bit layouts, which are the same on x64 and ARM64. That includes an x64 program emulated on
//! ARM64 (it has an ordinary 64-bit PEB) and so also an x64 NekoTerm reading an ARM64 shell.
//! Not supported: a 32-bit NekoTerm (there is no such build), and ARM32.
//!
//! What cannot be read gives `None`, never a guess and never a panic: a process of another
//! user, an elevated one (when we are not), a protected one, one that exited, one whose memory
//! holds nonsense. Every length read from the target is bounded before it is used.

use super::super::{Foreground, OsDir};
use crate::winjob::OwnedHandle;
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use windows_sys::Wdk::System::Threading::{NtQueryInformationProcess, ProcessWow64Information};
use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_READ,
    QueryFullProcessImageNameW,
};

/// `ProcessConsoleHostProcess`: the console host a process is attached to (its pid in the bits
/// above the two lowest). Not named by `windows-sys`.
const PROCESS_CONSOLE_HOST_PROCESS: i32 = 49;
/// The most descendants looked at for one shell. A runaway fork bomb gives a wrong foreground at
/// worst, never a long stall.
const MAX_DESCENDANTS: usize = 256;
/// The longest a `UNICODE_STRING` can be: `Length` is a `u16` of bytes.
const MAX_STRING_BYTES: usize = 65_534;
/// How long a [`foreground`] answer is reused. The UI asks on every frame of a tab.
const CACHE_TTL: Duration = Duration::from_millis(250);

// -------------------------------------------------------------------------- pure parts

/// A live process of the snapshot with its creation time (100 ns ticks since 1601).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Node {
    pub pid: u32,
    pub created: u64,
}

/// The descendants of `root` in the snapshot `edges` (`(pid, parent pid)`), nearest first, at
/// most [`MAX_DESCENDANTS`]. A parent pid is only believed when the process is not older than
/// that parent (a pid can be reused: a child of a dead process whose number now belongs to
/// another one would otherwise look like its descendant). `created_of` is `None` for a process
/// that cannot be asked about (gone, or not ours to open): it and everything below it is left
/// out, never guessed.
pub(super) fn descendants(
    root: Node,
    edges: &[(u32, u32)],
    created_of: &mut dyn FnMut(u32) -> Option<u64>,
) -> Vec<Node> {
    let mut out: Vec<Node> = Vec::new();
    let mut queue = std::collections::VecDeque::from([root]);
    while let Some(parent) = queue.pop_front() {
        for &(pid, ppid) in edges {
            if ppid != parent.pid || pid == parent.pid || pid == root.pid {
                continue;
            }
            if out.iter().any(|n| n.pid == pid) {
                continue;
            }
            let Some(created) = created_of(pid) else {
                continue;
            };
            if created < parent.created {
                continue;
            }
            let node = Node { pid, created };
            out.push(node);
            if out.len() >= MAX_DESCENDANTS {
                return out;
            }
            queue.push_back(node);
        }
    }
    out
}

/// The foreground among `nodes` (descendants of the shell `shell`): the newest one for which
/// `eligible` holds (alive and attached to the shell's console), else the shell. A tie goes to
/// the one found later (deeper in the tree).
pub(super) fn pick(shell: Node, nodes: &[Node], eligible: &mut dyn FnMut(u32) -> bool) -> Node {
    let mut best = shell;
    for n in nodes {
        if n.created >= best.created && eligible(n.pid) {
            best = *n;
        }
    }
    best
}

/// A `DosPath` as the directory it names: absolute (drive letter or UNC), no trailing separator
/// except on a root, no `\\?\` prefix on a drive path. `None` for anything else (relative,
/// empty, a NUL inside, a device path).
pub(super) fn dos_path(units: &[u16]) -> Option<PathBuf> {
    if units.is_empty() || units.contains(&0) {
        return None;
    }
    let mut s: Vec<u16> = units.to_vec();
    const BS: u16 = b'\\' as u16;
    let is_drive = |s: &[u16]| {
        s.len() >= 3
            && u8::try_from(s[0]).is_ok_and(|c| c.is_ascii_alphabetic())
            && s[1] == u16::from(b':')
            && s[2] == BS
    };
    // `\\?\C:\x` is `C:\x`; any other `\\?\` / `\\.\` form is not a plain directory.
    let verbatim: Vec<u16> = r"\\?\".encode_utf16().collect();
    if s.starts_with(&verbatim) {
        if is_drive(&s[4..]) {
            s.drain(..4);
        } else {
            return None;
        }
    } else if s.starts_with(&[BS, BS, u16::from(b'.')]) {
        return None;
    }
    let unc = s.len() > 2 && s[0] == BS && s[1] == BS && s[2] != BS;
    if !unc && !is_drive(&s) {
        return None;
    }
    let root_len = if unc { 2 } else { 3 };
    while s.len() > root_len && s.last() == Some(&BS) {
        s.pop();
    }
    Some(PathBuf::from(OsString::from_wide(&s)))
}

/// Which PEB layout the target has and where its PEB is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Peb {
    /// The 64-bit layouts (x64, ARM64, and x64 emulated on ARM64).
    Native(u64),
    /// The 32-bit PEB of a WOW64 process.
    Wow32(u64),
}

/// Reads `buf.len()` bytes of the target at an address; `false` on any failure or short read.
pub(super) type Reader<'a> = &'a mut dyn FnMut(u64, &mut [u8]) -> bool;

fn read_u16(r: &mut dyn FnMut(u64, &mut [u8]) -> bool, at: u64) -> Option<u16> {
    let mut b = [0u8; 2];
    r(at, &mut b).then(|| u16::from_le_bytes(b))
}

fn read_u32(r: &mut dyn FnMut(u64, &mut [u8]) -> bool, at: u64) -> Option<u32> {
    let mut b = [0u8; 4];
    r(at, &mut b).then(|| u32::from_le_bytes(b))
}

fn read_u64(r: &mut dyn FnMut(u64, &mut [u8]) -> bool, at: u64) -> Option<u64> {
    let mut b = [0u8; 8];
    r(at, &mut b).then(|| u64::from_le_bytes(b))
}

/// The current directory of the process whose memory `read` reads, from its PEB.
///
/// Offsets (stable since Windows XP): 64-bit `PEB.ProcessParameters` 0x20,
/// `RTL_USER_PROCESS_PARAMETERS.CurrentDirectory` 0x38, a `UNICODE_STRING` {Length: u16,
/// MaximumLength: u16, pad, Buffer: u64 at +8}; 32-bit: 0x10, 0x24, {u16, u16, Buffer: u32 at +4}.
pub(super) fn current_directory(peb: Peb, read: Reader<'_>) -> Option<PathBuf> {
    let (params, string_at, buffer_at, wide) = match peb {
        Peb::Native(p) => (read_u64(read, p.checked_add(0x20)?)?, 0x38u64, 8u64, true),
        Peb::Wow32(p) => (
            u64::from(read_u32(read, p.checked_add(0x10)?)?),
            0x24,
            4,
            false,
        ),
    };
    if params == 0 {
        return None;
    }
    let s = params.checked_add(string_at)?;
    let len = usize::from(read_u16(read, s)?);
    let max = usize::from(read_u16(read, s.checked_add(2)?)?);
    let buffer = if wide {
        read_u64(read, s.checked_add(buffer_at)?)?
    } else {
        u64::from(read_u32(read, s.checked_add(buffer_at)?)?)
    };
    if buffer == 0 || len == 0 || len % 2 != 0 || len > MAX_STRING_BYTES || len > max {
        return None;
    }
    let mut bytes = vec![0u8; len];
    if !read(buffer, &mut bytes) {
        return None;
    }
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .collect();
    dos_path(&units)
}

// -------------------------------------------------------------------------- the OS calls

/// `PROCESS_BASIC_INFORMATION` (not in `windows-sys`).
#[repr(C)]
#[derive(Default)]
struct BasicInformation {
    exit_status: i32,
    peb_base_address: usize,
    affinity_mask: usize,
    base_priority: isize,
    unique_process_id: usize,
    inherited_from_unique_process_id: usize,
}

fn open(pid: u32, access: u32) -> Option<OwnedHandle> {
    // SAFETY: plain call; the handle is owned (and closed) by the wrapper.
    let h = OwnedHandle::new(unsafe { OpenProcess(access, 0, pid) });
    h.is_valid().then_some(h)
}

fn ticks(t: FILETIME) -> u64 {
    (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime)
}

/// Creation time and whether the process has ended (a process nobody has closed the handle of
/// stays in the list after it exited).
fn times(h: &OwnedHandle) -> Option<(u64, bool)> {
    // SAFETY: out structs of the right type; the handle is open.
    let mut t: [FILETIME; 4] = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetProcessTimes(h.raw(), &mut t[0], &mut t[1], &mut t[2], &mut t[3]) };
    (ok != 0).then(|| (ticks(t[0]), ticks(t[1]) != 0))
}

/// A `usize` answer of `NtQueryInformationProcess` (an `NTSTATUS` >= 0 is success).
fn query_usize(h: &OwnedHandle, class: i32) -> Option<usize> {
    let mut v: usize = 0;
    let mut ret = 0u32;
    // SAFETY: the buffer is a `usize` and the length says so.
    let st = unsafe {
        NtQueryInformationProcess(
            h.raw(),
            class,
            std::ptr::addr_of_mut!(v).cast(),
            std::mem::size_of::<usize>() as u32,
            &mut ret,
        )
    };
    (st >= 0).then_some(v)
}

/// The console host the process is attached to, `None` when it has none (a GUI program) or it
/// cannot be told.
fn console_host(h: &OwnedHandle) -> Option<usize> {
    query_usize(h, PROCESS_CONSOLE_HOST_PROCESS)
        .map(|v| v & !3)
        .filter(|v| *v != 0)
}

fn peb_of(h: &OwnedHandle) -> Option<Peb> {
    // A 32-bit process: the address of its 32-bit PEB, else 0.
    if let Some(p) = query_usize(h, ProcessWow64Information).filter(|p| *p != 0) {
        return Some(Peb::Wow32(p as u64));
    }
    let mut info = BasicInformation::default();
    let mut ret = 0u32;
    // SAFETY: the buffer is a `BasicInformation` (the layout of `PROCESS_BASIC_INFORMATION`).
    let st = unsafe {
        NtQueryInformationProcess(
            h.raw(),
            0, // ProcessBasicInformation
            std::ptr::addr_of_mut!(info).cast(),
            std::mem::size_of::<BasicInformation>() as u32,
            &mut ret,
        )
    };
    (st >= 0 && info.peb_base_address != 0).then_some(Peb::Native(info.peb_base_address as u64))
}

/// The current directory of the process `pid`: `None` for any reason it cannot be read. The
/// handle is opened with the least access that does it.
fn directory_of(pid: u32) -> Option<PathBuf> {
    let h = open(pid, PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ)?;
    let peb = peb_of(&h)?;
    let mut read = |addr: u64, buf: &mut [u8]| {
        let Ok(addr) = usize::try_from(addr) else {
            return false;
        };
        let mut got = 0usize;
        // SAFETY: `buf` is valid for `buf.len()` bytes; the kernel validates the target address.
        let ok = unsafe {
            ReadProcessMemory(
                h.raw(),
                addr as *const _,
                buf.as_mut_ptr().cast(),
                buf.len(),
                &mut got,
            )
        };
        ok != 0 && got == buf.len()
    };
    current_directory(peb, &mut read)
}

/// `(pid, parent pid)` of every process now.
fn snapshot() -> Vec<(u32, u32)> {
    let mut v = Vec::new();
    // SAFETY: a documented snapshot; the entry is sized before use and the handle closed.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap.is_null() || snap as isize == -1 {
            return v;
        }
        let mut e: PROCESSENTRY32W = std::mem::zeroed();
        e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut ok = Process32FirstW(snap, &mut e);
        while ok != 0 {
            v.push((e.th32ProcessID, e.th32ParentProcessID));
            ok = Process32NextW(snap, &mut e);
        }
        CloseHandle(snap);
    }
    v
}

/// The process in the foreground of the shell `shell_pid`'s console (see the module comment).
fn foreground_pid(shell_pid: u32) -> Option<u32> {
    let sh = open(shell_pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
    let (created, exited) = times(&sh)?;
    if exited {
        return None;
    }
    let shell = Node {
        pid: shell_pid,
        created,
    };
    // No console host known for the shell (an unexpected answer): attached cannot be told, so
    // no descendant counts and the shell is the foreground.
    let host = console_host(&sh);
    let edges = snapshot();
    let nodes = descendants(shell, &edges, &mut |pid| {
        open(pid, PROCESS_QUERY_LIMITED_INFORMATION)
            .and_then(|h| times(&h))
            .map(|(created, _)| created)
    });
    let picked = pick(shell, &nodes, &mut |pid| {
        let Some(h) = open(pid, PROCESS_QUERY_LIMITED_INFORMATION) else {
            return false;
        };
        let alive = times(&h).is_some_and(|(_, exited)| !exited);
        alive && host.is_some_and(|host| console_host(&h) == Some(host))
    });
    Some(picked.pid)
}

/// Does any process the shell started still run, on any console or none (a GUI program, the
/// worker of `Start-Job`, a program started with `start`)? A descendant that cannot be asked about
/// (another user's, an elevated one) makes the answer `Unknown`, never `None`. A program whose
/// parent already ended is not found (its parent id leads nowhere): a known limit.
pub(super) fn other_procs(shell_pid: u32) -> super::super::SessionProcs {
    use super::super::SessionProcs;
    let Some(sh) = open(shell_pid, PROCESS_QUERY_LIMITED_INFORMATION) else {
        return SessionProcs::Unknown;
    };
    let Some((created, false)) = times(&sh) else {
        return SessionProcs::Unknown;
    };
    let edges = snapshot();
    if edges.is_empty() {
        return SessionProcs::Unknown;
    }
    let mut unreadable = false;
    let nodes = descendants(
        Node {
            pid: shell_pid,
            created,
        },
        &edges,
        &mut |pid| match open(pid, PROCESS_QUERY_LIMITED_INFORMATION).and_then(|h| times(&h)) {
            Some((created, _)) => Some(created),
            None => {
                unreadable = true;
                None
            }
        },
    );
    if nodes.iter().any(|n| is_alive(n.pid)) {
        SessionProcs::Some
    } else if unreadable {
        SessionProcs::Unknown
    } else {
        SessionProcs::None
    }
}

/// Is the process still running? (`false` also when it cannot be asked about.)
fn is_alive(pid: u32) -> bool {
    open(pid, PROCESS_QUERY_LIMITED_INFORMATION)
        .and_then(|h| times(&h))
        .is_some_and(|(_, exited)| !exited)
}

/// The file name of the program image of `pid`, lower case. `None` when it cannot be read.
fn image_name(pid: u32) -> Option<String> {
    let h = open(pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
    for cap in [520usize, 32_768] {
        let mut buf = vec![0u16; cap];
        let mut len = u32::try_from(cap).ok()?;
        // SAFETY: `buf` holds `len` units; the call writes at most that many and sets `len`.
        let ok = unsafe { QueryFullProcessImageNameW(h.raw(), 0, buf.as_mut_ptr(), &mut len) };
        if ok != 0 {
            let n = usize::try_from(len).ok()?.min(cap);
            return Some(file_name_lower(&String::from_utf16_lossy(&buf[..n])));
        }
    }
    None
}

/// The last component of a path, lower case.
pub(super) fn file_name_lower(path: &str) -> String {
    path.rsplit(['\\', '/'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
}

/// Windows PowerShell and PowerShell 7 keep their location apart from the process directory
/// (`Set-Location` does not call `SetCurrentDirectory`), so the directory read from such a
/// process is where it started, not where it is.
pub(super) fn is_powershell_image(file_name: &str) -> bool {
    matches!(
        file_name.to_ascii_lowercase().as_str(),
        "powershell.exe" | "pwsh.exe"
    )
}

/// What one look at the shell's console found: the foreground program, and what the app needs
/// to know about it. `fg` is `None` where the OS has no trustworthy directory (PowerShell, see
/// [`is_powershell_image`]); the app then shows the shell's own reports. `Foreground` cannot hold
/// a program without a directory, so the whole value is left out and the pid is kept here.
#[derive(Clone, Debug)]
struct Look {
    group: u32,
    fg: Option<Foreground>,
}

fn look(shell_pid: u32) -> Option<Look> {
    let mut group = foreground_pid(shell_pid)?;
    let mut cwd = None;
    if group != shell_pid {
        cwd = directory_of(group);
        if cwd.is_none() && !is_alive(group) {
            // It ended since it was picked: the shell is the foreground again, not a dead pid.
            group = shell_pid;
        }
    }
    if image_name(group).is_some_and(|n| is_powershell_image(&n)) {
        return Some(Look { group, fg: None });
    }
    if group == shell_pid {
        cwd = directory_of(shell_pid);
    }
    // A live program we cannot read: its directory is the shell's.
    let cwd = cwd.or_else(|| directory_of(shell_pid))?;
    Some(Look {
        group,
        fg: Some(Foreground {
            group,
            shell_is_foreground: group == shell_pid,
            cwd: OsDir::from_os(cwd),
        }),
    })
}

type CacheEntry = (u32, Instant, Look);
static CACHE: Mutex<Vec<CacheEntry>> = Mutex::new(Vec::new());

/// [`look`] reused for [`CACHE_TTL`] (a snapshot, a few opens and four memory reads per call is
/// far too much for every frame). A failed look is not kept. The cache is small: entries older
/// than the TTL are dropped whenever one is added.
fn cached_look(shell_pid: u32) -> Option<Look> {
    let now = Instant::now();
    {
        let c = CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((_, at, v)) = c.iter().find(|(p, ..)| *p == shell_pid)
            && now.duration_since(*at) < CACHE_TTL
        {
            return Some(v.clone());
        }
    }
    let v = look(shell_pid)?;
    let mut c = CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    c.retain(|(p, at, _)| *p != shell_pid && now.duration_since(*at) < CACHE_TTL);
    c.push((shell_pid, now, v.clone()));
    Some(v)
}

pub(super) fn foreground(shell_pid: u32) -> Option<Foreground> {
    cached_look(shell_pid)?.fg
}

/// The foreground's pid, from the same cached look as [`foreground`] so the two never disagree.
pub(super) fn foreground_group(shell_pid: u32) -> Option<u32> {
    cached_look(shell_pid).map(|l| l.group)
}

/// Is the shell itself the foreground? From the same cached look as [`foreground`], but without
/// its directory: a PowerShell has no trusted one, and is still in the foreground at its prompt.
pub(super) fn shell_in_foreground(shell_pid: u32) -> Option<bool> {
    cached_look(shell_pid).map(|l| l.group == shell_pid)
}

/// Not cached (tests poll for a change).
#[cfg(test)]
pub(crate) fn foreground_now(shell_pid: u32) -> Option<Foreground> {
    look(shell_pid)?.fg
}

/// The foreground pid, not cached (tests).
#[cfg(test)]
pub(crate) fn group_now(shell_pid: u32) -> Option<u32> {
    look(shell_pid).map(|l| l.group)
}

/// The current directory of any process we may read (tests).
#[cfg(test)]
pub(crate) fn directory_of_pid(pid: u32) -> Option<PathBuf> {
    directory_of(pid)
}

#[cfg(test)]
#[path = "win_foreground_unit_tests.rs"]
mod unit_tests;
