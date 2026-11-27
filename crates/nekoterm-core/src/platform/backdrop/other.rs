//! Non-Windows backend: no system backdrops.

use std::io;

use super::Backdrop;

pub(super) fn os_build() -> Option<u32> {
    None
}

pub(super) fn apply(_hwnd: isize, _b: Backdrop) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        super::ONLY_WINDOWS,
    ))
}
