# Mosh and Eternal Terminal sessions

- Session: Linux
- Branch: `feat/mosh-and-eternal-terminal`
- State: in progress (paused 2027-01-02, free to take over)
- Started: 2027-01-02
- Replaces: new
- Follows: none
- PR: pending

Terminal sessions that survive sleep, a changed network and a lost connection, with the unmodified
`mosh-server` and Eternal Terminal server. Both clients are built in, so that they work on Windows.
They are started over NekoTerm's own SSH connection. See [the feature page](../features/mosh-and-et.md).

Tested on Linux against `mosh-server` 1.4.0 and Eternal Terminal 7.1.1 in a container
(`tests/resilient_start.rs`, `tests/mosh.rs`, `tests/et.rs`, `scripts/e2e-resilient.sh`). Not run on
Windows or macOS, and not over a real network that sleeps or roams.

**Paused.** The code is complete in outline, not reviewed, and no PR is open. Two unit tests and one end-to-end check fail. The
handoff, with the next steps in order, and the designs of this PR and the two after it are on the branch
`wip/plan-handoff` (`handoff/HANDOFF.md`). Remove this paragraph when the work goes on.

## Follow-ups

- Quick-connect history and "Save as bookmark" from the quick connect bar lose the Session choice.
- The Moba import of Mosh bookmarks was not checked against a file made by MobaXterm.
