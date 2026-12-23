# Model Context Protocol (`nekoterm --mcp`) & Live MCP Bridge

NekoTerm ships a built-in [Model Context Protocol (MCP)](https://modelcontextprotocol.io/) JSON-RPC 2.0 server over stdio (`nekoterm --mcp`).

- **Offline by default**: `nekoterm --mcp` always serves strictly read-only, zero-secret metadata from the local store (`list_bookmarks`, `search_bookmarks`, `list_profiles`, `list_quick_commands`, and `get_bridge_status`), even when no NekoTerm GUI window is running.
- **Opt-in Live Bridge**: When enabled in **Settings > AI assistant > Advanced**, `nekoterm --mcp` connects over an authenticated local IPC channel to your running NekoTerm GUI window so external MCP clients can inspect non-Private panes or request user-approved actions.

---

## Modes & Machine-Local Settings

Every Live MCP Bridge setting lives in **Settings > AI assistant > Advanced** and is **machine-local** (never exported, imported, or synced across computers; all opt-in flags default to `false` and the bridge defaults to **Off**):

| Setting key | Default | Scope | What it enables |
| --- | --- | --- | --- |
| `ui.mcp_bridge_mode` | `"off"` | Machine-local | **`Off`** (offline metadata only), **`Read-only`** (live pane inspection + optional read modules), or **`Read + Act`** (adds approval-gated `open_session` and `ssh_exec`). |
| `ui.mcp_bridge_sftp_read` | `false` | Read or Act | `sftp_list` and `sftp_read_file` over active non-Private SSH connections. |
| `ui.mcp_bridge_ops_meta` | `false` | Read or Act | `list_discovered_hosts`, `list_tunnels`, and `get_fleet_diff`. |
| `ui.mcp_bridge_resources` | `false` | Read or Act | MCP Resources (`resources/list` and `resources/read`). |
| `ui.mcp_bridge_block_prod_act` | `false` | Act only | Automatically blocks all `Read + Act` calls targeting Production (`PROD`) hosts without prompting (`prod_blocked`). |
| `ui.mcp_bridge_send_to_pane` | `false` | Act only | `send_to_pane` approval-gated text input into live non-Private terminal panes. |
| `ui.mcp_bridge_sftp_write` | `false` | Act only | `sftp_write_file` and `sftp_delete` over active non-Private SSH connections. |

### Dynamic Capability Notifications

`nekoterm --mcp` dynamically advertises only the tools and resources enabled by the current settings. Whenever you change the bridge mode, toggle an opt-in checkbox, connect/disconnect a GUI window, or hit the Kill Switch:

- `notifications/tools/list_changed` is emitted automatically (after MCP `initialize` has completed) so clients refresh `tools/list`.
- `notifications/resources/list_changed` is emitted whenever `ui.mcp_bridge_resources` or live connectivity changes.
- Calling a disabled tool directly always fails with a structured `capability_disabled` (or `bridge_disabled`) error.
- Disabling a capability or stopping the bridge updates an atomic in-flight capability mask synchronously, cancelling matching active workers before they can publish or return newly-disallowed data.
- When no GUI window is running, `nekoterm --mcp` falls back seamlessly to offline metadata (`get_bridge_status` returns `live_connected: false`) and reconnects automatically when a window starts.

---

## Tool Reference

### Always Available (Offline Metadata, Zero Secrets)

| Tool | Arguments | Description |
| --- | --- | --- |
| `list_bookmarks` | *(none)* | List saved bookmarks (ID, title, protocol, host, port, user, group, tags). Passwords, passphrases, private key paths, proxy commands, and custom overrides are never included. |
| `search_bookmarks` | `query` (string, max 512 B) | Case-insensitive search across saved bookmark metadata. |
| `list_profiles` | *(none)* | List named terminal appearance profiles (non-secret fields only). |
| `list_quick_commands` | *(none)* | List saved quick command names, descriptions, and `press_enter` flags (command text is omitted because it may contain secrets). |
| `get_bridge_status` | *(none)* | Report `live_connected`, active `mode` (`off`, `read`, `act`), enabled capability flags, and capability slugs. |

### Live Read-Only (`mode = read` or `act`)

| Tool | Arguments | Description |
| --- | --- | --- |
| `list_panes` | *(none)* | List open non-Private panes across all running windows (pane ID, window number, title, protocol, bookmark ID, host, user, environment label, Watch-only / Observe flag, CWD, last exit code, connected state). |
| `read_pane_output` | `pane_id` (int), optional `max_lines` (1–5000, default 200), `max_bytes` (1–262144, default 65536), `raw_ansi` (bool) | Read bounded recent scrollback and visible screen output from a non-Private terminal pane. Control/BiDi characters are stripped. Refused with `hidden_input` during password prompts. |
| `read_last_command` | `pane_id` (int), optional `max_bytes` (1–262144, default 65536), `raw_ansi` (bool) | Read the last finished command's output and exit code captured via OSC 133 shell integration. |

### Opt-In SFTP Read-Only (`ui.mcp_bridge_sftp_read = true`)

| Tool | Arguments | Description |
| --- | --- | --- |
| `sftp_list` | `pane_id` or `bookmark_id`, `path` (string, max 4096 B), optional `max_entries` (1–2000, default 500) | List a remote directory over an **existing** non-Private SSH connection (15 s timeout, bounded payload; never dials on demand). |
| `sftp_read_file` | `pane_id` or `bookmark_id`, `path` (string, max 4096 B), optional `max_bytes` (1–262144, default 65536) | Read a bounded in-memory text preview of a remote regular file over an existing non-Private SSH connection. Refuses non-regular files and never dumps raw binary data. |

### Opt-In Live Ops Metadata (`ui.mcp_bridge_ops_meta = true`)

| Tool | Arguments | Description |
| --- | --- | --- |
| `list_discovered_hosts` | optional `source` (`tailscale`, `local_vm`, `aws_ec2`, `aws_ssm`, `aws`) | List hosts discovered by the discovery sources already opted-in in Settings (non-secret metadata only; never enables disabled sources). |
| `list_tunnels` | *(none)* | List active SSH port forwards (local, remote, dynamic) across non-Private SSH sessions. |
| `get_fleet_diff` | *(none)* | Return sanitized Live Broadcast Fleet Diff status, clustering summary, and bounded diff snippets for non-Private panes. |

### Read + Act Core (`mode = act`)

| Tool | Arguments | Description |
| --- | --- | --- |
| `open_session` | `bookmark_id` (string), optional `focus` (bool, default `true`) | Open a saved bookmark tab (or reuse/focus an existing live non-Private tab) after user approval. |
| `ssh_exec` | `pane_id` or `bookmark_id`, `command` (string, max 16 KiB, no NUL), optional `timeout_secs` (1–300, default 30), `max_bytes` (1–262144, default 65536) | Run a single bounded non-interactive command over an existing non-Private SSH connection after user approval. Returns exit code/signal, sanitized stdout/stderr, truncation flags, timeout flag, and duration. |

### Opt-In Read + Act Extended (`mode = act` + Checkbox)

| Tool | Arguments | Description |
| --- | --- | --- |
| `send_to_pane` | `pane_id` (int), `text` (string, max 16 KiB, no NUL), optional `press_enter` (bool, default `false`) | Send approval-gated text (and optional Enter) into a live non-Private, non-Watch-only, non-hidden-input terminal pane (SSH, local/WSL, container, tmux child, telnet, serial). Refuses Files panes, Remote Desktop, Notice tabs, attached `tmux -CC` gateways, and active in-band transfers. |
| `sftp_write_file` | `pane_id` or `bookmark_id`, `path` (string, max 4096 B, no control chars), `content` (string, max 256 KiB), optional `overwrite` (bool, default `false`) | Atomically write a UTF-8 regular file over an existing non-Private SSH connection after approval. Always writes to a sibling temporary file (`FXP_OPEN` with `CREAT \| EXCL`) and publishes via safe rename (`posix-rename@openssh.com` for overwrite; refuses overwrite if `overwrite: false` or server lacks atomic replace; never replaces symlinks or directories). |
| `sftp_delete` | `pane_id` or `bookmark_id`, `path` (string, max 4096 B, no control chars, refuses `/`) | Permanently delete a single remote **regular file** over an existing non-Private SSH connection after per-call approval. Checks `lstat` first and refuses directories, symbolic links, and special files. |

---

## MCP Resources Reference (`ui.mcp_bridge_resources = true`)

| URI | MIME Type | Content |
| --- | --- | --- |
| `nekoterm://bookmarks` | `application/json` | Bounded non-secret bookmark metadata list. |
| `nekoterm://panes` | `application/json` | Bounded list of open non-Private panes. |
| `nekoterm://panes/{id}/output` | `text/plain` | Bounded sanitized recent terminal output for pane `{id}` (refuses Private and hidden-input panes). |
| `nekoterm://panes/{id}/last-command` | `application/json` | Last finished OSC 133 command output and exit code for pane `{id}`. |

---

## Security & Guardrails

- **Zero secret exposure**: Passwords, passphrases, vault keys, OS keychain entries, private key paths, AI API keys, and quick-command bodies are never returned by any MCP tool or resource.
- **Owner-only local IPC**:
  - On Unix/macOS, the bridge listens on an owner-only (`0700`/`0600`) Unix domain socket verified via `SO_PEERCRED` / `getpeereid`.
  - On Windows, the bridge binds to `127.0.0.1` on an ephemeral port paired with an owner-only DACL handoff file and mutual HMAC-SHA256 challenge-response authentication.
  - Temporary data folders (`--temporary`) and `--selftest` never bind a live bridge listener.
- **Private tab invisibility**: Private tabs and Private panes are omitted from `list_panes`, `list_tunnels`, `get_fleet_diff`, and `resources/list`, and any direct lookup by `pane_id` answers with the exact same `pane_not_found` error as a non-existent ID.
- **Watch only (Observe mode) enforcement**: Every `Read + Act` tool checks **all** open panes across all windows matching the target `pane_id`, `bookmark_id`, or shared SSH connection (including tmux gateways and child panes). If any matching pane is in Watch-only / Observe mode, the call is hard-blocked with `observe_mode`, and toggling Watch-only on cancels matching in-flight Act operations immediately.
- **Hidden-input refusal**: Both output reads (`read_pane_output`, `read_last_command`, pane resources) and pane input (`send_to_pane`) refuse panes showing an app password/auth prompt or terminal hidden input (`hidden_input`).
- **Prod Shield & SFTP Prod-Lock**:
  - Every `ssh_exec` command and `send_to_pane` payload is inspected against built-in and custom Prod Shield command rules.
  - When `ui.mcp_bridge_block_prod_act` is enabled, any `Read + Act` request targeting a `PROD` host fails immediately with `prod_blocked` without prompting.
  - Otherwise, `PROD` targets and Prod Shield rule matches always require explicit per-call confirmation with a danger warning, Cancel focused by default, an unattended quiet period (`DANGER_GRACE`), and no `"Allow for this session"` option.
  - `sftp_delete` on a `PROD` host additionally requires typing `DELETE` into the confirmation dialog (SFTP Prod-Lock parity). `sftp_write_file` on a `PROD` host with `overwrite: true` displays an explicit overwrite warning and never batch-overwrites.
- **FIFO approval queue & TOCTOU protection**:
  - Pending approval prompts are serialized FIFO (maximum 8 queued; a 9th fails with `queue_full`) with a 60-second timeout (`approval_timed_out`) and are never stacked over another open dialog.
  - At the moment you click Allow, NekoTerm re-runs the full preflight check (bridge mode, per-tool toggle, cancellation, Private status, cross-pane Watch-only/Observe status, Production label upgrade, and custom Prod Shield rules).
  - For SFTP writes and deletes, the capability bitmask and cancellation/Observe state are checked again immediately before atomic rename or `FXP_REMOVE`.
- **Non-PROD session grants & auto-invalidation**:
  - Non-PROD, non-firewall-matched `open_session`, `ssh_exec`, `sftp_write_file` (scoped to bookmark or pane) and `send_to_pane` (strictly scoped to `Pane(pane_id)`) prompts offer `"Allow for this session"`. `sftp_delete` never supports session grants.
  - Session grants are automatically revoked when the pane closes or disconnects, Watch-only/Observe mode is enabled, the target's environment label becomes `PROD`, the vault locks, the bridge leaves `Read + Act` mode, you remove a grant in the Activity dialog, or you click the Kill Switch.
- **Status-bar pill, Audit Log, and Kill Switch**:
  - Whenever the bridge is active, the bottom status bar shows an **`MCP · Read`** or **`MCP · Act`** pill (with connected client and pending-approval counts).
  - Clicking the pill (or running **MCP bridge activity** from the command palette) opens the Activity dialog showing active session grants (each with a **Remove** button), the bounded sanitized audit log (last 100 calls), and a one-click **`Disconnect & Stop Bridge`** Kill Switch that drops all clients, cancels all in-flight work, revokes queued prompts, clears all session grants, and sets `ui.mcp_bridge_mode` back to `Off`.

---

## Client Configuration Example

Point any stdio-capable MCP client at the `nekoterm` executable with the `--mcp` flag:

```json
{
  "mcpServers": {
    "nekoterm": {
      "command": "nekoterm",
      "args": ["--mcp"]
    }
  }
}
```

Use the full path to `nekoterm` (or `nekoterm.exe` on Windows) if it is not on your `PATH`. To point `nekoterm --mcp` at a non-default NekoTerm data folder, pass `NEKOTERM_DATA_DIR` in the client's `env` map.

---

## External MCP Client & AI Assistant Tool Calling

In addition to acting as an MCP server, NekoTerm includes an opt-in **MCP client** accessible from **Manage MCP servers** (`Action::ManageMcpServers`, or **Settings > AI assistant**) and the collapsible **AI Assistant** drawer (`Action::ToggleAiAssistant`).

### Configured External MCP Servers (`ui.mcp_servers`)

Server configurations are stored in machine-local `ui.mcp_servers` (never exported, imported, or synced). Newly added servers start disabled and unconfirmed; enabling or editing any execution parameter (transport, command/arguments/working directory/environment, endpoint URL, or auth source) requires explicit confirmation through a danger dialog before NekoTerm will spawn or contact the server.

Two transports are supported:

- **Stdio (`Stdio`)**:
  - Persistent pooled child processes managed by `McpClientManager` with per-server locking (RPCs to one server never block another), automatic 5-minute idle eviction (`MCP_IDLE_TIMEOUT`), live **Running / Stopped** indicators, **Restart** controls, and bounded process-group / Windows Job Object teardown on exit or reconfiguration.
  - Optional per-server working directory (`cwd`) and non-secret environment variables (`env`, refusing NekoTerm secret variables such as `NEKOTERM_AI_API_KEY` case-insensitively).
  - Bounded 16 KiB sanitized `stderr` ring buffer per process with recent `stderr` tails attached to timeout and I/O diagnostics.
  - Supports `tools/list`, `tools/call`, `resources/list`, `resources/read`, `prompts/list`, and `prompts/get` with 1 MiB framing limits and 256 KiB sanitized output caps.
- **Streamable HTTP (`StreamableHttp`)**:
  - Connects to remote or local HTTP MCP servers over JSON-RPC 2.0 (`POST` with `application/json` and incremental `text/event-stream` SSE parsing, both strictly capped at 1 MiB and 1024 SSE events).
  - Enforces **HTTPS-only** for remote hosts; plain `http://` is permitted only for loopback (`localhost`, loopback IPv4, `[::1]`). Embedded credentials, query strings, fragments, and HTTP 3xx redirects are strictly refused.
  - Propagates server-assigned `Mcp-Session-Id` headers across requests, reconnects cleanly on session expiry (HTTP 404 for idempotent list calls), and sends a best-effort bounded `DELETE` on teardown.
  - Supports **None**, **Vault token** (stored under bookkeeping owner `meta:mcp`, never exported/synced, leased fresh per request via `LockToken`/`Leased` so locking the vault immediately wipes leases and evicts live Vault-authenticated HTTP sessions), or **Env var** (`Authorization: Bearer <token>`, always wrapped in `Zeroizing<String>` and scrubbed from errors and `Debug` output).

### AI Assistant Drawer Tool-Calling Loop & Schema-Driven Tool Forms

- **Opt-in Chat Tool Calling**: Toggled off by default in the AI Assistant drawer (`Enable tools for chat`). When enabled, NekoTerm offers built-in read-only tools (`list_bookmarks`, `search_bookmarks`, plus `list_panes`, `read_pane_output`, and `read_last_command` on non-Private tabs) alongside tools loaded from confirmed external MCP servers (capped at 64 tools, 8 calls per turn, 8 rounds per prompt, and 32 KiB per tool result).
- **Private Tab Clamping & Explicit Approval**: Built-in pane tools are automatically withheld and blocked while a Private tab is active. Every tool call requested by the model pauses on an inline approval card showing the source, tool name, and formatted arguments; nothing runs until you click **Approve** (and **Deny** returns a structured declined result).
- **Schema-Driven Manual Tool Forms**: Selecting a loaded MCP tool in the drawer opens a compact **Form / Raw JSON** argument runner parsed from `inputSchema` (supporting flat object schemas up to 24 fields of `string`, `integer`, `number`, `boolean`, and string `enum` with required `*` markers and inline validation). Complex or nested schemas automatically fall back to **Raw JSON** mode, and switching between **Form** and **Raw JSON** converts compatible arguments without discarding invalid raw text. Every manual tool run still passes through the explicit danger confirmation dialog.
