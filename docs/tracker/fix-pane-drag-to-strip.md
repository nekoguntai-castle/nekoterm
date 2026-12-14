# A pane dragged back onto the tab bar becomes a tab; numbered split-with list

- Session: Windows
- Branch: `fix/pane-drag-to-strip`
- State: in review
- Started: 2026-12-14
- Replaces: new (owner report on the test build of PR 376)
- Follows: `docs/tracker/fix-tab-drag-split.md`
- PR: <number, once opened>

After splitting two tabs, the owner could move a pane to the left, right or bottom of the other, but dragging it back onto the tab bar did nothing: only the small `+` took a pane, the empty end of the strip cleared the target and a pane's own tab refused it. Now a pane header dropped on the empty end of the tab bar (lit "New tab") or on its own tab becomes a tab of its own, as on `+`. The "Split right with tab..." list puts each tab's place on the strip before its name, so two tabs with the same name can be told apart.

## Follow-ups

- none yet
