# See-through dividers: hairlines between panes, a sheet edge for the sidebars

- Session: Windows
- Branch: `ui/translucent-seams`
- State: in progress
- Started: 2026-12-14
- Replaces: new
- Follows: none
- PR: (to come)

Every splitter was a 5 px bar in the opaque border colour, so under a translucent look it stood
out as a solid stripe that neither opacity slider touched. The owner picked, from rendered
concepts, "no bar at the sidebar, an edge that still reads when the sidebar and the content are
equally see-through":

- Sidebars (left and right): no line. A faint light edge on the sheet's side and a soft shadow
  across the strip (`SplitLook::SheetEdge`).
- Between tiled panes, above the bottom dock and the fleet drawer: a 1 px low-alpha hairline in
  the middle of an empty strip (`SplitLook::Hairline`).
- All of them: the same 5 px grab strip and resize cursor; the solid accent line while pointed at
  (gpui drops hover styles during a drag, so not while dragging, as before); the focus ring fill
  after keyboard use (sidebar grip).
- The docked panel's own half divider (line + grip pill) is unchanged (`SplitLook::Bare`).

## Follow-ups

- Keep the accent line while a divider is dragged (needs a tracked drag flag; hover styles are
  off during gpui drags).
- The sidebar grip's keyboard focus ring fills the strip under the sheet edge and shadow, so it
  reads a little weaker than the old full-strip ring on dark themes.
