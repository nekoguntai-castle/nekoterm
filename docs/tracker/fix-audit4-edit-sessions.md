# Implicit-state audit 4 item 13: edit sessions across a drop, one edit registry

- Session: Windows
- Branch: `fix/audit4-edit-sessions`
- State: in review
- Started: 2026-12-15
- Replaces: new
- Follows: none
- PR: (not opened yet)

Findings E4 and E5 (owner decision 2a).

E4: a real connection drop used to send `Link::Down` at once, which stopped every edit session and
kept the files, even when an auto-reconnect was scheduled. The link now has a state
`Link::WaitingReconnect` ("down, a reconnect is pending"), made by `Link::lost(why, pending)` from
`AutoReconnect::is_pending()` (counting down or attempting). `edit::link_step` maps it to `Nothing`:
the sessions stay, the files keep being watched, uploads wait (`poll_edits` already reads nothing
while the link is not up) and `rearm_unsent` uploads again when the connection is back. `SshView`
decides the link after it has scheduled the reconnect (both loss paths), and
`files_reconnect_ended` turns a waiting link into `Down` when the reconnect ends without a
connection (cancelled, declined at the question, setting turned off). A `Down` stops the sessions
and keeps every unsent file exactly as before; closing the pane keeps the existing close path.
No timers stand in for the state.

E5: `files/registry.rs`, one app-wide registry (a gpui global, `SharedRegistry`) of claims keyed by
(server, remote path). `EditManager::begin_download` takes the claim; it is released when the
download is cancelled, finishes after a stop, on `stop_all`, and when the manager is dropped. A
second edit of the same file from another browser (any window) is refused with a message naming
the first browser (bookmark name, else `user@host:port`). The server part ignores the user and
the case, so two users on one server are linked. The close and quit questions already merged every
window's browsers (`UnfinishedTransfers`); they are unchanged.

Tests (Windows, run): `edit::tests::connection_lost_then_auto_reconnect_keeps_edit_sessions`,
`second_edit_of_same_remote_file_in_another_view_is_named`, `a_lost_link_waits_only_while_a_reconnect_is_pending`,
`a_cancelled_or_late_download_gives_the_file_back`, `registry::tests::*`, `reconnect` is_pending test.
gpui tests (Linux only, not run here): `connection_lost_then_auto_reconnect_keeps_edit_sessions_in_the_view`,
`file_browsers_of_one_app_share_the_edit_registry`.

Not covered: the SshView wiring (which loss path calls what) has no test on Windows; focusing the
first browser (the second edit is named, not focused); the same server under two different
host names is not linked; `specs/RemoteEdit.tla` and the model test do not have the waiting state.

## Follow-ups

- Model the waiting state in `specs/RemoteEdit.tla` and `edit/tests/model.rs`.
