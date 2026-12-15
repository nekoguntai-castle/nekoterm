# Implicit-state audit 4 item 10: tab split and dock rules

- Session: Windows
- Branch: `fix/audit4-tab-split-rules`
- State: in review
- Started: 2026-12-14
- Replaces: new
- Follows: none
- PR: (not opened yet)

Findings D1-D6 of the fourth implicit-state audit (tabs, panes, windows, menus). Decision of the
owner: a tab that hosts a tmux gateway may be docked into another tab's split inside the window.

What changed:

- D1: one in-window rule, `Root::split_refusal` / `split_target_refusal` (on `tmux_refuses_move`,
  pure parts in `tab_move.rs`: `SplitRefusal`), used by the drag partner, the dock overlay, the
  drop (`dock_tab_onto`), "Split right with tab..." and the palette. The wording is about
  splitting, never "would close its tmux windows" (that stays for leaving the window,
  `tab_move_refusal`).
- D2: the candidates are computed once when the menu opens (`split_candidates`). "Split right with
  tab..." is greyed out with a note when the tab itself is refused or no tab can take it; the list
  shows tabs that cannot take the split as disabled rows with the reason ("tmux window", "only
  floating panes"). A single other tab still goes at once, but only when it is the only other tab.
- D3: `Workspace::came_from_tab_name` keeps the name of a named tab that is docked, by its origin
  pane; `detach_pane_to_new_tab` gives it back (used once). Covers the cross-window dock too (it
  goes through `dock_tab`).
- D4: `TabDragHover::Dock` carries a `DockCue` (allowed, no room, refused with a reason); the
  overlay draws "Not allowed: tmux window" etc. and keeps "Not enough room" for the room case.
- D5: `shown_tabs_seen` is written by `on_shown_tab_changed`, not in render. A tab that is not
  shown partners with the shown tab; the shown tab partners with the tab shown before it only
  while the record is about it.
- D6: `on_shown_tab_changed` is the one hook for `select`, `dock_tab_onto` and the pane move and
  detach paths (cancel pane drag, tmux selection, evict cached shapes, theme preview drop).

Tests: `tab_drag::the_dock_cue_says_why_a_side_is_refused`, `dock::docked_tab_name_comes_back_when_split_out`,
`tab_menu` unit tests (`split_with_list_shows_ineligible_tabs_disabled`, partner choice, candidate
order, menu hint, rule), and Linux gpui tests in `root/tab_move_tests.rs` (not run on Windows).

Review fixes (second round):

- R1: `Workspace::detach_pane` (keyboard and menu "Detach pane") takes the remembered tab name, and
  `detach_pane_to_new_tab` is now a thin call to it (one function); `detach_active_pane` calls the hook.
- R2/R5: `adopt_detached_tab`, `close_tab`, `close_pane`, tmux teardown and `detach_tab_for_transfer`
  take `shown_tab()` before the workspace moves `active` and hand it on (`select_from`,
  `after_tab_removed`, `dock_tab_onto_from`), so the hook sees the real change.
- R3: `replace_pane_in_place` moves the `came_from_tab_name` entry to the new pane id.
- R4: `SplitRefusal::Gone` (`split_target_refusal_of`) for a tab closed meanwhile.
- R6: confirmed (a session's gateway tab is the tab that holds the gateway pane, so a docked gateway
  tab's key is orphaned and pruned): `tmux_rows::rekey_last`, called in `dock_tab_onto_from`.

Tests added: panes `detach_pane_gives_back_the_name...`, `replacing_a_pane_in_place_moves...`,
tmux_rows `a_docked_gateway_tab_takes...`, the tab_menu rule test (`Gone`), and Linux gpui tests in
`root/tab_move_tests.rs` (`detach_pane_returns_the_name...`, `an_adopted_tab_records...`,
`splitting_beside_a_tab_that_closed...`; the gateway dock test also checks `tmux_last_window`). The
gpui tests were not run on Windows.

Not covered: the name of a docked tab is not saved in the session file (a restart forgets it) and
does not travel with a pane that moves to another window. The gateway re-key check in the gpui test
cannot tell the re-key from a later `note_tmux_selection` when the gateway tab is the shown one.

## Follow-ups

- Keep `came_from_tab_name` in the session file if restart should bring the name back.
