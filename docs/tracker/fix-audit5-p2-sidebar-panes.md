# Implicit-state audit 5 phase 2: sidebar and panes

- Session: Windows
- Branch: `fix/audit5-p2-sidebar-panes`
- State: in review
- Started: 2026-12-16
- Replaces: new
- Follows: none
- PR: (not opened yet)

## Item 14: sidebar (C1, C2, C3, C8)

- C1: `move_items(reordering_disabled)` builds the Move up / Move down menu items; while the list is
  sorted, filtered or searched they are disabled and the label says why. `move_step` also refuses
  (with a toast) when a menu opened earlier chooses it after a sort was set.
- C2: removing a Recent entry and "Clear" emit `AppRequest::RecentChanged` after the write; the root
  broadcasts it (`broadcast_recent_changed`) like a connect does. The decision is
  `recent_write_effects` (the write ran: tell the others; it failed: also toast).
- C3: `search_state` turns a search answer into the hits and a `SearchNote`. A failed search sets
  empty hits for the new query (the old query's hits are gone) and the list says "The search
  failed for ..."; the toast stays. A search with more than 500 matches shows "Search stopped at 500
  matches" above the rows. Neither note is drawn while a newer search is running.
- C8: closing the filter bar resets the sort to Manual (`closing_filter_bar_resets`).
- Tests: unit tests in `sidebar::tests` (ran on Windows, failed before the fix, pass after);
  gpui tests (not runnable on Windows, CI only): clearing Recent emits `RecentChanged`, a Move
  chosen while sorted writes nothing, the existing filter-bar toggle test now also checks the sort.
- Not covered: the grey label is text in the menu (the menu has no tooltip field); a store failure
  in the gpui tests is not simulated, only the pure `search_state`.

## Item 16: docked tab name (B3)

- The name a docked tab leaves with its origin pane stays in `Workspace::came_from_tab_name` (keyed by
  pane, so it is the pane's record, not a per-window side table) and now:
  - travels with the pane when its tab moves to another window (`DetachedTab::came_from_tab_name`,
    filled by `take_tab`, applied by `insert_tab`), so a later split-out there gives the name back;
  - is dropped when the tab that hosts the pane is renamed or un-named (`set_tab_name`), so a
    split-out later does not bring back a name from before;
  - is saved in `session-restore.json` (`RestoredTab::docked_names`, the pane's leaf number in
    the tree, optional so older files and older builds read the file as before), remapped when a
    read drops a leaf (`LeafLog`, `remap_docked_names`), and given back to the panes at restore.
- Tests (ran on Windows, failed before the fix, pass after): `nekoterm-ui` `panes::tests::
  a_remembered_tab_name_moves_with_its_pane_to_another_workspace`, `renaming_the_host_tab_drops_the_
  names_its_panes_remember`; `nekoterm` `session_restore::tests::the_names_panes_remember_from_docked_
  tabs_are_saved_and_read_back`, `a_read_moves_a_remembered_name_with_its_leaf_and_drops_what_cannot_stay`.
- Not covered: no gpui test of the cross-window move itself or of `launch_restored_tab` giving the
  names back (both are thin calls to the tested workspace and file functions).

## Follow-ups

- none yet
