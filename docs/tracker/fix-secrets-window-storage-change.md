# fix/secrets-window-storage-change

State: done (in review)

Found during the owner's on-screen check of the vault fixes.

- After Settings > Security > "Encrypted vault", the Saved passwords window kept saying "Saved
  passwords are kept in the system keychain" (no "Create master password..." button) until a
  restart. `probe_vault` read `kind()` of the cached handle, which does not check that the handle is
  still for the chosen storage; it now calls `state()` first, which does, and a stale handle is
  dropped and resolved again. Test: `app::tests::the_saved_passwords_window_follows_a_switch_from_keychain_to_vault`
  (fails before).
- The weak-password hint said "use at least 12 characters" while the rule is 8; it now names 8 as
  the minimum and 12 as safer.
- Review found the same stale handle in the connect flows (SSH, RDP/VNC, streams), which branch on
  `kind()`: after a switch they skipped a saved password silently or said "could not be read" once.
  Fixed in one place: `Services::secret_store` checks a cached handle against the setting
  (`Store::secret_handle_current`) and resolves again when it is stale. The test covers both
  directions.
