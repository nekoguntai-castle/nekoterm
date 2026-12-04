# Application shell

Back to the [README](../../README.md). Split panes, broadcast typing, keyboard ownership, secret handling and other
behaviour of the window itself.

* **One instance per profile.** A profile is the data folder. The first NekoTerm takes an exclusive lock on `nekoterm.lock` in it
  (released by the operating system when the process ends, so a crash leaves nothing stale) and listens for later launches; a later
  launch for the same profile does not open the database: it hands over its request (raise the window; open the `ssh` tab named on
  its command line) and exits with status 0, or, when the first instance cannot be reached for a few seconds, refuses with a message and
  exits with status 1. The channel is a Unix domain socket (mode 0600, in the data folder or, for a long path, in
  `$XDG_RUNTIME_DIR`) on Linux and macOS and a loopback TCP port with a token file on Windows (`single_instance/`; the Windows half
  compiles but has not run). Two processes on one vault would break the lock and binding rules below, hence this. Different
  `NEKOTERM_DATA_DIR`s are different profiles and run side by side.
* **Data**: bookmarks, groups, settings, themes, history and saved passwords live in one SQLite file in the platform data
  directory (`NEKOTERM_DATA_DIR` overrides it; the e2e scripts use a throwaway one). It is opened on a background thread; an
  unopenable or newer database gives an error screen with the path (retry, quit, or a temporary in-memory profile) and is never
  modified. Nothing blocks the UI thread on SQLite, Argon2 or the keychain.
