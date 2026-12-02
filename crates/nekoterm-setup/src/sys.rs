//! Win32 calls the installer needs: dialogs, registry, shortcuts (IShellLinkW by hand: windows-sys has no
//! COM interfaces), known folders, process check, native CPU. Everything per user; nothing needs admin.

use std::ffi::{c_void, OsString};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};

use crate::running::{role, Role};
use windows_sys::core::GUID;
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
};
use windows_sys::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::LibraryLoader::SetDefaultDllDirectories;
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteKeyW, RegDeleteTreeW, RegDeleteValueW, RegGetValueW,
    RegOpenKeyExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_DWORD,
    REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ,
};
use windows_sys::Win32::System::Threading::{
    CreateProcessW, GetCurrentProcess, GetExitCodeProcess, IsWow64Process2, OpenProcess,
    OpenProcessToken, QueryFullProcessImageNameW, WaitForSingleObject, PROCESS_INFORMATION,
    PROCESS_QUERY_LIMITED_INFORMATION, STARTUPINFOW,
};
use windows_sys::Win32::UI::Shell::{
    FOLDERID_Desktop, FOLDERID_Programs, SHChangeNotify, SHGetKnownFolderPath, SHCNE_ASSOCCHANGED,
    SHCNF_IDLIST,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    MessageBoxW, IDYES, MB_DEFBUTTON2, MB_ICONERROR, MB_ICONINFORMATION, MB_ICONQUESTION, MB_OK,
    MB_SETFOREGROUND, MB_YESNO,
};

pub fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}
fn w(s: &str) -> Vec<u16> {
    wide(std::ffi::OsStr::new(s))
}

const TITLE: &str = "NekoTerm Setup";

/// Load DLLs only from System32 from now on, so a DLL planted next to this exe (Downloads, TEMP) is never loaded.
pub fn harden_dll_search() {
    // SAFETY: LOAD_LIBRARY_SEARCH_SYSTEM32 = 0x800; failure (very old Windows) is not fatal.
    unsafe {
        SetDefaultDllDirectories(0x0000_0800);
    }
}

/// Test hook (`/uitest=<ms>`): dialogs are replaced by a pause and a fixed answer, so the interactive code
/// paths can run unattended. 0 = off. Questions about installing or uninstalling are answered Yes, the rest No.
static UI_TEST_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub fn set_ui_test(ms: Option<u64>) {
    UI_TEST_MS.store(
        ms.map(|m| m.max(1)).unwrap_or(0),
        std::sync::atomic::Ordering::SeqCst,
    );
}
fn ui_test(text: &str) -> Option<bool> {
    let ms = UI_TEST_MS.load(std::sync::atomic::Ordering::SeqCst);
    if ms == 0 {
        return None;
    }
    let first = text.lines().next().unwrap_or("");
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(std::env::temp_dir().join("NekoTerm-Setup.log"))
        .and_then(|mut f| {
            use std::io::Write;
            writeln!(f, "[ui] {first}")
        })
        .ok();
    std::thread::sleep(std::time::Duration::from_millis(ms));
    Some(
        ["Install ", "Upgrade ", "Reinstall ", "Uninstall "]
            .iter()
            .any(|p| first.starts_with(p)),
    )
}

#[derive(Clone, Copy)]
pub enum Icon {
    Info,
    Error,
    Question,
}

fn msgbox(text: &str, icon: Icon, buttons: u32) -> i32 {
    let ic = match icon {
        Icon::Info => MB_ICONINFORMATION,
        Icon::Error => MB_ICONERROR,
        Icon::Question => MB_ICONQUESTION,
    };
    // SAFETY: both strings are NUL-terminated and outlive the call.
    unsafe {
        MessageBoxW(
            null_mut(),
            w(text).as_ptr(),
            w(TITLE).as_ptr(),
            ic | buttons | MB_SETFOREGROUND,
        )
    }
}
pub fn message(text: &str, icon: Icon) {
    if ui_test(text).is_some() {
        return;
    }
    msgbox(text, icon, MB_OK);
}
/// Yes/No; `default_no` makes No the default button.
pub fn ask(text: &str, default_no: bool) -> bool {
    if let Some(a) = ui_test(text) {
        return a;
    }
    msgbox(
        text,
        Icon::Question,
        MB_YESNO | if default_no { MB_DEFBUTTON2 } else { 0 },
    ) == IDYES
}

