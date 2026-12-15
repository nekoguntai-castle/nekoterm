//! Non-Windows backend: no system backdrops.

use std::io;

use super::{Backdrop, Outcome};

pub(super) fn os_build() -> Option<u32> {
    None
}

pub(super) fn apply(_hwnd: isize, b: Backdrop) -> io::Result<Outcome> {
    if b == Backdrop::None {
        // Nothing was ever applied, so there is nothing to undo (matches `supported(None)`).
        return Ok(Outcome::Applied);
    }
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        super::ONLY_WINDOWS,
    ))
}

pub(super) fn reset_frame(_hwnd: isize) -> io::Result<()> {
    Ok(())
}

pub(super) fn transparency_enabled() -> Option<bool> {
    None
}
