# Settings, Background: Solid, Translucent, Image, and one "Behind the window" choice

- Session: Windows
- Branch: `feat/translucent-look`
- State: in review
- Started: 2026-12-13
- Replaces: new
- Follows: none
- PR: not opened yet

The Look tiles were Solid, Frosted, Tinted, Clear and Image, with a second "Window effect" row that repeated the Frosted, Tinted and Clear choice. Now there are three tiles (Solid, Translucent, Image) and one choice, "Behind the window": Blur (Windows Acrylic, stored `acrylic`, the default), Wallpaper tint (Windows Mica, stored `mica`) or None (plain see-through, stored `clear`, the old Clear).

- The choice is shown under the tiles whenever anything is see-through: the Translucent look, an Image with the window opacity below 100%, or the sidebar, tabs and toolbar below 100% under any look (`bg_effect::behind_choice_shown`). It is hidden where neither material is supported (not Windows, or an old build); there see-through is plain clear. A search hit on the setting still shows it, with its options disabled and the reason.
- Clear is no longer a tile; it is the option None. `Effect::Clear` and `Mode::Clear` are also the fallback `plan` uses when no material is supported (None stays last in the fallback order). A stored `clear` stays None; `mica` and `mica_alt` read as Wallpaper tint; opacity values and `migrate_legacy` / `migrate_imported` are unchanged, so no settings are rewritten.
- `Preset::Custom` is gone: a picture is Image (solid or see-through), see-through without a picture is Translucent. Picking Translucent keeps the remembered effect and uses the current opacity if below 100%, else 80%.
- Profiles list the same setting under "Behind the window" with the three options.
- The sidebar, tabs and toolbar opacity now goes from 60 to 100% (`MIN_CHROME_OPACITY`; a lower stored value reads as 60). The window opacity keeps 30 to 100%. The chrome's drawn alpha follows the window opacity only through whether the window is see-through at all (`chrome_alpha(see_through, chrome)`), never its value.

Verified with the unit tests in `bg_effect.rs`; not seen on screen.

## Follow-ups

- Blur off Windows: gpui has a blurred window background (WindowBackgroundAppearance::Blurred) that macOS and KDE on Wayland honour; Blur could use it there instead of falling back to None.
- The note that a wanted effect is not available shows only when one material works and the other does not; with none, nothing says plain see-through is used.
