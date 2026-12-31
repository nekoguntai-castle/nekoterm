# Changes

What is new in each version, in plain words. The newest version is first. The program shows the
section of its own version in a "What's new" tab, once, the first time it runs after an update,
and the notes of a release are taken from the same section. One heading per version, `## ` and
the version exactly as `nekoterm --version` prints it; plain lines and `- ` bullets only.

## 0.2.3-rc.1

On top of 0.2.2: the built-in AI assistant can call tools with your approval, connect to remote Streamable HTTP MCP servers, and fill tool arguments with a form. Windows and Linux packages; no macOS.

AI assistant and MCP
- Opt-in tool calling in the AI assistant drawer ("Enable tools for chat", off by default) works with both OpenAI-compatible and Anthropic providers. Every tool call pauses for your Approve or Deny click, showing the source, tool name and arguments.
- Built-in read-only tools let the AI assistant list and search saved bookmarks (without passwords) and read open non-Private terminal panes. Private tabs and password prompts are always excluded.
- External MCP servers now support remote Streamable HTTP over HTTPS (or loopback HTTP) with optional Bearer tokens kept in your system keychain or encrypted vault, or an environment variable. Locking the vault clears live vault-authenticated sessions at once, and Settings > Security tracks and moves MCP tokens with your other secrets.
- Running an MCP tool by hand in the AI assistant drawer builds a form from the tool's argument schema, with a one-click switch to raw JSON for nested inputs.

Tabs and panes
- A zoomed tab's badge now reads "unzoom" on the active tab and clicks to unzoom (with a hover highlight and shortcut tooltip), while background tabs show "zoomed" so clicking them switches tabs without changing their layout. The bottom-right zoom chip and zoomed pane header tooltip also show "Unzoom pane".

## 0.2.2

Quieter menus and Settings, an easier Reconnect and quick connect, better remote desktop, stronger Prod Shield, and AI tools that can work with your open sessions if you allow it, on top of 0.2.1. Windows and Linux packages; no macOS. The release candidates (0.2.2-rc.1 to rc.3) list every change.

Menus, Settings and bookmarks
- A Menu button on the tab bar (View, Setup, Help) gives every feature a visible way in. Menus are shorter, and "..." marks each label that opens a dialog or a list.
- Settings pages have short sections, with rarely used rows folded away. Command lines and most paths are picked instead of typed. The bookmark editor opens on the few fields you need.
- Quick connect lists matching saved bookmarks as you type, and "Save" afterwards makes a bookmark at once. "Import bookmarks..." is in the list's "+" menu.
- The Welcome page shows the basic keys and has a "Reopen my tabs next time" check box.

SSH and connections
- When a shared connection drops, one Reconnect and one password bring back all its terminal panes in that window. "Reconnect all (N)" asks once for each place. The keys are Alt+R (reconnect) and Alt+E (edit and retry).
- PuTTY .ppk keys work wherever a key file is used, and "View keys..." shows your key files, agent keys and fingerprints.
- A failed connection says what to check next. A changed host key is trusted only by a mouse click.

Remote desktop
- RDP works with xrdp 0.9 (Debian 12, Ubuntu 22.04 and 24.04), and letters and symbols are typed correctly from other keyboards than the US one.
- VNC works over TLS with certificate pinning, and has "Send clipboard".
- A dead link ends as "Connection lost" and can be retried, also after the computer wakes from sleep.

Prod Shield
- An SSH tab to the same user, host and port as a Production bookmark is Production however you opened it. More dangerous commands ask first.

AI tools (MCP)
- New, and off until you turn it on in Settings > AI assistant > Advanced: an AI tool that starts "nekoterm --mcp" can read your open terminal panes and, with "Read + Act", open a bookmark or run a command after you allow it. Private tabs are never shown, saved passwords are never given out, and Production always asks. The status bar shows MCP while it is on, and stops it with one click.
- MCP servers that the AI panel uses keep running between calls instead of starting each time. A server can have its own working directory and environment, and a Restart button. "Resources" reads what a server offers, and "Insert into chat" puts a result in your message.

Crashes, sync and packages
- After a crash NekoTerm leaves a report without this computer's names, and offers to show it at the next start. Nothing is sent by itself.
- A password deleted on this computer is no longer pulled back from the sync file, and a damaged sync file is named as damaged.
- Linux packages (x64 and arm64) are back. The update check no longer offers a release that has no package for your computer.

## 0.2.2-rc.3

On top of 0.2.2-rc.2: AI tools can look at, and if you allow it work in, your open sessions. Windows and Linux packages; no macOS.

AI tools (MCP)
- New, and off until you turn it on in Settings > AI assistant > Advanced: an AI tool that starts "nekoterm --mcp" can see your open terminal panes. "Read-only" lets it read their output. "Read + Act" also lets it open a bookmark or run one command, and asks you each time.
- Extra switches, each off by default: read files over SFTP, list tunnels and found hosts, type into a pane, write or delete a file on the server, and refuse everything on Production hosts.
- Private tabs are never shown to the tool, a pane with Watch only on refuses actions, and a pane that asks for a password can be neither read nor typed into. Saved passwords and keys are never given out.
- For a host that is not Production you can choose "Allow for this session" (not for deleting a file). Production hosts and dangerous commands ask every time.
- While it is on, the status bar shows MCP. Click it to see what the tool did, remove a permission, or stop it at once.
- Without the switch, "nekoterm --mcp" still only lists saved bookmarks, profiles and quick commands, without passwords.

## 0.2.2-rc.2

Fixes from a third review of the whole program, on top of 0.2.2-rc.1: Reconnect, quick connect, remote desktop, Prod Shield, saved passwords and plainer words. Windows and Linux packages; no macOS.

Reconnect
- When a connection that several panes share drops, one Reconnect and one password bring back all its terminal panes in that window. Panes of one bookmark in one tab also come back together. Files panes and panes with a separate connection are left alone.
- "Reconnect all (N)" on restored tabs asks once for each place (host key, password, vault), and the other tabs of that place follow.
- The SSH password question has a "Keep for this tab until I close it" box, off by default. The password stays in memory for that tab only.
- The keys of a disconnected pane are now Alt+R (reconnect) and Alt+E (edit and retry). Enter still reconnects. A plain letter does nothing.
- A server that closes the connection before login is shown as "Server unreachable: closed before login", not "Connection lost".

Quick connect and bookmarks
- As you type, quick connect lists matching saved bookmarks first. A title typed in full, or the full address of exactly one bookmark, opens that bookmark with its saved password; its row is highlighted before you press Enter. If two bookmarks have the same title, it asks you to pick one.
- With Private ticked, quick connect does not list or open a bookmark, so nothing about the connection is saved.
- After a quick connect, "Save" on the "Save ... as a bookmark?" bar makes the bookmark at once. "Edit first..." opens the editor instead.
- "Save & Connect" with a typed password opens the master password question by itself when it is needed.
- The bookmark menu has one "Connect" row and a new "Environment label...". "Connect in new tab" shows only when that bookmark's ended tab is in front. "Open files as a pane" there is now "Open files" and opens the Server view.
- The list's "+" menu has "Import bookmarks...", which opens on the Import tab. The Menu button has "Import / export...".
- With no bookmarks yet, the sidebar says how many hosts are in your SSH config and offers to import them.
- A double-click on a host in the SSH Config list opens one connection, not two.
- Empty Theme, Font and Profile fields in the editor show the value they inherit and where it comes from.
- A tab opened with "nekoterm ssh host" splits to the same host, not to a local shell.

