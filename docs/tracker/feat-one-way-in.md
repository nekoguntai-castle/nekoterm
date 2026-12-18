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
"Open files as a pane" (`open_files_pane`, palette and toolbar editor only, no key, no terminal-menu row so that menu stays as long as it was; its own toolbar icon). The Transfers view is "Transfer history"
(it was "History", which read like Recent). Open: a bookmark with no live tab is connected in a new tab and the Server
view shows its "Open files for this host" button (no automatic open: that would need a state that remembers the bookmark
until its tab connects).


**#6 One entry point, one name.** The tab bar lost the sidebar button and the Quick commands icon (the rail keeps both;
Ctrl+Shift+B and the palette still toggle the sidebar). One name, "Quick connect" ("..." only on the `+` menu row that
opens a dialog). The rail is the "side toolbar", the optional bar the "top toolbar" in every label, tooltip and Settings
row (setting keys unchanged). Rail tooltips are one line plus "drag to move it" (`left_panel::view_tip_line`). The
empty bookmark list keeps New bookmark and Import (`sidebar::empty_state_labels`).

**#7 Hidden features get a way in.** A click on the side toolbar's grip opens a menu: AI assistant, Widgets, Fleet diff,
Move side toolbar... (`entry_menus::RailMore`, `Root::open_rail_more_menu`; drag and right-click still work). The tab bar
has a Split button (Split right, Split down, Split right with tab...; `entry_menus::SplitEntry`, with the keys in the
tooltip and the rows).

**#8 Shorter menus, plain names.** The tab menu has one "Arrange panes..." row that opens the six layouts
(`tab_menu::arrange_items`). "Observe" is "Watch only" everywhere visible (`watch_only.rs`; the action id, the stored
settings and the element ids keep the old name). Menu and button labels that open a dialog end in "..." (three dots, the
majority form; truncation uses of the ellipsis character are unchanged). "Save tab as layout..." is one string in the tab
menu, the `+` menu and the tmux window menu (`SAVE_LAYOUT_LABEL`). "New independent connection" sits just above Delete in
the bookmark menu (`sidebar::bookmark_menu_items`).

## Follow-ups

- Not run on a screen: the Server view coming up from every entry, the bookmark case with no tab.
- Not run here: the e2e scripts (Linux only; `e2e-sftp-browser.sh` changed: palette text and a Ctrl+Shift+Y press in the
  bookmark phase), clicks on the new rail menu and Split button, the tab menu's Arrange list on screen.
- The Split menu and the rail menu reuse `ActiveMenu::Rail`; the Split menu is anchored just under the tab bar at the click.

## Review fixes (after rebase on main)

- A bookmark's "Open files" with no tab: the request is remembered (`Root::files_after_connect`, 5 minutes); the tab
  that connects it shows its Server view when placed (`files_toggle::pending_files`), and the keyboard goes into the
  browser once it is installed, also when a vault unlock or question delayed it (`Root::focus_dock_for`, `install_dock`).
  The toast is gone. On a tab that is not SSH the key shows the Server view, which explains itself.
- The old names are still searched: `Action::search_aliases` ("observe" finds Watch only; telnet, serial, rdp and vnc
  find Quick connect) in the palette and in Settings, Keybindings.
- The rail has a "More" button (icon at its end) as well as the grip; the grip, the button and the Split button toggle
  their menu closed on a second press. Rail tooltips end in "Right-click: more", the grip's in "Right-click: where to put it".
- "Open files as a pane" has no terminal-menu row (that menu stays as long as it was): palette and toolbar editor only,
  with its own icon.
- e2e: `e2e-sftp-browser.sh` phase 11 presses no key (the app opens the browser itself; Ctrl+Shift+Y inside the browser
  would hand the keyboard back to the terminal) and waits for the listing; `e2e-app.sh` Delete click moved to y=494.
