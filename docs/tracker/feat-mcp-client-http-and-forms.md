# Streamable HTTP MCP Client, Vault-Backed Auth Tokens, and Schema-Driven Tool Forms

- Session: Windows
- Branch: `feat/mcp-client-http-and-forms`
- State: in review
- Started: 2026-12-23
- Replaces: new
- Follows: docs/tracker/feat-mcp-client-persistent.md
- PR: (pending)

PR B3 of external MCP client support:
- Added vault-backed per-server MCP auth tokens in `nekoterm-store` (`MCP_META_OWNER = "meta:mcp"`, zero schema migration, validated `server_id`, `Store::mcp_server_token_key`, `save_mcp_server_token`, `delete_mcp_server_token`, `lease_mcp_server_token` under `LockToken`/`Leased` so vault lock wipes leases immediately, plus backend migration and per-backend location counts in `secrets.rs`).
- Added Streamable HTTP MCP client transport in `nekoterm-core` (`mcp-http` feature using existing `ureq`/`rustls`/`zeroize` dependencies with zero `Cargo.lock` changes):
  - Backwards-compatible `McpTransportKind` (`Stdio` default / `StreamableHttp { url, auth_source }`) and `McpAuthSource` (`None` / `Vault` / `Env { var }`) on `McpServerConfig` and `McpExecutionKey`.
  - Strict HTTPS-remote / HTTP-loopback-only RFC 3986 URL validation, `max_redirects(0)` with explicit 3xx refusal, `RootCerts::PlatformVerifier` + `tls_crypto_provider()`, bounded 1 MiB `application/json` and incremental `text/event-stream` (SSE) parsing (max 1024 events, ignoring non-`message` event types), `Mcp-Session-Id` propagation, HTTP 404 session-expiry handling (only when a session ID is active), best-effort 1 s `DELETE` teardown on normal `Drop` (suppressed on vault-lock eviction and shutdown), per-request `McpHttpAuthResolver` callback, and Bearer token scrubbing from all errors/`Debug`.
  - Unified `McpClientManager` pooling across Stdio and Streamable HTTP plus vault-epoch-guarded `evict_vault_sessions_before()` / `evict_vault_sessions()`.
- Wired `AppRuntime` (`window_hub.rs`) with request-time `Env` / `Vault` auth resolution and single-shot vault-lock eviction; extended `McpServersDialog` (`mcp_modal.rs`) with Stdio / Streamable HTTP Add & Edit flows, masked Vault token input with rollback on failed edits and pooled-session eviction on rotation/clear, non-blocking warning on Vault delete failure, and secret-free HTTP confirmation details.
- Wired MCP server token counts into `Settings > Secrets` (`secrets_where.rs`) so split-backend tokens are described and offered for migration accurately.
- Added schema-driven **Form / Raw JSON** manual MCP tool argument runner in `AiPanel` (`ai_panel.rs`) supporting `string`, `integer`, `number`, `boolean`, and string `enum` (up to 24 fields), inline validation, lossless Form <-> Raw JSON switching, live field subscriptions, tool-refresh sync, and automatic Raw JSON fallback for complex schemas.
- Updated `docs/features/mcp.md`.

## Review fixes applied

- Fixed vault-lock eviction epoch race (`bump_vault_epoch() -> u64` + `evict_vault_sessions_before(epoch)`), removed duplicate lock-eviction call in `Root::on_vault_locked`, and suppressed network `DELETE` + `auth_resolver` calls during vault-lock eviction and `shutdown_all`.
- Hardened `McpServersDialog` vault token lifecycle: rollback prior/new token on failed `McpEdit::Update`, evict pooled HTTP session on token rotation/clear, guard `clear_editing_vault_token` with `self.saving`, and surface delete failures as non-blocking warnings.
- Hardened `AiPanel` `ManualToolRunner`: sync/clear on `finish_load_mcp_tools`, remove dead `mcp_args` box when no tool is selected, reject undeclared `required` keys to Raw JSON, align required-boolean defaults with `{}` parsing, and subscribe dynamic form `TextField`s to `Changed`/`Submit`/`Cancel`.
- Tracked per-backend MCP token counts (`ExtraSecretCounts`) in `SecretLocations` and wired them into `Settings > Secrets` (`secrets_where.rs`).
- Distinguished HTTP 404 with an active `Mcp-Session-Id` (session expired) from stateless 404 (protocol error without retry).
- Tightened RFC 3986 path character checks in `validate_mcp_http_url` and trimmed/rejected control characters in Bearer tokens across `mcp_http.rs`, `window_hub.rs`, and `mcp_modal.rs`.
- Filtered non-`message` SSE `event:` types in `parse_sse_response` while still counting them against `MAX_MCP_SSE_EVENTS`.

## Follow-ups

- none yet
