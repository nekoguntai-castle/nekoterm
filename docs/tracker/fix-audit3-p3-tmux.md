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
- T8: the session colour identity is host label + connection + session name (`tmux_rows::session_identity`, `connection_identity`: the host and port the SSH pane is connected to now (`SshView::endpoint`, so Edit and retry to the same host, or Save as bookmark, keeps the colour), else the address the pane was opened with for other protocols, else nothing; the bookmark id is not an input). `TmuxGatewayState::connection` is fixed when the gateway is made. Two bookmarks with one title and one session name no longer share a colour by construction.
- T11: Observe of the gateway pane is applied to the mirrored panes that exist, not only to new ones: `Root::reapply_tmux_observe` (pure decision `observe_to_change`), called from `toggle_observe_pane`, the only writer of Observe.
- U11: a broadcast of one tmux window that ends because another tab is shown says "Broadcast stopped: you left this tmux window." (`tmux::broadcast_end_text`; other endings and plain tabs keep their wording).
- Tests: `tmux_rows` unit tests (colour with connection, connection identity, row height rule and change, card title, card health) and `root::tmux::tests` (`observe_to_change`, `broadcast_end_text`) run on Windows; gpui tests in `root/tmux/root_tests.rs` (`observe_on_the_gateway_reaches_the_mirrored_panes_that_exist_already`, `the_second_row_height_is_noted_by_one_writer`) are `cfg(not(windows))` and run in CI only. The existing colour test was changed to pass the gateway's connection.
- Not covered: the card and the toast are not seen on screen; no gpui test draws the card (nothing asserts the list is gone); the "tmux window" broadcast wording is decided from the tab the broadcast was started in, only on the reconcile path (tab shown changed); Observe set on a single mirrored pane is overwritten the next time the gateway's Observe is toggled.

- Review fixes: (U13) `render` still calls `note_tmux_row_height`: the frame in which the row appears must also drop the measured tiled area (`measured.set(None)`), which only the frame knows is stale; the write stays there by design, through the same single writer. (U11) `broadcast_in_tmux_window` is read before the hub ends a broadcast at all three call sites (reconcile, active pane closed, password leave). (U8) the card says "synchronizing" while the gateway is Attaching even if windows are listed: kept, because Attaching means the session is not yet attached. (T11) a new window made while Observe is on gets observing panes (gpui test); a different per-pane choice is overwritten by the next toggle of the gateway (stated in `docs/usage.md`). T8 limit: a non-SSH gateway keys on the address it was opened with (`history_target`), which an edit does not move.

## Follow-ups

- none yet
