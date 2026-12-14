# Drag a tab into the window to split; "New window" only outside it

- Session: Windows
- Branch: `fix/tab-drag-split`
- State: in review
- Started: 2026-12-14
- Replaces: new (owner report on 0.2.1-rc.4)
- Follows: none
- PR: <number, once opened>

The owner dragged a tab into the right part of the window to put it beside the other tab, and every place said "New window". Cause: the dock zones skipped the tab being dragged when it was the shown one (the content under the pointer was its own), and any place 44 px below the strip with no target counted as a tear-off. Now: the shown tab dragged over its own area docks beside its partner (the tab shown before it, else its neighbour), and the area draws that tab's panes under a veil with the zone labelled with the dragged tab's name; a tab tears off only when the pointer leaves the window. "Split right with tab..." in the tab menu and the palette (action `split_with_tab`) puts a tab on the right of another tab's active pane without dragging.

## Follow-ups

- none yet
