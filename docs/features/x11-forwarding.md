# X11 forwarding

Back to the [README](../../README.md).

A bookmark's SSH section has "X11 forwarding": Off (default), Restricted (`ssh -X`) or Trusted (`ssh -Y`), each with a sentence on what it
lets the host do. The bookmark's setting is the only thing that decides: **Off means off, whatever the user's ssh_config says** (`Host * / ForwardX11 yes`
is common and is ignored for a bookmark; it is only meant to be copied into a bookmark when a host is imported from ssh_config, and
there is no such import yet). Quick connect never forwards. While a session forwards, its pane shows a chip ("X11 restricted",
"X11 trusted · 2 windows" in the attention colour, "X11 off: no display", "X11 stopped"); click it for where the setting came from,
the local display, the open and total windows, one line for refused windows (a count and the last reason; updates reach the pane at
most four times a second) and "Stop forwarding for this session".

**When the session ends (any status) forwarding stops and its
open X11 windows' connections are closed**: nothing keeps a window open that the user can no longer see or stop. **On Windows**
the local display is `localhost:0` when `DISPLAY` is unset: TCP to `127.0.0.1:6000+n` (the engine resolves `localhost` to
`127.0.0.1` itself, so forwarding is always attempted). It needs an X server such as VcXsrv. The authorization cookie is read from the
file named by `XAUTHORITY`, else `%USERPROFILE%\.Xauthority`; if no cookie for the display is found there the engine still
connects without one, and a server that wants a cookie refuses ("no cookie was found in the X authority file" in the refusal line).
A TCP loopback port has no owner, so after each connection to a loopback X server the engine finds the process holding the
server end of that very connection in the Windows TCP table and compares its user with the current user. Another user's
listener, a process that cannot be opened, or a connection that is gone is refused ("the X server on port N belongs to another
user or could not be checked ..."). An X server started with "Run as administrator" cannot be checked from a normal process and is
refused with that hint: start it without elevation. IPv6 loopback (`[::1]:0`) is refused; use `localhost:N` or `127.0.0.1:N`. A display
on another machine is not checked (it is the user's explicit choice; `allow_remote_display` rules apply).

On Unix, without a local display (`DISPLAY` unset) nothing is forwarded, the session connects and the chip says why.

**Trusted** asks before its first use for each host key (a danger dialog that starts on
Cancel: cancel the connection / use restricted this time / allow trusted for this host); an allowed host key is remembered on this machine
and listed in Settings, Security, Advanced ("Trusted X11 hosts"), where it can be revoked; another host key asks again.

Order when several things wait: unlock,
then the "bookmark changed" question (both before any connection exists), then the connection's own host key question, then the trusted question
(oldest first, one dialog at a time, never over another open dialog; a pane whose question waits says "Waiting: answer the open
dialog first"). Remembered hosts are keyed records (an HMAC under the per-profile key also used for keyboard-shortcut approvals: a record
added to the database by hand is not honoured) and are never exported. Revoking in Settings takes effect for the next connection at once;
connections that are open keep their mode until reconnected. `scripts/e2e-x11.sh` drives all of it and checks the consent logic by the
app's log lines and the stored record count, not by screenshots alone.