Files and sync
- The first time you click the Files icon over an SSH tab, it shows the server's files. If you used the file views before, they come back as you left them.
- A full disk is named in plain words, with "Remove partial file". A Files pane that is offline says how many transfers wait.
- A damaged sync file is named as damaged, and the Sync window's error is always visible.

Remote desktop
- RDP works with xrdp 0.9 (Debian 12, Ubuntu 22.04 and 24.04), which used to time out.
- RDP: letters and symbols that sit on another key than on a US keyboard (AZERTY, Dvorak, @ with AltGr) are typed correctly, also on xrdp. Characters such as ä or € still need a server that accepts them. Shift no longer stays down on the server after a symbol. The Menu key and the horizontal wheel are sent (RDP and VNC).
- RDP checks that the server can be reached before it asks for the password.
- A certificate from an unknown issuer shows its fingerprint and a "Trust and reconnect" button that works by mouse click only. The trust is for this tab; the bookmark is not changed. Expired, revoked and wrong-name certificates offer no trust.
- VNC has "Send clipboard", next to "Copy remote clipboard". The control strip wraps in a narrow window.
- After the computer wakes from sleep, an idle remote desktop tab first asks the server if it is still there, and ends only if there is no answer.

Prod Shield
- An SSH tab to the same user, host and port as a Production bookmark is Production however you opened it: quick connect, Recent, SSH Config or a typed address. Telnet, RDP and VNC tabs are not matched this way yet.
- More dangerous commands ask first (paths such as /usr/.., writing to a disk, docker and redis bulk deletes and others), and so does multi-line text from an input method.
- The Production line in a narrow Files panel wraps instead of being cut off.

Words and layout
- More consistent words: "data folder", "group", "Private tab", "separate connection", "Remove". Messages that send you to Settings name the page as it is written there. The logging mark is LOG.
- When the system keychain does not answer, the message is one short line.
- "Shared connection reused." goes away after 5 seconds, and drop-down lists open right under their field.

## 0.2.2-rc.1

Quieter menus, shorter Settings and editor, one way into each thing, PuTTY keys, VNC over TLS and crash reports, on top of 0.2.1. Windows and Linux packages; no macOS.

Packages and updates
- Linux packages (x64 and arm64) now come from the Forgejo build and the release machine. There is no macOS package.
- The update check no longer offers a newer release that has no package for your computer. A manual check says so; automatic checks stay quiet.

Getting started
- The Welcome page has a Basics panel with Copy, Paste, Find and Split and the keys they use now, and a "Reopen my tabs next time" check box.

Menus and ways in
- A new Menu button on the tab bar has three groups: View, Setup and Help. Features that only had a shortcut now have a visible way in.
- A More button at the end of the side toolbar opens AI assistant, Widgets, Fleet diff and "Move side toolbar...". The tab bar has a Split button. The tab bar's sidebar button and Quick commands icon are gone; the side toolbar, Ctrl+Shift+B and the palette do the same.
- "Files" now always means the side panel's Server view, from the toolbar button, Ctrl+Shift+Y, the terminal menu and a bookmark's "Open files". The in-tab browser is "Open files as a pane". The transfers list is "Transfer history".
- The terminal menu and tab menu are shorter, with lists that have a back row (Pane..., Output and recording..., Session..., Move tab...). No menu has more than 12 rows. "Observe" is now "Watch only", and "..." marks every label that opens a dialog or a list.
- Delete and Remove questions that you asked for start on their action. Questions about Production, a changed host key, the password vault and "Discard changes?" still start on Cancel.

Settings
- Keybindings are grouped in folds by area. Long pages (Terminal, Connections, Security, Updates and sync) have short topic sections and one Advanced fold. Search opens the fold of a hit. Rarely used rows on Window, Background, Connections and Terminal are in "More: ..." folds, and the theme editor has a colour picker.
- Settings no longer asks you to type command lines or most paths. The default shell is a drop-down with Browse..., argument lists are edited one item per row, long text opens in its own window with Edit..., and log folder, AWS profile and region and colours are picked.
- Each section says "Synced" or "This computer only" once. Rows whose change does not reach open tabs say "New tabs only" or "New connections only".
- On Windows, shell and MCP arguments keep backslashes, so C:\Users\me\x.ps1 is no longer stored as C:Usersmex.ps1. Arguments saved before this fix may need to be typed again. Program names with a dot, such as python3.11, are now found.

Bookmark editor
- SSH bookmarks open on Title, Type, Host, Port, User name and one "Log in with" choice. Details, Appearance, Session log and Advanced are folded, each with a one-line summary.
- Switching "Log in with" to a choice that does not use a typed password clears what you typed and says so. Local bookmark arguments are edited one per row.

SSH and connections
- PuTTY .ppk keys (v2 and v3) work wherever a key file is used. An encrypted .ppk asks for its passphrase. Settings > Security > SSH keys has "View keys..." with the key files and agent keys, their fingerprints and "Copy public key".
- A failed connection says what to check next, and a bare C no longer closes a disconnected pane (Close is a button). A link that died during key login is "Connection lost" and is retried, and a refused password is never retried on its own.
- Host-key questions say in plain words what a fingerprint is. Cancel is the default, and a changed key is trusted only by a mouse click on "Trust new key".
- A bad Port in ssh_config gives a warning naming the file and line, and that host fails to connect instead of using 22. Include reads only regular files up to 1 MiB.
- With 2 or more dead SSH tabs after a restore, each card offers "Reconnect all (N)". "Shared connection reused." shows once per connection, and after you choose "Open tmux session as tabs" NekoTerm does not ask again whether to use native tabs.

Terminal
- Clear scrollback and "Save output as text..." are in the terminal menu's "Output and recording..." list, the command palette, Keybindings and the toolbar editor. The saved file holds what was on screen, including echoed secrets.
- AltGr characters on Windows layouts such as Italian, Swiss, Belgian and US-International are typed instead of sent as control codes.

Remote desktop
- VNC works over TLS (VeNCrypt) with certificate pinning. The bookmark editor has a VNC user name and the "Require TLS, accept self-signed certificates" box, and the session strip shows the security in use.
- RDP types characters that are not on the US layout, and says once when the server cannot type one. Small wheel and touchpad steps add up to whole notches.
- A dead RDP or VNC link ends as "Connection lost" (can be retried) after about a minute of silence.

Prod Shield
- Keys that send Enter (Ctrl+Enter, Alt+Enter, Ctrl+O and others) are checked too, also on broadcast, and more rules were added (eval, pipes into a shell, UPDATE without WHERE and more).
- In full-screen programs the badge reads "PROD limited", because commands are not checked there. A line that was cut asks "Run this line?", and so does a line the pane cannot read yet after history or cursor keys.

Sync and saved passwords
- A password deleted on this computer is no longer pulled back from the shared file. The Sync preview says how many passwords deleted here are still in the shared file.

Crashes and layout
- After a crash NekoTerm leaves crash-report.txt in the data folder, with this computer's names removed. The next start shows a toast with "Report", and Report a problem has a "Last crash" section with "Delete crash report".
- On Linux (X11), closing a window with its title-bar button no longer crashes the program.
- Layout fixes: a closed fold's summary ends with an ellipsis, the theme preview caption has its own row, a docked pane header no longer draws over the next pane, empty Transfer history shows one message, and "Deleted 1 item." counts what you picked.

## 0.2.1

