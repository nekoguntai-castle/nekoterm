//! Fallback audible bell backend on platforms without a native alert sound call.

pub(super) fn ring() {}

/// No sound here: the audible bell flashes instead.
pub(super) const HAS_SOUND: bool = false;
