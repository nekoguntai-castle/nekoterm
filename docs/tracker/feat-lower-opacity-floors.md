# Lower the window and sidebar opacity floors to 10%

- Session: Windows
- Branch: `feat/lower-opacity-floors`
- State: in review
- Started: 2026-12-14
- Replaces: new
- Follows: none
- PR: <number, once opened>

The owner asked for lower minimums on both opacity sliders. The window opacity floor (30%) came
from the first opacity PR with no measurement behind it; the sidebar, tabs and toolbar floor
(60%) was set later on request. Both are now 10% (slider, reader, stored range). Not 0%: the
window never turns fully clear.

Measured (WCAG contrast of the theme's text over its fill at the opacity, blended with a flat
backdrop): NekoTerm Dark text over white is 3.0:1 at 60%, 1.3:1 at 30%, 1.2:1 at 10%; over mid
grey 4.1:1 at 30%, 3.1:1 at 10%; over black 13:1 or more at any opacity. NekoTerm Light mirrors
it. Readability depends on what is behind the window more than on the floor. Real Acrylic and
Mica add their own tint and were not measured; not seen on screen.

## Follow-ups

- Minimum contrast measures text against the theme background, not against what is behind the
  window, so it cannot help over a bright backdrop at low opacity. A text shadow or outline in
  the renderer would.
