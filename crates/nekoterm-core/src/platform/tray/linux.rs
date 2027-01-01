//! Linux system tray via `org.kde.StatusNotifierItem` on the D-Bus session bus.
//!
//! Degrades gracefully to `None` when no session bus or `org.kde.StatusNotifierWatcher` is
//! running (for example headless CI / Xvfb), never blocking or panicking.

use super::{EventSink, TrayEvent};
use std::sync::atomic::{AtomicU64, Ordering};

pub const SUPPORTED: bool = true;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

struct StatusNotifierItem {
    sink: EventSink,
}

#[zbus::interface(name = "org.kde.StatusNotifierItem")]
impl StatusNotifierItem {
    #[zbus(property)]
    fn category(&self) -> &'static str {
        "ApplicationStatus"
    }

    #[zbus(property)]
    fn id(&self) -> &'static str {
        "nekoterm"
    }

    #[zbus(property)]
    fn title(&self) -> &'static str {
        "NekoTerm"
    }

    #[zbus(property)]
    fn status(&self) -> &'static str {
        "Active"
    }

    #[zbus(property)]
    fn icon_name(&self) -> &'static str {
        "nekoterm"
    }

    #[zbus(property)]
    fn item_is_menu(&self) -> bool {
        false
    }

    fn activate(&self, _x: i32, _y: i32) {
        (self.sink)(TrayEvent::ToggleWindow);
    }

    fn secondary_activate(&self, _x: i32, _y: i32) {
        (self.sink)(TrayEvent::ToggleVisor);
    }

    fn context_menu(&self, _x: i32, _y: i32) {
        (self.sink)(TrayEvent::ToggleWindow);
    }

    fn scroll(&self, _delta: i32, _orientation: &str) {}
}

pub(super) struct Inner {
    _conn: zbus::blocking::Connection,
}

pub(super) fn start(sink: EventSink) -> Option<Inner> {
    // Fast bail-out if there is no session bus environment (headless CI / containers).
    if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none()
        && std::env::var_os("XDG_RUNTIME_DIR").is_none()
    {
        return None;
    }

    let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let bus_name = format!("org.kde.StatusNotifierItem-{}-{seq}", std::process::id());
    let sni = StatusNotifierItem { sink };

    let conn = zbus::blocking::connection::Builder::session()
        .ok()?
        .method_timeout(std::time::Duration::from_secs(2))
        .name(bus_name.as_str())
        .ok()?
        .serve_at("/StatusNotifierItem", sni)
        .ok()?
        .build()
        .ok()?;

    let watcher = zbus::blocking::Proxy::new(
        &conn,
        "org.kde.StatusNotifierWatcher",
        "/StatusNotifierWatcher",
        "org.kde.StatusNotifierWatcher",
    )
    .ok()?;

    let flags = zbus::proxy::MethodFlags::NoAutoStart.into();
    let registered: zbus::Result<Option<()>> =
        watcher.call_with_flags("RegisterStatusNotifierItem", flags, &(bus_name.as_str(),));
    if registered.is_err() {
        return None;
    }

    Some(Inner { _conn: conn })
}
