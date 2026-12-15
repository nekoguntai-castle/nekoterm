//! Windows backend: ConPTY (`CreatePseudoConsole`) with a pipe pair, the child
//! started by `CreateProcessW` with `PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE`, a job
//! object (`KILL_ON_JOB_CLOSE` + `SILENT_BREAKAWAY_OK`) that holds only the shell, and four
//! threads per session. Closing the pseudoconsole ends the console programs attached to it; programs that
//! left the console (GUI programs, `start cmd`) are not touched: docs/windows-arm64.md, "Closing a tab".
//!
//! This file is only the Win32 half: handles, the ConPTY entry points, process
//! creation and the [`Os`] implementation. The lifecycle (exit handling, the close
//! sequence, the reader/pump/waiter/writer threads, the single state value) is
//! `win_pump.rs`, which compiles on every OS and is unit-tested on Linux against a
//! fake console and process. That logic is exercised only with fakes; none of this
//! file has ever been run.
//!
//! UNTESTED on Windows: this file compiles (cross-checked for
//! `aarch64-pc-windows-msvc` and `x86_64-pc-windows-msvc` from Linux) but no part of
//! it was ever run. The Windows engineer verifies, in this order:
//!
//! 1. Spawn + output + input: `cmd.exe` starts, its banner arrives as `Event::Data`,
//!    typed bytes reach it (`write_blocking`), `exit 7` ends the session with
//!    `State::Exited(7)` and the final `Event::Exit` arrives after all output.
//! 2. Exit order: after the child exits we record the exit, call `ClosePseudoConsole`
//!    on a helper thread and keep reading until the pipe ends (the Windows Terminal /
//!    WezTerm order). `cmd /c echo hi` and a program that prints, sleeps 300 ms and
//!    exits must both deliver their last output; the reader must see EOF after the
//!    close (if it never does, the drain gives up after `Timing::exit_quiet`).
//! 3. Close: `kill()` on a running shell -> `State::Closed` within `CLOSE_GRACE` (the
//!    pseudoconsole is closed first, on a helper thread; a shell that ignores that is
//!    killed through the job after the grace period), no leftover `conhost.exe` /
//!    `OpenConsole.exe` / shell processes, and no hang inside `ClosePseudoConsole` while
//!    the consumer has stopped reading (the reader keeps draining and discarding).
//! 4. Close: closing a session whose shell started a console child (`ping -t`) leaves no
//!    orphan (the console host ends every program still attached when the pseudoconsole
//!    closes); dropping the `Session` has the same effect. GUI programs started from the
//!    shell (`start`, `code .`) keep running: see docs/windows-arm64.md, "Closing a tab".
//!    Tests: `win_close_tests.rs`.
//! 5. Resize: `resize(100, 30)` is seen by the child (`mode con`, `$Host.UI.RawUI.WindowSize`);
//!    a zero size is clamped to 1x1 (both backends) and must not fail.
//! 6. Backpressure: `type bigfile` with a consumer that stops reading blocks the reader
//!    (no unbounded memory) and resumes.
//! 7. `conpty.dll` loading: with `conpty.dll` + `OpenConsole.exe` next to the exe the
//!    sideloaded API is used; without them, or when the sideloaded `CreatePseudoConsole`
//!    itself fails (a broken pair), the built-in kernel32 one is used, and only then.
//!    `Session::conpty_source()` says which one this session actually runs on;
//!    `conpty_source()` says which new sessions try first. A failure of `CreateProcessW`
//!    or of the job calls never triggers a retry.
//! 8. Non-ASCII command lines, environments (UTF-16 units copied as given, also unpaired
//!    surrogates), working directories and a sideload path with non-ASCII characters; a
//!    program name containing spaces; `PATH`/`PATHEXT` lookup against `spec.env` (relative
//!    `PATH` entries are skipped).
//! 9. Exit codes: `exit -1` -> `Exited(-1)`; a crash / Ctrl+C -> `Terminated(0xC...)`
//!    (see the module docs of `pty` for the mapping).
//! 10. Handle inheritance race: the pseudoconsole duplicates our pipe ends inside
//!     `CreatePseudoConsole`; a child process created by another thread at that moment can
//!     inherit those duplicates and keep the output pipe open after the shell died (the
//!     reader would then never see EOF). Our own process creations (this file, the
//!     ProxyCommand child, the `wsl.exe` probe) are serialised by `platform::spawn_lock()`;
//!     a process started by other code in the application is not covered. Check with several
//!     tabs opening at once while ProxyCommand connections start.
//! 11. Error paths: a failing `CreateProcessW` (bad program) must return an error without
//!     hanging; the console is closed after the pipe ends are dropped (read end first).

