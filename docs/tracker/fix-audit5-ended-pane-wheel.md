# Implicit-state audit 5 item 7: an ended pane does not keep the dead program's mouse mode

- Session: Windows
- Branch: `fix/audit5-ended-pane-wheel`
- State: in review
- Started: 2026-12-16
- Replaces: new
- Follows: none
- PR: (not opened yet)

F1: when a program exited while it had mouse reporting or the alternate screen on, the ended pane kept
those mode bits, so the wheel was decided as "report to the program" and did nothing, and links, selection
and the sticky prompt behaved as if the program were still reading the mouse. `effective_mode(mode, ended)`
masks MOUSE_MODE, ALT_SCREEN and ALTERNATE_SCROLL once the lifecycle is Ended; `TerminalView::mode()` (the
reader used by the wheel, `link_gesture_active`, `sticky_prompt_allowed`, selection and key encoding) applies it.

Test: `wheel_scrolls_history_on_an_ended_pane_left_in_mouse_mode` (pure; runs on Windows; failed before the
fix with `left: Report, right: Scrollback`). Not covered: a gpui test driving a real ended view (does not run on
Windows), nothing seen on screen. A program that died on the alternate screen leaves the alternate grid, which
has no history, so only the mouse-mode case gains scrollback there.

## Follow-ups

- Ended panes that died on the alternate screen show the alternate grid; showing the primary screen's history
  would need the terminal to switch screens on end.
