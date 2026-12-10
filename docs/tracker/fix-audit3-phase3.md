# Implicit-state audit 3, Phase 3: say what was dropped, guesses as guesses, leftovers (items 16 to 22)

- Session: Windows
- Branch: `fix/audit3-phase3`
- State: in review
- Started: 2026-12-10
- Replaces: new
- Follows: `docs/tracker/fix-audit3-phase2.md` (Phase 2, merged)
- PR: <number, once opened>

Phase 3 of the third implicit-state audit plan. Each item was built on its own stream branch
(`fix/audit3-p3-discovery`, `fix/audit3-p3-words`, `fix/audit3-p3-tmux`,
`fix/audit3-p3-leftovers`), with its own commits, regression tests and an independent review;
this branch merges them. The stream notes follow.

## Implicit-state audit 3, Phase 3: discovery listings, restores and layouts (items 16 and 17)

### Item 16: listings and restores report what they dropped (M-08, M-09, M-01, M-17, M-14, M-07)

M-08: parsers read one row past the cap (`PROBE_ITEMS`) and `cap_list` reports the cut; `DiscoverySnapshot.cut`, `DiscoveryResult.docker_cut` / `kube_cut`; the dialogs say "(first 512 shown)" / "First 512 shown; more exist and are not listed." M-01: `SourceStatus::Partial` (local VMs: some providers answered, one failed) shows the count and "not listed: WSL: ...". M-17: both dialogs' footers show "Listed N min ago" (`listing_age_text`; it is redrawn with the dialog, not on a timer). M-14: the dialog keeps the `DiscoveryConfig` its listing used and Root calls `relist_if_settings_changed` when the store becomes ready (`listing_is_stale`). M-09: `session_restore::parse` fills `SessionSnapshot.left_out` (`LeftOut`: unreadable, over the tab limit, over the window limit) and the startup restore toasts "N tabs from the last session were not restored: ..."; `update::restore::Snapshot::left_out` and `Reject::message` give a toast after an update restart (only when "reopen my tabs" is on). M-07: a restored SSM target with no profile or region says the AWS default (or AWS_PROFILE) and the config region apply. Tests (run): `a_list_longer_than_the_cap_says_it_was_cut`, `a_cut_list_is_reported_and_an_exact_fit_is_not`, `a_vm_list_over_the_cap_still_shows_it_was_cut`, `merge_keeps_a_failed_provider_visible_when_another_is_ok` (core); `source_lines_name_what_was_cut_and_what_failed`, `the_listing_age_never_says_now_once_it_is_older`, `a_listing_made_before_the_store_was_ready_is_stale_once_settings_load`, `restore_reports_the_number_of_tabs_it_left_out`, `a_read_counts_the_records_it_did_not_bring_back`, `a_restored_ssm_target_without_profile_or_region_says_the_defaults_apply`. Not covered: the toasts and the Root relist are not exercised in a gpui test; the cap on the saving side (30 tabs, 8 windows, panes of Private or Files kind) is still silent when the file is written, only what a read drops is reported; the age text does not tick by itself.

### Item 17: restore and layouts keep what they can (M-11, M-12, M-13, M-10)

M-11: `RestoreTarget::ShellProfile` carries the pane's `cwd` (new field, optional so old files load); `origin_record` writes it and the Reconnect of a restored shell-list tab opens in it when it is still a directory (`validated_cwd`, as a plain shell's). M-12: a pane left out of a saved layout is named by kind (`CaptureSource::Tmux`, `Target`, `NoAddress`, besides `Notice`; `CaptureStats::skipped_kinds` feeds the dialog) instead of "notice". M-13: `parse_wsl_with_running` takes the distributions `wsl -l --running -q` printed, so a localised state word no longer makes every distro offline; when that query fails, a state in another language is shown as printed with "(not checked)". M-10: Settings validates AWS profile and region with `validate_aws_cli_value`, the rule the listing and connect use (up to 128 characters, `@`, `:` and `/` allowed), and a refused value says "Not saved: ... Still using X." (`aws_option_problem` takes the value in force). Tests (run): `capture_names_the_kind_of_every_pane_it_skips`, `settings_accepts_the_aws_names_the_core_accepts_and_says_what_stays_in_force` (`layouts_ui`, `host_discovery_ui`); `parses_wsl_multi_word_localized_state_and_ignores_multiline_prose` (extended; core); `origin_record` and `restore_targets_round_trip_and_an_unknown_kind_is_refused` (`pane_origin`). Not covered: the restored shell-list tab actually starting in its directory and the layout dialog text are not exercised in a gpui test; the gpui test in `root/tmux/root_tests.rs` now expects `CaptureSource::Tmux` for a tmux pane (not run on Windows); the English-only fallback for WSL state when the second query fails; the WSL probe itself (needs WSL).

