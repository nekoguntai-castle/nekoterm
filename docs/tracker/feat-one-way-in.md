# One way in for each thing: Files, panels, hidden features, long menus (critique #5-#8)

- Session: Windows
- Branch: `feat/one-way-in`
- State: in review
- Started: 2026-12-17
- Replaces: new
- Follows: none
- PR: (to be filled in)

From the v0.2.1 new-user critique (top problems #5-#8, decisions D1-D4). One commit per item.

**#5 Files means the side panel.** "Open files for this host" (Ctrl+Shift+Y), the toolbar's Files button, the terminal
menu row and a bookmark's "Open files" show the Server view of the side panel for that host
(`left_panel::files_key`, `Root::open_files_in_panel`, `files_toggle::bookmark_pane`). The tab pane is the new action
"Open files as a pane" (`open_files_pane`, palette and terminal menu, no key). The Transfers view is "Transfer history"
(it was "History", which read like Recent). Open: a bookmark with no live tab is connected in a new tab and the Server
view shows its "Open files for this host" button (no automatic open: that would need a state that remembers the bookmark
until its tab connects).

## Follow-ups

- Not run on a screen: the Server view coming up from every entry, the bookmark case with no tab.
