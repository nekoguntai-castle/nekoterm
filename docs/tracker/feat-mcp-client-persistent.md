# Persistent McpClientManager, per-server env/cwd, bounded stderr, and resources/prompts client support

- Session: Windows
- Branch: `feat/mcp-client-persistent`
- State: in review
- Started: 2026-12-22
- Replaces: new
- Follows: docs/tracker/feat-mcp-bridge-act-extended.md
- PR: (pending)

PR B1 of persistent external MCP client support:
- Extended `McpServerConfig` in `nekoterm-core::mcp` with backwards-compatible optional `cwd` and non-secret `env` map (refusing `APP_SECRET_ENV_VARS` case-insensitively and control characters), plus `McpExecutionKey` (`execution_fingerprint` / `same_execution_config`) binding process reuse, tool/resource caches, and user confirmation strictly to `(command, args, cwd, env)`.
- Bounded 16 KiB `stderr` capture on a dedicated `mcp-stderr` reader thread (`MAX_MCP_STDERR_BYTES = 16 * 1024`) with ANSI/control sanitization and diagnostic stderr tails attached to `Io` / `Protocol` / `Timeout` errors.
- External MCP client protocol support for `resources/list`, `resources/read`, `prompts/list`, and `prompts/get` on `McpTransport` and `McpClient`, plus `McpClient::is_alive` and `McpClient::recent_stderr`.
- Thread-safe, UI-free `McpClientManager` with per-server slots (non-blocking across servers), idle eviction (`MCP_IDLE_TIMEOUT = 5 min`), versioned `reconcile`, `restart`, `shutdown_all` (and `Drop`), single retry on `Io` strictly for idempotent list calls (`list_tools`, `list_resources`, `list_prompts`), and zero silent retry on mutating `call_tool`.
- Wired `McpClientManager` into `AppRuntime` (`window_hub.rs`) with settings-driven versioned reconciliation, active-only idle sweep, and bounded non-blocking quit teardown; updated `McpServersDialog` (`mcp_modal.rs`) with optional `cwd`/`env` inputs, live Running/Stopped state, generation-guarded Restart button, and execution-config-bound confirmation; updated `AiPanel` (`ai_panel.rs`) to use persistent sessions, add "Insert into chat" on MCP output, and add compact MCP resource loading and confirmed reading.

## Review fixes applied

- **High #1 (Monotonic versioned `reconcile` & fresh `finish_persist` snapshot):** Added `next_reconcile_seq` and `reconcile_versioned` on `McpClientManager` serialized on `reconcile_applied` so delayed older snapshots never evict newer configs; reserved sequence numbers synchronously on the UI thread in `window_hub::reconcile_mcp_clients_with` and passed freshly persisted `self.servers` from `McpServersDialog::finish_persist` when `!resync_skipped`.
- **High #2 (`shutdown_all` / `reconcile` lifecycle races & bounded quit wait):** Added `shutting_down: AtomicBool` on `McpClientManager` and `retired: Arc<AtomicBool>` on `SlotEntry` checked before spawn, after `connect_stdio`, and before retry Attempt 2 so retired/shut-down slots never spawn orphan children or retry; returned a `oneshot::Receiver<bool>` from `stop_mcp_clients_in_background` into `AppQuit::teardown`'s bounded `waits`.
- **Medium #3 (Always arm idle sweep):** Routed all `McpServersDialog` and `AiPanel` MCP client background operations through `window_hub::run_mcp_client_bg` so `ensure_mcp_idle_sweep` always runs on completion (including `Err(Rpc)`, after `clear_history`, or if the calling view closed mid-call).
- **Medium #4 (Windows Job Object & `spawn_lock`):** Serialized `cmd.spawn()` with `platform::spawn_lock()` in `McpClient::connect_stdio`, assigned spawned Windows children to `winjob::new_kill_on_close_job()` dropped in `kill_and_reap` so wrapper grandchildren terminate immediately, and updated `#[cfg_attr(...)]` on `winjob` and `platform::spawn_lock` for clean builds with and without `--all-features`.
- **Medium #5 (`McpServersDialog` Restart guard):** Restricted the Restart button to `s.may_spawn() && (running || restarting)` and added `restarting: HashSet<String>` plus `test_gen` guards in `restart_server`/`finish_restart` preventing concurrent tests, double restarts, or stale completions.
- **Low #6 & #7 (Polish & edge cases):** Propagated array truncation out of `extract_prompt_content` into `McpTransport::get_prompt`, used `McpClientError::is_timeout` in `with_transport`, called `kill_and_reap` on `try_wait() -> Err(_)` in `is_alive`, skipped orphaned leading UTF-8 continuation bytes in `StderrRing::sanitized_text`, captured failed-init stderr onto `SlotEntry`, rejected case-insensitive duplicate env keys in `parse_env_lines`, and separated `clear_gen` from `mcp_output_gen` in `AiPanel` with exact tool vs resource-read clear notices.

## Follow-ups

- none yet
