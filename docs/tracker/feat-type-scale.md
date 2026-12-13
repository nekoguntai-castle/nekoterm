# One radius scale and one type scale

- Session: Windows
- Branch: `feat/type-scale`
- State: in progress
- Started: 2026-12-13
- Replaces: new (appearance polish, piece 5 of 6)
- Follows: `docs/tracker/feat-float-look.md`
- PR: <number, once opened>

Radii and text sizes were literals spread over both crates (corner radii from 1 to 170 px, text from 10 to 22 px in half-point steps). `nekoterm-ui/src/ui/scale.rs` now names three radius steps (`R_CONTROL` 4, `R_CARD` 6, `R_FLOAT` 8; `widgets::FLOAT_RADIUS` is `R_FLOAT`) and six text steps (`T_CAPTION` 11 to `T_HERO` 24), and every screen uses them. Circles and pills use `rounded_full()`; tiny marks (progress bars, scrollbar thumbs, swatches, dots) keep their small radius; icon glyphs, the terminal grid, the settings font preview and the notice view keep their own sizes. Captions at 10 and 10.5 px rise to 11, 11.5 to 12 and 12.5 to 13; 14 to 16 px headings become 15. Line heights are unchanged. No behaviour changes other than these sizes.

## Follow-ups

- Notice view (`notice_view.rs`) still uses its own 20 and 22 px titles; move it to `T_TITLE` when that file is next open.
- Check the 10 px badge in the strip and the settings preview badge, which kept their literal size.
