//! The Mosh client.

mod crypto;
mod engine;
mod frame;
#[doc(hidden)]
pub mod fuzz;
mod render;
mod sync;
mod wire;

use super::MoshOptions;
use crate::stream::SessionPair;
use bytes::Bytes;
#[doc(hidden)]
pub use frame::fuzzing;

/// The screen the server describes, as states it may build on. The seam between the protocol and the screen.
pub(crate) trait RemoteScreen: Send {
    /// False: the base is not held, or the diff is malformed. Nothing changed; do not acknowledge.
    fn apply(&mut self, old: u64, new: u64, diff: &[u8]) -> bool;
    /// States below this are never used as a base again.
    fn throwaway(&mut self, below: u64);
    /// The newest state applied, which is what to acknowledge.
    fn newest(&self) -> u64;
    #[allow(dead_code)] // for local echo prediction, which does not exist yet
    fn echo_ack(&self) -> u64;
    /// The emulator was resized, so what it shows is no longer known: the next [`RemoteScreen::take_output`] repaints
    /// everything. Call it whenever the session's size changes.
    fn redraw(&mut self) {}
    /// Bytes that take the emulator from what it shows to the newest state. `None`: nothing to draw.
    /// Call it only when they can be delivered: afterwards they count as shown.
    fn take_output(&mut self) -> Option<Bytes>;
}

pub(super) fn connect(o: MoshOptions) -> SessionPair {
    let screen = frame::Screen::new(o.cols, o.rows);
    engine::spawn(o, screen)
}
