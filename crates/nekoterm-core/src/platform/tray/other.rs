//! No-op system tray stub for platforms without a native tray backend (e.g. macOS).

use super::EventSink;

pub const SUPPORTED: bool = false;

pub(super) struct Inner;

pub(super) fn start(_sink: EventSink) -> Option<Inner> {
    None
}
