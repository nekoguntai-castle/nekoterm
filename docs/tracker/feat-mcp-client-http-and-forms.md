# Streamable HTTP MCP Client, Vault-Backed Auth Tokens, and Schema-Driven Tool Forms

- Session: Windows
- Branch: `feat/mcp-client-http-and-forms`
- State: in progress
- Started: 2026-12-23
- Replaces: new
- Follows: docs/tracker/feat-mcp-client-persistent.md
- PR: (pending)

PR B3 of external MCP client support:
- Added vault-backed per-server MCP auth tokens in `nekoterm-store` (`MCP_META_OWNER = "meta:mcp"`, zero schema migration, validated `server_id`, `Store::mcp_server_token_key`, `save_mcp_server_token`, `delete_mcp_server_token`, `lease_mcp_server_token` under `LockToken`/`Leased` so vault lock wipes leases immediately, plus backend migration and location detection in `secrets.rs`).
- Added Streamable HTTP MCP client transport in `nekoterm-core` (`mcp-http` feature using existing `ureq`/`rustls`/`zeroize` dependencies with zero `Cargo.lock` changes):
  - Backwards-compatible `McpTransportKind` (`Stdio` default / `StreamableHttp { url, auth_source }`) and `McpAuthSource` (`None` / `Vault` / `Env { var }`) on `McpServerConfig` and `McpExecutionKey`.
  - Strict HTTPS-remote / HTTP-loopback-only URL validation, `max_redirects(0)` with explicit 3xx refusal, `RootCerts::PlatformVerifier` + `tls_crypto_provider()`, bounded 1 MiB `application/json` and incremental `text/event-stream` (SSE) parsing (max 1024 events), `Mcp-Session-Id` propagation, HTTP 404 session-expiry handling, best-effort 2 s `DELETE` teardown on `Drop`, per-request `McpHttpAuthResolver` callback, and Bearer token scrubbing from all errors/`Debug`.
  - Unified `McpClientManager` pooling across Stdio and Streamable HTTP plus vault-epoch-guarded `evict_vault_sessions()`.
- Wired `AppRuntime` (`window_hub.rs`) with request-time `Env` / `Vault` auth resolution and vault-lock eviction (`window_hub.rs` + `Root::on_vault_locked`); extended `McpServersDialog` (`mcp_modal.rs`) with Stdio / Streamable HTTP Add & Edit flows, masked Vault token input, automatic Vault token cleanup on delete or auth change, and secret-free HTTP confirmation details.
- Added schema-driven **Form / Raw JSON** manual MCP tool argument runner in `AiPanel` (`ai_panel.rs`) supporting `string`, `integer`, `number`, `boolean`, and string `enum` (up to 24 fields), inline validation, lossless Form <-> Raw JSON switching, and automatic Raw JSON fallback for complex schemas.
- Updated `docs/features/mcp.md`.

## Follow-ups

- none yet
