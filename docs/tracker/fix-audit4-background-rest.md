# Implicit-state audit 4 item 16: pack download close, picture broadcast, sidebar palette, connecting fill, widgets timer

- Session: Windows
- Branch: `fix/audit4-background-rest`
- State: in review
- Started: 2026-12-14
- Replaces: new
- Follows: `fix-audit4-background-status.md`
- PR: (not opened yet)

Findings A5, A7, A8, A10 and F6 of implicit-state audit 4.

- A5: Settings owns a running picture download and stops it when it closes. That was silent. The
  one place a Settings dialog leaves (`Root::remove_modal`) now asks the dialog whether a download
  runs (`SettingsDialog::download_running`) and shows `bg_pack::closing_settings_effect`
  (see below). The plan allowed either an app-level job owner or this
  wording; the wording was chosen (see Follow-ups).
- A7: `AppRequest::PictureFilesChanged` is handled by `Root::on_picture_files_changed` and then
  broadcast to every other window (`window_hub::broadcast_picture_files_changed`), like the layouts
  and quick commands. Before, only the window hosting Settings reloaded; the others waited for the
  30-second re-check.
- A8: `Sidebar` keeps its window's chrome and ground opacity (`set_see_through`, pushed by
  `Root::sync_chrome_alpha` before its early return) and draws with `sidebar_palette(own, global)`:
  the global palette (theme, focus ring) with this window's levels.
- A10: `TermSettings::host_fill` uses the window tint when there is one (a pane of SSH, telnet or
  serial before its terminal exists), as a terminal does.
- F6: the widgets panel owns a one-second timer (`timer_change`: runs exactly while shown) and
  reads its summary through a `FleetSource` (a weak read of its window's root), so `Root::render`
  no longer writes into it. `Root::set_widgets_visible` is the one writer of the shown flag and
  tells the panel. The card says "Notes (this window)" and the clock card "App uptime".

Tests: `bg_pack::tests::closing_settings_during_a_download_says_it_was_cancelled`,
`view::tests::a_connecting_pane_is_filled_with_the_window_tint_like_a_terminal`,
`sidebar::tests::a_sidebar_draws_with_its_own_windows_palette`,
`widgets_panel::tests::the_timer_runs_exactly_while_the_panel_is_shown` (all run on Windows).
gpui tests, written but NOT run here (Linux CI only): `window_hub::gpui_tests::picture_files_changed_reaches_every_window`,
`widgets_panel::ui_tests::clock_ticks_without_root_redraw`.

Not covered: the toast on close and the sidebar levels in a real second window were not seen on
screen; no test drives `remove_modal` itself (the decision is the pure notice function plus a
one-line read of `download_running`).

## Follow-ups

- A5 app-level job owner (the download surviving a closed Settings) is not done: the job, its
  result handling and its progress redraw live in the dialog; moving them is a larger change.
- Other views that read the global palette (title bar, panels) still draw with the active window's
  see-through levels; only the sidebar was in this item.
- The Session & Fleet Summary card still shows transfers of all windows next to this window's
  counts.

## Review round

- Opening the widgets panel panicked (the panel read its root while the root was being updated).
  `Root::set_widgets_visible` now reads the summary itself and hands it to `set_visible`; the timer
  reads the root only from its own task. Test (Linux CI only):
  `window_hub::gpui_tests::the_widgets_panel_opens_through_the_root_and_ticks`.
- A5: closing Settings (or its window) with a download running also broadcasts
  `PictureFilesChanged`; the notice reads "Background picture download stopped. Pictures already
  downloaded are kept." (`bg_pack::closing_settings_effect`, run for the dialog in `remove_modal`
  and for a closing window in the root's release hook).
- `GroupDeleteDialog` and `MoveDialog` use the palette they were opened with.
- `picture_files_changed_reaches_every_window` asserts the pack folder is known instead of
  returning early.