use super::win_pump::{self, Engine, Os, ReadStep, Timing, console_dims};
use super::{Event, EventSink, OUT_CHANNEL, SpawnOptions, State, clamp_size};
use super::{pe_machine, win_cmdline};
use crate::spec::SpawnSpec;
use bytes::{Bytes, BytesMut};
use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use tokio::sync::mpsc;
use windows_sys::Win32::Foundation::{
    ERROR_BROKEN_PIPE, ERROR_NO_DATA, ERROR_PIPE_NOT_CONNECTED, FALSE, GetLastError, HANDLE,
    HMODULE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::{ReadFile, WriteFile};
use windows_sys::Win32::System::Console::{COORD, HPCON};
use windows_sys::Win32::System::JobObjects::TerminateJobObject;
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryExW};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RegGetValueW};
use windows_sys::Win32::System::Threading::{
    CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, GetProcessId,
    InitializeProcThreadAttributeList, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION,
    ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW, TerminateProcess,
    UpdateProcThreadAttribute, WaitForSingleObject,
};

use crate::winjob::{OwnedHandle, assign, last_error, new_job};
use windows_sys::Win32::System::JobObjects::JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK;

/// UTF-16 with a terminating NUL, units exactly as the OS string holds them.
fn os_wide_nul(s: &std::ffi::OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

// ---------------------------------------------------------------------------
// RAII wrappers
// ---------------------------------------------------------------------------

/// Create an anonymous pipe: (read end, write end), neither inheritable.
fn create_pipe() -> Result<(OwnedHandle, OwnedHandle), String> {
    let (mut r, mut w): (HANDLE, HANDLE) = (std::ptr::null_mut(), std::ptr::null_mut());
    // SAFETY: valid out pointers; null security attributes = default, not inheritable.
    if unsafe { CreatePipe(&mut r, &mut w, std::ptr::null(), 0) } == 0 {
        return Err(last_error("CreatePipe"));
    }
    Ok((OwnedHandle::new(r), OwnedHandle::new(w)))
}

/// The proc-thread attribute list for `CreateProcessW`, deleted on drop.
struct AttrList {
    /// 8-byte aligned storage (a `Vec<u64>`), as the API requires pointer alignment.
    buf: Vec<u64>,
    initialised: bool,
}

impl AttrList {
    fn with_pseudoconsole(hpc: HPCON) -> Result<AttrList, String> {
        let mut size: usize = 0;
        // SAFETY: the documented size query: a null list fails with ERROR_INSUFFICIENT_BUFFER and fills `size`.
        unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size) };
        if size == 0 {
            return Err(last_error("InitializeProcThreadAttributeList (size)"));
        }
        let mut list = AttrList {
            buf: vec![0u64; size.div_ceil(8)],
            initialised: false,
        };
        // SAFETY: buf is at least `size` bytes and 8-aligned.
        if unsafe { InitializeProcThreadAttributeList(list.ptr(), 1, 0, &mut size) } == 0 {
            return Err(last_error("InitializeProcThreadAttributeList"));
        }
        list.initialised = true;
        // SAFETY: the list is initialised; for PSEUDOCONSOLE the value is the HPCON itself (not a pointer to it).
        let ok = unsafe {
            UpdateProcThreadAttribute(
                list.ptr(),
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                hpc as *const c_void,
                std::mem::size_of::<HPCON>(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        if ok == 0 {
            return Err(last_error("UpdateProcThreadAttribute"));
        }
        Ok(list)
    }

    fn ptr(&mut self) -> *mut c_void {
        self.buf.as_mut_ptr().cast()
    }
}

impl Drop for AttrList {
    fn drop(&mut self) {
        if self.initialised {
            // SAFETY: the list was initialised by InitializeProcThreadAttributeList and is deleted once.
            unsafe { DeleteProcThreadAttributeList(self.buf.as_mut_ptr().cast()) };
        }
    }
}

// ---------------------------------------------------------------------------
// ConPTY entry points (conpty.dll next to the exe, else kernel32)
// ---------------------------------------------------------------------------

type CreatePseudoConsoleFn =
    unsafe extern "system" fn(COORD, HANDLE, HANDLE, u32, *mut HPCON) -> i32;
type ResizePseudoConsoleFn = unsafe extern "system" fn(HPCON, COORD) -> i32;
type ClosePseudoConsoleFn = unsafe extern "system" fn(HPCON);

/// Where the ConPTY functions came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConptySource {
    /// `conpty.dll` found next to the executable (with `OpenConsole.exe`), as WezTerm does.
    Sideloaded,
    /// The Windows built-in implementation in `kernel32.dll`.
    Kernel32,
}

#[derive(Clone, Copy)]
struct ConptyApi {
    create: CreatePseudoConsoleFn,
    resize: ResizePseudoConsoleFn,
    close: ClosePseudoConsoleFn,
    source: ConptySource,
}

/// Resolve the three exports of a loaded module.
fn api_from_module(module: HMODULE, source: ConptySource) -> Option<ConptyApi> {
    if module.is_null() {
        return None;
    }
    // SAFETY: GetProcAddress with a loaded module and NUL-terminated names; the transmutes
    // give each export the signature documented for it (fn pointer to fn pointer of the same size).
    unsafe {
        let create = GetProcAddress(module, c"CreatePseudoConsole".as_ptr().cast())?;
        let resize = GetProcAddress(module, c"ResizePseudoConsole".as_ptr().cast())?;
        let close = GetProcAddress(module, c"ClosePseudoConsole".as_ptr().cast())?;
        Some(ConptyApi {
            create: std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                CreatePseudoConsoleFn,
            >(create),
            resize: std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                ResizePseudoConsoleFn,
            >(resize),
            close: std::mem::transmute::<unsafe extern "system" fn() -> isize, ClosePseudoConsoleFn>(
                close,
            ),
            source,
        })
    }
}

/// The `conpty.dll` to sideload from `dir`, when `dir` holds a usable pair.
fn sideload_dll_in(dir: &Path) -> Option<PathBuf> {
    check_sideload_pair(dir).ok()
}

/// `conpty.dll` + `OpenConsole.exe` in `dir`, both present and both built for this process's
/// architecture (PE `Machine` read from the headers: ARM64 0xAA64 for an aarch64 build,
/// x64 0x8664 for x86_64; ARM64EC 0xA641 is not accepted). Otherwise the reason it is not
/// usable; the caller then stays on kernel32, so `conpty_source()` reports `Kernel32`.
fn check_sideload_pair(dir: &Path) -> Result<PathBuf, String> {
    let dll = dir.join("conpty.dll");
    let host = dir.join("OpenConsole.exe");
    // conpty.dll starts OpenConsole.exe from its own directory: both must be there.
    if !dll.is_file() || !host.is_file() {
        return Err("conpty.dll and OpenConsole.exe are not both present".into());
    }
    let Some(want) = pe_machine::native_machine() else {
        return Err("no sideloadable ConPTY build for this architecture".into());
    };
    for f in [&dll, &host] {
        let got = pe_machine::read_machine(f)?;
        if got != want {
            return Err(format!(
                "{} is built for machine {got:#06x}, this process needs {want:#06x}",
                f.display()
            ));
        }
    }
    Ok(dll)
}

fn load_sideloaded() -> Option<ConptyApi> {
    let exe = std::env::current_exe().ok()?;
    let dll = sideload_dll_in(exe.parent()?)?;
    // The path as UTF-16 units, not through a lossy or fallible `&str` conversion.
    let w = os_wide_nul(dll.as_os_str());
    // SAFETY: NUL-terminated wide path; LOAD_WITH_ALTERED_SEARCH_PATH (0x8) resolves the DLL's own dependencies from its directory.
    let module = unsafe { LoadLibraryExW(w.as_ptr(), std::ptr::null_mut(), 0x0000_0008) };
    api_from_module(module, ConptySource::Sideloaded)
}

fn load_kernel32() -> Option<ConptyApi> {
    let name = win_cmdline::to_wide_nul("kernel32.dll");
    // SAFETY: kernel32 is always loaded; GetModuleHandleW does not change its reference count.
    let module = unsafe { GetModuleHandleW(name.as_ptr()) };
    api_from_module(module, ConptySource::Kernel32)
}

fn apis() -> &'static (Option<ConptyApi>, Option<ConptyApi>) {
    static APIS: OnceLock<(Option<ConptyApi>, Option<ConptyApi>)> = OnceLock::new();
    APIS.get_or_init(|| (load_sideloaded(), load_kernel32()))
}

