# AI Streaming, Multi-Thread Chats, Markdown, Model Discovery, and MCP UX

- Session: Linux
- Branch: `feat/ai-streaming-and-mcp-ux`
- State: in progress
- Started: 2027-01-01
- Replaces: new
- Follows: `docs/tracker/feat-visor-tray-and-sftp-ux.md`
- PR: pending

Implements Phase D / PR #14:

1. **AI Assistant upgrades**:
   - SSE / NDJSON token streaming (`OpenAI` SSE, `Anthropic` SSE, `Ollama` NDJSON, plus non-streaming JSON fallback) with 30s read / 180s total streaming timeout, `MAX_AI_RESPONSE_BYTES` cap, mid-stream cancel preserving `park_failed_prompt`, and coalesced UI notifications.
   - Persisted local multi-thread AI chats (`SQLite` migration v13 `ai_threads` + `ai_messages`), never exported/synced, strictly in-memory for Private tabs, and secret-scrubbed before DB write, with thread switcher UI (New / Switch / Rename / Delete).
   - Lightweight pre-sanitized zero-HTML Markdown renderer (`ai_markdown.rs`) with headings, lists, inline bold/italic/code via GPUI `StyledText`, and fenced code blocks with Copy + Insert / Run buttons for shell blocks.
   - Live `/v1/models` & Ollama `/api/tags` model discovery in `Settings > AI assistant` with clickable chip picker.
   - Inline "Explain selection with AI" and "Explain failed command with AI" (OSC 133) terminal context menu actions, refused in Private tabs / hidden input, scrubbed, capped at 8 KiB, and pre-seeded into `AiPanel` composer without auto-sending.
2. **MCP UX upgrades**:
   - Client config JSON snippet generator (Claude Desktop, Cursor, VS Code) in `McpBridgeActivityDialog` + shortcut from `Settings > AI assistant` Advanced fold.
   - Per-tool enable/disable toggles for both external MCP servers (`McpServerConfig::disabled_tools`, excluded from `McpExecutionKey`) and built-in live bridge tools (`ui.mcp_bridge_disabled_tools`, emitting `BridgePush::ToolsChanged`).
   - Expandable JSON Trace Inspector in `McpBridgeActivityDialog` with sanitized, secret-scrubbed, 4 KiB-capped request/response traces for Read and Act bridge tools (never recording Private pane payloads).
   - MCP Prompts UI in `AiPanel` wired to `McpClientManager::list_prompts` & `get_prompt` with argument inputs, confirmation danger gate, and insertion into chat composer.

## Follow-ups

- none yet
