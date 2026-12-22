//! Live MCP bridge runtime and read-only workspace dispatcher for the running NekoTerm GUI.
//!
//! Security invariants:
//! * Disabled (`BridgeMode::Off`) by default; the setting `ui.mcp_bridge_mode` is machine-local
//!   and never exported or synced.
//! * Never binds a listener in temporary data folders, `--selftest`, or unrelated unit tests.
//! * Private tabs and Private panes are strictly invisible: omitted from `list_panes` and answered
//!   with the same `pane_not_found` error as non-existent IDs on `read_pane_output` /
//!   `read_last_command`.
//! * Panes with hidden input (password prompts or active app prompts) refuse output reads with
//!   `hidden_input`.

use crate::app;
use crate::pane_origin::{LocalOrigin, RestoreTarget};
use crate::window_hub::{self, AppRuntime, StorePhase};
use futures::StreamExt;
use gpui::{App, BorrowAppContext, Task};
use nekoterm_ipc::mcp_bridge::{
    BridgeError, BridgeErrorCode, BridgeMode, BridgePush, BridgeRequest, BridgeResponse,
    BridgeServer, BridgeStatus, IncomingRequest, PaneSummary,
};
use nekoterm_store::settings::AppSettings;

/// Machine-local setting key controlling the live MCP bridge (`"off"` or `"read"`).
pub const MCP_BRIDGE_MODE_KEY: &str = nekoterm_store::settings_registry::MCP_BRIDGE_MODE_KEY;

pub const DEFAULT_READ_MAX_LINES: usize = 200;
pub const HARD_READ_MAX_LINES: usize = 5000;
pub const DEFAULT_READ_MAX_BYTES: usize = 65_536;
pub const HARD_READ_MAX_BYTES: usize = nekoterm_core::mcp::MAX_MCP_TOOL_OUTPUT_BYTES;

/// Read the effective live MCP bridge mode from settings (absent or unrecognized -> `Off`).
pub fn bridge_mode(settings: &AppSettings) -> BridgeMode {
    settings
        .extra
        .get(MCP_BRIDGE_MODE_KEY)
        .and_then(|v| v.as_str())
        .map_or(BridgeMode::Off, BridgeMode::from_setting_str)
}

/// Clamp `max_lines` for `read_pane_output` to `1..=HARD_READ_MAX_LINES` (default `200`).
pub fn clamp_max_lines(requested: Option<usize>) -> usize {
    requested
        .unwrap_or(DEFAULT_READ_MAX_LINES)
        .clamp(1, HARD_READ_MAX_LINES)
}

/// Clamp `max_bytes` for output reads to `1..=HARD_READ_MAX_BYTES` (default `64 KiB`, hard cap
/// `256 KiB`).
pub fn clamp_max_bytes(requested: Option<usize>) -> usize {
    requested
        .unwrap_or(DEFAULT_READ_MAX_BYTES)
        .clamp(1, HARD_READ_MAX_BYTES)
}

/// Map a local pane's [`LocalOrigin`] to the protocol string reported by `list_panes`.
pub fn classify_local_protocol(origin: &LocalOrigin) -> &'static str {
    match origin {
        LocalOrigin::Container { .. } => "container",
        LocalOrigin::Discovered {
            target: RestoreTarget::Wsl { .. },
            ..
        } => "wsl",
        LocalOrigin::ShellProfile { id, .. } if id.starts_with("wsl:") => "wsl",
        _ => "local",
    }
}

/// Pure request gate checked before dispatching any live bridge call.
pub fn preflight_request(mode: BridgeMode, quitting: bool) -> Result<(), BridgeError> {
    if quitting {
        return Err(BridgeError::new(
            BridgeErrorCode::NotConnected,
            "NekoTerm is quitting.",
        ));
    }
    if mode == BridgeMode::Off {
        return Err(BridgeError::new(
            BridgeErrorCode::BridgeDisabled,
            "Live MCP bridge is disabled in Settings.",
        ));
    }
    Ok(())
}

/// Live bridge listener state owned by [`AppRuntime`].
#[derive(Default)]
pub struct BridgeRuntime {
    mode: BridgeMode,
    server: Option<BridgeServer>,
    task: Option<Task<()>>,
}

