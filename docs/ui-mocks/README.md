# UI mocks

Static SVG mocks for work-list item 4 in `docs/ui-design.md`. Not pixel specs: they fix structure, vocabulary and states. Colours follow the default dark theme (background `#1e1e1e`, text `#d4d4d4`, accent blue); the real app derives chrome colours from the active theme in `ui/palette.rs`. Orange dashed boxes and text are annotations, not UI. Nothing here has been built.

| File | Shows | Decisions |
|---|---|---|
| `01-settings-window.svg` | Settings window, Appearance page: page list, search, scope switch (Defaults / Profile / This connection), changed dot and Reset, inherited "from Defaults" row, disabled row with reason, slider + number, preview terminal, "Open settings as JSON", revert button | D4, D7, D9 |
| `02-toolbar-editor.svg` | Toolbar in edit mode (handles, selected item, remove badge, insertion line, drag ghost), argument-driven item form, searchable grouped action list, separator / spacer / menu, Reset / Cancel / Done, keyboard alternative | D5 |
| `03-title-bar.svg` | Custom title bar holding the tabs, drag area, Min / Max / Close zones, Snap Layouts flyout on Max hover, hit-region legend, custom vs system title bar setting | D6, D1 |
| `04-pane-headers.svg` | Three panes: header contents, focused pane, broadcast frame plus toolbar pill, excluded pane, disconnected pane with Reconnect, drag-by-header drop zones | D1, D2 (tiled part only) |

## Open questions

1. Title bar height: 40 px (mock) or 30 px? The design doc claims 30 px gained; that depends on this.
2. Settings opens as its own window (mock) or stays a modal over the main window as today?
3. Scope switch on the Connection scope: do bookmarks without a profile show "Profile: none", or the default profile by name?
4. Toolbar label mode is bar-wide here. Per-item labels needed?
5. Broadcast: set picked from the pane header menu and the pill's "Edit set". Is a separate picker dialog wanted? Should disconnected panes be skipped silently (mock) or block the send?
6. Pane header: one fixed layout. Should it collapse to a thin line (title only) at small sizes, or be hideable when a pane is alone in the tab?
7. Snap Layouts on the custom bar is unverified on the Windows test machine (item 10 verifies it).
8. Icons are placeholders (text glyphs); the 16 px outline icon set is not chosen.
9. Floating panes (item 14) and snap zones are not drawn; pane headers will need a float/dock control then.
