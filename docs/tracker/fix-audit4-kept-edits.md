# Implicit-state audit 4 item 7: kept unsent edits keep their origin and are reported

- Session: Windows
- Branch: `fix/audit4-kept-edits`
- State: in review
- Started: 2026-12-15
- Replaces: new
- Follows: none
- PR: (not opened yet)

Findings E1, E2, E7, E8.

What changed:

- E1: every file moved to `edit-kept/<date>-<time>/` gets an owner-only `<name>.origin` text file
  (host label, `user@host:port`, remote path, last successful upload or "never";
  `edit::origin_text`). Each session also records the same text as `<id>.origin` in its
  `edit-tmp` session folder (written at start and at each upload), so the start-up sweep carries
  it to files it recovers; without a record the sidecar says "Origin: unknown". The pane-close
  path (`stop_edits_keeping_quietly`) stores the sentence and folder (`kept_on_close`) and
  `Root` raises the same warning toast with Open folder as the Down path.
- E2: the sweep runs once per app start from `Root::start_edit_sweep` (first window to claim it,
  background executor), not in `FilesView::new`; when it recovered files one warning toast with
  Open folder says how many (`edit::sweep_toast_text`).
- E7: `KeepReport::interrupted` lists kept files whose upload was registered when they were kept;
  `stopped_text` names them "Upload interrupted (may have reached the server)" apart from
  "Not uploaded".
- E8: `edit::bar_order` puts conflict, not uploaded, uploading files before synced ones; the bar
  has a tooltip with every file (`edit::bar_tooltip`).

Tests (Windows, unit): `kept_file_records_host_and_remote_path`,
`start_sweep_with_recovered_files_reports_a_count`,
`down_during_upload_labels_the_file_as_interrupted`, `edits_bar_lists_unsent_files_first`.

Not covered: the toasts and the bar tooltip are not exercised by a gpui test (gpui tests do not
run on Windows); the window-close path (all panes shut down together) raises no toast; the
Windows owner-only mode of the sidecar is the platform default of `write_owner_only_atomic`.

## Follow-ups

- A gpui test for the close-path toast and the start-up sweep toast (Linux CI).
- A "Kept edits (N)" list entry in the UI (E1 suggestion); the sidecar files are the first step.
