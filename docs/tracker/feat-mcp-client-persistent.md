# Persistent McpClientManager, per-server env/cwd, bounded stderr, and resources/prompts client support

- Session: Windows
- Branch: `feat/mcp-client-persistent`
- State: in progress
- Started: 2026-12-22
- Replaces: new
- Follows: docs/tracker/feat-mcp-bridge-act-extended.md
- PR: (pending)

PR B1 of persistent external MCP client support:
- Extended `McpServerConfig` in `nekoterm-core::mcp` with backwards-compatible optional `cwd` and non-secret `env` map (refusing `APP_SECRET_ENV_VARS` case-insensitively and control characters), plus `McpExecutionKey` (`execution_fingerprint` / `same_execution_config`) binding process reuse, tool/resource caches, and user confirmation strictly to `(command, args, cwd, env)`.
- Bounded 16 KiB `stderr` capture on a dedicated `mcp-stderr` reader thread (`MAX_MCP_STDERR_BYTES = 16 * 1024`) with ANSI/control sanitization and diagnostic stderr tails attached to `Io` / `Protocol` / `Timeout` errors.
- External MCP client protocol support for `resources/list`, `resources/read`, `prompts/list`, and `prompts/get` on `McpTransport` and `McpClient`, plus `McpClient::is_alive` and `McpClient::recent_stderr`.
- Thread-safe, UI-free `McpClientManager` with per-server slots (non-blocking across servers), idle eviction (`MCP_IDLE_TIMEOUT = 5 min`), `reconcile`, `restart`, `shutdown_all` (and `Drop`), single retry on `Io` strictly for idempotent list calls (`list_tools`, `list_resources`, `list_prompts`), and zero silent retry on mutating `call_tool`.
- Wired `McpClientManager` into `AppRuntime` (`window_hub.rs`) with settings-driven reconciliation, active-only idle sweep, and non-blocking quit teardown; updated `McpServersDialog` (`mcp_modal.rs`) with optional `cwd`/`env` inputs, live Running/Stopped state, Restart button, and execution-config-bound confirmation; updated `AiPanel` (`ai_panel.rs`) to use persistent sessions, add "Insert into chat" on MCP output, and add compact MCP resource loading and confirmed reading.

## Follow-ups

- none yet
