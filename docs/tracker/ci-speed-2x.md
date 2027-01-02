# CI pipeline 2x speed optimization

- **State:** in review
- **Branch:** `ci/speed-2x`
- **Owner:** the owner
- **Baseline (Forgejo CI, PR #498):**
  - Run #1666 (cold): 2,588s total job-time (43.1 job-min), ~11.5m uncontended wall
  - Run #1670 (warm): ~1,750s total job-time (~29 job-min), ~7.5m uncontended wall
- **Scope (Phases 1–3):**
  - Phase 1: pre-baked `cargo-audit 0.23.0` in `nekoterm-ci-linux`, unified `nekoterm-core` features across `build`/`update-hooks`/`docker`, `[[bin]] test = false` + `[lib] doctest = false` + `check-no-doctests.sh`, `compile-unit-tests.sh` + parallel `libtest` (`TEST_JOBS=8`), `[profile.ci-test]` `codegen-units = 64` + `opt-level = 0` on `nekoterm`, `SKIP_FLOOD=1` in sshd fixture, `prune-target-cache.sh` stale duplicate-hash pruning, shallow `changes` gate (`fetch-merge-base.sh`) with parallelized CI helper self-tests, stripped staged artifacts, `build` cache save restricted to scheduled/manual runs, `CROSS_SKIP_CLIPPY=1` on `x86_64-pc-windows-msvc` (full Clippy on `aarch64-pc-windows-msvc`).
  - Phase 2: pre-baked digest-pinned Docker fixture images (`sshd`, `telnetd`, `inband`, `resilient`) with byte-for-byte context SHA-256 fallback, direct pre-built Docker test binary execution via `NEKOTERM_DOCKER_ARTIFACTS_JSON` (no `.cargo-lock` contention), deterministic `NEKOTERM_E2E_DISPLAY` per slot (dropping the 2s stagger), higher `E2E_JOBS`, event-driven waits in the slowest E2E scripts (`e2e-update.sh`, `e2e-secrets-offers.sh`, `e2e-secrets.sh`, `e2e-telnet.sh`, `e2e-sftp-browser.sh`).
  - Phase 3: parallel rustc front-end (`-Z threads=8` via `RUSTC_BOOTSTRAP=1`) on `build`, `test`, `docker`, and `cross-windows` while keeping `lint` on pure stable Rust so every PR enforces zero unstable feature/API usage.
- **Follow-up (deferred):** splitting `crates/nekoterm` (399k LoC) into smaller workspace crates once concurrent feature branches settle.
