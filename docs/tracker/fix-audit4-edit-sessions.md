# Implicit-state audit 4 item 13: edit sessions across a drop, one edit registry

- Session: Windows
- Branch: `fix/audit4-edit-sessions`
- State: in review
- Started: 2026-12-14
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

Review fixes: every way out of an automatic reconnect now goes through
`SshView::cancel_auto_reconnect` (it also settles the browser link); a source scan test
(`reconnect_helper_tests`) allows exactly two bare cancels (the helper and `Drop`). Opening the
"Edit and retry" form used to cancel bare, so Esc left the browser waiting for ever. A late
download of a stopped session no longer releases the claim of a newer start of the same file.
`specs/RemoteEdit.tla` has a `Waiting` link value, a `pending` flag, `LinkWaiting` and
`ReconnectCancelled` actions, invariants `WaitingHasPending` and `PendingOnlyWhileReconnecting`, the
property `PendingEndsWithTheLink`, and `LiveSpec` assumes the link ends in Up or Down (TLC and Java are
not on this machine: the spec is not model-checked); `edit/tests/model.rs` mirrors it (actions
`link Waiting` from Up or Connecting only, `reconnect_ends`).

Not covered: the SshView gpui tests (`files_reconnect_tests`) run on Linux only; focusing the
first browser (the second edit is named, not focused); the registry key is the typed
`host:port`, so one machine under two names is not linked; files dropped for upload while
waiting are not queued (documented).

## Follow-ups

- Key the registry on the host-key fingerprint, so one server under two names is linked.
- A manual reconnect whose bookmark changed type leaves a waiting browser link until the next reconnect or close (`on_manual_reconnect` cannot settle it, because a restart follows at once on the normal path; a cancelled unlock prompt is settled by `abort_auto_reconnect`).
- Run TLC on `specs/RemoteEdit*.cfg` (not available on the Windows machine).
