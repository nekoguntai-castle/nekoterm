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

Changed: `Store::update_bookmark_merged_proven` and `Store::update_bookmark_with_proven` (the older
methods delegate) also return which dropped keys had a binding record, read before the write
forgets the records. `write_address_update` (host discovery dialog) routes the dropped keys through
`keychain_keys_of_deleted` and `purge_keychain_keys`, the same purge as a bookmark delete (a keychain
that is down queues them on the pending list). The moved-address question says what saying yes
costs from what the store has (`secrets_forgotten_by`, read off the UI thread when the question
opens: a count, nothing when there is no saved password, conditional wording until the read
returns); the toast counts the forgotten passwords. A failed write names the store error. The
editor save (`save_blocking`) had the same gap for keys it drops: after a switch to the vault the
keychain copy was never purged; it now purges the proven ones the same way, before the typed values
are saved, only when the keychain is not the current backend (there the existing delete loop covers
them) and only when there is something to purge, so an unrelated save never retries the pending list
against the keychain. `write_address_update` skips keys saved again since the write. A failed
"Update and connect" puts the question back and reads what it would forget again.

Tests (run on Windows): `ec2_update_address_purges_the_old_keychain_password` (keychain current, and
keychain then vault), `an_address_update_without_a_saved_password_claims_nothing_and_never_asks_the_keychain`,
`a_keychain_that_is_down_leaves_the_dropped_key_pending`, `moved_address_question_names_the_saved_password`,
`an_editor_save_that_drops_a_secret_purges_its_keychain_copy_after_a_switch_to_the_vault` (plain
and merged save), `a_save_that_drops_no_secret_makes_no_keychain_call_even_with_pending_keys`,
`a_password_typed_again_under_a_dropped_key_survives_on_the_keychain_backend` (passes before and
after: it guards the keychain-backend path). The first, the editor test and the no-keychain-call
test were seen failing on the old code.

Not covered: the toast and question were not seen on screen; no gpui test drives the dialog's
lookup (`moved_forgets`), which is checked only through its pure function.

## Follow-ups

- The toast for a purge failure is a warning toast, not a lasting status entry (audit 5 item 11).