# Implicit-state audit 3, Phase 3 stream: leftovers of audits 1 and 2 (items 18 and 22)

- Session: Windows
- Branch: `fix/audit3-p3-leftovers`
- State: in review
- Started: 2026-12-10
- Replaces: new (follows the row "Implicit-state audit 2 (plan of 2026-12-08)" in `docs/TRACKER.md`)
- Follows: none
- PR: not opened (Phase 3 goes out as one combined PR)

One row per plan item, each item its own commit starting "Audit 3 item N:".

| Item | Status | What changed, tests, not covered |
|---|---|---|
| Implicit-state audit 3 item 18: leftovers of audits 1 and 2 (P3 to P9) | in review | P3 (`sync_ui.rs`): `record_applied_sync` / `bookkeeping_warning`; a failed `sync.path` write or trust prune is a warning on the Done step (and in the toast when the dialog is gone), not a silent "done". P4 (`ui/panes.rs`, `root.rs`): `zoom_end_notice`; a zoom ended for a hidden question says why in a toast. P5 (`nekoterm-store/pinned_paths.rs`, `root.rs`): `Store::copy_pinned_paths`; "Save as bookmark" copies the quick-connect address' pins to the bookmark's key (copied, not moved). P6 (`remote_desktop_view.rs`): `toggle_difference_notes`; the down banner names each tab toggle that differs from the bookmark's, which Reconnect keeps. P7 (`session_down.rs`, `ssh_view.rs`, `remote_desktop_view.rs`): `bookmark_if_unedited`, the one rule for both views' `bookmark_id`; the caller check in `root.rs` is gone. P8 (`update/state.rs`, `update/mod.rs`): the pending-update value holds one row per executable (`upsert_pending`, `clear_pending_rows`); old single-row and bare-version values are still read. P9 (`ai_panel.rs`): `McpBusy` tracks listing and calling apart per server (button says which); a tool result dropped because the history was cleared is noted. Tests: `sync_apply_reports_a_failed_path_write`, `the_applied_path_is_stored_and_reported_clean`, `a_zoom_ended_for_a_hidden_prompt_says_why`, `pins_are_copied_to_the_bookmark_key_without_duplicates_or_loss`, `the_banner_names_a_toggle_the_bookmark_has_otherwise`, `an_edited_tab_belongs_to_no_bookmark`, `both_views_answer_bookmark_id_through_the_one_rule`, `each_exe_keeps_its_own_pending_row`, `upsert_drops_rows_nobody_will_act_on_and_reads_the_old_single_row`, `mcp_busy_tracks_list_and_call_apart`, `a_dropped_tool_result_is_noted`. Not covered: no gpui test for the zoom toast, the pin copy through `Root`, or the MCP panel; the existing gpui MCP test was changed (the dropped result now sets a note). |
| Implicit-state audit 3 item 22: render writes moved out (P10, P12) | in review | P10 (`root.rs`, `ai_panel.rs`): the Private flag reaches the AI panel from `Root::sync_ai_private` (state bookkeeping in `sync_focus_with`; the frame's safety net asks for it when the panel is behind), no longer from `render`. P10 (`remote_desktop_view.rs`): `render` no longer schedules a resize or delivers an owed cancel; the resize wish is worked out on pane-size change (`set_pane_size` now takes `cx`), on the server's own resize and on the existing toggle/support events; an owed `CancelResize` is retried by a 100 ms timer task. P12 (`root/toolbar.rs`): `ToolbarWrites::pending`; the bar shows "Saving..." from the moment a change is asked until it is stored. Tests: `the_private_flag_reports_whether_it_changed`, `root_pushes_the_private_flag_from_its_sync_not_from_render`, `render_does_not_write_the_resize_state` (source scans), `a_toolbar_change_is_pending_until_it_is_stored`. Not covered: P12's second half (the floating toolbar drawing the last-used window's copy) was not changed; the owed-cancel timer and the resize scheduling are not exercised by a gpui test. |

## Follow-ups

- P12, floating toolbar draws the last-used window's copy: not done here.
- Limit (P12 mark): the "Saving..." mark is drawn on the visible top bar only. A change that makes a hidden toolbar visible (Hidden to Top) has no bar to carry the mark until it is stored.
- Limit (P6): the banner compares the tab's toggles with the plan the tab last started from (`start_toggles`: the bookmark as it was at that start), not with the bookmark as it is stored now; the current bookmark is not read while the banner is up.
- Review fixes (items 18 and 22): a refused `RequestResize` re-schedules the resize; the pending-update clear is compare-and-remove again (`clear_pending_rows` takes the value that was read); `copy_pinned_paths` ends quietly only on the pin limits and a failed copy is a warning toast; the render-write scan tests cover the whole render fn and all of `root/`.