Appearance polish, tab docking, an optional pack of background pictures, and many places where NekoTerm now says what it does instead of acting quietly, on top of 0.2.0. The release candidates (0.2.1-rc.1 to rc.7) list every change.

Looks
- Settings > Background offers three Look tiles (Solid, Translucent, Image), a Window tint with a colour picker, and an optional pack of 20 background pictures. The pictures are not part of the install: each one is downloaded from the release only when you click it and is checked against the release signature first.
- SSH, telnet and serial tabs follow the window opacity, and so do coloured cell backgrounds such as tmux's status line. Window opacity and the opacity of the tab bar, sidebar and toolbar go down to 10%.
- Notice panes, toasts, menus, dialogs and the Welcome page share one look; the keyboard focus ring shows only after you use the keyboard; pane dividers are thin see-through lines.

Tabs and panes
- Dragging a tab into the window splits it with another tab, and "Split right with tab..." does the same without dragging. A pane dragged back onto the tab bar becomes a tab again. Docked tabs keep their names.
- Context menus show every row when the window has room.
- An update restart with "Restore last session" on reopens the whole last session, split panes included.

Sync and saved passwords
- Auto-sync pauses with "Needs review" instead of applying deletions or risky changes from another computer, and its results stay visible. Settings rows say whether they are "Synced" or "This computer only". Compare & Sync skips a copy whose destination changed after the scan.
- Settings > Quick commands follows changes from sync, imports and other windows, and does not save over a command that changed somewhere else.
- After switching saved passwords to the encrypted vault, the keychain copies are removed when they are no longer needed, and Settings > Security lists anything that could not be removed yet.

Remote desktop and connections
- Settings > Security lists pinned remote desktop certificates, and "Trust and reconnect" pins only the certificate you reviewed. The connection shows "NLA" or "TLS only". A key release the server refused is sent again.
- Reconnecting a pane that shares an SSH connection says so and names port forwards that will not come back. NekoTerm says when ssh_config adds a host key, and Test connection no longer writes known_hosts.
- Remote edits stay open over an automatic reconnect, and the Production lock is checked again before an edited file is uploaded.

Notices
- AI panel: with the key taken from an environment variable that is not set, nothing is sent and the message names the variable.
- Problems that last, such as a failed write at quit, keychain copies waiting to be removed or tabs that could not start in their folder, stay as a notice until they end or you close it.

## 0.2.1-rc.7

Sync, saved passwords, transfers and notices say more of what they do, on top of 0.2.1-rc.6.

- Auto-sync no longer applies, unattended, deletions or risky changes from another computer (such as a bookmark that now uses a ProxyCommand, a local shell, startup input or another host), or a first run against a sync file it has not seen before. It pauses with "Needs review" and a toast with Open Sync.
- Auto-sync results stay visible: a run that deleted items or raised warnings keeps a note in the status line and badge, the badge reads "Sync paused" while the Sync window is open, and Settings "Last synced" is always current. Conflicts name the fields that differ, and deleting a profile names the bookmarks that lose it.
- Settings rows say whether they are "Synced" or "This computer only" (pages without rows carry one note instead).
- Compare & Sync skips a copy whose destination changed after the scan ("Skipped (changed since the scan)"), shows how old the scan is, and rescans before Apply when the result is more than 5 minutes old.
- Settings > Quick commands follows changes from sync, imports and other windows, and does not save over a command that changed somewhere else; it offers to load the stored version instead.
- Updating a discovered host's address says how many saved passwords will be forgotten and removes them from the keychain. A bookmark edit that drops a saved secret also removes its keychain copy after a switch to the vault.
- Edit on Production: a confirmation counts only while that Production lock stays on. If the lock went off and on again, the next save asks again.
- The mouse wheel scrolls through history on a pane whose program ended while it was using the mouse.
- AI panel: with the key taken from an environment variable that is not set, nothing is sent and the message names the variable. The prompt of a failed turn is kept as "Not sent" when you have already typed something new. The transcript says when the terminal context was cut and that it went with that message only, a provider change names the endpoint, and MCP output names its server and tool.
- The note that a saved secret was left in the other password storage now covers jump hosts and proxy passwords, and is shown again after another storage switch.
- Remote desktop shows "NLA" or "TLS only", and says once when a server that used NLA now offers only TLS.
- A settings reload that fails is retried once and then warned about.
- Sidebar: Move up and Move down are disabled while the list is sorted, filtered or searched, clearing Recent reaches every window, a failed search says so, and so does a search that stopped at 500 matches. Closing the filter bar resets the sort.
- A docked tab's name moves with its pane to another window and comes back with a restored session.
- Serial: in-band transfers take care on a line with fewer than 8 data bits, and baud, DTR and RTS changed on the serial bar are kept over a reconnect, marked "(changed)".
- In-band transfers: a partly failed transfer is Failed in both the strip and History, and failure and warning banners stay until dismissed (Esc dismisses them).
- Problems that last (a failed write at quit, keychain copies waiting to be removed, tabs that could not start in their folder, failed transfer history writes) stay as a notice until they end or you close it.
- SSH: bookmark environment variables the server refuses are named in a notice. Dropped clipboard writes from programs (OSC 52), discarded queued uploads and lost tmux output are named too.
- Smaller fixes: the file browser picks up a renamed bookmark, an unreadable SSH config says so, the Notes card says when typed or pasted text was cut, the Widgets fleet card says which numbers are this window's, layouts that cannot be read are reported, a backdrop that may not show is noted, and a failed settings fix-up after an import is reported.

## 0.2.1-rc.6

NekoTerm now says what it does in places where it used to act quietly, on top of 0.2.1-rc.5.

- Remote desktop: "Trust and reconnect" pins the new certificate only when the reconnect goes to the host you reviewed, and only if the stored pin has not changed since the review opened.
- Settings > Security lists the pinned remote desktop certificates, with Copy and Forget. A new pin is announced once, the TLS chip reads "Pinned certificate" with the fingerprint in its tooltip, and a stored pin that cannot be used has its own message with a button to the list.
- Remote desktop: a key release the server refused is sent again, so Shift or Ctrl no longer stays held on the server.
- Host discovery: Connect on an EC2 instance whose saved bookmark still has its old address asks first, with "Update and connect" and "Connect to the saved address".
- Reconnect on a pane that shares its SSH connection says it rejoins that connection and offers "Use a separate connection". When the last user of a connection reconnects, the question names the port forwards that will not come back, and after the reconnect the pane says once which forwards did not return.
- When ssh_config's StrictHostKeyChecking adds a host key, NekoTerm says so. Test connection in the bookmark editor no longer writes known_hosts.
- When a tab cannot start in its saved folder, the pane says which folder was dropped.
- Edit in local editor: when the Production SFTP lock turns on during an edit, the next save waits and asks before it uploads. Overwriting a changed file on Production needs the "Allow overwriting on Production" box.
- Remote edits stay open while an automatic reconnect is waiting, and continue after it. A second edit of the same file from another file browser is refused.
- Remote-edit files kept after a connection or window goes away have a note saying where they came from, and you are always told about them, also after a window close or a quit. The edits bar lists files with a conflict or not uploaded first, and tells "Upload interrupted (may have reached the server)" from "Not uploaded".
- An update restart with "Restore last session" on reopens the whole last session, windows and split panes included, and adds only tabs it is missing.
- If saving the session or the update restart file fails at quit, the next start says so. Restore notices name the tabs that were left out.
- Settings > Quick commands follows changes from sync, imports and other windows, and does not save over a command that changed somewhere else.
- After switching saved passwords to the encrypted vault, deleting a bookmark also removes its keychain copy. If the keychain cannot be reached, Settings > Security lists what is left under Saved passwords, with Retry and "Forget these". A sync that cannot put keychain passwords back now says so.
- Settings and the bookmark editor say where a saved password is after a storage switch.
- Tab docking: one rule decides which tabs can be split together, and tabs that cannot are shown with the reason. A docked tab keeps its name and gets it back when it is split out again.
- Settings > Background says whether a status comes from the global settings or from this tab's profile, shows whether a profile's pack picture is downloaded, and Windows' own transparency setting being off is named.
- Closing Settings during a background picture download says the download stopped. New pictures reach every window, each window's sidebar uses its own see-through level, and a connecting SSH, telnet or serial pane is filled with the window tint.
- Checkboxes in Settings and the editors no longer lose a quick second click.
- Download banners for in-band receive offer to remove unfinished download files.

