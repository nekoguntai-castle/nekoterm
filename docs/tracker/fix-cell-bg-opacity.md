# Coloured cell backgrounds follow the window opacity

- Session: Windows
- Branch: `fix/cell-bg-opacity`
- State: in review
- Started: 2026-12-13
- Replaces: new
- Follows: none
- PR: <number, once opened>

Under a see-through look only the terminal's default background took the window opacity; a cell
a program gave its own background colour was drawn solid. tmux paints its status line that way,
and many tmux themes give every pane a background (`window-style`), so a tmux session looked
opaque. Such cells are now drawn at the same opacity as the default background (never more
opaque than the colour itself). Selection, search marks and the cursor stay solid.

## Follow-ups

- With a background picture and a solid window, coloured cells still cover the picture (the
  opacity is 100% there); decide whether they should let it through too.