/// The machine's CPU, not this process's: "arm64" or "x64" (an x64 setup under emulation sees arm64).
pub fn native_arch() -> &'static str {
    let (mut proc_m, mut native_m) = (0u16, 0u16);
    // SAFETY: both out pointers are valid.
    let ok = unsafe { IsWow64Process2(GetCurrentProcess(), &mut proc_m, &mut native_m) };
    if ok == 0 {
        return if cfg!(target_arch = "aarch64") {
            "arm64"
        } else {
            "x64"
        };
    }
    match native_m {
        0xAA64 => "arm64",
        0x8664 => "x64",
        0 => {
            if cfg!(target_arch = "aarch64") {
                "arm64"
            } else {
                "x64"
            }
        }
        _ => "other",
    }
}

fn known_folder(id: &GUID) -> Option<PathBuf> {
    let mut p: *mut u16 = null_mut();
    // SAFETY: on success `p` is a CoTaskMem string that is freed below.
    unsafe {
        if SHGetKnownFolderPath(id, 0, null_mut(), &mut p) < 0 || p.is_null() {
            return None;
        }
        let mut n = 0;
        while *p.add(n) != 0 {
            n += 1;
        }
        let s = OsString::from_wide(std::slice::from_raw_parts(p, n));
        CoTaskMemFree(p as *const c_void);
        Some(PathBuf::from(s))
    }
}
pub fn start_menu_programs() -> Option<PathBuf> {
    known_folder(&FOLDERID_Programs)
}
pub fn desktop_dir() -> Option<PathBuf> {
    known_folder(&FOLDERID_Desktop)
}

// ---- processes ----

/// Lower-case, `\?\`-free, long-name form of a path (falls back to the text given when it cannot be resolved).
pub fn canon(p: &Path) -> String {
    let c = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let s = c.to_string_lossy().replace('/', "\\");
    let s = s.strip_prefix("\\\\?\\").unwrap_or(&s);
    s.trim_end_matches('\\').to_lowercase()
}

/// Processes named nekoterm.exe or OpenConsole.exe whose image lies inside `dir` (compared after resolving
/// both paths to their long form). A nekoterm.exe whose path cannot be read (access denied, as for another
/// user's process) counts as possibly running, like install.ps1 does; one that has already exited does not.
pub fn processes_running_from(dir: &Path) -> Vec<u32> {
    scan_running_from(dir)
        .into_iter()
        .map(|(pid, _)| pid)
        .collect()
}

/// The same processes with what each one is for: only `Role::Closable` ones may be sent a close request.
pub fn scan_running_from(dir: &Path) -> Vec<(u32, Role)> {
    let prefix = format!("{}\\", canon(dir));
    let mut hits = Vec::new();
    // SAFETY: plain ToolHelp enumeration; every handle opened here is closed.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return hits;
        }
        let mut e: PROCESSENTRY32W = std::mem::zeroed();
        e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut more = Process32FirstW(snap, &mut e) != 0;
        while more {
            let n = e
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(e.szExeFile.len());
            let name = String::from_utf16_lossy(&e.szExeFile[..n]).to_lowercase();
            let is_neko = name == "nekoterm.exe";
            if is_neko || name == "openconsole.exe" {
                let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, e.th32ProcessID);
                if h.is_null() {
                    // 5 = access denied: the process exists but is not ours to inspect.
                    if is_neko && GetLastError() == 5 {
                        hits.push((e.th32ProcessID, role(true, false)));
                    }
                } else {
                    let mut buf = [0u16; 1024];
                    let mut len = buf.len() as u32;
                    if QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len) != 0 {
                        let path = String::from_utf16_lossy(&buf[..len as usize]);
                        if canon(Path::new(&path)).starts_with(&prefix) {
                            hits.push((e.th32ProcessID, role(is_neko, true)));
                        }
                    } else if is_neko {
                        let mut code = 0u32;
                        if GetExitCodeProcess(h, &mut code) != 0 && code == 259 {
                            hits.push((e.th32ProcessID, role(true, false)));
                        }
                    }
                    CloseHandle(h);
                }
            }
            more = Process32NextW(snap, &mut e) != 0;
        }
        CloseHandle(snap);
    }
    hits
}

pub enum Wait {
    /// The process was running and has exited.
    Exited,
    /// No such process (already gone).
    NotRunning,
    /// Still running when the time ran out.
    TimedOut,
    /// The process exists but cannot be waited on (access denied, ...); carry on to the normal checks.
    Unwaitable(u32),
}

