# Telnet, serial and session logging

Back to the [README](../../README.md).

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
  the lines and baud as they were set); a reconnect the user asks for (Enter, "Reconnect this tab") starts again from the bookmark with what was changed on the bar laid over it (baud, DTR, RTS; "(changed)" after each of them on the bar while it differs from the bookmark; editing the bookmark drops the changes). A line with fewer than 8 data bits is not 8-bit clean: an in-band transfer offer says so (ZMODEM escapes the high bit, XMODEM and YMODEM cannot carry binary files). A device that goes away is announced in the tab's notice bar;
  with "reconnect" the tab waits for the device and attaches the same USB device again (a different one that took the name is refused).
  Local echo is drawn but never logged as output. A long port name is shortened in the middle, the full name is in a tooltip.
* **Notices and the end**: NekoTerm's own messages (a link lost, input refused, a saved password not used, a log that cannot keep up)
  are shown only in the tab's notice bar, which the remote side cannot draw into: text a server prints into the terminal, however it
  imitates a notice, is terminal text. Each tab keeps a history of its notices ("Notices" in the bar), and the palette can dismiss
  them. When a session ends the tab keeps its scrollback and shows the disconnect banner ([disconnect-banner.md](disconnect-banner.md): reason in plain words, Alt+R reconnect, Alt+E edit and retry, Close button); Enter reconnects (telnet and serial) once the banner has been
  up for a moment (a held or too early key does nothing), waits 1 s, 2 s, 5 s, 10 s after attempts that never connected, never
  restarts a live session, and says when a reconnect sends the saved password again.
* **Session logging** (Settings, Logging; per bookmark in the editor; palette commands "Start / stop logging this tab" and "Open the
  log folder"; the folder is chosen with Browse): off, text (escape sequences removed, valid UTF-8, no control characters, optional time stamps) or raw; a file name pattern
  built from `{date} {time} {host} {title} {kind}` in the "Log file name" window (buttons insert the parts and an example name is shown); rotation by size with a number of files kept. Files are private (0600) in a private folder
  (default: `logs` in the NekoTerm data folder). Typed input is **not** logged unless asked for, because it includes passwords typed at
  prompts that do not echo; the settings say so. When it is on, a password is kept out of the log by the terminal's own hiding (a local shell on Linux and macOS) or by the wording of the prompt (the word password, passphrase or passcode on the unfinished last line); the wording rule can miss, and it is all there is inside programs that take over the terminal (ssh to another host, tmux, screen), on telnet, serial and a local Windows shell. A tab that logs shows "LOG" on its tab and in its bar. A tab that **Stop logging this tab** (or the toolbar Log widget) took out of logging stays out after a reconnect; while the settings in force (global or the bookmark's own) would log it, the tab shows "LOG OFF" on its tab, in the status bar (click to start) and as "Log off" on the toolbar Log widget (click to start), until it is started again (`LogMeta::excluded`); a pane that records an asciicast shows CAST instead. Writing never blocks the UI: a
  writer thread drops and counts when it falls behind, and the tab says so once. Log settings are machine-local: never exported or imported
  (a bookmark may switch logging on, but cannot choose where files go).
* `scripts/e2e-telnet.sh`, `scripts/e2e-serial.sh` (a pseudo-terminal pair stands in for the device) and `scripts/e2e-logging.sh` drive
  these tabs headlessly. Real serial hardware, DTR/RTS/BREAK on a wire and real USB unplugging are not verified.
