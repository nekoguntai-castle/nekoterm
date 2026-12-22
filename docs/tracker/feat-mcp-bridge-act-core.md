# MCP live bridge: Read + Act core (`open_session`, `ssh_exec`), approval queue, Prod Shield & Kill Switch

- Session: Windows
- Branch: `feat/mcp-bridge-act-core`
- State: in review
- Started: 2026-12-22
- Replaces: new
- Follows: docs/tracker/feat-mcp-bridge-read-modules.md
- PR: (pending)

PR 3 of the MCP Live Bridge:
- Bounded SSH `exec` engine (`nekoterm-core::ssh::exec`) with wall-clock timeout (default 30 s, hard max 300 s), shared stdout+stderr byte cap (hard max 256 KiB), manual window credit refill without deadlocking russh, and immediate cancel/timeout channel closure.
- Machine-local settings: extend `ui.mcp_bridge_mode` to `["off", "read", "act"]` (`Off` / `Read-only` / `Read + Act`) and register `ui.mcp_bridge_block_prod_act` (`Block MCP actions on PROD hosts (never prompt)`), wired into Settings > AI assistant (`Advanced` fold).
- IPC wire protocol (`nekoterm-ipc::mcp_bridge`) and core MCP server (`nekoterm-core::mcp`): `BridgeMode::Act`, `block_prod_act`, structured `Act` error codes (`observe_mode`, `prod_blocked`, `user_declined`, `approval_timed_out`, `queue_full`, `revoked`, `invalid_target`), `OpenSession` / `SshExec` requests & responses, dynamic `tools/list` inclusion only in `Act` mode, per-request cancellation wired to client disconnect and server `disconnect_all()`, and separate Act timeouts (`370 s` server / `380 s` client).
- Pure UI-free `mcp_bridge::policy` state machine: bounded FIFO approval queue (`MAX_APPROVAL_QUEUE = 8`, `APPROVAL_TIMEOUT = 60 s`), Prod Shield & cross-pane Observe gate, non-PROD session grants with automatic invalidation (Remove, Kill Switch, pane/session close, env_label -> `PROD`, Observe enabled, vault lock, mode drop), TOCTOU preflight re-check at approval click, and bounded sanitized audit log (`MAX_AUDIT_ENTRIES = 100`).
- GUI integration: `DialogKind::Confirm` approval prompts (Cancel default, quiet period, `DANGER_GRACE` on PROD/firewall matches, optional `"Allow for this session"` on non-PROD safe calls), gentle unfocused attention cue without focus stealing, status-bar pill (`MCP · Read` / `MCP · Act`) visible whenever the bridge is on, `Action::McpBridgeActivity`, and `McpBridgeActivityDialog` with active grants, audit log, and one-click `"Disconnect & Stop Bridge"` Kill Switch.

### Review fixes applied

- **H1**: Track `ConfirmDialog::accepted` synchronously before `CloseDialog` and pass it into `mcp_bridge::on_approval_modal_closed` / `ApprovalQueue::handle_modal_closed` so Confirm and Alt do not get declined as `UserDeclined` before deferred `then` runs (nor trigger duplicate modal re-open).
- **H2**: Fail closed immediately when no window can open an approval modal (never wedging the queue), keep the 60 s queue timer running whenever an approval is active, and drain hosted `ModalRole::McpApproval` dialogs in `Root::begin_window_shutdown` (with `cx.on_release` safety net) so queued items immediately promote to another open window.
- **H3**: Invalidate session grants on `SshEvent::Disconnected`, `StreamEvent::Disconnected`, non-clean `ViewEvent::Ended`, `close_tab`, `begin_window_shutdown`, tmux gateway/child/shared-connection `toggle_observe_pane`, `window_hub::apply_reloaded`, and `Root::on_profile_change`.
- **M1**: Never stack MCP approval modals over an already-open user modal; prefer a modal-free window or defer (with the 60 s timer running) until `Root::remove_modal` pumps `mcp_bridge::pump_pending_approval`.
- **M2**: Share one tmux-aware SSH identity helper (`Root::mcp_pane_ssh_identity`) across `mcp_collect_observe_panes`, `mcp_pane_env`, and `mcp_inspect_ssh_pane` so tmux child panes inherit their gateway's `ssh_conn_id`, `bookmark_id`, `host`, `user`, and fail-safe merged `env`.
- **M3**: Bound `open_session_channel_owned` and `channel.exec` with the shared wall-clock deadline and cooperative `cancel` flag in `nekoterm-core::ssh::{exec,connection,channel}`, and abort `credit_task` if `CLOSE_GRACE` times out.
- **M4**: Scan all open non-closing windows to reuse an existing live non-Private pane in `open_session`, and add `Dest::NewTabBehind` -> `Placement::NewTabBehind` so `focus: false` preserves the active tab.
- **M5**: Offload all SQLite bookmark/group reads in `open_session`, `ssh_exec`, and `on_env_labels_changed` off the GPUI UI thread and re-verify live UI state after awaiting.
- **M6**: Treat hard `recv(MSG_PEEK | MSG_DONTWAIT)` errors as closed on Unix; replace `SO_RCVTIMEO` mutation on Windows `peer_closed` with non-blocking 1-byte `peek` + blocking restore and `WouldBlock` retry in `ClientSlot::write_msg`.
- **L1 & P1**: Use `status_bar_visible_for` for `resize_all` and status-bar redraw guards; guard `window_hub::apply_reloaded` against reviving the bridge while `mcp-kill-save` is pending; merge `is_prod` across all matching panes across all open windows.
- **B1 & B2 (re-review)**: Move the Linux `#[gpui::test]` into `mod gpui_tests` without `clippy::ok_expect`, and defer all `mcp_bridge` cross-window reads/updates (`show_active_approval` from `finish_tick_result`, `pump_pending_approval` from `Root::remove_modal`, cross-window `on_observe_enabled` sweep, `on_env_labels_changed`, coalesced `notify_all_windows`, and `close_modal_ref`) via `cx.defer` so calling `mcp_bridge` hooks from inside `&mut Root` never double-borrows GPUI entities.

## Follow-ups

- Additional interactive Act tools (e.g., SFTP write / pane interaction) if planned in later PRs.
