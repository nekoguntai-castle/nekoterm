//! Windows backend: the owner of a top-level window is its `GWLP_HWNDPARENT`.

use std::io;

use windows_sys::Win32::Foundation::{GetLastError, HWND, SetLastError};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GW_OWNER, GWLP_HWNDPARENT, GetWindow, IsIconic, IsWindow, SetWindowLongPtrW,
};

fn hwnd(h: isize) -> HWND {
    h as HWND
}

pub(super) fn set_owner(window: isize, owner: isize) -> io::Result<()> {
    // SAFETY: IsWindow accepts any value and only reads it.
    let both = unsafe { IsWindow(hwnd(window)) != 0 && IsWindow(hwnd(owner)) != 0 };
    if !both {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a window handle",
        ));
    }
    // SetWindowLongPtrW returns the previous value, which is 0 for a window that had no owner:
    // the error is told apart by the last error, cleared first.
    // SAFETY: both handles are windows (checked above); GWLP_HWNDPARENT on a top-level window
    // sets its owner and takes a window handle as the value.
    let (prev, err) = unsafe {
        SetLastError(0);
        let prev = SetWindowLongPtrW(hwnd(window), GWLP_HWNDPARENT, owner);
        (prev, GetLastError())
    };
    if prev == 0 && err != 0 {
        return Err(io::Error::from_raw_os_error(err as i32));
    }
    Ok(())
}

pub(super) fn owner_of(window: isize) -> Option<isize> {
    // SAFETY: GetWindow accepts any handle and returns null for a bad one or no owner.
    let h = unsafe { GetWindow(hwnd(window), GW_OWNER) };
    (!h.is_null()).then_some(h as isize)
}

pub(super) fn is_minimized(window: isize) -> bool {
    let h = hwnd(window);
    // SAFETY: IsWindow / IsIconic accept any handle and only inspect window state.
    unsafe { IsWindow(h) != 0 && IsIconic(h) != 0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CW_USEDEFAULT, CreateWindowExW, DestroyWindow, WS_OVERLAPPEDWINDOW,
    };
    use windows_sys::w;

    /// A real top-level window that is never shown (nothing appears on screen).
    struct Hidden(HWND);

    impl Hidden {
        fn new() -> Self {
            // SAFETY: the predefined STATIC class needs no window procedure; no ShowWindow.
            let h = unsafe {
                CreateWindowExW(
                    0,
                    w!("STATIC"),
                    w!("nekoterm owned window test"),
                    WS_OVERLAPPEDWINDOW,
                    CW_USEDEFAULT,
                    CW_USEDEFAULT,
                    200,
                    100,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    GetModuleHandleW(std::ptr::null()),
                    std::ptr::null(),
                )
            };
            assert!(!h.is_null(), "CreateWindowExW failed");
            Hidden(h)
        }
        fn id(&self) -> isize {
            self.0 as isize
        }
        fn alive(&self) -> bool {
            // SAFETY: IsWindow only reads the value.
            unsafe { IsWindow(self.0) != 0 }
        }
    }

    impl Drop for Hidden {
        fn drop(&mut self) {
            if self.alive() {
                // SAFETY: the window was created by this thread.
                unsafe { DestroyWindow(self.0) };
            }
        }
    }

    #[test]
    fn set_owner_reads_back_and_can_move_to_another_owner() {
        let (a, b, view) = (Hidden::new(), Hidden::new(), Hidden::new());
        assert_eq!(super::super::owner_of(view.id()), None);
        super::super::set_owner(view.id(), a.id()).unwrap();
        assert_eq!(super::super::owner_of(view.id()), Some(a.id()));
        super::super::set_owner(view.id(), b.id()).unwrap();
        assert_eq!(super::super::owner_of(view.id()), Some(b.id()));
    }

    /// Why the app moves the owner before a terminal window closes: an owned window is destroyed
    /// with its owner.
    #[test]
    fn destroying_the_owner_takes_the_owned_window_with_it_unless_it_moved() {
        let (a, b, moved, kept) = (Hidden::new(), Hidden::new(), Hidden::new(), Hidden::new());
        super::super::set_owner(moved.id(), a.id()).unwrap();
        super::super::set_owner(kept.id(), a.id()).unwrap();
        super::super::set_owner(moved.id(), b.id()).unwrap();
        // SAFETY: created by this thread.
        unsafe { DestroyWindow(a.0) };
        assert!(!kept.alive());
        assert!(moved.alive());
        assert_eq!(super::super::owner_of(moved.id()), Some(b.id()));
    }

    #[test]
    fn a_handle_that_is_not_a_window_is_an_error() {
        let a = Hidden::new();
        let e = super::super::set_owner(0x7fff_fff1, a.id()).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        let e = super::super::set_owner(a.id(), 0x7fff_fff1).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
    }
}