## 0.2.1-rc.5

Tab dragging and the tab menu fixed, and lighter pane dividers, on top of 0.2.1-rc.4.

- Dragging a tab into the window now splits it with another tab. Drop it on a side of the terminal area and it goes beside the tab that was shown before; the lit zone shows the dragged tab's name. A tab opens in a new window only when it is dropped outside the window.
- "Split right with tab..." in a tab's right-click menu and in the command palette puts a tab beside another without dragging. With one other tab it goes there at once; with several, a list asks which, and shows each tab's place on the tab bar so tabs with the same name can be told apart.
- A pane dragged by its header onto the empty end of the tab bar, or onto its own tab, becomes a tab again.
- Context menus show every row when the window has room. The tab menu used to cut off "Close tab" and the rows under it.
- The lines between panes are thin see-through hairlines instead of solid bars, and the sidebars have a soft light edge and shadow instead of a line. The grab area is as wide as before, and the line lights up while pointed at.

## 0.2.1-rc.4

An optional pack of background pictures and lower opacity limits, on top of 0.2.1-rc.3.

- Settings > Background has a Background pack row under Picture: 20 pictures made for NekoTerm, shown as small previews. They are not part of the install. Click one to download it from this release, and it is used as soon as it arrives. Download all fetches every picture, Cancel stops, and Remove downloaded deletes them again. Nothing is downloaded without a click.
- Each picture is checked against the release signature before it is used. A failed or cancelled download leaves nothing behind.
- The window opacity and the opacity of the tab bar, sidebar and toolbar both go down to 10% (before: 30% and 60%). The sidebar row still warns when its text may be hard to read over a bright window.

## 0.2.1-rc.3

A window tint for the see-through window, on top of 0.2.1-rc.2.

- Settings > Background has a Window tint row for the Translucent look and wherever "Behind the window" is shown. Pick a colour with the picker (a colour square and hue strip, the theme colour and twelve swatches) or type it as #rrggbb; Theme colour, or an empty field, goes back to the theme's background. The preview at the top of the page shows the tint.
- The tint fills the see-through terminal and its plain cells. Coloured cells keep their own colour, and minimum contrast measures text against the tint. Solid windows and pictures keep the theme colour.
- The picker scrolls into view when it opens.

## 0.2.1-rc.2

Fixes for see-through looks and notice panes, on top of 0.2.1-rc.1.

- SSH, telnet and serial tabs follow the window opacity. Before, they stayed solid in a see-through window.
- Coloured cell backgrounds, such as tmux panes, are drawn as one layer at the window opacity, so they no longer look solid. Text on them is measured against the colour shown and stays readable at low opacity.
- Notice cards, such as the Reconnect card, grow with their text, so the buttons stay inside the card when the text wraps.
- Settings: "Apply theme" sits in the row with Close.

## 0.2.1-rc.1

Appearance polish and fixes for see-through looks, on top of 0.2.0.

Looks
- Settings > Background offers three Look tiles: Solid, Translucent and Image. One "Behind the window" choice picks Blur, Wallpaper tint or None.
- The opacity of the tab bar, sidebar and toolbar goes no lower than 60%, so their text stays readable. A setting below 60 from an older version is kept and shown at 60.
- Coloured cell backgrounds that a program sets, such as tmux's status line, follow the window opacity instead of staying solid. Selection, marks and the cursor stay solid.
- On Windows, the system's own Minimize, Maximize and Close buttons no longer show through a see-through tab bar next to NekoTerm's.

Polish
- The Welcome, What's new and other notice panes follow the window's look instead of a solid fill. Welcome is one centred column of cards; each card is a button showing its shortcut, and Tab moves between them.
- The keyboard focus ring is calmer and shows only after you use the keyboard, not after a mouse click.
- Toasts, menus, tooltips, the command palette and dialogs share one floating look: an opaque fill, a thin edge, rounded corners and a soft shadow.
- Corners and text sizes follow one scale across all screens.
- Dialogs, menus and toasts fade in briefly. There is no motion when Windows' animation effects are turned off.
## 0.2.0

Second release of NekoTerm. Compared with 0.1.1 it adds RDP with NLA, clipboard and resize, tmux sessions as tabs, Fleet Diff for broadcast typing, file previews over SFTP, hardware security keys and host discovery, along with a round of security and reliability fixes. The release candidates (0.2.0-rc.1 to rc.6) list every change.

RDP
- Network Level Authentication (CredSSP with NTLMv2) next to TLS-only, two-way text clipboard (Off, Manual or Bidirectional), and the remote desktop resizes with the pane.
- With "accept self-signed" on, the server's certificate is pinned the first time you connect. A later connect with a different certificate is refused before any password is sent; the message shows both fingerprints and offers to trust the new one.
- Works against xrdp: the logon is accepted, the screen arrives and draws cleanly (24 bpp), and on Windows Shift, Ctrl, Alt and symbols reach the server. Only xrdp was tried; no Windows RDP server.

tmux sessions as tabs
- "Open tmux session as tabs" (palette, tab menu and terminal menu) attaches a tmux session over local or SSH. The session is one tab marked "tmux" with its window count; a second row shows its windows.
- Renames, new windows, closed windows and reorders on either side show on the other. Closing or quitting detaches tmux and leaves the session running on the server.

Broadcast typing and Fleet Diff
- Fleet Diff compares the output of a broadcast command across panes, groups hosts that agree and marks the ones that differ.

Files
- Press Space on a remote file to preview text, code, JSON, hex or images without writing a temporary file.
- Remote edit never throws away a save the server did not get, and save-back asks before overwriting a file that changed on the server. Folder sync re-checks each file before deleting it.

Connections
- FIDO2 security keys (sk-ssh-ed25519, sk-ecdsa) through the SSH agent, with a prompt to touch the key.
- Discover hosts: Tailscale peers, local VMs (WSL, Multipass, Lima) and, if you turn it on, AWS EC2 and SSM instances. The tab bar's "+" menu holds new tabs, your shells, Quick connect, Containers, Discover hosts and saved layouts.

Security and saved passwords
- Prod Shield sees destructive commands hidden behind shell syntax (after "&", inside "( )", "$( )" and backticks, behind keywords, redirections and wrappers).
- Clipboard writes from the server only come from the focused pane of the shown tab; an unfinished escape sequence from the server is dropped after 2 MiB.
- The Saved passwords window says where passwords are kept and offers to switch to the encrypted vault. Locking the vault always wins over an unlock or password change in progress.
- Sync never overwrites a saved password silently: when both sides changed it, you are asked.
- known_hosts handling, key login limits and "partial success" loops are fixed; a misbehaving SSH server can no longer use unbounded memory.

