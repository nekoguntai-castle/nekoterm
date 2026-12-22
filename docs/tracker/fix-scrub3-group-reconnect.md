# On-screen check of scrub 3: reconnect of split panes, and small rough edges

- Session: Windows
- Branch: `fix/scrub3-group-reconnect`
- State: in review
- Started: 2026-12-21
- Replaces: new
- Follows: `fix-scrub3-reconnect.md`
- PR: 456

Found by running the scrub 3 checklist by hand on the Linux build (Xvfb) against a real sshd and xrdp 0.9.21.

- **Group reconnect did nothing in a real drop** (B1-6, `ssh_view.rs`): `WeakSshConn::conn_id` read the id through a
  weak pointer, and the connection is freed before its panes hear of the drop, so every pane recorded "no connection"
  and no pane followed. The id is now read when the pane attaches. The unit tests used a stand-in that is never freed;
  the new test uses a freed connection.
- **Two logins to one bookmark in one tab** (`reconnect_group.rs`): a quick connect saved as a bookmark signed in with a
  typed password and its split with the saved one, so they hold two connections. Panes of the same bookmark in the same
  tab now come back together too, but not a pane the user gave a separate connection.
- `scripts/e2e-panes.sh` drops a split and checks that one Reconnect and one password bring both panes back.
- "Shared connection reused." goes away after 5 seconds (it stayed until closed).
- The Shared chip no longer covers the buttons of the transfers strip in the Files panel.
- The "Environment label..." dialog of a bookmark says "Environment label"; the rule about groups shows for a group only.

## Follow-ups

All six are done in `fix/scrub3-onscreen-followups`.

- A plain split of a tab started from the command line (`nekoterm ssh host`) opens a local shell, not the same host.
- The Files icon on an SSH tab opens "This computer"; the server's files take one more click (Ctrl+Shift+Y goes there).
- The "PROD LOCK" line in a narrow Files panel is cut off.
- Quick connect to a bookmark's address asks for the password although the bookmark has it saved.
- "Import bookmarks..." is not in the bookmark list's "+" menu once a bookmark exists (it is in the app Menu).
- The label list of the "Environment label..." dialog opens with a gap below its field.

Still open:

- `settings_ui::layout_sweep` failed once in seven full Linux runs ("probe names out of step", the Connections page at 1000x640: half the rows measured) and passed in every repeat. Cause not found.
- An address typed in quick connect before the bookmarks have loaded connects as an address, without the saved password.
- A tab opened with `nekoterm ssh -i key host` cannot be duplicated and does not come back after a restart: the saved address does not name the key.
