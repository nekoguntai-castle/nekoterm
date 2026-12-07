//! Owned windows (a view in its own window stays above the terminal window) behind one seam.
//!
//! On Windows an *owned* top-level window is always drawn above its owner, is hidden when the
//! owner is minimised, and is destroyed with it; it is not above other applications. gpui 0.2.2
//! has no way to ask for one (its `WindowKind::Floating` is a normal window there), so the app
//! creates the view window as usual and then calls [`set_owner`] with both raw `HWND`s: the
//! Windows backend (`windows.rs`) sets `GWLP_HWNDPARENT`, which for a top-level window is its
//! owner. Because the owner's destruction takes the owned window with it, the app moves the
//! owner to another terminal window ([`set_owner`] again) before a terminal window closes.
//!
//! Every other OS uses `other.rs`: nothing to do there ([`SUPPORTED`] is false), the app relies
//! on `WindowKind::Floating` instead (X11 `WM_TRANSIENT_FOR`, Wayland `xdg_toplevel.set_parent`;
//! on macOS gpui gives it the normal window level). This module has no UI types: a handle is an
//! `isize`.

use std::io;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as os;

#[cfg(not(windows))]
mod other;
#[cfg(not(windows))]
use other as os;

/// Does this OS need (and get) [`set_owner`]?
pub const SUPPORTED: bool = cfg!(windows);

/// Make `owner` the owner of the top-level window `window` (both raw window handles). Errors:
/// a zero handle, a window made its own owner, or a handle that is not a window (InvalidInput),
/// or the system call failing. Elsewhere than Windows it does nothing and succeeds.
pub fn set_owner(window: isize, owner: isize) -> io::Result<()> {
    check(window, owner)?;
    os::set_owner(window, owner)
}

/// The owner of `window` as the system reports it (None: no owner, or not on Windows).
pub fn owner_of(window: isize) -> Option<isize> {
    os::owner_of(window)
}

/// Whether `window` is currently minimized (Windows `IsIconic`; false on non-Windows).
pub fn is_minimized(window: isize) -> bool {
    window != 0 && os::is_minimized(window)
}

/// The checks that need no system call.
fn check(window: isize, owner: isize) -> io::Result<()> {
    if window == 0 || owner == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "no window handle",
        ));
    }
    if window == owner {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a window cannot own itself",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_and_self_ownership_are_refused_before_any_system_call() {
        assert_eq!(
            set_owner(0, 5).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            set_owner(5, 0).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            set_owner(7, 7).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }
}