/// Waits up to `ms` milliseconds for process `pid` to exit.
pub fn wait_for_exit(pid: u32, ms: u32) -> Wait {
    const SYNCHRONIZE: u32 = 0x0010_0000;
    // SAFETY: the handle is closed before returning.
    unsafe {
        let mut h = OpenProcess(SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        let mut can_query = true;
        if h.is_null() && GetLastError() == 5 {
            // Access denied: try again with the wait right alone (then the image name cannot be checked).
            h = OpenProcess(SYNCHRONIZE, 0, pid);
            can_query = false;
        }
        if h.is_null() {
            return match GetLastError() {
                87 => Wait::NotRunning, // ERROR_INVALID_PARAMETER: no such pid
                e => Wait::Unwaitable(e),
            };
        }
        if can_query {
            // A pid can be reused by another program: only a nekoterm.exe is waited for.
            let mut buf = [0u16; 1024];
            let mut len = buf.len() as u32;
            if QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len) != 0 {
                let path = String::from_utf16_lossy(&buf[..len as usize]);
                let name = path.rsplit(['\\', '/']).next().unwrap_or("");
                if !name.eq_ignore_ascii_case("nekoterm.exe") {
                    CloseHandle(h);
                    return Wait::NotRunning;
                }
            }
        }
        let r = WaitForSingleObject(h, ms);
        CloseHandle(h);
        match r {
            WAIT_OBJECT_0 => Wait::Exited,
            WAIT_TIMEOUT => Wait::TimedOut,
            _ => Wait::Unwaitable(GetLastError()),
        }
    }
}

// ---- "NekoTerm is still running" ----

/// The question of `running::dialog`, with its own button labels (TaskDialogIndirect, found at run time: it
/// exists only with Common Controls v6, which `setup.manifest` asks for). Without it, a Yes/No box that
/// spells the two answers out. Closing the dialog or Esc is Cancel. In the `/uitest` mode nothing is shown
/// and the answer is Cancel, so a test can never close a running app.
pub fn ask_running(d: &crate::running::Dialog) -> crate::running::Answer {
    use crate::running::Answer;
    if ui_test(d.title).is_some() {
        return Answer::Cancel;
    }
    if let Some(primary) = task_dialog(d) {
        return if primary {
            Answer::Primary
        } else {
            Answer::Cancel
        };
    }
    let text = format!("{}\n\nYes: {}\nNo: {}", d.body, d.primary, d.cancel);
    let r = msgbox(&text, Icon::Question, MB_YESNO | MB_DEFBUTTON2);
    if r == IDYES {
        Answer::Primary
    } else {
        Answer::Cancel
    }
}

/// Some(true) = the first button, Some(false) = Cancel, None = no task dialog available.
fn task_dialog(d: &crate::running::Dialog) -> Option<bool> {
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    use windows_sys::Win32::UI::Controls::{
        TASKDIALOGCONFIG, TASKDIALOG_BUTTON, TDF_ALLOW_DIALOG_CANCELLATION,
    };
    type TaskDialogIndirectFn =
        unsafe extern "system" fn(*const TASKDIALOGCONFIG, *mut i32, *mut i32, *mut i32) -> i32;
    const ID_PRIMARY: i32 = 1001;
    const ID_CANCEL: i32 = 2; // IDCANCEL: Esc and the close box answer with it
    const TD_INFORMATION_ICON: usize = 0xFFFD; // MAKEINTRESOURCE(-3)
    let (title, body, primary, cancel) = (w(d.title), w(&d.body), w(d.primary), w(d.cancel));
    let buttons = [
        TASKDIALOG_BUTTON {
            nButtonID: ID_PRIMARY,
            pszButtonText: primary.as_ptr(),
        },
        TASKDIALOG_BUTTON {
            nButtonID: ID_CANCEL,
            pszButtonText: cancel.as_ptr(),
        },
    ];
    // SAFETY: comctl32 is a system DLL; the function is called with the signature documented for it, and the
    // config and every string and button it points at outlive the call.
    unsafe {
        let lib = LoadLibraryW(w("comctl32.dll").as_ptr());
        if lib.is_null() {
            return None;
        }
        let f = GetProcAddress(lib, c"TaskDialogIndirect".as_ptr().cast())?;
        let f: TaskDialogIndirectFn = std::mem::transmute(f);
        let mut cfg: TASKDIALOGCONFIG = std::mem::zeroed();
        cfg.cbSize = std::mem::size_of::<TASKDIALOGCONFIG>() as u32;
        cfg.dwFlags = TDF_ALLOW_DIALOG_CANCELLATION;
        cfg.pszWindowTitle = title.as_ptr();
        cfg.Anonymous1.pszMainIcon = TD_INFORMATION_ICON as *const u16;
        cfg.pszContent = body.as_ptr();
        cfg.cButtons = buttons.len() as u32;
        cfg.pButtons = buttons.as_ptr();
        cfg.nDefaultButton = ID_PRIMARY;
        let mut pressed = 0i32;
        if f(&cfg, &mut pressed, null_mut(), null_mut()) < 0 {
            return None;
        }
        Some(pressed == ID_PRIMARY)
    }
}

