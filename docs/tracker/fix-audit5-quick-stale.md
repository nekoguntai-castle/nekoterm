# Implicit-state audit 5 item 6: Settings quick commands stale list and stale save

- Session: Windows
- Branch: `fix/audit5-quick-stale`
- State: in review
- Started: 2026-12-16
- Replaces: new
- Follows: none
- PR: (to be filled in)

Finding D5. Settings, Quick commands kept the list it read when the section opened, and Save
replaced the stored row with whatever the editor held, even after a sync pull or another window
had changed it.

Changed: `Root` reloads an open Settings dialog's quick command list on `QuickCommandsChanged`
and on `BookmarksChanged` (what a manual or automatic sync apply and an import broadcast).
The editor keeps `Editing::base`, the stored fields it was filled from. Save calls the new
`Store::update_quick_command_if_unchanged` (compare and write in one transaction); a mismatch
returns `QuickCommandError::ChangedMeanwhile`, writes nothing, shows "changed somewhere else"
under the editor and rebases the editor on what is stored, so the next Save replaces it
knowingly.

Tests. Ran on Windows (`nekoterm-store`, `quick_commands::tests`):
`stale_quick_command_save_is_a_conflict`, `a_third_change_before_the_second_save_asks_again`,
`a_command_deleted_meanwhile_is_not_recreated_by_the_second_save`. Written but not run here
(`cfg(not(windows))` gpui tests, compiled only on Linux CI): `quick_list_refreshes_after_a_pull`,
`a_stale_save_in_the_editor_asks_before_replacing`,
`load_stored_version_takes_the_stored_fields_after_a_conflict`, and in `window_hub`
`settings_quick_commands_list_follows_the_hub_broadcasts`.

Not covered: a command deleted while its editor is open still reports "not found" as before;
the Quick commands drawer and palette were already reloaded by `on_quick_commands_changed`.

## Follow-ups

- The same compare-and-set could guard the bookmark editor against a pull (not checked here).

Review fixes: `ChangedMeanwhile` now carries the stored row read inside the failed transaction
and the editor rebases on that snapshot (no separate read); an existing command is never saved
unconditionally (no base is an error); the editor offers "Load stored version"; store tests
cover a third change before the second Save and a command deleted meanwhile; a hub test
(`settings_quick_commands_list_follows_the_hub_broadcasts`, Linux only, not run here) checks the
Root wiring; the duplicate `QuickCommandsChanged` emit after a save was dropped.
