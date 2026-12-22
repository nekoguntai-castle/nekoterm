# MCP live bridge: optional read-only modules (SFTP read, live ops metadata, MCP resources)

- Session: Windows
- Branch: `feat/mcp-bridge-read-modules`
- State: in progress
- Started: 2026-12-22
- Replaces: new
- Follows: docs/tracker/feat-mcp-live-bridge-read.md
- PR: (pending)

PR 2 of the MCP Live Bridge:
- Three opt-in machine-local settings (`ui.mcp_bridge_sftp_read`, `ui.mcp_bridge_ops_meta`, `ui.mcp_bridge_resources`) in `nekoterm-store::settings_registry`, `page_plan.rs`, and Settings > AI assistant (`Advanced` fold right under `Live MCP bridge`, immediate flush on toggle, click-time value reads).
- IPC wire protocol extensions in `nekoterm-ipc::mcp_bridge` (`BridgeStatus` module flags, `BridgeErrorCode::CapabilityDisabled`, `BridgePush::ToolsChanged` capability flags, typed SFTP list/read, discovered hosts, tunnels, Fleet Diff, and MCP resources requests/responses).
- Core MCP server upgrades in `nekoterm-core::mcp`: dynamic `tools/list` for enabled optional modules (`sftp_list`, `sftp_read_file`, `list_discovered_hosts`, `list_tunnels`, `get_fleet_diff`), `capabilities.resources`, `resources/list`, `resources/read`, `notifications/resources/list_changed`, and authoritative `capability_disabled` enforcement on direct calls.
- Non-blocking live handlers in `nekoterm`: SFTP list/read over existing non-Private `SshConnection` handles via `ssh::runtime` + `sftp::preview::read_preview` (never dialing on demand), off-thread host discovery via `host_discovery::discover_all`, live non-Private SSH tunnels, Fleet Diff summary with bounded sanitized diff snippets, and MCP Resources delegating to `StoreDataSource::list_bookmarks` (off-thread) and pane readers with full Private/hidden-input enforcement.

## Follow-ups

- Interactive Act mode (`act`) and approval flow in subsequent PRs.
