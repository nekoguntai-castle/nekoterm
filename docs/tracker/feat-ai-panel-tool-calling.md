# Approval-gated AI panel tool calling and in-process read-only NekoTerm tools

- Session: Windows
- Branch: `feat/ai-panel-tool-calling`
- State: in progress
- Started: 2026-12-23
- Replaces: new
- Follows: docs/tracker/feat-mcp-client-persistent.md
- PR: (pending)

PR B2 of AI panel tool-calling support:
- Added structured tool-calling wire support in `nekoterm-core::ai` (`MAX_AI_TOOLS`, `MAX_AI_TOOL_CALLS_PER_TURN`, `MAX_TOOL_RESULT_BYTES`, `MAX_TOOL_ROUNDS`, `AiToolDef`, `AiToolCall`, `AiToolResult`, `AiReply`, `AiMessage`, `cap_tool_result_content`, `build_openai_request_with_tools`, `parse_openai_reply`, `build_anthropic_request_with_tools`, `parse_anthropic_reply`, and `send_chat_with_tools`) while keeping `ChatMessage` and `send_chat` 100% backwards-compatible and sharing the same HTTP/TLS/timeout/redaction/size-cap transport path.
- Exposed 5 read-only in-process built-in NekoTerm tools (`nekoterm__list_bookmarks`, `nekoterm__search_bookmarks`, `nekoterm__list_panes`, `nekoterm__read_pane_output`, `nekoterm__read_last_command`) reusing non-secret bookmark scrubbing off the UI thread (`mcp_server`) and cross-window pane read helpers (`mcp_bridge`) with strict Private-tab omission and `pane_not_found` / `hidden_input` enforcement.
- Added opt-in "Enable tools for chat" (OFF by default) and an approval-gated multi-turn agent loop (`MAX_TOOL_ROUNDS = 8`) in `AiPanel` (`ai_panel.rs`) with deterministic `^[a-zA-Z0-9_-]{1,64}$` tool namespacing, inline per-call approval cards (Approve / Deny / Cancel), click-time TOCTOU revalidation for Private tabs and external MCP server execution fingerprints, persistent `McpClientManager` execution via `window_hub::run_mcp_client_bg`, collapsible bounded tool results, and full cancellation/invalidation on Cancel, Clear, provider/model/endpoint change, disabling tools, and vault lock.

## Follow-ups

- none yet