/// Posts WM_CLOSE to every top-level window of the given processes: the same request as the window's close
/// button, so the app asks its own questions (unsaved work, running sessions) and exits cleanly. Returns how
/// many windows were asked. Nothing is ended by force.
pub fn request_close(pids: &[u32]) -> usize {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowThreadProcessId, PostMessageW, WM_CLOSE,
    };
    struct Ctx<'a> {
        pids: &'a [u32],
        posted: usize,
    }
    unsafe extern "system" fn each(
        hwnd: windows_sys::Win32::Foundation::HWND,
        lparam: isize,
    ) -> i32 {
        // SAFETY: lparam is the address of the Ctx that lives for the whole EnumWindows call.
        let ctx = unsafe { &mut *(lparam as *mut Ctx) };
        let mut pid = 0u32;
        // SAFETY: a window handle from EnumWindows and a valid out pointer.
        unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
        if ctx.pids.contains(&pid) && unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) } != 0 {
            ctx.posted += 1;
        }
        1
    }
    let mut ctx = Ctx { pids, posted: 0 };
    // SAFETY: the callback only touches `ctx`, which outlives the call.
    unsafe {
        EnumWindows(Some(each), &mut ctx as *mut Ctx as isize);
    }
    ctx.posted
}

fn is_elevated() -> bool {
    // SAFETY: the token handle is closed; the out buffer is a TOKEN_ELEVATION and its size is given.
    unsafe {
        let mut tok = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok) == 0 {
            return false;
        }
        let mut el = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut n = 0u32;
        let ok = GetTokenInformation(
            tok,
            TokenElevation,
            &mut el as *mut TOKEN_ELEVATION as *mut c_void,
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut n,
        );
        CloseHandle(tok);
        ok != 0 && el.TokenIsElevated != 0
    }
}

/// Starts `exe` with no arguments, as the current user with the current (non-elevated) token, in `workdir`.
/// No handle is inherited (`bInheritHandles` false). Refuses when this process is elevated.
pub fn launch_unelevated(exe: &Path, workdir: &Path) -> Result<(), String> {
    if is_elevated() {
        return Err("Setup is running elevated; not starting NekoTerm from it".into());
    }
    let mut cmd = w(&format!("\"{}\"", exe.display()));
    let (app, wd) = (wide(exe.as_os_str()), wide(workdir.as_os_str()));
    // SAFETY: zeroed STARTUPINFOW/PROCESS_INFORMATION are valid initial values; strings are NUL-terminated and
    // `cmd` is writable as CreateProcessW requires; both returned handles are closed.
    unsafe {
        let mut si: STARTUPINFOW = std::mem::zeroed();
        si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
        let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
        let ok = CreateProcessW(
            app.as_ptr(),
            cmd.as_mut_ptr(),
            null(),
            null(),
            0,
            0,
            null(),
            wd.as_ptr(),
            &si,
            &mut pi,
        );
        if ok == 0 {
            return Err(format!(
                "cannot start {} (error {})",
                exe.display(),
                GetLastError()
            ));
        }
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
    }
    Ok(())
}

// ---- registry (HKCU only) ----

fn uninstall_subkey(name: &str) -> Vec<u16> {
    w(&format!(
        "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\{name}"
    ))
}

