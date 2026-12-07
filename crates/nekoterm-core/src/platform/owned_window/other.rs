//! Non-Windows backend: no owned windows; the app uses `WindowKind::Floating` instead.

use std::io;

pub(super) fn set_owner(_window: isize, _owner: isize) -> io::Result<()> {
    Ok(())
}

pub(super) fn owner_of(_window: isize) -> Option<isize> {
    None
}

pub(super) fn is_minimized(_window: isize) -> bool {
    false
}