impl BridgeRuntime {
    pub fn stop(&mut self, reason: &str) {
        if let Some(server) = self.server.take() {
            let reason = reason.to_string();
            // Teardown broadcasts Revoked, shuts down active client sockets, and joins the accept
            // thread. Run it off the GPUI UI thread so slow/stalled peers never stall rendering.
            // `Listener::drop` verifies file/inode identity before unlinking, so an immediate
            // restart cannot have its handoff file or socket removed by this background teardown.
            let _ = std::thread::Builder::new()
                .name("mcp-bridge-stop".into())
                .spawn(move || {
                    server.broadcast(BridgePush::Revoked { reason });
                    server.disconnect_all();
                    drop(server);
                });
        }
        self.task = None;
        self.mode = BridgeMode::Off;
    }
}

impl Drop for BridgeRuntime {
    fn drop(&mut self) {
        self.stop("NekoTerm window closed.");
    }
}

/// Reconcile the live MCP bridge listener with current settings and runtime mode.
pub fn sync_from_runtime(cx: &mut App) {
    let Some((desired, allowed)) = cx.try_global::<AppRuntime>().map(|rt| {
        let ready_real = matches!(
            rt.store_phase,
            StorePhase::Ready {
                temporary: false,
                ..
            }
        );
        let allowed = !cfg!(test) && !rt.non_interactive && !app::is_temporary(cx) && ready_real;
        (bridge_mode(&rt.settings), allowed)
    }) else {
        return;
    };

    if !allowed || desired == BridgeMode::Off {
        cx.update_global::<AppRuntime, _>(|rt, _| {
            rt.mcp_bridge.stop("Live MCP bridge disabled in Settings.");
        });
        return;
    }

    let already_running = cx.update_global::<AppRuntime, _>(|rt, _| {
        if let Some(server) = &rt.mcp_bridge.server {
            if rt.mcp_bridge.mode != desired {
                rt.mcp_bridge.mode = desired;
                server.broadcast(BridgePush::ToolsChanged { mode: desired });
            }
            true
        } else {
            false
        }
    });
    if already_running {
        return;
    }

    let dir = match nekoterm_store::default_data_dir() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("nekoterm: could not locate data folder for live MCP bridge: {e}");
            return;
        }
    };

    match BridgeServer::start(&dir) {
        Ok((server, mut rx)) => {
            let task = cx.spawn(async move |cx| {
                while let Some(req) = rx.next().await {
                    let ok = cx.update(|cx| handle_incoming_request(req, cx));
                    if ok.is_err() {
                        break;
                    }
                }
            });
            cx.update_global::<AppRuntime, _>(|rt, _| {
                rt.mcp_bridge.mode = desired;
                rt.mcp_bridge.server = Some(server);
                rt.mcp_bridge.task = Some(task);
            });
        }
        Err(e) => {
            eprintln!("nekoterm: could not start live MCP bridge: {e}");
        }
    }
}

/// Stop the live MCP bridge immediately (called when quitting the application).
pub fn stop_bridge(cx: &mut App) {
    if cx.try_global::<AppRuntime>().is_some() {
        cx.update_global::<AppRuntime, _>(|rt, _| {
            rt.mcp_bridge.stop("NekoTerm is quitting.");
        });
    }
}

