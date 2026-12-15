# Implicit-state audit 4 item 17: restore notices name tabs, key releases retried, close chord, .part leftovers

- Session: Windows
- Branch: `fix/audit4-small-states`
- State: in review
- Started: 2026-12-14
- Replaces: new
- Follows: none
- PR: (not opened yet)

Findings B8, C8, C9 and E9, each one pure decision with a unit test.

- **B8** `session_restore::LeftOut` gained `titles` (the first `MAX_LEFT_OUT_TITLES` = 10 left-out tabs: unreadable, over
  the per-window limit, in windows past the limit; the name the user gave the tab, else its cleaned title).
  `left_out_titles_clause` turns them into `Left out: "a", "b" and N more.` and `LeftOut::message` appends it. The update
  restart file got the same (`Snapshot::left_out_titles`, `left_out_message(n, titles)`). Counts a writer recorded
  without titles (`dropped`, `dropped_tabs`) stay counts: the clause says "and N more" for them.
- **C8** (review fixes below) `OwedReleases` in `remote_desktop_view.rs`: a key release the session refused (`try_send` false) is kept (at most
  64) and sent again, oldest first and before anything later, at the start of every key, modifier and mouse handler
  (`flush_owed_releases`). All release paths use it (focus loss, key up, replaced key, modifier sync). Cleared when a new
  session starts. The modifier held before the focusing click is not synced on mouse down (the audit's second half of
  C8): not done.
- **C9** `notice_view`: the What's new and Reconnect tabs read the key bound to Close pane (`close_chord`), and say the
  tab's x button when none is bound.
- **E9** core `remove_leftover_temp_files` (only regular files with a temporary name directly in the folder; links,
  directories and other paths are kept). App: `InbandPaneState` models `Leftovers` (Unchecked, Probing, Found, Clear),
  read once per download folder off the UI thread, compare-and-set against the folder asked about. The receive offer and
  manual receive banners show "N unfinished download files ..." with **Remove**; the result is a notice.

Review fixes: E9 a temporary file of a transfer running in this process (registry in `DirSink`, by name) or written to in the last 10 minutes is neither listed (`list_removable_leftovers`) nor removed (checked again per file); the answer lives in the offer or picker state, so each new offer reads again; "already gone" is counted apart (`LeftoverRemoval::gone`). C8 a retry loop (`ensure_owed_pump`, every 100 ms, ends when nothing is owed or the session is gone) sends owed releases without more input, and while any is owed new presses, clicks and modifier presses are dropped (`input_allowed`). B8 a double quote in a title becomes a single quote.

Tests: `left_out_message_names_the_dropped_tabs` (session and update), `a_refused_key_release_is_retried`,
`notice_cards_read_the_bound_close_chord`, `leftover_download_files_are_offered_for_the_folder_that_holds_them`,
core `leftover_temporary_files_are_removed_only_when_they_are_ours`. All failed before the change.

Not covered: the gpui banner row and the background read/remove tasks (not run on screen; no gpui test added); item 9
(password location) and item 7 (kept edits) touch none of this code.

## Follow-ups

- Sync modifiers held before a focusing click on mouse down (rest of C8).
- Pointer button release (`buttons: 0`) is still a plain `try_send`.
