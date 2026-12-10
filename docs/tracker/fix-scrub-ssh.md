# Bug scrub 1, SSH fixes (A-1, A-2, A-3, A-5, A-8, A-9, A-10)

- Session: Windows
- Branch: `fix/scrub-ssh`
- State: in review
- Started: 2026-12-10
- Replaces: new
- Follows: none
- PR: not opened yet

Fixes from the 2026-12-10 bug scrub, each with a regression test written first:

- A-1: `known_hosts` is read as bytes. A non-UTF-8 byte in a comment no longer refuses every host; lines are matched lossily and `append`/`replace` write the original bytes of every line they do not change.
- A-2: the login gives up with `AuthFailed` after 8 rounds of "partial success" (before: two methods that each answer partial success prompted forever).
- A-3: only a genuine wrong-passphrase error asks again; other decrypt errors skip the key with the real reason.
- A-5: under `accept-new` and `no`, a host that already has a key of another type recorded asks the user (recorded types shown), like `ask`. `yes` still refuses.
- A-8: a pty/shell/exec/x11/agent request, a direct-tcpip channel open and the destination connect of a remote forward each give up after 30 s.
- A-9: doc only. `ping` sends a keepalive without asking for a reply, so `Ok` says nothing about the peer; the comment now says so.
- A-10: with overwrite, the old private key is kept aside until the new `.pub` is installed, and put back (with the error saying so) if that fails.

Not covered locally: the SSH integration tests need Docker.

## Follow-ups

- A-4 (agent key cap hides key files) is not part of this PR.
