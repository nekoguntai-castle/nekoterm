//! The Mosh client.

mod crypto;
mod engine;
mod latest;
mod sync;
mod wire;

use super::MoshOptions;
use crate::stream::{SessionKind, SessionPair, failed};
use bytes::Bytes;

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
    /// Bytes that take the emulator from what it shows to the newest state. `None`: nothing to draw.
    /// Call it only when they can be delivered: afterwards they count as shown.
    fn take_output(&mut self) -> Option<Bytes>;
}

pub(super) fn connect(_o: MoshOptions) -> SessionPair {
    failed(SessionKind::Mosh, "Mosh sessions are not built yet")
}

/// A session with the [`latest`] screen in place of the real one: how the protocol is tested against a real server.
#[doc(hidden)]
pub fn connect_latest_only(o: MoshOptions) -> SessionPair {
    engine::spawn(o, latest::Latest::default())
}