Other
- When a connection drops or a certificate does not match, the bar at the bottom of the pane gives one short line with its buttons; the full reason is under Details.
- Restores and update restarts say how many tabs were left out and why; restored remote tabs come back as Reconnect placeholders.
- Many fixes for state that could go stale: windows, panels, toolbar, transfers and settings now agree across windows.

## 0.2.0-rc.6

Security and reliability fixes from a bug scrub, fixes found by new formal models and model-based tests, and fixes for state that could go stale, on top of 0.2.0-rc.5.

Security
- RDP: with "accept self-signed" on, the server's certificate is pinned the first time you connect. A later connect with a different certificate is refused before any password is sent, and the message shows the old and new fingerprints.
- Prod Shield sees destructive commands hidden behind shell syntax: after "&", inside "( )", "$( )" and backticks, behind keywords such as "if" or "time", behind redirections, and in more inline shells and wrappers ("bash -ec", "su -c", xargs, setsid, busybox and others). "rm -rf $HOME/" is treated like "rm -rf ~/". A command nested too deep to inspect is blocked when it names a guarded command.
- An unfinished escape sequence (OSC) from the server can no longer grow without limit; it is dropped after 2 MiB.
- Clipboard writes from the server (OSC 52) are applied only from the focused pane of the shown tab in the active window. When writes come too fast, the newest one is kept.
- The MCP server no longer returns the text of quick commands, which can hold a secret.
- Quick-connect history no longer keeps a password that contains "/".
- The database and its side files, and session log files on Windows, are readable by you only.
- Dependencies with security advisories were updated (p521, serde_json).

Saved passwords and the vault
- The Saved passwords window names where passwords are kept (Credential Manager on Windows, the keychain on macOS, the keyring on Linux), how portable they are, and offers "Use a master password instead..." to switch to the encrypted vault. Settings > Security describes the selected storage in one line.
- After switching to the vault in Settings, the Saved passwords window and connections use the vault at once, without a restart.
- Locking the vault while it is unlocking, being set up or changing its password now wins: the vault stays locked. A password change on a locked vault re-keys it and leaves it locked, and says so.
- One unreadable vault entry no longer blocks a master password change; the damaged entries are named.
- The weak password hint names 8 characters as the minimum and 12 as safer.
- Typing "vault" in the command palette finds the saved passwords manager ("Saved passwords (vault)").
- Sync: each saved password is compared with its value at the last sync that included passwords. When only one side changed it, that side wins; when both changed it, or there is no earlier record and the values differ, you are asked. A password is never overwritten silently.

SSH
- known_hosts: one line with bytes that are not UTF-8 no longer refuses every host, and lines that are not changed keep their bytes. A UTF-16 known_hosts file is refused with a message instead of being read as empty.
- With "accept-new", a host that offers a new key type while another type is already recorded asks first.
- A server that keeps answering "partial success" no longer prompts forever. Only a real wrong passphrase asks for the passphrase again; other key errors skip the key with the real reason.
- When the 5-key limit stops key attempts, the login error says so.
- The SSH flow queue is bounded and window credit is sent from its own task, so a misbehaving server cannot use unbounded memory or stall reading.

Remote edit, file transfers and folder sync
- Remote edit never throws away a save the server did not get. When the connection drops or the pane, window or target closes, unsent files are kept in an "edit-kept" folder and the message offers "Open folder". When the connection returns, they are uploaded again. "Stop editing" asks when something is unsent. Each file in the "Editing locally" bar shows whether it was uploaded.
- Save-back always compares the content with the server, so a change on the server is never overwritten without a question. A file that changes on the server while it downloads is refused.
- A "changed on the server" question closed by a reconnect is asked again. A file that cannot be read shows "could not read the file". An upload that failed after the file landed no longer causes a false "changed on the server". A double click on Overwrite answers once.
- Folder sync re-checks each file right before deleting it, and leaves alone anything that changed since the scan.
- Downloads into a Windows path longer than 260 characters finish. COM0 and LPT0 are treated as reserved names everywhere.
- In-band transfers (ZMODEM, XMODEM, YMODEM) recover from lost replies and damaged frames on lossy links. A ZMODEM batch no longer waits 5 seconds before every file after the first. A ZMODEM file that ends before its announced size is reported as failed. After one unanswered name-collision question, the rest of the batch is skipped instead of each file waiting again.
- Quit asks about unfinished in-band transfers, whatever "confirm on close" says.

tmux sessions as tabs
- A tmux window closed on the host (kill-window, or its shell exiting) loses its tab.
- Restarting for an update keeps tmux sessions. The active tab is restored when a tmux window was shown.
- Closing a background session entry keeps the tab you were on.
- A tmux window tab cannot be duplicated or saved as a layout; the menu says why.
- Tab numbers, the tab picker, the Widgets panel and window titles count a tmux session as one tab. The status bar and Fleet Diff say "tmux@host" for a tmux pane.
- One name per tmux window and session: a rename on either side shows on the other, and a window that tmux no longer lists is closed locally (never killed on the server).

Tabs, restore and lists
- A split of a shell-list, container or discovered-host tab opens the same target, not the default shell. If the target is gone, nothing opens and a message says why.
- Connect on a discovered host that is saved as a bookmark opens that bookmark with its settings. Reconnect keeps a discovered host's label.
- Restores and update restarts say how many tabs were left out and why. Container and discovery lists cut at 512 say so, a failed provider is named, and lists show when they were listed.
- A shell-list tab keeps its working folder when restored. A folder on a network path that does not answer no longer freezes the window.
- Every settings check box flips the value as it is at the click.

Other fixes
- A command-line argument that is not valid Unicode no longer crashes the app; it is reported and ignored.
- A session log that rotates while another session opens the same name no longer fails.
- Native import skips items with unsafe ids, SSH-config import into a new group leaves nothing behind when it fails, and import files are capped at 64 MiB.
- Linux and macOS: a failed update starts the old version again.

## 0.2.0-rc.5

Fixes and additions for tmux sessions as tabs, on top of 0.2.0-rc.4.

tmux sessions as tabs
- A session's tab is titled "tmux@<host>". When two sessions of the same host are shown, each title also names its session.
- Renaming a tmux window or session renames it in tmux: double-click a window in the second row (or Overview for the session), use the window's right-click menu ("Rename tmux window", "Close tmux window"), the session tab's "Rename tmux session", or the "Rename tab" action. A window renamed to nothing is named after its program again. Renames made in tmux show in NekoTerm as before.
- The coloured strip along the top of a session's tab and its second row is replaced by an earmark, a small folded corner at the top left in the session's colour, on the session tab and on each item of the second row.
- The second row follows "swap-window" and other reorders made in tmux, within about a second (tmux 3.2 or later).
- After attaching, opening a window with "+" or attaching again, the cursor is no longer one column left of where tmux has it.
- A window opened with "+" gets the size of the view at once instead of starting at 80x24 until it is shown again.
- The session card of a short gateway pane stays inside its pane and scrolls, instead of drawing over the pane above.
- A session tab with an activity dot keeps room for its title in a narrow window.
- Closing a tab, pane or window, or quitting, with tmux attached says tmux is detached and its session keeps running on the server, instead of counting it among the sessions that closing ends.

## 0.2.0-rc.4

tmux sessions as tabs, and many fixes for state that could go stale, on top of 0.2.0-rc.3.

