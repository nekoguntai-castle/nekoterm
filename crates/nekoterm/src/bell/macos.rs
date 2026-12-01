//! macOS audible bell backend via AppKit `NSBeep`.

pub(super) fn ring() {
    #[cfg(not(test))]
    {
        unsafe extern "C" {
            fn NSBeep();
        }
        // SAFETY: gpui links AppKit on macOS; NSBeep takes no arguments.
        unsafe { NSBeep() };
    }
}
