# Implicit-state audit 4 item 9: where a password is (B5, B6, B7, B9)

- Session: Windows
- Branch: `fix/audit4-password-location`
- State: in review
- Started: 2026-12-14
- Replaces: new
- Follows: none
- PR: (not opened yet)

What changed. Builds on item 2 (`keychain_seen`, the pending purge list); nothing of it is duplicated.

- Store: `Store::secret_location(key, current, ask_keychain)` returns the enum `SecretLocation` (`Current`, `OtherStore(kind)`, `OtherNotChecked(kind)`, `Nowhere`). The vault is read by name; the keychain only when it is the current store or the caller hands it over, and a profile that never used it (`keychain_seen`) is never asked and answers `Nowhere`. Not asked, a key that has binding rows (a password) needs a record that one was saved; the keys that never get one (sync passphrase, AI key, key passphrases) are pointed at whenever the profile used the keychain. `SecretLocations` gains `ai_key` and `sync_passphrase` (`Held`: nowhere, only keychain, only vault, both); both left the password counts (the AI key was counted as a "saved password", the sync passphrase was missing, though `move_secrets_to` already moved both).
- Settings, Secrets: one name function `secrets_where::store_name(kind, names)` (the vault, or the OS store's own name). It names the storage in the summary, the move label and toast, the AI key toast and help line, the storage choice buttons (`store_choice_label`), the Check button (`check_label`), the Automatic hint, the keychain purge lines and their error toast (B9). "Also saved: ..." names the extras; the move offer (`MoveOffer`) counts them, so a switch that left only the sync passphrase behind offers the move.
- Bookmark editor: `Saved::OtherStore` / `Saved::OtherUnchecked` and `saved_status_text`; "None saved in the encrypted vault. One may still be in ..." with a button to Settings, Security. The probe never asks the keychain (it can raise an unlock prompt); it re-reads when the storage in use changes (`Root::notify_storage_changed`, from `apply_settings`) and after a move (`AppRequest::SecretsMoved`).
- Connect (vault in use only): `left_behind_note` when the bookmark has a record that a password was saved but the vault has none (names and records only, never the keychain), once per bookmark per session (`note_claim`, an explicit set).
- Auto-sync: `NoRememberedPassphrase(current, location)`; the line says where the passphrase is (never asks the keychain).
- Sync dialog: `Remembered` (`Unread`, `Yes`, `No`, `Unknown(why)`) replaces the bool; an unreadable store shows a note instead of "not remembered". An unticked Remember box the user never clicked deletes nothing unless a passphrase is known to be stored (`remember_touched`); a failed delete under an unknown state says the passphrase may still be remembered (`MaybeNotForgotten`); a read that finds nothing makes the state `No` (`NothingThere`). A sync file that rejects a passphrase that came from the store says so (`describe_sync_error_for`).

Tests. Store: `a_secret_is_located_in_the_current_store_the_other_or_nowhere`, `an_unbound_key_left_in_the_keychain_is_pointed_at_without_asking` (red first), `a_profile_that_never_used_the_keychain_never_asks_it_where_a_secret_is`, `a_remembered_sync_passphrase_and_the_ai_key_are_named_not_counted`. App (Windows): `a_switch_with_only_a_remembered_sync_passphrase_offers_the_move`, `one_function_names_each_storage`, `the_security_page_names_each_storage_the_same_way`, `the_editor_names_a_password_left_in_the_other_store_after_a_switch`, `auto_sync_says_where_a_passphrase_left_by_a_switch_is`, `an_unreadable_store_is_not_reported_as_nothing_remembered`, `connect_names_a_password_left_in_the_other_store`, `the_left_behind_note_is_shown_once_per_bookmark_per_session`.

Not covered. Nothing seen on screen; no real keychain. The Saved passwords window and the other screens that still say "keychain" in general terms (the lock and unlock lines, the keychain-wait text, the connect errors) are not routed through `store_name` yet. Connect says nothing when the keychain is the storage in use and the password is left in the vault. The Saved passwords window still lists only the storage in use. No gpui test of the editor re-probe or the Sync dialog box; the decisions are in pure functions with tests. The AI key setting value stays `vault` (it means "the secret store").

## Follow-ups

- Route the remaining "system keychain" strings (lock lines, keychain-wait text, connect errors, Saved passwords window) through `store_name`.
- List the other storage's rows in the Saved passwords window.