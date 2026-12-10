# Implicit-state audit 3 item 21: tmux tidy-up (U8, U12, U13, T8, T11, U11)

- Session: Windows
- Branch: `fix/audit3-p3-tmux`
- State: in review
- Started: 2026-12-10
- Replaces: new
- Follows: `fix/audit3-p2-tmux` (Phase 2 tmux items 9-11, not on main yet; this branch is made from it)
- PR: none yet

- U8, U12 (owner's decision 5, option a): the tmux session card (the gateway pane's overlay) shows the connection's state only: title, health line, **New tmux window**, **Detach tmux**. The title comes from the session list (`tmux_rows::card_title`, the same title the main-row entry has, with the `· session` suffix when two sessions share a host); the health line is `tmux_rows::card_health` ("Connected", "synchronizing" while the windows are not listed, "N paused"). The window list, the window and pane counts, the session-name badge and the current-window mark are gone from the card (the second row has the windows; the row marks the shown tab, so there is one mark).
- U13: one height rule, `tmux_rows::row_height(&Rows)`, read by `Root::tmux_row_height` and by the frame's render (which no longer works the height out again). `tmux_row_seen` has one writer, `Root::note_tmux_row_height` (`tmux_rows::row_height_change`); the render and `follow_tmux_row_height` differ only in what they do to the measured area.
- T8: the session colour identity is host label + connection + session name (`tmux_rows::session_identity`, `connection_identity`: the live bookmark id, else the address the pane was opened with, else nothing). `TmuxGatewayState::connection` is fixed when the gateway is made. Two bookmarks with one title and one session name no longer share a colour by construction.
- T11: Observe of the gateway pane is applied to the mirrored panes that exist, not only to new ones: `Root::reapply_tmux_observe` (pure decision `observe_to_change`), called from `toggle_observe_pane`, the only writer of Observe.
- U11: a broadcast of one tmux window that ends because another tab is shown says "Broadcast stopped: you left this tmux window." (`tmux::broadcast_end_text`; other endings and plain tabs keep their wording).
- Tests: `tmux_rows` unit tests (colour with connection, connection identity, row height rule and change, card title, card health) and `root::tmux::tests` (`observe_to_change`, `broadcast_end_text`) run on Windows; gpui tests in `root/tmux/root_tests.rs` (`observe_on_the_gateway_reaches_the_mirrored_panes_that_exist_already`, `the_second_row_height_is_noted_by_one_writer`) are `cfg(not(windows))` and run in CI only. The existing colour test was changed to pass the gateway's connection.
- Not covered: the card and the toast are not seen on screen; no gpui test draws the card (nothing asserts the list is gone); the "tmux window" broadcast wording is decided from the tab the broadcast was started in, only on the reconcile path (tab shown changed); Observe set on a single mirrored pane is overwritten the next time the gateway's Observe is toggled.

## Follow-ups

- none yet
