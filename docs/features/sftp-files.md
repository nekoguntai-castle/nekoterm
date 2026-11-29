# Files: SFTP browser and transfers

Back to the [README](../../README.md).

A **Files pane** is a pane like any other (it splits, zooms, closes and takes focus through the same actions) that browses one folder of
a server over SFTP. Open it with the **Files** button in the tab bar (next to the gear, shown while the active pane is a running SSH shell and no Files view for its host is open), the action **Open files for this host** (Ctrl+Shift+Y, or the command palette; also in the terminal's right-click menu without a selection), which
splits the active SSH pane along its longer edge, or with **Open files** in an SSH bookmark's menu in the sidebar (next to the active SSH
pane, else in a tab of its own). From a pane that is not SSH the action says so and shows the sidebar. The pane makes **its own SSH
connection** through the ordinary connect flow (host key question, vault unlock, password and keyboard-interactive prompts all appear in
the pane or as the usual unlock dialog); it does not borrow the terminal's connection. Its title is `Files — host:/path`, it is never a
receiver of broadcast typing and never at a terminal, and a failed transfer or a prompt in a pane nobody is looking at marks its tab.

**One Files pane per tab and host.** `open_files` is a toggle: with no Files pane for the host in the active tab it opens one; with one already there and the keyboard elsewhere it moves the keyboard to it (nothing new opens; a zoom ends); with the keyboard in it, or when the action comes from it, it closes the pane (the usual question while transfers run) and the keyboard returns to a terminal pane of the same host. "Same host" means the same bookmark; a pane without a bookmark (quick connect) matches on user, host name and port, so another user or port on one machine is a different host. Closing happens only when the keyboard came through the panes: pressing the key from the sidebar, the quick-connect bar, the palette or a dialog opens or focuses instead. Nothing changes (keyboard, zoom) until the "transfers are running" question is answered, so Cancel leaves the layout as it was. A private quick connect is a different host from the same address without Private; an ended or failed Files pane is not focused (a new one opens). "Open files" in the sidebar menu opens or focuses, never closes, and leaves an already active, zoomed Files pane zoomed. Which Files pane belongs to which terminal is worked out from pane ids each time, not remembered. The Files button in the tab bar opens the pane, or focuses an existing one; it does not close it.

* **Listing**: one column, virtualised (`uniform_list`), streamed in batches with a visible count and a Cancel; sorted by name, size or
  time (header click, folders first); hidden files toggle; path bar (Enter goes there, Ctrl+L focuses it, `~` is the home folder) with
  clickable breadcrumbs, Up, Refresh, Home. Keys (list focused): arrows, PageUp/Down, Home/End (Shift extends), Enter opens a folder (a
  link is followed only after the server says it points at a folder), Backspace up, type a name to jump to it (a pause of one second starts
  a new prefix; the same letter again steps to the next name), F5 refresh, F2 rename, F7 new folder, Delete, Ctrl+A, Ctrl+D download,
  Ctrl+U upload, Esc cancels a listing or a delete, else clears the selection. Click, Ctrl+click and Shift+click select.
  **Bound**: a folder shows its first 100,000 entries; the pane says the rest are not listed (the engine stops at 1,000,000). A
  refresh keeps the old rows until the new listing is complete; a listing that returns after you went elsewhere is dropped (a
  generation counter); a selection follows names, so it survives a refresh and a sort, and a name that vanished leaves it.
