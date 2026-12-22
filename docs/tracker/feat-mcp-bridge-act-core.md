# MCP live bridge: Read + Act core (`open_session`, `ssh_exec`), approval queue, Prod Shield & Kill Switch

- Session: Windows
- Branch: `feat/mcp-bridge-act-core`
- State: in progress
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

## Follow-ups

- Additional interactive Act tools (e.g., SFTP write / pane interaction) if planned in later PRs.
