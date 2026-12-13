# Coloured cells in a see-through window: one layer, readable text

- Branch: fix/cell-bg-contrast
- State: in review
- PR: not opened yet

Follow-up to fix/cell-bg-opacity, from the owner's on-screen report on v0.2.1-rc.1 (a tmux session still looked solid; text on coloured lines hard to read at low opacity).

- In a see-through window without a picture, the window fill is painted only where no cell has its own background. Before, a coloured cell was a second translucent layer over the fill, so at 80% it showed at 96% and looked solid (tmux status bars and window styles, any program that paints whole panes).
- Minimum contrast measures text against the colour a coloured cell shows (its colour mixed with the theme background at the window opacity), not its opaque colour.

Not covered: with a picture, a coloured cell is still one translucent layer over the picture (unchanged).
