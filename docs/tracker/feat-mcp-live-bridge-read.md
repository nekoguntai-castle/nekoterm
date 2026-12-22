# MCP live bridge: IPC transport, settings, and read-only workspace bridge

- Session: Windows
- Branch: `feat/mcp-live-bridge-read`
- State: in progress
- Started: 2026-12-22
- Replaces: new
- Follows: none
- PR: (pending)

PR 1 of the MCP Live Bridge:
- Authenticated local bidirectional IPC bridge in `nekoterm-ipc::mcp_bridge` (`unix.rs` owner-only `0700`/`0600` Unix socket + `SO_PEERCRED`/`getpeereid`; `windows.rs` loopback TCP + atomic owner-only DACL `nekoterm.mcp-bridge` + mutual HMAC-SHA256 challenge-response handshake).
- Machine-local `ui.mcp_bridge_mode` setting (`off` / `read`) in `nekoterm-store::settings_registry` and Settings > AI assistant UI.
- Core MCP server upgrades in `nekoterm-core::mcp`: `get_bridge_status`, dynamic `tools/list`, `capabilities.tools.listChanged: true`, `notifications/tools/list_changed` support, structured MCP tool errors (`isError: true`), pure ANSI stripping/sanitization, and 256 KiB UTF-8-safe byte capping.
- Live workspace integration in `nekoterm`: `AppRuntime` bridge lifecycle, read-only workspace tools (`list_panes`, `read_pane_output`, `read_last_command`) with strict Private-tab and hidden-input refusals, and live-aware `nekoterm --mcp` with graceful offline fallback.

## Follow-ups

- Interactive Act mode (`act`) and approval flow in subsequent PRs.
