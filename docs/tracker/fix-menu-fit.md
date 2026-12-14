# Context menus: show every row when the window has room

- Session: Windows
- Branch: `fix/menu-fit`
- State: in review
- Started: 2026-12-14
- Replaces: new
- PR: not opened yet

0.2.1-rc.4: right-clicking a tab cut "Close tab" and the rows under it off at the bottom. Every
context menu was capped at 420 px (or 80% of the window), and the tab menu has grown to 540 px
(19 rows and 4 separators with "Move tab to window..." and "Open tmux session as tabs"). The cap is
now the window's height less the 4 px margins (`menu_max_height`), so a menu scrolls only when the
window is shorter than the menu; `anchored().snap_to_window_with_margin` already moves it up to
stay inside. All context menus share `ContextMenu` (tab, pane, bookmarks, Files, toolbar, shell
picker), so all get the change.
