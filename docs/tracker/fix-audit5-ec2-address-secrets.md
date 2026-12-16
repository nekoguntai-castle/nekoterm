# Implicit-state audit 5 item 2: EC2 Update address purges the dropped keychain password

- Session: Windows
- Branch: `fix/audit5-ec2-address-secrets`
- State: in review
- Started: 2026-12-16
- Replaces: new
- Follows: none
- PR: (set when opened)

Finding A1. "Update address" (and "Update and connect") wrote the new host through
`update_bookmark_merged`, which drops the secrets bound to the old address from the vault and
returns their keys; the caller discarded them, so a keychain copy stayed behind with nothing to
ever remove it, and nothing told the user the saved password was gone.

Changed: `Store::update_bookmark_merged_proven` (the old method delegates to it) also returns which
dropped keys had a binding record, read before the write forgets it. `write_address_update`
(host discovery dialog) routes the dropped keys through `keychain_keys_of_deleted` and
`purge_keychain_keys`, the same purge as a bookmark delete (a keychain that is down queues them on
the pending list). The toast says the saved password was forgotten (and warns if the keychain
removal failed); the moved-address question says that a saved password is forgotten.

Tests (run on Windows): `ec2_update_address_purges_the_old_keychain_password` (keychain current
and keychain-then-vault; failed before the fix: "the keychain copy stayed behind"),
`moved_address_question_names_the_saved_password`.

Not covered: the toast is not seen on screen; the gpui dialog test is unchanged apart from the new
argument type; the pending-list case (keychain down) relies on the existing store tests for
`purge_keychain_keys`.

## Follow-ups

- The toast text for a purge failure is a warning toast, not a lasting status entry (audit 5 item 11).
