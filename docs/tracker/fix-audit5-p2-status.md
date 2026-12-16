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

## Tests

- `lasting_status::tests`: entries due / acknowledged / resolved / text change; ledger entry set and cleared;
  purge text.
- `ui::toast::tests`: sticky toast outlives time, not merged, kept at the cap.
- `session_restore::tests`: layout failure shares the record and never hides a session one.

## Not covered

- The per-tab "started in the home folder" notice stays the existing per-pane toast; only the app-wide state moved.
- The view-window quit bounds write (`view_window::save_all_bounds_now`) still reports to stderr only.
- No gpui test of the toast showing in the active window only (gpui tests do not build on Windows).
- The ledger line does not refresh itself on a window that is not redrawn after a failure.

## Follow-ups

- A status-bar entry for lasting states when `ui.status_bar` is on.
