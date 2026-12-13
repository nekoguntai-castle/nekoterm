# fix/titlebar-controls-doubled

State: done (in review)

On Windows, with a see-through tab bar, a second set of Minimize / Maximize / Close glyphs showed
at the top right, the left one over the Settings gear. Windows still draws its own caption buttons
(46 px each, flush right) behind the window, and they showed through. On Windows the caption
buttons are now 46 px wide on a solid ground, so they cover the native ones; Linux and macOS are
unchanged. Test in `ui/titlebar.rs`.