/// Which ConPTY implementation new sessions try first (None: neither could be loaded).
/// A session may still end up on the other one when the first fails to create a console:
/// ask [`Session::conpty_source`] for the one it actually uses.
pub fn conpty_source() -> Option<ConptySource> {
    let (side, k32) = apis();
    side.or(*k32).map(|a| a.source)
}

/// An open pseudoconsole; **dropping it closes it** (`ClosePseudoConsole`, which can block
/// until the console has flushed: the engine does that on a helper thread).
struct Pcon {
    hpc: HPCON,
    api: ConptyApi,
}

impl Pcon {
    fn create(
        api: ConptyApi,
        size: COORD,
        input_read: &OwnedHandle,
        output_write: &OwnedHandle,
    ) -> Result<Pcon, String> {
        let mut hpc: HPCON = 0;
        // SAFETY: valid pipe handles and an out pointer; flags 0.
        let hr = unsafe { (api.create)(size, input_read.raw(), output_write.raw(), 0, &mut hpc) };
        if hr < 0 {
            return Err(format!(
                "CreatePseudoConsole failed: HRESULT 0x{:08X}",
                hr as u32
            ));
        }
        Ok(Pcon { hpc, api })
    }

    fn resize(&self, size: COORD) -> Result<(), String> {
        // SAFETY: hpc is an open pseudoconsole.
        let hr = unsafe { (self.api.resize)(self.hpc, size) };
        if hr < 0 {
            Err(format!(
                "ResizePseudoConsole failed: HRESULT 0x{:08X}",
                hr as u32
            ))
        } else {
            Ok(())
        }
    }
}

impl Drop for Pcon {
    fn drop(&mut self) {
        // SAFETY: hpc is open and closed exactly once (the owner is dropped once).
        unsafe { (self.api.close)(self.hpc) };
    }
}

// ---------------------------------------------------------------------------
// The Os implementation
// ---------------------------------------------------------------------------

/// The child process and the job that holds it (and only it: children break away silently, so a
/// program the shell started is not ended by the job, only by the console closing).
struct WinOs {
    process: OwnedHandle,
    job: OwnedHandle,
}

