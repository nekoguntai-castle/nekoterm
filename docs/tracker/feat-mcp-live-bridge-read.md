# MCP live bridge: IPC transport, settings, and read-only workspace bridge

- Session: Windows
- Branch: `feat/mcp-live-bridge-read`
- State: in review
- Started: 2026-12-22
- Replaces: new
- Follows: none
- PR: (pending)

PR 1 of the MCP Live Bridge:
- Authenticated local bidirectional IPC bridge in `nekoterm-ipc::mcp_bridge` (`unix.rs` owner-only `0700`/`0600` Unix socket + `SO_PEERCRED`/`getpeereid`; `windows.rs` loopback TCP + atomic owner-only DACL `nekoterm.mcp-bridge` + mutual HMAC-SHA256 challenge-response handshake).
- Machine-local `ui.mcp_bridge_mode` setting (`off` / `read`) in `nekoterm-store::settings_registry` and Settings > AI assistant UI (immediate flush, no 300 ms debounce).
- Core MCP server upgrades in `nekoterm-core::mcp`: `get_bridge_status`, dynamic `tools/list`, `capabilities.tools.listChanged: true`, `notifications/tools/list_changed` support (gated after `initialize`), structured MCP tool errors (`isError: true`), pure ANSI/control/BiDi stripping, and 256 KiB UTF-8-safe byte capping.
- Live workspace integration in `nekoterm`: `AppRuntime` bridge lifecycle, read-only workspace tools (`list_panes`, `read_pane_output`, `read_last_command`) with strict Private-tab and hidden-input refusals, `tmux -CC` gateway exclusion + host/user inheritance onto virtual tmux panes, and live-aware `nekoterm --mcp` with graceful offline fallback.

### Review fixes applied
- Bounded 500 ms server-side socket write timeouts on accepted bridge clients and off-thread `BridgeServer` teardown so the GPUI UI thread never blocks on stalled peers or accept-thread join.
- Monotonic `conn_gen` gating in `LiveBridgeProvider` (`clear_connection` / `watch_loop` / `try_connect`) preventing stale disconnect events from clobbering active connections; duplicate `GetStatus` RPC eliminated on fresh connect; stale mode reset on `BridgeResponse::Error` / `BridgeDisabled`.
- Non-blocking timed accept polling (`25 ms`) + unconditional `accept_thread.join()` on `BridgeServer::drop`, plus identity-guarded `Listener::drop` (Windows content match, Unix `(dev, ino)` match) so stopping listeners never delete a newer listener's file/socket.
- Pre-`initialize` and teardown `notifications/tools/list_changed` suppression via `McpServer::initialized_flag` and `stopped` check.
- Bridge stopped at the start of `AppQuit::teardown` and incoming requests refused while quitting.
- Non-allocating scrollback emptiness scan, bounded empty-row lookback, `cell.zerowidth()` combining-character reconstruction, and unconditional control/BiDi stripping on decoded grid output.
- Unix `socket_path(data_dir, create)` never creates fallback dirs on read-only `connect()`; Windows temp handoff files use unique `<pid>.<rand>.tmp` names with `PermissionDenied` rename retries.
- Added regression tests covering all findings across `nekoterm-ipc`, `nekoterm-core`, and `nekoterm`.

## Follow-ups

- Interactive Act mode (`act`) and approval flow in subsequent PRs.
