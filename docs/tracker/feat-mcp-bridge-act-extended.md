# MCP live bridge: opt-in `send_to_pane` & SFTP writes/deletes, docs, and headless E2E

- Session: Windows
- Branch: `feat/mcp-bridge-act-extended`
- State: in review
- Started: 2026-12-22
- Replaces: new
- Follows: docs/tracker/feat-mcp-bridge-act-core.md
- PR: (pending)

PR 4 of the MCP Live Bridge:
- Machine-local opt-in Act settings (`ui.mcp_bridge_send_to_pane`, `ui.mcp_bridge_sftp_write`), both defaulting to `false`, non-portable, secret-adjacent, wired into Settings > AI assistant (`Advanced` fold) and enabled only in `Read + Act` mode, updating the live atomic capability bitmask (`CAP_SEND_TO_PANE`, `CAP_SFTP_WRITE`) and broadcasting `ToolsChanged` immediately.
- Wire protocol (`nekoterm-ipc::mcp_bridge`), core MCP server (`nekoterm-core::mcp`), and live bridge client (`nekoterm::mcp_server`): `SendToPane`, `SftpWriteFile`, and `SftpDelete` requests/responses, dynamic `tools/list` inclusion gated on `Act` + per-capability checkboxes, `capability_disabled` enforcement on direct calls, strict bounds validation, and `notifications/tools/list_changed` emission on capability toggle.
- Safe `send_to_pane` execution for non-Private, non-Observe, live, non-hidden-input terminal panes (refusing `Files`, `RemoteDesktop`, `Notice`, attached `tmux -CC` gateways, and in-band transfer locks), routed through Prod Shield inspection, FIFO approval queue, TOCTOU click-time re-check, `AuditLog`, non-PROD `Pane(pane_id)` session grants, and `quick_review::detail_rows` sanitized previews.
- Safe atomic `sftp_write_file` and regular-file-only `sftp_delete` built on `nekoterm-core::ssh::sftp` (`write_file_atomic`, `delete_regular_file`), reusing existing live non-Private SSH connections, enforcing Observe/Private/Prod Shield/SFTP Prod-Lock (`require_phrase: "DELETE"` on PROD deletes, per-call PROD overwrite confirmation), and re-checking capability bitmask + Observe + `cancel_flag` immediately before publishing/deleting.
- User documentation in `docs/features/mcp.md`, linked from `docs/usage.md` and `README.md`.
- Headless E2E script `scripts/e2e-mcp-bridge.sh` registered under `gui` in `scripts/ci/e2e-groups.txt`.

## Review fixes applied

- **H1 (Grant scope isolation & toggle invalidation):** Scoped `SessionGrantKey` by `(GrantScope, GrantTarget)` (`OpenSession`, `SshExec`, `SendToPane`, `SftpWrite`) so grants for one tool never auto-allow another tool, invalidated `GrantScope::SendToPane` / `GrantScope::SftpWrite` on Settings capability toggle, and updated `McpBridgeActivityDialog` to display tool scope + target.
- **H2 (Canonical `send_to_pane` normalization):** Added `nekoterm_core::mcp::normalize_mcp_pane_input` normalizing `\r\n`/`\r` to `\n` and rejecting disallowed C0/C1 control characters before Prod Shield inspection, preview rendering, and PTY delivery so inspection, modal preview, and delivered bytes match identically.
- **H3 (SFTP atomic write safety):** Hardened `nekoterm_core::ssh::sftp::fsops::write_file_atomic` to fail closed on `FileType::Unknown`, probe `rename_replaces()` and return `SftpError::NoReplaceUnavailable` when `!overwrite && !hardlink`, stage sibling temp files with `0o600`, and preserve existing regular file `rwx` permissions without widening.
- **M4 (Session/connection TOCTOU pinning):** Pinned `expected_session_token` on `SendToPane` and `expected_conn_id` on `SshExec`/`SftpWriteFile`/`SftpDelete` across approval wait and refused execution via `verify_pinned_session` if the shell restarted or SSH connection changed meanwhile.
- **M5 & L7 (Exact revocation codes & stale modal dismissal):** Distinguished Settings capability toggles (`CapabilityDisabled`), `block_prod_act` enablement (`ProdBlocked`), Observe toggle (`ObserveMode`), and pane close (`NotConnected`) from client disconnects (`Revoked`) and dismissed stale approval modals immediately.
- **M6 (E2E script hardening):** Wrapped both `wait_modal_closed` waits in `check`, ran `nekoterm-seed` from `$ROOT`, and added `SIGTERM`/`SIGINT` + `pkill -P` teardown for `nekoterm --mcp` children in `scripts/e2e-mcp-bridge.sh`.
- **L9 (`README.md`):** Updated `nekoterm --mcp` description and linked `[MCP live bridge](docs/features/mcp.md)` in the Feature guides table.

## Follow-ups

- none yet
