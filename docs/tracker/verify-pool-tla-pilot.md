# Formal verification pilot: TLA+ model of the SSH connection pool

- Session: Windows
- Branch: `verify/pool-tla-pilot`
- State: in progress
- Started: 2026-12-10
- Replaces: new
- Follows: none

Pilot approved by the owner (2026-12-10). Adds `specs/` with a TLA+ model of the shared SSH
connection pool (`specs/SshPool.tla`) and of session-log rotation (`specs/LogRotation.tla`), the
`formal` workflow that model-checks them with TLC (`scripts/ci/tlc.sh`; JRE and tla2tools.jar
pinned by SHA-256), and a randomized model-based test that drives the real pool through the
same actions (`crates/nekoterm-core/src/ssh/pool_model_tests.rs`). No product code changes.

## Follow-ups

- <none yet>
