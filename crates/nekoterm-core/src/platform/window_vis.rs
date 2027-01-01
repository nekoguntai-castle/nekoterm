//! Per-OS native window visibility helpers (hide/show without destroying the OS window).
//!
//! Used by the drop-down visor and minimize-to-tray on platforms where hiding a window from the
//! taskbar/pager requires a native call (`ShowWindow(SW_HIDE / SW_SHOW)` on Windows).

/// Hide a native window by platform handle (`HWND` on Windows; no-op on other OSes).
#[cfg(windows)]
pub fn hide(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    use windows_sys::Win32::UI::WindowsAndMessaging::{SW_HIDE, ShowWindow};
    // SAFETY: `hwnd` is a non-null HWND supplied by the owning window.
    unsafe {
        ShowWindow(hwnd as _, SW_HIDE);
    }
}

/// Show and foreground a native window by platform handle (`HWND` on Windows; no-op on other OSes).
#[cfg(windows)]
pub fn show(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        IsIconic, SW_RESTORE, SW_SHOW, SetForegroundWindow, ShowWindow,
    };
    // SAFETY: `hwnd` is a non-null HWND supplied by the owning window.
    unsafe {
        let cmd = if IsIconic(hwnd as _) != 0 {
            SW_RESTORE
        } else {
            SW_SHOW
        };
        ShowWindow(hwnd as _, cmd);
        SetForegroundWindow(hwnd as _);
    }
}

#[cfg(not(windows))]
pub fn hide(_hwnd: isize) {}

#[cfg(not(windows))]
pub fn show(_hwnd: isize) {}