fn handle_incoming_request(incoming: IncomingRequest, cx: &mut App) {
    let mode = cx
        .try_global::<AppRuntime>()
        .map_or(BridgeMode::Off, |rt| bridge_mode(&rt.settings));
    if let Err(err) = preflight_request(mode, window_hub::is_quitting(cx)) {
        incoming.respond(BridgeResponse::Error(err));
        return;
    }

    let resp = match incoming.request {
        BridgeRequest::GetStatus => BridgeResponse::Status(BridgeStatus {
            live_connected: true,
            mode,
            capabilities: vec!["offline_metadata".into(), "live_read".into()],
        }),
        BridgeRequest::ListPanes => {
            let mut panes: Vec<PaneSummary> = Vec::new();
            for (win_id, _handle, weak_root) in window_hub::live_roots(cx) {
                let win_num = window_hub::window_number(win_id, cx);
                if let Some(root) = weak_root.upgrade() {
                    panes.extend(root.read(cx).mcp_list_panes(win_num, cx));
                }
            }
            BridgeResponse::Panes { panes }
        }
        BridgeRequest::ReadPaneOutput {
            pane_id,
            max_lines,
            max_bytes,
            raw_ansi,
        } => {
            let mut found = None;
            for (_win_id, _handle, weak_root) in window_hub::live_roots(cx) {
                if let Some(root) = weak_root.upgrade()
                    && let Some(res) = root
                        .read(cx)
                        .mcp_read_pane_output(pane_id, max_lines, max_bytes, raw_ansi, cx)
                {
                    found = Some(res);
                    break;
                }
            }
            match found {
                Some(Ok(out)) => BridgeResponse::PaneOutput(out),
                Some(Err(err)) => BridgeResponse::Error(err),
                None => BridgeResponse::Error(BridgeError::new(
                    BridgeErrorCode::PaneNotFound,
                    "Pane not found.",
                )),
            }
        }
        BridgeRequest::ReadLastCommand {
            pane_id,
            max_bytes,
            raw_ansi,
        } => {
            let mut found = None;
            for (_win_id, _handle, weak_root) in window_hub::live_roots(cx) {
                if let Some(root) = weak_root.upgrade()
                    && let Some(res) = root
                        .read(cx)
                        .mcp_read_last_command(pane_id, max_bytes, raw_ansi, cx)
                {
                    found = Some(res);
                    break;
                }
            }
            match found {
                Some(Ok(out)) => BridgeResponse::LastCommand(out),
                Some(Err(err)) => BridgeResponse::Error(err),
                None => BridgeResponse::Error(BridgeError::new(
                    BridgeErrorCode::PaneNotFound,
                    "Pane not found.",
                )),
            }
        }
    };
    incoming.respond(resp);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bridge_mode_defaults_to_off_and_rejects_unknown_values() {
        let mut s = AppSettings::default();
        assert_eq!(bridge_mode(&s), BridgeMode::Off);
        s.extra.insert(MCP_BRIDGE_MODE_KEY.into(), "read".into());
        assert_eq!(bridge_mode(&s), BridgeMode::Read);
        s.extra.insert(MCP_BRIDGE_MODE_KEY.into(), "act".into());
        assert_eq!(bridge_mode(&s), BridgeMode::Off);
        s.extra.insert(MCP_BRIDGE_MODE_KEY.into(), "off".into());
        assert_eq!(bridge_mode(&s), BridgeMode::Off);
    }

    #[test]
    fn read_bounds_are_clamped_to_hard_limits() {
        assert_eq!(clamp_max_lines(None), DEFAULT_READ_MAX_LINES);
        assert_eq!(clamp_max_lines(Some(0)), 1);
        assert_eq!(clamp_max_lines(Some(999_999)), HARD_READ_MAX_LINES);
        assert_eq!(clamp_max_bytes(None), DEFAULT_READ_MAX_BYTES);
        assert_eq!(clamp_max_bytes(Some(0)), 1);
        assert_eq!(clamp_max_bytes(Some(10_000_000)), HARD_READ_MAX_BYTES);
    }

    #[test]
    fn local_origin_maps_to_expected_protocol_labels() {
        assert_eq!(classify_local_protocol(&LocalOrigin::DefaultShell), "local");
        assert_eq!(
            classify_local_protocol(&LocalOrigin::ShellProfile {
                id: "pwsh".into(),
                name: "PowerShell".into(),
            }),
            "local"
        );
        assert_eq!(
            classify_local_protocol(&LocalOrigin::ShellProfile {
                id: "wsl:Ubuntu".into(),
                name: "Ubuntu".into(),
            }),
            "wsl"
        );
        assert_eq!(
            classify_local_protocol(&LocalOrigin::Discovered {
                target: RestoreTarget::Wsl {
                    name: "Debian".into(),
                },
                title: "Debian".into(),
            }),
            "wsl"
        );
        assert_eq!(
            classify_local_protocol(&LocalOrigin::Container {
                target: RestoreTarget::Docker {
                    context: None,
                    name: "web".into(),
                    shell: "/bin/sh".into(),
                },
                title: "web".into(),
            }),
            "container"
        );
    }

    #[test]
    fn preflight_refuses_requests_when_quitting_or_disabled() {
        let quit_err = preflight_request(BridgeMode::Read, true).unwrap_err();
        assert_eq!(quit_err.code, BridgeErrorCode::NotConnected);

        let off_err = preflight_request(BridgeMode::Off, false).unwrap_err();
        assert_eq!(off_err.code, BridgeErrorCode::BridgeDisabled);

        let both_err = preflight_request(BridgeMode::Off, true).unwrap_err();
        assert_eq!(both_err.code, BridgeErrorCode::NotConnected);

        assert!(preflight_request(BridgeMode::Read, false).is_ok());
    }
}
