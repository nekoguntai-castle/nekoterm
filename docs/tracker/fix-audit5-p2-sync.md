# Implicit-state audit 5 phase 2: sync stream

- Session: Windows
- Branch: `fix/audit5-p2-sync`
- State: in review
- Started: 2026-12-16
- Replaces: new
- Follows: none
- PR: (to be filled in)

Plan items 8, 9 and 10 (findings D2, D6, D7, D9; D3, D4; D8), one commit each.

## Item 8: auto-sync status model (D2, D6, D7, D9)

Changed: `AutoSyncState::Synced` carries `note` (local deletions and warnings of the last
unattended apply, `applied_note`): one toast on the run, then the note stays in the status line,
the Settings text and the badge (Attention tone) until the next run. New
`AutoSyncState::PausedForDialog` ("Paused while the Sync window is open.", badge "Sync paused"),
set when a Sync window opens and cleared when the last one closes. Settings' "Last synced" line
is `last_synced_line`: the newer of the stored sync state and the auto-sync state. The caption
says conflicts, deletions and warnings pause it and that saved passwords are not included. After
an unattended pull the worker runs `prune_shortcut_trust_after_pull` (a failed write is a
warning on the outcome).

Tests (ran on Windows, `sync_auto::auto_status_tests`, `sync_ui::tests`): an_applied_run_keeps_its_warnings_and_deletions_as_a_note,
an_open_sync_window_is_a_visible_state, the_caption_says_saved_passwords_are_not_included,
a_pull_by_auto_sync_prunes_shortcut_approvals_whose_binding_is_gone,
last_synced_reads_the_newer_of_the_state_file_and_the_auto_sync_state. Fail-before: all five
failed against stubs.

Not covered: the window_hub wiring (toast, PausedForDialog transitions) has no gpui test.

## Item 9: conflict summaries and profile deletes (D3, D4)

Changed (store `sync.rs`): `refine_equal_summaries` adds "(differs in a, b)" (field names only,
control characters removed, at most four then "and N more") to both sides of a conflict whose
summaries read alike, for profiles (down to the setting keys), groups, themes, quick commands,
layouts, pinned folders, bookmarks and the keybindings setting; "(content differs)" when no field
can be named (also for other settings). `profile_delete_notes` is one function for the preview
(`risk_warnings`, so the plan is dangerous and auto-sync pauses) and the outcome (`warnings`): a
deleted profile reports bookmarks that no longer use it, that it was the default profile, and that
it sets an environment label. A profile nothing uses is deleted without a note. The plan keeps the
default profile id (`local_default_profile`) because it is not synced.

Tests (store, Windows): two_profiles_that_differ_in_a_value_do_not_read_alike,
two_keybinding_sets_of_the_same_size_name_the_shortcuts_that_differ,
differing_fields_names_fields_never_values_and_has_a_fallback,
the_preview_of_a_profile_delete_counts_bookmarks_and_names_the_default,
deleting_a_profile_that_sets_an_environment_label_is_a_risk_warning,
the_outcome_of_a_profile_delete_says_the_same, a_profile_nobody_uses_is_deleted_without_a_warning.
Fail-before: 6 of 7 failed against stubs (the last is a guard that passes before and after).

Not covered: the Sync window text itself (no UI change); group, theme, layout and quick command
summaries use the same function but have no test of their own.
## Item 10: Synced / This computer only tag on every Settings row (D8)

Changed: `settings_ui/sync_tag.rs` (`sync_tag(key)`: the registry row of the key through
`nekoterm_store::settings::is_exchanged`, the function sync filters by; an unknown key reads
"This computer only"); `search.rs::setting_row_in` (the one place every registry row passes
through) adds the tag in the side column, or under the content of a stacked row.

Tests (Windows, `settings_ui::sync_tag::tests`): the_tag_follows_the_function_sync_uses_for_every_row
(every registry key with a Settings page), every_exchanged_setting_that_has_a_row_reads_synced_and_the_rest_do_not,
the_registry_portable_flag_agrees_with_the_exchange_list. Fail-before: the first two failed with
a stub that always said "This computer only".

Not covered: how the tag looks (width of the 122 px side column, wrapping, the layout sweep tests
are Linux-only and were not run); rows not built through `setting_row_in` (custom lists such as
the environment labels and keybindings editors) have no tag; a profile page does not show the tag.