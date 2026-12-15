# Implicit-state audit 4 item 5: quit write failures are reported at the next start

- Session: Windows
- Branch: `fix/audit4-quit-write-failures`
- State: in review
- Started: 2026-12-14
- Replaces: new
- Follows: none
- PR: <number, once opened>

Finding B4. At quit, a failed write of the session file (or a data folder that could not be found) and a
failed write of the update restart file went to stderr only; the installer started anyway, and the next
start found no file and opened nothing without saying why.

What changed:

- `update/restore.rs`: `RestartFile { NotWanted, Written(n), Failed(reason) }` (the quit's result for the
  restart file), `restart_report` (the decision: the warning text, or None) and `bound_reason`.
- `update/state.rs`: `PendingRow` carries `restart_file` (stored as the row field `restart_file`);
  `restart_file_expected` reads it back for this executable (fresh rows only).
- `window_hub.rs`: `write_all_windows_restore_snapshot` returns the `RestartFile`; `start_installer` stores
  it in the row before the installer starts. `write_session_snapshot_now` records a failed session-file
  step (also a missing data folder) as `session.write_failed` and clears an older record when a quit
  worked. `session_restore::remove_gen` now returns its `io::Result`.
- `root.rs`: at start, `reopen_after_update` shows the restart warning; `report_session_write_failure`
  shows the session warning once and clears the record.

Tests (pure): `a_missing_restart_file_after_an_install_quit_is_reported` (restore.rs),
`a_failed_session_write_at_quit_is_reported_next_start` (session_restore.rs),
`the_restart_file_outcome_travels_in_the_pending_row` (state.rs), and a reason-bounds test.

Review fixes: the session record keeps its kind (`write` or `remove`) and a failed removal has its own
wording; the start clears the record it showed only if it is still that one (compare-and-remove); failed
clears and a failed `remove_gen` are logged; the restart note is dropped from the row once reported
(`clear_restart_file`; `clear_pending_rows` ignores that field when matching rows), so it cannot repeat
for 30 days when the update check does not clear the row. Tests added: `the_quits_restart_file_step_becomes_an_outcome`,
`a_failed_session_file_removal_is_worded_as_a_removal`, `the_start_clears_only_the_record_it_showed`; the row test
also covers the stored field and `clear_restart_file`. `start_installer` itself needs gpui, so only the row it
stores (`PendingRow::to_value` plus `upsert_pending`) is tested.

Not covered: no gpui test of the toasts (the toast calls are one line each after the pure decision). If the
data folder or the store is what failed, the record itself cannot be written and stderr is all there is.
The restart check reads the settings the window started with, so it relies on the pending row still being
there at window start (the update controller clears it through a background write).

## Follow-ups

- None yet.