* **Sidebar**: groups (expand state remembered), one Recent section (opened bookmarks and quick connects, newest first, each with its age and a Bookmark or Quick connect mark; Connect, Save, Remove, Clear; `src/recent.rs`) and a `>_` Quick connect button (after a quick connect logs in, a bar offers "Save as bookmark", never in a Private tab; `src/quick_save.rs`), search as you type, colour tags, context menu (connect, edit,
* **Docked views (left and right) and icon rail** (`left_panel.rs` pure state, `root/left.rs` window side): a 38 px rail of icons (the toolbar, which can be moved: see below) stands at the window's left edge, always, also with the sides collapsed (the tab bar's sidebar button, Ctrl+Shift+B and a window under 900 px collapse and open both sides). Views dock on the left or the right side, one or two stacked per side, with the terminal tiles between the two sides (`left_panel::Sides`; `side_column` draws either side from the same code). Top to bottom: Bookmarks, Server, This computer, Recent, Transfers, Quick commands, each with a tooltip (name, shortcut, what a click does) and a right-click menu. A shown view has a filled background and a bar at the rail's edge. Click shows that view alone on the side it was on last (`LastSides`, this session only; the left at first); click on a view alone on its side hides it, and when it was the only view on screen the sides collapse to the rail (the views are kept: on collapsed sides the icon of a view that was on them opens them as they were; any other icon opens that view alone). Dragging an icon (`RailDrag`) shows drop zones: a strip at each window edge (`Zone::Edge`: alone on an empty or collapsed side; on an open side it is added to the view there as the outer one (stacked above it on the left side, below it on the right), the second of two giving way, and the band reads "Add to left side" or "Add to right side", `edge_mode`; Server and This computer added that way sit side by side instead (the dropped one outermost) and the side is widened to fit two lists, while a drop on the upper or lower half of the other one stacks them, `drop_arrangement`; the menu's Dock left or right still puts it alone there) and the top and bottom half of each docked view (`Zone::Above`/`Below`: stacked with it, at most two per side); a drop anywhere else, also outside the window, puts the view in a window of its own (`Zone::OwnWindow`), a drop back on the rail cancels (`place`). The menu has Dock left, Dock right, Stack with <shown view>, Own window and Hide (only choices that change something; for a view in its own window Hide reads Close window). Ctrl+click stacking is gone. Bookmarks and Recent are one entity, so they always share a side (`Sides::put` moves the other one along). Each side has its own width (`ui.sidebar_width`, `ui.right_width`; drag handle on its inner edge, `side_width_at`; two widths that do not fit together are drawn smaller in proportion, `fit_sides`) and its own stack divider (`ui.left_split`, `ui.right_split`). The right side's views are saved in `ui.right_views`; a view listed on both sides stays left; an empty `ui.left_views` means nothing on the left. The arrangement of Server and This computer (stacked or side by side, one toolbar) applies only when both are on one side; one on each side gives each its own toolbar, and drag and drop between them works the same. Ctrl+Shift+Y, the Transfers badge and the focus rules treat a view on either side the same. Not built yet: dragging a docked view by its header (only the rail icon drags). The Quick commands shortcut in a pair only takes the drawer out of the pair; alone it goes back to the mode it replaced. If `ui.left_views` and the old `ui.left_panel` disagree (an older build or an edit changed only the old one), the old word wins. Pairs use the old stacked layout (draggable divider; a browser folds the other half to a bar when the panel is too short; Bookmarks with Recent is the one list with its Recent section; Server with This computer is the one files area with one toolbar, stacked or side by side). Recent alone is the Recent section as before; Bookmarks without Recent hides it so it is not shown twice. Transfers is a panel view like the others (`transfers_panel.rs`, data shared with the Transfers window in `transfers_data.rs`): running transfers first, then recent and interrupted ones from the ledger, with Open in window in its header; a number badge on its icon counts running transfers in every window; the Transfers action shows or hides the view. The old Show switch (Bookmarks | Files | Both) and the panel's Commands button are gone. The shown views are saved in `ui.left_views` (comma list, top to bottom); the old `ui.left_panel` word is still read when there is no list (and still written as the nearest old value), unknown values are the bookmark list; collapsed or open is the existing `ui.sidebar_visible`. A "!" on the Server icon replaces the old "Files !" mark (a browser that is not on screen needs an answer). The transitions are plain functions (`click`, `place`, `menu_choices`, `choose`, `quick_toggle`, `transfers_toggle`) with unit tests.
* **A view in its own window** (`left_panel::Floats` pure state, `view_window.rs` the windows, `nekoterm_core::platform::owned_window` the Windows seam): a rail icon dropped outside every drop zone (over the terminal, or outside the window) or the menu's Own window puts that view in a window of its own. A view is in one place at a time: it leaves its side (Bookmarks or Recent: the whole list, one window), and docking it again (a drop on a zone, Dock left / right, the arrangement action) closes its window (`Floats::off`, applied in `RailState::with` and `Root::show_sides`). Clicking its icon, or its shortcut (Transfers, Quick commands, the bookmark shortcuts), brings the window up; the icon keeps the shown mark and its tooltip says "in its own window". Closing the window (its close button, the × in its small header, or Close window in the rail menu) puts the view back on the rail, hidden; a click then docks it on the side it was on before the window (`RailState::close_window`; the left when it never was docked). The window draws the view with the docked side's own parts (`Root::view_window_content`: the bookmark list, the drawer, the Transfers view, or a browser under the files toolbar acting on it) for the terminal window used last: each terminal window keeps its own copy of the view's state, as when docked, and the window switches copy when another terminal window is used (`view_window::follow_active`). It opens without taking the keyboard; a click into it takes it, Esc gives it back to the terminal window. Size 320 x 520 the first time, at the top right of the terminal window; at least 240 x 200; its place is remembered per view (`ui.view_window_bounds`, written on its own 0.6 s after it stops moving) and used when it opens again if its top strip is still on a screen (`opening_bounds`). The views in windows are one app-wide list (`view_window::FloatsState`), saved on its own in `ui.view_windows` by one writer (one write at a time, always the latest list; a failed write is retried and the list stays in memory meanwhile; panel reloads use the list in memory until it is written): terminal windows keep a copy set only from it and change it only by applying their change to it (`view_window::change`, `Floats::rebase`), so a window whose copy lags behind never closes windows it did not know about or writes an old list back; a settings read is taken only when newer than the list's last write. A panel save never writes the list and leaves the views in windows off the sides; a value that lists a view on a side and in a window is read in its window, unknown words are skipped. At start (and when another process or an import changes the list) the windows are opened and closed to match (`view_window::reconcile`). Its place is also saved when it closes, and at once when the app quits. Above the terminal: on Windows the window is owned by the terminal window used last (after it opens, the two `HWND`s from raw-window-handle and `SetWindowLongPtrW(GWLP_HWNDPARENT)`, again whenever another terminal window is used), so it stays above NekoTerm's windows and never above other apps; elsewhere it is a `WindowKind::Floating` window (X11 `WM_TRANSIENT_FOR` and Wayland `set_parent` of the focused window; on Wayland the compositor places it; on macOS gpui gives Floating the normal window level, so it is a normal window). A terminal window that closes first hands its view windows to the terminal window used last among the others (`next_owner`), because Windows destroys owned windows with their owner; if that fails the view goes back to the rail. With no terminal window left the app is quitting: the windows close keeping the list, so they open again at the next start. A view window the system closed by itself puts its view back on the rail (`view_window::prune`). Not done: the keyboard shortcuts of the terminal window (palette, actions) do not work inside a view window; a bookmark shortcut brings the list's window up but does not put the keyboard in its search; not seen on screen on any system. Dialogs and menus a view window asks for (the files toolbar's ... menu, a file row's menu, Connect..., closing a browser) open in the terminal window, at the same place on screen for menus, and that window comes up with the keyboard in the dialog while the view window waits under a cover (`Root::foreign`, `Root::in_own_window`, `push_modal`); "Show local files" in a Server window puts This computer in that window (`left_panel::local_instead`); the files key and Compare work with a browser in its own window.
* **The toolbar: attached or floating** (step 4 of 4; `rail_place.rs` pure rules, `rail_window.rs` the app-wide place and the floating window, `Root::rail_el` and friends in `root/left.rs`): the rail of view icons is the toolbar. It is attached to the left edge at first (the 38 px rail as before, icon for icon) or to the right, top or bottom edge, or floats in a small window of its own (`rail_place::Place`, saved as `ui.rail_place`; a word that is not a place is the left edge). It runs along its edge: vertical on the left and right, horizontal on the top and bottom and when floating. After the last icon is its grip (three dots); the empty rest of the toolbar is part of it. Dragging the grip (`rail_window::RailGrip`) and letting go near an edge of a terminal window (within 48 px of the body's edge; the tab bar counts as the top edge, the status bar as the bottom one, the nearest edge wins, a tie goes left, right, top, bottom) attaches it there; anywhere else, inside the window or outside it, it floats with its grip under the pointer (`rail_place::snap`, `floating_at`). While the grip is dragged over a window a band shows the edge it would attach to (`grip_preview`). Right-click the grip or the empty part: Attach left, Attach right, Attach top, Attach bottom, Float in its own window (every place but the current one, `rail_place::menu_choices`). **One toolbar for the app**: the place is one app-wide value kept like the list of views in windows (`view_window::Shared<T>`, one writer, reads older than its last write ignored; the list of views in windows now uses the same generic code), every terminal window keeps a copy set only from it (`Root::rail`, `rail_moved`) and draws an attached toolbar on that edge, acting on its own sides; the floating toolbar is one window for the app that shows and acts on the terminal window used last (clicks are run in that window, `Root::foreign`, and bring it to the front; its menus open there). The floating window is a `view_window` entry of its own kind (`view_window::Kind::Toolbar`): owned on Windows by the terminal window used last and re-owned on each switch and before that window closes by the same code as the view windows (`follow_active`, `owner_closing`); its close button, or a failure to open or move it, puts the toolbar back on the left edge (`rail_window::back_to_edge`), so the toolbar never disappears. Its top left corner is saved on its own (`ui.rail_window_bounds`, "x,y") when it stops moving, when it closes and at quit, and used when it opens if that place is on a screen (`floating_rect`); its size follows the buttons and the names setting. gpui cannot move a window, so a floating toolbar whose grip is let go elsewhere closes and opens again there; moving it by its title bar is smooth. On Wayland the system places it. **Layout** (`rail_place::insets`, `tile_rect`): left and right take width, top and bottom take height from the terminal area; the toolbar is always at the window's outer edge, so attached right it is right of the right side's views and of the AI / widgets drawer; the drop strips for a dragged icon are inside it (`left_panel::EDGE_STRIP`, `edge_at`). Below 900 px the sides fold as before; the toolbar does not. **Names**: Settings, Window, "Show names on the view toolbar" (`ui.rail_labels`, off by default): icons only, or the name under the icon when vertical (84 px wide, 52 px per button, one line cut with "…"; the tooltip has it whole) and beside it when horizontal (still 38 px high); the attached toolbar's insets and the floating window's size count them (`thickness`, `cell_len`, `length`). **Icon drags from the floating toolbar**: gpui does not carry a drag from one window to another, but the floating window keeps the mouse while the button is held and sees the release outside it (`rail_window::let_go`): over a terminal window the icon lands in the zone under the pointer there, computed from the same shares the zones are drawn with (`Root::zone_at`, `left_panel::zone_at_share`; the zones are drawn in the terminal window used last while the drag lasts, without the hover highlight); outside every terminal window the view gets its own window; on the toolbar nothing happens. The same release path now serves a drag that leaves a terminal window: an icon let go over another terminal window docks there (the sides are each terminal window's own, so the window it came from keeps its own docked copy). No edge band shows while the grip is dragged from the floating window: the terminal window's pointer is not followed then (`rail_place::preview_edge`). A place under the pointer is turned into the origin the window opens with by the toolbar window's own frame, measured when it opens or moves (`rail_place::frame_of`, `windowed_origin`; Windows counts the window from part of its frame); the first float of a run, before that is known, may open once more, corrected. The corner is kept like the place (`rail_window::Origin`, a `Shared` value: written in order, replaced by a newer read such as an import). When a terminal window closes, the view windows and the floating toolbar follow the terminal window used last of those left (`view_window::prune`). A move to the left edge made before the settings were first read is not kept: the stored place wins, as the left edge is also what nothing chosen yet looks like. Not done: no on-screen run on any system (the floating window, the owned window above the terminal, the snap preview and drags across windows not seen); the Linux-only gpui tests and the e2e scripts were not run here (the default layout is unchanged); the zones in another window have no hover highlight; which window is on top is not known, so a release over a view window that covers a terminal window counts for the terminal window; on Wayland window positions are not known, so a release outside the window always floats the toolbar or puts the view in its own window; screens with different scales are not handled for points mapped between windows.
  duplicate, move to group, move up/down, delete with confirmation, group delete-or-keep-contents), drag and drop (see [status.md](../status.md)),
  keyboard navigation, first-run empty state.
