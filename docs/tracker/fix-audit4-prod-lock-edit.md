# Implicit-state audit 4 item 1: Production lock during a remote edit

- Session: Windows
- Branch: `fix/audit4-prod-lock-edit`
- State: in review
- Started: 2026-12-14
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
  keep uploading", shown in the edits bar), and a Production question is asked once per lock-on
  period (`EditSession::hold_for_prod`; `prod_asked`). Yes: `confirm_prod` (only while the reason
  is still `ProdLocked` and the lock is on) marks the session confirmed and the poll uploads the
  save. No or a dismissed dialog (not detectable): the file stays held, and the edits bar's
  "Upload to Production..." button asks again.
- `FilesView::set_prod_lock` releases held saves when the lock goes off
  (`EditManager::release_prod_holds`) and tells open edit-conflict dialogs the new lock state.
- `EditConflictDialog` takes the lock: with it on, Overwrite needs the "Allow overwriting on
  Production" box (`overwrite_allowed` reuses `ConflictDialog::action_allowed`).

Tests (Windows, unit): `prod_lock_turned_on_mid_edit_holds_the_next_upload`,
`edit_conflict_overwrite_under_prod_lock_needs_arming`.

Linux gpui tests (not run on Windows, checked by eye): `prod_lock_on_unconfirmed_edit_is_held_then_released`,
`edit_conflict_dialog_ignores_unarmed_overwrite_after_lock_turns_on`. `on_edit_read` now looks up the
connection after the hold decision, so a save is held with or without one.

Not covered: the upload itself after the lock goes off is not observed (no connection in the
harness); the hold question is not closed on disconnect (a late Yes is harmless: the epoch check
drops it).

## Follow-ups

- A gpui test for the hold in `on_edit_read` (Linux CI).

Each lock-on period asks once: `release_prod_hold` clears `prod_confirmed`, and an answer to a
question of an earlier period is ignored (`FilesView::prod_period`, bumped when the lock goes off).
The question speaks of edits to this file, since a Yes covers later saves of the session too.
