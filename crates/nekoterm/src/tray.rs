//! System tray integration for the GUI runtime (`nekoterm_core::platform::tray`).
//!
//! Spawns the OS tray handle off the GPUI main thread (no-op in tests, `--selftest`, or headless
//! environments without a tray host) and routes tray clicks/menu commands onto the GPUI main
//! thread via `window_hub`.

#[cfg(not(test))]
use futures::StreamExt;
use gpui::{App, Task};
#[cfg(not(test))]
use nekoterm_core::platform::tray::TrayEvent;
use nekoterm_core::platform::tray::TrayHandle;

/// Whether closing a window should hide/minimize it to the system tray instead of closing/quitting.
pub fn should_minimize_to_tray(
    setting_enabled: bool,
    tray_active: bool,
    is_quitting: bool,
) -> bool {
    setting_enabled && tray_active && !is_quitting
}

/// Live tray controller stored inside `AppRuntime`. Dropping it tears down the tray icon and task.
pub struct TrayController {
    _handle: TrayHandle,
    _task: Task<()>,
}

impl TrayController {
    /// Start the desktop system tray asynchronously off the GPUI main thread so blocking platform
    /// registration (such as Linux D-Bus `StatusNotifierWatcher`) never stalls startup.
    pub fn start_async(cx: &mut App, on_ready: impl FnOnce(Option<Self>, &mut App) + 'static) {
        #[cfg(test)]
        {
            let _ = (cx, on_ready);
        }
        #[cfg(not(test))]
        {
            if crate::window_hub::is_non_interactive(cx)
                || !nekoterm_core::platform::tray::SUPPORTED
            {
                return;
            }
            let (tx, mut rx) = futures::channel::mpsc::unbounded::<TrayEvent>();
            cx.spawn(async move |cx| {
                let handle = cx
                    .background_executor()
                    .spawn(async move {
                        TrayHandle::start(move |ev| {
                            let _ = tx.unbounded_send(ev);
                        })
                    })
                    .await;
                let _ = cx.update(|cx| {
                    let ctl = handle.map(|handle| {
                        let task = cx.spawn(async move |cx| {
                            while let Some(ev) = rx.next().await {
                                let ok = cx.update(|cx| match ev {
                                    TrayEvent::ToggleWindow => {
                                        crate::window_hub::toggle_main_window_from_tray(cx);
                                    }
                                    TrayEvent::ToggleVisor => {
                                        let _ = crate::window_hub::toggle_visor(cx);
                                    }
                                    TrayEvent::NewWindow => {
                                        let _ = crate::window_hub::open_new_window(Vec::new(), cx);
                                    }
                                    TrayEvent::Quit => {
                                        crate::window_hub::request_quit_from_tray(cx);
                                    }
                                });
                                if ok.is_err() {
                                    break;
                                }
                            }
                        });
                        Self {
                            _handle: handle,
                            _task: task,
                        }
                    });
                    on_ready(ctl, cx);
                });
            })
            .detach();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minimize_to_tray_only_triggers_when_enabled_active_and_not_quitting() {
        assert!(should_minimize_to_tray(true, true, false));
        assert!(!should_minimize_to_tray(false, true, false));
        assert!(!should_minimize_to_tray(true, false, false));
        assert!(!should_minimize_to_tray(true, true, true));
    }
}
