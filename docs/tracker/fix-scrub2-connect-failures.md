# Connect and link failures told truthfully (scrub 2, stream 6)

- Session: Windows
- Branch: `fix/scrub2-connect-failures`
- State: in review
- Started: 2026-12-18
- Replaces: new
- Follows: none
- PR: (not opened yet)

One commit per finding of scrub 2 (`scratch/scrub2` findings A4-1, B3-5, A2-1, A1a-1, A2-2, A4-2, A4-4, A1a-2, A1a-3):

- A4-1: a link that dies while the login is going on is `ConnectionLost` (with the loss reason), not `AuthFailed`; the banner says "Connection lost" and auto-reconnect may retry. Test: an in-process server that drops the socket when a key is offered, and the pure decision.
- B3-5: `PasswordRequest.refused_before` is set when a typed keyboard-interactive answer was refused; the password question then shows "Password not accepted, try again" ("Not accepted, try again" when that answer was not for a password question). Test: in-process server (core) and the question text (app).
- A2-1: an ssh_config `Port` that is not 1 to 65535 gets a warning (file, line, Host block) and resolving that host fails with the same sentence instead of using 22; a typed `host:0` is refused.
- A2-2: `Include` reads only regular files up to 1 MiB; others are skipped with a warning (folders silently).
- A1a-1 (Windows): fixed drives get 5 s instead of 400 ms, on a helper thread, and are marked stuck only while their probe is blocked; a PATH search that could not ask a folder says so instead of "not found in PATH".
- A4-2: SFTP read errors use the connection's loss reason ("the connection to the server was lost (...)"); a closed channel on a live link keeps the old text.
- A4-4: a loss after login through a ProxyCommand says the proxy command ended when its exit or last words are known.
- A1a-2: x11 and agent-forward requests that got no answer count as unsure, so the shell request's own success is no longer dropped.
- A1a-3: the `tcpip-forward` request runs in its own task; a grant nobody waits for is cancelled.

Not covered: A4-5 (a "not responding" hint after the first missed keepalive) is not done: it needs a small patch in the
vendored russh to expose missed keepalives (`Handle::send_keepalive` and `alive_timeouts` exist), plus a status line in the SSH pane. The FIFO test for A2-2 and the Linux clippy of the Windows-only code run on Linux CI only. No on-screen check of
the password question line or the banner.

## Follow-ups

- A4-5: needs a small patch in the vendored russh to expose missed keepalives (`Handle::send_keepalive` and `alive_timeouts` exist); then show "not responding" in the pane after the first one.
- A2-2: the main `~/.ssh/config` file itself is still read whole (a size cap there was not asked for).
