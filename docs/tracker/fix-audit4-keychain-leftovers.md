# Implicit-state audit 4 item 2: keychain leftovers after a switch to the vault

- Session: Windows
- Branch: `fix/audit4-keychain-leftovers`
- State: in review
- Started: 2026-12-15
- Replaces: new
- Follows: none
- PR: (not opened yet)

Findings B1 and B2 of implicit-state audit 4.

B1: the setting `keychain_used` (machine-local, secret-adjacent, not portable) latches in
`Store::update_settings` (set whenever the resolved backend is the keychain, never cleared) and on the first
successful write through the keychain handle. `Store::purge_keychain_keys` deletes keys from the OS keychain
through a handle made directly, whenever the latch is set. The sidebar (bookmark and group delete) and
`apply_sync` use it; a failed purge is a sidebar warning and a `SyncOutcome.warnings` entry (auto-sync shows
warnings as a toast).

B2: `SyncError::KeychainRestoreFailed { cause, keys, bookmarks }` replaces the dropped result of
`restore_external_secrets` in both failure paths of `apply_sync`; the sync dialog shows its text on the Failed
step and auto-sync shows it as its attention state.

Tests: store unit tests `deleting_a_bookmark_after_a_switch_to_the_vault_removes_its_keychain_copy`,
`a_profile_that_never_used_the_keychain_never_asks_it_to_purge` (also the latch), sync tests
`a_sync_delete_after_a_switch_to_the_vault_removes_the_keychain_copy`,
`a_failed_keychain_purge_after_a_sync_delete_is_a_warning`,
`a_failed_sync_commit_whose_keychain_undo_fails_names_the_bookmarks`. Not covered: a gpui test of the sidebar
toast, the real OS keychain.

## Follow-ups

- Secrets from a sync file that ends up deleting a bookmark whose copies sit in the other store are removed only
  when the latch is set; a profile that wrote to the keychain before this build and never ran with the keychain
  resolved since is covered only through `secret_backend_resolved`.