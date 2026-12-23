# Headless Xvfb E2E script for AI Assistant + Streamable HTTP/SSE MCP + LLM tool-calling loop

- Session: Windows
- Branch: `test/e2e-ai-mcp`
- State: in progress
- Started: 2026-12-23
- Replaces: new
- Follows: none
- PR: (set when opened)

Adds headless Xvfb E2E coverage (`scripts/e2e-ai-mcp.sh`, CI group `gui`) for Track B:

- `test-hooks`-only instrumentation in `crates/nekoterm/src/ai_panel.rs` (`E2E_EVENT` markers for
  panel open, MCP tools loaded, pending approval cards, tool results, final reply, manual tool
  results, and painted control centers with scroll-viewport visibility).
- `scripts/e2e-ai-mcp.sh`: runs loopback mock Streamable HTTP/SSE MCP server and mock
  OpenAI-compatible LLM server on ephemeral ports, exercising Command Palette opening, Bearer auth
  via env, schema-driven manual tool form + `ConfirmDialog`, persistent `Mcp-Session-Id` reuse
  across `tools/list`, manual `tools/call`, and LLM tool loop `tools/call`, parallel tool approval
  and denial, and secret non-leakage.
- Wired into `scripts/ci/e2e-groups.txt`, `scripts/ci/classify-changes.sh` (plus
  `scripts/ci/test-classify-changes.sh`), and `docs/testing.md`.

Not covered locally on Windows: executing `scripts/e2e-ai-mcp.sh` under Xvfb (verified in Linux CI
`e2e (gui)`).

## Follow-ups

- none yet