impl Os for WinOs {
    type Pcon = Pcon;

    fn resize(&self, pcon: &Pcon, cols: u16, rows: u16) -> Result<(), String> {
        let (x, y) = console_dims(cols, rows);
        pcon.resize(COORD { X: x, Y: y })
    }

    fn terminate_job(&self) {
        // SAFETY: the job handle is open for the life of `self`. Terminating a job whose processes are gone is harmless.
        unsafe { TerminateJobObject(self.job.raw(), 1) };
    }

    fn wait_exit(&self) -> Result<u32, String> {
        // SAFETY: the process handle is open for the life of `self`.
        let r = unsafe { WaitForSingleObject(self.process.raw(), u32::MAX) };
        if r != WAIT_OBJECT_0 {
            return Err(last_error("WaitForSingleObject"));
        }
        self.exit_code()
            .ok_or_else(|| last_error("GetExitCodeProcess"))
    }

    fn poll_exit(&self) -> Option<Option<u32>> {
        // SAFETY: the process handle is open; a zero timeout only polls.
        if unsafe { WaitForSingleObject(self.process.raw(), 0) } == WAIT_OBJECT_0 {
            Some(self.exit_code())
        } else {
            None
        }
    }
}

impl WinOs {
    fn exit_code(&self) -> Option<u32> {
        let mut code: u32 = 0;
        // SAFETY: open process handle, valid out pointer.
        (unsafe { GetExitCodeProcess(self.process.raw(), &mut code) } != 0).then_some(code)
    }
}

// ---------------------------------------------------------------------------
// Starting a child
// ---------------------------------------------------------------------------

/// How long the program search and the start-folder check give a directory to answer: a dead
/// network path can block them for minutes on the thread that opens the tab.
const FS_PROBE_WAIT: std::time::Duration = std::time::Duration::from_millis(400);

/// Everything `CreateProcessW` needs, as UTF-16.
struct Prepared {
    app: Vec<u16>,
    cmdline: Vec<u16>,
    env_block: Vec<u16>,
    cwd: Option<Vec<u16>>,
    /// The start folder that was asked for and not used.
    cwd_fallback: Option<super::CwdFallback>,
}

/// Build the buffers for one `CreateProcessW` call. `CreateProcessW` may modify the command
/// line buffer, so every call gets a freshly built `Prepared` (there is no retry that reuses one).
fn prepare(spec: &SpawnSpec) -> Result<Prepared, String> {
    let env: Vec<(Vec<u16>, Vec<u16>)> = spec
        .env
        .iter()
        .map(|(k, v)| (k.encode_wide().collect(), v.encode_wide().collect()))
        .collect();
    let path = win_cmdline::env_get(&env, "PATH").unwrap_or_default();
    let pathext =
        win_cmdline::env_get(&env, "PATHEXT").unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".into());
    let app = win_cmdline::resolve_exec_bounded(&spec.exec, &path, &pathext, FS_PROBE_WAIT, |p| {
        std::path::Path::new(p).is_file()
    })
    .ok_or_else(|| format!("{}: not found in PATH", spec.exec))?;
    let cmdline = win_cmdline::build_command_line(&app, &spec.args)?;
    let env_block = win_cmdline::build_env_block(&env)?;
    // The working directory: the one asked for, else the home directory the explicit environment names.
    let home = crate::platform::home_from_pairs(&spec.env, true);
    let (dirs, cwd_fallback) = super::dir_check::choose_cwds(
        spec.cwd.clone(),
        home,
        true,
        |d| super::dir_check::is_dir_bounded(d, FS_PROBE_WAIT),
        super::dir_check::stuck_checks_full,
    );
    let cwd = dirs.first().map(|d| os_wide_nul(d.as_os_str()));
    if app.contains('\0') || cmdline.contains('\0') {
        return Err("the command line contains a NUL character".into());
    }
    Ok(Prepared {
        app: win_cmdline::to_wide_nul(&app),
        cmdline: win_cmdline::to_wide_nul(&cmdline),
        env_block,
        cwd,
        cwd_fallback,
    })
}

/// An open console and our ends of its pipes. **Field order matters**: fields drop in
/// declaration order, so on every error path the pipe ends close before the pseudoconsole
/// does. `ClosePseudoConsole` can block while the output pipe is open and unread; with the
/// read end already closed the console's writes simply fail.
struct Console {
    /// Our end of the child's output (read).
    output_read: OwnedHandle,
    /// Our end of the child's input (write).
    input_write: OwnedHandle,
    pcon: Pcon,
    source: ConptySource,
}

/// Create the pipes and the pseudoconsole with `api`. Only this call decides whether to fall back.
fn open_console(api: ConptyApi, size: COORD) -> Result<Console, String> {
    let (in_read, in_write) = create_pipe()?;
    let (out_read, out_write) = create_pipe()?;
    let pcon = Pcon::create(api, size, &in_read, &out_write)?;
    // The pseudoconsole holds its own duplicates of these two ends.
    drop(in_read);
    drop(out_write);
    Ok(Console {
        output_read: out_read,
        input_write: in_write,
        pcon,
        source: api.source,
    })
}

