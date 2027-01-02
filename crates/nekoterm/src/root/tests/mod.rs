//! Unit and GPUI test suites for `Root` and its subsystems.

#[cfg(not(windows))]
pub(super) mod gpui;
#[cfg(not(windows))]
mod resilient;
mod subsystems;
mod unit;
