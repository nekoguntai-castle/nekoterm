# Implicit-state audit 4 item 2: keychain leftovers after a switch to the vault

- Session: Windows
- Branch: `fix/audit4-keychain-leftovers`
- State: in review
- Started: 2026-12-14
- Replaces: new
- Follows: none
- PR: (not opened yet)

Findings B1 and B2 of implicit-state audit 4.

B1: the setting `keychain_used` (machine-local, secret-adjacent, not portable, not resettable) latches only on real use:
a successful write through the keychain handle, `secret_locations` or a move finding keychain entries, or leaving the
keychain (resolved Keychain to another) while `secret_bindings` rows exist. `Auto` resolving to the keychain with nothing
saved does not latch. One predicate, `settings::keychain_seen` (latch or resolved is the keychain), serves the purge and
`secrets_may_be_in_keychain`. `Store::purge_keychain_keys` deletes through a handle made directly; a keychain that is not
running, not answering or cancelled puts the keys on the persisted pending list (`keychain_purge_pending`) with no error,
Settings, Secrets shows one line with Retry, and the next purge retries. The auto-sync (no secret store) only queues and
never calls the keychain. Deleted-bookmark keys are narrowed to those with a binding record (`proven_secret_keys`) unless
the keychain is the current backend. The sidebar (bookmark and group), the Saved passwords window and `apply_sync` use it.

B2: `SyncError::KeychainRestoreFailed { cause, keys, bookmarks }` replaces the dropped result of `restore_external_secrets`
in both failure paths of `apply_sync`; the sync dialog shows its text on the Failed step. Auto-sync passes no secret store,
so it cannot reach this path; its attention state maps any other sync error as before. Internal keys are named "internal key".

Pending list rules: every save (`save_secret`, the keychain handle's `set`) removes its key from the list, and a purge
drops (does not delete) a pending key that has a binding row while the keychain is the backend (a retarget forgets the row, so a retarget key stays; a vault save does not protect the keychain copy and does not unqueue it), and one no longer on the list (the only protection for a passphrase, which has no binding row), re-checked right before each delete (a save in that one-call window still loses; the keychain has no compare-and-delete). A binding read error keeps the key pending. A key that has a binding row is not queued at all. A removal queued earlier never
takes a password saved later. The list is edited inside one settings transaction (add or remove only the keys concerned),
so a key queued during a keychain call is kept. Keys are deleted one by one; a transient failure (not running, not
answering, cancelled, unavailable) stops the run, any other failure keeps only that key and is told only when the key
belongs to the current call. "Forget these" in Settings clears the list. Unbound keys of a retarget are proven only if a
binding row existed (`Plan::proven_unbound`).

Tests (store, ran on Windows): the five of the first version updated, plus `auto_resolved_without_writes_is_not_latched`,
`an_upgraded_profile_that_already_switched_is_latched_by_the_keychain_check`,
`a_keychain_that_is_not_running_keeps_the_keys_pending_without_a_warning_per_delete`,
`a_copy_without_a_binding_record_is_not_ours_to_delete_after_a_switch`, `the_keychain_record_settings_cannot_be_reset`,
`an_auto_sync_delete_never_calls_the_keychain_and_the_copy_is_removed_at_the_next_purge`,
`a_failed_keychain_delete_in_a_manual_sync_with_the_keychain_is_a_warning`,
`a_queued_removal_never_takes_a_password_saved_again`, `a_bound_key_is_not_queued_and_a_bound_pending_key_is_dropped_not_deleted`, `a_retargeted_keys_copy_is_removed_after_the_keychain_comes_back`, `a_read_error_keeps_pending_keys_and_still_purges_the_given_ones`, `a_save_during_a_purge_spares_the_pending_key_it_covers`, `a_failed_key_saved_again_during_the_run_is_not_re_added`, `a_vault_save_does_not_unqueue_or_protect_the_keychain_copy`, `a_passphrase_saved_to_the_keychain_during_a_run_is_not_deleted`,
`a_key_queued_during_a_purge_is_kept`, `one_refused_key_does_not_block_the_others_or_warn_forever`,
`forgetting_the_pending_removals_empties_the_list`; app: `deleting_a_saved_password_also_purges_the_keychain_copy`.
Not covered: a gpui test of the Settings line and Retry, the real OS keychain.

## Follow-ups

- Key passphrases have no binding record, so a deleted bookmark's passphrase copy in the keychain is not removed after a
  switch to the vault (it is, while the keychain is the current backend).
- Copies of a bookmark that was deleted before this build, by a profile that already switched, stay invisible: nothing
  names them.