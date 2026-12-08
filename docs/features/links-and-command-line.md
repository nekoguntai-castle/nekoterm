# Links and the command line

Back to the [README](../../README.md). Registering NekoTerm with the operating system as the `ssh://`, `sftp://`, `telnet://`, `rdp://`, and `vnc://`
handler (and Windows Explorer "Open in NekoTerm here") is described in [deep-links.md](../deep-links.md).

```
nekoterm [--new-window] [URL]                       # ssh://[user@]host[:port], sftp://[user@]host[:port], telnet://host[:port], rdp://[user@]host[:port], vnc://host[:port]
nekoterm [--new-window] --bookmark <name-or-id>     # a saved bookmark: its exact title (ignoring case) or its id
nekoterm [--new-window] --connect <user@host[:port]> # SSH
nekoterm [--new-window] --dir <path>                # local shell in the given folder
nekoterm --help | --version                         # print and exit; no window
nekoterm -- <URL>                                   # `--` ends the options
```

The older forms (`nekoterm ssh ...`, `telnet`, `serial`, `--selftest`) are unchanged. There is no `--profile` (a profile is
the `NEKOTERM_DATA_DIR` folder, so another profile is simply another process with its own window). `--new-window` opens a new
NekoTerm window instead of reusing an existing one when handing over to a running instance.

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
* **`--bookmark`, `--connect`, and `--dir` are your own act** and get no extra question, but every ordinary prompt
  still applies (unlock, host key, password, the changed-bookmark and first-use questions). Only URL forms get the confirmation.
  A request handed over by a second launch is read the same way: it cannot tell who typed it, so a URL always asks, while
  `--bookmark`, `--connect`, and `--dir` do not (any program of the same user can already reach the same data folder).
* **`--dir <path>`** opens a local shell tab in the given folder (respecting the configured default shell and profile).
  Relative paths are resolved against the caller's working directory before hand-over so a running instance in another
  directory still opens the intended folder, and trailing `/.` / `\.` components (such as Windows Explorer's `"%V\\."` on
  drive roots like `C:\\.`) are normalized. Empty/whitespace-only paths, paths over 4096 bytes, and paths with NUL or
  control characters are refused without echoing the rejected path. If the folder does not exist or is not a directory at
  open time, a warning toast is shown (and on cold start, if it was the only initial tab, NekoTerm still opens a normal
  default local tab rather than an empty window).
* **What a link may contain.** `ssh://[user@]host[:port]`, `sftp://[user@]host[:port]`, `telnet://host[:port]` (telnet has no user: the login is typed in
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
  `MimeType=x-scheme-handler/ssh;x-scheme-handler/sftp;x-scheme-handler/telnet;`. Nothing registers itself. For your user: install it as
  `~/.local/share/applications/nekoterm-url-handler.desktop` (with `Exec=` pointing at the binary), refresh that folder's
  desktop database, then `xdg-mime default nekoterm-url-handler.desktop x-scheme-handler/ssh x-scheme-handler/sftp x-scheme-handler/telnet`, and
  check with `xdg-mime query default x-scheme-handler/ssh`. Windows and macOS: [docs/deep-links.md](../deep-links.md).
* **`sftp://` links** are read and checked like `ssh://` links and ask the same way ("Open SFTP files on user@host:port?",
  button **Open files**). They open a Files tab on that host: no remote command, X11 and agent forwarding off; what
  ssh_config adds (jump host, ProxyCommand, port forwards) is listed in the question. A path in the link is refused, as
  for `ssh://`. An `sftp://` link is not added to Recent connections.
* Not in this version: running a command.
* **The Shared chip** (`share_chip.rs` pure model, `ssh_view.rs` drawing, `root.rs` publishes the roster). Tabs on one pooled connection show "Shared · N" with N the number of tabs (the pool counts channels; `SshView::sharing_tabs` groups the window roots' published `Sharer` list by connection and tab). The popover lists the tab labels (this one marked), the reason (same host, user and sign-in details), the connection's forwarded ports ("on this connection": forwards are recorded per connection, not per tab), a note when Settings now has sharing off (tabs keep the connection until closed; the setting is read live, there is no copy of it in the pane), and "Use a separate connection": the root asks, then reconnects the pane through the same path as "Reconnect fresh" (`ConnMode::Independent(Fresh)`). The chip also shows in Files panes; it is hidden only while the "Save password" offer is up (same screen edge). Joining an open connection puts a notice in the pane's notice bar (the log shows only while connecting).
