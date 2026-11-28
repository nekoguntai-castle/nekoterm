# Using NekoTerm

Back to the [README](../README.md). Links and command-line forms are in
[features/links-and-command-line.md](features/links-and-command-line.md); the other features have a page each under
[features/](features/).

## Keyboard shortcuts

| key | action |
| --- | --- |
| Ctrl+Shift+T / Ctrl+Shift+W | new local tab / close tab |
| Ctrl+Shift+N (also the `>_` button at the top of the sidebar, and the palette) | quick connect: SSH, Telnet or Serial; see "Quick connect" below |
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

## Quick connect

You do not need a bookmark to connect. Ctrl+Shift+N, the `>_` button at the top of the sidebar (next to `+`), the "Quick connect"
button of the empty sidebar and the palette entry "Quick connect (SSH, telnet, serial)" open the quick-connect bar under the tab
strip. The first row takes an address; the second row has the fields:

* **Protocol**: SSH, Telnet or Serial. The host field's hint changes with it.
* **Host** (alias, host name or address; for Serial the port such as `COM3` or `/dev/ttyUSB0`), **Port** (empty means the default:
  22 for SSH, 23 for Telnet), **User** (SSH), **Baud** (Serial, empty means 9600).
* **Private (save nothing)**, see below.

A whole address can be typed in the first field instead: `user@host:port`, an `~/.ssh/config` alias, `telnet://host[:port]` or
`serial:<port>[?baud=N]`. A `telnet://` or `serial:` address moves the protocol and fills the other fields; what the address
names wins over the separate fields. Enter (or the Connect button) connects, Esc closes the bar; Up and Down pick from the
suggestions (your earlier quick connects). "Save as bookmark" opens the bookmark editor filled in from the fields, for any
protocol. A password is never part of an address: `user:password@host` is refused.

**Private.** A private connection writes nothing to the profile: no history entry, no bookmark, no offer to save a password,
and it is not listed under Recent connections. The connection itself works as usual, and the tab carries a small "Private"
marker. Host keys are still checked against `known_hosts`; a host that is listed there is verified as usual. A new or changed
key is asked about as usual, but when you accept it, it is trusted for that tab only: it is kept in memory and never written to
`known_hosts` (a reconnect of the same tab does not ask again). Session logging does not start by itself in a private tab (start
it from the palette if you want a log). Closing the tab forgets everything.

**Recent connections.** Under the bookmarks, the sidebar lists what you connected to with quick connect without Private
(history must be on in Settings, History): the protocol, the address, and when. Click an entry to connect again; "Save" opens the
bookmark editor filled in from it; "x" removes it; "Clear" in the section header removes all of them (Settings, History has the
same buttons, and the limits: how many connections and how many quick-connect entries are kept). Nothing becomes a bookmark
automatically. Bookmarks you used lately are in the separate "Recent" group at the top of the bookmark list.

## SSH

```
nekoterm ssh [-p port] [-l user] [-i identity-file] [user@]host[:port]
nekoterm ssh <alias-from-~/.ssh/config>
```

opens an SSH tab (the quick-connect bar, Ctrl+Shift+N, takes the same; see "Quick connect" above). `~/.ssh/config` is honoured (HostName, User, Port, IdentityFile, IdentitiesOnly, ProxyJump, ProxyCommand,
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

## Profiles

A profile is a named set of terminal settings: theme, font family and size, cursor style and blinking, scrollback lines, copy on select. A profile sets only the values you give it; every other value follows Settings. A bookmark's own theme, font family and font size (in its editor, under "Appearance for this bookmark") still win over the profile.

- **Make and manage them**: Settings, Profiles (or the command palette, "Open profiles"). New, Rename, Duplicate, Move up / Move down and Delete work on the selected profile. Names are unique without regard to case, at most 100 characters. Delete asks first and says how many bookmarks use the profile; those bookmarks then use the default profile.
- **Edit values**: select a profile and change a row. A row the profile does not set shows "Inherited from Settings: <value>". Changing it makes the profile set it; "Use global value" removes the profile's own value again.
- **Default profile**: used by local tabs and by bookmarks that name no profile. "No default profile" means the Settings values. The choice is kept on this computer only and is not exported.
- **Use one in a bookmark**: the editor's "Profile" choice (Default profile, or a profile by name). A bookmark that names a profile that no longer exists shows "Profile not found (uses the default)".
- **Live**: open tabs follow a profile change as soon as it is made (values edited, profile created, deleted or imported, default changed). A rename or a reorder changes nothing in a tab. A tab opened from a bookmark keeps the profile the bookmark named when it opened; deleting that profile makes the tab fall back to what its bookmark names now (the default profile when it names none), while tabs on other profiles are unaffected. Changing a bookmark's profile applies to the next tab.
- Search in Settings finds the Profiles page and its rows ("profile", "default profile", "inherited").
