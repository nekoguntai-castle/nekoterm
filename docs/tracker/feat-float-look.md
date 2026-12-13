# One look for floating surfaces; docked panels follow the chrome

- Session: Windows
- Branch: `feat/float-look`
- State: in progress
- Started: 2026-12-13
- Replaces: new (appearance polish, piece 3 of 6)
- Follows: `docs/tracker/feat-surface-steps.md`
- PR: <number, once opened>

Toasts, menus, tooltips, the command palette and dialogs share one frame (`widgets::float_frame`): the opaque dialog colour (`Palette::float`), a quieter hairline (`Palette::edge` instead of `border`), an 8 px radius (6 px for tooltips; toasts, menus and tooltips were 4 px) and a soft wide shadow with a faint contact shadow, instead of gpui's medium and large shadows. They stay opaque in every look: the system blurs only what is behind the window, so a see-through float would show terminal text through it. The AI, widgets and transfers panels no longer paint a solid fill inside the side areas, which already follow the chrome opacity; a view in a window of its own is still filled by that window.

Bottom banners are unchanged: their fill is the theme's tab bar colour, which is the palette's panel colour, and they are opaque (the Security banner is a decision surface). The Files view keeps its solid side tints.

## Follow-ups

- none yet