tmux sessions as tabs
- New action "Open tmux session as tabs", in the command palette, the tab's right-click menu and the terminal's right-click menu. It starts or attaches the tmux session "main" in the current local or SSH tab. It is refused, with a message, when the tab is busy, already in tmux, or cannot use tmux.
- A tmux session is one tab in the tab bar, titled with the session and host and marked "tmux" with its window count. While it is selected, a second row shows Overview, the session's windows and "+" for a new window. A coloured strip ties the two rows together.
- Next and previous tab, the tab number keys, Move tab and the Close other tabs entries count a session as one tab. New actions "Next tmux window" and "Previous tmux window" step through the second row (no default keys).
- A large paste into a tmux pane is queued and sent in order instead of being lost, and errors from tmux (split, close, new window) are shown.
- Telnet and serial tabs no longer freeze when they receive a tmux start sequence.
- A tab that hosts a tmux session cannot be moved to another window; detach tmux first.

Files and bookmarks
- The file preview says "Changed since opened" and offers Reload when the file changed after it was opened.
- What the Files icon brings back, and a widened side's width, are kept after a restart and shared with new windows.
- The left panel layout is one for the app; every window follows it.
- Moving a tab to another window takes its Files places, docked browsers and queued uploads along.
- A failed transfer row that is being cleared can no longer be retried or cleared a second time before its partial files are gone.
- Closing a folder that a search opened now closes it visibly; clearing the search brings back your own open folders.
- The "+" in the bookmarks panel says which folder a new bookmark goes to.
- Import marks bookmarks for a place you have already saved.
- Host discovery shows "Saved as" for hosts you have already saved, and names the AWS profile and region it used.

Connections
- Restored container, discovered-host and shell-list tabs come back as a notice with Reconnect, which opens them the same way again.
- Container shells attach with the context and name they were listed with.
- A security-key touch marks its tab and pane like other questions, and touches for several connections take turns, each with its own full time.
- RDP: an edited retry to another host drops the accepted certificate, the typed password and two-way clipboard; to the same host they are kept. The domain typed as DOMAIN\user is kept. Auto-resize, View-only and Scale are kept across reconnect, and a server without a usable resize channel connects without dynamic resize.
- Programs NekoTerm starts (discovery, containers, the updater, editors and others) no longer see the AI API key.

Other fixes
- The AI chat sends earlier messages only to the provider they were written for, and says so after a provider change. Terminal context is sent only with the current message, and a Private pane no longer turns attach off for good.
- Fleet Diff: a stopped broadcast no longer leaves rows waiting forever; they say no end was reported.
- Restored windows fit the display they open on, and a new window opens on the same display as the one it came from.
- Toolbar changes show once they are stored, in every window.
- Settings notes when the default profile overrides a row.
- Welcome and What's new wait for the settings store when it opens late.

## 0.2.0-rc.3

Fewer buttons, and UI polish on top of 0.2.0-rc.1 (0.2.0-rc.2 was prepared but not published; its changes are here).

Fewer buttons
- The tab bar has one "+" instead of "+" and a separate arrow. A click opens one menu: New tab (your default shell, selected, so "+" then Enter opens a plain tab), your other shells and WSL distributions, Quick connect, Containers, Discover hosts (Tailscale, cloud, VMs), and saved layouts. The new-tab key still opens a shell straight away.
- The bookmarks panel is back to a search box and one "+". The filter button sits inside the search box and lights up while a filter or sort is on; "+" offers New bookmark and New group. Quick connect, Containers and Discover hosts moved to the tab bar's "+" menu (the palette and their keys work as before).

Polish
- Sized the Setup Shell Integration button naturally inside the Fleet Diff drawer instead of stretching across the full panel width.

## 0.2.0-rc.1

First release candidate for v0.2.0: full RDP NLA/clipboard/resize, Live Broadcast Fleet Diff, native tmux -CC control mode, SFTP inline quick-preview, FIDO2 hardware security keys, and dynamic host discovery.

RDP security, clipboard, and dynamic resize
- Native pure-Rust CredSSP/NLA authentication (NTLMv2 with MIC and channel bindings, refusing NTLMv1 and weak ciphers) alongside TLS-only mode.
- Bidirectional text clipboard synchronization (CLIPRDR) with Off, Manual, and Bidirectional modes; Private tabs clamp to Manual and View-Only blocks outbound clipboard.
- Dynamic desktop resize (DisplayControl DVC) with debounced resize requests and clean Deactivation-Reactivation handling.

Live Broadcast Fleet Diff
- Captures OSC 133 command output across broadcast panes, normalizes timestamps, IPs, hostnames, and whitespace, clusters identical hosts into a majority baseline, and highlights outlier panes with OUTLIER pills.
- Resizable bottom Fleet Diff drawer with unified diff and raw output views, normalization toggles, Broadcast Bar live pill, and three-layer hidden-input and Private-pane redaction.

Native tmux -CC control mode
- Pure-Rust tmux control-mode engine and native workspace integration: remote tmux windows open as native tabs and split panes with tmux 3.2+ flow control, initial scrollback hydration, debounced resize, and graceful detach on close.
- Machine-local tmux control mode setting (Off, Ask, or Auto, defaulting to Ask) on Settings > Terminal, gateway tab isolation while active, and automatic Prod Shield environment and Private inheritance.

SFTP inline quick-preview
- Press Space (or click Preview) on a remote file in the Files pane to inspect text, syntax-highlighted source code, pretty-printed JSON, hex dumps, or raster images inline with zero temporary files on disk.
- Bounded in-memory reads (256 KiB text, 4 MiB images, 10 s timeout) with symlink-safe regular-file checks and full Private and Prod-Lock read-only support.

FIDO2 hardware security keys
- Supports sk-ssh-ed25519 and sk-ecdsa hardware security keys through the SSH agent, with a live physical-touch callout banner and a 60-second touch window that pauses connect timeouts.
- Bookmark editor inspects selected key files off-thread to show a FIDO2 security key badge and warn if offering keys from the SSH agent is disabled.

Dynamic host discovery
- Discover Hosts dialog (sidebar button and Command Palette) queries Tailscale peers, local VMs (WSL, Multipass, Lima), and strictly opt-in AWS EC2 and SSM instances for one-click connect or bookmark creation.
- Four machine-local discovery toggles and AWS profile/region controls on Settings > Connections (never imported or exported).

## 0.1.1

Safety and switching release for NekoTerm: active Production guardrails, previewed competitor importers, first-run onboarding, and v0.1.0 follow-ups.

Prod Shield
- Pre-Enter command firewall on Production-tagged panes (and broadcasts targeting Production panes) with danger-grace confirmation, safe bypass at password prompts and alternate-screen programs, custom rule patterns, and multiline paste, Quick Commands, toolbar, and AI gating.
- Observe Mode read-only pane lock (Ctrl+Shift+F9, clickable OBSERVE badge, and pane/context menus) that persists across reconnects and blocks typing, IME, paste, broadcast, mouse reporting, alt-screen scroll arrows, file drops, in-band transfers, and serial line controls.
- Cross-environment broadcast guard (Confirm, Block, or Off) that warns or stops when mixing Production and non-Production panes, fails closed on live label changes, and adds per-pane broadcast opt-out (pane header menu and NO BCAST pill).
- SFTP Prod-Lock with a PROD LOCK badge, typed DELETE confirmation for remote deletes and mirror-deletes, explicit per-file arming for remote overwrites (never auto-cached), and an edit-in-local-editor warning.