### Review fixes (second commit)

- The listing-age footer of both dialogs is redrawn every 30 s while a listing is shown (`ensure_age_tick`: one task in a field, it ends with the dialog); the age text no longer stays at "just now".
- A session file whose tabs are all unreadable still reports them: `parse_counted` / `read_counted` return the `LeftOut` count with `None`, and the startup restore toasts it (`a_file_whose_tabs_are_all_unreadable_still_reports_them`). `cleaned_tabs - kept` is a saturating subtraction.
- A shell-list tab's `cwd` is cleaned with `is_safe_local_cwd` when read (`a_shell_list_tab_directory_is_cleaned_when_read`); `validated_cwd` (a disk check) runs in the background closure of the Reconnect.
- Settings words a value that was already stored and is refused as "This stored AWS profile is refused by the listing and connect: ..." (`aws_stored_problem`), not "Not saved".

### Not covered

- A restored shell-list tab for a WSL distribution on Windows ignores its saved directory: a WSL entry opens through the discovered-host path (`open_discovered_local_at`), which does not take a start directory.
- The age redraw loop and the toasts are not run in a gpui test on Windows (`a_shown_listing_keeps_one_age_redraw_loop` runs on CI only).

### Follow-ups

- The cap on the saving side (30 tabs, 8 windows) is still silent.

## Audit 3 words stream: counts and words say what they count, guesses show as guesses

- Item 19 (N6, N7, N9, N10, N11, S10, S11, S9): counts and words. Fleet Diff badge names panes
  not compared and exit-code-only matches; transfer counts say "in all windows" and how many are
  paused; the hidden-files count follows the filter; the broadcast chip and bar share one count;
  "Copy last output" says why it copied nothing; a trigger flood says "+N more alerts"; the Tabby
  importer warns for each port forward it skips.
- Item 20 (S7, S8): guesses shown as guesses. A backslash-continued command is read whole when no
  prompt marks exist; a Production pane whose firewall has to guess shows "limited" (driven by
  whether the read used a prompt mark, not by whether marks were ever seen); the port-forwards
  dialog says "from bookmark" or "this session only" (read from the store when it opens) and can
  save a session-only forward to the bookmark.
- Review fixes: the pre-Enter check runs on the cursor row alone, the joined text and every row
  suffix (output ending in a backslash cannot hide the command); only an odd number of trailing
  backslashes continues a line; the shield tokenizer drops backslash-newline; saved-forward dedupe
  ignores the name; `last_output` has its own reason for a reset screen.

Not run here: the gpui `cfg(not(windows))` tests (CI).

### Follow-ups

- A notification flood with no later notification still leaves no trace (nothing carries the count).

## Implicit-state audit 3 item 21: tmux tidy-up (U8, U12, U13, T8, T11, U11)

