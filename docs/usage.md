# Using NekoTerm

Back to the [README](../README.md). Links and command-line forms are in
[features/links-and-command-line.md](features/links-and-command-line.md); the other features have a page each under
[features/](features/).

## Keyboard shortcuts

| key | action |
| --- | --- |
| Ctrl+Shift+T / Ctrl+Shift+W | new local tab / close tab |
| Ctrl+Shift+N | quick connect: SSH (`[user@]host[:port]` or config alias), `telnet://host[:port]`, `serial:<port>[?baud=9600]` |
| Ctrl+Tab / Ctrl+Shift+Tab | next / previous tab |
| Ctrl+Shift+C / Ctrl+Shift+V (also Shift+Insert) | copy selection / paste (bracketed when the app asked for it) |
| Shift+PageUp / Shift+PageDown, mouse wheel | scroll back 10,000 lines |
| mouse drag, double click, triple click | select text, word, line |
| Ctrl+Shift+B | toggle the sidebar (width is draggable and remembered) |
| Ctrl+Shift+E / Ctrl+Shift+F | focus the bookmark list / the search box |
| Ctrl+Shift+O | new bookmark |
| Ctrl+, | settings (fonts, theme, cursor, scrollback, keybindings, secrets) |
| Ctrl+Shift+P | command palette: every action with its shortcut |
| Ctrl+= / Ctrl+- / Ctrl+0 | font size larger / smaller / default |
| Ctrl+Shift+Q (Cmd+Q on macOS) | quit; asks first while sessions are running ("confirm on close"). Plain Ctrl+Q is left to the shell (XON, quoted insert); the shortcut can be rebound or unbound in Settings |

All shortcuts can be rebound in Settings, Keybindings (conflicts are detected; overrides are stored in the
`keybindings` setting).

## SSH

```
nekoterm ssh [-p port] [-l user] [-i identity-file] [user@]host[:port]
nekoterm ssh <alias-from-~/.ssh/config>
```

opens an SSH tab (Ctrl+Shift+N opens a quick-connect bar in the window that takes the same `[user@]host[:port]` or alias; Enter
connects, Esc cancels). `~/.ssh/config` is honoured (HostName, User, Port, IdentityFile, IdentitiesOnly, ProxyJump, ProxyCommand,
ServerAliveInterval, Include, Match, ... see the [core README](../crates/nekoterm-core/README.md) for the exact list). Auth is tried in OpenSSH's order: ssh-agent,
key files, keyboard-interactive, password. Everything the server asks appears inside the tab: unknown / changed host key
confirmation (type `yes`), password and passphrase (masked), keyboard-interactive prompts. Text the *server* writes (keyboard-interactive prompts, banners) is shown as the server's, in a separate yellow style that names the host
and hop, with control and bidi characters stripped; NekoTerm's own dialogs (password, passphrase, host keys) are blue, say which hop is
asking, and never reuse server text as a title. Nothing secret is logged or stored; new
host keys go to `~/.ssh/known_hosts` (override with `NEKOTERM_KNOWN_HOSTS`; `NEKOTERM_SSH_CONFIG` overrides the config path).

While connecting the tab shows progress, and a failure shows the reason ("Connection failed: ...") with Enter to retry. When the
session ends the tab behaves as follows: exit status 0 closes the tab; a non-zero exit, a signal death or a lost connection keeps the
tab with its scrollback and a status line ("Disconnected: connection lost ... Press Enter to reconnect"). Reconnecting starts a fresh
terminal in the same tab (the previous scrollback is dropped at that point). The PTY request carries the window size the tab will
have (estimated from the window and font before the first paint; a window-change is sent if the real grid differs).

## Local shell and font

The local shell is `$SHELL` (fallback `/bin/bash`; on Windows PowerShell 7, else Windows PowerShell, else cmd) with `TERM=xterm-256color`, `TERM_PROGRAM=NekoTerm`; the variables
of the terminal NekoTerm was started from (tmux, kitty, VTE, ...) are not passed on. A local tab closes by itself when the shell
exits with status 0 or when you close it; any other end (non-zero status, killed by a signal, a shell that fails to start) keeps
the tab with its output and a line such as `[process exited with status 127]` or `[killed by signal TERM]`; Enter starts the
shell again in that tab, Ctrl+Shift+W closes it. The font is the first installed of JetBrains Mono, DejaVu Sans Mono, Menlo,
Consolas, Liberation Mono, Noto Sans Mono, Cascadia Mono, Courier New; CJK glyphs fall back to whatever CJK font is installed. Colours live in `crates/nekoterm/src/theme.rs`.
