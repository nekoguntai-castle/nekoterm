# Approval-gated AI panel tool calling and in-process read-only NekoTerm tools

- Session: Windows
- Branch: `feat/ai-panel-tool-calling`
- State: in review
- Started: 2026-12-23
- Replaces: new
- Follows: docs/tracker/feat-mcp-client-persistent.md
- PR: (pending)

PR B2 of AI panel tool-calling support:
- Added structured tool-calling wire support in `nekoterm-core::ai` (`MAX_AI_TOOLS`, `MAX_AI_TOOL_CALLS_PER_TURN`, `MAX_TOOL_RESULT_BYTES`, `MAX_TOOL_ROUNDS`, `AiToolDef`, `AiToolCall`, `AiToolResult`, `AiReply`, `AiMessage`, `cap_tool_result_content`, `build_openai_request_with_tools`, `parse_openai_reply`, `build_anthropic_request_with_tools`, `parse_anthropic_reply`, and `send_chat_with_tools`) while keeping `ChatMessage` and `send_chat` 100% backwards-compatible and sharing the same HTTP/TLS/timeout/redaction/size-cap transport path.
- Exposed 5 read-only in-process built-in NekoTerm tools (`nekoterm__list_bookmarks`, `nekoterm__search_bookmarks`, `nekoterm__list_panes`, `nekoterm__read_pane_output`, `nekoterm__read_last_command`) reusing non-secret bookmark scrubbing off the UI thread (`mcp_server`) and cross-window pane read helpers (`mcp_bridge`) with strict Private-tab omission and `pane_not_found` / `hidden_input` enforcement.
- Added opt-in "Enable tools for chat" (OFF by default) and an approval-gated multi-turn agent loop (`MAX_TOOL_ROUNDS = 8`) in `AiPanel` (`ai_panel.rs`) with deterministic `^[a-zA-Z0-9_-]{1,64}$` tool namespacing, inline per-call approval cards (Approve / Deny / Cancel), click-time TOCTOU revalidation for Private tabs and external MCP server execution fingerprints, persistent `McpClientManager` execution via `window_hub::run_mcp_client_bg`, collapsible bounded tool results, and full cancellation/invalidation on Cancel, Clear, provider/model/endpoint change, disabling tools, and vault lock.

## Review fixes applied

- **High #1 (`trim_chat_history` turn-boundary trimming):** Changed `trim_chat_history` to trim strictly at whole `"user"`-turn boundaries so a >40-message multi-round tool turn is never wiped and no `assistant(tool_calls) + tool_result` group is ever split.
- **Medium #2 (Single-owner `mcp_busy` cleanup):** Removed premature `mcp_busy.end` calls from `abort_active_session` and `clear_history` so `finish_async_tool_execution` remains the sole owner clearing the per-server busy lock only when the background stdio MCP call actually completes.
- **Medium #3 (Duplicate tool call ID rejection):** Added `HashSet` tracking in both `parse_openai_reply` and `parse_anthropic_reply` to fail closed with `AiError::Parse` on duplicate `id`s within one assistant reply.
- **Medium #4 (Anthropic role alternation):** Coalesced consecutive same-role messages cleanly via `push_anthropic_message` in both `build_anthropic_request` and `build_anthropic_request_with_tools` so Anthropic always receives strictly alternating `user`/`assistant` turns even after cancelled empty-text tool turns.
- **Low #5 (Strict JSON-object tool arguments):** Required OpenAI string-encoded `function.arguments` to decode to a JSON object (or empty/`null` -> `{}`), rejecting arrays/primitives with `AiError::Parse`, and made `approve_pending_tool` fail closed instead of silently substituting `{}` on non-object arguments.
- **Low #6 (Mid-execution external MCP TOCTOU revalidation):** Passed `(server_id, McpExecutionKey)` into `finish_async_tool_execution` and re-verified `may_spawn()` + `execution_fingerprint()` against fresh settings on completion, discarding late output from disabled/modified servers with a fail-closed error `AiToolResult`.

## Follow-ups

- none yet
