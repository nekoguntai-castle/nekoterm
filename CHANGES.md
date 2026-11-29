# Changes

What is new in each version, in plain words. The newest version is first. The program shows the
section of its own version in a "What's new" tab, once, the first time it runs after an update,
and the notes of a release are taken from the same section. One heading per version, `## ` and
the version exactly as `nekoterm --version` prints it; plain lines and `- ` bullets only.

## 0.1.0-rc.3

Appearance
- Window opacity, and a picture behind the terminal.
- Ready-made appearance presets, and a theme editor to make your own colours.

Tabs
- Tab marks: give a tab a colour and a mark so the production server is easy to spot.
- Drag a tab to move it, or right-click a tab for Move tab left and Move tab right (Ctrl+Alt+PageUp and Ctrl+Alt+PageDown). The first tabs show a small number; Ctrl+Alt+1 to Ctrl+Alt+9 switches to that tab.
- Close pane and Zoom are in the right-click menu.

Connecting
- Quick connect asks for the user name and password in the tab when you did not type them, and asks before it trusts a new host key.
- After a quick connect you can save it as a bookmark.
- One Recent list shows your latest bookmarks and quick connects together, newest first.
- When a connection drops, a banner says so and offers Reconnect, Edit and Close.

Files
- Press Ctrl+Shift+Y to open the Files pane for the connection you are in, and again to go back.

Settings and help
- Option rows in Settings now fit their labels, and Settings fits a small window.
- Searching Settings is easier to find: a search box with an icon at the top.
- Report a problem (command palette, or Settings, General) shows a report for you to read and copy into a bug report: your version, system, graphics card, a few settings and the end of NekoTerm's log, with host names, user names and anything that looks like a password removed. Nothing is sent anywhere.
- This What's new tab, shown once after each update.

After an update
- NekoTerm can bring back the tabs you had open as Reconnect tabs (Settings, General, "After an update, reopen my tabs"). Nothing connects by itself and Private tabs are never brought back.
- This works only when the version you update from is 0.1.0-rc.3 or newer, because the old version writes down what to bring back. Updating from rc.2 shows this page but does not bring back tabs.
