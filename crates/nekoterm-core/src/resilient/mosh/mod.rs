//! The Mosh client.

#[allow(dead_code)] // until the engine is built
mod frame;
mod render;

use super::MoshOptions;
use crate::stream::{SessionKind, SessionPair, failed};
use bytes::Bytes;
#[doc(hidden)]
pub use frame::fuzzing;

/// The screen the server describes, as states it may build on. The seam between the protocol and the screen.
#[allow(dead_code)] // until the engine is built
pub(crate) trait RemoteScreen: Send {
    /// False: the base is not held, or the diff is malformed. Nothing changed; do not acknowledge.
    fn apply(&mut self, old: u64, new: u64, diff: &[u8]) -> bool;
    /// States below this are never used as a base again.
    fn throwaway(&mut self, below: u64);
    /// The newest state applied, which is what to acknowledge.
    fn newest(&self) -> u64;
    fn echo_ack(&self) -> u64;
    /// The emulator was resized, so what it shows is no longer known: the next [`RemoteScreen::take_output`] repaints
    /// everything. Call it whenever the session's size changes.
    fn redraw(&mut self) {}
    /// Bytes that take the emulator from what it shows to the newest state. `None`: nothing to draw.
    /// Call it only when they can be delivered: afterwards they count as shown.
    fn take_output(&mut self) -> Option<Bytes>;
}

pub(super) fn connect(_o: MoshOptions) -> SessionPair {
    failed(SessionKind::Mosh, "Mosh sessions are not built yet")
}
