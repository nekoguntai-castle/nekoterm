//! Windows audible bell backend via `nekoterm_core::platform::bell`.

pub(super) fn ring() {
    #[cfg(not(test))]
    nekoterm_core::platform::bell();
}

/// This system plays a sound for the audible bell.
pub(super) const HAS_SOUND: bool = true;
