//! Windows audible bell backend via `nekoterm_core::platform::bell`.

pub(super) fn ring() {
    #[cfg(not(test))]
    nekoterm_core::platform::bell();
}
