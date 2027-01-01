# Multi-host command runner and session flight recorder

- Session: Linux
- Branch: `feat/multi-host-runner-and-flight-recorder`
- State: in review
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

- Built: both features, docs (`docs/features/multi-host-runner.md`, `docs/features/flight-recorder.md`)
  and `scripts/e2e-multi-runner.sh`, `scripts/e2e-flight-recorder.sh`. Both were also looked at in the
  running app on Linux (software rendering).
- Independent reviews of both parts (14 and 15 findings), repeated on the fixes until nothing was left
  that had to be fixed before merging.

## Follow-ups

- Runner: sort failed hosts to the top of the results.
- Redaction of passwords in commands is best effort. Known misses: unlisted wrappers (`watch`,
  `timeout`), prompts that end in `%` or `>`, a runner's option right before the command.
- Runner: a system keychain that locks during a run can show its own unlock window.
- Not tried with a real security key. Not run on Windows or macOS.
- Flaky test, not from this branch: `status_bar_updates_scrollback_and_clears_on_bottom` failed 11 of 800
  runs on the base commit and 10 of 800 here, with 32 at once. The badge's data is right each time.
  Likely cause: gpui does not record debug bounds again when it reuses a cached view, so an extra
  redraw hides the badge from the test. Checking the view's render count instead should settle it.
- Flaky test, not from this branch (`nekoterm-store` is unchanged here):
  `ai_threads_crud_cascade_and_ordering` failed 2 of 6 runs alone. `ORDER BY updated_at DESC, created_at
  DESC` has no tie-break, so two threads stamped in the same millisecond can come back in either order.
- The CI image has no `sftp-server`, and its unit job sets `NEKOTERM_SSH_TESTS=skip`, so the library
  tests that use one (walk, remote edit, undo, flight recorder) pass there without running. They run on
  a developer's machine. Adding `openssh-sftp-server` to the image would let them run in CI.
