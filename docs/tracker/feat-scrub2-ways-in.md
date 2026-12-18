# Scrub 2: ways in, one name per action, dots on dialog labels

- Session: Windows
- Branch: `feat/scrub2-ways-in`
- State: in review
- Started: 2026-12-18
- Replaces: new
- Follows: none
- PR: not opened yet

Stream 8 of the scrub 2 fixes (findings B1-1 to B1-11, B1-new-1, B1-new-2, B3-11, B3-12). The UI guard allow-list
(`crates/nekoterm/src/ui_guards_allow.txt`) was the work list: each fixed finding deletes its line in the same commit.

What changed: a tab bar menu button (`entry_menus::AppMenu`) is the visible way in for the sidebar toggle, text size, themes,
profiles, triggers, saved passwords, known hosts, SSH keys, logging, sync, report and about. The terminal menu (23 rows) and tab
menu (14 rows) are grouped into submenus of at most 12 rows, with rows for broadcast typing, local-shell splits, file transfer
and Open files as a pane. One name per action (Save tab as layout..., Open files, Float pane / Dock pane, Watch only / Allow
typing, Copy the output of the last command, Clear finished / Remove). "..." on palette titles and buttons that open a window.
The needles of the hand-recorded rows are call-site snippets or shared label constants. Opening Transfer history puts the
keyboard in it. The Shared chip says "tabs and panels" when the docked Files panel shares.

Not covered: nothing was run on screen; the gpui tests (`cfg(not(windows))`) were not run on this machine.

## Follow-ups

- Icon-only tab bar buttons (Settings, Keyboard shortcuts) keep tooltips without dots (allow-listed by design).
- The Shared chip is still drawn per pane; moving it into the pane header (B3-12 layout overlap) was not done.
- The Files tab strip in a narrow left panel cuts "This computer", "Server" and "Transfer history" (screenshot 22 of the review). The tab labels are unchanged by this branch (`View::label`), so it is older than this work; not fixed here.
- "Sync now..." opens the Sync dialog, so it keeps its dots; "Open tmux session as tabs" types a command into the pane and opens no dialog, so it has none.
- The shell-integration toast wraps to two lines and covers the sidebar search (older than this branch).
- The sidebar Layouts footer shows only with the Bookmarks panel (older than this branch).