* **Bookmark editor** (Title and Type first, then Host, Port and User; a Details section; Authentication, Saved passwords, Jump hosts and Port forwarding fold; Tab keeps the focused row in view; see "Bookmark editor" in `usage.md`): SSH and local bookmarks with every field the store has (auth order, key, agent, jump chain, proxy,
  one proxy (SOCKS5, HTTP or a command), keepalive, forwards, start directory, startup input, env, per-bookmark theme/font),
  inline validation, a "test connection" button that connects without opening a tab (it uses no saved password when the form
  points somewhere other than the stored bookmark), and unsaved-changes confirmation. Bookmarks of a type this version does not
  know (for example RDP ones from another build) are kept untouched and listed read-only as "not supported by this
  version".
* **ssh_config for bookmarks.** A bookmark's host is looked up in `~/.ssh/config` (`NEKOTERM_SSH_CONFIG`) the way quick connect looks
  up a typed host, by the same function (`SshConfig::resolve`, through `connect::mapping::resolve_alias`): a bookmark whose host is
  an alias gets its `HostName`, `User`, `Port`, `IdentityFile`, `IdentityAgent`, `PreferredAuthentications`, `ProxyJump` /
  `ProxyCommand`, `ServerAlive*`, host key settings (per host, not only `Host *`), `SetEnv`, forwards, `RemoteCommand` and legacy
  algorithms. **What the bookmark sets itself wins**: a non-empty user, a port other than 22 (22 is the default and cannot be told
  from "not set"), a key file, certificate or agent socket, non-default authentication settings, a keepalive, its forwards (added to
  the config's) and its env (overriding the same names). The connection path is one unit: jump hosts and proxy are the bookmark's
  own when it sets any, otherwise ssh_config's (`ProxyJump` hosts come without saved passwords: nothing of the target's is ever
  offered to them). Inline jump hosts are used as written. The editor shows what the config contributes ("from ssh_config:
  HostName ..., User ..., Port ...") under the host, uses it as the placeholder of the user and key fields, and accepts an empty
  user name when ssh_config has an entry for the host. Saved passwords are bound to the **resolved** destination (see below), so a
  changed `HostName` in ssh_config makes a saved password unusable instead of sending it to the new host.
* **Connecting from a bookmark** builds the SSH options in `connect/mapping.rs` (a jump bookmark's own proxy
  or legacy-algorithm setting is honoured where the engine can and refused otherwise, never dropped), fills in saved passwords and passphrases through
  the prompter (you are only asked for what is missing; a saved password also answers one hidden password prompt of
  keyboard-interactive on the target host, once per attempt, while the password method is on for it, see "Saved password and a keyboard-interactive server" in
  `usage.md`), offers "save password?" after a login with a typed password (password method, or that single
  keyboard-interactive prompt), updates
  last-used and history, reports failed startup forwards in the tab, and resolves jump-host references at connect time.
* **Lasting status instead of one-off toasts** (implicit-state audit item 16; pure rules in `lasting_status.rs`, `streams::logging`, `sync_auto::SyncWaiting`, `update::status`):
  * *Keychain unavailable.* When the system keychain does not answer (or the wait was cancelled), the first connection says so in a toast, and the reason is kept for the session (`lasting_status::keychain_failed`). Every later tab's SSH password or key passphrase question, and the RDP/VNC password box, shows "Saved passwords are not being used: ..." until the keychain answers (a successful "Try again" or read) or the secret backend changes.
  * *Logging stopped for a tab.* "Stop logging this tab" survives reconnects (`LogMeta::stopped`). When the settings in force would log the tab, it shows "LOG OFF" on the tab, as a status bar chip (click starts logging) and as "Log off" on the toolbar Log widget (click starts logging). Starting clears it.
  * *Sync updates waiting.* The periodic header check keeps the result in `SyncAutoGlobal::waiting`, so every window's status bar shows "Sync updates (rN)" (click opens Sync) and Settings, Updates and sync, shows the line with **Dismiss**. It goes when the updates are applied (the Sync dialog's apply, or a later check that finds nothing newer), when the check is turned off, or when dismissed; a dismissal covers that revision only and lasts until the app is restarted (it is not stored). The toast is made once per file, across windows.
  * *Update checks off, skipped version.* See `docs/features/updates.md`: the Updates row names why the automatic check is off, and a Skipped version row has Reset.