pub fn write_uninstall_entry(
    name: &str,
    strings: &[(&str, String)],
    dwords: &[(&str, u32)],
) -> Result<(), String> {
    let mut key: HKEY = null_mut();
    // SAFETY: valid NUL-terminated names, out pointer, and sizes in bytes; the key is closed.
    unsafe {
        let r = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            uninstall_subkey(name).as_ptr(),
            0,
            null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            null(),
            &mut key,
            null_mut(),
        );
        if r != 0 {
            return Err(format!(
                "cannot create the uninstall registry key (error {r})"
            ));
        }
        let mut res = Ok(());
        for (n, v) in strings {
            let d = w(v);
            let r = RegSetValueExW(
                key,
                w(n).as_ptr(),
                0,
                REG_SZ,
                d.as_ptr() as *const u8,
                (d.len() * 2) as u32,
            );
            if r != 0 {
                res = Err(format!("cannot write registry value {n} (error {r})"));
            }
        }
        for (n, v) in dwords {
            let r = RegSetValueExW(
                key,
                w(n).as_ptr(),
                0,
                REG_DWORD,
                v as *const u32 as *const u8,
                4,
            );
            if r != 0 {
                res = Err(format!("cannot write registry value {n} (error {r})"));
            }
        }
        RegCloseKey(key);
        res
    }
}

/// A string value of the uninstall entry `name` (HKCU). Any length: the size is asked first, and a
/// value that grows between the size and the read is read again (three reads at most).
pub fn read_uninstall_string(name: &str, value: &str) -> Option<String> {
    const ERROR_MORE_DATA: u32 = 234;
    let (key, value) = (uninstall_subkey(name), w(value));
    let get = |buf: *mut u16, size: &mut u32| -> u32 {
        // SAFETY: both names are NUL-terminated, and the buffer (or null with size 0) agrees with `size`.
        unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                value.as_ptr(),
                RRF_RT_REG_SZ,
                null_mut(),
                buf as *mut c_void,
                size,
            )
        }
    };
    let mut size = 0u32;
    if get(null_mut(), &mut size) != 0 {
        return None;
    }
    for _ in 0..3 {
        if size == 0 || size > 64 * 1024 {
            return None;
        }
        let mut buf = vec![0u16; (size as usize).div_ceil(2)];
        let mut got = (buf.len() * 2) as u32;
        match get(buf.as_mut_ptr(), &mut got) {
            0 => {
                let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
                return Some(String::from_utf16_lossy(&buf[..n]));
            }
            ERROR_MORE_DATA => size = got,
            _ => return None,
        }
    }
    None
}

pub fn delete_uninstall_entry(name: &str) -> bool {
    // SAFETY: valid NUL-terminated name. 2 = not found, which counts as gone.
    let r = unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, uninstall_subkey(name).as_ptr()) };
    r == 0 || r == 2
}

pub fn hkcu_key_exists(subkey: &str) -> bool {
    let mut key: HKEY = null_mut();
    // SAFETY: valid NUL-terminated subkey name and out HKEY; closed if opened.
    unsafe {
        let r = RegOpenKeyExW(HKEY_CURRENT_USER, w(subkey).as_ptr(), 0, KEY_READ, &mut key);
        if r == 0 {
            RegCloseKey(key);
            true
        } else {
            false
        }
    }
}

/// Read a REG_SZ or REG_EXPAND_SZ value under `HKCU\<subkey>`. Empty `value` reads `(Default)`.
pub fn read_hkcu_string(subkey: &str, value: &str) -> Option<String> {
    const ERROR_MORE_DATA: u32 = 234;
    let key_w = w(subkey);
    let val_w = (!value.is_empty()).then(|| w(value));
    let val_ptr = val_w.as_ref().map_or(null(), |v| v.as_ptr());
    let get = |buf: *mut u16, size: &mut u32| -> u32 {
        // SAFETY: both names are NUL-terminated (or null for `(Default)`), and the buffer agrees with `size`.
        unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                key_w.as_ptr(),
                val_ptr,
                RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ,
                null_mut(),
                buf as *mut c_void,
                size,
            )
        }
    };
    let mut size = 0u32;
    if get(null_mut(), &mut size) != 0 {
        return None;
    }
    for _ in 0..3 {
        if size == 0 || size > 64 * 1024 {
            return None;
        }
        let mut buf = vec![0u16; (size as usize).div_ceil(2)];
        let mut got = (buf.len() * 2) as u32;
        match get(buf.as_mut_ptr(), &mut got) {
            0 => {
                let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
                return Some(String::from_utf16_lossy(&buf[..n]));
            }
            ERROR_MORE_DATA => size = got,
            _ => return None,
        }
    }
    None
}

