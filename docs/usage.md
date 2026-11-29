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
| Ctrl+Alt+1 to Ctrl+Alt+8, Ctrl+Alt+9 | switch to the tab with that number (shown at the start of the tab; setting "Show tab numbers"); 9 is always the last tab. Rebindable in Settings, Keybindings |
| Ctrl+Alt+PageUp / Ctrl+Alt+PageDown | move the tab left / right (also in the tab's right-click menu and the palette); drag a tab along the strip to move it, Esc cancels the drag |
| Ctrl+Shift+C / Ctrl+Shift+V (also Shift+Insert) | copy selection / paste (bracketed when the app asked for it) |
| Shift+PageUp / Shift+PageDown, mouse wheel | scroll back 10,000 lines |
| mouse drag, double click, triple click | select text, word, line |
| Ctrl+Shift+Y | open the Files pane (SFTP) for the active SSH pane's host (the same as the **Files** button on the pane's top right corner) |
| right click | in the terminal: the menu (see below); with a full-screen program that uses the mouse the click goes to the program, hold Shift to get the menu |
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
* **Host** (alias, host name or address; for Serial the port such as `COM3` or `/dev/ttyUSB0`), **Port**, **User** (SSH),
  **Baud** (Serial). An empty Port means the default: 22 for SSH (or the `Port` of the `~/.ssh/config` entry when the host is an
  alias), 23 for Telnet. An empty Baud means 9600. Changing the protocol clears a Port that still holds the old protocol's
  default; a Port you typed stays. Tab and Shift+Tab move between the bar's controls and stay inside it.
* **Private (save nothing)**, see below.

A whole address can be typed in the first field instead: `user@host:port`, an `~/.ssh/config` alias, `telnet://host[:port]` or
`serial:<port>[?baud=N]`. A `telnet://` or `serial:` address moves the protocol and fills the other fields; what the address
names wins over the separate fields. Enter (or the Connect button) connects, Esc closes the bar; Up and Down pick from the
suggestions (your earlier quick connects, only while history is on). "Save as bookmark" opens the bookmark editor filled in from
the fields, for any protocol. A password is never part of an address: `user:password@host` is refused, and so is a password
typed into the User field (the field is cleared).

**Private.** A private connection writes nothing to the profile: no history entry, no bookmark, no offer to save a password,
and it is not listed under Recent connections. The connection itself works as usual. A private tab looks private: a purple
tint, a small mask icon and a "Private" marker, also when it is not the active tab or when only one pane of the tab is private.
Session logging does not start by itself in a private tab (start it from the palette if you want a log). Closing the tab forgets
everything.

Host keys in a private tab: `known_hosts` is read and checked exactly as always, and a private tab never changes it. A key that
matches the file passes without a question; a revoked key is refused; `StrictHostKeyChecking yes` still refuses an unknown key.
A new or changed key is asked about as usual, with the note "Trusted for this tab only. Nothing is written to known_hosts", and
when you accept it, it is kept in memory for that tab together with what the file said at that moment (new, or changed from
these recorded keys). A reconnect of the tab, or its Files pane, does not ask again while the file still says the same; if the
file later holds a different key for that host, you are asked again. A key you refuse is not remembered.

**Recent connections.** Under the bookmarks, the sidebar lists what you connected to with quick connect without Private
(history must be on in Settings, History): the protocol, the address, and when. Click an entry to connect again; "Save" opens the
bookmark editor filled in from it; "x" removes it; "Clear" in the section header removes all of them. Settings, History has
"Clear quick-connect history" (the same effect) and the limits for how many entries are kept; the list follows those settings at
once, and the ages ("5 min ago") are refreshed every minute. Nothing becomes a bookmark automatically. Bookmarks you used
lately are in the separate "Recent" group at the top of the bookmark list.

## Right-click menu and the Files button

Right click in a terminal opens a menu (arrow keys, Enter and Esc work; it closes when the window loses focus):

