# Implicit-state audit 5 item 3: sync copies check the destination stamp

- Session: Windows
- Branch: `fix/audit5-sync-copy-stamp`
- State: in review
- Started: 2026-12-16
- Replaces: new
- Follows: none
- PR: (to be opened)

Findings E1 and E5 of audit 5. A Compare & Sync copy was planned from a scan but ran with
`ConflictPolicy::Overwrite` and no knowledge of the destination, so a file changed (or created) on the
destination since the scan was replaced. Only deletes were re-checked.

What changed:

- `DestExpect` (nothing, or a file's size and whole-second mtime) in `transfer.rs`, with `matches` against the
  destination's `Info`. `TransferOptions::expect_destination` carries it; `transfer_file` compares it with the
  destination it reads (after the recovery paths for earlier attempts, before any conflict decision). A mismatch
  returns the new `SkipReason::ChangedSinceScan`: nothing is written or replaced, any partial file of the
  transfer is removed. The publish itself was already a compare-and-set against the stamp seen at decision time,
  so the window between the scan and the check is the only one this closes.
- `PlannedAction::dest_scanned` is filled by `plan_sync` for file uploads and downloads from the other side of the
  diff entry; `build_transfer_specs` copies it into each spec's options.
- Files pane: the row says "Skipped (changed since the scan)" (`SkipKind::ChangedSinceScan`), the per-file note and
  the saved error text say so too.
- E5: `CompareState` records when a scan finished (`scanned_at`, clock passed in for tests). The dialog shows
  "Scanned N min ago". Apply on a result older than `SCAN_MAX_AGE` (5 minutes) starts a new scan and shows a notice
  instead of applying; the user reviews and presses Apply again.

Tests: `sync_copy_skips_a_destination_changed_since_the_scan`,
`sync_copy_replaces_a_destination_that_is_still_what_the_scan_saw`, `dest_expect_compares_kind_size_and_whole_seconds`
(core, local to local, run on Windows), `planned_copies_carry_the_destination_the_scan_saw`,
`sync_copy_specs_carry_the_destination_stamp_into_their_options` (core, compare), `stale_compare_asks_for_rescan`
(app, pure state with a fake clock).

Review fixes: a forced rescan keeps what the user unchecked (same path, same op, even if the file changed since); the scan time is kept on both the steady and the wall clock (old if either says so); the PROD LOCK question refuses to start a sync whose scan became too old while it was open; copies left alone are counted in one toast per batch; one skip text; the notice follows the scan (redoing, redone); a stamped copy of a folder source is refused; a folder at the destination is reported as changed since the scan; a field the scan did not have (size from a server that omits it) is not compared.

Not covered: age is measured from the end of the scan (not from when the files were read); a ledger Resume after a restart drops the stamp (the transfer then runs without the check); the PROD LOCK `then` closure and the batch toast are gpui paths and not run on Windows; remote destinations over a live server (no fixture here; the check reads the same `Info` for both
kinds); the age text is only redrawn when the dialog redraws (no timer); a destination changed between the check and
the publish is still caught only by the existing publish compare-and-set (it becomes a conflict, as before). The
queue is not told about the skip other than through the file outcome.

## Follow-ups

- A timer so "Scanned N min ago" updates while the dialog is idle.