/// Create `HKCU\<subkey>` (including intermediate keys) and set REG_SZ values.
/// Empty value name sets `(Default)`.
pub fn write_hkcu_strings(subkey: &str, values: &[(&str, String)]) -> Result<(), String> {
    let mut key: HKEY = null_mut();
    // SAFETY: valid NUL-terminated names, out pointer, and sizes in bytes; key closed before returning.
    unsafe {
        let r = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            w(subkey).as_ptr(),
            0,
            null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            null(),
            &mut key,
            null_mut(),
        );
        if r != 0 {
            return Err(format!("cannot create HKCU\\{subkey} (error {r})"));
        }
        let mut res = Ok(());
        for (n, v) in values {
            let name_w = (!n.is_empty()).then(|| w(n));
            let name_ptr = name_w.as_ref().map_or(null(), |s| s.as_ptr());
            let d = w(v);
            let r = RegSetValueExW(
                key,
                name_ptr,
                0,
                REG_SZ,
                d.as_ptr() as *const u8,
                (d.len() * 2) as u32,
            );
            if r != 0 {
                res = Err(format!("cannot write HKCU\\{subkey}\\{n} (error {r})"));
            }
        }
        RegCloseKey(key);
        res
    }
}

/// Recursively delete `HKCU\<subkey>` and its subkeys. Missing keys count as gone.
pub fn delete_hkcu_tree(subkey: &str) -> bool {
    // SAFETY: valid NUL-terminated subkey name; 2 = not found, 3 = path not found.
    let r = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, w(subkey).as_ptr()) };
    matches!(r, 0 | 2 | 3)
}

/// Delete a single named value under `HKCU\<subkey>`. Missing key or value counts as gone.
pub fn delete_hkcu_value(subkey: &str, value: &str) -> bool {
    let mut key: HKEY = null_mut();
    // SAFETY: valid NUL-terminated names; key closed before returning.
    unsafe {
        let r = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            w(subkey).as_ptr(),
            0,
            KEY_WRITE,
            &mut key,
        );
        if matches!(r, 2 | 3) {
            return true;
        }
        if r != 0 {
            return false;
        }
        let del = RegDeleteValueW(key, w(value).as_ptr());
        RegCloseKey(key);
        matches!(del, 0 | 2)
    }
}

/// Delete `HKCU\<subkey>` only if it exists and is empty (best-effort cleanup for parent keys).
pub fn delete_hkcu_empty_key(subkey: &str) {
    // SAFETY: valid NUL-terminated name; RegDeleteKeyW fails harmlessly if subkeys remain.
    unsafe {
        let _ = RegDeleteKeyW(HKEY_CURRENT_USER, w(subkey).as_ptr());
    }
}

/// Notify Windows Explorer that protocol/shell associations changed.
pub fn notify_assoc_changed() {
    // SAFETY: standard Shell notification with null item pointers.
    unsafe {
        SHChangeNotify(SHCNE_ASSOCCHANGED as i32, SHCNF_IDLIST, null(), null());
    }
}

// ---- shortcuts ----

type Hr = i32;
type Fp = *const c_void;

#[repr(C)]
#[allow(dead_code)] // COM vtables list every slot so the offsets are right, used or not
struct ShellLinkVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> Hr,
    add_ref: Fp,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    get_path: unsafe extern "system" fn(*mut c_void, *mut u16, i32, *mut c_void, u32) -> Hr,
    get_id_list: Fp,
    set_id_list: Fp,
    get_description: Fp,
    set_description: unsafe extern "system" fn(*mut c_void, *const u16) -> Hr,
    get_working_directory: Fp,
    set_working_directory: unsafe extern "system" fn(*mut c_void, *const u16) -> Hr,
    get_arguments: Fp,
    set_arguments: Fp,
    get_hotkey: Fp,
    set_hotkey: Fp,
    get_show_cmd: Fp,
    set_show_cmd: Fp,
    get_icon_location: Fp,
    set_icon_location: unsafe extern "system" fn(*mut c_void, *const u16, i32) -> Hr,
    set_relative_path: Fp,
    resolve: Fp,
    set_path: unsafe extern "system" fn(*mut c_void, *const u16) -> Hr,
}

