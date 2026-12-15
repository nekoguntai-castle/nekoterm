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

Not covered: the name of a docked tab is not saved in the session file (a restart forgets it) and
does not travel with a pane that moves to another window; a tab closed (not selected) leaves
`shown_tabs_seen` naming a closed tab, which `pick_partner` ignores.

## Follow-ups

- Keep `came_from_tab_name` in the session file if restart should bring the name back.