* **Names are untrusted**: one function (`safe_name`) draws every server name (list, delete dialog, conflict dialog, rename, toasts,
  titles). Control characters are drawn as their names (ESC as `⟦ESC⟧`), bidi controls and other invisible characters as `⟦U+202E⟧`
  (the set covers the default-ignorable code points: fillers such as U+3164 and U+FFA0, Braille blank, variation selectors, tag and
  musical formatting characters, and every space other than the plain one, NBSP and U+3000 among them; a name of only spaces is
  drawn as the escapes of its spaces), bytes that are not UTF-8 as `\xNN`, and the row says "unusual name". A name of more than 255
  characters keeps its first 160 and last 80 with `…` between and its length after it, so two names that agree at the start still
  read differently. The conflict dialog gets the engine's text for the file (the engine has already removed invisible characters
  from it, so the same file can read slightly differently there) and also names the transfer it is part of, drawn from the real bytes. Selecting, downloading, deleting and renaming use the
  real bytes; renaming such a name does not start from its drawn text; Copy path copies the drawn spelling, never the real bytes, when
  they are unusual. Times are UTC.
* **Operations**: Download (folder picker, or a typed-path dialog where the platform has no picker: no D-Bus portal, a headless session;
  before anything is queued each local name is looked at without following links: a **link** at the name is refused with a message
  that names it (the files would be written wherever it points), a **folder** at the name for a folder download is asked about once,
  "A folder named X is already there. Put the files into it?" (default No), an existing file is the engine's own conflict
  question),
  Upload files / Upload folder (same), files dropped from the desktop onto the pane upload (gpui 0.2.2 delivers `ExternalPaths` on X11,
  Wayland, Windows and macOS; not exercised here, XTest cannot start an XDND drag), New folder, Rename (never replaces), Delete
  (a danger confirmation naming the folder, its path and the count, each item with what it is: file, folder, link, special file or
  unknown; at most eight are listed, then "and N more"; the delete removes an item only if it still is the kind that was shown, else
  it counts it as failed and says so; one item that cannot be read or removed is counted with its reason and the walk goes on with
  its siblings and the other selected items, the summary says "N removed, M could not be removed. First problem: ..."; only a lost
  connection or a bound ends it; the bound is 1,000,000 entries in one folder and 5,000,000 in all, the engine's own figures;
  the count is shown as it goes and Esc or Cancel stops it after the item in flight), Copy path. A result that arrives after you
  went to another folder (a delete, a new folder, a rename, a followed link) is reported in a toast and does not refresh, select or
  clear anything in the folder you are looking at. An operation on an entry that vanished reports the server's answer.
* **Transfers** use the engine's queue (two at a time per pane): a strip at the bottom lists queued, running, paused, retrying, done,
  failed and cancelled transfers with direction, name, bytes, rate, estimated time, files done, per-item Pause, Resume, Cancel, Retry
  (a failed transfer continues from its partial file; a cancelled one starts again), Clear, and Cancel all. A failure says why in plain
  words; finished items stay until cleared; skipped links, failed files and renamed files of a tree are listed under the item. Progress
  redraws at most ten times a second. A single file that was left as it was (answer, default or time running out) shows "Skipped"; a
  file kept beside another says the name it was saved as. **Conflicts**: the policy is "ask" (never replace unasked); one dialog at a
  time, never over another dialog (it waits for it), default Skip (Enter or Esc), also Keep both, Overwrite and Cancel transfer, with
  "do the same for the other conflicts of this batch": that answer is kept for **one attempt** of the transfers of the batch (as the
  engine's apply-to-all is) and is dropped when the attempt ends, the transfer is paused, resumed, cancelled or retried, or the batch
  is over; a file the engine asks about again gets a question, and a retry is a new batch.
* **What can be left behind**: every file is written under a hidden name `.NAME.<16 lower-case hex digits>[-N].nekopart` next to its
  final name (locally or on the server) and renamed into place when complete. Such a file stays: (1) while a transfer is paused or
  retrying (so it can continue); (2) after a transfer **failed** (kept for Retry); (3) after a crash of the app, or when a clean-up
  is cut short by its bound, or when the connection needed to remove a remote one is down. It is removed: on Cancel (by the engine, in a
  background task of at most 10 seconds; the row says "removing partial files" only while the queue says that clean-up runs, and is
  plain "Cancelled" otherwise), on Clear or Clear finished of a **failed** row (bounded at 12 seconds; the row says "removing partial
  files"; if some cannot be removed, for instance because the connection is down, the row stays and names what is left and where,
  and a second Clear lets it go), and on closing a pane or quitting (the question counts failed rows too and says where a file may
  stay if the wait runs out; when a pane is closed and the wait runs out a toast says so). Nothing deletes a file left by a crash:
  the engine's `find_orphans` lists them and the pane does not look for them.
* **Closing**: closing a pane, a tab or the app with unfinished transfers (or failed ones that still have partial files) asks first.
  The window's **close button** is a quit request: it asks the same question and waits for the same clean-up (the window stays until
  then); on yes every transfer is cancelled through the
  engine and the app waits at most **5 seconds** for it to remove the partial files before it exits (the engine's own clean-up has a
  10 second bound, so a very slow server can leave a hidden `.nekopart` file, which the next listing shows when hidden files are on).
  A pane closed while the app goes on is cleaned up by a detached task with a 10 second bound.
