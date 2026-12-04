# Using NekoTerm

Back to the [README](../README.md). Links and command-line forms are in
[features/links-and-command-line.md](features/links-and-command-line.md); the other features have a page each under
[features/](features/).

## Keyboard shortcuts

| key | action |
| --- | --- |
| Ctrl+Shift+T / Ctrl+Shift+W | new local tab / close the pane (the tab, when it has one pane; a whole tab: its × button, its right-click menu or the palette) |
| Ctrl+Shift+N | new window |
| Ctrl+Shift+G (also the `>_` button at the top of the sidebar, and the palette) | quick connect: SSH, Telnet or Serial; see "Quick connect" below |
| Ctrl+Tab / Ctrl+Shift+Tab | next / previous tab |
| Ctrl+Alt+1 to Ctrl+Alt+8, Ctrl+Alt+9 | switch to the tab with that number (shown at the start of the tab; setting "Show tab numbers"); 9 is always the last tab. Rebindable in Settings, Keybindings |
| Ctrl+Alt+PageUp / Ctrl+Alt+PageDown | move the tab left / right (also in the tab's right-click menu and the palette); drag a tab along the strip to move it, or onto the terminal area to dock it as a split beside the pane under the pointer (left, right, top or bottom half; you drag a tab from the strip onto the content of the tab that is shown, not onto another tab in the strip); Esc cancels the drag |
| Ctrl+Shift+C / Ctrl+Shift+V (also Shift+Insert) | copy selection / paste (bracketed when the app asked for it; a paste of two or more lines asks first, see "Pasting several lines") |
| Shift+PageUp / Shift+PageDown, mouse wheel | scroll back 10,000 lines |
| Ctrl+Shift+F | find in the terminal (also the palette entry "Find in terminal" and the right-click menu): see "Find in the terminal" below. Plain Ctrl+F still goes to the shell |
| mouse drag, double click, triple click | select text, word, line |
| Ctrl+Shift+Y | files for the active SSH pane's host: with the Server view showing in the left panel it opens and focuses that view (again inside it: back to the terminal); otherwise it opens the Files pane (SFTP), the same as the **Files** button in the tab bar (next to the gear). See "The left panel" below |
| Ctrl+Shift+R | reconnect this tab (SSH, telnet, serial) |
| Ctrl+Shift+F6 | new bookmark group |
| Ctrl+Shift+D / Ctrl+Shift+S | split the pane right / down: on an SSH, telnet or serial pane this opens another session to the same host (a Private pane, a local pane and a Files pane get a local shell); "Split pane ... with a local shell" in the palette always opens a shell |
| Ctrl+Shift+F3 / Ctrl+Shift+F4 / Ctrl+Shift+F5 | broadcast typing to this tab's panes / to all tabs (on and off) / stop broadcast. Starting asks the first time |
| palette, tab right-click menu, double click on a tab | **Rename tab** (an empty name restores the automatic one) |
| right click | in the terminal: the menu (see below); with a full-screen program that uses the mouse the click goes to the program, hold Shift to get the menu |
| Ctrl+Shift+B | toggle the sidebar (width is draggable and remembered) |
| Ctrl+Shift+E / Ctrl+Shift+L | focus the bookmark list / the search box |
| Ctrl+Shift+O | new bookmark |
| Ctrl+, | settings (fonts, theme, cursor, scrollback, keybindings, secrets) |
| Ctrl+Shift+P | command palette: every action with its shortcut (also the command button in the tab bar). A dim line at its bottom names the key that opens it and that Esc closes it (only "Esc closes" when no key opens it; the line is left out when the window is too short for it and a few rows) |
| Ctrl+Shift+/ (Ctrl+?) | keyboard shortcuts sheet (also the keyboard button in the tab bar and the palette entry "Keyboard shortcuts"). F1 is left to full-screen programs (htop, mc, vim help); you can bind F1 to "Keyboard shortcuts" in Settings, Keybindings |
| Ctrl+= / Ctrl+- / Ctrl+0 | font size larger / smaller / default |
| Ctrl+Shift+Q (Cmd+Q on macOS) | quit; asks first while sessions are running ("confirm on close"; a local shell waiting at a prompt is not running, see "Closing a pane or tab"). Plain Ctrl+Q is left to the shell (XON, quoted insert); the shortcut can be rebound or unbound in Settings |

All shortcuts can be rebound in Settings, Keybindings (conflicts are detected; overrides are stored in the
`keybindings` setting).

## Tab names

A tab is called by what it was opened as, and the name does not change while you work: a local tab shows its shell ("PowerShell", "Command Prompt", "Git Bash", "bash"), an SSH, telnet or serial tab shows the bookmark's title or the address you connected to. With several panes in a tab the name stays that of the tab's first session, whichever pane has the keyboard. The title a program sets for itself (often a path or the running command) is not used for the name. On a local tab it follows the name in dimmer text ("PowerShell · vim notes"), and on any tab it is shown when you rest the pointer on the tab. Long names end in "…" and the tooltip shows the whole text. Tabs share the free width of the strip up to a maximum.

To name a tab yourself, use **Rename tab** (command palette, the tab's right-click menu, or double click the tab). Leave the name empty to go back to the automatic one. The name stays with the tab until you close it, and comes back after an update if you reopen your tabs.

## Activity on background tabs

A tab that is not on screen gets a small mark next to its badges when one of its panes prints something: a dot ("New output") for output, a small bell ("Bell") when a program rang the terminal bell. The bell wins over the dot. The mark goes away when you show the tab. Split panes you can see never get a mark. A zoomed tab is the exception on screen: a pane hidden behind the zoom that prints something puts the mark on the tab itself, and it goes away when the zoom ends (or that pane is shown). Resting the pointer on the mark or the tab says which it is.

Only output that changes what the screen holds counts: text, new lines, clearing, scrolling, or a full-screen program starting or ending. A program that only changes the window title (or reports its directory), moves the cursor, changes colours or switches a mode does not set the mark. Not counted either:

* the start of a session (a new tab, a reconnect): its banner and first prompt, until the shell's first prompt mark (shell integration) arrives or 3 seconds pass without output;
* the repaint that follows a resize of that pane: half a second for a local shell, 2 seconds for SSH, telnet and serial, whose redraw comes back over the network.

A bell always counts. This works the same for local shells, SSH, telnet and serial tabs.

Turn it off with **Show activity on background tabs** in Settings, Window (on by default); marks already shown disappear.

## Quick connect

You do not need a bookmark to connect. Ctrl+Shift+G, the `>_` button at the top of the sidebar (next to `+`), the "Quick connect"
button of the empty sidebar and the palette entry "Quick connect (SSH, telnet, serial)" open the quick-connect bar under the tab
strip. The first row takes an address; the second row has the fields:

* **Protocol**: SSH, Telnet or Serial. The host field's hint changes with it.
* **Host** (alias, host name or address; for Serial the port such as `COM3` or `/dev/ttyUSB0`), **Port**, **User** (SSH),
  **Baud** (Serial). An empty Port means the default: 22 for SSH (or the `Port` of the `~/.ssh/config` entry when the host is an
  alias), 23 for Telnet. An empty Baud means 9600. Changing the protocol clears a Port that still holds the old protocol's
  default; a Port you typed stays. Tab and Shift+Tab move between the bar's controls and stay inside it.
* **Private (save nothing)**, see below.

A whole address can be typed in the first field instead: `user@host:port`, an `~/.ssh/config` alias, `telnet://host[:port]` or
`serial:<port>[?baud=N]`. A `telnet://` or `serial:` address moves the protocol and fills the other fields; what the address
names wins over the separate fields. Enter (or the Connect button) connects, Esc closes the bar; Up and Down pick from the
suggestions (your earlier quick connects, only while history is on). "Save as bookmark" opens the bookmark editor filled in from
the fields, for any protocol. A password is never part of an address: `user:password@host` is refused, and so is a password
typed into the User field (the field is cleared).

**Private.** A private connection writes nothing to the profile: no history entry, no bookmark, no offer to save a password,
and it is not listed under Recent. The connection itself works as usual. A private tab looks private: a purple
tint, a small mask icon and a "Private" marker, also when it is not the active tab or when only one pane of the tab is private.
Session logging does not start by itself in a private tab (start it from the palette if you want a log). Closing the tab forgets
everything.

Host keys in a private tab: `known_hosts` is read and checked exactly as always, and a private tab never changes it. A key that
matches the file passes without a question; a revoked key is refused; `StrictHostKeyChecking yes` still refuses an unknown key.
A new or changed key is asked about as usual (see "Questions in the tab" below), with the note "Trusted for this tab only. Nothing is written to known_hosts", and
when you accept it, it is kept in memory for that tab together with what the file said at that moment (new, or changed from
these recorded keys). A reconnect of the tab, or its Files pane, does not ask again while the file still says the same; if the
file later holds a different key for that host, you are asked again. A key you refuse is not remembered.

**Recent.** Under the bookmarks, one "Recent" section lists what you connected to lately, newest first (history must be on in
Settings, History; with history off nothing new is recorded as recent and the section is hidden). It reads as history, not as a second bookmark list: the rows are
smaller, each says how long ago ("5 min ago", "yesterday") and carries a mark, an icon and words, that tells a "Bookmark" you
opened from a "Quick connect" entry. The same destination is listed once; a quick connect to a place you have bookmarked shows
as the bookmark. Private connections are never recorded, so they are never listed. Click a row to connect again. A quick
connect has "Save", which opens the bookmark editor filled in from it. "x" takes a row out of the list (a bookmark stays a
bookmark; it comes back the next time you open it). "Clear" in the section header empties the list; it never deletes a
bookmark. A bookmark you delete drops out of the list. Settings, History has "Clear quick-connect history" and the limits for
how many entries are kept; the list follows those settings at once, and the ages are refreshed every minute. Nothing becomes
a bookmark automatically.

**Save as bookmark after a quick connect.** When a quick connect (SSH, Telnet or Serial) has logged in, a small bar under the
tab strip asks once "Save <address> as a bookmark?" with two buttons. It never takes the keyboard and is not a dialog.
"Save as bookmark" opens the bookmark editor filled in from what you typed (host, port, user, protocol, baud rate); "Not now"
ends the offer for that tab, and a reconnect of the same tab does not ask again. If you close the editor without saving, the bar comes back. There is no offer in a Private tab, and none
when the place already is a bookmark (same protocol, host, port and, for SSH, user). If you typed a password for the SSH login
and then save the bookmark, the tab offers to remember that password in the vault through the usual "Save password" bar (it
asks only then, goes to the vault or system keychain, and follows the vault's lock rules); the password is kept in the tab for
two minutes at most and is dropped when the vault locks. It is kept only for a direct login (not through a jump host), and offered only if the bookmark you saved goes to the same host, port and user it was typed for. Only the bookmark made by that editor counts. Telnet and Serial tabs do not offer to keep a password.

## Pasting several lines

A paste of two or more lines into one pane asks first, so a block copied from a web page cannot run commands unseen. This covers Ctrl+Shift+V, Shift+Insert and Paste in the right-click menu (and any chord bound to paste). A one-line paste into one pane goes straight through, with or without its line break: a single line that ends in a line break runs at once when the program is not using bracketed paste (a plain shell prompt), so check what you copied. Under broadcast typing that case asks too (see below).

* The dialog is titled "Paste 12 lines?" and shows the whole text in a read-only, scrollable, monospace preview. Nothing is cut: a long text scrolls, and a line wider than the dialog continues on the next row, marked with a small arrow. Even a multi-megabyte paste opens at once, because only the rows in view are drawn. The text is drawn as plain text, never interpreted.
* Characters that would be invisible are shown as marks in a dimmer colour: Esc as the Esc symbol, Tab as an arrow, every line break as a return mark, other control characters as their control pictures, and everything else that draws as nothing or looks like something else (zero-width and direction characters, joiners, fillers, variation selectors, tag characters, private-use characters, and every space that is not an ordinary space) by code point, such as `<U+202E>`. A pasted text that really contains the characters that look like these marks (a literal return arrow or Esc symbol) looks the same as the mark; the dim colour is the only difference.
* Under bracketed paste (a program that asked for it) Esc characters are removed from the text before it is sent, so an Esc shown in the preview is not delivered in that mode. In a plain terminal it is sent as typed.
* Buttons: **Paste** and **Cancel**. Focus starts on Paste, so Enter pastes. Enter pastes wherever the keyboard is, except on Cancel, where it cancels; it never ticks the "Don't ask again" box (Space does). Shift+Tab moves to Cancel. Esc cancels. Keys pressed in the first moment after the dialog appears (typed before it could be seen) are ignored. This is the same when the pane is asking for a password (see below): read the warning before pressing Enter.
* **Don't ask again for multi-line paste**: tick it and press Paste to stop the question. The same switch is in Settings, Terminal, **Ask before pasting several lines**, with its description, so it can be turned back on (stored as `ui.paste_confirm`; absent means on). If the setting cannot be saved, a notice says so and the question comes back next time.
* Under broadcast typing the question is asked once for all panes, with the same preview and the pane count ("Paste 12 lines into 3 panes?"), and, as before, also for one line that ends in a line break. That question does not depend on the setting and has no "Don't ask again".
* A multi-line paste into a pane that is asking for a password (input hidden) always asks, whatever the setting says, because the first line answers the prompt and the rest would run as commands. The dialog shows the counts only, never the text, and says "This pane is asking for a password. Only the first line would answer it." It has no "Don't ask again". A paste of a single line (a password and its line break) goes straight through. "Asking for a password" means: a local Linux or macOS shell has echo off in line mode, or the last unfinished line a program printed mentions a password, passphrase or passcode (escape sequences, window titles and directory reports are not counted, nor what you typed on that line; with shell integration the shell's own prompt and the command line being edited are not counted either). Broadcast typing goes by echo off only: a prompt text never makes panes leave a broadcast. On Windows the text is the only signal (ConPTY does not expose the console's echo mode), and over SSH the remote terminal's settings are not visible: a `read -s` whose prompt does not mention a password is not recognised.
* While the question is open things can change. A pane that started asking for a password meanwhile is skipped, with a notice. If the pane closed or ended, nothing is pasted and a notice says "The pane closed: nothing was pasted."
* Paste goes through the same path as before, so bracketed paste is unchanged. Quick commands and other sends that NekoTerm makes itself have their own questions and do not use this one.
## The left panel: bookmarks and files (docked left or right)

The panel at the left of the window is chosen with the **icon rail** at the window's edge (always visible, also when the panel is collapsed): Bookmarks, Server, This computer, Recent, Transfers and Quick commands, top to bottom, each with a tooltip. **Server** is the file browser of the active SSH tab's server; **This computer** is the browser of this computer's folders. Views can be docked on the **left** or the **right** side of the window; each side holds one view or two stacked, and the terminal tiles sit between the two sides (the rail stays at the left edge). A shown view has a filled background and a bar at the rail's edge. **Click** an icon to show that view alone on the side it was on last (the left the first time); click the icon of a view that is alone on its side to hide it (when it was the only view on screen, the sides collapse to the rail). On collapsed sides, the icon of a view that was on them opens them as they were; any other icon opens that view alone. **Drag** an icon to place it: while it is dragged, drop zones show a strip at the left edge and one at the right edge (dock it alone on that side) and the top and bottom half of each docked view (stack it above or below that view; at most two per side). Dropping anywhere else, or Esc, cancels. **Right-click** an icon for Dock left, Dock right, Stack with <a shown view> and Hide. (Earlier versions stacked a second view with Ctrl+click; that is gone.) Bookmarks and Recent are one list, so they always share a side. Each side has its own width (drag its inner edge, the one toward the terminal) and its own divider when two views are stacked there; both are remembered (`ui.right_views`, `ui.right_width` and `ui.right_split` in the settings file; `ui.left_views` empty means nothing on the left). The side a view was on last is remembered for the session only. Below 900 px the window collapses both sides to the rail, and Ctrl+Shift+B shows or hides both. Transfers lists what is running (name, direction, host, progress, rate, Pause, Resume, Cancel) above the recent, failed and interrupted ones (Resume or Retry, a cross to remove, Clear finished); "Open in window" in its header opens the full Transfers window. A small number on its icon says how many transfers run. Bookmarks is the list; Recent is the Recent section on its own (with Bookmarks shown beside it, it stays the list's own section). Two views are stacked with a divider (a line with a grip, the same in every state) you can drag or focus and move with the arrow keys. With a file browser (Server or This computer), the other half takes at most 40% of the height by default and never more than it has to show; with no bookmarks yet it is one line ("No bookmarks yet · New · Quick connect"). In a panel too short for both, the other half folds to a one-line bar (click it to show it; the files then fold) so the file lists keep their rows. The choice and the divider's place are remembered, and an older settings file keeps its layout. The left side's width is its right edge: drag it (or focus it and use the arrow keys); the right side's is its left edge (drag only). When the two remembered widths do not fit the window together, both are drawn narrower in proportion so the terminal keeps its least width. Choosing Server while an SSH tab is active opens its file browser right away; the shortcuts that need the bookmark list (focus the list, search bookmarks) bring it back by adding Bookmarks.

The two browser views are separate rail icons (earlier versions had one Files view with a **Browse: Local | Remote | Both** switch; that switch is gone). To have both on screen, for drag and drop between them, either dock them on opposite sides (each then has its own toolbar), or stack them on one side: drag the second icon onto the top or bottom half of the first, or right-click it and choose "Stack with ...". Stacked on one side, the two share **one toolbar** at the top of the files area: icon buttons for Up (Backspace), Refresh (F5), Home, Upload (Ctrl+U), Download (Ctrl+D) and New folder (F7), each with a tooltip, and a **...** menu with Upload folder, Rename (F2), Delete, Drives (Windows, local side), Copy path, Show hidden files, Filter (Ctrl+F), Type a path (Ctrl+L), the layout of the two lists (when both are shown) and Close this server's files (also the × at the end of the server's path line, whichever side the toolbar acts on). The toolbar acts on one side, the one you clicked or typed in last: its left edge has that side's colour and its label says **This computer** or **Server:** and the server name. Upload, Download and New folder work on the server side and are dimmed while the local side is the one acted on. The two sides have their own colours (a teal for this computer, a violet for the server) on their path lines, a faint wash of that colour over their lists, and a two-colour line between them; the words always say which side is which too. Each side has one path line: its name, then the path as clickable folders (a long path keeps its start and its last folders, "..." stands for the middle). Click the empty end of the line or press Ctrl+L to type a path there; Ctrl+F turns the line into the filter box while there is a filter. The lists show the name and the size (the date is in the name's tooltip), names end with "..." when they are cut, and each list always keeps at least four rows: when the panel is too short for both lists, one is shown with a small **This computer | Server** switch above it. With Server and This computer on one side they are stacked in the order of their views (the upper one is the first view; drag an icon onto the other half to swap them); the arrangement below applies only then. **...** > "The two lists side by side" puts them next to each other, the first view on the left (also in the command palette as "Files: This computer and Server side by side or stacked", which shows both views, in the arrangement already chosen, when they are not both shown). It needs a side wide enough for two lists (drag its inner edge); until then they stay stacked and a line above them says "stacked", with a tooltip saying why. An older settings file is moved once at start: Browse Local becomes This computer in the place of Files, Both becomes This computer above Server (a third view that was stacked with Files gives way), Remote stays Server; a Local choice made while Files was not shown is not kept. While both file views are shown, a bookmark shortcut shows Bookmarks with Server for the moment (the panel holds two views), and the saved layout is unchanged.

Server is the server of the active SSH tab: the same browser as the Files pane (listing, keys, transfer strip, conflict questions), with its own connection. Each host keeps its own browser while you work in other tabs, so coming back shows the same folder and the same transfers; switching tabs never connects by itself, a host without a browser shows an "Open files for this host" button. When the active tab is not an SSH session the view says so and offers **Connect...** (quick connect), and **Show local files** (This computer in the place of Server) when This computer is not on screen already. This computer: it starts at the drives on Windows and in the home folder elsewhere, with the same list, type-to-find (type a name), arrows, Enter to go in, Backspace to go up, F5, Ctrl+A, Ctrl+L for the path, and Esc to clear the selection (Esc again returns the keyboard to the terminal).

**Drag and drop**: with Server and This computer both on screen (on one side or one on each side), drag files or folders from the local list onto the remote list to upload them, or from the remote list onto the local list to download them. A drop on a folder row goes into that folder, a drop elsewhere in the list into the folder shown. The transfers run on the remote browser's queue, so existing files are asked about (Skip is the default) exactly as with the buttons. Files dropped from the desktop onto the remote list still upload. Dropping onto a terminal is not available yet.

**Ctrl+Shift+Y** (the action "Open files for this host"): with the keyboard in a docked browser (Server or This computer, on either side) it gives the keyboard back to the terminal; with a Files pane for this host in the tab it works that pane as before; with the Server view showing on either side and an SSH pane active it opens (if needed) and focuses the server's browser; in every other case (This computer alone included) it opens the Files pane in a split as before. So the key behaves as it always did until you put the Server view on screen. The **Files** button on a pane and **Open files** in a bookmark's menu always use the pane.
## Find in the terminal

Ctrl+Shift+F (palette: "Find in terminal"; right-click menu: "Find in terminal") opens a find bar at the top right of the
pane. (Plain Ctrl+F belongs to the shell and its programs, so it is never taken.) A
selection of one line becomes the query (at most 1,000 characters; the search starts when typing pauses). The bar has a text field, the match count ("3 of 17"), Prev and Next, **Aa** (match
case; off by default) and **.\*** (the query is a regular expression; off by default, the text is then searched literally), and Close.

* Enter or F3: next match; Shift+Enter or Shift+F3: previous. After the last match the search wraps to the first. Alt+C and Alt+R
  switch the two options. Esc closes the bar and the keyboard returns to the terminal. The bar belongs to one terminal view, so a reconnect (which starts a new view) closes it.
* All matches in the visible area are marked, and the current one stands out with an outline; the view scrolls to the current
  match, never leaving it under the bar (in a narrow pane the bar spans the pane and its buttons wrap to a second line). The whole scrollback is searched, and a line that wrapped over several rows is one line (a match may continue on the next
  row). The list is kept up to 10,000 matches ("10000+ (search stopped at 10000)" is shown beyond that) and is searched again, at most four times a second,
  while output arrives; the current match stays the current one. The search works in slices of 20 ms and shows "Searching..." meanwhile,
  so a huge scrollback does not stop the window. A pattern that matches empty text (`^`, `$`, `x*`) is refused as "Not a valid pattern", and a
  search that makes more than 100,000 regex hits stops and says "search stopped at N".
* A regular expression that does not compile shows "Not a valid pattern". The bar is shown per pane; with a full-screen program
  (alternate screen) only that screen is searched.

## Closing a pane or tab

With "Ask before closing tabs, panes or windows with running sessions" on (the default), closing a pane, a tab or the window
asks "still has a running session" for an SSH, telnet or serial session that is up. A local shell asks only when there is
evidence of work: the OS says another program is in the terminal's foreground, another process the shell started is alive (a
background job such as `make &`; on Windows any program the shell started, a GUI program or a `Start-Job` worker included),
shell integration says a command has started and its prompt has not come back, or the OS cannot say. An idle shell (bash, zsh, fish, sh, nu, PowerShell, cmd and the like), with or
without shell integration, closes without a question; a pane whose program is something else (an editor, `wsl.exe`, `ssh` from a
profile) keeps asking unless its shell integration says it is at a prompt. Not seen without shell integration: work a shell does inside its own
process (a PowerShell cmdlet or loop, a `cmd` batch builtin, a shell function), which the OS shows as an idle shell. A
session that already ended closes without a question.

The question starts on its **Close** (or **Quit**, **Reconnect**) button, so Enter closes and Esc keeps everything; keys typed in
the first half second after it appeared are ignored. While file transfers are running it starts on **Cancel** instead, since
closing interrupts them. The same holds for the other questions about something you have just asked for: **Reconnect?**,
**Send N lines to terminal?** and a multi-line or several-pane quick command (unless it was started by a key binding, or the
command was imported and never reviewed) and **Install SSH public key**. On these, Enter or Space answers when you let go of
the key, for the button that has the keyboard; a key that was already down when the question appeared, or held down, answers
nothing. Questions about deleting, trusting or running something you did not write yourself (**Insert command into terminal?**
for AI-written text included) start on Cancel.

## Right-click menu and opening Files

Right click in a terminal opens a menu (arrow keys, Enter and Esc work; it closes when the window loses focus):

* **With a selection**: Copy, Paste, Select all, Find in terminal, Copy as one line (line breaks become single spaces), Open link (only when the selection is a web link) and Search the web for the selection.
* **Without a selection**: Paste, Select all, Find in terminal, Split right, Split down (on an SSH, telnet or serial pane they read "(same host)" and open another session to it), Zoom pane (Unzoom pane while zoomed; only when the tab has several panes), on an SSH pane Open files for this host, and last Close pane (Close tab when the tab has one pane). A web link under the cursor adds Open link on top. Zoom and Close show your own shortcut and do what the key does, including the question before closing a pane with a running session or a transfer.
* Open link and Search the web always ask first (the question answers only after a second without key presses, so the Enter that chose the entry cannot accept it) and show the whole address; Open link also shows the host on its own line (an internationalised name in its `xn--` form). Only `http` and `https` links open, exactly as parsed; a link with a user name or password (`https://a@b/`) is not offered. A search goes to duckduckgo.com in your browser and the dialog shows the text sent. Do not search for passwords.
* Paste follows the same rules as Ctrl+Shift+V (bracketed paste when the program asked for it, and the question before a multi-line paste, see "Pasting several lines").
* When a full-screen program has turned the mouse on (vim, htop, tmux with mouse), a plain right click goes to the program; Shift+right-click opens the menu, as Shift+drag selects.
* Settings, Terminal, **Right-click**: *Menu* (default): right click opens the menu above. *Copy / paste* (like Windows Terminal and the console's QuickEdit mode): with a selection, right click copies it and clears the selection; with none, it pastes. Either way, a full-screen program that uses the mouse gets the plain right click, and Shift+right-click is for NekoTerm.

The server's files are in the Server view of the left panel (its icon in the rail), this computer's in the This computer view. The action `open_files` (Ctrl+Shift+Y by default, also in the command palette, the right-click menu and a bookmark's menu in the sidebar) opens the Files pane for the active SSH pane's host, or moves the keyboard to it when the tab already has one; pressing the key again inside the Files pane closes it and returns the keyboard to the terminal. The tab bar has no Files button (it did up to rc.7; the rail icon replaced it). Notices (failed forwards, a refused saved password) sit at the top right of the pane, over the terminal's first lines. The left panel hides itself when the window is narrower than 900 logical pixels; open it with the ☰ button or Ctrl+Shift+B (in a wide window your show or hide is remembered; in a narrow one it only opens or closes the panel for now and the remembered choice stays as it was).

The pane that is active in a tab with several panes has a border; it is drawn in the accent colour only while the keyboard is in the panes, and in a quieter colour while the sidebar, a dialog, the palette or the quick-connect bar has the keyboard.

## SSH

```
nekoterm ssh [-p port] [-l user] [-i identity-file] [user@]host[:port]
nekoterm ssh <alias-from-~/.ssh/config>
```

opens an SSH tab (the quick-connect bar, Ctrl+Shift+G, takes the same; see "Quick connect" above). `~/.ssh/config` is honoured (HostName, User, Port, IdentityFile, IdentitiesOnly, ProxyJump, ProxyCommand,
ServerAliveInterval, Include, Match, ... see the [core README](../crates/nekoterm-core/README.md) for the exact list). Auth for a typed address is tried in OpenSSH's order: ssh-agent,
key files, keyboard-interactive, password. A bookmark left at its default methods tries ssh-agent, key files, password, then keyboard-interactive, so a saved password is used before the server's own prompt. The same holds for a saved bookmark used as a jump host. A `PreferredAuthentications` line for the host in `~/.ssh/config` wins over that, other lines that switch a method off (`PasswordAuthentication no`, ...) still apply, and a bookmark whose methods were changed keeps its own order.

**Saved password and a keyboard-interactive server.** Many servers (PAM, including the built-in server of macOS) ask for the password through keyboard-interactive, as one hidden prompt such as `Password:` or `(user@host) Password:`. The bookmark's saved password answers such a prompt by itself, under all of these conditions: it is the target host (never a jump host); the host's methods include Password (if the bookmark or `~/.ssh/config` switched the password method off, the saved password is not sent this way either); the round has exactly one prompt, hidden (not echoed) and not cut short; the prompt, apart from an account part in the exact forms `(user@host) ...`, `user@host's password:` or `Password for user@host:`, names a password, and neither it nor the round's name and instructions contain a word that suggests a code or a password change (code, OTP, token, tokencode, verification, PIN, passcode, two-factor, RADIUS, SecurID, OATH, RSA, new, existing, retype, confirm and similar); the saved password passed the same address check as for the password method (it was saved for the host, port and user this connection goes to); and it has not been sent yet in this connection attempt, by either method. Anything else goes to you. If the same prompt comes again after the saved password was sent, the server refused it: you are asked, and once logged in the tab says "The saved password was refused by the server; the one you typed was used." A password you type into such a single hidden prompt is offered for saving after the login, like one typed for the password method; when you answered more than one such prompt (a password change, two checks), nothing is offered. Everything the server asks appears inside the tab: a host key seen for the first time (a simple Yes / No, see "Questions in the tab" below), a changed host key (type `yes`), a user name when none is known, password and passphrase (masked), keyboard-interactive prompts. Text the *server* writes (keyboard-interactive prompts, banners) is shown as the server's, in a separate yellow style that names the host
and hop, with control and bidi characters stripped; NekoTerm's own dialogs (password, passphrase, host keys) are blue, say which hop is
asking, and never reuse server text as a title. Nothing secret is logged or stored; new
host keys go to `~/.ssh/known_hosts` (override with `NEKOTERM_KNOWN_HOSTS`; `NEKOTERM_SSH_CONFIG` overrides the config path).

### Questions in the tab

The order is always: host key, then user name (only if none is known), then authentication (in the order described above; the password prompt appears when that step is reached).

* **A host seen for the first time** is a simple question with two buttons, Yes and No. It shows the host, the key type and the fingerprint, and says whether the key is remembered (written to `known_hosts`) or, in a Private tab, trusted for this tab only. Y or Enter answers Yes; N or Esc answers No. Yes does not answer for a moment after the question appears or while keys are still being pressed, so the Enter that started the connection cannot accept a key (No answers at once). Nothing is sent to the host before you answer.
* **A changed host key** (possible interception) stays a strong question: it is red, and you must type `yes` and press Enter (or press Refuse). Esc and an empty Enter do nothing. `StrictHostKeyChecking`, revoked keys and what is written to `known_hosts` are unchanged.
* **User name.** When the address has no `user@`, the User field is empty, and `~/.ssh/config` has no `User` for the host, the tab asks "User name for host:" after the host key is accepted and before any login. The box shows your local account name as a hint: Enter with an empty box uses it, or type another name. Esc cancels the connection. Until it is answered the tab and the question's titles name the host alone (no guessed user); once a name is typed the tab is called "name@host". The name is used for this connection (and for a reconnect of the tab), and a split of the pane to the same host logs in as it without asking again; a connection that is not Private also records `user` in the quick-connect history. A bookmark always has a user name, so it never asks. A `ProxyCommand` that uses `%r` still sees the local account name, because it runs before the question.

**When the pane is too small for its question.** Every question above (host keys, user name, password, key passphrase, keyboard-interactive prompts) and [the disconnect banner](features/disconnect-banner.md) needs room to be read: its text at the normal size on lines of at least about 28 characters, a fingerprint on one line, the answer field and the buttons. Each question works out what it needs from its own lines at the terminal font size (a password needs much less than a changed host key, a bigger font needs more). A pane with enough room keeps the question inside, as described above. A pane without it:

* If it is the focused pane and the keyboard is in the panes, the question opens as a dialog in the middle of the window, in the style of the app's other dialogs, and the pane gets a highlighted border (drawn under the dialog). In a short window the dialog's text scrolls and its buttons stay in view. The title names the question and the pane, for example "Trust this host key? · pane 3, user@host" ("tab 2, user@host" for a tab's only pane), so it cannot be taken for another pane's question. It is the pane's own question with the same field: a password typed there is handled exactly like one typed in the pane (masked, never logged, cleared after use). The dialog has the keyboard like other dialogs; Tab stays inside it and shortcuts wait. Keys are those of the question: Enter answers, and Esc is the question's own cancel or No, also for a changed host key (it refuses it: the dialog has the keyboard, so an Esc meant for another place cannot reach it). For the disconnect banner Esc means "not now": the dialog goes, the pane keeps its "needs you" mark, and a click on the mark or any key typed in the pane brings the banner back (the letters do nothing while it is set aside; with the edit form open, Esc first goes back to the banner). The banner's letters wait out the quiet second again each time it opens in the dialog or comes back. A question never takes the keyboard from the quick-connect bar or the sidebar while you type there: it waits as the pane's "Needs you" mark, and opens when you go back to the pane (Esc in the sidebar, a click on the pane or its mark).
* If it is not the focused pane, it does not take over the window: the pane shows a compact "Needs you" mark inside and on its border, and its tab gets the attention mark when the tab is in the background (its tooltip says "A pane needs you"; the tab on screen gets none, its panes show the mark themselves). Focusing the pane (a click, the keyboard) opens the dialog.
* The answer goes to that pane's question and nothing else. If the question goes away while the dialog is open (the connection ended, it was answered or cancelled another way, the pane closed), the dialog closes and a message says so; nothing is answered.
* Where the question is shown follows the pane's size: make the pane big enough (drag the divider, zoom it, close a neighbour) and the question moves back into it; make it smaller and it moves to the window.

While connecting the tab shows progress, and a failure shows the reason in plain words (see [the disconnect banner](features/disconnect-banner.md)) with R to retry, E to edit and retry, C to close (Enter still retries). When the
session ends the tab behaves as follows: exit status 0 closes the tab; a non-zero exit, a signal death or a lost connection keeps the
tab with its scrollback and the same banner ("The connection was lost", R, E, C). Reconnecting starts a fresh
terminal in the same tab that keeps the old text: the scrollback and the last screen stay, a dim line
"── reconnected at HH:MM ──" (local time) is written below them when the new session first prints something (a connection that fails
at once leaves no marker), and the new session continues under it. Only the text is
kept (not the prompt marks of shell integration): everything the old server switched on (bracketed paste, mouse reporting, application cursor keys, the alternate
screen) is off in the new session. Telnet and serial tabs do the same. The PTY request carries the window size the tab will
have (estimated from the window and font before the first paint; a window-change is sent if the real grid differs).

## Settings: themes, font, layout

- **Pages**: Settings is split by topic so each page is short: Appearance (preview, theme, font, cursor), Background (look, opacity, window effect, picture, contrast, pane dimming), Terminal (mouse, copy and paste, bell and notifications, file transfers and pictures, triggers), Shell (shell integration, sticky prompt, local shell), Window (language, tabs, title bar, toolbar, status bar, start-up, close), Connections (history, reconnect, SSH timeouts and sharing, environment labels), Keybindings, Quick commands, Profiles, Logging, Security, Updates and sync, and AI assistant. The list scrolls in a short window; the dialog can be resized from its edges and corner.
- **Themes** (Settings, Appearance): the list shows each theme with a sun (Light) or moon (Dark) and the word. Clicking a theme only *previews* it, on the active terminal; the window around it (tabs, sidebar, dialogs, Settings itself) keeps the saved theme. **Apply** saves it. Leaving the Appearance page, or closing Settings, without Apply puts the saved theme back. A tab whose bookmark or profile sets its own theme keeps it: the page says so, and Apply changes the default for the other tabs. Switching to another tab ends a preview, and the page drops the choice with it.
- **Font family** (Settings, Appearance): one combo box. The arrow (or Down) lists the installed monospace-looking fonts; typing narrows the list over all installed fonts and any name is accepted (a name that is not installed gets a warning). Picking a list entry, Enter, or leaving the field saves it; typing the exact name of an installed font saves it after a short pause, but a name that is not installed is not applied while you type.
- **Shell** (Settings, Shell, Local shell): the empty field shows the shell a new tab really starts, for example the path of PowerShell 7 on Windows.
- Section headings (bold, with a rule) are never styled like a row's label; every row is a label column and a control column, and a check box sits in the control column. The five Look presets share one row. "Revert changes made since Settings opened" is in the dialog's footer, so it appears without moving the search field.

## Bookmark editor

New bookmark: Ctrl+Shift+O. The form starts with **Title** and **Type**, then **Host**, **Port** and **User name** (SSH), so a first connection needs no scrolling. **Details** below holds Group, Profile, Colour tag, Environment label, Description and Tags. **Authentication**, **Saved passwords**, **Jump hosts** and **Port forwarding** are folding sections: a click or Enter on the header opens or closes it, a closed one says what is inside ("2 hosts", "Public key, Password"). Authentication is open for a new SSH bookmark; a saved bookmark opens the jump host and forwarding sections that have entries. Save (or Test connection) opens any section that holds the field that stopped it.

Keyboard: Tab walks the controls and the bookmark editor (only; the Settings pages do not do this) scrolls the focused one into view. A segmented control (Type, Environment label, Proxy, ...) and the colour swatches are one Tab stop each; the arrow keys move inside and choose. Every control shows the standard focus ring (a segment shows it on its own border, inside the group).

## Local shell and font

The local shell is `$SHELL` (fallback `/bin/bash`; on Windows PowerShell 7, else Windows PowerShell, else cmd) with `TERM=xterm-256color`, `TERM_PROGRAM=NekoTerm`; the variables
of the terminal NekoTerm was started from (tmux, kitty, VTE, ...) are not passed on. A local tab closes by itself when the shell
exits with status 0 or when you close it; any other end (non-zero status, killed by a signal, a shell that fails to start) keeps
the tab with its output and a line such as `[process exited with status 127]` or `[killed by signal TERM]`; Enter starts the
shell again in that tab, Ctrl+Shift+W closes it. The font is the first installed of JetBrains Mono, DejaVu Sans Mono, Menlo,
Consolas, Liberation Mono, Noto Sans Mono, Cascadia Mono, Courier New; CJK glyphs fall back to whatever CJK font is installed. Colours live in `crates/nekoterm/src/theme.rs`.

## Report a problem

Command palette, "Report a problem" (or Settings, Updates and sync, "Report a problem", "Show report") opens a dialog with a report you can paste into an issue, and a **Copy to clipboard** button. It shows exactly the text that will be copied. Three check boxes, System, Settings and Log (all on at first), choose which parts are included; the text changes as you tick them, long lines wrap so every character that is copied is on screen. NekoTerm never sends it anywhere. If the saved bookmarks cannot be read, their names cannot be removed from the log, so the log is left out and a warning is shown.

The report holds: the NekoTerm version, the commit when the build recorded one, release candidate or final, the CPU architecture, installed or portable (Windows), the operating system and build, the graphics adapter when the window system reports it, a short list of settings that matter for bugs (window backdrop, right-click mode, update channel, font and cursor basics; never paths, shells, key bindings or anything about passwords), and the last 200 lines of NekoTerm's own diagnostic messages (the `nekoterm: ...` lines it prints to stderr; they are kept in memory only, since the program started).

It never holds terminal contents, session logs or anything from the secrets vault. Before the text is shown, these are removed or replaced: host names and IP addresses (IPv4 and IPv6, also inside URLs and `user@host:port`), user names, bookmark titles (also of connections opened since NekoTerm started, even if the bookmark was renamed or never saved), any dotted name that looks like a host (not file names such as `main.rs`), paths under your profile (`C:\Users\<name>` becomes `%USERPROFILE%`, `/home/<name>` becomes `~`), server and share names of `\server\share` paths, the folders of every other full path (`D:\clients\x\app.db` becomes `<path>\app.db`), URL paths and queries, and anything that looks like a secret (the value after `password`, `token`, `secret` and similar words, `Bearer` credentials, long base64 or hex strings, private key lines). An SSH host key fingerprint in the `SHA256:` form is kept: it is a public hash a bug report may need. The removal is automatic and cannot know every private word, so read the text before you share it.

## Appearance

Settings, Background, "Look" (and the theme on Settings, Appearance). Every change applies to the open window at once. Out of the box the window is solid and nothing here changes how it looks.

- **Look** (the tiles are the one control; the rows below follow the tile you pick): pick one by name. *Solid* is an opaque window. *Frosted* is see-through with a blur of what is behind the window. *Tinted* is see-through with a soft tint from your desktop wallpaper. *Clear* is see-through without blur. *Image* shows a picture behind the text. Each has a small live preview. Changing a value below by hand that no longer matches a look shows "Custom".
- **Window opacity**: 30 to 100%. At 100% the window is solid. Below 100% a window effect turns on by itself, so there is no separate switch. The "i" next to the slider says why: below 100% the GPU blends the window with what is behind it (more with blur). Only the terminal background becomes see-through; text stays solid, and the sidebar, tabs and toolbar follow their own setting (next row).
- **Sidebar, tabs and toolbar**: their own opacity, 30 to 100%, apart from the terminal area (default 100%, solid). Below 100% the tab bar, sidebar, toolbar and status bar let the desktop show through and the window effect turns on, even with the terminal at 100% (the terminal area then stays solid). Menus, dialogs and the active tab stay solid. This one is a global setting, not part of a profile.
- **Window effect** (there is no separate row: the Frosted, Tinted and Clear tiles pick it; the row appears for a see-through window with a picture, which no tile says, and while the sidebar, tabs and toolbar are below 100%): Frosted, Tinted or Clear (hover for what each is; the system names Acrylic and Mica are in the tooltips). The choice is remembered while the opacity is 100%, where the options are shown disabled ("Only visible below 100%"). When this system cannot provide an effect (an older Windows build, or a system that is not Windows), that option is disabled with the reason and the next working one is used: Frosted falls back to Tinted, then Clear; Tinted to Frosted, then Clear. Clear works wherever the system composes transparent windows.
- **Picture** (its path, fit, position and dimming show only while Image is picked or a picture is in use): choose a file or type its path, then press Use (or Enter). PNG, JPEG, WebP, GIF (first frame) and BMP, up to 20 MB and 36 megapixels; the format is checked from the file's content, not its name. A larger picture is scaled down in memory (longest side 3840). A file that cannot be used says why in a short sentence. *Fit*: Fill (covers, crops), Fit (shows all), Center (own size), Tile. *Position*: nine places. *Dimming*: 0 to 90% of the theme's background colour laid over the picture (60% by default). Remove forgets the picture. Picking Solid, Frosted, Tinted or Clear stops showing it but keeps the path, and Image brings it back; Image with no picture only changes the look once you have chosen a file (cancelling the picker changes nothing). A typed path can be a network share (`\\server\share\picture.png`); opening it makes the computer contact that server, so type only paths you trust. A picture that failed to load is tried again when a setting changes and about every half minute. The picture is decoded once off the main thread. A changed file is read again when a setting changes and otherwise within about half a minute (the check also runs off the main thread). The stored settings are unchanged by this layout.
- **Minimum contrast**: Automatic (4.5 : 1 when a picture is set or the window is see-through, otherwise colours stay as they are), Off, 3 : 1, 4.5 : 1 or 7 : 1. Text whose colour is too close to its cell's background is moved toward black or white until it reaches the ratio. It looks at the cell's own background, not at the picture behind it.
- **Profiles**: the opacity, effect, picture, fit, position, dimming, minimum contrast and a tab colour can be set in a profile (Settings, Profiles). The window follows the tab that is shown, so one profile can be see-through while another is solid. The picture's path is a path on this computer: it stays on this machine, is left out when a profile is exported and is ignored when a profile is imported. Opacity, effect and the rest travel with an exported profile.
- **Upgrading**: on the first start of this version, a window material set in an earlier build (Mica, Mica Alt or Acrylic) is turned into the new settings once: the window opacity is written as 85%, which is what the window was drawn at, and the minimum contrast is set to Off (if you had not set it) so text colours stay as they were. Acrylic shows as Frosted; Mica and Mica Alt both show as Tinted (Mica Alt is no longer a separate choice and uses the Mica material). Changing or resetting the opacity afterwards works as usual: a reset means a solid window, and the start-up step does not run again. Only the global setting is converted; a profile that picks only an effect stays solid until it sets an opacity.
- **Tab colour**: a bookmark's colour tag (its editor, "Colour tag") or, when it has none, its profile's tab colour (Settings, Profiles) puts a faint wash behind the tab's title, so a production host is easy to tell from the rest (the bar is the tab mark, below). A bookmark's colour wins over the profile's.
- **Tab marks**: every tab has a thin bar on its left edge. Its shape says what kind of session the tab holds, its colour says which one, so colour is never the only clue.
  - Full-height solid bar: a classified session (it has an environment label), in the label's colour. Production is red, Staging amber, Development green; the tab also shows a short badge (PROD, STG, DEV, or your own text) unless that label's badge is switched off.
  - Half-height solid bar, centred: a bookmarked session with no label. Its colour is worked out from the bookmark, the same one every time (one of twelve hues that keep away from red, amber and green); the same colour is the small dot beside the bookmark in the sidebar. The bookmark's "Colour tag" replaces it, and then also washes the tab faintly.
  - Dashed grey bar: a session that did not come from a bookmark (quick connect, a link).
  - No bar: a local shell, unless it has a label.
  - When a tab is split, each pane shows its own mark in its top-left corner, and the tab's bar follows the active pane.
- **Environment labels**: set one with "Environment label" in a bookmark's editor, with "Environment label..." in a folder's menu, or on a profile (Settings, Profiles). A bookmark's label beats its folder's (the nearest folder first), and a folder's beats its profile's. A label that no longer exists is ignored and the next level decides. Settings, Connections, "Environment labels" lists the three built-in labels (only their badge can be switched off) and lets you add your own with a name, a badge text of up to six characters and a colour. A label row with a mistake (an empty name, a half-typed colour) is marked and keeps what was saved for it until it is fixed. Deleting a label that bookmarks, folders or profiles use asks first and says how many. A label is set at the bookmark, folder or profile level only (a bookmark's own settings cannot carry one). Settings saves merge into the saved list, so an import that lands while Settings is open is not overwritten. The sidebar dot follows the same levels as the tab bar, the profile's label included. Labels are exported and imported with bookmarks and folders. An import merges labels by id under every strategy (Overwrite, Skip, Duplicate): labels the file adds are added, a label with the same id keeps the definition you have, a file never changes whether a built-in shows its badge, and no label of yours is removed. A label that is not valid is dropped with a warning, and a warning lists the labels the file refers to that nobody defines (they show no mark). A tab keeps the mark it had when its bookmark or folder is deleted while it is open.
- **Theme editor** (Settings, Appearance): built-in themes are read-only. Duplicate one, then edit the copy: Rename, and for the text, background, cursor and selection colours and the 16 ANSI colours a hex field with a swatch (type `#3b82f6`); the preview above and the active terminal (wherever it shows that theme) show the edit as you type, and the preview warns about low contrast; Save colours keeps it, Revert drops the edits; leaving the page or closing Settings without saving puts the saved colours back on the terminal. Import and Export work on the selected theme as before.
- Search in Settings finds these ("transparent", "opacity", "blur", "wallpaper", "contrast").

## Profiles

A profile is a named set of terminal settings: theme, font family and size, cursor style and blinking, scrollback lines, copy on select, and the appearance settings (window opacity and effect, background picture, minimum contrast, tab colour; see Appearance). A profile sets only the values you give it; every other value follows Settings. A bookmark's own theme, font family and font size (in its editor, under "Appearance for this bookmark") still win over the profile.

- **Make and manage them**: Settings, Profiles (or the command palette, "Open profiles"). New, Rename, Duplicate, Move up / Move down and Delete work on the selected profile. Names are unique without regard to case, at most 100 characters. Delete asks first and says how many bookmarks use the profile; those bookmarks then use the default profile.
- **Edit values**: select a profile and change a row. A row the profile does not set shows "Inherited from Settings: <value>". Changing it makes the profile set it; "Use global value" removes the profile's own value again.
- **Default profile**: used by local tabs and by bookmarks that name no profile. "No default profile" means the Settings values. The choice is kept on this computer only and is not exported.
- **Use one in a bookmark**: the editor's "Profile" choice (Default profile, or a profile by name). A bookmark that names a profile that no longer exists shows "Profile not found (uses the default)".
- **Live**: open tabs follow a profile change as soon as it is made (values edited, profile created, deleted or imported, default changed). A rename or a reorder changes nothing in a tab. A tab opened from a bookmark keeps the profile the bookmark named when it opened; deleting that profile makes the tab fall back to what its bookmark names now (the default profile when it names none), while tabs on other profiles are unaffected. Changing a bookmark's profile applies to the next tab.
- The search field at the top of Settings has a magnifier, the placeholder "Search settings" and a "Ctrl+F" hint (shown while the field is empty). Ctrl+F in Settings moves the keyboard to the field from anywhere in the dialog and selects what is in it; typing with no text field focused goes there too. Ctrl+F follows the key the system names "f", so on a keyboard layout with no Latin F it may not work; typing still goes to the field. The field's text, placeholder included, is clipped before the hint, so it never runs under it.
- Search in Settings finds the Profiles page and its rows ("profile", "default profile", "inherited").

## Updates

If a newer version is known, a small arrow icon appears in the tab bar next to the gear (tooltip "NekoTerm X is available"); click it for the details and Install. Settings, Updates and sync shows the same icon, when the last check ran, and a **Check now** button. The update channel decides how often NekoTerm checks: about every 4 hours on the release-candidate channel (the default in a release-candidate build), once a day on Stable.

## After an update

The first time you start a newer version than the one that ran before, NekoTerm opens a **What's new** tab with the notes for that version (close it with Ctrl+Shift+W). A fresh install shows nothing.

If you installed the update from inside NekoTerm (Install in the update details), your tabs also come back as **Reconnect** tabs: each shows its title and, for a quick connect, its address, with a Reconnect button (or press Enter). Nothing connects until you do that, and no password is kept. A plain local shell simply starts again. Private quick connects are not brought back, and a split comes back as separate tabs. To turn the tabs off: Settings, Updates and sync, **After an update, reopen my tabs** (the What's new tab still opens).

Bringing tabs back works only from 0.1.0-rc.3 onward: the version you update **from** writes down what to bring back. Updating from rc.2 to rc.3 shows What's new but reopens no tabs.
