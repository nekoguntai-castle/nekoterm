//! Unit and GPUI test suites for `Root` and its subsystems.

#[cfg(not(windows))]
pub(super) mod gpui;
mod subsystems;
mod unit;