* **Connection lost**: the pane keeps its listing, selection and the transfer queue (with the ledgers of the partial files) and shows
  "Offline"; the banner offers Enter to reconnect; a transfer that was running fails as transient (one of its four automatic
  attempts) and then **waits for the connection** ("Waiting for the connection" on its row) without using more: while the pane has
  no session the queue's request for one does not fail, it waits, so a reconnect that waits for a password does not burn the retries
  before the password is typed. Once the pane is connected again the transfer continues by itself from its partial file; Cancel
  works while it waits. (A closing pane does not wait.) After the reconnect the listing is read again.
* **Docked in the left panel** (`root/left.rs`, decisions in `left_panel.rs`): the left panel's **Show** switch (Bookmarks, Files, Both; Both stacks them with a draggable divider) puts the browser at the left of the window. The remote side is this same Files view inside a Files-mode SSH view made through the ordinary connect flow (`Placement::Dock`: trust question, unlock queue, password prompts, reconnect, transfer queue, conflict dialog, close and quit questions are the pane's own), kept outside the tabs' split trees: one per host (`HostKey`, the Files toggle's notion of "same host"), alive while other tabs are shown, shown for the host of the **active pane** (`left_panel::remote_for`: shown, "open files for this host" button, or "the active tab is not an SSH session" with Connect and Show local files). Nothing connects on a tab switch: only choosing Files, Browse Remote/Both, the button, or Ctrl+Shift+Y opens one. Closing its **Close** button asks while transfers run; quitting asks and cleans up partial files as for panes (docked browsers are counted with the panes). The keyboard in the docked view counts as the sidebar layer of `ui/focus.rs` (Esc is the view's own; Esc with nothing to clear, or Ctrl+Shift+Y, gives the keyboard back to the terminal).
* **Local browser** (`files/local.rs`): the same list widget (`files/rows.rs`: rows, selection colours, click rules), selection, type-to-find and keys, over this computer's folders: drives on Windows (`GetLogicalDrives`), the home folder elsewhere. Links are listed as links and followed only when they point at a folder; names go through the same `safe_name` escaping as server names. It lists on a background thread with the same generation guard (a listing of a folder already left is dropped), up to 100,000 entries.
* **Drag and drop** (`files/drag.rs`, pure and unit tested): a drag carries the folder it started in, the dragged names (the whole selection when the row is part of it) and their kinds; a drop is turned into a plan: local to remote is `upload_checked` into the folder shown (or the folder row dropped on), remote to local is `download_to` on the source browser's queue. Same side does nothing (a toast says so); names with a separator, `.` or `..` are dropped from the plan. Because the plans use the existing entry points, conflicts, the "put the files into it" question for folders and link refusals are the buttons' own. In-window drag and drop only (gpui `on_drag`/`on_drop`); the desktop's `ExternalPaths` drop still works on the remote list. Dropping onto a terminal is a later item.
* **Ctrl+Shift+Y** (`left_panel::files_key`): keyboard in the docked view: leave it; a Files pane for this host in the tab: that pane's toggle (unchanged); the Files view showing and an SSH pane active: open and focus the docked view; else open the pane as before. Chosen so that nothing changes for anyone who never switches the panel to Files (the scripts and the palette entry still open a pane), and so the key follows what is on screen.
* **Life of a docked browser** (`left_panel::dock_fate`): it stays while any pane of its host is open, and goes with the last one: at once, or after the usual question while its transfers run (Cancel keeps it; it then stays in the "Open browsers" row of the remote side, marked "no tab, click to close"). A private quick connect's browser is private too: its name says "(private)" and it is closed, without a question, when its private tab goes. Opening a browser twice for one host (two clicks, a connect waiting for an unlock) opens one: the second is ignored for up to a minute while the first is under way, and a second connect that finishes later is dropped rather than put in the place of a browser that may be showing a prompt. A browser that needs an answer (password, host key) or has a failed transfer is marked with "!" on the **Files** segment of the Show switch while it is not the one on screen, and as a chip in the "Open browsers" row (shown when more than one browser is open or one wants a look); a chip goes to a tab of that host.
* **Local side and the key**: with Browse set to Local, Ctrl+Shift+Y only moves the keyboard to the local browser; it never opens a connection by itself (Remote and Both do, for the active SSH tab). Showing the bookmark list for a shortcut (focus the list, search bookmarks) while the panel shows only Files adds it for now and does not change the saved choice. The local browser keeps showing its folder until the next folder was read: a folder that cannot be read is reported in the status line and the browser stays where it was. On Windows the read runs with the thread's `SEM_FAILCRITICALERRORS` set, so an empty drive gives our own message and not the system's "no disk" box.
* **Filter and row menu** (both browsers): a filter box above the list shows only the names that contain the text, ignoring case (a new folder clears it; Ctrl+F focuses it, Esc clears it and returns to the list). Its hint says that typing a name in the list jumps to it. Right-clicking a row (a row outside the selection becomes the selection first) opens a menu: Open (one folder), Download, Rename (one row, F2), Delete (Delete), Copy path and Properties (one row: name, path, type, size, time, mode). The remote menu is dimmed while the connection is down except Copy path; the local menu only has Open, Copy path and Properties, because the local side does not change files. The menu is the window's own (`files/menu.rs` holds the entries and the Properties text; the window opens it, so the keyboard rules of a menu apply).
* **Narrow panes and windows**: the toolbar rows wrap instead of clipping, "Show hidden files" is a fixed check box in the actions row (no longer a button whose label changes width), file names are cut with an ellipsis and carry a tooltip with the full text, and the left panel hides itself in windows narrower than 900 logical pixels (`left_panel::sidebar_shown`; the user can open it for now, and that peek does not change the remembered choice). The least width of any pane stays `tiles::MIN_PANE_W`; the Files toolbar is usable at that width because it wraps.
* Not in this version: dropping onto a terminal, dragging a file onto a tab, editing remote files, a permissions editor, bookmarks of remote
  folders, sync/compare, sharing the terminal's connection, transfers shared with in-band transfer, a global transfer window.
  Partial files do not survive a restart of the app (the ledger is in memory; the key mixed into their names is random per run).
* Known gap: SFTP v3 has no way to open a directory without following a link, so a folder that is swapped for a link between the
  `lstat` that found it and the listing during a delete can be walked through (the engine's own tree walk has the same limit and
  documents it). Listed in [TRACKER.md](../TRACKER.md) with the other open points of the pane.
* Test hook: `NEKOTERM_FILES_RATE_LIMIT=<bytes per second>` limits every transfer the pane starts, so that a transfer lasts long enough
  to be paused, cancelled or cut off (the scripts run release builds, so it is read there too). Unset in normal use.
* `scripts/e2e-sftp-browser.sh` drives all of this headlessly against the SSH fixture (see its header).
