# Implicit-state audit 4 item 8: update restart restores from the session file

- Session: Windows
- Branch: `fix/audit4-update-restart-session`
- State: in review
- Started: 2026-12-14
- Replaces: new
- Follows: none
- PR: (not opened yet)

Finding B3: an update restart reopened less than a quit (one window, panes as separate tabs, no
folders) and overrode "Restore last session", and the session file was then overwritten by the
smaller result.

## Notes

- The source of a start is now one pure decision: `session_restore::plan_start(StartFacts,
  update_tabs, session) -> StartPlan { source: StartSource, session, update_tabs }`, with
  `StartSource` = `Startup` (no update tabs: the usual rules), `UpdateFile` (today's restart),
  `SessionPlusUpdate` (owner's decision 1a: reopen the session file, the update file only adds).
  `session_will_restore` is the single test for "the session file is what this start restores"
  (mode Last session, no command-line request, empty window, this quit's session write did not
  fail, the file holds a tab).
- `tabs_session_lacks` defines "tabs the session lacks": records matched one for one against the
  session's leaf panes (all windows); a matched record is skipped, the rest are kept in order.
- `Root::reopen_after_update` carries the plan out (`restore_session_snapshot` is the old
  restore code, extracted from `restore_on_startup`); extra tabs open `NewTabBehind` so the
  session's active tab stays in front. With Restore last session off (or Layout) behaviour is
  unchanged.
- Item 5's warnings: the restart-file failed/missing warning and the "rejected file" info toast are
  skipped when the session file restores (nothing is lost); a failed session write still warns and
  makes the update file the source (the session file on disk is old).
- Docs: docs/features/updates.md, docs/usage.md.

Tests (unit, ran on Windows): `update_restart_with_last_session_on_restores_the_session_windows_and_splits`,
`the_source_is_the_update_file_when_last_session_is_off_or_cannot_restore`,
`without_update_tabs_the_usual_start_rules_apply`, `a_tab_in_both_files_is_opened_once`. Not
covered: a gpui test of `reopen_after_update` (gpui tests do not run on Windows); a quick connect
whose text the session cleaned differently from the update file would be opened twice.

## Follow-ups

- A gpui test of the full start (two windows, split, update file) on Linux CI.
- Extra update tabs that belong to a second window all open in window 1: TabRecord has no window index (kept on purpose, documented).
- A session file older than the quit's restart file (by more than 2 minutes, session_file_is_current) is not restored; the quit's own skipped or unrecorded failed session step is guarded this way, not by a record.
- The guard only catches a session file older than the restart file; a file rewritten later (another running instance) passes. Recording the session file's length or hash in the restart file would link them exactly.
- With no usable restart file (none, or rejected) the session restores as on a normal start, and the restart-file warning is not shown even if that session file is stale.
