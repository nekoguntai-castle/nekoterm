//! Platform seam for the desktop system tray (notification area).
//!
//! * Windows (`windows.rs`): hidden message-only window (`HWND_MESSAGE`) + `Shell_NotifyIconW`
//!   + native Win32 popup menu.
//! * Linux (`linux.rs`): `org.kde.StatusNotifierItem` over the session D-Bus (`zbus`). Degrades
//!   gracefully to `None` when no session bus or `StatusNotifierWatcher` is present (e.g. headless
//!   CI / Xvfb).
//! * macOS / other (`other.rs`): clean no-op stub (`SUPPORTED = false`).

use std::sync::Arc;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as backend;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as backend;

#[cfg(not(any(target_os = "linux", windows)))]
mod other;
#[cfg(not(any(target_os = "linux", windows)))]
use other as backend;

/// Whether this OS has a system tray backend compiled in.
pub const SUPPORTED: bool = backend::SUPPORTED;

/// User action triggered from the system tray icon or its context menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayEvent {
    ToggleWindow,
    ToggleVisor,
    NewWindow,
    Quit,
}

/// Callback type for tray events (invoked from the tray's background thread).
pub(crate) type EventSink = Arc<dyn Fn(TrayEvent) + Send + Sync + 'static>;

/// Live handle to the platform system tray icon. Dropping it removes the icon and cleans up
/// platform resources.
pub struct TrayHandle {
    _inner: backend::Inner,
}

impl TrayHandle {
    /// Start the system tray icon, forwarding user interactions to `on_event`.
    /// Returns `None` if the platform does not support a tray or no tray host is available.
    pub fn start(on_event: impl Fn(TrayEvent) + Send + Sync + 'static) -> Option<Self> {
        let sink: EventSink = Arc::new(on_event);
        backend::start(sink).map(|inner| Self { _inner: inner })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_event_variants_are_distinct() {
        let all = [
            TrayEvent::ToggleWindow,
            TrayEvent::ToggleVisor,
            TrayEvent::NewWindow,
            TrayEvent::Quit,
        ];
        for (i, a) in all.iter().enumerate() {
            for (j, b) in all.iter().enumerate() {
                assert_eq!(a == b, i == j);
            }
        }
    }
}
