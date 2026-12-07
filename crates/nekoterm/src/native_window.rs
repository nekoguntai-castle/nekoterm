//! The raw handle of a gpui window, for the platform calls that need one (window backdrop,
//! owned view windows). The one place that reads it, so no other module needs a `cfg`.

/// The window's `HWND` as an `isize` on Windows; None elsewhere, or when gpui cannot give it.
#[cfg(windows)]
pub fn hwnd_of(window: &gpui::Window) -> Option<isize> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match HasWindowHandle::window_handle(window).ok()?.as_raw() {
        RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
        _ => None,
    }
}

#[cfg(not(windows))]
pub fn hwnd_of(_window: &gpui::Window) -> Option<isize> {
    None
}

/// Whether the OS window is currently minimized (Windows `IsIconic`; false elsewhere).
pub fn is_minimized(window: &gpui::Window) -> bool {
    hwnd_of(window).is_some_and(nekoterm_core::platform::owned_window::is_minimized)
}
