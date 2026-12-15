# Implicit-state audit 4 item 1: Production lock during a remote edit

- Session: Windows
- Branch: `fix/audit4-prod-lock-edit`
- State: in review
- Started: 2026-12-15
- Replaces: new
- Follows: none
- PR: (not opened yet)

Finding E3. The Production SFTP lock was checked only when "Edit in local editor" started. A lock
that turned on later (bookmark tagged Production, SFTP lock setting switched on) did not stop the
uploads of later saves, and the overwrite question for a file changed on the server
(`EditConflictDialog`) had no arming step, unlike the transfer `ConflictDialog`.

What changed:

- `EditSession::prod_confirmed` records whether the start was confirmed for Production
  (`Msg::EditStarted` carries it; `EditManager::mark_prod_confirmed`).
- `edit::prod_hold_needed(lock_on, confirmed)` decides. In `FilesView::on_edit_read`, a save whose
  content differs from the server's is not uploaded while the decision says hold: the snapshot is
  dropped, the session gets `UnsentReason::ProdLocked` ("Production lock turned on: confirm to
  keep uploading", shown in the edits bar), and the Production question is asked once per saved
  version (`EditSession::hold_for_prod`). Yes: `confirm_prod` marks the session confirmed and the
  poll uploads the save. No (or the dialog closed): the file stays held; the next save asks again.
- `FilesView::set_prod_lock` releases held saves when the lock goes off
  (`EditManager::release_prod_holds`) and tells open edit-conflict dialogs the new lock state.
- `EditConflictDialog` takes the lock: with it on, Overwrite needs the "Allow overwriting on
  Production" box (`overwrite_allowed` reuses `ConflictDialog::action_allowed`).

Tests (Windows, unit): `prod_lock_turned_on_mid_edit_holds_the_next_upload`,
`edit_conflict_overwrite_under_prod_lock_needs_arming`.

Not covered: no gpui test of the dialog or of `on_edit_read` (gpui tests do not run on Windows);
a session confirmed at start stays confirmed if the lock turns off and on again; a second
confirmation dialog can stack if the user saves again while the first is still open.

## Follow-ups

- A gpui test for the hold in `on_edit_read` (Linux CI).
