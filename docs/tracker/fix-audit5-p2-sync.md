# Implicit-state audit 5 phase 2: sync

- Session: Windows
- Branch: `fix/audit5-p2-sync`
- State: in review
- Started: 2026-12-16
- Replaces: new
- Follows: none
- PR: (to be filled in)

## Notes

Plan items 8, 9 and 10 (findings D2, D6, D7, D9; D3, D4; D8), one commit each, then a review-fix
commit.

### Item 8: auto-sync status model (D2, D6, D7, D9)

Changed: `AutoSyncState::Synced` carries a `note` (`applied_note`: local deletions, the first
warning and how many, and the shortcut notes of `keybinding_notes`). An applied run with a note
raises one Warning toast (also when its result arrives late, `finish_stale_auto_sync_run`), and the
note stays in the status line, the Settings text and the badge (Attention tone) until the next run;
an up-to-date run at the same revision keeps it. `SyncAutoGlobal.last_synced` (revision, time,
note) is set wherever `Synced` is set (`set_state`) and read by the Settings "Last synced" line in
every state, so it never goes blank while the state is Syncing, Paused or Idle. New
`AutoSyncState::PausedForDialog` ("Paused while the Sync window is open.", badge "Sync paused"):
set when a Sync window opens or reconcile finds one open; a manual sync that completes meanwhile
keeps it and records the sync; when the last window closes (also after a failed manual apply) the
state is restored from `last_synced` and a run starts. The caption says it pauses for conflicts,
deletions and warnings and that saved passwords are not included. After an unattended pull,
`prune_shortcut_trust_after_pull` runs; a failed write adds its own warning (no cause text).

Tests (Windows, `sync_auto::auto_status_tests`, `sync_ui::tests`): note, pause state, caption,
prune, last sync kept in every state, manual sync while paused, up-to-date keeps the note, a dropped
run restores the real time and note, leaving the pause starts a run, shortcut notes, prune warning.
Fail-before: all failed against stubs.

Not covered: the window_hub wiring (toast, PausedForDialog transitions, stale-run toast) has no
gpui test; the toast has the Open Sync button but does not list the full warning list.

### Item 9: conflict summaries and profile deletes (D3, D4)

Changed (store `sync.rs`): `refine_equal_summaries` adds "(differs in a, b)" (field names only,
control characters removed, at most four then "and N more") to both sides of a conflict whose
summaries read alike, for profiles (down to the setting keys), groups, themes, quick commands,
layouts, pinned folders, bookmarks and the keybindings setting; "(content differs)" when no field
can be named (also for other settings). `profile_delete_notes` is one function for the preview
(`risk_warnings`, future tense, so the plan is dangerous and auto-sync pauses) and the outcome
(`warnings`, past tense, with the real counts of the apply: bookmarks cleared, default cleared):
bookmarks that no longer use the profile, that it was the default profile, and that it set an
environment label. A profile nothing uses is deleted without a note. The plan keeps the default
profile id (`local_default_profile`) because it is not synced.

Tests (store, Windows): two_profiles_that_differ_in_a_value_do_not_read_alike,
two_keybinding_sets_of_the_same_size_name_the_shortcuts_that_differ,
differing_fields_names_fields_never_values_and_has_a_fallback,
the_preview_of_a_profile_delete_counts_bookmarks_and_names_the_default,
deleting_a_profile_that_sets_an_environment_label_is_a_risk_warning,
the_outcome_of_a_profile_delete_says_the_same (past tense), a_profile_nobody_uses_is_deleted_without_a_warning.

Not covered: group, theme, layout and quick command summaries use the same function but have no
test of their own.

### Item 10: Synced / This computer only tags (D8)

Changed: `settings_ui/sync_tag.rs` (`sync_tag(key)`: the registry row of the key through
`nekoterm_store::settings::is_exchanged`, the function sync filters by; a stored key the registry
does not list is judged by itself; `page_tag` for pages that are not rows). `search.rs::setting_row_in`
(the one place every registry row passes through) adds the tag in the side column, or under the
content of a stacked row. The Keybindings, Quick commands, Profiles, Environment labels and
theme headers carry a "Synced" caption from the same source.

Tests (Windows, `settings_ui::sync_tag::tests`): the tag for every registry key with a Settings
page, the exchange lists, the pages without registry rows, the registry `portable` flag agreeing
with `is_exchanged`.

Not covered: how the tag and captions look (122 px side column; the Linux layout sweeps were not
run). Rows not built through `setting_row_in` have no tag; the Profiles page rows do not show it.