/// Is the "Enable Win32 long paths" policy on (`HKLM\SYSTEM\CurrentControlSet\Control\FileSystem`,
/// `LongPathsEnabled` = 1)? Read-only; unreadable or absent counts as off.
fn long_paths_enabled() -> bool {
    let subkey: Vec<u16> = r"SYSTEM\CurrentControlSet\Control\FileSystem"
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let value: Vec<u16> = "LongPathsEnabled".encode_utf16().chain(Some(0)).collect();
    let mut data: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    // SAFETY: both names are NUL-terminated; `data` / `size` are live and `size` is the byte size of `data`.
    let rc = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            subkey.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&mut data as *mut u32).cast(),
            &mut size,
        )
    };
    rc == 0 && data == 1
}
/// Start the child on `console`, in a new job. No fallback here: a failure is final.
fn launch(console: &Console, prep: &mut Prepared) -> Result<(OwnedHandle, OwnedHandle), String> {
    // Silent breakaway: the shell is in the job, what it starts is not. The job is the crash guard for the
    // shell (it dies with the last handle) and what ends a shell that ignores the console closing; the
    // programs still attached to the console are ended by the console host, the others are left alone.
    let job = new_job(JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK)?;
    let mut attrs = AttrList::with_pseudoconsole(console.pcon.hpc)?;
    // SAFETY: zeroed STARTUPINFOEXW is a valid starting point (plain integers and null pointers).
    let mut si: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    si.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
    // STARTF_USESTDHANDLES with null handles: the child must not inherit our stdio (the pseudoconsole supplies it).
    si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    si.lpAttributeList = attrs.ptr();
    // SAFETY: zeroed PROCESS_INFORMATION is the documented out-parameter initial state.
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    let cwd_ptr = prep.cwd.as_ref().map_or(std::ptr::null(), |c| c.as_ptr());
    // SAFETY: all pointers refer to live, NUL-terminated buffers owned by `prep` / `attrs`; the command line is
    // mutable as CreateProcessW requires; no handles are inherited (bInheritHandles = FALSE).
    let ok = unsafe {
        CreateProcessW(
            prep.app.as_ptr(),
            prep.cmdline.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            FALSE,
            EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT | CREATE_SUSPENDED,
            prep.env_block.as_ptr().cast(),
            cwd_ptr,
            &si.StartupInfo,
            &mut pi,
        )
    };
    if ok == 0 {
        let mut e = last_error("CreateProcessW");
        let units = |w: &[u16]| w.len().saturating_sub(1);
        if let Some(hint) = win_cmdline::long_path_hint(
            prep.cwd.as_deref().map(units),
            Some(units(&prep.app)),
            long_paths_enabled(),
        ) {
            e.push_str(&hint);
        }
        return Err(e);
    }
    let process = OwnedHandle::new(pi.hProcess);
    let thread = OwnedHandle::new(pi.hThread);
    // Put the still-suspended process into the job before it can start anything.
    // SAFETY: both handles are open.
    if let Err(e) = assign(&job, process.raw()) {
        // SAFETY: the process handle is open; it never ran, kill it so nothing is left behind.
        unsafe { TerminateProcess(process.raw(), 1) };
        return Err(e);
    }
    // SAFETY: the thread handle is open and the thread is suspended.
    if unsafe { ResumeThread(thread.raw()) } == u32::MAX {
        let e = last_error("ResumeThread");
        // SAFETY: as above.
        unsafe { TerminateProcess(process.raw(), 1) };
        return Err(e);
    }
    Ok((process, job))
}

