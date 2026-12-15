# Implicit-state audit 4 item 7: kept unsent edits keep their origin and are reported

- Session: Windows
- Branch: `fix/audit4-kept-edits`
- State: in review
- Started: 2026-12-14
- Replaces: new
- Follows: none
- PR: (not opened yet)

Findings E1, E2, E7, E8, and the review of the first commit.

What changed:

- E1: every file moved to `edit-kept/<date>-<time>/` gets an owner-only note beside it,
  `.<name>.nekoterm-origin` (`edit::sidecar_name`): host label, bookmark name (own line, when the
  connection came from one), the live `user@host:port` (not the bookmark key), the remote path
  (filtered like toasts: no control, bidi or invisible characters) and the last successful
  upload or "never" (`edit::origin_text`). A kept name is used only when it and its note are both
  free, and the note is created first with `create_new` (no replace): a kept file of the user,
  even one named like a note, is never overwritten. The note is created with the owner-only
  open options and `platform::restrict_file` (a protected DACL on Windows; that function has its
  own DACL test in `nekoterm-core`, there is no second one here). Each session also records the
  same text as `<id>.origin` in its `edit-tmp` session folder (written without an fsync: it runs
  on the UI thread at each upload), so the sweep carries it to files it recovers; without a
  record the note says "Origin: unknown".
- Pane close: `stop_edits_keeping_quietly` stores the sentence and folder (`kept_on_close`) and the
  root shows the same warning toast with Open folder as the Down path. Window close / quit: no
  toast can be shown, so every kept folder gets a `.unannounced` marker (`keep_files`), removed by
  `mark_announced` when a toast or notice covered it; the next start-up sweep reports the folders
  still marked in the same toast and clears the markers (`take_unannounced`). The close question
  names the kept folder's absolute path (`edit::note_kept_root`, used by `CloseDecision::describe`).
- E2: the sweep runs once per app start from `Root::start_edit_sweep` (first window to claim it,
  background executor), also when the store failed to open. The result is shown in the first open
  window (`window_hub::toast_open_folder_any_window`) or kept for the next window
  (`stash_sweep_toast`). `SweepReport` counts `failed` folders (could not be cleaned) and
  `unannounced` folders; the toast says each.
- E7: a file is "Upload interrupted (may have reached the server)" when an upload of exactly its
  current version is running at the stop, or ended with a transport error (`upload_error_unsure`,
  recorded as `EditSession::upload_unknown` with `upload_stamp`) and the file was not saved again
  since (`upload_cut_off`). Both orders (Down first, or the upload fails first) give the same
  label; a newer save is "Not uploaded".
- E8: `edit::bar_order` puts conflict, not uploaded, uploading files before synced ones; the bar
  has a tooltip with every file.

Tests (Windows, unit): `kept_file_records_host_and_remote_path`,
`kept_files_named_like_a_sidecar_both_survive`, `start_sweep_with_recovered_files_reports_a_count`,
`unannounced_kept_folder_is_reported_once_by_the_next_sweep`,
`upload_outcome_unknown_counts_only_for_the_version_sent`,
`a_failed_upload_then_down_is_interrupted_unless_saved_again`,
`down_during_upload_labels_the_file_as_interrupted`,
`mixed_report_names_interrupted_and_unsent_files_apart`, `edits_bar_lists_unsent_files_first`.
Linux gpui (not run on Windows, checked by eye): `closing_a_browser_keeps_unsent_edits_and_hands_over_the_toast`
(the view's side of the pane-close toast).

Not covered: the root's own toast on pane close, the delivery to another window and the tooltip are
not exercised by a gpui test; the bookmark name is looked up off the UI thread when the browser
is made, so an edit started in the first instants may not have it yet; no Windows DACL test of the
note here.

## Follow-ups

- A gpui test of `Root` pane close raising the toast.
- A "Kept edits (N)" list entry in the UI (E1 suggestion); the notes are the first step.

## Second review round

- Window close: `begin_window_shutdown` takes the kept-on-close text and, in a deferred step, shows it in
  another open window that is not closing (`toast_open_folder_any_window` skips closing windows), then
  clears the marker; with no such window the folder keeps its marker for the next start.
- The sweep no longer clears markers when it starts: it returns them (`SweepReport::markers`, also for
  the `recovered-*` folders it makes) and they are cleared only after a toast was shown (any window,
  or the stashed message in the next window). A message nobody saw is said again at the next start.
- The note's Connection line uses the user the server accepted (`conn.user()`) and brackets an IPv6
  host (`edit::connection_text`). The bookmark name is read with `store().get_bookmark` on the
  background executor (the same off-UI-thread store reads as `connect::flow::prepare` through
  `app::bg_in`). A later change of the origin (the name arrives after the connection) rewrites the
  `<id>.origin` records of running sessions.
- A torn `<id>.origin` copy (no final `Last upload:` line) is not trusted by the sweep: "Origin: unknown".
- The model test ignores the marker and the notes when it looks for user files.

## Third review round

- `window_hub::announce_kept_on_close` (deferred): says the kept folder in another open window that is
  not closing and then clears the marker; during an app quit, or with no other window, nothing is said
  and the marker stays for the next start. gpui tests: two windows, one closing; single window; quitting.
- A recovered folder's marker is in `SweepReport::markers` only when the session folder was removed and
  the recovery counted in the toast; otherwise the folder keeps its marker and the next start says it.
  Marker removal errors (other than "already gone") are logged.
- `connection_text` leaves out `user@` when the user is empty. `<id>.origin` is rewritten through a
  temporary file and a rename, so a crash keeps the old whole record.