Competitor importers
- Previewed, non-destructive bookmark and theme importers for PuTTY (.reg exports and live Windows Registry sessions), MobaXterm (.mxtsessions), Tabby (config.yaml), Electerm (JSON), and Windows Terminal (settings.json).
- Plaintext passwords and inline private keys are never imported, repeat imports preserve Skip/Overwrite/Duplicate matching, and Settings > Themes supports transactional multi-theme imports.

Onboarding and follow-ups
- First-run Welcome tab on fresh installs with quick links to Quick Connect, Import, Appearance settings, Shell integration setup, and a new local terminal.
- sftp:// deep-link support (confirmed before opening in Files mode, with OS URL-handler registration on Linux, Windows, and macOS).
- Telnet connect-timeout and TCP keepalive fields in the bookmark editor.
- Keyboard navigation across docked left, bottom, and right panel views and tabs (Ctrl+Shift+F11/F12, Ctrl+Shift+F10, Ctrl+Alt+Shift+PageUp/PageDown), including focusable History/Transfers panel rows.

## 0.1.0

First official release of NekoTerm, a native, GPU-rendered terminal and remote-access client written in Rust.

Terminal
- Local shells on PTY (Unix) and ConPTY (Windows) with 16/256/truecolor, CJK and combining characters, configurable font ligatures, and Kitty keyboard protocol support.
- Inline graphics (Kitty graphics, Sixel, iTerm2), OSC 133 command marks (clickable output blocks, sticky prompt, duration badges, prompt jump), and asciinema .cast recording and export.
- Scrollback regex search, per-pane font zoom, clickable OSC 8 and plain URLs, write-only-by-default OSC 52 clipboard, in-app OSC 9/777/99 notifications, and keyword highlight and trigger rules.

SSH and remote access
- Post-quantum key exchange, password/key/agent/keyboard-interactive login, SSH connection sharing across splits and Files views, opt-in agent and X11 forwarding with host-key-bound consent, and a live Tunnels manager for local, remote, and dynamic port forwards.
- Jump hosts, SOCKS5/HTTP proxies, ProxyCommand, known_hosts manager, ~/.ssh/config discovery and import, built-in SSH keygen and ssh-copy-id, opt-in remote resource monitor bar, and Docker/Kubernetes container shell discovery.
- Telnet (with login automation) and Serial tabs, session logging (password-prompt redaction and rotation), plus native pure-Rust RDP (TLS-only) and VNC panes.

Files and transfers
- Dockable dual-pane Files and SFTP browser (This computer, Server, History) with per-terminal remote folder memory, Follow terminal folder, directory compare and sync, pinned remote folders, edit-in-local-editor, chmod, and drag-and-drop onto terminal panes.
- Cross-restart SFTP resume ledger, safe temporary-file publishing, and in-band ZMODEM, XMODEM, YMODEM, and trzsz file transfers.

Workspace and appearance
- Dockable view rail (left, right, top, bottom edge, or floating window), left/right/bottom docks and own-window views, tiled and floating split panes with drag-to-rearrange, arrange presets, snap zones, and unfocused pane dimming.
- Custom title bar with tab strip (including Windows 11 Snap Layouts) or system title bar, customizable global toolbar with drag-and-drop editing and widgets, saved workspace layouts, multi-window support with tab tear-off, cross-window broadcast typing, and Quick Commands v2 with placeholder variables.
- Live-preview custom theme editor, .itermcolors import, window transparency and backdrop effects (Acrylic and Mica), background images, and English and Japanese translations.

Security and sync
- Destination-bound secrets in the OS keychain or an auto-locking Argon2id + XChaCha20-Poly1305 vault, Private tabs with session-only host-key trust, untrusted server name sanitization, and local redacted diagnostic reports.
- Local-first encrypted file sync (nekoterm-sync-v1) with three-way conflict preview and optional watch-folder auto-sync, plus an opt-in AI assistant drawer and a read-only nekoterm --mcp server.

Platforms and updates
- Release packages for Windows (ARM64 and x64 installer, portable exe, and zip), Linux (x64 and arm64 tarball), and macOS (arm64 and x64 disk image), signed with minisign and checked by the built-in updater.

## 0.1.0-rc.10

