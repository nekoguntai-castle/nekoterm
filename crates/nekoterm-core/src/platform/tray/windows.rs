//! Windows system tray via a hidden message-only window (`HWND_MESSAGE`), `Shell_NotifyIconW`,
//! and a native Win32 popup menu (`CreatePopupMenu` / `TrackPopupMenuEx`).

use super::{EventSink, TrayEvent};
use std::sync::mpsc;
use std::thread::JoinHandle;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, EndMenu, GWLP_USERDATA, GetCursorPos, GetMessageW, GetWindowLongPtrW,
    HWND_MESSAGE, IDI_APPLICATION, LoadIconW, MF_SEPARATOR, MF_STRING, MSG, PostMessageW,
    PostQuitMessage, RegisterClassW, SetForegroundWindow, SetWindowLongPtrW, TPM_NONOTIFY,
    TPM_RETURNCMD, TrackPopupMenuEx, TranslateMessage, UnregisterClassW, WM_CANCELMODE, WM_CLOSE,
    WM_DESTROY, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WM_USER, WNDCLASSW,
};

pub const SUPPORTED: bool = true;

const WM_TRAYICON: u32 = WM_USER + 1;
const TRAY_UID: u32 = 1;

const CMD_TOGGLE_WINDOW: usize = 1001;
const CMD_TOGGLE_VISOR: usize = 1002;
const CMD_NEW_WINDOW: usize = 1003;
const CMD_QUIT: usize = 1004;

struct TrayState {
    sink: EventSink,
    nid: NOTIFYICONDATAW,
}

pub(super) struct Inner {
    hwnd: isize,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if self.hwnd != 0 {
            // SAFETY: `self.hwnd` is the message-only window created on `self.thread`.
            // Dismiss any modal popup menu first so `WM_CLOSE` never deadlocks behind
            // `TrackPopupMenuEx`.
            unsafe {
                PostMessageW(self.hwnd as HWND, WM_CANCELMODE, 0, 0);
                PostMessageW(self.hwnd as HWND, WM_CLOSE, 0, 0);
            }
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn fill_tip(buf: &mut [u16; 128], text: &str) {
    buf.fill(0);
    for (dst, ch) in buf.iter_mut().take(127).zip(text.encode_utf16()) {
        *dst = ch;
    }
}

pub(super) fn start(sink: EventSink) -> Option<Inner> {
    let (ready_tx, ready_rx) = mpsc::channel::<Option<isize>>();
    let thread = std::thread::Builder::new()
        .name("nekoterm-tray".into())
        .spawn(move || run_tray_thread(sink, ready_tx))
        .ok()?;
    match ready_rx.recv() {
        Ok(Some(hwnd)) if hwnd != 0 => Some(Inner {
            hwnd,
            thread: Some(thread),
        }),
        _ => {
            let _ = thread.join();
            None
        }
    }
}

fn run_tray_thread(sink: EventSink, ready_tx: mpsc::Sender<Option<isize>>) {
    let class_name = wide_null("NekoTermTrayWindow");
    let window_name = wide_null("NekoTerm");
    // SAFETY: Win32 class registration, message-only window creation, and tray icon setup live
    // exclusively on this dedicated thread; the boxed `TrayState` pointer stored in
    // `GWLP_USERDATA` is removed and freed in `WM_DESTROY` before `PostQuitMessage(0)`.
    unsafe {
        let hinstance = GetModuleHandleW(std::ptr::null());
        let wc = WNDCLASSW {
            lpfnWndProc: Some(tray_wnd_proc),
            hInstance: hinstance,
            lpszClassName: class_name.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassW(&wc);

        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            window_name.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            std::ptr::null_mut(),
            hinstance,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            UnregisterClassW(class_name.as_ptr(), hinstance);
            let _ = ready_tx.send(None);
            return;
        }

        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = TRAY_UID;
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = WM_TRAYICON;
        nid.hIcon = LoadIconW(std::ptr::null_mut(), IDI_APPLICATION);
        fill_tip(&mut nid.szTip, "NekoTerm");

        if Shell_NotifyIconW(NIM_ADD, &nid) == 0 {
            DestroyWindow(hwnd);
            UnregisterClassW(class_name.as_ptr(), hinstance);
            let _ = ready_tx.send(None);
            return;
        }

        let state_ptr = Box::into_raw(Box::new(TrayState { sink, nid }));
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);

        let _ = ready_tx.send(Some(hwnd as isize));

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        // Defensive cleanup in case the message loop exited without `WM_DESTROY`.
        let leftover = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) as *mut TrayState;
        if !leftover.is_null() {
            let state = Box::from_raw(leftover);
            Shell_NotifyIconW(NIM_DELETE, &state.nid);
        }
        UnregisterClassW(class_name.as_ptr(), hinstance);
    }
}

unsafe fn show_context_menu(hwnd: HWND, sink: &EventSink) {
    // SAFETY: Caller ensures `hwnd` is a valid window owned by the current thread.
    unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return;
        }
        let l_toggle = wide_null("Show / Hide NekoTerm");
        let l_visor = wide_null("Toggle drop-down visor");
        let l_new = wide_null("New window");
        let l_quit = wide_null("Quit");

        AppendMenuW(menu, MF_STRING, CMD_TOGGLE_WINDOW, l_toggle.as_ptr());
        AppendMenuW(menu, MF_STRING, CMD_TOGGLE_VISOR, l_visor.as_ptr());
        AppendMenuW(menu, MF_STRING, CMD_NEW_WINDOW, l_new.as_ptr());
        AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
        AppendMenuW(menu, MF_STRING, CMD_QUIT, l_quit.as_ptr());

        let mut pt = POINT { x: 0, y: 0 };
        let _ = GetCursorPos(&mut pt);
        SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenuEx(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY,
            pt.x,
            pt.y,
            hwnd,
            std::ptr::null(),
        ) as usize;
        // Per Win32 KB135788, post `WM_NULL` right after `TrackPopupMenuEx` so clicking outside
        // the popup menu dismisses it reliably on subsequent invocations.
        PostMessageW(hwnd, WM_NULL, 0, 0);
        DestroyMenu(menu);

        let ev = match cmd {
            CMD_TOGGLE_WINDOW => Some(TrayEvent::ToggleWindow),
            CMD_TOGGLE_VISOR => Some(TrayEvent::ToggleVisor),
            CMD_NEW_WINDOW => Some(TrayEvent::NewWindow),
            CMD_QUIT => Some(TrayEvent::Quit),
            _ => None,
        };
        if let Some(ev) = ev {
            (sink)(ev);
        }
    }
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: Standard Win32 window procedure; `GWLP_USERDATA` points to our boxed `TrayState`
    // until `WM_DESTROY` clears and drops it.
    unsafe {
        match msg {
            WM_TRAYICON => {
                let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const TrayState;
                if !ptr.is_null() {
                    let sink = &(*ptr).sink;
                    let event_code = (lparam & 0xffff) as u32;
                    if event_code == WM_LBUTTONUP {
                        (sink)(TrayEvent::ToggleWindow);
                    } else if event_code == WM_RBUTTONUP {
                        show_context_menu(hwnd, sink);
                    }
                }
                0
            }
            WM_CANCELMODE => {
                EndMenu();
                0
            }
            WM_CLOSE => {
                EndMenu();
                DestroyWindow(hwnd);
                0
            }
            WM_DESTROY => {
                let ptr = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) as *mut TrayState;
                if !ptr.is_null() {
                    let state = Box::from_raw(ptr);
                    Shell_NotifyIconW(NIM_DELETE, &state.nid);
                }
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}
