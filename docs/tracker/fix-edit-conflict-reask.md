# Remote edit: fixes found by the model (conflict asked again, read error shown, false conflict, stale reason)

- Session: Windows
- Branch: `fix/edit-conflict-reask`
- State: in review
- Started: 2026-12-11
- Replaces: new
- Follows: `verify-remote-edit-model.md`
- PR: not opened yet

Fixes for the four follow-ups of `verify-remote-edit-model.md`, each with a regression test:

- A conflict question closed by a link change drops the conflict too (`EditSession::drop_conflict_to_reask`
  from `set_link`), so the file is uploaded again when the link is back and the question opens
  again if the server still differs. `force_upload_edit` with an upload already running asks again
  instead of returning silently.
- A lasting read error (`Io`) shows "could not read the file" with one toast and is not read again
  until the next save (`EditSession::read_failed`). A file that changed during the read stays silent.
- An upload that errors after its rename landed reads the server copy; when it is the snapshot the
  edit counts as uploaded with the new baseline (`landed_baseline`), so the next save is not a false
  conflict.
- A poll that sees a newer stamp forgets the failure reason of the older save
  (`EditSession::forget_stale_reason`).

`specs/RemoteEdit.tla` follows the fixed code; the `RemoteEditConflict`, `RemoteEditReadErr` and
`RemoteEditBaseline` configs now pass (`specs/models.txt`). The gpui tests in `files/mod.rs` run on
Linux and in CI only.

## Follow-ups

- When the recovery read after an error fails too (the connection is gone), the baseline stays old
  and a later save can still report a false conflict. Remember the hash that may have landed.
- The upload recovery itself (`upload_from_edit` against a server that fails after the rename) has no
  test; the pure part (`landed_baseline`) does.
