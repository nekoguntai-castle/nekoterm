# Formal verification pilot: TLA+ model of the SSH connection pool

- Session: Windows
- Branch: `verify/pool-tla-pilot`
- State: in review
- Started: 2026-12-10
- Replaces: new
- Follows: none

Pilot approved by the owner (2026-12-10). Adds `specs/` with a TLA+ model of the shared SSH
connection pool (`specs/SshPool.tla`) and of session-log rotation (`specs/LogRotation.tla`), the
`formal` workflow that model-checks them with TLC (`scripts/ci/tlc.sh`; JRE and tla2tools.jar
pinned by SHA-256), and a randomized model-based test that drives the real pool through the
same actions (`crates/nekoterm-core/src/ssh/pool_model_tests.rs`). No product code changes.

## Follow-ups

- Log rotation across two processes: TLC confirms the known race (`LogRotationTwoProcesses.cfg`,
  14 states): when two NekoTerm processes log to the same name, one process's log can stop after
  rotation. Fix needs a cross-process lock or a per-process name; the model line flips to `pass`.
- `insert_entry_if_epoch`'s branch that disconnects a replaced, unleased entry looks unreachable
  (a record is removed when its last lease drops). Confirm and delete it, or document why it stays.
- The three-task model with clones (`MaxHeld = 2`) did not finish in 25 minutes locally; the
  nightly model uses one lease per task. Bigger models need TLC's simulation mode or a bigger box.
- Phase 2 (owner's decision): secrets lease, remote edit, in-band transfers (see the plan).
