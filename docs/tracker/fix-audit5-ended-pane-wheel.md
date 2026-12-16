# Implicit-state audit 5 item 7: an ended pane does not keep the dead program's mouse mode

- Session: Windows
- Branch: `fix/audit5-ended-pane-wheel`
- State: in review
- Started: 2026-12-16
- Replaces: new
- Follows: none
- PR: (not opened yet)

F1: when a program exited while it had mouse reporting on, the ended pane kept those mode bits, so the wheel
was decided as "report to the program" and did nothing, and link gestures, the scrollbar and the sticky prompt
behaved as if the program were still reading the mouse. `effective_mode(mode, ended)` masks MOUSE_MODE and
ALTERNATE_SCROLL once the lifecycle is Ended; `TerminalView::mode()` applies it, so the wheel, link gesture,
sticky prompt and scrollbar hover/click read the masked mode. ALT_SCREEN is kept on purpose: the grid is still
the dead program's alternate screen and `current_input()` (the Prod Shield invariant) must keep refusing it.

Tests: `wheel_scrolls_history_on_an_ended_pane_left_in_mouse_mode` (pure, ran on Windows; against an identity
stub it failed with `left: Report, right: Scrollback`). Two gpui tests in `view/ux_tests.rs`
(`wheel_scrolls_history_on_an_ended_pane_left_in_mouse_mode`, `an_ended_pane_that_died_on_the_alternate_screen_is_still_not_read`)
are Linux-only; the first failed in CI because it scrolled before the pane had moved to Ended (`is_running()` goes false when the exit flag is set, while the lifecycle is still Running until the next wake), so it now waits for the Ended lifecycle. Neither was run here. Not covered: nothing seen on screen. A program that died on the
alternate screen still shows the alternate grid, which has no history.

## Follow-ups

- Ended panes that died on the alternate screen show the alternate grid; showing the primary screen's history
  would need the terminal to switch screens on end.