- U8, U12 (owner's decision 5, option a): the tmux session card (the gateway pane's overlay) shows the connection's state only: title, health line, **New tmux window**, **Detach tmux**. The title comes from the session list (`tmux_rows::card_title`, the same title the main-row entry has, with the `· session` suffix when two sessions share a host); the health line is `tmux_rows::card_health` ("Connected", "synchronizing" while the windows are not listed, "N paused"). The window list, the window and pane counts, the session-name badge and the current-window mark are gone from the card (the second row has the windows; the row marks the shown tab, so there is one mark).
- U13: one height rule, `tmux_rows::row_height(&Rows)`, read by `Root::tmux_row_height` and by the frame's render (which no longer works the height out again). `tmux_row_seen` has one writer, `Root::note_tmux_row_height` (`tmux_rows::row_height_change`); the render and `follow_tmux_row_height` differ only in what they do to the measured area.
- T8: the session colour identity is host label + connection + session name (`tmux_rows::session_identity`, `connection_identity`: the host and port the SSH pane is connected to now (`SshView::endpoint`, so Edit and retry to the same host, or Save as bookmark, keeps the colour), else the address the pane was opened with for other protocols, else nothing; the bookmark id is not an input). `TmuxGatewayState::connection` is fixed when the gateway is made. Two bookmarks with one title and one session name no longer share a colour by construction.
- T11: Observe of the gateway pane is applied to the mirrored panes that exist, not only to new ones: `Root::reapply_tmux_observe` (pure decision `observe_to_change`), called from `toggle_observe_pane`, the only writer of Observe.
- U11: a broadcast of one tmux window that ends because another tab is shown says "Broadcast stopped: you left this tmux window." (`tmux::broadcast_end_text`; other endings and plain tabs keep their wording).
- Tests: `tmux_rows` unit tests (colour with connection, connection identity, row height rule and change, card title, card health) and `root::tmux::tests` (`observe_to_change`, `broadcast_end_text`) run on Windows; gpui tests in `root/tmux/root_tests.rs` (`observe_on_the_gateway_reaches_the_mirrored_panes_that_exist_already`, `the_second_row_height_is_noted_by_one_writer`) are `cfg(not(windows))` and run in CI only. The existing colour test was changed to pass the gateway's connection.
- Not covered: the card and the toast are not seen on screen; no gpui test draws the card (nothing asserts the list is gone); the "tmux window" broadcast wording is decided from the tab the broadcast was started in, only on the reconcile path (tab shown changed); Observe set on a single mirrored pane is overwritten the next time the gateway's Observe is toggled.

- Review fixes: (U13) `render` still calls `note_tmux_row_height`: the frame in which the row appears must also drop the measured tiled area (`measured.set(None)`), which only the frame knows is stale; the write stays there by design, through the same single writer. (U11) `broadcast_in_tmux_window` is read before the hub ends a broadcast at all three call sites (reconcile, active pane closed, password leave). (U8) the card says "synchronizing" while the gateway is Attaching even if windows are listed: kept, because Attaching means the session is not yet attached. (T11) a new window made while Observe is on gets observing panes (gpui test); a different per-pane choice is overwritten by the next toggle of the gateway (stated in `docs/usage.md`). T8 limit: a non-SSH gateway keys on the address it was opened with (`history_target`), which an edit does not move.

### Follow-ups

- none yet

## Implicit-state audit 3, Phase 3 stream: leftovers of audits 1 and 2 (items 18 and 22)

One row per plan item, each item its own commit starting "Audit 3 item N:".