/// One read of the output pipe, in the engine's terms.
fn read_step(h: HANDLE, buf: &mut BytesMut) -> ReadStep {
    let spare = buf.spare_capacity_mut();
    let len = spare.len().min(u32::MAX as usize) as u32;
    let mut n: u32 = 0;
    // SAFETY: we pass the spare region's pointer and length; ReadFile writes at most `len` bytes and we only
    // claim as initialised what it reports. Synchronous handle, so no OVERLAPPED.
    let ok = unsafe {
        ReadFile(
            h,
            spare.as_mut_ptr().cast(),
            len,
            &mut n,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        // SAFETY: GetLastError has no preconditions.
        let e = unsafe { GetLastError() };
        return if e == ERROR_BROKEN_PIPE || e == ERROR_PIPE_NOT_CONNECTED || e == ERROR_NO_DATA {
            ReadStep::Eof
        } else {
            ReadStep::Err(format!(
                "reading the pseudoconsole failed: {}",
                std::io::Error::from_raw_os_error(e as i32)
            ))
        };
    }
    // SAFETY: the first n bytes of the spare region were just written by ReadFile.
    unsafe { buf.set_len(buf.len() + n as usize) };
    // A successful read of zero bytes is the writer having written zero bytes, not the end of the pipe.
    if n == 0 {
        ReadStep::Zero
    } else {
        ReadStep::Data
    }
}

// ---------------------------------------------------------------------------
// Session
// ---------------------------------------------------------------------------

/// A running local ConPTY session. Output arrives on the receiver returned by
/// [`Session::spawn`]; the channel is bounded, so a consumer that stops reading
/// stops the reader (backpressure). Dropping the session closes it like [`Session::kill`].
pub struct Session {
    engine: Engine<WinOs>,
    source: ConptySource,
    /// Bounded input queue feeding the writer thread.
    pub input_tx: mpsc::Sender<Bytes>,
    /// The start folder that was asked for and not used (the shell started elsewhere).
    cwd_fallback: Option<super::CwdFallback>,
}

impl Session {
    /// Spawn the shell on a new pseudoconsole and start the worker threads.
    /// `name` labels the threads (`pty-read-<name>`).
    pub fn spawn(name: &str, spec: SpawnSpec) -> Result<(Session, mpsc::Receiver<Event>), String> {
        Self::spawn_with(name, spec, SpawnOptions::default())
    }

    pub fn spawn_with(
        name: &str,
        spec: SpawnSpec,
        opts: SpawnOptions,
    ) -> Result<(Session, mpsc::Receiver<Event>), String> {
        let (out_tx, out_rx) = mpsc::channel(OUT_CHANNEL);
        let session = Self::spawn_inner(name, spec, opts, EventSink::Pty(out_tx))?;
        Ok((session, out_rx))
    }

    pub(crate) fn spawn_stream(
        name: &str,
        spec: SpawnSpec,
    ) -> Result<(Session, mpsc::Receiver<crate::stream::SessionEvent>), String> {
        let (out_tx, out_rx) = mpsc::channel(crate::stream::OUT_CHANNEL);
        let session = Self::spawn_inner(
            name,
            spec,
            SpawnOptions::default(),
            EventSink::Stream(out_tx),
        )?;
        Ok((session, out_rx))
    }

    fn spawn_inner(
        name: &str,
        spec: SpawnSpec,
        _opts: SpawnOptions,
        out_tx: EventSink,
    ) -> Result<Session, String> {
        let (cols, rows) = clamp_size(spec.cols, spec.rows);
        let (x, y) = console_dims(cols, rows);
        let size = COORD { X: x, Y: y };
        let mut prep = prepare(&spec).map_err(|e| format!("cannot start {}: {e}", spec.exec))?;
        let cwd_fallback = prep.cwd_fallback.take();
        let (side, k32) = apis();

        // Our own process creations are serialised: see "Handle inheritance race" above.
        let spawn_guard = crate::platform::spawn_lock();
        // Fall back to kernel32 only when the sideloaded CreatePseudoConsole itself fails.
        let console = match (side, k32) {
            (Some(s), fallback) => match open_console(*s, size) {
                Ok(c) => c,
                Err(e) => match fallback {
                    Some(k) => open_console(*k, size)
                        .map_err(|e2| format!("{e2} (sideloaded conpty: {e})"))?,
                    None => return Err(e),
                },
            },
            (None, Some(k)) => open_console(*k, size)?,
            (None, None) => {
                return Err("ConPTY is not available (needs Windows 10 1809 or newer)".into());
            }
        };
        let (process, job) =
            launch(&console, &mut prep).map_err(|e| format!("cannot start {}: {e}", spec.exec))?;
        drop(spawn_guard);

        // SAFETY: the process handle is open.
        let pid = unsafe { GetProcessId(process.raw()) };
        let Console {
            output_read,
            input_write,
            pcon,
            source,
        } = console;
        let read = move |buf: &mut BytesMut| read_step(output_read.raw(), buf);
        let write = move |data: &[u8]| -> std::io::Result<usize> {
            let len = data.len().min(u32::MAX as usize) as u32;
            let mut n: u32 = 0;
            // SAFETY: writing from a live slice into an open synchronous pipe handle. Closing the
            // pseudoconsole breaks the pipe, which makes a blocked WriteFile return.
            let ok = unsafe {
                WriteFile(
                    input_write.raw(),
                    data.as_ptr().cast(),
                    len,
                    &mut n,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(n as usize)
            }
        };
        super::announce_cwd_fallback(&out_tx, cwd_fallback.as_ref());
        let engine = win_pump::start_with_sink(
            name,
            WinOs { process, job },
            pid,
            pcon,
            read,
            write,
            Timing::DEFAULT,
            &win_pump::os_thread,
            out_tx,
        )?;
        let input_tx = engine.input_tx.clone();
        Ok(Session {
            engine,
            source,
            input_tx,
            cwd_fallback,
        })
    }

    /// The start folder that was asked for and could not be used (missing, not a folder, or not
    /// answering in time): the shell started in the next candidate instead. `None` when the
    /// folder was used or none was asked for.
    pub fn cwd_fallback(&self) -> Option<&super::CwdFallback> {
        self.cwd_fallback.as_ref()
    }

    /// Process id of the child.
    pub fn pid(&self) -> u32 {
        self.engine.pid()
    }

    /// The ConPTY implementation this session actually runs on.
    pub fn conpty_source(&self) -> ConptySource {
        self.source
    }

    /// The lifecycle state right now.
    pub fn state(&self) -> State {
        self.engine.state()
    }

    /// Queue input for the shell without blocking. Returns false if the queue is full or the session is gone.
    pub fn try_write(&self, data: Bytes) -> bool {
        self.engine.try_write(data)
    }

    /// Whether typed input is hidden by the terminal: ConPTY does not expose the console's echo
    /// mode of the child, so this is always unknown.
    pub fn input_hidden(&self) -> Option<bool> {
        None
    }

    /// Queue input, blocking the calling thread while the queue is full. Never call from an async executor thread.
    pub fn write_blocking(&self, data: Bytes) -> bool {
        self.engine.write_blocking(data)
    }

    /// Zero columns or rows are clamped to 1. An error once the session is over.
    pub fn resize(&self, cols: u16, rows: u16) -> Result<(), String> {
        self.engine.resize(cols, rows)
    }

    /// Close the session: close the pseudoconsole (the shell gets the console-close event),
    /// terminate the shell through its job after [`CLOSE_GRACE`](super::CLOSE_GRACE) if it is still alive, and deliver
    /// `Event::Exit(State::Closed)`. Safe to call more than once. A session whose child already
    /// exited keeps its real exit state.
    pub fn kill(&self) {
        self.engine.kill();
    }

    /// Like [`Session::kill`] but terminates the shell at once (shutdown). Console programs it started end
    /// when the console closes, which also happens when the application exits right after this call.
    pub fn kill_hard(&self) {
        self.engine.kill_hard();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The extracted Microsoft.Windows.Console.ConPTY package (see docs/windows-arm64.md), when the
    /// machine running the tests has one: `NEKOTERM_CONPTY_PKG=<extracted dir>`.
    fn pkg_file(rel: &str) -> Option<PathBuf> {
        let Some(dir) = std::env::var_os("NEKOTERM_CONPTY_PKG") else {
            println!("SKIPPED: NEKOTERM_CONPTY_PKG not set");
            return None;
        };
        let p = Path::new(&dir).join(rel);
        if p.is_file() {
            Some(p)
        } else {
            println!("SKIPPED: {} not present", p.display());
            None
        }
    }

    /// Minimal PE image: MZ, `e_lfanew`, "PE\0\0", `Machine`.
    fn fake_pe(machine: u16) -> Vec<u8> {
        let lfanew = 0x80usize;
        let mut b = vec![0u8; lfanew + 24];
        b[..2].copy_from_slice(b"MZ");
        b[0x3C..0x40].copy_from_slice(&(lfanew as u32).to_le_bytes());
        b[lfanew..lfanew + 4].copy_from_slice(b"PE\0\0");
        b[lfanew + 4..lfanew + 6].copy_from_slice(&machine.to_le_bytes());
        b
    }

    #[test]
    fn check_sideload_pair_synthetic() {
        use pe_machine::{MACHINE_ARM64, MACHINE_X64};
        let Some(native) = pe_machine::native_machine() else {
            return;
        };
        let foreign = if native == MACHINE_ARM64 {
            MACHINE_X64
        } else {
            MACHINE_ARM64
        };
        let dir = |dll: Option<u16>, exe: Option<u16>| {
            let d = tempfile::tempdir().unwrap();
            if let Some(m) = dll {
                std::fs::write(d.path().join("conpty.dll"), fake_pe(m)).unwrap();
            }
            if let Some(m) = exe {
                std::fs::write(d.path().join("OpenConsole.exe"), fake_pe(m)).unwrap();
            }
            d
        };
        let d = dir(Some(native), Some(native));
        assert_eq!(
            check_sideload_pair(d.path()),
            Ok(d.path().join("conpty.dll"))
        );
        assert!(check_sideload_pair(dir(Some(native), Some(foreign)).path()).is_err());
        assert!(check_sideload_pair(dir(Some(foreign), Some(native)).path()).is_err());
        assert!(check_sideload_pair(dir(Some(native), None).path()).is_err());
        assert!(check_sideload_pair(dir(None, Some(native)).path()).is_err());
        let d = dir(None, Some(native));
        std::fs::create_dir(d.path().join("conpty.dll")).unwrap();
        assert!(check_sideload_pair(d.path()).is_err());
    }

    #[test]
    fn package_files_have_expected_machines() {
        use pe_machine::{MACHINE_ARM64, MACHINE_X64, read_machine};
        for (rel, want) in [
            (r"runtimes\win-arm64\native\conpty.dll", MACHINE_ARM64),
            (r"runtimes\win-x64\native\conpty.dll", MACHINE_X64),
            (
                r"build\native\runtimes\arm64\OpenConsole.exe",
                MACHINE_ARM64,
            ),
            (r"build\native\runtimes\x64\OpenConsole.exe", MACHINE_X64),
        ] {
            let Some(p) = pkg_file(rel) else { continue };
            assert_eq!(read_machine(&p), Ok(want), "{rel}");
        }
    }

    /// Copies the given package files into a fresh dir as `conpty.dll` / `OpenConsole.exe`.
    fn stage(dll: &str, exe: &str) -> Option<tempfile::TempDir> {
        let (dll, exe) = (pkg_file(dll)?, pkg_file(exe)?);
        let d = tempfile::tempdir().ok()?;
        std::fs::copy(dll, d.path().join("conpty.dll")).ok()?;
        std::fs::copy(exe, d.path().join("OpenConsole.exe")).ok()?;
        Some(d)
    }

    const ARM_DLL: &str = r"runtimes\win-arm64\native\conpty.dll";
    const X64_DLL: &str = r"runtimes\win-x64\native\conpty.dll";
    const ARM_EXE: &str = r"build\native\runtimes\arm64\OpenConsole.exe";
    const X64_EXE: &str = r"build\native\runtimes\x64\OpenConsole.exe";

    #[test]
    fn mismatched_sideload_pairs_are_rejected() {
        let (native_dll, native_exe, other_dll, other_exe) = if cfg!(target_arch = "aarch64") {
            (ARM_DLL, ARM_EXE, X64_DLL, X64_EXE)
        } else {
            (X64_DLL, X64_EXE, ARM_DLL, ARM_EXE)
        };
        // Native conpty.dll with a foreign OpenConsole.exe (the case that used to pass), and the reverse.
        if let Some(d) = stage(native_dll, other_exe) {
            assert!(
                sideload_dll_in(d.path()).is_none(),
                "native dll + foreign OpenConsole.exe accepted"
            );
        }
        if let Some(d) = stage(other_dll, native_exe) {
            assert!(
                sideload_dll_in(d.path()).is_none(),
                "foreign dll + native OpenConsole.exe accepted"
            );
        }
        if let Some(d) = stage(native_dll, native_exe) {
            assert!(
                sideload_dll_in(d.path()).is_some(),
                "matching pair rejected"
            );
        }
    }

    /// A working directory over MAX_PATH makes CreateProcessW fail with error 267; the error must
    /// say why (the policy is off on the dev box, but the hint is worded for either state).
    #[test]
    fn overlong_working_directory_error_has_a_hint() {
        let tmp = tempfile::tempdir().unwrap();
        let mut dir = tmp.path().to_path_buf();
        while dir.as_os_str().len() < 300 {
            dir.push("a".repeat(40));
        }
        std::fs::create_dir_all(&dir).unwrap();
        let spec = SpawnSpec {
            exec: "cmd.exe".into(),
            args: vec!["/C".into(), "exit".into()],
            cwd: Some(dir.clone()),
            env: std::env::vars_os().collect(),
            cols: 80,
            rows: 24,
        };
        // Its console host must not disturb the leak checks of the stress tests.
        let _serial = super::close_tests::lock();
        let err = Session::spawn("t-longcwd", spec).err();
        if long_paths_enabled() {
            println!("SKIPPED: LongPathsEnabled is on, the spawn may succeed");
            return;
        }
        let err = err.unwrap_or_default();
        let n = std::os::windows::ffi::OsStrExt::encode_wide(dir.as_os_str()).count();
        assert!(err.contains("os error 267"), "{err}");
        assert!(
            err.contains(&format!("the working directory is {n} characters long")),
            "{err}"
        );
        assert!(err.contains("LongPathsEnabled"), "{err}");
    }

    /// A start folder that does not exist: the shell starts elsewhere, and the spawn says which
    /// folder it could not use (audit 4, F3). Before, the tab opened in the home folder with no
    /// word about it.
    #[test]
    fn spawn_reports_the_folder_it_could_not_use() {
        use crate::stream::{NoticeKind, SessionEvent};
        let missing = std::env::temp_dir().join("nekoterm-no-such-start-folder-f3");
        assert!(!missing.exists());
        let spec = |cwd: Option<PathBuf>| SpawnSpec {
            exec: "cmd.exe".into(),
            args: vec!["/C".into(), "exit".into()],
            cwd,
            env: std::env::vars_os().collect(),
            cols: 80,
            rows: 24,
        };
        // Its console host must not disturb the leak checks of the stress tests.
        let _serial = super::close_tests::lock();
        let (s, mut rx) =
            Session::spawn_stream("t-nocwd", spec(Some(missing.clone()))).expect("spawn");
        let fb = s.cwd_fallback().expect("the unused folder is reported");
        assert_eq!(fb.folder, missing);
        assert_eq!(fb.reason, crate::pty::DirCheck::NotDir);
        match rx.blocking_recv() {
            Some(SessionEvent::Notice(n)) => {
                assert_eq!(n.kind, NoticeKind::StartFolderUnavailable);
                assert!(n.text.contains("no-such-start-folder-f3"), "{}", n.text);
            }
            other => panic!("the first event is the notice, got {other:?}"),
        }
        // A folder that is there is used and nothing is reported; nor without a folder.
        let (ok, _rx) = Session::spawn("t-cwd", spec(Some(std::env::temp_dir()))).expect("spawn");
        assert!(ok.cwd_fallback().is_none());
        let (none, _rx) = Session::spawn("t-nocwd2", spec(None)).expect("spawn");
        assert!(none.cwd_fallback().is_none());
    }
}

#[cfg(test)]
#[path = "win_close_tests.rs"]
mod close_tests;

#[cfg(test)]
#[path = "win_stress_tests.rs"]
mod stress_tests;

#[cfg(test)]
#[path = "win_foreground_tests.rs"]
mod foreground_tests;