#[repr(C)]
#[allow(dead_code)]
struct PersistFileVtbl {
    query_interface: Fp,
    add_ref: Fp,
    release: Fp,
    get_class_id: Fp,
    is_dirty: Fp,
    load: unsafe extern "system" fn(*mut c_void, *const u16, u32) -> Hr,
    save: unsafe extern "system" fn(*mut c_void, *const u16, i32) -> Hr,
    save_completed: Fp,
    get_cur_file: Fp,
}

#[repr(C)]
struct Obj<T> {
    vtbl: *const T,
}

const CLSID_SHELL_LINK: GUID = GUID::from_u128(0x00021401_0000_0000_c000_000000000046);
const IID_ISHELL_LINK_W: GUID = GUID::from_u128(0x000214f9_0000_0000_c000_000000000046);
const IID_IPERSIST_FILE: GUID = GUID::from_u128(0x0000010b_0000_0000_c000_000000000046);

struct Link(*mut c_void);
impl Link {
    fn new() -> Result<Link, String> {
        let mut p: *mut c_void = null_mut();
        // COM is initialised once per process (this single thread); the process exit ends it.
        static COM: std::sync::Once = std::sync::Once::new();
        // SAFETY: plain initialisation of the calling thread.
        COM.call_once(|| unsafe {
            CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
        });
        // SAFETY: valid GUIDs and out pointer; the object is released in Drop.
        unsafe {
            let hr = CoCreateInstance(
                &CLSID_SHELL_LINK,
                null_mut(),
                CLSCTX_INPROC_SERVER,
                &IID_ISHELL_LINK_W,
                &mut p,
            );
            if hr < 0 || p.is_null() {
                return Err(format!(
                    "cannot create a shell link object (HRESULT 0x{:08X})",
                    hr as u32
                ));
            }
        }
        Ok(Link(p))
    }
    fn vt(&self) -> &ShellLinkVtbl {
        // SAFETY: self.0 is a live IShellLinkW, whose first field is its vtable pointer.
        unsafe { &*(*(self.0 as *const Obj<ShellLinkVtbl>)).vtbl }
    }
    /// Asks for IPersistFile and runs `f` on it.
    fn persist<R>(&self, f: impl FnOnce(*mut c_void, &PersistFileVtbl) -> R) -> Result<R, String> {
        let mut pf: *mut c_void = null_mut();
        // SAFETY: standard QueryInterface; the interface is released after use.
        unsafe {
            let hr = (self.vt().query_interface)(self.0, &IID_IPERSIST_FILE, &mut pf);
            if hr < 0 || pf.is_null() {
                return Err("shell link has no IPersistFile".into());
            }
            let vt = &*(*(pf as *const Obj<PersistFileVtbl>)).vtbl;
            let r = f(pf, vt);
            let rel: unsafe extern "system" fn(*mut c_void) -> u32 =
                std::mem::transmute(vt.release);
            rel(pf);
            Ok(r)
        }
    }
}
impl Drop for Link {
    fn drop(&mut self) {
        // SAFETY: releases the one reference taken in `new`.
        unsafe {
            (self.vt().release)(self.0);
        }
    }
}

pub fn create_shortcut(
    lnk: &Path,
    target: &Path,
    workdir: &Path,
    description: &str,
) -> Result<(), String> {
    let l = Link::new()?;
    let (t, wd, d, ic) = (
        wide(target.as_os_str()),
        wide(workdir.as_os_str()),
        w(description),
        wide(target.as_os_str()),
    );
    let lnk_w = wide(lnk.as_os_str());
    // SAFETY: valid NUL-terminated strings for each call.
    unsafe {
        let v = l.vt();
        let mut hr = (v.set_path)(l.0, t.as_ptr());
        if hr >= 0 {
            hr = (v.set_working_directory)(l.0, wd.as_ptr());
        }
        if hr >= 0 {
            hr = (v.set_description)(l.0, d.as_ptr());
        }
        if hr >= 0 {
            hr = (v.set_icon_location)(l.0, ic.as_ptr(), 0);
        }
        if hr < 0 {
            return Err(format!(
                "cannot set up the shortcut (HRESULT 0x{:08X})",
                hr as u32
            ));
        }
    }
    if let Some(p) = lnk.parent() {
        std::fs::create_dir_all(p).map_err(|e| format!("cannot create {}: {e}", p.display()))?;
    }
    let hr = l.persist(|pf, vt| unsafe { (vt.save)(pf, lnk_w.as_ptr(), 1) })?;
    if hr < 0 {
        return Err(format!(
            "cannot save {} (HRESULT 0x{:08X})",
            lnk.display(),
            hr as u32
        ));
    }
    Ok(())
}

