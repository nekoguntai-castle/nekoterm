# Bug scrub 1, SSH fixes (A-1, A-2, A-3, A-5, A-8, A-9, A-10)

- Session: Windows
- Branch: `fix/scrub-ssh`
- State: in review
- Started: 2026-12-10
- Replaces: new
- Follows: none
- PR: not opened yet

Fixes from the 2026-12-10 bug scrub, each with a regression test written first:

- A-1: `known_hosts` is read as bytes (a UTF-16 file or one with NUL bytes is refused with a clear error instead, and never appended to; `remove_entry` is byte-safe too). A non-UTF-8 byte in a comment no longer refuses every host; lines are matched lossily and `append`/`replace` write the original bytes of every line they do not change.
- A-2: the login gives up with `AuthFailed` after 8 rounds of "partial success" (before: two methods that each answer partial success prompted forever).
- A-3: only a genuine wrong-passphrase error asks again; other decrypt errors skip the key with the real reason.
- A-5: under `accept-new`, a host that already has a key of another type recorded under its own name (wildcard lines do not count) asks the user (recorded types shown), like `ask`. `no` still adds it silently (OpenSSH behaviour), `yes` refuses.
- A-8: a pty/shell/exec request, a session or direct-tcpip channel open and the destination connect of a remote forward each give up after 30 s. A failed shell setup closes its channel; a channel open that succeeds after the timeout, or after the caller went away, is closed again (for up to 120 s); a late reply to a timed-out x11/agent request is discarded, not read as the shell answer; an unanswered x11 or agent-forward request counts as a refusal (the shell goes on).
- A-9: doc only. `ping` sends a keepalive without asking for a reply, so `Ok` says nothing about the peer; the comment now says so.
- A-3 also covers legacy encrypted PEM keys, where a wrong passphrase can fail in the key parser instead of on padding.
- A-10: with overwrite (only a regular file at the private key path is moved aside), the old private key is kept aside until the new `.pub` is installed, and put back (with the error saying so) if that fails.

Not covered locally: the SSH integration tests need Docker.

## Follow-ups

- A-4 (agent key cap hides key files) is not part of this PR.
- A-10: the swap of the two key files is not atomic (a crash between the two renames can leave a mismatched pair; the old private key is then in a `.old.*.tmp` sibling).
- A-8: a 30 s limit is short for a very slow remote-forward destination.
- A-8: a late reply to an unanswered x11 or agent request is read as the answer to the next request on that channel.