* **Secrets**: the store resolves the backend once (OS keychain when it works, else the encrypted vault). With the vault, the
  master password is created on first need, asked once per run when a connection has a saved password, lockable, changeable, and
  locked automatically after the idle time set in Settings. Secrets are never shown unless revealed after re-entering the master
  password.
* **Themes**: built-in and user themes drive both the terminal and the window chrome (contrast-checked so light themes are
  readable); `.itermcolors` import, live preview, per-bookmark override.
  The window chrome is drawn from the `Palette` tokens (`ui/palette.rs`), never from raw theme colours. Each token that
  is drawn on several grounds is checked on all of them (WCAG relative luminance): text 4.5 : 1 (the main text 7 : 1 on the
  tab bar), dim text (placeholders, "Ctrl+F", the inactive tab number) 4.5 : 1 on the tab bar, dialog, input, terminal area
  and hover row, the accent as text (`accent_fg`: headings, the host-key fingerprint) 4.5 : 1, the keyboard focus ring and
  the active pane border 3 : 1 against both neighbours (the ring is 2 px, drawn outside the control so a selected state
  stays visible inside it), a disabled control a flat neutral fill with a 4.5 : 1 label (never the red or blue fill).
  Derived tokens adapt: when a theme's accent is too weak for text, `accent_fg` is a lighter or darker variant of it
  (the fill keeps the theme's accent); a too-light accent fill is pulled toward the ground until the ring is 3 : 1 from
  it; dim text and the ring move toward white or black as far as needed. This applies to imported themes too, so a theme
  can look different from its own file in the chrome, never unreadable. Not covered: contrast over a background picture or a see-through window, and per-profile theme overrides (same derivation, not asserted by the test). The sidebar button shows "sidebar shown" as a
  pressed-in look (fill and a bar under it), not by colour alone. Segmented controls draw the ring inside (their box clips anything outside). The unit test
  `every_builtin_theme_meets_the_contrast_floors` fails below these floors for any built-in theme.
* **Import / export**: JSON export (passwords only when encrypted with a passphrase; it proposes a file in your Documents folder
  (`NEKOTERM_EXPORT_DIR` overrides), asks before replacing a file and never writes over the live database), import of NekoTerm
  exports only, with Skip / Overwrite / Duplicate (copies are titled "name (copy)", "name (copy 2)", ...) and a dry-run preview;
  the passphrase field appears as soon as the chosen file is found to hold saved passwords. The
  preview's exact bytes and options are what gets applied, and a file that adds commands, startup input or moved hosts needs an
  extra confirmation.

* **Split panes, tiled** (`ui/panes.rs` the tree and the workspace, `ui/tiles.rs` geometry, `Root::layout_view` the renderer): a
  tab owns a tree of splits (n-ary, a ratio per child, no split with fewer than two children, no split directly inside a
  split of its own axis, every pane once) and names its active pane; every pane's session state is in one map keyed by pane id,
  and the tree, the map, the active pane and the zoom are only changed together by `Workspace`
  (`Workspace::check` states the rules; a debug build asserts them after every change). Actions: split right / down / along the
  longer edge (on an SSH, telnet or serial pane: another session to the same host, its bookmark or its quick-connect address; on a
  local pane or a Files pane: a local shell with the default profile; on a Private pane: a local shell and a toast saying why, because
  nothing about a Private connection was saved to open again), the same three always with a local shell ("with a local shell"), close pane, focus pane (left, right, up,
  down, next, previous), resize pane (a percentage of the split) and zoom. Default chords (none taken by the terminal-use rules in
  `actions.rs`): Ctrl+Shift+D split right, Ctrl+Shift+S split down, Ctrl+Shift+W close pane (the tab with it when it is the only pane), Ctrl+Shift+Z zoom, Alt+Shift+arrows
  focus, Ctrl+Alt+Shift+arrows resize; the others are in the palette. A pane is never smaller than 200 x 100 px: a split that
  would make one is refused with a message, and a resize, a divider drag or a shrinking window keeps every pane at that minimum
  while the space allows it. When the active pane closes (or ends) the next pane in layout order takes the keyboard, else the
  previous one. Zoom shows the active pane at the tab's full size and ends when another pane becomes active, the zoomed pane
  closes, one pane is left, or a split, a resize or a focus move is asked for; a hidden pane ending leaves it alone. A zoomed tab says so twice: a small "zoom" marker beside its title on the tab strip, and a
  "Zoomed, 1 of N" chip at the bottom right of the zoomed pane (N counts the hidden panes); a click on the chip is the zoom action
  again. Both are worked out at every draw from the tab's zoom and layout (`Tab::zoom_indicator`), never stored, so they follow a
  pane that closes or is added and are gone when the zoom ends. A press on a
  pane makes it the active one. A prompt (host key, password, login) never stays hidden: it ends a zoom that hides it (or
  refuses to start one), and a waiting pane that is not the active one has its border in the attention colour and marks the tab.
  A split whose connect finishes late adds its pane to its own tab and leaves the shown tab and the keyboard where they are; one
  whose target pane closed meanwhile is dropped with a message before any unlock or confirmation is asked for. A divider is
  identified by the two panes beside it, so a drag that outlives one of them moves nothing. Each pane's size is its own
  (`Workspace::pane_rects`) and a session that (re)starts begins with it. Closing a tab removes all its panes as one batch.
  The close-tab confirmation acts on the panes present when it is answered. Sizes are computed once per layout change (`Root::apply_sizes`) and sent to a terminal only when
  its grid changes. Closing a tab asks once and says how many sessions end. Not built yet: floating panes, drag to rearrange,
  arrange commands, snap, tear-off, saved layouts, dimming ([TRACKER.md](../TRACKER.md)).

* **Broadcast typing** (`ui/broadcast.rs` the state and the pure functions, `Root::typed_in` / `paste_in` the delivery,
  `Root::broadcast_bar`): what you type in the active pane also goes to other panes, from the command palette ("Broadcast
  typing to this tab's panes", "Broadcast typing to all tabs", "Stop broadcast typing"), or Ctrl+Shift+F3 (this tab), Ctrl+Shift+F4 (all tabs) and Ctrl+Shift+F5 (stop). The first press of a start chord asks (and remembers), so it is
  never turned on by a slip; a chord bound to a start action in an imported file asks before its first run, like a binding
  that opens a bookmark, and none of these actions can take the copy and paste chords. Scope "tab" takes the eligible panes of the
  tab it was started in and **belongs to that tab: showing another tab ends it** (with a toast). Scope "all tabs" takes
  every eligible pane of every open window, hidden tabs included. The set is taken **once**, when broadcast starts, and never
  again: a pane or tab created later does not join (typing in it goes to it alone, and the bar says "Typing goes to this
  pane only"); start again to include it. Closing panes shrinks the set. Broadcast ends by itself, with a toast saying why,
  when fewer than two panes are left, when the pane being typed in closes, or (scope tab) when another tab is shown, its tab moves to another window or its window closes. There is one broadcast in the whole app (`ui::broadcast::Owner`, kept by the window hub); starting one in another window ends the running one, and the toast ("another window started broadcast typing") appears in the window whose broadcast ended. Panes do not keep their own copy: each pane's flag is derived from the owner by `Root::derive_broadcast_flags` after every change. A tab being moved between windows keeps its panes in the broadcast (the hub marks them in flight); stopping from a window that does not show a "This tab" broadcast of another window does nothing to it; an "All tabs" broadcast ended by a cause in a window says why in that window.
  Broadcast: typed text, keys (Enter, Ctrl+C, arrows, ...), committed text and paste. Not broadcast: mouse, wheel and
  scrollback keys, selection, copy, resizing, app actions. Each receiving pane encodes a key with its own terminal modes
  (application cursor keys, bracketed paste), and its session log records input exactly as it does for typing in that
  pane (off unless the log was asked to keep input; hidden at password prompts). A pane receives only while it is at its
  terminal: not while it shows a prompt of the app (password, passphrase, host key, keyboard-interactive, telnet login
  automation, including a telnet login that has not reported yet), is connecting or reconnecting, has lost its link or has
  ended. A member that stops being eligible **leaves the broadcast for good**: it does not rejoin when it comes back (a
  half-typed command plus Enter must never land in a pane that returned), it shows "Left the broadcast" until broadcast
  ends, and starting broadcast again includes it. A key typed while the active pane shows such a prompt goes to that
  prompt only. **A secret is never broadcast to a pane that would show it**: when the typing pane's input is hidden (a
  no-echo `read -s`, `sudo`, a telnet login with the server echoing), it goes only to receivers whose own input is hidden
  at that moment; every other receiver gets nothing of it and leaves. The same holds for paste. While on, a bar under the
  tab strip says "Typing goes to N panes" (with how many are in other tabs, hidden by a zoom, or left) and has a Stop
  button; every receiving pane has a border in a magenta that is neither the active pane's accent nor the attention colour
  (the active pane keeps its accent border with the broadcast ring inside it). A paste with any line break to several panes
  asks once ("Paste N lines into M panes?", with the same preview as the single-pane question, `paste_confirm.rs`, `paste_dialog.rs`); when the set changes while the question is open the paste goes only to panes
  that were promised it and still receive, and nothing when broadcast ended. Not built: a picked subset of panes, per-pane
  opt-out toggles, broadcast across windows, sending a saved command ([TRACKER.md](../TRACKER.md)).

* **Discoverability** (`discover.rs` pure rules, `discover_ui.rs` dialogs). The tab bar has a keyboard button and a command-palette button next to the gear, and every icon-only button there (hamburger, gear, tab +, tab x, these two) has a tooltip with its shortcut from the live keymap. The keyboard button (palette entry "Keyboard shortcuts") opens (Ctrl+Shift+/, also Ctrl+?; F1 is not bound by default so programs keep it) a searchable sheet of every action that has a key now, grouped by area (Tabs, Panes, Terminal, Connections, Sidebar and bookmarks, Passwords and data, Application); it is built from the keymap every time it is drawn, so rebinds and imported keyboard presets show. **The sheet is read-only**: no row has an edit control or captures a key, and **clicking a row does nothing** (decision: running an action from a list that is for reading would make looking change things). A row whose key is also bound to another action says "(conflict: does nothing)", because a shared key runs neither. The keyboard and palette buttons are drawn as line icons (`ui/icons.rs`), not font glyphs. **Edit shortcuts** closes the sheet and opens Settings, Keybindings, where recording, conflict warnings, reset and Save live. About (palette entry "About NekoTerm", Settings, Updates and sync, "About NekoTerm") shows the version and release type, the build commit when recorded, the update channel (and that it follows this build) and when the last check completed (or "Automatic checks are off" when updating is off in this build, the setting is off, or this is a temporary or test profile); Copy puts the same text on the clipboard, and it has a Check for updates button. The terminal's right-click menu also lists Copy the last command's output and Scroll to the previous / next prompt, with their keys.
* **Keyboard ownership** (`ui/focus.rs`): exactly one layer owns the keyboard (menu, palette, topmost dialog, quick connect,
  the sidebar when the user put the keyboard there, a prompt in the active tab, terminal) and it is derived from state. True
  modals (menu, palette, dialogs) are modal; an in-tab prompt is not: a click on the sidebar or its search box gives that layer
  the keyboard and nothing is redirected into the prompt, which gets it back by a click on it, Esc in the sidebar or selecting the tab. One function (`Root::sync_focus`) moves focus between
  layers and tabs, after every state change and again one frame after any frame in which focus is somewhere the owner does not
  accept; views only ask (an SSH tab emits "wants focus") and are granted it only when they are the owner. No key reaches a terminal
  unless the terminal is the owner (checked in the terminal itself, so it holds even before focus has been moved; a mouse press on a
  terminal is the user's own move to it and is honoured except under a menu, palette or dialog), and a key that
  arrives while focus is on a view that is not the owner is dropped, never replayed. A prompt in a tab that is not shown shows a dot
  on the tab instead of taking the keyboard. `scripts/e2e-focus.sh` drives these cases (Settings open over a live shell, a tab that
  ends under a dialog, a prompt arriving in a background tab).
* **Secret lifetime and binding** (two invariants, written where they are enforced): (1) nothing decrypted outlives the lock
  it was decrypted under (`nekoterm-store/src/lease.rs`: one lock generation, taken before decrypting and checked at the moment of
  use by every holder: a connection attempt's saved secrets, a `flow::prepare` result, the connection test, the "save password"
  offer; locking wipes them at once, a result that arrives after a lock is discarded and the connect waits behind an unlock, the
  connection test is cancelled by the lock and by closing the editor); (2) a saved secret is only used for the destination it was
  saved for (`nekoterm-store/src/binding.rs`: each password, proxy password and jump-host password is saved with its destination and
  a keyed digest of its value in the table `secret_bindings`, whichever backend holds it; `flow::prepare`, the connection test,
  export and the saved-passwords manager read it only through `read_secret`, which refuses a secret whose recorded destination
  differs from the bookmark's current one, whose digest does not match the value just read (a half-finished save, a keychain
  entry changed elsewhere), or that has no digest (saved before this version: enter it once more); saving refuses a bookmark that has
  moved; an export carries only secrets that pass, each with its destination, and an import accepts a secret only for that destination).
  Retargeting still deletes the old secrets, but that is housekeeping: a keychain that refuses the delete leaves a secret that is never
  used. The proxy password is not copied into the connection options: the engine asks for it (`Prompter::proxy_password`) when it
  dials the proxy, from the same lease).
* **Secrets in memory**: an SSH tab keeps no decrypted secret. Saved passwords are loaded for one connection attempt (also for every
  reconnect, which asks for the unlock again when the vault is locked) and dropped when it ends; locking the vault also drops the
  "save this password?" offer and anything revealed in the saved-passwords manager. Connects that wait for an unlock are queued per
  tab behind one Unlock dialog, which says what waits for it ("... and 2 more things are waiting"); cancelling it drops them, and
  unlocking for another purpose starts nothing. An offer that goes away (dismissed, expired, withdrawn, its tab closed, the vault
  locked) takes its wait with it, and an Unlock dialog opened for the queue closes when nothing waits any more. The save offer is a bar
  inside the tab (never focused, Enter does nothing to it, gone after two minutes). It stays until the password is saved: Save
  with a locked or missing vault goes through the Unlock dialog and completes afterwards (the two minutes do not run while that dialog
  is open); it is withdrawn when the bookmark is retargeted, when the vault locks or when the tab closes. The vault locks itself after 15 idle
  minutes unless Settings says otherwise (one clamp, `settings::clamp_auto_lock_minutes`: at most 1440, used by the lock timer, the Settings field and the registry range; the setting is hidden while no vault exists or is in use). Masked fields hold at most 512 characters in storage
  reserved up front (typing never leaves a freed copy), show no word boundaries, do not take part in IME composition and never give their text to the
  platform. Limit: while a revealed secret is shown, gpui keeps its text in the shaped-line caches for a few frames, and the text
  was a `String` copy made for drawing; reveal lasts ten seconds. With the OS keychain backend there is no password to re-enter,
  so "Reveal" asks for a second explicit confirmation and says that the protection is the operating system login (not exercised
  here: the sandbox has no keychain). The temporary profile after a failed store open always uses an in-memory vault, never the
  keychain, and shows a banner.
* **Text from outside** (server titles, imported titles and group names, error text): `ui/display.rs` strips control and bidi
  characters, turns line breaks into spaces and caps the length at every place such text enters the chrome (tab strip, window
  title, dialogs, toasts, sidebar rows).
* **Cursor blink** stops after 10 s without typing or output (the cursor stays solid; typing starts it again). gpui 0.2.2 repaints
  the whole window for every frame and has no damage region, so a blink frame cannot be limited to the cursor cell; with software
  rendering each frame costs about 50 ms of CPU (`scripts/perf-blink.sh`), almost all of it in the software rasteriser.
* **Allocator**: glibc is limited to one malloc arena (`alloc_tuning.rs`). Typing a search with 5,000 bookmarks used to grow the
  resident set by about 20 MB that never came back (not a leak: the row list is built on a worker thread and freed on the UI thread,
  and each worker thread kept its own arena); it is now about 3 MB.

## Find in the terminal, reconnect history, close questions

* **Find bar** (`find.rs` the pure model, `view/find_ui.rs` the bar and its keys, `view.rs` the highlight painting). The action
  `find_in_terminal` (Ctrl+Shift+F, palette, right-click menu "Find in terminal") opens a bar in the pane's terminal view, so it works for
  local, SSH, telnet and serial panes alike. Plain Ctrl+F is never taken. The search runs over the
  whole emulator grid, scrollback included, with `alacritty_terminal`'s `RegexIter`; the query is escaped unless the regex switch is on, and
  the case rule is written into the pattern (the emulator's own default is smart case). Matches are kept in stable rows
  (`Grid::scrolled_lines() + line`), so they stay put while output scrolls, and the current match survives a new search of the same query.
  A search of a new query picks the match nearest above the bottom of the view. The search is a `Scan`: chunks of 400 lines (a wrapped
  line kept whole), each slice at most 20 ms under the terminal's lock, the rest in later turns of the event loop, so a huge scrollback
  never holds the window; typing and resizing are debounced (150 ms), output re-searches at most every 250 ms, and `last_search` is stamped
  before a search starts. Stops: 10,000 matches or 100,000 regex hits ("search stopped at N" in the count); a pattern that yields an
  empty match is refused; the query is cut at 1,000 characters. The field is part of the pane's focus handles
  (`TerminalView::handles`), so the focus model treats it as the pane's; keys the bar uses (Enter, F3, Esc, Alt+C, Alt+R) are taken in the
  capture phase, and a key that bubbles up from the field never reaches the shell. A local shell that restarts searches again.
* **Reconnect keeps the text** (`history.rs`). A reconnecting SSH, telnet or serial tab starts a new emulator and takes the old grid into
  it (`carry_grid`, the old emulator is left empty, so the text exists once): the new emulator's own modes, title, tab stops and colours
  stay at their defaults, so nothing the old remote set can leak; a program on the alternate screen is not kept (the shell screen under it
  is), and neither are the old prompt marks. The dim marker line is written below the last used row by the parser thread just before the
  new session's first output (`write_marker`), so a connection that fails at once leaves none. The tab keeps the emulator of the last
  session that has text (`kept`), so a failed attempt does not lose it. The terminal view is new, so an open find bar closes.
* **Close questions** (`close_ask.rs`). `needs_question(live, session)`: a live remote session always asks. A local shell is idle, and
  skips the question, only when shell integration says it waits at its prompt (`ShellState::prompt_state`: the last mark is a prompt with
  no output mark after it, and the shell has sent an output mark (C) at least once in this session: PowerShell without PSReadLine never sends C, and a nested PowerShell prompt sends no marks), `platform::shell_in_foreground` says the shell is in the foreground (not `platform::foreground`, which gives nothing for a PowerShell: an idle PowerShell tab always asked until the rc.4 on-screen pass), and `platform::session_procs` finds no other live
  process in its session (Linux `/proc`; Windows: no live descendant of the shell on any console, so a GUI program or a `Start-Job` worker asks; work on other threads of a PowerShell, `Start-ThreadJob` and runspaces, is not seen). Anything
  else asks: no marks, an `exec`ed or profile program, in-process work (PowerShell, batch builtins), a background job, "cannot tell". An
  ended session never asks. Used by close tab, close pane and quit.

## Reordering tabs

A tab can be dragged along the strip (gpui drag and drop: the drag value `TabDrag` carries the tab's id, gpui starts it after the pointer moves a couple of pixels, so a click without movement still selects). While it is dragged, a line between tabs shows where it would land (the left or right half of a tab picks the gap before or after it); releasing over the strip drops it there, releasing anywhere else or pressing Esc cancels (Esc is not typed into the terminal). Dropping in the gap next to the tab itself does nothing and shows no line. The way in without a mouse: the actions "Move tab left" and "Move tab right" (Ctrl+Alt+PageUp / PageDown, in the palette) move the shown tab one place and stop at the ends, and the same two entries, with "Close tab", are in the menu of a right click on a tab (an entry with nowhere to go is greyed). `Workspace::move_tab(from, to)` only reorders `tabs`: the shown tab stays the same tab (by id, not index), each tab keeps its panes, active pane and zoom, and `Workspace::check` holds. The geometry is pure (`ui/tab_drag.rs`: `slot_in_tab`, `drop_move`, `step`) and the window side is `root/tab_menu.rs`. The strip does not scroll by itself while a tab is dragged: with more tabs than fit, drop on a visible gap, or use the move actions. A drag in progress is ended when the window loses focus (Alt-Tab), so no ghost or line stays behind. Dropping on the terminal area docks the tab, see below.

## Dropping a tab onto a pane (dock as a split)

While a tab is dragged, the terminal area of the shown tab shows a drop-zone overlay: the pointer is on one side of the pane under it (the pane is cut along its two diagonals into four triangles, so the nearest edge wins), and that half of the pane (left, right, top or bottom) is tinted with an outline. Releasing there moves the dragged tab's whole pane tree into the shown tab as a split beside that pane (`DropTarget::Dock`; the drop handler is on an overlay over the tiled area). The dragged tab disappears from the strip, and every pane keeps its id and its session: only the layout trees move, nothing is closed or reconnected. You drag a tab from the strip onto the content of the tab that is shown (not onto another tab in the strip, and not onto a tab that is not shown). A side where the panes would fall under their minimum size (counting the mark strip a marked pane in a split gets) is tinted in the warning colour with "Not enough room" and a release there is refused with a toast. Releasing outside the area, over a divider, or pressing Esc cancels. A dragged tab that was zoomed loses its zoom without notice (the zoom belonged to the tab that goes). After the move the window follows the panes it has now (`apply_to_panes`: profile picture, effect, theme), as on a tab switch; that call needs a window and has no pure seam, so it is covered by this note and by review.

Rules, tested without a window in `ui/dock.rs`: the moved tree joins the target's parent split when it has the same axis (sharing the target's space equally; other panes keep their sizes; a moved split of that axis merges in), otherwise the target becomes a two-child split (`Layout::insert_beside`, built on `normalize`). The shown tab stays shown (by id), the moved tree's own active pane becomes the tab's active pane so the keyboard follows it, and the target tab's zoom ends first (a zoomed pane is a valid target). Tab numbers follow the new order. Dropping a tab on itself does nothing. If the result would leave a pane under the minimum size (`fits`, the same minima as a split), nothing moves, the zoom stays, and a toast says "There is not enough room to dock this tab here." Marks, Private tints and the broadcast set are derived from the panes or keyed by pane id, so they follow the moved panes; a broadcast started for one tab keeps working only while that tab is shown, as always. There is no undo, and pulling a pane back out into a tab is not built. `Workspace::dock_tab` is the one entry point; the window side is in `root/tab_menu.rs`.

## Tab numbers

The first eight tabs show a small dim number at their start, and the last tab shows 9 once there are nine or more tabs (the tabs between carry none). It is worked out from the tab's place in the strip each time the strip is drawn, never stored, so it follows a reorder, a close and a new tab (`ui/tab_number.rs`: `label`, tested with `Workspace::move_tab`). Ctrl+Alt+1 to 8 (the `switch_to_tab` action, now with default chords) go to those tabs and Ctrl+Alt+9 goes to the last tab, whatever its place, as in Windows Terminal. The chords are Ctrl+Alt, not Alt+digit, which readline and full-screen programs use; they are rebindable like any chord, and a chord the user already bound to something else keeps that binding (`NEW_DEFAULTS`). On a keyboard layout where AltGr+digit types a character, Windows reports AltGr as Ctrl+Alt. The key handler (`ctrl_alt_is_text` in `root.rs`) lets a Ctrl+Alt key without Shift through as text when its character is printable and is not the key itself (AltGr+7 giving `{`), so it is not taken by the shortcut; a layout whose AltGr+digit gives the digit itself, or no character, still runs the shortcut, and those chords can be rebound in Settings. Not checked on a real AltGr layout. The numbers can be turned off with "Show tab numbers" on the Window page (`ui.tab_numbers`, on unless set to false).

## Widget kit

The widget kit (`crates/nekoterm/src/ui/`) is in-house because gpui 0.2.2 ships few widgets: text input (selection, clipboard, IME,
masked), multi-line text area, buttons, checkbox, radio, segmented control, select, number field, virtual list and tree, scroll
container, modal, context menu, tooltip, toast, tab strip and the splitter (sidebar and panes). One focus model (`ui/focus.rs`) derives the
single keyboard owner from state.

## Tab labels, rename and splitting a remote pane (rc.4)

* **A tab's label is stable** (`tab_label.rs`, pure functions with tests; `Workspace::refresh_titles` in `ui/panes.rs`). It is the
  name the user gave the tab, else the label of the tab's first (origin) pane: the shell's short name for a local tab
  ("PowerShell", "Command Prompt", "Git Bash", "bash"; the directory a shell reports never renames the tab, it shows in the window title),
  and for SSH, telnet and serial the bookmark's title or the quick-connect address. It does not follow the focused pane and the
  program's own terminal title (OSC 0 and 2, often an install path or a command line) never replaces it. That title, sanitised
  with `display_text`, is shown under the label in the tab's tooltip. A label is one clean line, cut with an ellipsis at 60
  characters; the strip also ellipsises it to fit, and a tooltip shows the full text. Tabs share the free width (160 px to start,
  110 px at least, 280 px at most), then the strip scrolls. The questions about a running session ("still has a running session")
  use the same label (a pane's own label for a pane question).
* **Rename tab**: palette action "Rename tab", the tab's right-click menu and a double click on the tab. It opens a small
  dialog with the current name selected (an inline edit would need a new keyboard layer in the focus model, and could not be
  tried without a window). An empty name gives the automatic label back. The name belongs to the tab for its life, survives
  moving the tab and closing the origin pane, and is written to the update-restore snapshot (`update/restore.rs`, field `name`
  of the record of the tab's origin pane) and put back on the reconnected tab.
* **Split a remote pane**: plain Split right / down on an SSH, telnet or serial pane opens another session to the same host:
  the bookmark it came from, else the quick-connect address (both through the ordinary connect flow, so host-key, unlock and
  password questions are asked as for any new connection). The pane's right-click menu says "Split right (same host)". A
  **Private** pane saved nothing, so there is no address to open again, and a second private connection is the person's to ask
  for: its split opens a local shell and a toast says so. Local panes and Files panes keep opening a local shell. The palette
  keeps one explicit variant: "Split pane ... with a local shell" (any pane). The "Split pane ... with the same bookmark"
  actions were dropped after rc.4 as redundant: a stored or imported binding that names one binds the plain split in the same
  direction, with no problem reported, and is written back as stored until the plain split's key is changed in Settings.
* **Default keys added in rc.4** (through `NEW_DEFAULTS`, so a chord the user already bound to something else stays theirs
  and the action goes without its default): Reconnect this tab Ctrl+Shift+R, New group Ctrl+Shift+F6, broadcast to this tab Ctrl+Shift+F3, to all tabs
  Ctrl+Shift+F4, stop broadcast Ctrl+Shift+F5. They are function keys on purpose: Ctrl+Alt+Shift+letter is what AltGr+Shift+letter produces on some layouts.
* **Review follow-ups (rc.4).**
  * A local tab shows the running program's own title after its stable label, in dimmer text and cut short with an ellipsis
    ("PowerShell · vim notes"; `tab_label::local_secondary`). A shell's default title (its own path) and a title equal to the
    label are not shown. It is for reading only: the stable part always comes first and the label never takes it.
  * A tab keeps an **origin** pane (`Tab::origin`, set when the tab is made): its label is the tab's automatic label for as long
    as that pane exists, then the first pane of the layout takes over. The update-restore snapshot puts the tab's name on the
    origin pane's record. `feat/drop-tab-to-split` (dock a tab as a split) must keep the target tab's origin and name when it
    joins the layouts.
  * Rename tab: the field starts with the name the person gave (empty when there is none), never the automatic label. An answer
    equal to the automatic label, or that label cut with "…", means no name (`tab_label::name_to_store`).
  * A tab that was retargeted with "Edit and retry" is called by what it is connected to now (its label follows the edit), and a
    plain split of it opens a local shell with a toast, never a session to the bookmark or address it was opened from.
  * A split of a quick-connect pane writes nothing to the history and starts in the source pane's "Save as bookmark" phase:
    it never makes an offer of its own.
  * A held key repeats none of: split (any of the three), reconnect, rename. Reconnecting a live session always asks, whatever
    "confirm on close" says; a session that is down reconnects at once.
  * The new default keys avoid Ctrl+Alt+Shift+letter: on some layouts AltGr+Shift+letter types a letter (Polish programmers'
    Ą, Ś, Ź), and the key handler now lets any Ctrl+Alt key whose text differs from the key (ignoring case) through as text, Shift
    or not. The broadcast defaults are Ctrl+Shift+F3 to F5; Ctrl+Shift+F1 and F2 are unbound by default.
