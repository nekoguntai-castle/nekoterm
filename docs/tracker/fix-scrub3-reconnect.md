# Reconnect: keep the password for a tab, panes reconnect together, one question per destination

- Session: Windows
- Branch: `fix/scrub3-reconnect`
- State: in review
- Started: 2026-12-20
- Replaces: new
- Follows: none
- PR: (to be filled when opened)

Scrub 3 stream 4 (B1-5 with owner decision D12, B1-6, F4, A2-6, A5-1).

- **B1-5 / D12** (`kept_password.rs`, `ssh_view.rs`): the SSH password question of the target host (and its
  keyboard-interactive round that asks only for the account password) has a check box "Keep for this tab until I close
  it", off by default. Ticked, the password is held in the tab's `SshView` (one owner, a zeroising `Secret`, redacted
  `Debug`, never on disk), bound to the host, port and user it was typed for, and handed to the next connect attempt of
  that tab as an already-typed answer, so Reconnect does not ask. It does not change the connection-sharing identity.
  Forgotten when the server refuses it (the prompter's refusal flag), when the question is answered again with the box
  unticked, when the vault locks, on "Edit and retry" to another place, and when the tab closes.
- **B1-6** (`reconnect_group.rs`, `root.rs`): a manual Reconnect on a pane that dropped records the other eligible
  terminal panes of the window that dropped on the same connection (`SshView::dropped_conn`). When the pane is signed
  in (`SshEvent::Established`) they reconnect: bookmark panes through the pool, quick-connect panes over the leader's
  connection (as a split does). A failed or declined leader, a closed pane or 3 minutes end the wait.
- **F4**: "Reconnect all" connects the first placeholder of each destination (the bookmark, or user, host and port of a
  quick connect); the others of it wait for it the same way (`plan_by_destination`).
- **A2-6** (`disconnect.rs`): a connection attempt the server closes before login says "Server unreachable: closed before
  login" (new `Reason::ClosedBeforeLogin`, still retryable by auto-reconnect), not "Connection lost".
- **A5-1** (`disconnect.rs`, `banner.rs`): the banner keys are Alt+R and Alt+E; a plain letter never acts. Buttons read
  "Alt+R  Reconnect". Enter and the mouse are unchanged.

Tests: unit tests in `kept_password.rs`, `reconnect_group.rs`, `disconnect.rs`. Not covered: the gpui wiring in
`root.rs` / `ssh_view.rs` (check box drawing, follower release) has no test here (gpui tests do not run on Windows); the
e2e scripts were not run. The check box has a keyboard toggle (it is a Tab stop). Only the target host's password is kept,
not a jump host's or a key passphrase. Files panes, private tabs and panes in other windows do not join a group reconnect.

## Follow-ups

- (done) The "Keep for this tab" box has a keyboard toggle.
- Group reconnect for Files panes and across windows.
