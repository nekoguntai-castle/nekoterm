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
  failed for ..."; the toast stays. A search that returns the limit shows "Showing the first 500
  matches" above the rows. Neither note is drawn while a newer search is running.
- C8: closing the filter bar resets the sort to Manual (`closing_filter_bar_resets`).
- Tests: unit tests in `sidebar::tests` (ran on Windows, failed before the fix, pass after);
  gpui tests (not runnable on Windows, CI only): clearing Recent emits `RecentChanged`, a Move
  chosen while sorted writes nothing, the existing filter-bar toggle test now also checks the sort.
- Not covered: the grey label is text in the menu (the menu has no tooltip field); a store failure
  in the gpui tests is not simulated, only the pure `search_state`.

## Follow-ups

- none yet
