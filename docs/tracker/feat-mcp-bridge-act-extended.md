# MCP live bridge: opt-in `send_to_pane` & SFTP writes/deletes, docs, and headless E2E

- Session: Windows
- Branch: `feat/mcp-bridge-act-extended`
- State: in progress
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

## Follow-ups

- none yet