| Item | Status | What changed, tests, not covered |
|---|---|---|
| Implicit-state audit 3 item 18: leftovers of audits 1 and 2 (P3 to P9) | in review | P3 (`sync_ui.rs`): `record_applied_sync` / `bookkeeping_warning`; a failed `sync.path` write or trust prune is a warning on the Done step (and in the toast when the dialog is gone), not a silent "done". P4 (`ui/panes.rs`, `root.rs`): `zoom_end_notice`; a zoom ended for a hidden question says why in a toast. P5 (`nekoterm-store/pinned_paths.rs`, `root.rs`): `Store::copy_pinned_paths`; "Save as bookmark" copies the quick-connect address' pins to the bookmark's key (copied, not moved). P6 (`remote_desktop_view.rs`): `toggle_difference_notes`; the down banner names each tab toggle that differs from the bookmark's, which Reconnect keeps. P7 (`session_down.rs`, `ssh_view.rs`, `remote_desktop_view.rs`): `bookmark_if_unedited`, the one rule for both views' `bookmark_id`; the caller check in `root.rs` is gone. P8 (`update/state.rs`, `update/mod.rs`): the pending-update value holds one row per executable (`upsert_pending`, `clear_pending_rows`); old single-row and bare-version values are still read. P9 (`ai_panel.rs`): `McpBusy` tracks listing and calling apart per server (button says which); a tool result dropped because the history was cleared is noted. Tests: `sync_apply_reports_a_failed_path_write`, `the_applied_path_is_stored_and_reported_clean`, `a_zoom_ended_for_a_hidden_prompt_says_why`, `pins_are_copied_to_the_bookmark_key_without_duplicates_or_loss`, `the_banner_names_a_toggle_the_bookmark_has_otherwise`, `an_edited_tab_belongs_to_no_bookmark`, `both_views_answer_bookmark_id_through_the_one_rule`, `each_exe_keeps_its_own_pending_row`, `upsert_drops_rows_nobody_will_act_on_and_reads_the_old_single_row`, `mcp_busy_tracks_list_and_call_apart`, `a_dropped_tool_result_is_noted`. Not covered: no gpui test for the zoom toast, the pin copy through `Root`, or the MCP panel; the existing gpui MCP test was changed (the dropped result now sets a note). |
| Implicit-state audit 3 item 22: render writes moved out (P10, P12) | in review | P10 (`root.rs`, `ai_panel.rs`): the Private flag reaches the AI panel from `Root::sync_ai_private` (state bookkeeping in `sync_focus_with`; the frame's safety net asks for it when the panel is behind), no longer from `render`. P10 (`remote_desktop_view.rs`): `render` no longer schedules a resize or delivers an owed cancel; the resize wish is worked out on pane-size change (`set_pane_size` now takes `cx`), on the server's own resize and on the existing toggle/support events; an owed `CancelResize` is retried by a 100 ms timer task. P12 (`root/toolbar.rs`): `ToolbarWrites::pending`; the bar shows "Saving..." from the moment a change is asked until it is stored. Tests: `the_private_flag_reports_whether_it_changed`, `root_pushes_the_private_flag_from_its_sync_not_from_render`, `render_does_not_write_the_resize_state` (source scans), `a_toolbar_change_is_pending_until_it_is_stored`. Not covered: P12's second half (the floating toolbar drawing the last-used window's copy) was not changed; the owed-cancel timer and the resize scheduling are not exercised by a gpui test. |

### Follow-ups

- P12, floating toolbar draws the last-used window's copy: not done here.
- Limit (P12 mark): the "Saving..." mark is drawn on the visible top bar only. A change that makes a hidden toolbar visible (Hidden to Top) has no bar to carry the mark until it is stored.
- Limit (P6): the banner compares the tab's toggles with the plan the tab last started from (`start_toggles`: the bookmark as it was at that start), not with the bookmark as it is stored now; the current bookmark is not read while the banner is up.
- Review fixes (items 18 and 22): a refused `RequestResize` re-schedules the resize; the pending-update clear is compare-and-remove again (`clear_pending_rows` takes the value that was read); `copy_pinned_paths` ends quietly only on the pin limits and a failed copy is a warning toast; the render-write scan tests cover the whole render fn and all of `root/`.

## For the fold (plan item 23, tracker drift)

Feature PRs no longer edit `docs/TRACKER.md`, so plan item 23 is handed to the next fold PR:

- The row "Implicit-state audit 3 item 3" still says "in review"; it merged as PR 308.
- Phase 2 (items 8 to 15) merged as PR 318; its notes are in `docs/tracker/fix-audit3-phase2.md`.
- Audit 1 items 11 and 12 have no rows (finding P11).
- Rows that say "in progress" for work that merged long ago (finding P11 named rows 97 and
  194-196 at the audit's base; the rows have moved since, so each "in progress" row needs a check
  against its PR before it is changed).
- The tmux title row ("tmux tab title `tmux@<host>`") still describes the old title rule; since
  item 10 a name given before tmux attached shows as "name (tmux@host)" (finding U14).