Panels and views
- The Files icon now brings back exactly what was on screen when you hid it. Two file views side by side come back side by side, two tabs come back as tabs with the same tab showing, and after "Show local files" only This computer comes back.
- File views side by side no longer turn into tabs after clicking other toolbar icons (Bookmarks, Recent) back and forth.
- A file view you closed (its tab's x, or closing its own window) comes back the next time the Files icon shows the file views, until you place a view somewhere on purpose.
- With the toolbar on the left or right edge, it now runs the window's whole height, and the bottom dock sits beside it.

Fixes
- In the bookmarks search, pressing Down and Enter right after typing now opens the first result of the search, not a row of the list from before it.

## 0.1.0-rc.9

0.1.0-rc.8 was never published, so this section covers everything since 0.1.0-rc.7.

Panels and views
- A toolbar of view icons (Bookmarks, Files, Recent, Quick commands) sits at the window's left edge. It can be attached to any edge of the window or float in a small window of its own. Icons only by default; Settings > Window can show their names.
- Views dock on the left side, the right side, or along the bottom of the window. Drag an icon or a panel tab to where you want it: the outer edge of a side adds it alongside, the upper or lower quarter of a view stacks it above or below, the left or right quarter puts it beside, and the middle makes it a tab (file views together, Bookmarks with Recent) or puts it in that view's place. Each view can also go to a window of its own.
- The Files icon holds three tabs: This computer, Server and History. Any of them can be dragged out to stand alone.
- The Server view follows the focused terminal, and each terminal keeps its own place in it (folder, scroll, selection, filter).
- The Files button is gone from the tab bar. Open files from the Files icon, Ctrl+Shift+Y, the palette, or the pane and bookmark menus.

Files and transfers
- A running transfer shows in a strip under the file list its files go to: the list you dropped on, the list whose Upload or Download button you pressed, or the Server list of the terminal a file was dropped on. When This computer and Server sit side by side, one strip runs under both. A finished transfer leaves the strip after 5 seconds; a failed one stays until you close it.
- History lists finished, failed, cancelled and interrupted transfers, with Retry, Resume, Show in folder, filters by outcome and the whole list 50 at a time. The separate Transfers window is gone.
- The status bar's transfer count brings up the list that holds a running transfer. A badge on the Files icon counts running transfers and turns red when one of another terminal failed.
- Drag files from This computer or Server onto a terminal pane. Local files work like a drop from Explorer; server files dropped on an SSH terminal of the same host paste their paths. A drop on a pane makes it the active pane.
- The Server view can follow the terminal's folder ("Follow terminal folder", off by default), or jump there once with "Go to terminal folder".
- A transfer that waits for an answer nobody can give now says so, Skipped is shown as an outcome, and a resumed transfer says it resumed. A retried transfer gets its retry budget back once it makes real progress.

Settings and look
- Settings is split into 13 shorter pages by topic. The dialog can be resized, remembers its size, and is larger by default; the first window opens at three quarters of the screen.
- Settings shows when a value you set is not the one in force, and why, and where saved passwords are kept.
- Theme colour edits show on the terminal while you type them.
- The sidebar, tabs and toolbar can be see-through, with an opacity of their own (Background page).
- Status that lasts (such as a lost connection) stays visible instead of flashing past as a toast.

Sessions and connections
- Restore last session reopens every window, not just the first.
- SSH tabs to the same host share one connection in one consistent way; port forwards stay with the tab that asked for them, and the shared chip explains what is shared.
- An SSH, RDP or stream tab whose connection went down behaves the same way in every case and says what happened.
- Broadcast typing says why it stopped whenever it stops.
- Edited RDP, VNC and stream bookmarks reconnect to the edited host.
- An editor that went stale warns you and saves only what you changed.

Fixes
- The AI API key is no longer passed to shells, ProxyCommand, editors or file managers.
- Pending agent-forwarding questions move with a tab to another window.
- Sync: a run that finishes after a newer one no longer moves the stamp back; Remember passphrase says when it did not take effect; a sync that finishes after the vault locked still records itself.
- The Quick commands shortcut no longer saves a temporary panel layout as your choice.
- Dropped paths are quoted safely for the fish shell too.
- On Windows, a file name with a colon gets the right error message.

## 0.1.0-rc.7

Files and transfers
- Pin remote folders per host (for example /var/log or a deploy folder) and jump to them from a row of chips in the Files view and the left-panel Files browser. Private sessions never save pins.
- Compare a local folder with a remote one and sync only the files you pick, with five presets (upload changes, download changes, two-way newest, mirror to remote, mirror to local). Deletes are off unless you turn them on and confirm.
- Drop files from Explorer onto a terminal pane: a local shell gets the paths pasted, safely quoted for that shell; an SSH pane asks whether to upload them to a folder you can edit, or paste the paths.
- A Transfers view lists live and past transfers (SFTP, ZMODEM, XMODEM, YMODEM, trzsz) from all windows. Open it from the palette, the toolbar or the transfer counter in the status bar. An SFTP transfer that was cut off can resume after NekoTerm restarts.
- Small SFTP downloads are faster: two round trips per file are gone.

Keys
- Default keys now follow common terminal conventions, so Ctrl+Shift+F, Ctrl+Shift+W and Ctrl+Shift+N now do something different. Ctrl+Shift+F finds in the terminal (was Ctrl+Shift+H), Ctrl+Shift+L searches bookmarks (was Ctrl+Shift+F), Ctrl+Shift+W closes the pane, or the tab when it has only one pane (was Ctrl+Shift+X), Ctrl+Shift+N opens a new window (was Ctrl+Alt+N), and Ctrl+Shift+G opens Quick Connect (was Ctrl+Shift+N).
- Close tab has no default key outside macOS (use the × button, the tab menu or the palette), and snapping a floating pane to a half has none either (was Ctrl+Alt+arrows; use the palette).
- A key you set yourself stays yours. A key you removed is not given to a new action.
- When a local shell has no shell integration, NekoTerm offers once to set it up.

Questions and closing
- A question about something you just asked for, such as closing, reconnecting or sending lines from a toolbar button, starts on its own button, so Enter answers it. Deletes, trust questions and AI-written commands still start on Cancel.
- Enter in the multi-line paste question now pastes, also at a password prompt. Esc still cancels.
- Closing a tab, pane or window no longer asks when its shell sits idle at the prompt. It still asks when a program is running there.
- The setting is now called "Ask before closing tabs, panes or windows with running sessions".

Windows
- "Open in NekoTerm here" in the Explorer folder menu, and ssh://, telnet://, rdp:// and vnc:// links open in NekoTerm. Setup only claims a link type that no other program has. Both are per user and need no administrator rights. nekoterm --dir <folder> opens a shell in that folder.
- The window cannot be made smaller than 640 x 480.

Settings and sync
- Settings shows a live terminal preview of your font, cursor, colours, opacity and background while you change them.
- Saved layouts are part of encrypted sync. Optional automatic sync (off by default) syncs a watched folder by itself when there are no conflicts, and asks you when there are.

Fixes
- Customize Toolbar wraps onto more rows instead of cutting off buttons, the AI assistant prompt fits a narrow panel, and the sidebar tip names RDP and VNC too.

## 0.1.0-rc.6

Window, tabs and layouts
- Custom title bar holding the tab strip, with Windows 11 Snap Layouts support and a setting to switch back to the system title bar.
- Customizable global toolbar above the terminal with drag-and-drop editing, quick actions, dropdown menus, live widgets, and Send Text buttons.
- Multiple windows: drag a tab out to tear it off into its own window, re-attach it later, and broadcast typing across windows.
- Floating and cascaded panes alongside tiled splits, drag pane headers to rearrange or swap (five drop zones), arrange presets (grid, columns, rows, main+stack, cascade, tile), snap zones, and unfocused pane dimming.
- Saved workspace layouts (save a tab's split layout and reopen it with parameters) and optional session restore on start-up as Reconnect tabs.
- Tab strip overflow scrolling and picker menu, Duplicate / Reconnect / Close others in the tab menu, slim split-pane headers with Detach to new tab, and an optional compact status bar.

Terminal
- Slim overlay scrollbar, per-pane font zoom (Ctrl+/Ctrl-/Ctrl+0) without changing global settings, clickable OSC 8 and wrapped plain URLs (Ctrl/Cmd+Click), visual or audible bell setting, and DECSCUSR cursor shape and blink support.
- Inline graphics (Kitty graphics, iTerm2, Sixel), clickable command output blocks with sticky prompt and duration badges (OSC 133), and asciinema .cast recording and export.
- OSC 52 clipboard (write-only by default, reads always blocked; can be turned off in Settings), terminal notifications (OSC 9/777/99), Kitty keyboard protocol, configurable font ligatures, and keyword highlight and trigger rules.

SSH, SFTP and remote access
- SSH connection sharing across split panes and the SFTP Files view for the same host.
- Opt-in SSH agent forwarding (per bookmark, with host-key-bound consent), opt-in auto-reconnect for SSH and Telnet, a known_hosts viewer and manager in Settings, Secrets, and global SSH timeout and keepalive defaults.
- Live SSH port-forwarding (Tunnels) popover per session to inspect traffic and add or remove forwards while connected.
- In-band file transfers (ZMODEM, XMODEM, YMODEM, trzsz) with offer banners, conflict prompts, and transfer progress.
- SFTP edit in local editor (auto-upload on save), permissions (chmod) dialog, symlink target display, and local file operations (new folder, rename, delete).
- Shell and WSL distro picker in the + new-tab menu, plus ~/.ssh/config discovery in Quick Connect and the sidebar with import preview.
- Built-in SSH key generator and ssh-copy-id, opt-in remote resource bar, and Docker and Kubernetes container shell discovery.
- Native Remote Desktop panes (RDP over TLS, and VNC) with bookmarks and rdp:// and vnc:// deep links.

Quick commands, sync and extras
- Quick commands v2: placeholder variables with prompts, folders, per-bookmark scoping, keybinding recorder rows, and a Quick Commands drawer (Ctrl+Shift+F8).
- Local-first encrypted file sync (Argon2id and XChaCha20-Poly1305) with a 3-way conflict preview dialog.
- Command palette quick-switcher for bookmarks and open tabs, sidebar tag/protocol/environment filter chips and sort options, Keybindings search and Reset all, and English and Japanese translations.
- Optional AI assistant panel (off by default, always asks before running commands), read-only MCP server (nekoterm --mcp) and opt-in MCP client, and a widgets panel.

Performance and reliability
- Compacted scrollback rows, fewer background threads per tab, faster start-up and store queries, eliminated idle polling wakeups, smoother Files pane scaling, and lifecycle and security hardening across core, store, and UI.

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
