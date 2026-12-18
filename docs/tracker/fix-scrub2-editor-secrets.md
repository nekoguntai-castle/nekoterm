# Scrub 2 stream 4: bookmark editor and saved-password fixes

- Session: Windows
- Branch: `fix/scrub2-editor-secrets`
- State: in review
- Started: 2026-12-18
- Replaces: new
- Follows: none
- PR: (not opened yet)

Fixes from bug scrub 2 and the workflow review, one commit each:

- A1e-1, A1e-7: a Local bookmark's shell arguments are a list (`FormModel.args: Vec<String>`) edited in the same
  one-argument-per-row window Settings uses (`list_edit`), so a Windows path keeps its backslashes. The typed
  Unix-quoting `split_args` / `join_args` are gone. Stored bookmarks are unchanged.
- A1e-2, A1e-3: the password and passphrase rows are decided by one function (`form::auth_rows_for`: the login choice, plus
  a row for a saved password or passphrase so it can still be removed). `typed_secrets` ignores a row that is not shown,
  and a choice that hides a row clears what was typed there, with a one-line toast. "SSH agent" says it tries the agent
  and then the key file, and shows the key rows (the stored mapping `[Agent, PublicKey]` is unchanged).
- A1g-8: one value that does not open no longer fails the Saved passwords list: its row is marked "cannot be read" and
  can still be deleted (`secrets_ui::mark_rows`, `keychain_keys`, `is_row_error`).
- A1c-1: a password deleted on this computer is not pulled back by the next sync (`nekoterm-store` `sync.rs`, the
  `(Absent, Some)` arm uses the password baseline; `secrets_kept_deleted` also stops the apply step from importing it as
  "missing here"). The file is left as it is: no delete is pushed.
- B3-1: a quick connect that logged in by one hidden keyboard-interactive password prompt keeps the password for "Save as
  bookmark" (`keeps_quick_password` takes the method the password was typed for).
- B3-10: a "Jump host" row in Basics (picker of saved bookmarks, Remove, Add another); the Advanced "Jump hosts" section only
  shows for a typed host or several hops. Advanced keeps "Login methods and order" (always shown, so another order can
  be started) but no longer repeats the key passphrase.
- B3-14: a new SSH bookmark's Port (also one prefilled from a quick connect) is empty with "22" as the placeholder; an
  empty port is saved as 22.

Review round 1 (same branch): the sync rewrite now carries the kept-deleted password in the file (`apply_sync` export
loop); the Sync preview and result say "N passwords deleted here are still in the shared file."; `specs/Sync.tla` has
`DelSecret`, `Kept` and the property `KeptDeleteStays` (TLC could not be run: no Java on the machine, so the model is
unchecked); the typed-secret clearing runs after `revalidate` and the toast names a password or a passphrase; a wrong
vault key (`WrongPassword`) fails the scan again; the two `bg_pack` tests no longer use a shared folder name or assume
the folder is gone at once.

Tests: see each commit. gpui tests do not run on Windows; the editor's decisions are pure functions with unit tests. Not
covered: nothing was seen on screen; `scripts/e2e-app.sh` (tab count to the Unlock button changed from 8 to 9, in
`scripts/lib-editor.sh`) and the other e2e scripts run on Linux CI only. The TLA+ model `specs/Sync.tla` was not edited.

## Follow-ups

- An inline jump host's own Port field (`HopForm`) is still prefilled with 22.
- A sync that deletes a password does not delete it from the shared file or the other computers; a choice to do that
  (and a model of it) is not built.
- `specs/Sync.tla` changes (`DelSecret`, `Kept`, `KeptDeleteStays`) still need a TLC run.
