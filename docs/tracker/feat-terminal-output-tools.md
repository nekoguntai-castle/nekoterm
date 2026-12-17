# Clear scrollback and save output as text

- Session: Windows
- Branch: `feat/terminal-output-tools`
- State: in review
- Started: 2026-12-17
- Replaces: new
- Follows: none
- PR: <number, once opened>

Critique 0.2.1 #17 (functionality F10). Two new actions with a way in from the terminal right-click menu (after the prompt entries), the command palette and Settings, Keybindings; no default key (Windows Terminal binds none for clear, and the free Ctrl+Shift chords are scarce).

- `nekoterm-term-core/src/output.rs`: `plain_text(term)` (history and screen as plain text: wrapped rows joined by the emulator's own wrap flags, trailing blanks trimmed, wide characters once, trailing empty lines dropped) and `clear_scrollback(term)` (same path as the program's `CSI 3 J`, plus the selection dropped; refuses while the alternate screen shows; returns `Cleared`).
- Marks and inline graphics: lines are numbered `scrolled_lines + line`, which dropping history does not change, so `Shared::clear_scrollback` runs `sync_stores` (oldest kept line is now the first screen row) under the terminal lock. The view clears the find matches and the sticky-prompt cache. The brief named `mark_cache.rs`: that file is the tab-strip mark (environment colour) cache, not scrollback state, and needs no change.
- tmux mirrored panes: clears NekoTerm's copy, toast says tmux keeps its own. RDP/VNC: no terminal, no entry in the menu; the palette entries say "no terminal text" there.
- `output_file.rs`: suggested file name (tab title sanitized for Windows, reserved device names, length) and the toast lines.
- Docs: `docs/usage.md` (right-click menu section), including that saved text is what is on screen, echoed secrets included.

Tests: output.rs (13: text, wrap, wide chars, clear, selection, alt screen, same as `CSI 3 J`), shell_state.rs (marks after clear, running command), find.rs (matches after clear), term_menu rows, output_file names. Not covered: the save dialog and the toasts themselves (need a screen), a gpui view test of `TerminalView::clear_scrollback` (gpui tests do not build on Windows).

## Follow-ups

- Critique #8 will restructure the menus; these two rows move with it.
- A "save selection as text" and a size warning for very large buffers.