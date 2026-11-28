# Status

Back to the [README](../README.md). This is the status list the README carried before it was shortened; the current
state of every item is in [TRACKER.md](TRACKER.md), which wins where the two differ.

Working (verified by running it under Xvfb/lavapipe):

- SSH tabs (see [usage.md](usage.md#ssh)), including jump hosts, proxies and ssh_config via the core library
- local terminal tabs, new/close/switch by keyboard and click, OSC titles on tabs
- 16/256/truecolor, bold, italic, underline, strikethrough, dim, inverse, wide (CJK) cells
- block cursor with focus state (hollow when unfocused), selection with mouse
- keyboard input incl. arrows, Home/End, PageUp/Down, F-keys, Ctrl/Alt combos, application cursor mode, keypad operators in application keypad mode, IME / dead-key composition (preedit drawn at the cursor; only unit-tested, not tried with a real IME)
- mouse reporting for full-screen programs (modes 1000, 1002, 1003 with default, UTF-8 and SGR encodings), Shift bypasses it for local selection; the wheel sends arrow keys only on the alternate screen without a mouse mode
- combining marks, variation selectors and ZWJ sequences are drawn
- clipboard copy and bracketed paste
- scrollback with wheel and Shift+PageUp/PageDown, resize recomputes cols/rows for Term and PTY
- idle terminals do not repaint

Partial / missing:
- built but not yet verified on screen (rc.1 #1, #3, #4, `feat/context-menu-files-button`): the right-click menu in the terminal (copy, paste, select all, copy as one line, open link, search the web, pane actions; with mouse reporting on, a plain right click goes to the program and Shift+right-click opens the menu; setting `ui.right_click`, "Right-click": menu or copy / paste), the Files button on SSH panes with Ctrl+Shift+Y, and the quieter border of the active pane while the keyboard is elsewhere

- no urxvt (1015) mouse encoding (alacritty_terminal does not expose it), no focus reporting, no OSC 52 clipboard, no bell
- keypad digits and the keypad Enter cannot be told from the main keys through gpui's key events, so application keypad mode covers only the keypad operators
- cursor blink is a setting (off by default); it only runs while the terminal is focused, the window is active and the cursor visible
- bookmark drag and drop in the sidebar is written but was not verified headlessly (XTest cannot start a gpui drag here); Move up / Move down / Move to group are the tested path
- the native file picker behind the "Browse..." buttons (theme import, bookmark editor key file) was not opened headlessly and is unverified; typing the path is the tested route
- the OS keychain backend (secret storage, "Reveal" confirmation) was only unit tested: the sandbox has no keychain, so every end-to-end script runs with the encrypted vault
- only English is available as a language; only SSH and local sessions open (other bookmark types are listed read-only)
- the SSH agent forwarding, compression and explicit cipher lists of a bookmark are stored but not applied by the SSH core yet (the tab says so)
- double, dotted and dashed underlines are drawn as a single underline
- no font size change, no preferences, no theme file loading yet (the `Theme` struct is the single place to add it)
- SSH: SFTP engine and transfer queue in the core, with the Files pane on top of them (see [sftp-files.md](features/sftp-files.md); version 1: one remote listing, no local-side browser); no agent forwarding, bookmarks or saved passwords in the bare `--ssh` mode; no GUI for port forwards (the core API has them)
- telnet and serial: no connect-timeout or keepalive setting in the editor (the engine has them), no zmodem; serial never ran on real hardware
- macOS and Windows are untested; Windows has a ConPTY backend, shell discovery, an embedded manifest and Windows paths that compile but never ran ([windows-arm64.md](windows-arm64.md))
