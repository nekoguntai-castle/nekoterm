# Scrub 3 stream 5: quick connect, sidebar rows, bookmark menu and first-run fixes

- Session: Windows
- Branch: `fix/scrub3-quick-sidebar`
- State: in review
- Started: 2026-12-20
- Replaces: new
- Follows: none
- PR: (set when opened)

Seven items from scrub 3, one commit each:

- B1-2: a double-click on an SSH Config sidebar row opens one connection (`ssh_row_click_connects`).
- B1-3: quick connect lists saved bookmarks first (title or host, tagged "bookmark"); picking one, or typing a
  title in full, opens the bookmark (`exact_bookmark`); a name shared by two bookmarks asks instead of going to DNS.
- B1-4: the open-files key keeps its request pending until the Files panel really owns the keyboard
  (`focus_dock` now says whether it landed; `left_panel::dock_focus_pending`), and retries on the next frame.
- B1-7: the bookmark's right-click menu has "Environment label..." (the folder's dialog, writes through
  `update_bookmark_merged`). The editor is not touched.
- B3-4: first run with `ssh_config` hosts and no bookmarks: the empty sidebar says how many were found, has a
  primary "Import N hosts..." button and the SSH Config list is open; the Welcome import card names the SSH config.
- B4-3: the bookmark menu item is "Open files" (it opens the Server view); the ui_map row now points at `open_files`.
- B4-5: one "Connect" row; "Connect (replaces the ended tab)" plus "Connect in new tab" only when the active tab is
  that bookmark's ended tab (`Root::active_ended_bookmark`, pushed to the sidebar with the other panel state).

Tests: pure unit tests next to each decision (sidebar, quick_connect, left_panel, notice_view), run on Windows.
Not covered: no gpui test (they do not run on Windows) and nothing seen on a screen: the focus landing (B1-4), the
open SSH Config list height and the new empty state (B3-4), the quick-connect row tag (B1-3) need a screen. The
first-press focus cause was found by reading the code (the one-shot focus intent was dropped while the dock was
not yet drawn), not reproduced.

## Follow-ups

- The Welcome import card still opens the Export tab (B3-1, another stream).
- The bookmark's Environment label control in the editor (B1-7, second half) belongs to the editor stream.