* **With a selection**: Copy, Paste, Select all, Copy as one line (line breaks become single spaces), Open link (only when the selection is a web link) and Search the web for the selection.
* **Without a selection**: Paste, Select all, Split right, Split down and, on an SSH pane, Open files for this host. A web link under the cursor adds Open link on top.
* Open link and Search the web always ask first (the question answers only after a second without key presses, so the Enter that chose the entry cannot accept it) and show the whole address; Open link also shows the host on its own line (an internationalised name in its `xn--` form). Only `http` and `https` links open, exactly as parsed; a link with a user name or password (`https://a@b/`) is not offered. A search goes to duckduckgo.com in your browser and the dialog shows the text sent. Do not search for passwords.
* Paste follows the same rules as Ctrl+Shift+V (bracketed paste when the program asked for it, and the question before a multi-line paste into several panes).
* When a full-screen program has turned the mouse on (vim, htop, tmux with mouse), a plain right click goes to the program; Shift+right-click opens the menu, as Shift+drag selects.
* Settings, Terminal, **Right-click**: *Menu* (default): right click opens the menu above. *Copy / paste* (like Windows Terminal and the console's QuickEdit mode): with a selection, right click copies it and clears the selection; with none, it pastes. Either way, a full-screen program that uses the mouse gets the plain right click, and Shift+right-click is for NekoTerm.

Running SSH shell panes have a small **Files** button at the top right (hidden while a full-screen program in the pane uses the mouse, so it never covers cells that program is using; the key and the menu entry still work). It opens the Files pane for that host (the action `open_files`, Ctrl+Shift+Y by default, also in the command palette and in a bookmark's menu in the sidebar). Notices that used to sit at the top right appear just below it. Telnet, serial and local panes have no button.

The pane that is active in a tab with several panes has a border; it is drawn in the accent colour only while the keyboard is in the panes, and in a quieter colour while the sidebar, a dialog, the palette or the quick-connect bar has the keyboard.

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

## Report a problem

Command palette, "Report a problem" (or Settings, General, "Report a problem", "Show report") opens a dialog with a report you can paste into an issue, and a **Copy to clipboard** button. It shows exactly the text that will be copied. Three check boxes, System, Settings and Log (all on at first), choose which parts are included; the text changes as you tick them, long lines wrap so every character that is copied is on screen. NekoTerm never sends it anywhere. If the saved bookmarks cannot be read, their names cannot be removed from the log, so the log is left out and a warning is shown.

The report holds: the NekoTerm version, the commit when the build recorded one, release candidate or final, the CPU architecture, installed or portable (Windows), the operating system and build, the graphics adapter when the window system reports it, a short list of settings that matter for bugs (window backdrop, right-click mode, update channel, font and cursor basics; never paths, shells, key bindings or anything about passwords), and the last 200 lines of NekoTerm's own diagnostic messages (the `nekoterm: ...` lines it prints to stderr; they are kept in memory only, since the program started).

It never holds terminal contents, session logs or anything from the secrets vault. Before the text is shown, these are removed or replaced: host names and IP addresses (IPv4 and IPv6, also inside URLs and `user@host:port`), user names, bookmark titles (also of connections opened since NekoTerm started, even if the bookmark was renamed or never saved), any dotted name that looks like a host (not file names such as `main.rs`), paths under your profile (`C:\Users\<name>` becomes `%USERPROFILE%`, `/home/<name>` becomes `~`), server and share names of `\server\share` paths, the folders of every other full path (`D:\clients\x\app.db` becomes `<path>\app.db`), URL paths and queries, and anything that looks like a secret (the value after `password`, `token`, `secret` and similar words, `Bearer` credentials, long base64 or hex strings, private key lines). An SSH host key fingerprint in the `SHA256:` form is kept: it is a public hash a bug report may need. The removal is automatic and cannot know every private word, so read the text before you share it.

## Profiles

A profile is a named set of terminal settings: theme, font family and size, cursor style and blinking, scrollback lines, copy on select. A profile sets only the values you give it; every other value follows Settings. A bookmark's own theme, font family and font size (in its editor, under "Appearance for this bookmark") still win over the profile.

- **Make and manage them**: Settings, Profiles (or the command palette, "Open profiles"). New, Rename, Duplicate, Move up / Move down and Delete work on the selected profile. Names are unique without regard to case, at most 100 characters. Delete asks first and says how many bookmarks use the profile; those bookmarks then use the default profile.
- **Edit values**: select a profile and change a row. A row the profile does not set shows "Inherited from Settings: <value>". Changing it makes the profile set it; "Use global value" removes the profile's own value again.
- **Default profile**: used by local tabs and by bookmarks that name no profile. "No default profile" means the Settings values. The choice is kept on this computer only and is not exported.
- **Use one in a bookmark**: the editor's "Profile" choice (Default profile, or a profile by name). A bookmark that names a profile that no longer exists shows "Profile not found (uses the default)".
- **Live**: open tabs follow a profile change as soon as it is made (values edited, profile created, deleted or imported, default changed). A rename or a reorder changes nothing in a tab. A tab opened from a bookmark keeps the profile the bookmark named when it opened; deleting that profile makes the tab fall back to what its bookmark names now (the default profile when it names none), while tabs on other profiles are unaffected. Changing a bookmark's profile applies to the next tab.
- Search in Settings finds the Profiles page and its rows ("profile", "default profile", "inherited").
