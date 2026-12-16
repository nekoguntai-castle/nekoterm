# Implicit-state audit 5 phase 2: lasting status entries

- Session: Windows
- Branch: `fix/audit5-p2-status`
- State: in review
- Started: 2026-12-16
- Replaces: new
- Follows: none
- PR: (to be opened)

Findings A2, A3, B2, E3, F9, G9 of audit 5: states that last (a failed quit write, keychain copies waiting to
be removed, stuck folder checks, an unwritable transfer history) were shown once, as a short toast or on one
Settings page. They are now entries in `lasting_status::Entries` that stay until the state ends or the person
closes them.

## Notes

### Shared parts

- `lasting_status::Entries` (pure): one entry per `Kind` (QuitFailure, KeychainPurge, StuckFolders, LedgerWrite).
  `raise` (news only when new or the text changed), `resolve`, `acknowledge` (closed for every window), `due` and
  `stale` (what a window that shows `shown` still has to show or take back). Process-wide behind `with_entries`;
  `Tick` global and `changed(cx)` wake every window.
- `ToastQueue::push_sticky` / `ToastHost::push_sticky`: a toast that is not pruned by time and is not dropped by the
  cap while older expiring ones exist. `ToastEvent::Closed { id }` is emitted when the person closes a toast.
- `Root::sync_lasting_status` raises/resolves the entries it can see (purge list from settings, stuck checks), and
  shows what is due, only in the window the person is in. `Root::lasting_closed` acknowledges.

### A2 quit write failure

The record `session.write_failed` is no longer cleared when the toast is pushed: it is the entry's payload and is
cleared in the store only when the person closes the entry (`clear_write_failed` still compares with what was shown).

### A3 keychain purge pending

Entry while `keychain_purge_pending` is not empty (text from `keychain_purge_text`), taken back when the list
empties (Retry or Forget in Settings, a successful retry at the next delete). A row delete in the Saved passwords
window whose keychain removal fails now says so in its toast (it was stderr only).

### B2 stuck folders

The process-wide "said" latch consumed by whichever window polled first is gone: the state is an entry
(`Kind::StuckFolders`) shown by the active window, closed for all windows when closed, raised again for a new
episode. `stuck_folders.rs` now only holds the words.

### E3 / F9 transfer ledger writes

`lasting_status::ledger_write(result)` is used by every ledger write (Files `persist_ledger_row`, the shutdown and
cancel paths, in-band persist and cancel, view window cancel): a failure goes to the diagnostics log and raises the
entry, a good write ends it. A red line under the Files transfer list header and History's header shows it.

### G9 quit panel and bounds failures

`SessionStep::Layout` shares the `session.write_failed` record: written when the quit's main-bounds or panel write
fails, never replaces or clears a session-file failure. Worded as "The window layout could not be saved ...".

### Review round 1

- Layout-kind record no longer blocks the session restore (record_blocks_restore), still shown as an entry.
- B2: a tab's start-folder warning (Root::start_notes) stays as a sticky toast in the window in use until closed; the stuck-folders entry is re-checked every 5 s (follow_stuck_checks); every raise/resolve that changes something calls changed.
- Ledger writes: clear_finished_transfers, remove_transfer and the start-up mark_interrupted_transfers go through ledger_write; the entry ends only on a good write of the id that failed first (Entries::ledger_written(id, ok)); background writes hand their answer to the UI thread (ledger_outcome).
- The entries live in a gpui Global (not a process static), so tests that each build an app do not share them. The only static left is the one-shot start-up ledger answer, taken by the first window.
- Stale toasts are taken back in every window; only showing is the window in use's.
- A3: the row-delete warning promises Retry and Forget only when the key is on the pending list.
- G9: the view-window places write at quit is folded into the layout failure (view_window::save_all_bounds_now returns Result).

### Review round 2

- The Linux-only Root tests use `super::gpui_tests::open_test_root` and seed the store with the record before reporting.
- Ledger writes now reach `ledger_outcome` from: Files `persist_ledger_row`, in-band `persist_inband_ledger`, the in-band cancel/restart path (`cancel_inband_for_close`, through a forwarding channel), Transfers `clear_finished` and `remove_persisted`, and start-up `mark_interrupted_transfers`. Not reachable (no window or no UI thread): `Files::shutdown` and its fallback, the file browser drop path, and `TerminalView::drop`; they only log to the diagnostics log.
- The ledger entry ends on a good write of the failed id, or on any good bulk write (clear finished, start-up).
- B2: all start-folder notes of a window are one sticky toast ("N tabs ..."), replaced when the notes change; closing it clears all notes; `close_tab` and `close_pane` drop the note of the pane.
- Purge/stuck raise and resolve run only when the window is Ready, so a window that has not loaded its settings does not undo another's entry.
- `ToastQueue::make_room` never drops the newest toast.
## Tests

- `lasting_status::tests`: entries due / acknowledged / resolved / text change; ledger entry set and cleared;
  purge text.
- `ui::toast::tests`: sticky toast outlives time, not merged, kept at the cap.
- `session_restore::tests`: layout failure shares the record and never hides a session one.

## Not covered

- Tabs that started in another folder: one sticky warning per window (see review round 2); no tab marker or tooltip (sidebar/panes belongs to another branch).
- No gpui test of an entry showing only in the active window (needs two registered windows); the decision is the pure `Entries::due` and `stale`.
- The Linux-only gpui Root tests (layout record vs restore, closing clears the record) were not compiled here (Windows).
- Ledger writes at close (file browser shutdown, `TerminalView::drop`) are logged only (no window left to tell).
- The ledger line does not refresh itself on a window that is not redrawn after a failure.

## Follow-ups

- A status-bar entry for lasting states when `ui.status_bar` is on.
