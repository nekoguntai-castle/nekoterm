# nekoterm-ui

Reusable UI building blocks for NekoTerm (`gpui` 0.2.2 + `nekoterm-store`), kept separate from
session backends (`nekoterm-core`) and application window/root orchestration (`nekoterm`).

## Contents

- `ui`: stateless widgets, form/focus helpers, palette/contrast math, text field/buffer, modal
  scrims, menus, scrollbars, custom titlebar chrome, toolbar rendering, split/floating/docked pane
  layout engines, and tab strip/drag helpers.
- `actions`: `Action` enum, `Chord` parser/formatter, `Keymap`, and action metadata/tips.
- `tab_activity`, `tab_label`, `tab_mark`, `tab_tint`: tab presentation, title cleaning,
  environment marks, and tinting helpers.
