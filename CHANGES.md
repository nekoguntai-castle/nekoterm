# Changes

What is new in each version, in plain words. The newest version is first. The program shows the
section of its own version in a "What's new" tab, once, the first time it runs after an update,
and the notes of a release are taken from the same section. One heading per version, `## ` and
the version exactly as `nekoterm --version` prints it; plain lines and `- ` bullets only.

## 0.1.0-rc.5

Tabs
- A tab you are not looking at shows a small dot when something new is printed in it, and a bell when it rings. Showing the tab clears it. A zoomed tab shows the mark for its hidden panes. Turn it off in Settings, General, "Show activity on background tabs".

Questions in small panes
- When a pane is too small to show its question (a new host key, a password, a user name, or the disconnect banner), the question opens in the middle of the window instead, naming the pane and host it belongs to. Your answer only ever goes to that pane.
- A small pane you are not using shows "Needs you" until you click it.

Connecting
- A bookmark's saved password is used straight away on servers that ask for it through their own prompt (for example a Mac), instead of asking you every time. NekoTerm offers to save a password typed at such a prompt. It is never sent to a jump host, when you turned password logins off, or to a prompt asking for a code.

Command palette
- A line at the bottom of the palette shows its key and that Esc closes it.

## 0.1.0-rc.4

Files
- The left panel can show your files: pick Bookmarks, Files or Both at the top of the panel. The Files view follows the host of the pane you are in and has a Local side for this computer.
- With Both, Local and Remote are stacked or side by side, each in its own colour, with one toolbar that works on the side you last used. Drag files between them to copy them.
- The Files button moved to the tab bar, so it no longer covers the terminal.

Tabs and panes
- Drag a tab onto the terminal of another tab to put it there as a split.
- Each tab shows a steady name: the shell's name, or the bookmark or address it is connected to. Rename a tab from its right-click menu, the command palette, or with a double-click.
- Splitting an SSH, telnet or serial pane opens the same host again. "Split with a local shell" in the command palette opens a shell instead.
- Closing a local shell that is waiting at its prompt no longer asks first, once its shell integration has reported a command. Anything still running asks as before.

Terminal
- Find in the terminal (Ctrl+Shift+H, or the right-click menu) searches the whole scrollback.
- After a reconnect, the old output stays above the new session, with a "reconnected at" line between them.
- Pasting several lines asks first and shows the whole text, so nothing runs by surprise. Choose "Don't ask again" to turn it off, or change it in Settings, Terminal.
- With "Copy selection to the clipboard automatically" on, only your own new selection is copied; switching tabs no longer copies an old one again.

Finding your way
- A keyboard button in the tab bar shows every shortcut, and Ctrl+? opens the same list. It only shows the keys; "Edit shortcuts" takes you to Settings to change them.
- A button in the tab bar opens the command palette, and buttons show their shortcut in their tooltip.
- About (command palette, or Settings, General) shows your version and update channel.

Updates
- A small arrow in the tab bar shows when a newer version is available. Click it for the details.
- Release candidates check for updates every 4 hours, and Settings, General has a "Check now" button.

Look and settings
- Text, borders and focus outlines are easier to see in every theme, and the keyboard focus is easier to follow.
- Window effect and the background picture are now part of Look in Settings.
- New default keys: Reconnect is Ctrl+Shift+R. Broadcast to this tab, to all tabs, and stop broadcasting are Ctrl+Shift+F3, F4 and F5. New group is Ctrl+Shift+F6. Keys you set yourself are kept.

Install and uninstall
- Uninstalling or installing while NekoTerm is running shows a plain question that offers to close it for you, instead of an error with codes.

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
