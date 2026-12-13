# Surface steps: every surface follows the one Look setting

- Session: Windows
- Branch: `feat/surface-steps`
- State: in progress
- Started: 2026-12-13
- Replaces: new (appearance polish, piece 1 of 6)
- Follows: none
- PR: <number, once opened>

The palette gains the four surface steps (ground, chrome, sheet, float/decision; `docs/ui-design.md`, "Surface steps") and `set_see_through`, which sets the chrome and ground opacity together and works the text colours out again so they keep 4.5:1 over white or black behind the window. The root gives it the ground opacity next to the chrome opacity. The chrome opacity row in Settings says when the chosen value is below the theme's `chrome_text_floor`. Nothing uses the new steps yet; the only visible change is chrome text that stays readable at a lowered chrome opacity, and the Settings line.

Verified: unit tests over every built-in theme (sheets, ground text, chrome text down to its floor, solid unchanged, back to solid restores the theme's text).

Not covered: the on-screen check waits for the later pieces that use the steps.

## Follow-ups

- Pieces 2 to 6: Welcome and notice panes on ground and sheets with the new layout; docked panels and the shared float look; the focus ring; the radius and type scale; fades.
