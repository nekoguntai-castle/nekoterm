# Quiet motion: short fades, off with the OS setting

- Session: Windows
- Branch: `feat/quiet-motion`
- State: in progress
- Started: 2026-12-13
- Replaces: new (appearance polish, piece 6 of 6)
- Follows: `docs/tracker/feat-type-scale.md`
- PR: <number, once opened>

Dialogs and their scrim, context menus and toasts fade in over 120 ms (ease out) the first time they show; nothing slides, bounces or fades out (`nekoterm-ui/src/ui/motion.rs`). The scrim's dimming is now a child of the scrim, so it fades while the scrim takes the mouse at once. No motion when Windows' Animation effects setting is off (`platform::reduce_motion`, read at start and whenever a window becomes active) or when `NEKOTERM_REDUCE_MOTION` is set; `scripts/lib-e2e.sh` and `scripts/selftest.sh` set it so screenshots never catch a fade.

## Follow-ups

- Read the Linux (GNOME `enable-animations`) and macOS (Reduce motion) settings; both keep fades on for now.
