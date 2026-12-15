# Implicit-state audit 4 item 12: background status per layer, tint row, pack pictures

- Session: Windows
- Branch: `fix/audit4-background-status`
- State: in review
- Started: 2026-12-14
- Replaces: new
- Follows: none
- PR: (not opened yet)

Findings A1, A2, A3, A6 and A9 of implicit-state audit 4 (Settings > Background).

- A2: `WindowStatus` and `bg_image::Failure` carry the layer they come from
  (`bg_effect::Layer`: Global, or Tab with "profile P" / "bookmark settings"). `Root::status_layer`
  works it out by comparing the tab's plan or picture with the global settings' (a tab whose look
  equals the global one reports as Global). The global rows draw only Global statuses
  (`Failure::under_global`, the substituted-effect line and "Could not apply" while the window
  status is Global). A tab's status is worded "In this tab (profile P): ..." under the Style tiles
  (`bg_effect::tab_status_lines`, `Failure::in_tab`). For the tiles and rows the simpler honest
  choice was a note, not rows computed from the default profile's values: when the default profile
  sets the opacity, effect or picture, a line under the tiles says the tiles edit only the
  Settings value (`DefaultLayer::sets_look`, `look_note`).
- A3: `controls_for` takes `used_elsewhere` (a profile with opacity below 100%, or a stored tint):
  the Window tint row stays and says "Used in see-through tabs only" (`tint_note`).
- A1: the profile Picture row for a `builtin:<id>` value shows Downloaded / Not downloaded (the
  same `PackUi.present` probe, `bg_pack::pack_state`) and a Download button (same `bg_pack_start`
  job, nothing is selected when it ends). The Background page shows the pack row whenever the
  global value or any profile names a pack picture that is not present
  (`bg_pack::missing_pictures`), not only for the Image look.
- A6: a chip click or typed pack name looks at the pack folder first (off the UI thread,
  `bg_pack::pick_in`), then uses or downloads; "Using X." is shown only for a file that is there.
  A newer picture choice made meanwhile wins (the check token).
- A9: the preview card gets `InForce` (picture failed, effect used) from the Global statuses only
  (`PreviewSpec::in_force`).

Tests: see the PR description. Not covered: the gpui drawing and the click handlers run only on the
real app (no gpui test added: the decisions are the pure functions above); a picture failure of the
global picture is known only while a tab that uses it is in front (the failure is reported for the
tab in front), so the preview and the global row cannot show it from a profile tab; A4, A5, A7, A8,
A10 are other items.

Review round: the "see-through tabs only" wording needs a see-through profile (a stored tint keeps the
row and the old note); `Failure` carries the failed path and the preview uses a status only when it
is about the picture, effect and opacity it shows (`InForce::of`); the effect layer ignores opacity
differences (`effect_differs`); a numbered folder probe (`probes`) keeps a slow answer from
replacing a newer list; the pack folder is looked at again when a page is entered; while a tab that
does not use the global picture is in front the Picture row says its status is not known. A
stale probe answer does not set the list but still settles the download it rode on
(`bg_pack::probe_result`); the preview compares the wanted effect only; the effect row has the same
"reported only while a tab that uses it is in front" note.
Not done: the global failure is still not kept in its own slot (see Follow-ups); a bookmark's own
opacity override is not counted for the tint note.

## Follow-ups

- The global picture's failure is only learnt while a tab with the global picture is in front; a
  per-picture failure list in the window hub would let the page show it from any tab.