pub fn shortcut_target(lnk: &Path) -> Option<PathBuf> {
    let l = Link::new().ok()?;
    let lnk_w = wide(lnk.as_os_str());
    let hr = l
        .persist(|pf, vt| unsafe { (vt.load)(pf, lnk_w.as_ptr(), 0) })
        .ok()?;
    if hr < 0 {
        return None;
    }
    let mut buf = [0u16; 1024];
    // SAFETY: buffer length matches; no find-data requested.
    let hr = unsafe { (l.vt().get_path)(l.0, buf.as_mut_ptr(), buf.len() as i32, null_mut(), 4) };
    if hr < 0 {
        return None;
    }
    let n = buf.iter().position(|&c| c == 0)?;
    Some(PathBuf::from(OsString::from_wide(&buf[..n])))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A throwaway uninstall entry (never `NekoTerm`), deleted when dropped.
    struct TempEntry(String);

    impl TempEntry {
        fn new(strings: &[(&str, String)], dwords: &[(&str, u32)]) -> TempEntry {
            static COUNTER: AtomicU32 = AtomicU32::new(0);
            let name = format!(
                "NekoTermTest-setup-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            );
            let guard = TempEntry(name.clone());
            write_uninstall_entry(&name, strings, dwords).expect("could not write the test entry");
            guard
        }
    }

    impl Drop for TempEntry {
        fn drop(&mut self) {
            delete_uninstall_entry(&self.0);
        }
    }

    #[test]
    fn an_uninstall_string_is_read_whole_whatever_its_length() {
        assert_eq!(read_uninstall_string("NekoTermTest-setup-none", "x"), None);
        let long = format!(r"C:\{}", "y".repeat(3000)); // more than the 1024 characters once read
        let short = r"C:\Users\a b\NekoTerm".to_string();
        let e = TempEntry::new(
            &[
                ("Long", long.clone()),
                ("Short", short.clone()),
                ("Empty", String::new()),
            ],
            &[("Number", 7)],
        );
        assert_eq!(read_uninstall_string(&e.0, "Long"), Some(long));
        assert_eq!(read_uninstall_string(&e.0, "Short"), Some(short));
        assert_eq!(read_uninstall_string(&e.0, "Empty"), Some(String::new()));
        assert_eq!(read_uninstall_string(&e.0, "Number"), None);
        assert_eq!(read_uninstall_string(&e.0, "Missing"), None);
    }

    #[test]
    fn hkcu_tree_and_value_helpers_round_trip_and_clean_up() {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let root = format!(
            "Software\\NekoTermTest-osreg-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        struct Guard(String);
        impl Drop for Guard {
            fn drop(&mut self) {
                delete_hkcu_tree(&self.0);
            }
        }
        let _guard = Guard(root.clone());

        let child = format!("{root}\\Capabilities\\URLAssociations");
        assert!(!hkcu_key_exists(&child));
        write_hkcu_strings(&root, &[("", "Root Default".into()), ("Keep", "1".into())])
            .expect("write root");
        write_hkcu_strings(
            &child,
            &[
                ("", "DefaultVal".into()),
                ("ssh", "NekoTerm.URL.ssh".into()),
            ],
        )
        .expect("write child");

        assert!(hkcu_key_exists(&root));
        assert!(hkcu_key_exists(&child));
        assert_eq!(read_hkcu_string(&root, ""), Some("Root Default".into()));
        assert_eq!(read_hkcu_string(&child, ""), Some("DefaultVal".into()));
        assert_eq!(
            read_hkcu_string(&child, "ssh"),
            Some("NekoTerm.URL.ssh".into())
        );

        assert!(delete_hkcu_value(&child, "ssh"));
        assert_eq!(read_hkcu_string(&child, "ssh"), None);
        assert!(delete_hkcu_value(&child, "missing"));

        assert!(delete_hkcu_tree(&format!("{root}\\Capabilities")));
        assert!(!hkcu_key_exists(&child));
        assert!(hkcu_key_exists(&root));
        assert_eq!(read_hkcu_string(&root, "Keep"), Some("1".into()));

        assert!(delete_hkcu_tree(&root));
        assert!(!hkcu_key_exists(&root));
    }
}
