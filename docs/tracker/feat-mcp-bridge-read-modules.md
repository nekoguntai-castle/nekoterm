# MCP live bridge: optional read-only modules (SFTP read, live ops metadata, MCP resources)

- Session: Windows
- Branch: `feat/mcp-bridge-read-modules`
- State: in review
- Started: 2026-12-22
- Replaces: new
- Follows: docs/tracker/feat-mcp-live-bridge-read.md
- PR: (pending)

PR 2 of the MCP Live Bridge:
- Three opt-in machine-local settings (`ui.mcp_bridge_sftp_read`, `ui.mcp_bridge_ops_meta`, `ui.mcp_bridge_resources`) in `nekoterm-store::settings_registry`, `page_plan.rs`, and Settings > AI assistant (`Advanced` fold right under `Live MCP bridge`, immediate flush on toggle, click-time value reads).
- IPC wire protocol extensions in `nekoterm-ipc::mcp_bridge` (`BridgeStatus` module flags, `BridgeErrorCode::CapabilityDisabled` / `Busy`, `BridgePush::ToolsChanged` capability flags, typed SFTP list/read, discovered hosts, tunnels, Fleet Diff, and MCP resources requests/responses).
- Core MCP server upgrades in `nekoterm-core::mcp`: dynamic `tools/list` for enabled optional modules (`sftp_list`, `sftp_read_file`, `list_discovered_hosts`, `list_tunnels`, `get_fleet_diff`), `capabilities.resources`, `resources/list`, `resources/read`, `notifications/resources/list_changed`, and authoritative `capability_disabled` enforcement on direct calls.
- Non-blocking live handlers in `nekoterm`: SFTP list/read over existing non-Private `SshConnection` handles via `ssh::runtime` + `sftp::preview::read_preview` (never dialing on demand), off-thread host discovery via `host_discovery::discover_all`, live non-Private SSH tunnels, Fleet Diff summary with bounded sanitized diff snippets, and MCP Resources delegating to `StoreDataSource::list_bookmarks` (off-thread) and pane readers with full Private/hidden-input enforcement.

### Review fixes applied
- **F1**: Routed all `LiveBridgeProvider` capability mutations through `LiveBridgeInner::apply_caps` and `clear_connection(conn_gen, true)` / `try_connect(true)` in `bridge_status()` so disconnects and capability toggles seen before `watch_loop` push delivery emit `list_changed` notifications once (never swallowed, never duplicated).
- **F2**: Added shared `Arc<AtomicU8>` capability bitmask on `BridgeRuntime` (updated synchronously in `sync_from_runtime`, zeroed synchronously in `BridgeRuntime::stop()` before background teardown) and re-checked in every async worker (`SftpList`, `SftpReadFile`, `ListDiscoveredHosts`, `spawn_bookmarks_resource`) immediately before responding (`BridgeDisabled` / `CapabilityDisabled`).
- **F3**: Preserved `SftpOptions::default().max_dir_entries` in `sftp_list_options()` so OpenSSH ~100-entry batches never trip `SftpError::Limit` when `max_entries` is smaller than one batch; truncation is enforced per entry in `append_sftp_batch`.
- **F4**: Ordered timeouts strictly (`SFTP_OP_TIMEOUT`/`DISCOVERY_OP_TIMEOUT` 15 s < `SERVER_DISPATCH_TIMEOUT` 17 s < `BRIDGE_IO_CALL_TIMEOUT` 19 s) and cleared timed-out connections in `LiveBridgeInner::call_bridge` so a wedged server handler cannot stall subsequent `GetStatus` calls.
- **F5**: Added RAII `DiscoveryPermit` concurrency cap (`MAX_CONCURRENT_DISCOVERIES = 2`, returning `BridgeErrorCode::Busy`), `IO_THREAD_STACK` on discovery/bookmarks worker threads, and explicit `InternalError` replies on thread spawn failure.
- **F6**: Filtered `FleetRound` down to strictly non-Private panes (`filter_fleet_round_for_mcp`) before running `analyze_round` in `build_fleet_diff_result`, preventing Private panes from influencing counts, `badge_text`, baseline selection, `rounds_recorded`/`active`, or `<HOST>` normalization tokens; moved `.take(MAX_FLEET_DIFF_ITEMS)` after `.filter_map(...)`.
- **F7**: Bounded `nekoterm://bookmarks` and `nekoterm://panes` payloads under `HARD_READ_MAX_BYTES` via compact JSON encoding, measured serialized JSON byte sizes before pushing SFTP entries, and handled oversized `BridgeResponse` frames (`InvalidData`) in `nekoterm-ipc::serve_client` with a structured `InternalError` while keeping the client connection alive.
- **F8**: Switched all remaining untrusted remote-text sanitization sites in `mcp_bridge.rs` (SFTP names/paths/errors, Fleet Diff labels, `ListResources` tab titles) to `clean_ansi_line` so CSI/OSC sequences leave zero residue.
- **F9 & F10**: Enforced a 64-byte minimum `probe_bytes` floor in `sftp_preview_options` for reliable image magic sniffing on tiny `max_bytes`, rejected non-canonical leading-zero pane IDs in `parse_resource_uri`, and added `SettingsSection::Ai` to `no_row_is_advanced_twice_and_the_long_pages_have_the_fold` in `page_plan.rs`.

## Follow-ups

- Interactive Act mode (`act`) and approval flow in subsequent PRs.
