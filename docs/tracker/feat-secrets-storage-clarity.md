# Saved passwords: say where they are kept, offer a master password

- Session: Windows
- Branch: `feat/secrets-storage-clarity`
- State: in progress
- Started: 2026-12-11
- Replaces: new
- Follows: `fix-secrets-window-storage-change.md`
- PR: none yet

On Windows the default storage (Automatic) is Credential Manager, and the Saved passwords window
only said "kept in the system keychain", so users took the vault for broken and found no way to
set a master password.

- One helper names the OS store and what protects it (`nekoterm_core::platform::keychain_names`).
- Saved passwords window (keychain case): names the store, says no master password is needed and
  that the passwords are not in a copy of the data folder (Import / export carries them); button
  "Use a master password instead..." switches the storage to the encrypted vault and opens the
  create-master-password step. Passwords already in the keychain are not moved; the window says
  so and names the "Move N saved passwords to the encrypted vault" button in Settings > Security.
- Settings > Security: one line under the storage choice for the selected option, including how
  portable it is; the auto-lock row stays visible and shows "Only applies to the encrypted vault"
  when no vault can lock.
- Palette: no conditional-listing mechanism exists (`listed()` is a static list), so "Lock the
  password vault" stays listed; with the keychain in use it toasts "There is no vault to lock:
  saved passwords are in <store>."

## Follow-ups

- The "Use a master password instead..." button does not see a running move in an open Settings
  dialog (that guard is per dialog); the store's own lock and `MigrationReport.choice_changed`
  keep the data safe.
- Not seen on screen.

Review round: the switch button is disabled while the write runs (`switching`); a missing store
shows a status; the window says passwords saved earlier in the OS store stay there while the vault
has no master password; the lock toast also says "no vault" for an unsettled Automatic with no
vault; the portability text no longer overstates Import / export.
