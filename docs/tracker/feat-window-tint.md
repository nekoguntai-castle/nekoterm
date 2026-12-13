# Settings, Background: a colour of your own for the see-through window

- Session: Windows
- Branch: `feat/window-tint`
- State: in review
- Started: 2026-12-13
- Replaces: new
- Follows: `feat-translucent-look.md`
- PR: not opened yet

A "Window tint" row under "Behind the window" sets the colour a see-through terminal is filled with,
instead of the theme's background.

- Setting `ui.window_tint`: `#rrggbb` or empty/absent (the theme's colour). Registered as text on
  the Background page, global only, not portable; `check_value` accepts only empty or exactly
  `#rrggbb` (`Color::parse_hex6`), so an import or the JSON view refuses anything else. Reading
  (`bg_effect::tint`) turns any other stored value into "theme colour".
- Drawn only while the pane is see-through and has no picture (`bg_effect::applied_tint`); at 100%
  it is remembered. `TermSettings::window_tint` carries it to `Theme::window_tint`
  (`Theme::window_fill`); the renderer theme cache key includes it (`root/look.rs`
  `renderer_theme_key`, also for the edited theme). The window fill and default-background cells
  use the tint; coloured cells keep their own colour. `snapshot::shown_bg` measures default cells
  against the tint and mixes coloured cells with it, so minimum contrast keeps text readable on a
  light tint. The sidebar, tabs and toolbar are not tinted.
- Row visibility: `bg_effect::tint_shown` (wherever "Behind the window" is shown, plus Translucent
  without a material); a search hit shows it too (`Wanted::tint`).
- Picker: `nekoterm-ui` `ui::hsv` (HSV <-> RGB, unit tested) and `ui::color_picker` (saturation/value
  square from two gradients, hue strip from six gradient segments; click or drag). The row has the
  current colour, a hex field, Choose.../Done, Theme colour, and while open the picker plus the
  theme colour and twelve swatches. The settings preview shows the tint.

Verified with unit tests (`bg_effect`, `snapshot`, `preview`, `hsv`, `color_picker`, registry);
not seen on screen. The settings layout tests (`layout_sweep.rs`, `dialog_tests.rs`) only build on
Linux and macOS and were not run here; their prep now opens the tint row with the picker.

## Follow-ups

- Per-profile tint (the setting is global for now).
- Keyboard control of the gradient square and hue strip (the hex field and swatches are reachable
  by keyboard).
