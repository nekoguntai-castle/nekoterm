# One look for floating surfaces; docked panels follow the chrome

- Session: Windows
- Branch: `feat/float-look`
- State: in review
- Started: 2026-12-13
- Replaces: new (appearance polish, piece 3 of 6)
- Follows: `docs/tracker/feat-surface-steps.md`
- PR: 355

Toasts, menus, tooltips, the command palette and dialogs share one frame (`widgets::float_frame`): the opaque dialog colour (`Palette::float`), a quieter hairline (`Palette::edge` instead of `border`), an 8 px radius (6 px for tooltips; toasts, menus and tooltips were 4 px) and a soft wide shadow with a faint contact shadow, instead of gpui's medium and large shadows. They stay opaque in every look: the system blurs only what is behind the window, so a see-through float would show terminal text through it. The transfers panel no longer paints a solid fill inside the side column, which already follows the chrome opacity; the AI and widgets panels, in the right-hand drawer that has no fill, take the chrome step themselves. A view in a window of its own is still filled by that window.

Bottom banners are unchanged: their fill is the theme's tab bar colour, which is the palette's panel colour, and they are opaque (the Security banner is a decision surface). The Files view keeps its solid side tints.

## Follow-ups

- none yet
