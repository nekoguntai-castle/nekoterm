# Mosh and Eternal Terminal sessions

- Session: Linux
- Branch: `feat/mosh-and-eternal-terminal`
- State: verifying
- Started: 2027-01-02
- Replaces: new
- Follows: none
- PR: pending

Terminal sessions that survive sleep, a changed network and a lost connection, with the unmodified
`mosh-server` and Eternal Terminal server. Both clients are built in, so that they work on Windows.
They are started over NekoTerm's own SSH connection. See [the feature page](../features/mosh-and-et.md).

Tested on Linux against `mosh-server` 1.4.0, Eternal Terminal 7.1.1, and Eternal Terminal 6.2.11 in containers
(`tests/resilient_start.rs`, `tests/mosh.rs`, `tests/et.rs`, `scripts/e2e-resilient.sh`). Not run on
Windows or macOS, and not over a real network that sleeps or roams.

## Follow-ups

- Quick-connect history and "Save as bookmark" from the quick connect bar lose the Session choice.
- The Moba import of Mosh bookmarks was not checked against a file made by MobaXterm.
