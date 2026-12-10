# Implicit-state audit 3, Phase 3: discovery listings, restores and layouts (items 16 and 17)

- Session: Windows
- Branch: `fix/audit3-p3-discovery`
- State: in review
- Started: 2026-12-10
- Replaces: new
- Follows: `docs/tracker/fix-audit3-p2-targets.md` (item 13; this branch is built on it)

## Item 16: listings and restores report what they dropped (M-08, M-09, M-01, M-17, M-14, M-07)

M-08: parsers read one row past the cap (`PROBE_ITEMS`) and `cap_list` reports the cut; `DiscoverySnapshot.cut`, `DiscoveryResult.docker_cut` / `kube_cut`; the dialogs say "(first 512 shown)" / "First 512 shown; more exist and are not listed." M-01: `SourceStatus::Partial` (local VMs: some providers answered, one failed) shows the count and "not listed: WSL: ...". M-17: both dialogs' footers show "Listed N min ago" (`listing_age_text`; it is redrawn with the dialog, not on a timer). M-14: the dialog keeps the `DiscoveryConfig` its listing used and Root calls `relist_if_settings_changed` when the store becomes ready (`listing_is_stale`). M-09: `session_restore::parse` fills `SessionSnapshot.left_out` (`LeftOut`: unreadable, over the tab limit, over the window limit) and the startup restore toasts "N tabs from the last session were not restored: ..."; `update::restore::Snapshot::left_out` and `Reject::message` give a toast after an update restart (only when "reopen my tabs" is on). M-07: a restored SSM target with no profile or region says the AWS default (or AWS_PROFILE) and the config region apply. Tests (run): `a_list_longer_than_the_cap_says_it_was_cut`, `a_cut_list_is_reported_and_an_exact_fit_is_not`, `a_vm_list_over_the_cap_still_shows_it_was_cut`, `merge_keeps_a_failed_provider_visible_when_another_is_ok` (core); `source_lines_name_what_was_cut_and_what_failed`, `the_listing_age_never_says_now_once_it_is_older`, `a_listing_made_before_the_store_was_ready_is_stale_once_settings_load`, `restore_reports_the_number_of_tabs_it_left_out`, `a_read_counts_the_records_it_did_not_bring_back`, `a_restored_ssm_target_without_profile_or_region_says_the_defaults_apply`. Not covered: the toasts and the Root relist are not exercised in a gpui test; the cap on the saving side (30 tabs, 8 windows, panes of Private or Files kind) is still silent when the file is written, only what a read drops is reported; the age text does not tick by itself.

## Item 17: restore and layouts keep what they can (M-11, M-12, M-13, M-10)

M-11: `RestoreTarget::ShellProfile` carries the pane's `cwd` (new field, optional so old files load); `origin_record` writes it and the Reconnect of a restored shell-list tab opens in it when it is still a directory (`validated_cwd`, as a plain shell's). M-12: a pane left out of a saved layout is named by kind (`CaptureSource::Tmux`, `Target`, `NoAddress`, besides `Notice`; `CaptureStats::skipped_kinds` feeds the dialog) instead of "notice". M-13: `parse_wsl_with_running` takes the distributions `wsl -l --running -q` printed, so a localised state word no longer makes every distro offline; when that query fails, a state in another language is shown as printed with "(not checked)". M-10: Settings validates AWS profile and region with `validate_aws_cli_value`, the rule the listing and connect use (up to 128 characters, `@`, `:` and `/` allowed), and a refused value says "Not saved: ... Still using X." (`aws_option_problem` takes the value in force). Tests (run): `capture_names_the_kind_of_every_pane_it_skips`, `settings_accepts_the_aws_names_the_core_accepts_and_says_what_stays_in_force` (`layouts_ui`, `host_discovery_ui`); `parses_wsl_multi_word_localized_state_and_ignores_multiline_prose` (extended; core); `origin_record` and `restore_targets_round_trip_and_an_unknown_kind_is_refused` (`pane_origin`). Not covered: the restored shell-list tab actually starting in its directory and the layout dialog text are not exercised in a gpui test; the gpui test in `root/tmux/root_tests.rs` now expects `CaptureSource::Tmux` for a tmux pane (not run on Windows); the English-only fallback for WSL state when the second query fails; the WSL probe itself (needs WSL).

## Review fixes (second commit)

- The listing-age footer of both dialogs is redrawn every 30 s while a listing is shown (`ensure_age_tick`: one task in a field, it ends with the dialog); the age text no longer stays at "just now".
- A session file whose tabs are all unreadable still reports them: `parse_counted` / `read_counted` return the `LeftOut` count with `None`, and the startup restore toasts it (`a_file_whose_tabs_are_all_unreadable_still_reports_them`). `cleaned_tabs - kept` is a saturating subtraction.
- A shell-list tab's `cwd` is cleaned with `is_safe_local_cwd` when read (`a_shell_list_tab_directory_is_cleaned_when_read`); `validated_cwd` (a disk check) runs in the background closure of the Reconnect.
- Settings words a value that was already stored and is refused as "This stored AWS profile is refused by the listing and connect: ..." (`aws_stored_problem`), not "Not saved".

## Not covered

- A restored shell-list tab for a WSL distribution on Windows ignores its saved directory: a WSL entry opens through the discovered-host path (`open_discovered_local_at`), which does not take a start directory.
- The age redraw loop and the toasts are not run in a gpui test on Windows (`a_shown_listing_keeps_one_age_redraw_loop` runs on CI only).

## Follow-ups

- The cap on the saving side (30 tabs, 8 windows) is still silent.
