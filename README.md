<p align="center"><img src="docs/img/nekoterm-logo.svg" alt="NekoTerm logo" width="128"></p>

# NekoTerm

NekoTerm is a from-scratch, performance-first, fully native terminal and SSH
client. No webview, no Electron: the UI is [gpui](https://crates.io/crates/gpui)
(GPU rendered), terminal emulation is
[alacritty_terminal](https://crates.io/crates/alacritty_terminal), and the PTY
layer is a small Rust library shared by every front end.

## Workspace

| crate | what it is |
| --- | --- |
| `crates/nekoterm` | the GUI app (binary `nekoterm`): window, tabs, sidebar with bookmarks, settings, themes, saved passwords, terminal view |
| `crates/nekoterm-store` | SQLite persistence: bookmarks and groups, settings, secrets (OS keychain or encrypted vault), themes, history, import/export (see its README) |
| `crates/nekoterm-core` | UI-agnostic library: local PTY sessions, SSH client sessions (`ssh` feature, built on russh), telnet, serial and log engines (see its README) |
| `third_party/xattr` | patched copy of `xattr` 0.2.3 (see "Build" below) |
| `third_party/alacritty_terminal` | `alacritty_terminal` 0.26.0 plus two counters on the grid (lines scrolled into history, resets) that command marks need (`NEKOTERM.md` there) |
| `third_party/russh` | `russh` 0.65.4 plus a small patch for per-channel flow control (`NEKOTERM.md` and `NEKOTERM.patch` there) |

## Build

Rust 1.89 or newer (developed on 1.98; `File::try_lock` and `as_chunks` need it).

### Linux

Install a C toolchain and the X11/Wayland, xkbcommon and font development
packages gpui links against. On Debian/Ubuntu:

```
sudo apt install build-essential pkg-config libxcb1-dev libxkbcommon-dev libxkbcommon-x11-dev \
    libwayland-dev libfontconfig-dev libvulkan1 mesa-vulkan-drivers
```

(`libxcb1-dev libxkbcommon-dev libxkbcommon-x11-dev` are the ones that were
missing in our environment and break the link step; the others are the usual
gpui requirements. A Vulkan driver is required at run time.)

### Windows

Windows on ARM64 (`aarch64-pc-windows-msvc`) is the first non-Linux platform to ship. The code cross-compiles from Linux for
it and for x86_64 (`scripts/ci/cross-windows.sh`), but it has not been run on Windows yet: see `docs/windows-arm64.md` for the
state, the build prerequisites and what to verify first. macOS is untested.

### The xattr patch

`xattr` 0.2.3 (a gpui dependency) does not compile against current `libc` on
Linux because it references `libc::ENOATTR`. The workspace `Cargo.toml` patches
it with `third_party/xattr`, which maps that constant to `ENODATA`. Remove the
patch once upstream fixes it.

```
cargo build --release --workspace
```

## Run

```
cargo run --release -p nekoterm
```

Shortcuts:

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

### SSH

```
nekoterm ssh [-p port] [-l user] [-i identity-file] [user@]host[:port]
nekoterm ssh <alias-from-~/.ssh/config>
```

opens an SSH tab (Ctrl+Shift+N opens a quick-connect bar in the window that takes the same `[user@]host[:port]` or alias; Enter
connects, Esc cancels). `~/.ssh/config` is honoured (HostName, User, Port, IdentityFile, IdentitiesOnly, ProxyJump, ProxyCommand,
ServerAliveInterval, Include, Match, ... see the core README for the exact list). Auth is tried in OpenSSH's order: ssh-agent,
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

The local shell is `$SHELL` (fallback `/bin/bash`; on Windows PowerShell 7, else Windows PowerShell, else cmd) with `TERM=xterm-256color`, `TERM_PROGRAM=NekoTerm`; the variables
of the terminal NekoTerm was started from (tmux, kitty, VTE, ...) are not passed on. A local tab closes by itself when the shell
exits with status 0 or when you close it; any other end (non-zero status, killed by a signal, a shell that fails to start) keeps
the tab with its output and a line such as `[process exited with status 127]` or `[killed by signal TERM]`; Enter starts the
shell again in that tab, Ctrl+Shift+W closes it. The font is the first installed of JetBrains Mono, DejaVu Sans Mono, Menlo,
Consolas, Liberation Mono, Noto Sans Mono, Cascadia Mono, Courier New; CJK glyphs fall back to whatever CJK font is installed. Colours live in `crates/nekoterm/src/theme.rs`.

### Links and the command line

```
nekoterm [URL]                          # ssh://[user@]host[:port]   telnet://host[:port]
nekoterm --bookmark <name-or-id>        # a saved bookmark: its exact title (ignoring case) or its id
nekoterm --connect <user@host[:port]>   # SSH
nekoterm --help | --version             # print and exit; no window
nekoterm -- <URL>                       # `--` ends the options
```

The older forms (`nekoterm ssh ...`, `telnet`, `serial`, `--selftest`) are unchanged. There is no `--profile` (a profile is
the `NEKOTERM_DATA_DIR` folder, so another profile is simply another process with its own window) and no `--new-window` (there
is one window).

* **A link is outside input and asks first.** `ssh://` and `telnet://` links never connect by themselves. The window shows
  "Open a connection to user@host:port? This link came from outside NekoTerm." with the exact destination in ASCII (the port is
  always shown, the host is lower-cased, an IPv6 address is in brackets). **What the question shows is the value that is
  dialled:** the link is resolved once through ssh_config (the port you did not give comes from its `Port`, a port you did give,
  even 22, wins) and the question names the result; when that differs from the name in the link, a line of its own says so.
  The default button is **Cancel**: Return alone does not connect, keys typed in the first half second are ignored, and Tab is
  held for a moment. Because a link arrives from outside, **Connect** and "Use bookmark" also answer only after one second with
  no key press (every key restarts the wait, so typing that was already under way cannot reach them; after a pause, Tab then
  Return works; Cancel and Escape always work at once). **Connect** goes through the ordinary SSH or telnet connect path
  (ssh_config, host-key question, password prompt). An `ssh://` link only ever opens SSH, whatever the host is called. When a saved bookmark has
  exactly that host, port and user, a second button "Use bookmark ..." opens that bookmark through the ordinary bookmark path
  (vault unlock, saved-password binding, changed-bookmark checks). If your ssh_config maps the name to another host, the question says so.
* **`--bookmark` and `--connect` typed in a terminal are your own act** and get no extra question, but every ordinary prompt
  still applies (unlock, host key, password, the changed-bookmark and first-use questions). Only URL forms get the confirmation.
  A request handed over by a second launch is read the same way: it cannot tell who typed it, so a URL always asks, while
  `--bookmark` and `--connect` do not (any program of the same user can already reach the same data folder).
* **What a link may contain.** `ssh://[user@]host[:port]`, `telnet://host[:port]` (telnet has no user: the login is typed in
  the session or comes from a bookmark), one optional trailing `/`. Percent escapes are decoded and the result is checked like
  raw text. Refused with a one-line message and exit status 2 (the text itself is never printed or logged): a password
  (`ssh://user:password@host`: "passwords in links are not accepted"), any path, query or fragment (`ssh://host/;rm -rf` is an
  error, not ignored), control characters, spaces, a host or user starting with `-`, a port outside 1 to 65535, more than
  512 bytes, an invalid IPv6 literal, a **numeric host that is not a plain dotted quad** (`127.1`, `0x7f.1`, `2130706433`,
  `010.0.0.1`: resolvers read these differently from what you would; write `127.0.0.1`), and **internationalised host names** (write the name in its ASCII `xn--` form: what you
  read in the question is exactly what is dialled, so a look-alike name cannot hide). Nothing on the command line can carry
  a password, a key passphrase, a command to run on the remote host or a ProxyCommand: there is no option for them, and
  unknown options are an error (exit status 2; an option that is not a plain `--name` is not echoed, in case it held a secret).
* **Several requests.** A request that arrives while a dialog is open is asked about on top of it (same Cancel default and
  typing grace); while the vault is locked a link still asks, and choosing a bookmark then asks for the unlock as usual;
  before the window exists (start-up) requests wait until the store has opened. They are handled in order, one question at a
  time, at most 8 waiting; a request over that bound, or over its length limit, is dropped with a toast. A start with a
  request opens it instead of the default local shell. If the running NekoTerm is an older version that cannot take links, a
  second launch says so and exits with a failure at once (restart the running one); a plain second launch still reaches it.
  A hand-over that is
  malformed or over its limits is dropped with one log line (its size, never its bytes) and nothing reaches the window.
* **Registering NekoTerm as the handler.** On Linux `assets/nekoterm-url-handler.desktop` carries
  `MimeType=x-scheme-handler/ssh;x-scheme-handler/telnet;`. Nothing registers itself. For your user: install it as
  `~/.local/share/applications/nekoterm-url-handler.desktop` (with `Exec=` pointing at the binary), refresh that folder's
  desktop database, then `xdg-mime default nekoterm-url-handler.desktop x-scheme-handler/ssh x-scheme-handler/telnet`, and
  check with `xdg-mime query default x-scheme-handler/ssh`. Windows and macOS: `docs/deep-links.md` (not implemented;
  packaging work).
* Not in this version: `sftp://`, `rdp://`, `vnc://`, opening a local shell in a directory from the command line, running a command.
### X11 forwarding

A bookmark's SSH section has "X11 forwarding": Off (default), Restricted (`ssh -X`) or Trusted (`ssh -Y`), each with a sentence on what it
lets the host do. The bookmark's setting is the only thing that decides: **Off means off, whatever the user's ssh_config says** (`Host * / ForwardX11 yes`
is common and is ignored for a bookmark; it is only meant to be copied into a bookmark when a host is imported from ssh_config, and
there is no such import yet). Quick connect never forwards. While a session forwards, its pane shows a chip ("X11 restricted",
"X11 trusted · 2 windows" in the attention colour, "X11 off: no display", "X11 stopped"); click it for where the setting came from,
the local display, the open and total windows, one line for refused windows (a count and the last reason; updates reach the pane at
most four times a second) and "Stop forwarding for this session". **When the session ends (any status) forwarding stops and its
open X11 windows' connections are closed**: nothing keeps a window open that the user can no longer see or stop. **On Windows
forwarding is off** ("X11 forwarding is not available on Windows yet"; the editor shows the control disabled) until the Windows session
has checked for an X server and run it. Without a local display (`DISPLAY` unset)
nothing is forwarded, the session connects and the chip says why. **Trusted** asks before its first use for each host key (a danger dialog that starts on
Cancel: cancel the connection / use restricted this time / allow trusted for this host); an allowed host key is remembered on this machine
and listed in Settings, Secrets ("Trusted X11 hosts"), where it can be revoked; another host key asks again. Order when several things wait: unlock,
then the "bookmark changed" question (both before any connection exists), then the connection's own host key question, then the trusted question
(oldest first, one dialog at a time, never over another open dialog; a pane whose question waits says "Waiting: answer the open
dialog first"). Remembered hosts are keyed records (an HMAC under the per-profile key also used for keyboard-shortcut approvals: a record
added to the database by hand is not honoured) and are never exported. Revoking in Settings takes effect for the next connection at once;
connections that are open keep their mode until reconnected. `scripts/e2e-x11.sh` drives all of it and checks the consent logic by the
app's log lines and the stored record count, not by screenshots alone.

### Updates

NekoTerm looks for a newer release, tells you, and installs it only when you click. Releases are published at
`https://github.com/nekoguntai-castle/nekoterm`, and every release file is signed with the project's minisign key, which is built
into the app. The full rules (what is checked, the accepted hosts, the exact signature format, what is and is not protected) are in the
"Updates" section of `crates/nekoterm-core/README.md`; the short version:

- **Nothing is installed or run that the built-in key did not sign for exactly this file name and exactly this version.** The signature
  must carry the trusted comment `file:<asset name> version:<X.Y.Z>`; an old genuine installer served as a new version, or another
  architecture's file, is refused.
- **Nothing is downloaded until you click Install**, and the check sends only `User-Agent: NekoTerm/<version>`: no id, no data
  directory, no host name.
- The check runs a short time after start and then about once every 24 hours (the time of the last completed check is kept in the
  settings table, so a restart does not check again within a day). A failed automatic check is silent (it is written to the log and
  tried again in an hour). It never runs in a temporary profile, nor when `NEKOTERM_DATA_DIR` is set (the test and end-to-end hook).
- **Settings, General, "Check for updates automatically"** (on by default) turns the automatic check off completely: no request is
  made. The palette action **Check for updates** always works and always says what it found (up to date, a new version, or why the
  check failed).
- A thin notice under the tab bar says "NekoTerm X.Y.Z is available" with **Details**; its close button means Later. Details opens a
  dialog with the version, the release notes as plain text (control, bidi and invisible characters are written out, never markup, never
  a link) and the buttons Install (only where this build can install), **Later** (the default) and **Skip this version**. A skipped
  version is not announced again by the automatic check; the manual check still shows it, and a newer version is announced again.
- **Install** (an installed Windows build): shows download progress with Cancel, verifies the file, then says the installer will start
  and NekoTerm will close; NekoTerm quits through its normal quit path (so the questions about running sessions and unfinished
  transfers are asked first, and Cancel there starts nothing). The installer is started at the last moment. This part is compiled for
  Windows ARM64 and x64 but **has not been run on Windows**.
- **Linux, macOS and the portable Windows exe** have no package to install: the notice says a new version exists and gives the fixed
  releases page address (built into the app, never taken from the server), with a Copy address button. The portable exe is told from an
  installed build by the setup's `uninstall.exe` and `install-manifest.txt` next to `nekoterm.exe`; the app has no other way to know.
- Not protected against: a local attacker running as you, who can replace the verified installer file before it starts, or the app
  itself. Proxies are not supported in this version (the HTTP client reads the usual proxy variables, which is untested).

Test builds: the cargo feature `update-test-hooks` (never enabled in release builds; `nekoterm --version` and the log say so when it is
on) lets a build talk to a local server over plain http on loopback and trust one extra public key
(`NEKOTERM_UPDATE_TEST_BASE`, `NEKOTERM_UPDATE_TEST_KEY`). `scripts/e2e-update.sh` builds such a binary into its own target directory and
drives the notice, the dialog, Later, Skip, the manual check after a skip, a bad signature (plain refusal, no file left) and the
setting that turns the check off (the local server must see no request).

### Test hooks

Environment variables that exist for the end-to-end scripts (they run release builds, so they are not compiled out) and can only make
the app more cautious or point it at throwaway data: `NEKOTERM_DATA_DIR`, `NEKOTERM_SSH_CONFIG`, `NEKOTERM_KNOWN_HOSTS`, and
`NEKOTERM_TEST_NO_X11_DISPLAY=1` (the app behaves as if no local X display existed, so X11 forwarding is skipped; the scripts cannot unset
`DISPLAY` for a window that needs it).

### Telnet, serial and session logging

```
nekoterm telnet <host[:port]>
nekoterm serial <port> [baud]
```

and bookmarks of the kinds **Telnet** and **Serial** (editor: kind selector; the serial port field is a combo with the detected
ports and a Refresh button, their descriptions are cleaned of control characters). All session kinds (local shell, SSH shell, telnet,
serial) drive the terminal through one interface (`nekoterm_core::stream`: `ByteSession` in, `SessionEvent` out, see
`crates/nekoterm/src/streams/adapter.rs`); SSH set-up, prompts and the secrets rules are unchanged, only the established shell is adopted.

* **Telnet tab**: a status bar above the terminal (connecting, connected, disconnected, login automation progress) and a "Details"
  popover with the negotiated options (echo, binary, NAWS, terminal type, ...; what the server actually agreed to, not the settings).
  Echo follows RFC 854: until the server takes over echo (`WILL ECHO`), NekoTerm draws what you type (character at a time; Backspace
  erases only what you typed on that line; nothing is drawn for keys such as arrows); once the server echoes, nothing is drawn. At a
  prompt that looks like a password prompt, with the server not echoing, nothing is drawn either and a notice says the server is not
  hiding the input. Keys and paste are refused (with a notice) while the connection is still being made, never silently dropped.
  Optional automatic login: the bookmark holds the user name, the password is a saved secret bound to host, port, user name and
  protocol (a retargeted bookmark never sends it elsewhere), read with the lease rules of the vault (a lock wipes it; the login is
  then cancelled, not fed a stale password; a reconnect loads it afresh and asks for the unlock). By default the password is only sent
  after the server took over echo; since most servers announce echo for the whole session, that is a guard against a server that plainly
  does not hide input, not a proof that the password will be hidden.
* **Serial tab**: the bar shows the link, DTR and RTS toggles, BREAK, and a baud menu (all of them also as palette actions); the values
  shown are the live session's. They survive the engine's automatic replug (the tab waits for the device and attaches it again with
  the lines and baud as they were set); a reconnect the user asks for (Enter, "Reconnect this tab") starts again from the bookmark, and
  the bar then shows the bookmark's values. A device that goes away is announced in the tab's notice bar;
  with "reconnect" the tab waits for the device and attaches the same USB device again (a different one that took the name is refused).
  Local echo is drawn but never logged as output. A long port name is shortened in the middle, the full name is in a tooltip.
* **Notices and the end**: NekoTerm's own messages (a link lost, input refused, a saved password not used, a log that cannot keep up)
  are shown only in the tab's notice bar, which the remote side cannot draw into: text a server prints into the terminal, however it
  imitates a notice, is terminal text. Each tab keeps a history of its notices ("Notices" in the bar), and the palette can dismiss
  them. When a session ends the tab keeps its scrollback and says why; Enter reconnects (telnet and serial) once the banner has been
  up for a moment (a held or too early key does nothing), waits 1 s, 2 s, 5 s, 10 s after attempts that never connected, never
  restarts a live session, and says when a reconnect sends the saved password again.
* **Session logging** (Settings, Logging; per bookmark in the editor; palette commands "Start / stop logging this tab" and "Open the
  log folder"): off, text (escape sequences removed, valid UTF-8, no control characters, optional time stamps) or raw; a file name pattern
  with `{date} {time} {host} {title} {kind}`; rotation by size with a number of files kept. Files are private (0600) in a private folder
  (default: `logs` in the NekoTerm data folder). Typed input is **not** logged unless asked for, because it includes passwords typed at
  prompts that do not echo; the settings say so. When it is on, a password is kept out of the log by the terminal's own hiding (a local shell on Linux and macOS) or by the wording of the prompt (the word password, passphrase or passcode on the unfinished last line); the wording rule can miss, and it is all there is inside programs that take over the terminal (ssh to another host, tmux, screen), on telnet, serial and a local Windows shell. A tab that logs shows "REC" on its tab and in its bar. Writing never blocks the UI: a
  writer thread drops and counts when it falls behind, and the tab says so once. Log settings are machine-local: never exported or imported
  (a bookmark may switch logging on, but cannot choose where files go).
* `scripts/e2e-telnet.sh`, `scripts/e2e-serial.sh` (a pseudo-terminal pair stands in for the device) and `scripts/e2e-logging.sh` drive
  these tabs headlessly. Real serial hardware, DTR/RTS/BREAK on a wire and real USB unplugging are not verified.

### Files (SFTP browser and transfers)

A **Files pane** is a pane like any other (it splits, zooms, closes and takes focus through the same actions) that browses one folder of
a server over SFTP. Open it with the action **Open files for this host** (command palette; no default chord, bind one in Settings), which
splits the active SSH pane along its longer edge, or with **Open files** in an SSH bookmark's menu in the sidebar (next to the active SSH
pane, else in a tab of its own). From a pane that is not SSH the action says so and shows the sidebar. The pane makes **its own SSH
connection** through the ordinary connect flow (host key question, vault unlock, password and keyboard-interactive prompts all appear in
the pane or as the usual unlock dialog); it does not borrow the terminal's connection. Its title is `Files — host:/path`, it is never a
receiver of broadcast typing and never at a terminal, and a failed transfer or a prompt in a pane nobody is looking at marks its tab.

* **Listing**: one column, virtualised (`uniform_list`), streamed in batches with a visible count and a Cancel; sorted by name, size or
  time (header click, folders first); hidden files toggle; path bar (Enter goes there, Ctrl+L focuses it, `~` is the home folder) with
  clickable breadcrumbs, Up, Refresh, Home. Keys (list focused): arrows, PageUp/Down, Home/End (Shift extends), Enter opens a folder (a
  link is followed only after the server says it points at a folder), Backspace up, type a name to jump to it (a pause of one second starts
  a new prefix; the same letter again steps to the next name), F5 refresh, F2 rename, F7 new folder, Delete, Ctrl+A, Ctrl+D download,
  Ctrl+U upload, Esc cancels a listing or a delete, else clears the selection. Click, Ctrl+click and Shift+click select.
  **Bound**: a folder shows its first 100,000 entries; the pane says the rest are not listed (the engine stops at 1,000,000). A
  refresh keeps the old rows until the new listing is complete; a listing that returns after you went elsewhere is dropped (a
  generation counter); a selection follows names, so it survives a refresh and a sort, and a name that vanished leaves it.
* **Names are untrusted**: one function (`safe_name`) draws every server name (list, delete dialog, conflict dialog, rename, toasts,
  titles). Control characters are drawn as their names (ESC as `⟦ESC⟧`), bidi controls and other invisible characters as `⟦U+202E⟧`
  (the set covers the default-ignorable code points: fillers such as U+3164 and U+FFA0, Braille blank, variation selectors, tag and
  musical formatting characters, and every space other than the plain one, NBSP and U+3000 among them; a name of only spaces is
  drawn as the escapes of its spaces), bytes that are not UTF-8 as `\xNN`, and the row says "unusual name". A name of more than 255
  characters keeps its first 160 and last 80 with `…` between and its length after it, so two names that agree at the start still
  read differently. The conflict dialog gets the engine's text for the file (the engine has already removed invisible characters
  from it, so the same file can read slightly differently there) and also names the transfer it is part of, drawn from the real bytes. Selecting, downloading, deleting and renaming use the
  real bytes; renaming such a name does not start from its drawn text; Copy path copies the drawn spelling, never the real bytes, when
  they are unusual. Times are UTC.
* **Operations**: Download (folder picker, or a typed-path dialog where the platform has no picker: no D-Bus portal, a headless session;
  before anything is queued each local name is looked at without following links: a **link** at the name is refused with a message
  that names it (the files would be written wherever it points), a **folder** at the name for a folder download is asked about once,
  "A folder named X is already there. Put the files into it?" (default No), an existing file is the engine's own conflict
  question),
  Upload files / Upload folder (same), files dropped from the desktop onto the pane upload (gpui 0.2.2 delivers `ExternalPaths` on X11,
  Wayland, Windows and macOS; not exercised here, XTest cannot start an XDND drag), New folder, Rename (never replaces), Delete
  (a danger confirmation naming the folder, its path and the count, each item with what it is: file, folder, link, special file or
  unknown; at most eight are listed, then "and N more"; the delete removes an item only if it still is the kind that was shown, else
  it counts it as failed and says so; one item that cannot be read or removed is counted with its reason and the walk goes on with
  its siblings and the other selected items, the summary says "N removed, M could not be removed. First problem: ..."; only a lost
  connection or a bound ends it; the bound is 1,000,000 entries in one folder and 5,000,000 in all, the engine's own figures;
  the count is shown as it goes and Esc or Cancel stops it after the item in flight), Copy path. A result that arrives after you
  went to another folder (a delete, a new folder, a rename, a followed link) is reported in a toast and does not refresh, select or
  clear anything in the folder you are looking at. An operation on an entry that vanished reports the server's answer.
* **Transfers** use the engine's queue (two at a time per pane): a strip at the bottom lists queued, running, paused, retrying, done,
  failed and cancelled transfers with direction, name, bytes, rate, estimated time, files done, per-item Pause, Resume, Cancel, Retry
  (a failed transfer continues from its partial file; a cancelled one starts again), Clear, and Cancel all. A failure says why in plain
  words; finished items stay until cleared; skipped links, failed files and renamed files of a tree are listed under the item. Progress
  redraws at most ten times a second. A single file that was left as it was (answer, default or time running out) shows "Skipped"; a
  file kept beside another says the name it was saved as. **Conflicts**: the policy is "ask" (never replace unasked); one dialog at a
  time, never over another dialog (it waits for it), default Skip (Enter or Esc), also Keep both, Overwrite and Cancel transfer, with
  "do the same for the other conflicts of this batch": that answer is kept for **one attempt** of the transfers of the batch (as the
  engine's apply-to-all is) and is dropped when the attempt ends, the transfer is paused, resumed, cancelled or retried, or the batch
  is over; a file the engine asks about again gets a question, and a retry is a new batch.
* **What can be left behind**: every file is written under a hidden name `.NAME.<16 lower-case hex digits>[-N].nekopart` next to its
  final name (locally or on the server) and renamed into place when complete. Such a file stays: (1) while a transfer is paused or
  retrying (so it can continue); (2) after a transfer **failed** (kept for Retry); (3) after a crash of the app, or when a clean-up
  is cut short by its bound, or when the connection needed to remove a remote one is down. It is removed: on Cancel (by the engine, in a
  background task of at most 10 seconds; the row says "removing partial files" only while the queue says that clean-up runs, and is
  plain "Cancelled" otherwise), on Clear or Clear finished of a **failed** row (bounded at 12 seconds; the row says "removing partial
  files"; if some cannot be removed, for instance because the connection is down, the row stays and names what is left and where,
  and a second Clear lets it go), and on closing a pane or quitting (the question counts failed rows too and says where a file may
  stay if the wait runs out; when a pane is closed and the wait runs out a toast says so). Nothing deletes a file left by a crash:
  the engine's `find_orphans` lists them and the pane does not look for them.
* **Closing**: closing a pane, a tab or the app with unfinished transfers (or failed ones that still have partial files) asks first.
  The window's **close button** is a quit request: it asks the same question and waits for the same clean-up (the window stays until
  then); on yes every transfer is cancelled through the
  engine and the app waits at most **5 seconds** for it to remove the partial files before it exits (the engine's own clean-up has a
  10 second bound, so a very slow server can leave a hidden `.nekopart` file, which the next listing shows when hidden files are on).
  A pane closed while the app goes on is cleaned up by a detached task with a 10 second bound.
* **Connection lost**: the pane keeps its listing, selection and the transfer queue (with the ledgers of the partial files) and shows
  "Offline"; the banner offers Enter to reconnect; a transfer that was running fails as transient (one of its four automatic
  attempts) and then **waits for the connection** ("Waiting for the connection" on its row) without using more: while the pane has
  no session the queue's request for one does not fail, it waits, so a reconnect that waits for a password does not burn the retries
  before the password is typed. Once the pane is connected again the transfer continues by itself from its partial file; Cancel
  works while it waits. (A closing pane does not wait.) After the reconnect the listing is read again.
* Not in this version: a local-side browser, dragging between panes, editing remote files, a permissions editor, bookmarks of remote
  folders, sync/compare, sharing the terminal's connection, transfers shared with in-band transfer, a global transfer window.
  Partial files do not survive a restart of the app (the ledger is in memory; the key mixed into their names is random per run).
* Known gap: SFTP v3 has no way to open a directory without following a link, so a folder that is swapped for a link between the
  `lstat` that found it and the listing during a delete can be walked through (the engine's own tree walk has the same limit and
  documents it). Listed in `docs/TRACKER.md` with the other open points of the pane.
* Test hook: `NEKOTERM_FILES_RATE_LIMIT=<bytes per second>` limits every transfer the pane starts, so that a transfer lasts long enough
  to be paused, cancelled or cut off (the scripts run release builds, so it is read there too). Unset in normal use.
* `scripts/e2e-sftp-browser.sh` drives all of this headlessly against the SSH fixture (see its header).

### Application shell

* **One instance per profile.** A profile is the data folder. The first NekoTerm takes an exclusive lock on `nekoterm.lock` in it
  (released by the operating system when the process ends, so a crash leaves nothing stale) and listens for later launches; a later
  launch for the same profile does not open the database: it hands over its request (raise the window; open the `ssh` tab named on
  its command line) and exits with status 0, or, when the first instance cannot be reached for a few seconds, refuses with a message and
  exits with status 1. The channel is a Unix domain socket (mode 0600, in the data folder or, for a long path, in
  `$XDG_RUNTIME_DIR`) on Linux and macOS and a loopback TCP port with a token file on Windows (`single_instance/`; the Windows half
  compiles but has not run). Two processes on one vault would break the lock and binding rules below, hence this. Different
  `NEKOTERM_DATA_DIR`s are different profiles and run side by side.
* **Data**: bookmarks, groups, settings, themes, history and saved passwords live in one SQLite file in the platform data
  directory (`NEKOTERM_DATA_DIR` overrides it; the e2e scripts use a throwaway one). It is opened on a background thread; an
  unopenable or newer database gives an error screen with the path (retry, quit, or a temporary in-memory profile) and is never
  modified. Nothing blocks the UI thread on SQLite, Argon2 or the keychain.
* **Sidebar**: groups (expand state remembered), a Recent section, search as you type, colour tags, context menu (connect, edit,
  duplicate, move to group, move up/down, delete with confirmation, group delete-or-keep-contents), drag and drop (see Status),
  keyboard navigation, first-run empty state.
* **Bookmark editor**: SSH and local bookmarks with every field the store has (auth order, key, agent, jump chain, proxy,
  one proxy (SOCKS5, HTTP or a command), keepalive, forwards, start directory, startup input, env, per-bookmark theme/font),
  inline validation, a "test connection" button that connects without opening a tab (it uses no saved password when the form
  points somewhere other than the stored bookmark), and unsaved-changes confirmation. Bookmarks of a type this version does not
  know (for example RDP ones from another build) are kept untouched and listed read-only as "not supported by this
  version".
* **ssh_config for bookmarks.** A bookmark's host is looked up in `~/.ssh/config` (`NEKOTERM_SSH_CONFIG`) the way quick connect looks
  up a typed host, by the same function (`SshConfig::resolve`, through `connect::mapping::resolve_alias`): a bookmark whose host is
  an alias gets its `HostName`, `User`, `Port`, `IdentityFile`, `IdentityAgent`, `PreferredAuthentications`, `ProxyJump` /
  `ProxyCommand`, `ServerAlive*`, host key settings (per host, not only `Host *`), `SetEnv`, forwards, `RemoteCommand` and legacy
  algorithms. **What the bookmark sets itself wins**: a non-empty user, a port other than 22 (22 is the default and cannot be told
  from "not set"), a key file, certificate or agent socket, non-default authentication settings, a keepalive, its forwards (added to
  the config's) and its env (overriding the same names). The connection path is one unit: jump hosts and proxy are the bookmark's
  own when it sets any, otherwise ssh_config's (`ProxyJump` hosts come without saved passwords: nothing of the target's is ever
  offered to them). Inline jump hosts are used as written. The editor shows what the config contributes ("from ssh_config:
  HostName ..., User ..., Port ...") under the host, uses it as the placeholder of the user and key fields, and accepts an empty
  user name when ssh_config has an entry for the host. Saved passwords are bound to the **resolved** destination (see below), so a
  changed `HostName` in ssh_config makes a saved password unusable instead of sending it to the new host.
* **Connecting from a bookmark** builds the SSH options in `connect/mapping.rs` (a jump bookmark's own proxy
  or legacy-algorithm setting is honoured where the engine can and refused otherwise, never dropped), fills in saved passwords and passphrases through
  the prompter (you are only asked for what is missing), offers "save password?" after a login with a typed password, updates
  last-used and history, reports failed startup forwards in the tab, and resolves jump-host references at connect time.
* **Secrets**: the store resolves the backend once (OS keychain when it works, else the encrypted vault). With the vault, the
  master password is created on first need, asked once per run when a connection has a saved password, lockable, changeable, and
  locked automatically after the idle time set in Settings. Secrets are never shown unless revealed after re-entering the master
  password.
* **Themes**: built-in and user themes drive both the terminal and the window chrome (contrast-checked so light themes are
  readable); `.itermcolors` import, live preview, per-bookmark override.
* **Import / export**: JSON export (passwords only when encrypted with a passphrase; it proposes a file in your Documents folder
  (`NEKOTERM_EXPORT_DIR` overrides), asks before replacing a file and never writes over the live database), import of NekoTerm
  exports only, with Skip / Overwrite / Duplicate (copies are titled "name (copy)", "name (copy 2)", ...) and a dry-run preview;
  the passphrase field appears as soon as the chosen file is found to hold saved passwords. The
  preview's exact bytes and options are what gets applied, and a file that adds commands, startup input or moved hosts needs an
  extra confirmation.

* **Split panes, tiled** (`ui/panes.rs` the tree and the workspace, `ui/tiles.rs` geometry, `Root::layout_view` the renderer): a
  tab owns a tree of splits (n-ary, a ratio per child, no split with fewer than two children, no split directly inside a
  split of its own axis, every pane once) and names its active pane; every pane's session state is in one map keyed by pane id,
  and the tree, the map, the active pane and the zoom are only changed together by `Workspace`
  (`Workspace::check` states the rules; a debug build asserts them after every change). Actions: split right / down / along the
  longer edge (a local shell with the default profile), the same three with the pane's bookmark (through the ordinary bookmark
  flow; a bookmark that changed since the pane opened asks first, as a reconnect does), close pane, focus pane (left, right, up,
  down, next, previous), resize pane (a percentage of the split) and zoom. Default chords (none taken by the terminal-use rules in
  `actions.rs`): Ctrl+Shift+D split right, Ctrl+Shift+S split down, Ctrl+Shift+X close pane, Ctrl+Shift+Z zoom, Alt+Shift+arrows
  focus, Ctrl+Alt+Shift+arrows resize; the others are in the palette. A pane is never smaller than 200 x 100 px: a split that
  would make one is refused with a message, and a resize, a divider drag or a shrinking window keeps every pane at that minimum
  while the space allows it. When the active pane closes (or ends) the next pane in layout order takes the keyboard, else the
  previous one. Zoom shows the active pane at the tab's full size and ends when another pane becomes active, the zoomed pane
  closes, one pane is left, or a split, a resize or a focus move is asked for; a hidden pane ending leaves it alone. A press on a
  pane makes it the active one. A prompt (host key, password, login) never stays hidden: it ends a zoom that hides it (or
  refuses to start one), and a waiting pane that is not the active one has its border in the attention colour and marks the tab.
  A split whose connect finishes late adds its pane to its own tab and leaves the shown tab and the keyboard where they are; one
  whose target pane closed meanwhile is dropped with a message before any unlock or confirmation is asked for. A divider is
  identified by the two panes beside it, so a drag that outlives one of them moves nothing. Each pane's size is its own
  (`Workspace::pane_rects`) and a session that (re)starts begins with it. Closing a tab removes all its panes as one batch.
  The close-tab confirmation acts on the panes present when it is answered. Sizes are computed once per layout change (`Root::apply_sizes`) and sent to a terminal only when
  its grid changes. Closing a tab asks once and says how many sessions end. Not built yet: floating panes, drag to rearrange,
  arrange commands, snap, tear-off, saved layouts, dimming (`docs/TRACKER.md`).

* **Broadcast typing** (`ui/broadcast.rs` the state and the pure functions, `Root::typed_in` / `paste_in` the delivery,
  `Root::broadcast_bar`): what you type in the active pane also goes to other panes, from the command palette ("Broadcast
  typing to this tab's panes", "Broadcast typing to all tabs", "Stop broadcast typing"). There is no default chord, so it is
  never turned on by a slip; a chord bound to a start action in an imported file asks before its first run, like a binding
  that opens a bookmark, and none of these actions can take the copy and paste chords. Scope "tab" takes the eligible panes of the
  tab it was started in and **belongs to that tab: showing another tab ends it** (with a toast). Scope "all tabs" takes
  every eligible pane of the window, hidden tabs included. The set is taken **once**, when broadcast starts, and never
  again: a pane or tab created later does not join (typing in it goes to it alone, and the bar says "Typing goes to this
  pane only"); start again to include it. Closing panes shrinks the set. Broadcast ends by itself, with a toast saying why,
  when fewer than two panes are left, when the pane being typed in closes, or (scope tab) when another tab is shown.
  Broadcast: typed text, keys (Enter, Ctrl+C, arrows, ...), committed text and paste. Not broadcast: mouse, wheel and
  scrollback keys, selection, copy, resizing, app actions. Each receiving pane encodes a key with its own terminal modes
  (application cursor keys, bracketed paste), and its session log records input exactly as it does for typing in that
  pane (off unless the log was asked to keep input; hidden at password prompts). A pane receives only while it is at its
  terminal: not while it shows a prompt of the app (password, passphrase, host key, keyboard-interactive, telnet login
  automation, including a telnet login that has not reported yet), is connecting or reconnecting, has lost its link or has
  ended. A member that stops being eligible **leaves the broadcast for good**: it does not rejoin when it comes back (a
  half-typed command plus Enter must never land in a pane that returned), it shows "Left the broadcast" until broadcast
  ends, and starting broadcast again includes it. A key typed while the active pane shows such a prompt goes to that
  prompt only. **A secret is never broadcast to a pane that would show it**: when the typing pane's input is hidden (a
  no-echo `read -s`, `sudo`, a telnet login with the server echoing), it goes only to receivers whose own input is hidden
  at that moment; every other receiver gets nothing of it and leaves. The same holds for paste. While on, a bar under the
  tab strip says "Typing goes to N panes" (with how many are in other tabs, hidden by a zoom, or left) and has a Stop
  button; every receiving pane has a border in a magenta that is neither the active pane's accent nor the attention colour
  (the active pane keeps its accent border with the broadcast ring inside it). A paste with any line break to several panes
  asks once ("Paste N lines into M panes?"); when the set changes while the question is open the paste goes only to panes
  that were promised it and still receive, and nothing when broadcast ended. Not built: a picked subset of panes, per-pane
  opt-out toggles, broadcast across windows, sending a saved command (`docs/TRACKER.md`).

* **Keyboard ownership** (`ui/focus.rs`): exactly one layer owns the keyboard (menu, palette, topmost dialog, quick connect,
  the sidebar when the user put the keyboard there, a prompt in the active tab, terminal) and it is derived from state. True
  modals (menu, palette, dialogs) are modal; an in-tab prompt is not: a click on the sidebar or its search box gives that layer
  the keyboard and nothing is redirected into the prompt, which gets it back by a click on it, Esc in the sidebar or selecting the tab. One function (`Root::sync_focus`) moves focus between
  layers and tabs, after every state change and again one frame after any frame in which focus is somewhere the owner does not
  accept; views only ask (an SSH tab emits "wants focus") and are granted it only when they are the owner. No key reaches a terminal
  unless the terminal is the owner (checked in the terminal itself, so it holds even before focus has been moved; a mouse press on a
  terminal is the user's own move to it and is honoured except under a menu, palette or dialog), and a key that
  arrives while focus is on a view that is not the owner is dropped, never replayed. A prompt in a tab that is not shown shows a dot
  on the tab instead of taking the keyboard. `scripts/e2e-focus.sh` drives these cases (Settings open over a live shell, a tab that
  ends under a dialog, a prompt arriving in a background tab).
* **Secret lifetime and binding** (two invariants, written where they are enforced): (1) nothing decrypted outlives the lock
  it was decrypted under (`nekoterm-store/src/lease.rs`: one lock generation, taken before decrypting and checked at the moment of
  use by every holder: a connection attempt's saved secrets, a `flow::prepare` result, the connection test, the "save password"
  offer; locking wipes them at once, a result that arrives after a lock is discarded and the connect waits behind an unlock, the
  connection test is cancelled by the lock and by closing the editor); (2) a saved secret is only used for the destination it was
  saved for (`nekoterm-store/src/binding.rs`: each password, proxy password and jump-host password is saved with its destination and
  a keyed digest of its value in the table `secret_bindings`, whichever backend holds it; `flow::prepare`, the connection test,
  export and the saved-passwords manager read it only through `read_secret`, which refuses a secret whose recorded destination
  differs from the bookmark's current one, whose digest does not match the value just read (a half-finished save, a keychain
  entry changed elsewhere), or that has no digest (saved before this version: enter it once more); saving refuses a bookmark that has
  moved; an export carries only secrets that pass, each with its destination, and an import accepts a secret only for that destination).
  Retargeting still deletes the old secrets, but that is housekeeping: a keychain that refuses the delete leaves a secret that is never
  used. The proxy password is not copied into the connection options: the engine asks for it (`Prompter::proxy_password`) when it
  dials the proxy, from the same lease).
* **Secrets in memory**: an SSH tab keeps no decrypted secret. Saved passwords are loaded for one connection attempt (also for every
  reconnect, which asks for the unlock again when the vault is locked) and dropped when it ends; locking the vault also drops the
  "save this password?" offer and anything revealed in the saved-passwords manager. Connects that wait for an unlock are queued per
  tab behind one Unlock dialog, which says what waits for it ("... and 2 more things are waiting"); cancelling it drops them, and
  unlocking for another purpose starts nothing. An offer that goes away (dismissed, expired, withdrawn, its tab closed, the vault
  locked) takes its wait with it, and an Unlock dialog opened for the queue closes when nothing waits any more. The save offer is a bar
  inside the tab (never focused, Enter does nothing to it, gone after two minutes). It stays until the password is saved: Save
  with a locked or missing vault goes through the Unlock dialog and completes afterwards (the two minutes do not run while that dialog
  is open); it is withdrawn when the bookmark is retargeted, when the vault locks or when the tab closes. The vault locks itself after 15 idle
  minutes unless Settings says otherwise. Masked fields hold at most 512 characters in storage
  reserved up front (typing never leaves a freed copy), show no word boundaries, do not take part in IME composition and never give their text to the
  platform. Limit: while a revealed secret is shown, gpui keeps its text in the shaped-line caches for a few frames, and the text
  was a `String` copy made for drawing; reveal lasts ten seconds. With the OS keychain backend there is no password to re-enter,
  so "Reveal" asks for a second explicit confirmation and says that the protection is the operating system login (not exercised
  here: the sandbox has no keychain). The temporary profile after a failed store open always uses an in-memory vault, never the
  keychain, and shows a banner.
* **Text from outside** (server titles, imported titles and group names, error text): `ui/display.rs` strips control and bidi
  characters, turns line breaks into spaces and caps the length at every place such text enters the chrome (tab strip, window
  title, dialogs, toasts, sidebar rows).
* **Cursor blink** stops after 10 s without typing or output (the cursor stays solid; typing starts it again). gpui 0.2.2 repaints
  the whole window for every frame and has no damage region, so a blink frame cannot be limited to the cursor cell; with software
  rendering each frame costs about 50 ms of CPU (`scripts/perf-blink.sh`), almost all of it in the software rasteriser.
* **Allocator**: glibc is limited to one malloc arena (`alloc_tuning.rs`). Typing a search with 5,000 bookmarks used to grow the
  resident set by about 20 MB that never came back (not a leak: the row list is built on a worker thread and freed on the UI thread,
  and each worker thread kept its own arena); it is now about 3 MB.

### Shell integration

What a shell tells the terminal about itself, through escape sequences programs already send. **Nothing is injected into your
shell**: it is off until you add a few lines to your shell's start-up file, and NekoTerm never edits that file.

* **Working directory per pane.** **Terminal output never chooses a directory NekoTerm acts on.** What a program prints (OSC 7
  `file://host/path`, OSC 9;9 a plain path) is only ever *shown*; where a new tab or split starts comes only from the operating system.
  * *Where a new tab or split starts* (Settings, Terminal, "New tab and split open in the pane's working directory"; on by default;
    the stored key is `ui.shell_new_in_cwd`): the directory of the pane's foreground program (the shell at its prompt, or the
    program it started), read from the OS: the terminal's foreground process group (`/proc`) on Linux; on Windows the newest live
    program the shell started on the same console, with its current directory read from its PEB (details and limits in
    `docs/windows-arm64.md`, "Working directory and foreground program": a PowerShell pane (`powershell.exe`, `pwsh.exe`) gets no OS directory, because `Set-Location` does not change
    the process directory (its shell reports are shown instead; new tabs use the default directory); cmd and Git Bash are followed). **On macOS
    new tabs and splits start in the default directory** (listed in the tracker as remaining). Nothing
    that a program printed is used: `cat` of a file, an `ssh` session or a container shell cannot decide it. The directory is not
    looked up on disk by the interface (a dead network mount cannot freeze it): the spawn checks it with a time limit and falls
    back to the default directory when it is not a directory, when it does not answer, or when the shell cannot enter it.
  * *What the window title and the tab show* (`NekoTerm — <directory of the active pane>`; a local home is written `~`, a remote
    path as `host:path`; a tab's strip title is unchanged, except that a local tab whose shell set no title of its own shows the
    directory's last name). For a local pane on Linux: while the shell is the foreground (it is at its prompt) the OS directory,
    whatever was reported, so `cd` shows even in a shell without the snippet; while another program is in the foreground (`ssh`,
    `tmux`, a container shell) the last report received since that program became the foreground, else that program's OS
    directory. A report cannot outlive the program that printed it. An SSH, telnet or serial pane, and a local pane on a platform
    without the OS source, show the last report as text only.
  * *Untrusted text.* Bounded (4 KiB path, 255-byte host), UTF-8 only, control and direction-changing characters removed, never run
    or expanded. Network-style paths (`\\host\share`, `//host/share`, `\\?\`, `\\.\`) are refused outright: on Windows even
    naming one to the OS opens a connection to that host. The type that holds a reported directory has no method that gives a
    filesystem path (a test enforces it).
* **Command marks.** From OSC 133 A (prompt starts), B (command line starts), C (output starts) and D (command ended, with its exit
  status). At most 2,000 marks per pane, tied to scrollback lines: they survive scrolling, go when the line leaves the scrollback,
  survive a resize (found again by logical line), and are forgotten on a reset (`ESC c`). The alternate screen (`vim`, `less`)
  neither creates nor moves marks, and shows none; a resize while one is shown forgets the marks. Marks out of order are ignored
  rather than guessed (rules in `nekoterm_core::shell_integration::marks`).
  * a thin mark in the left edge at each prompt line, red when that command's exit status was not 0;
  * **Scroll to the previous / next prompt** (default `Alt+Shift+PageUp` / `Alt+Shift+PageDown`; the view's top line is the
    reference, and after the last prompt "next" goes to the bottom). Why these chords: no other default uses them, the keybinding check
    that flags terminal-program chords does not flag them, and desktop environments leave them alone; `Ctrl+Shift+Up/Down` would
    be flagged (Ctrl with arrows moves by words in shells);
  * **Copy the output of the last command** (command palette, no default chord): between the last C and D, at most 1 MiB.
* **Setting it up.** Palette or Settings, "Show shell integration setup": the snippet for bash, zsh and fish with a Copy button. The
  files are `assets/shell-integration/nekoterm.bash`, `.zsh` and `.fish`; source one at the end of your rc file (`source
  /path/to/nekoterm.bash`). They send OSC 7 and OSC 133 only, once per shell, and only in an interactive shell. Over SSH the remote
  shell needs them too (the remote host name in OSC 7 is what makes the path remote). The bash file adds one entry first and one last in `PROMPT_COMMAND` (string or array), so prompt tools that rebuild `PS1` keep their marks; it works under `set -u` and is tested under a real interactive bash by `scripts/test-shell-snippets.sh`. fish 4.0 and newer send both themselves, so
  the fish file does nothing there. The zsh and fish files were written without a zsh or fish to run them: **unverified**.
* **Limits.** A program can send its directory as often as it likes: the window title is rebuilt at most four times a second per
  pane, and the last report is always delivered. The window title follows the active pane only; panes in other tabs keep their state and
  are read when their tab is shown. A mark sent inside a synchronized update (mode 2026) ends the update early, is placed, and the
  update begins again, so it lands on its own row. Rows moved down inside the screen (insert line `CSI L`, reverse index at the
  top of the screen) keep the line numbers they had, so a mark can then name the row the text left (a known limit; scrolling and
  resizing are followed). Over a pane started without the snippet there are no marks at all, only the directory. Not in this version: selecting a command's output with a click, a sticky prompt line, command
  duration badges, and any automatic injection.
* Code: `nekoterm_core::shell_integration` (parsing, the byte scanner, the mark state machine), `crates/nekoterm/src/shell_state.rs`
  (marks on the grid), `shell_ui.rs` (titles, setting, dialog), `scripts/e2e-shell-integration.sh`.

The widget kit (`crates/nekoterm/src/ui/`) is in-house because gpui 0.2.2 ships few widgets: text input (selection, clipboard, IME,
masked), multi-line text area, buttons, checkbox, radio, segmented control, select, number field, virtual list and tree, scroll
container, modal, context menu, tooltip, toast, tab strip and the splitter (sidebar and panes). One focus model (`ui/focus.rs`) derives the
single keyboard owner from state.

## Self-test and benchmarks

`nekoterm --selftest <dir>` opens the window, runs a scripted shell session
(coloured text, CJK, truecolor, then a ~50 MB `cat` flood, then 3 s idle) and
writes `<dir>/result.json` (time to first frame, frames painted during the
flood, flood wall time and MB/s, peak and idle RSS, CPU time, frames painted
while idle). `scripts/selftest.sh [dir]` runs it headless under Xvfb with
lavapipe (software Vulkan), keeps poking the window with `xprop` (gpui does not
paint under Xvfb without a window manager otherwise), and saves
`<dir>/screenshot.png` after the coloured-text step. `result.json` also splits the flood's CPU time by thread
group (UI, parser, PTY reader, software renderer, other) and reports the parser's lock wait, the delay to the final frame after
the flood, and keystroke-to-frame latency. It needs `Xvfb`, `xprop`,
`xwininfo`, `xwd` and `python3` with Pillow. Numbers from this setup are
software-rendered and say nothing about GPU performance.

`scripts/e2e.sh [dir]` drives a normal window with synthetic XTest input
(typing, tabs, selection, copy/paste, wheel scroll, resize, exit) and saves
screenshots to inspect by eye.

`scripts/e2e-app.sh [dir]` drives the application shell (sidebar, editor, saved password, connect from a bookmark, font size, theme and
`.itermcolors` import, vault lock/unlock, export, import with dry run, edit, delete, restart persistence) against the docker fixture with
a throwaway `NEKOTERM_DATA_DIR`; it saves numbered screenshots to `target/e2e-app`.

`scripts/e2e-sftp-browser.sh [dir]` drives the Files pane against the SSH fixture (upload, download, conflict, pause/resume, cancel,
reconnect in the middle of a transfer, delete, a hostile file name, a 5,000-entry folder, a bookmark with a saved password); it checks
checksums and temporary files on both sides and saves numbered screenshots to `target/e2e-sftp-browser`.

Each script starts the app on its own temporary profile (its own `NEKOTERM_DATA_DIR`), so several can run at once; a second launch on
one profile would be handed over to the first (see "One instance per profile").
`scripts/e2e-focus.sh`, `scripts/e2e-secrets.sh` and `scripts/e2e-paths.sh` are regression scripts of the same kind (they need the
SSH fixture and use a throwaway data directory seeded by `cargo test seed_vault_bookmarks -- --ignored`):
keyboard ownership (see above); the secrets lifecycle (a password in the quick-connect address is refused, a cancelled unlock does
not start a connection later, a locked vault makes a dropped tab ask for the master password, the save offer does not take the
keyboard; locking the vault during a connection attempt, the save offer after a retarget, with a locked vault and with a cancelled
unlock); and the paths the first script does not reach (every Settings section, keybinding capture with conflict, terminal-key
warning and refusal to unbind Settings or the palette, quick-connect suggestions and "Save as bookmark", saved-passwords manager
unlock / reveal / change master password / delete, a failed startup forward, auto-lock after an idle minute, the temporary profile).
`scripts/perf-blink.sh` measures the idle cost of the blinking cursor.

`scripts/e2e-ssh.sh [dir]` does the same for SSH against the docker fixture in
`crates/nekoterm-core/tests/fixture` (host key prompt, masked password prompt, a command, a killed server session and reconnect, quick
connect, keyboard-interactive in one and two rounds (the server's text is drawn in a yellow SERVER frame, NekoTerm's own dialogs
in a blue NekoTerm frame), cancelling a password prompt and retrying, non-zero and clean exit) and saves screenshots to `target/e2e-ssh`.

Unit tests: `cargo test --release --workspace` (key mapping, cell-run batching,
paste encoding, font choice, and the core library). The SSH integration tests need docker; without it they fail unless
`NEKOTERM_SSH_TESTS=skip` is set (see the core README).

## CI

Forgejo Actions (`.forgejo/workflows/ci.yml`) runs on every push to `main`,
every pull request and on manual dispatch: `lint` (clippy, plus a report-only
`cargo fmt --check`), `test` (build, `cargo test`), `cross-windows` (compile and clippy for both
Windows targets from Linux, see `docs/windows-arm64.md`), `selftest`
(headless GUI under Xvfb + lavapipe, uploads `result.json` and the screenshot) and
`docker` (container runtime check; runs the SSH integration tests once the
fixture exists). The toolchain is pinned in `rust-toolchain.toml`; helper scripts
live in `scripts/ci/`.

## Status

Working (verified by running it under Xvfb/lavapipe):

- SSH tabs (see above), including jump hosts, proxies and ssh_config via the core library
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
- SSH: SFTP engine and transfer queue in the core, with the Files pane on top of them (see "Files" above; version 1: one remote listing, no local-side browser); no agent forwarding, bookmarks or saved passwords in the bare `--ssh` mode; no GUI for port forwards (the core API has them)
- telnet and serial: no connect-timeout or keepalive setting in the editor (the engine has them), no zmodem; serial never ran on real hardware
- macOS and Windows are untested; Windows has a ConPTY backend, shell discovery, an embedded manifest and Windows paths that compile but never ran (`docs/windows-arm64.md`)
