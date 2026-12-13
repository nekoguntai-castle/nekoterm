# A calmer keyboard focus ring, shown only after keyboard use

- Session: Windows
- Branch: `feat/focus-ring`
- State: in progress
- Started: 2026-12-13
- Replaces: new (appearance polish, piece 4 of 6)
- Follows: `docs/tracker/feat-surface-steps.md`
- PR: <number, once opened>

The ring was the full ink colour (white on dark themes, black on light) drawn with a 1 px blur, and confirm and password dialogs focus a button as they open, so a bright halo showed even for mouse users. Now: the ring is the accent moved toward the ink only as far as it needs to keep 3:1 on every ground and on the accent and selected fills (the palette tests that held for the white ring still hold); a 1 px gap in the dialog colour separates it from the element; the blur is 0.5 px. The root shows rings after a key press and hides them after a mouse press (`Palette::focus_visible`, like a browser's focus-visible); focus itself does not move, and the first key shows the ring again. The flag starts hidden and lives in the palette global; every window (terminal, view and toolbar windows) writes it there, and each terminal window takes it from there when it draws. Text fields, the active tab, the cursor row of the Files pane, the sidebar and open menus and selects keep their focused border at all times: it says where typing goes, not which control a key would press.

## Follow-ups

- none yet (the 1 px gap is always the dialog colour; on a button on the sidebar or a terminal it shows as a thin raised edge, judged on screen)
