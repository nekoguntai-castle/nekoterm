# Multi-host command runner and session flight recorder

- Session: Linux
- Branch: `feat/multi-host-runner-and-flight-recorder`
- State: in progress
- Started: 2027-01-01
- Replaces: new
- Follows: none
- PR: pending

Two parts:

1. Run one command on many SSH bookmarks without opening a tab for each (bounded concurrency,
   saved credentials only, strict host keys, Watch only hosts excluded, PROD confirmation, diff
   against a baseline, redacted Markdown/JSON/CSV export).
2. A per-tab timeline kept in memory only: shell commands, file operations, connection events and
   notes, with guarded undo for renames and inline edits, and redacted export.

## Progress

- Done: the engine, `crates/nekoterm-core/src/ssh/multi_exec.rs`, with tests against an in-process
  SSH server.
- Done: the runner's model, connector and dialog (`multi_runner*.rs`), with unit and window tests.
  Not yet seen in the running app.
- Open: flight recorder model, capture and drawer, independent review, docs.

## Follow-ups

- none yet
