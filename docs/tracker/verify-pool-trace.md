# Formal verification phase 3: trace validation of the SSH connection pool

- Session: Windows
- Branch: `verify/pool-trace`
- State: in review
- Started: 2026-12-12
- Replaces: new
- Follows: `verify-pool-tla-pilot.md`

Checks that real pool runs are behaviours `specs/SshPool.tla` allows.

- Cargo feature `pool-trace` of `nekoterm-core` (off by default, never in a release build; test builds with `--all-features` compile it in, inert without `NEKOTERM_POOL_TRACE`; guarded by
  `scripts/ci/check-no-test-hooks.sh`): `src/ssh/pool/trace.rs` and `ptrace!` calls in `pool.rs`
  write one JSON line per transition to the file named by `NEKOTERM_POOL_TRACE`, numbered under
  the pool's own lock. With the feature off the calls expand to nothing.
- `specs/SshPoolTrace.tla` + `scripts/ci/pool-trace.js` (trace to TLA+ module; TLC 1.7.4 has no
  `Json` module) + `scripts/ci/pool-trace.sh` (runs TLC, finds the first unmatched event).
- Pull requests: `models.txt` runs three hand-written valid traces and one invalid trace
  (`specs/traces/`).
- Nightly: `formal` workflow job `pool-trace` records the pool's in-process tests (none of the
  Docker SSH tests uses the pool) and checks every run.

Details and the places where the trace is looser than the spec: `specs/README.md`.

## Follow-ups

See the final report of the session for CI results and findings.
