# CI pipeline 2x speed improvements (Phases 1-3)

- Session: Linux
- Branch: `ci/speed-2x`
- State: in progress
- Started: 2027-01-01
- Replaces: new
- Follows: none
- PR: pending

Multi-phase CI speedup targeting 100%+ end-to-end throughput improvement across `changes`, `audit`, `build`, `test`, `lint`, `cross-windows`, `docker`, and `e2e` jobs:
- Phase 1: pre-baked `cargo-audit` in `nekoterm-ci-linux` image, unified `nekoterm-core` feature set across `build`/`test`/`docker` (eliminating 3x `nekoterm-core` compile in `build`), eliminating double `nekoterm` compile + 0-doctest `--doc` + skipped Docker integration binaries + nextest 268 MB per-test spawn overhead in `test`, tuning `codegen-units`/`opt-level`/binary stripping, sweeping stale hashed duplicates in `prune-target-cache.sh`, shallow `changes` gate with self-tests moved to `lint`, `CROSS_SKIP_CLIPPY=1` on `x86_64-pc-windows-msvc`, and `-Z threads` parallel frontend where safe.
- Phase 2: pre-baked Docker fixture images (`sshd`, `telnet`, `inband`) in `CI_REGISTRY`, eliminating Wave 2/3 E2E spillover (`gui`/`mixed`), deterministic slot Xvfb displays (dropping 2s stagger), persistent `xinput.py --daemon`, blind-sleep reduction with event-driven waits in top Wave-1 E2E scripts, and direct test-binary execution in `docker` scripts without `.cargo-lock` contention.
- Phase 3: structural compilation improvements (crate decoupling / `gpui` feature alignment / parallel frontend evaluation).

## Follow-ups

- Monitor post-merge warm & cold CI run timings across PRs and merge-queue batches.
