# UI design proposal

Status: design agreed. The owner decided D1–D9 on 2026-11-26 (section 8); the ordered work list is section 7. Nothing here is built. Transparency, Mica and background images are measured on the test machine (see section 5); a few follow-up measurements remain. Written 2026-11-26 by the Windows design session.

The brief (owner, 2026-11-26): a modern UI with a good workflow. Failings to avoid: hard to tell what a setting does, long scrolling menus, many command-line-style typed fields, crude look. Wanted: highly customizable; drag-and-drop buttons on a toolbar above the terminal; terminals side by side, stacked, cascaded or snapped to areas; transparency to the desktop; background images.

How claims are marked:
- **[read]**: read in the source (gpui 0.2.2 from the local cargo registry, or this repo at `main` 3044939 / `feat/telnet-serial-ui` 5889513).
- **[ran]**: run on the Windows ARM64 test machine (Windows 11 26H1 build 28000, ARM64, NVIDIA N1X), results in [Measured on the test machine](#measured-on-the-test-machine).
- **[docs]**: from another project's documentation, linked.
- **[unverified]**: neither read nor run.

Contents: [1 Current state](#1-current-state) · [2 Layout model](#2-layout-model) · [3 Settings](#3-settings) · [4 Toolbar](#4-toolbar) · [5 Transparency and background images](#5-transparency-and-background-images) · [6 Other terminals](#6-what-other-terminals-do) · [7 Work list](#7-ordered-work-list) · [8 Decisions](#8-decisions)

## 1. Current state

All **[read]** in `crates/nekoterm`.

| Area | Today |
|---|---|
| Windows | One OS window, opened in `main.rs` / `window_hub.rs` (`open_new_window` and tear-off windows) at 1000×640 with a 640×480 minimum window size (`window_hub::MIN_WINDOW_WIDTH` / `MIN_WINDOW_HEIGHT`). App-global state (store, services, snapshots) lives in `AppRuntime`. |
| Tabs | `Root { ws: Workspace<PaneState> }` (`ui/panes.rs`): tabs with a layout tree, plus one map of pane id to session state. Each tab has exactly one pane for now (`Local`, `Ssh` or `Stream`). Tab strip in `ui/tabs.rs`. |
| Splits | None for terminals. `ui/split.rs` is a single resizable splitter between sidebar and content. "Split panes" is in the tracker's build order, not started. |
| Focus | One derived keyboard owner (`ui/focus.rs`). Places are sidebar, terminal, dialogs, not individual panes. |
| Actions | `actions.rs`: a fieldless `enum Action` (20 entries) plus an `ACTIONS` table (id, title, default chords). Overrides live in `AppSettings.keybindings`. A command palette exists (`palette_view.rs`). Actions cannot carry arguments. |
| Settings | Modal dialog (`settings_ui.rs`, 1,291 lines), five sections: General, Terminal, Themes, Keybindings, Secrets. Built from hand-written `form_row` calls. Changes are written straight to the store and applied live. Shell arguments are a typed field. No search. |
| Per-connection overrides | A bookmark's sparse `overrides` (theme, font family, font size) and the profile it names (`profile_id`); named profiles with Settings, Profiles (`docs/profiles-proposal.md`). |
| Terminal background | `TerminalView` fills its area with the opaque theme background (`view.rs` `.bg(bg)`). |

## 2. Layout model

### Proposed hierarchy

```
App (one store, services, settings, themes)
└── Window (OS window; any number)
    └── Tab (a workspace; owns a layout)
        ├── Tiled tree: Split { axis, children[], ratios[] } | Leaf(PaneId)
        ├── Floating layer: [(PaneId, rect relative to tab area, z)]
        └── Zoomed: Option<PaneId>
            └── Pane (one session view: Local / Ssh / Stream / Files (SFTP, built as an `SshView` in files mode), later RDP)
```

- **Pane** stays what `enum Pane` is today: one session and its view. It becomes the leaf of a layout instead of the whole tab.
- **Tiled tree** is n-ary (a split node has 2 or more children with ratios), not binary. "Three side by side" is one node, which keeps "arrange evenly" trivial and resizing predictable. Removing a pane collapses single-child nodes.
- **Floating layer** holds panes that sit over the tiled area at a free position and size. This is where "cascade" lives. A floating pane can be docked back into the tree by dragging it onto a drop zone.
- **Zoom** shows one pane full-tab without changing the tree.

### Operations

| Operation | How |
|---|---|
| Split | Split right / down / auto (longest edge, as in WT and Ghostty). New pane is a local shell, a duplicate of the current session, or a chosen bookmark. |
| Rearrange by drag | Drag a pane by its header. While dragging, the target pane shows five drop zones: left, right, top, bottom (split there) and centre (swap). Dropping on the tab strip moves it into that tab; dropping on the "+" makes it a new tab. gpui has in-window drag and drop (`on_drag`, `on_drag_move`, `on_drop` in `elements/div.rs`) **[read]**. |
| Arrange | One-shot commands on the current tab: even columns, even rows, grid, main-plus-stack (one large pane and the rest stacked, like tmux's main-vertical), cascade (moves all panes to the floating layer, offset diagonally), tile (all floating panes back into a grid). |
| Snap | Dragging a floating pane to an edge or corner of the tab area shows snap targets: halves, quarters, thirds. Keyboard: the palette's "Snap pane to ..." actions (no default keys since the new-user pass; Ctrl+Alt+arrows are left to the programs in the terminal). These are in-window regions; see the next point for screen regions. |
| Focus and resize | Move focus by direction or in order; resize by keyboard step or dragging a divider. Unfocused panes can be dimmed (setting, with a floor so they stay readable, as Ghostty does). |
| Broadcast | Send input to all panes in the tab or a picked set (the tracker's "Batch input"). Always visible: a coloured border plus a toolbar indicator, click to stop. First version built: the shown tab or all tabs, a bar with Stop instead of a toolbar item, no picked set (`docs/features/application-shell.md`, "Broadcast typing"). |

### Screen regions and OS windows

"Snap to areas of the screen" can mean two things, and gpui constrains the second:

- **Inside a window** (above): fully under our control, same on every platform.
- **OS windows on the desktop**: gpui 0.2.2 can open several windows (`App::open_window`) and set size and position only at creation (`WindowOptions.window_bounds`); after that it offers `resize`, `zoom`, `toggle_fullscreen`, `start_window_move`, but no "move to x,y" **[read]** (`platform.rs`, `PlatformWindow`). So:
  - Let the OS do OS-level snapping. On Windows 11, Snap Layouts appear when hovering the maximize button; gpui maps an element marked `WindowControlArea::Max` to `HTMAXBUTTON` in `WM_NCHITTEST` **[read]** (`platform/windows/events.rs`), so a custom title bar can keep that. Not tried on the test machine **[unverified]**.
  - "Arrange my NekoTerm windows into halves" would need per-OS code through the native handle: `SetWindowPos` on Windows (no admin needed), `NSWindow` frames on macOS, X11 configure requests. Wayland does not let clients position their own windows, so that feature cannot exist there. Recommendation: do not build OS-window arrangement in v1.
- **Tear-off**: drag a tab (or pane) out of the strip to open it in a new window. Needs the app/window split below. WT has shipped tear-off bugs (panes dropped on tear-off, [microsoft/terminal#18627](https://github.com/microsoft/terminal/pull/18627); crash on reattach, [#18614](https://github.com/microsoft/terminal/issues/18614)) **[docs]**, so this comes late and gets its own tests.

### Saved layouts and session restore

- A **layout template** is the tab's tree with leaf specs instead of live sessions: kind (local shell profile / bookmark id / telnet / serial), working directory, optional startup command, ratios, floating rects. Stored in a new store table `layouts` (id, name, json, updated_at), exported with bookmarks.
- **Open layout**: from the palette, the toolbar, the sidebar, or the new-tab menu. Optional parameters filled in at open time (Warp's Tab Configs do this with `{{name}}` placeholders [docs](https://docs.warp.dev/terminal/windows/tab-configs)).
- **Save current tab as layout**: right-click a tab (Tabby has "Save layout as profile" [docs](https://github.com/Eugeny/tabby/discussions/5259)).
- **Restore on start** (setting: off / last session / a named layout): restores windows, tabs and layouts, not scrollback, as WT's `persistedWindowLayout` does ([docs](https://learn.microsoft.com/en-us/windows/terminal/customize-settings/startup)). Remote panes come back as "Reconnect" placeholders rather than opening N connections and N password prompts at launch. Decided in D3 (opt-in). One narrow exception: after an update installed from inside the app, the tabs come back once as Reconnect tabs (setting "Bring my tabs back after an update", default on); see `docs/features/updates.md`.

### What has to change in `crates/nekoterm`

1. `Tab { pane: Pane }` becomes a tab that owns a layout. **Implemented** (`crates/nekoterm/src/ui/panes.rs`, branch `feat/pane-ids`) as `Tab { id, title, layout: Layout, active: PaneId }` plus one map `PaneId -> PaneState` on the workspace (the root), not on each tab: an event carries only a pane id and finds its pane in one lookup, and a pane can later move to another tab without its state moving. `Layout` is `Leaf(PaneId) | Split { axis, children: Vec<(Layout, f32)> }` (n-ary, ratio per child; removing a leaf collapses a split with one child). The tab's title on the strip, and the attention marker (any pane with a prompt), come from the tab's active pane. There is always exactly one leaf today and rendering draws the active leaf only. Not built: the floating layer, zoom, `Place::Pane`.
2. Events that views emit (`ViewEvent`, `SshEvent`, `StreamEvent::Close`, `WantsFocus`, `ReconnectRequested`) are routed by **pane id**, not tab id. `close_tab_by_id` becomes `close_pane`, which closes the tab when its last pane goes.
3. `ui/focus.rs` gains `Place::Pane(PaneId)` so the one-owner rule covers panes.
4. `ui/split.rs` becomes a general splitter used by both the sidebar and the layout renderer.
5. App-global state (store, services, `SettingsGlobal`, `ThemesGlobal`, `KeymapGlobal`) moves out of `Root` so a second window does not open the store twice. Only needed for multi-window (item 16 in section 7).
6. Per-tab settings such as `TerminalOverrides` and logging metadata move to the pane.

**Alignment with the Linux rework (`feat/telnet-serial-ui`)** **[read]**: it already moves every tab type onto one path and adds `Pane::Stream`. Asks, so the split-pane work does not have to undo it:
- Keep `enum Pane` as the per-session type and keep the shared accessors (`terminal_view`, `handles`, `focus_handle`) on it. That is the right leaf type.
- Where new code keys anything by tab id that is really per session (`LogMeta`, the overrides on `Tab`, `pane_wants_focus(id)`, `connect_tab_again(id)`), key it by a session/pane id instead, or leave a note that it becomes per pane.
- Do not add new assumptions that one tab equals one session (for example a tab title computed from "the" session).

**Agreed with the Linux session (2026-11-26, decision D8)**: pane ids are not a separate PR. That branch rewrites the same event routing in `root.rs`, so a PR against `main` now would be rewritten by both of its open branches. Instead, in its telnet/serial fix round (which starts once its follow-ups merge), session events (output, exit, resize, title, focus, reconnect, logging state) are keyed by a stable pane id, with one pane per tab for now and no one-session-per-tab assumption. **Done** on `feat/pane-ids`: every `ViewEvent`, `SshEvent` and `StreamEvent` subscription captures a `PaneId` and looks the pane up when the event arrives (a closed pane makes it a no-op), `close_pane` is the primitive (`close_tab` calls it for each leaf; the last pane closes the tab), reconnect, save-password and unlock waits are keyed by pane id, and per-session state (`LogMeta` and its stop flag, the source bookmark id, `TerminalOverrides`) is on the pane. The focus invariant now speaks of the active pane of the active tab. Items 1–3 of the list above that concern event routing are therefore done there. The first version of split panes (`feat/split-panes`, tiled only) adds the layout tree operations and geometry (`ui/panes.rs`, `ui/tiles.rs`), `Place::Pane`, and one splitter for the sidebar and the layout (`ui/split.rs`); zoom is `Tab::zoomed`. The floating layer, drop zones, arrange commands, snap, tear-off, broadcast, saved layouts and dimming are not built (see the tracker).

## 3. Settings

### Principles

1. **Every value has a fitting control.** Fonts: a picker that renders each family. Colours: swatch + picker. Numbers: slider with a number field and units. Choices: segmented control (≤4) or select. Paths: a field with Browse. Lists (shell arguments, environment variables): a list editor with one row per item, not a space-separated string. Key chords: a recorder. Free text only where the value is free text (a startup command).
2. **Every setting explains itself.** Label, one-line description under it, and where useful a "Learn more" expander with the consequence ("Applies to new tabs only", "Uses more GPU"). No raw ids in the UI.
3. **Little scrolling.** Short pages by category, grouped into cards. Each group shows common settings and folds rarely used ones under "Advanced". Long lists (themes, keybindings) get their own filterable list.
4. **Search across everything.** One field at the top of Settings, also reachable from the command palette ("Settings: opacity"). Matches title, description and keywords ("transparent" finds Opacity). Selecting a result opens its page, scrolls to it and highlights it briefly.
5. **Live preview, safe to experiment.** Changes apply immediately (as today). A preview terminal in the Appearance pages shows the result without needing a tab open. Changed settings show a dot and a per-setting "Reset to default". A "Revert changes made since Settings opened" button covers experimenting.
6. **Scopes made visible.** A scope switch at the top of terminal-related pages: *Defaults* / *Profile: X* / *This connection*. A value set at a narrower scope shows as overridden; an inherited one is shown greyed with "from Defaults" and can be overridden with one click.
7. **Platform honesty.** A setting that does not work on this OS (Mica outside Windows 11; blur on GNOME) is shown disabled with the reason, not hidden and not silently ignored.
8. **A file for power users.** "Open settings as JSON" for backup and diffing. The UI stays the primary way; the JSON is validated against the same registry and a bad value falls back to the default with a visible notice (Warp does this [docs](https://docs.warp.dev/terminal/settings)).

### Settings registry

The UI is generated from one declarative table, like `ACTIONS` is for actions:

```rust
pub struct SettingInfo {
    pub id: &'static str,            // "appearance.opacity"
    pub title: &'static str,         // "Background opacity"
    pub description: &'static str,
    pub keywords: &'static [&'static str], // ["transparent", "see-through"]
    pub page: Page, pub group: &'static str, pub advanced: bool,
    pub control: Control,            // Toggle, Slider { min, max, step, unit }, Select(&[..]), Font, Color, Path, List, Chord, Text
    pub default: DefaultValue,
    pub scopes: Scopes,              // GLOBAL | PROFILE | CONNECTION
    pub platforms: Platforms,        // where it works, plus the reason text when not
    pub applies: Applies,            // Live, NewTabs, Restart
}
```

One table drives the page layout, search, reset, scope display, JSON validation, import/export filtering and the docs. Existing settings are migrated into it page by page; `AppSettings` stays the storage format at first.

**Skeleton (item 5, built).** The table is `nekoterm_store::settings_registry` (`crates/nekoterm-store/src/settings_registry.rs`): data plus accessors (`all()`, `find(key)`, `for_row(row)`, `SettingInfo::check_value` for type and range, `validate_map` for a whole document, which calls `AppSettings::validate` for the text and cross-field rules), no UI. Each `SettingInfo` has a stable `key`, the stored `row` (and `field` for a grouped row such as `session_log`), a `Kind` with limits or allowed choices, the `Default`, `scopes`, `portable`, `secret_adjacent`, the current `page`, and title and description from today's window. It has 29 entries: the 18 `AppSettings` rows (17 plain, plus `session_log`, which is one stored row holding 7 entries, one per field) and the 5 generic `ui.*` keys. Where the built shape differs from the sketch above: `key` plus `row`/`field` replace `id` (keys contain dots, so `find()` is the only place a key is parsed); `kind` and `ui_range` replace `control` (the widget choice is left to item 8); `default` can be `Absent(effective)` for keys with no stored row; `keywords`, `group`, `advanced`, `platforms` and `applies` are not in yet.

To add a setting: add the field to `AppSettings` (or a new `ui.*` key), add one `row(...)` or `field(...)` entry to `REGISTRY`, and, if it is exported, add it to `PORTABLE_SETTINGS`. The tests in that file fail until the entry exists and its default equals `AppSettings::default()`; a new enum variant fails to compile in `choice_lists_cover_every_variant` (its `index` match) and then fails the length check until the list is updated. A new generic `ui.*` key needs an entry with its effective default; the app crate's `every_generic_settings_key_in_use_is_in_the_registry` test scans its sources for `"ui.` literals and fails on one with no entry.

**First slice of item 8 (built, merged as PR 36, `feat/settings-search-reset`).** Built on the skeleton: `SettingInfo` gained `keywords`; the registry has `search` (every word must match the title, a keyword, the page name or the description, case-insensitive; title beats keyword beats page beats description), `is_changed` (against the default; an absent `ui.*` key counts as its effective default), `reset` (a typed row gets its default, an extra key is removed), and `changed_between` / `restore` for revert. The key bindings list and the secret storage choice are not resettable or revertible from the generic control (the first has per-action reset, the second must warn that saved passwords are not moved). In the window: a search field at the top, focused on open; a printable key typed with no text field focused goes to it; Up/Down move through the results, Enter opens one, Esc clears and then closes. A changed row shows a dot and "Reset to default"; "Revert changes made since Settings opened" appears while anything revertible differs from the snapshot taken at open. A reset or revert is written in the same store call as any edit still waiting in the debounce queue, last. Search made obvious (rc.3): a magnifier at the left of the field, a "Ctrl+F" hint at the right while it is empty, and Ctrl+F in the dialog focuses the field and selects its text (the chord is the key named "f", so a layout without a Latin F may not have it; the text and placeholder are clipped to the field's padded content box, before the hint). The field keeps its input styling and the dialog height is unchanged. Not done yet: page restructuring, the JSON view, the preview terminal, scopes and profiles, command-palette entries ("Settings: opacity"). Scrolling to a row uses the row's painted bounds; it has not been run on screen.

**Second slice of item 8 (built, merged as PR 49, `feat/settings-json-v2`): "Open settings as JSON".** `nekoterm_store::settings_json` (no UI, no file access) and `settings_ui/json_view.rs`. The file holds the settings that are portable and not secret-adjacent (the export allow-list: font, theme, scrollback, cursor, copy on select, confirm on close, keybindings, history caps), one key per registry key in registry order, after a `_comment` field. Machine-local settings (secret storage, auto-lock, default shell, session logging) and `ui.*` keys are not in it and an edit cannot change them. Import rules: keys starting with `_` or `$` are comments; an unknown key is reported and ignored; a value with the wrong type or range, or one that makes the settings invalid (`validate_map`), is rejected with a reason and the setting **keeps its current value** (D4 says "falls back to the default"; the current value is used because the file is edited while the app runs and a typo must not discard a value the user set; the notice is shown either way); a **missing** key is left unchanged, not reset (partial files and files from older builds are normal, and reset is an explicit action in the window); a final `validate_map` on the whole result refuses everything when it fails; a file that is not a JSON object, not valid JSON or over 1 MiB applies nothing and shows the parse error. The report names keys and reasons, never values. The button writes `<data dir>/settings.json` (temporary file, owner-only permissions, rename), opens it with the system's default handler (`platform::open_in_file_manager`, which is `explorer`, `open` or `xdg-open` on the path), and while Settings is open polls the file's modification time and length every second; a saved change is imported, written through the normal settings write, and the dialog's widgets are refreshed. The file is a snapshot: the text last written or imported is kept as a baseline and only keys whose value differs from it are applied, so a change made in Settings after the snapshot is not undone by saving the file. Clicking the button again imports unsaved-to-the-app edits in the file before rewriting it; a file left by an earlier run is kept as `settings.json.bak`. A changed file is read after it looks the same on two polls in a row; an empty or locked file is retried, not reported. Imported theme ids are checked against the installed themes, font names are not (the window allows typed names too), lists and maps over 500 entries are refused, and an imported keybindings map clears a shortcut capture in progress. Imported changes count as changes since Settings opened, so "Revert" undoes them. The watch ends when Settings is closed. Not run on screen.

### Proposed pages

| Page | Contains |
|---|---|
| Appearance | Theme, font and size, cursor, window opacity and backdrop, background image, unfocused dimming, UI density |
| Terminal | Scrollback, bell, copy and paste, mouse, word separators, minimum contrast |
| Profiles | Named bundles of terminal settings; the default shell profile; which profile new tabs use |
| Connections | SSH defaults (keepalive, agent, known hosts), telnet and serial defaults |
| Toolbar and keys | Toolbar editor (section 4), keybindings with recorder and conflict display |
| Windows and layouts | Startup (restore), new tab and split behaviour, saved layouts, tear-off |
| Logging | Session logging (the Linux rework's logging settings land here) |
| Security | Saved passwords, vault, auto-lock |
| Advanced | Renderer and diagnostic options, settings file |

### Profiles

A **profile** is a named, sparse set of terminal settings (appearance and behaviour) with a parent (Defaults or another profile). A bookmark points at a profile and may still override single values. This generalises today's `TerminalOverrides` (three fields) into the same sparse map, so one resolver turns Defaults → Profile → Connection into what a view needs (`appearance.rs` already does this for three fields). WT's `profiles.defaults` and iTerm2's parent profiles work the same way ([WT](https://learn.microsoft.com/en-us/windows/terminal/customize-settings/profile-appearance), [iTerm2](https://iterm2.com/documentation-dynamic-profiles.html)) **[docs]**. Needs a store migration in `nekoterm-store` (Linux session's area): own PR, agreed first. Decided (D7). The Linux session has noted it: the telnet/serial branch adds per-bookmark logging overrides as a separate optional block, which does not block a profile entity, and it stays that way in its fix round.

### Look and feel

The "crude" complaint is mostly consistency. Proposed: a small token set (4 px spacing grid, 3 radii, a type scale of 4 sizes, 2 elevations) defined once in `ui/palette.rs`/`ui/widgets.rs` and used by every component; one icon set (outline, 16 px); custom title bar that holds the tab strip (gives back 30 px of height, as WT does), with the system title bar as a setting for those who want it. Not designed in pixels yet: a visual mock comes after the structure is agreed.

## 4. Toolbar

### What it is

An optional bar between the tab strip and the panes (setting: top, hidden; later bottom) holding buttons the user picks and orders. One toolbar per window in v1, the same in every window. Each pane gets a slim header (title, session status, zoom, close, menu) that is not customisable.

### Data model

```rust
struct Toolbar { items: Vec<ToolbarItem>, show_labels: LabelMode /* icons, icons+labels, labels */ }

struct ToolbarItem { id: Uuid, kind: ItemKind }
enum ItemKind {
    Button { action: ActionRef, icon: Option<IconId>, label: Option<String>, tooltip: Option<String> },
    Menu   { icon: Option<IconId>, label: String, items: Vec<ToolbarItem> },   // dropdown
    Widget(WidgetKind),       // live items: broadcast indicator, session status, logging on/off
    Separator,
    Spacer,                   // pushes later items to the right
}

struct ActionRef { id: String /* "split_pane" */, args: serde_json::Value /* {"direction":"right"} */ }
```

`ActionRef` is the key change: today's `Action` enum has no arguments, so "connect to bookmark X" or "send this text" cannot be expressed. The proposal is one action registry where each action declares typed arguments, and the same `ActionRef` is used by keybindings, the command palette, toolbar buttons, menus and later the snippets feature. WT does exactly this (`{"command": {"action": "newTab", "index": 0}, "id": "User.MyCommand"}`, keys bind to the id) **[docs]**. Changing `actions.rs` is a shared interface, so it goes in its own small PR first. Decided (D8): the Linux session builds it on `feat/action-arguments`, stacked on its follow-ups branch. That PR is the mechanism only: typed arguments, a stable text form used by stored keybindings and later by the toolbar, and existing stored bindings still load unchanged. No splits or toolbar in it. The `ActionRef` sketch above is illustrative; the toolbar uses whatever text form that PR settles.

### What a button can do

Anything in the action registry, with arguments:
- App: new tab (profile), quick connect, open bookmark (id), open layout (id), settings page (id), command palette.
- Layout: split (direction, what to open), zoom, arrange (mode), toggle broadcast, close pane.
- Terminal: send text (text, press Enter or not), run snippet (id), clear, find, copy, paste, start/stop logging, font size.
- Session: reconnect, disconnect, open SFTP for this host (`open_files`: built, Ctrl+Shift+Y, palette, the right-click menu and the bookmark menu), port forwards. A remote pane that is down shows the disconnect banner (reason in plain words; R reconnect, E edit and retry, C close; [features/disconnect-banner.md](features/disconnect-banner.md)).
- Appearance: toggle opacity/backdrop, cycle theme.

Marking actions `external`: any action that sends text to a session, runs a snippet, opens a URL or starts anything (a program, a connection) must be marked `external` in the `KINDS` table of `actions.rs`. A binding for an external action asks once on this machine before its first run, showing everything that will run (proxy command, typed input, environment, program and arguments, jump hosts with their proxies, forwards); the confirmation is bound to an HMAC-SHA-256 fingerprint of the resolved connection, including jump-host bookmarks, keyed by a machine-local key file (`binding-trust.key` in the data directory, owner-only, never exported). The test `every_action_kind_has_an_explicit_external_decision` fails until a new action kind is classified. Dangerous confirmation dialogs start on Cancel, ignore keys for 500 ms after they appear, and are confirmed only by Tab to the button then Enter or Space.

Not allowed: running a local program directly from a button (that is what a local-shell tab is for), and storing secrets in a button. "Send text" buttons that came from an imported file show their text and ask once before first use, since an imported button could type a destructive command.

### Customising

- Right-click the bar → **Customize toolbar**. The bar enters edit mode and a side panel lists every action, searchable and grouped, plus separators, spacers and menus.
- Drag from the panel onto the bar to add, drag along the bar to reorder, drag off the bar to remove. Click an item to edit its label, icon and arguments in a small form generated from the action's argument types (a bookmark picker for a bookmark id, not a typed id).
- **Reset to default** and **Done**. Esc cancels the edit session.
- Keyboard alternative in the same panel (move up/down, add, remove) so it is usable without a mouse.
- In-app drag and drop uses gpui's `on_drag`/`on_drop` **[read]**; nothing OS-level is needed.

### Persistence

A `toolbar` value in settings (JSON matching the model above), versioned, validated on load against the registry; unknown actions are kept but shown as "unavailable" rather than dropped. Included in export/import and sync. Per-profile toolbars: not in v1 (decision D5).

## 5. Transparency and background images

### What gpui 0.2.2 exposes

**[read]** in `gpui-0.2.2/src/platform.rs` and each platform's `window.rs`:

```rust
pub enum WindowBackgroundAppearance { Opaque, Transparent, Blurred }
```

Set at creation (`WindowOptions.window_background`) or at run time (`Window::set_background_appearance`). That is the whole API: no blur radius, no tint, no Mica.

| Platform | `Transparent` | `Blurred` | Notes |
|---|---|---|---|
| Windows | `SetWindowCompositionAttribute` with `ACCENT_ENABLE_TRANSPARENTGRADIENT` | Same call with `ACCENT_ENABLE_ACRYLICBLURBEHIND` (acrylic) | Undocumented user32 API, loaded with `GetProcAddress`; no-op below build 17763. Renderer uses a DirectComposition swap chain with `DXGI_ALPHA_MODE_PREMULTIPLIED` (`directx_renderer.rs`), unless `GPUI_DISABLE_DIRECT_COMPOSITION` is set, in which case the swap chain ignores alpha. No `DWMWA_SYSTEMBACKDROP_TYPE` (Mica) anywhere. |
| macOS | Non-opaque `NSWindow`, near-clear background | `NSVisualEffectView` on macOS 12+, `CGSSetWindowBackgroundBlurRadius(80)` before | Nothing on macOS has been built **[unverified]**. |
| X11 | Picks a 32-bit visual with alpha if the server offers one | **Same as Transparent**: no blur hint is sent | Needs a running compositor; without one the background is black **[unverified]**. |
| Wayland | Drops the opaque-region hint | `org_kde_kwin_blur_manager` if the compositor offers it (KDE Plasma) | GNOME, Sway and others: plain transparency, no blur **[read]**, behaviour **[unverified]**. |

**Mica on Windows**: gpui exposes the HWND (`raw-window-handle` `HasWindowHandle` is implemented for `Window`), so NekoTerm can call `DwmSetWindowAttribute(hwnd, DWMWA_SYSTEMBACKDROP_TYPE, …)` itself on a `Transparent` window. Mica needs build 22621 or later ([WT docs](https://learn.microsoft.com/en-us/windows/terminal/customize-settings/themes), [WezTerm docs](https://wezterm.org/config/lua/config/win32_system_backdrop.html)) **[docs]**. **Measured on the test machine [ran]: DWM acrylic works through gpui's DirectComposition surface, and Mica and Mica Alt very likely do (their fill differs by type; confirm on a bright wallpaper), without a renderer change, but only if gpui's own accent policy is switched off afterwards.** `Transparent` leaves an `ACCENT_ENABLE_TRANSPARENTGRADIENT` policy on the HWND, and while it is on the DWM backdrop is not drawn (active window: flat black; see [Measured on the test machine](#measured-on-the-test-machine)). Calling `SetWindowCompositionAttribute` with `ACCENT_DISABLED` on the same HWND (what gpui's `Opaque` does, `window.rs:762`) after `DwmSetWindowAttribute(38, …)` plus `DwmExtendFrameIntoClientArea(-1 margins)` makes the material appear under the premultiplied-alpha swap chain. Both calls are needed (margins and accent off). With `GPUI_DISABLE_DIRECT_COMPOSITION` set nothing is transparent at all. gpui's own `Blurred` (acrylic) also works. This goes behind one Windows backend module (`platform` seam), not `cfg` blocks in views.

**Admin rights**: none of this needs admin or any system setting change. Transparency effects depend on the user's own "Transparency effects" toggle in Windows personalisation, which is per-user.

### What NekoTerm would add

- **Opacity** (per profile): the terminal's default background colour gets alpha. Cells with an explicit background colour (from the program) stay opaque by default (option: apply opacity to them too). Text is always drawn fully opaque.
- **Backdrop** (per window, Windows): None / Transparent / Acrylic / Mica / Mica Alt where available; elsewhere None / Transparent / Blur where the compositor supports it, disabled with a reason otherwise.
- **UI chrome opacity** separate from terminal opacity, so the tab strip and sidebar stay readable.
- **Unfocused appearance**: optional different opacity or solid background when the window is not focused (WT's `unfocusedAppearance` [docs](https://learn.microsoft.com/en-us/windows/terminal/customize-settings/profile-appearance)). Also a pragmatic answer to acrylic's cost.
- **Picture** (was "Background image"; per profile, optionally per window): file path picked with the file dialog, fit (fill, contain, cover, none: gpui's `ObjectFit` **[read]**), alignment (9 positions), tile, image opacity, blur and darken amounts. gpui has `img()` with `ObjectFit` and element `opacity`, but no tiling and no blur filter **[read]**, so tiling is done by laying out copies and blur/darken are applied once on a background thread with the `image` crate (already a gpui dependency) and cached. gpui decodes GIF/WebP frames **[read]**; animated backgrounds are out of scope for v1.
- **Legibility guard**: a "minimum contrast" setting that raises foreground contrast against the effective background, and a warning in Settings when the chosen image or opacity makes the sample text fall below a contrast threshold (the palette already has a `contrast` helper).

### Backdrop backend (item 12)

The backend is `nekoterm_core::platform::backdrop` (`crates/nekoterm-core/src/platform/backdrop/`, UI-free, the handle is a raw `HWND` as `isize`). It has `enum Backdrop { None, Mica, MicaAlt, Acrylic }`, `supported(b) -> Result<(), Unsupported { reason }>` and `apply(hwnd, b) -> io::Result<()>`. `apply` does the three calls in the measured order: `DwmSetWindowAttribute(DWMWA_SYSTEMBACKDROP_TYPE)` (2 Mica, 3 Acrylic, 4 Mica Alt), `DwmExtendFrameIntoClientArea` with -1 margins, then user32 `SetWindowCompositionAttribute(ACCENT_DISABLED)`. That last function is undocumented and is found with `GetProcAddress`; if it is missing the step is skipped and the material may not show. `None` sets `DWMSBT_NONE` only: it does not restore the margins or the accent policy (the earlier values are unknown), so an app that wants the old look re-applies gpui's own background appearance. `apply` returns `Outcome::AccentNotDisabled` when the undocumented accent call was missing or failed (material may not show). Call it on the window's own thread (gpui's main thread); other threads are untested. All three materials need build 22621; `supported` returns "needs Windows 11 22H2 (build 22621) or later" below that, "only on Windows" elsewhere, and `None` is always supported.

What the app has to do:

- Create the window `Transparent`. Without that there is nothing for the material to show through.
- Call `apply` with the window's raw handle after the window exists, and again whenever the backdrop setting changes. gpui's `Transparent` accent policy is what hides the material, so re-apply if the app ever re-sets the window background appearance. Re-apply after a DPI or theme change only if the material is seen to drop; that has not been checked.
- Do not also set gpui's `Blurred` or `MicaBackdrop` appearance, and re-apply after any later `set_background_appearance`.
- Call `supported` for each option when building the settings page, and show unsupported options disabled with `reason` as the explanation. Do not call `apply` for them; it returns an `Unsupported` error.
- Log an `apply` error and fall back to the opaque or `Transparent` look rather than failing the window.

**App integration (done, `feat/appearance`; the original Mica/Mica Alt/Acrylic list is replaced).** Settings, Background: looks by plain name (Solid, Translucent, Image), a window opacity of 10 to 100% (default 100) and "Behind the window" (Blur = Acrylic, Wallpaper tint = Mica, None = plain see-through; shown whenever anything is see-through and hidden where no material is supported, where None applies); the sidebar, tabs and toolbar opacity goes from 10 to 100%. Opacity switches the effect: at 100% the window is solid and the chosen effect is only remembered (`ui.window_backdrop`: `acrylic`, `mica`; `mica_alt` reads as Wallpaper tint; `clear` is None); below 100% the effect applies, or the next one the system can provide (`bg_effect`: pure decision, tested without a window). Both keys are profile-scoped, so the window follows the tab shown: it is see-through when any pane of that tab wants it, and each pane's fill has its own opacity (a solid pane stays solid in a see-through window). `Root::sync_window_effect` sets gpui's window background (`Transparent` for a material or Clear, `Opaque` for solid) and then calls `apply` on the HWND on the main thread; going from a material to Clear or Solid also gives the DWM frame back (`reset_frame`, margins 0; the visual result of that still needs an on-screen check). An `apply` error is logged, the window goes back to `Opaque` and the settings page shows "Could not apply: ..." until the next change retries. A setup that stored a material without an opacity gets 85% written once at start-up (`bg_effect::migrate_legacy`). Re-applying after a DPI change is not done and not verified.

What is verified: unit tests on every OS cover the version gate and the reason strings. On Windows, tests create a real top-level window that is never shown, apply each backdrop and read `DWMWA_SYSTEMBACKDROP_TYPE` back with `DwmGetWindowAttribute`, and check that `None` restores it. What is not verified: the visual result. That was measured in the prototype (above), not with this module inside the app.

### Surface steps

Every fill that is not a terminal asks the palette (`nekoterm-ui/src/ui/palette.rs`) for one of four steps, so the whole window follows the one Look setting and no screen picks its own opacity:

- **Ground** (`Palette::ground`, `ground_ui`): the window opacity of a pane without a profile of its own. Terminals, empty pane areas, and panes that are drawn straight on the window (Welcome, What's new, the notices). `ground_ui` never goes below `ground_text_floor`, the lowest opacity at which `text` keeps 4.5:1 with pure white or pure black behind the window.
- **Chrome** (`Palette::chrome`): the chrome opacity (tab bar, sidebar, toolbar, status bar).
- **Sheet** (`Palette::sheet`): cards and rows that carry UI text inside a pane on the ground. The ground plus 8 points, never below `sheet_floor` (at least 0.92; the lowest opacity at which `text_dim` keeps 4.5:1 over white or black behind the window, worked out per theme).
- **Float** and **Decision** (`Palette::float`, `decision`): toasts, menus, tooltips, the command palette and banners; dialogs, password and host-key prompts and the Security banner. Always opaque: the system blurs only what is behind the window, so a see-through float would show the terminal's text through it, and what the person must read or decide on does not change with the wallpaper.

`Palette::set_see_through(chrome, ground)` is the only way to change the two opacities: it also works `text` and `text_dim` out again so they keep 4.5:1 on every step over white or black behind the window. Below `chrome_text_floor` no colour does, and the chrome opacity row in Settings says so. In a solid window every step is opaque and the text is the theme's own. The owner chose this model on 2026-12-13 from a proposal with mock-ups; the later pieces (Welcome layout, the float look, the focus ring, the radius and type scale, fades) build on it.

### Radius and type scale

Corner radii and text sizes come from named steps in `nekoterm-ui/src/ui/scale.rs`, not from literals. Radii: `R_CONTROL` (4 px: buttons, fields, chips), `R_CARD` (6 px: cards, list rows, panels inside a pane, sheets) and `R_FLOAT` (8 px: toasts, menus, dialogs; `widgets::FLOAT_RADIUS` is this step). Pills and circles use `rounded_full()`; tiny marks such as scrollbar thumbs, progress bars, swatches and dots keep their own 1 to 2 px radius. Text: `T_CAPTION` 11, `T_SMALL` 12, `T_BODY` 13, `T_HEADING` 15, `T_TITLE` 20 and `T_HERO` 24. Icon glyphs, the terminal grid and the settings font preview keep their own sizes. A new surface picks the nearest step by kind.

### Motion

One motion only: dialogs with their scrim, context menus and toasts fade in over 120 ms (ease out) the first time they show (`ui::motion::fade_in`). Nothing slides, bounces or fades out. There is no motion when the OS says to keep it down (Windows: Settings > Accessibility > Visual effects > Animation effects, read at start and again whenever a window becomes active) or when `NEKOTERM_REDUCE_MOTION` is set to anything but empty or `0`; the end-to-end scripts set it so a screenshot never catches a dialog halfway in. Linux and macOS desktop settings are not read yet.

### Performance

- gpui redraws the whole window each frame (no damage regions, per the tracker). A background image is one textured quad per frame; transparency changes composition, not our draw cost. Measured numbers below.
- OS blur costs are the compositor's, not ours, and they have a history: Tabby's acrylic makes window moves laggy ([Eugeny/tabby#3552](https://github.com/Eugeny/tabby/issues/3552)), WezTerm warns that opacity below 1.0 "may impact render performance" and that acrylic uses more resources ([docs](https://wezterm.org/config/lua/config/window_background_opacity.html)), Warp reports opacity failing with DX12 and on NVIDIA with certain present modes ([docs](https://docs.warp.dev/terminal/appearance/size-opacity-blurring)) **[docs]**. Default stays opaque.

### Measured on the test machine

Throwaway prototype (not in the repo): gpui 0.2.2, NekoTerm's manifest embedded, `dev` profile with `opt-level = 1`. It opens an opaque "backdrop" window of coloured stripes and large text, then an 800×500 test window at the same place. The test window has a background of rgba(20,20,30) at alpha 0.6 and 30 lines of 14 px Consolas. Each run quits by itself. Screenshots were taken with `CopyFromScreen`, and I looked at each one. **[ran]**

| Mode | Desktop visible through? | Text legible over the stripes? | Notes |
|---|---|---|---|
| `Opaque` | No | Yes | Baseline |
| `Transparent` (gpui) | Yes, sharp | Partly: hard to read where light text crosses the white and grey stripes | The system title bar turned solid black |
| `Blurred` (gpui, acrylic accent) | Yes, strongly blurred | Yes, on every stripe | Looks like WT's acrylic. The "inactive" capture is inconclusive because the backdrop window did not come to the front |
| DWM `DWMWA_SYSTEMBACKDROP_TYPE` = Mica or acrylic, own call on the HWND (first session) | No: the client area showed a flat fill | n/a | Superseded by the second session below. The window was inactive then, which hid the real cause (gpui's accent policy) |

Continuous repaint (`request_animation_frame` every frame), 10 s per mode. Medians are of 1 s samples. CPU is the process total for the ~11 s run.

| Mode | Median fps | CPU s | Peak working set |
|---|---|---|---|
| Opaque | 61 | 1.72 | 82 MB |
| Transparent | 82 (range 63–120) | 2.30 | 81 MB |
| Blurred | 61 | 1.56 | 83 MB |
| Transparent + background image (`img`, Cover, opacity 0.35) | 55 (49–86) | 1.98 | 87 MB |
| Opaque + background image | 61 | 1.75 | 95 MB |

Reading of these numbers:
- On this GPU every mode keeps up with a 60 Hz repaint. The cost difference between modes is within run-to-run noise at this sample size: one run each.
- `Transparent` presenting above 60 fps, and the dip with an image, point at a different present path (composition) rather than at drawing cost. Not investigated.
- Plain transparency alone hurts legibility over busy content. Blur fixes that. This supports "blur or a solid unfocused fallback, plus a minimum-contrast option" over plain transparency as the default effect.

Limits: one machine (NVIDIA N1X), debug-ish build, one run per mode, and a busy synthetic backdrop rather than real desktop content. Nothing was run on macOS or Linux.

#### Second session: DWM backdrops with the window in the foreground

Same prototype, now a release build (key captures copied to `docs/img/ui-backdrop/`; the rest stayed on the machine) (extended; stays outside the repo). Three windows: the opaque stripe "backdrop", a small "other" window to the side, and the 800×500 test window on top, `Transparent`, fill rgba(20,20,30) at alpha 0.35. The prototype brings the test window to the front itself (`SetForegroundWindow`, with an Alt key tap as fallback) and logs `GetForegroundWindow() == own HWND` on every step; every row of the table below had the test window in the foreground (or, for "inactive", the "other" window), as logged. Screenshots with `CopyFromScreen`, each looked at, plus a pixel sample of the empty client area. Screenshots are in `scratch/ui-proto/shots/` (not in the repo): `s1-dcomp-*` (DirectComposition on), `s2-nodcomp-*` (`GPUI_DISABLE_DIRECT_COMPOSITION=1`), `p1-perf-accoff-*` (accent policy off). **[ran]**

| Setup (window active unless noted) | What the client area showed | Material? |
|---|---|---|
| `Transparent`, no DWM call (`s1-dcomp-t-none`) | Backdrop stripes visible through the fill, sharp | Plain transparency only |
| Mica / acrylic / Mica Alt, margins -1, accent still on (`s1-dcomp-mica-m`, `-acrylic-m`, `-micaalt-m`) | Flat black (pixel 7,7,10 = the fill over black); stripes gone; title bar black | **No** |
| Mica, no margins, accent on (`s1-dcomp-mica-nomargin`) | Identical to plain `Transparent`: stripes visible | No effect |
| Same three, margins -1, accent on, window **inactive** (`s1-dcomp-inact-*`) | Flat grey (35,35,38) client area and title bar: DWM's inactive fallback | Fallback only, same for all three types |
| Same, `GPUI_DISABLE_DIRECT_COMPOSITION=1`, active and inactive (`s2-nodcomp-*`) | Flat (7,7,10) in every step, even with no DWM call: no transparency, no material | No |
| **Mica, margins -1, accent off (`ACCENT_DISABLED`)** (`p1-perf-accoff-mica-active`) | Uniform dark grey (28,28,31), title bar the same colour, different from Mica Alt and from no DWM call | **Yes, very likely**: on this dark, plain wallpaper a Mica tint and a flat dark fill look alike; a bright wallpaper would settle it |
| **Mica Alt, margins -1, accent off** (`…-micaalt-active`) | Uniform darker (12,14,17) | **Yes, very likely** (same caveat) |
| **DWM acrylic, margins -1, accent off** (`…-acrylic-active`) | The stripes blurred, title bar included; same look as gpui's `Blurred` | **Yes** |
| Mica, margins -1, accent off, window inactive (`…-mica-inactive`) | Uniform grey (30,30,30), caption buttons dimmed (the lower part of this capture is covered by an unrelated NekoTerm window of the owner's that came to the front) | Fallback colour |

Reading: the first session's "no" was not about the window being inactive. gpui's accent policy wins over the DWM backdrop whenever it is on. The working recipe on this machine is: create the window `Transparent` (so the swap chain is premultiplied), then call `DwmSetWindowAttribute(38, type)`, `DwmExtendFrameIntoClientArea(-1)` and `SetWindowCompositionAttribute(ACCENT_DISABLED)`; Mica, Mica Alt and acrylic all show. The Mica fills are flat because the wallpaper is dark and plain; I did not test a bright or detailed wallpaper. I did not test whether a gpui `set_background_appearance(Opaque)` call keeps the alpha swap chain intact (the doc's reading of `window.rs` says it only sends `ACCENT_DISABLED`); the prototype used its own user32 call.

#### Inactive window and window moves

Continuous repaint, release build, fill alpha 0.6. A programmatic move: `SetWindowPos` every 8 ms on a Lissajous path of ±120/±80 px for 2 s. This is **not** a user drag (the shell's drag loop was not exercised), so it does not reproduce Tabby's report. fps is frames rendered per second over each interval; CPU s is the process total in that interval. **[ran]**

| Backdrop | still, active: fps / CPU s per 1.5 s | moving: fps / CPU s per 2 s | still, inactive: fps / CPU s per 1.5 s |
|---|---|---|---|
| `Transparent` | 60.0 / 0.11 | 60.0 / 0.22 | 60.1 / 0.19 |
| DWM Mica (accent on) | 59.2 / 0.16 | 59.4 / 0.22 | 60.4 / 0.11 |
| DWM acrylic (accent on) | 60.0 / 0.09 | 59.9 / 0.33 | 59.3 / 0.17 |
| gpui `Blurred` | 60.0 / 0.09 | 59.4 / 0.38 | 60.0 / 0.11 |

Caveat on "active": the prototype logged the foreground state at the end of each interval. It was the test window for `Transparent` still and moving, and for acrylic and `Blurred` still. It was not for Mica still and moving, nor for acrylic and `Blurred` while moving: the owner's own NekoTerm window took the foreground at some point during the run (visible in the `p1-perf-accoff-mica-inactive` capture). Those cells are therefore "mostly active", and Mica was measured with the accent policy still on, which draws no material (see above), so its row says nothing about Mica's cost. The longest gap between two frames was 19–32 ms in every row (one outlier 45 ms, DWM acrylic inactive): no hitches.

Reading: every backdrop holds 60 fps both still and moving, so the 60 Hz cap hides any GPU-side cost. The only visible difference is CPU while moving: about 0.11 s/s for `Transparent` and Mica against 0.17–0.19 s/s for acrylic and `Blurred`, versus about 0.06–0.1 s/s still. That is a small extra cost, not lag. A real hand drag of an acrylic window was not tried.

#### Full-window background image at 3840×2160

Release build, `Transparent` window, `img()` with `ObjectFit::Cover` and opacity 0.35, one process with phases, continuous repaint. The images were generated with `System.Drawing` (gradient plus 2,500 translucent shapes, 2.6 MB PNG; the "pre-blurred" one is that image reduced to 120×68 and scaled back up with bicubic filtering, a 12.8 MB PNG because of the smooth ramps). Decode time is `image::open` + `to_rgba8()` on the main thread, as a proxy: gpui decodes on its own background executor and I did not time that path. Memory is the process working set at the end of the phase, peak is the process peak so far. **[ran]**

| Phase | fps | CPU s per s | max frame gap | Working set | Peak so far |
|---|---|---|---|---|---|
| No image (reference) | 59.7 | 0.11 | 33 ms | 70 MB | 76 MB |
| 4K image | 59.8 | 0.11 | 32 ms | 140 MB | 144 MB |
| 4K pre-blurred image | 59.9 | 0.13 | 26 ms | 171 MB | 216 MB |
| 4K image, `Opaque` window | 59.6 | 0.12 | 31 ms | 140 MB | 216 MB |

Decode (release, aarch64): 27 ms for the 4K PNG, 65 ms for the pre-blurred 4K PNG.

Reading: a full-window 4K background costs nothing measurable in frame rate or CPU and no hitch when the image appears. It costs about 70 MB of memory per 4K image (a 4K RGBA bitmap is 33 MB, so roughly two copies), and about 100 MB more at the moment one image is replaced by another (peak 216 MB), because the old and new image are alive together. Pre-blurring is therefore a one-time cost (decode, blur on a background thread, cache) and not a per-frame one. Downscaling the image to the window size before upload would cut the memory; not tried.

Limits of this session: one machine, one run per phase (about 1.5 to 5 s each), release build, fixed 60 Hz display, dark plain wallpaper, a programmatic move rather than a hand drag, and the foreground caveat above. Nothing was run on macOS or Linux.

Still to measure:
1. Mica / Mica Alt against a bright or detailed wallpaper, and whether gpui's own `set_background_appearance(Opaque)` can replace the direct `SetWindowCompositionAttribute` call (needs a prototype change inside gpui or a check of the alpha swap chain).
2. A real hand drag of a `Blurred` or acrylic window (Tabby's lag report), and a cold-start decode time through gpui's own image loader.
3. Memory with the image downscaled to the window size before upload.

## 6. What other terminals do

From a survey of official docs and issue trackers (links inline above and below); key claims for WezTerm, WT, Ghostty and Warp were re-fetched and confirmed. Anything not confirmed is left out.

| | Splits / layouts | Settings | Actions / toolbar | Transparency / images |
|---|---|---|---|---|
| Windows Terminal | Split in any direction, zoom, swap, move pane to tab; restores window, tab and pane layout (not contents) | Settings UI + `settings.json`; `profiles.defaults` inheritance | Actions with ids; keys bind to ids; actions can appear in the new-tab menu; command palette; broadcast input | `opacity`, `useAcrylic`, Mica (`useMica`, build ≥ 22621); background image with stretch mode, 9 alignments, opacity; acrylic off when unfocused unless enabled |
| WezTerm | Lua-scripted splits, zoom, pane select, rotate; workspaces | Lua file only, hot reload | Key assignments; command palette with fuzzy search | `window_background_opacity`; `win32_system_backdrop` = Auto/Disable/Acrylic/Mica/Tabbed; layered backgrounds (image, gradient) with repeat, alignment, opacity |
| Ghostty | Split, equalize, zoom; native tabs | Text file only; GUI planned | Keybind actions; command palette | `background-opacity`, `background-blur` (macOS, KDE); background image with fit contain/cover/stretch/none, position, repeat; dim unfocused splits |
| Warp | Drag pane header to rearrange or move to a tab; Tab Configs (TOML tree of panes with parameters) | Settings panel synced with a hot-reloaded `settings.toml` with schema; invalid values fall back with a banner | Command palette over settings, workflows, shortcuts | Opacity; Windows backdrop none/Mica/Acrylic/Mica Alt; blur macOS only |
| Tabby | Nested splits; drag handles; split tab into tabs and merge back; save layout as profile | Settings UI over `config.yaml` | Configurable hotkeys; broadcast input; quick-commands plugin | Acrylic/vibrancy; laggy on Windows (issue above) |
| iTerm2 | Save and restore window arrangements; drag tab out to new window | Preferences with search; dynamic profiles with parent inheritance | Toolbelt side panel (snippets, actions); Open Quickly | Transparency, blur, background image; blur costly on Retina |

Borrowed above: action ids shared by keys, palette and menus (WT); defaults + parent profiles (WT, iTerm2); GUI and file kept in sync with fallback on bad values (Warp); layouts as a tree of panes with parameters (Warp, Tabby); restore layout without contents (WT); unfocused appearance and dimming (WT, Ghostty); image fit/position/repeat/opacity (WT, Ghostty, WezTerm); drag pane header to rearrange (Warp); visible broadcast indicator (Tabby, WT). Avoided: config-file-only settings (Ghostty, WezTerm); expensive blur on by default; tear-off without tests.

## 7. Ordered work list

Under the decisions in section 8. One branch and PR per item unless noted; shared interfaces first and on their own, per `CLAUDE.md`.

- **Platform**: *Cross-platform* is built and finished on Linux first, then checked on Windows ARM64; *Windows only* lives behind the Windows backend module of its seam.
- **Blocked**: *Yes* means the item edits `crates/nekoterm` and/or `crates/nekoterm-store`, which the Linux session's in-flight work is editing (see `docs/TRACKER.md`). It waits until that work has merged and the area is free, or the Linux session takes the item itself. *No* means it can start now.

| # | Item | Owner | Platform | Blocked | After | Decision |
|---|---|---|---|---|---|---|
| 1 | Pane ids: session events (output, exit, resize, title, focus, reconnect, logging state) keyed by a stable pane id; one pane per tab for now, no one-session-per-tab assumption. Part of the telnet/serial fix round, not a separate PR | Linux session | Cross-platform | n/a (Linux session's own branch) | its follow-ups merging | D8 |
| 2 | Actions with typed arguments on `feat/action-arguments`: stable text form for stored keybindings and the later toolbar; existing stored bindings still load. Mechanism only, no splits or toolbar | Linux session | Cross-platform | n/a (Linux session's own branch) | its follow-ups branch | D8 |
| 3 | **Done 2026-11-26:** Mica / Mica Alt / DWM acrylic with the test window in the foreground, inactive, and while moving; 4K background image in a release build. Throwaway prototype, outside the repo; results are in section 5 | Windows session | Windows only | No | — | D9 |
| 4 | **Drafted 2026-11-26:** visual mocks of the settings window, toolbar editor, custom title bar with tabs and pane headers, in `docs/ui-mocks/` (SVG; open questions in its README). Docs only | Windows session | Cross-platform | No | — | D5, D6 |
| 5 | Settings registry skeleton (`SettingInfo` table), existing settings migrated into it without changing the UI; `AppSettings` stays the storage format | open | Cross-platform | Yes | — | D4 |
| 6 | Split panes in a tab: n-ary tiled tree, split / close / focus / resize / zoom, pane headers, drag to rearrange, arrange commands, in-window only. The tracker's "Split panes" | open | Cross-platform | Yes | 1, `feat/telnet-serial-ui` merged | D1 |
| 7 | Broadcast input with a visible indicator. The tracker's "Batch input" | open | Cross-platform | Yes | 6 | — |
| 8 | Settings redesign: registry-driven pages, search, reset, scopes, preview terminal; settings stay in the store with an "Open settings as JSON" view validated against the registry. **Search, reset, revert, JSON view, and the live preview terminal (`settings_ui/preview.rs`, wired into Terminal and Themes) are built.** | open | Cross-platform | Yes | 5 | D4 |
| 9 | Named profiles: store migration in `nekoterm-store`, one resolver for Defaults → Profile → Connection, `TerminalOverrides` folded in. Per-bookmark logging overrides stay a separate optional block. Shape agreed with the Linux session before the migration. **Proposed shape for that agreement: `docs/profiles-proposal.md`** | open | Cross-platform | Yes (store) | 8 | D7 |
| 10 | Custom title bar holding the tab strip; system title bar as a setting. On Windows, keep Snap Layouts via `WindowControlArea::Max` and verify it on the Windows ARM64 test machine | open | Cross-platform, with a Windows check | Yes | 4, 8 | D6 |
| 11 | Appearance: opacity, UI chrome opacity, unfocused appearance, background images, minimum contrast; gpui `Blurred` as a setting. Default stays opaque | open | Cross-platform | Yes | 8, 9 | D9 |
| 12 | Windows backdrop backend: Mica / Mica Alt / DWM acrylic behind the platform seam, shown disabled with a reason where unsupported | Windows session | Windows only | Yes | 3, 11 | D9 |
| 13 | Toolbar: one global toolbar per window, the same in every window, with the customise editor; buttons use item 2's action text form | open | Cross-platform | Yes | 2, 4, 8 | D5 |
| 14 | Floating panes, cascade and in-window snap zones (halves, quarters, thirds) | open | Cross-platform | Yes | 6 | D1, D2 |
| 15 | Saved layouts (`layouts` store table) and restore on start as an opt-in setting, default off; remote panes return as Reconnect placeholders | open | Cross-platform | Yes (store) | 6, 14 | D3 |
| 16 | Multi-window: app/window state split, tab tear-off and merge, with their own tests. No programmatic arrangement of OS windows in v1 | open | Cross-platform; Wayland has no window positioning | Yes | 6, 15 | D1 |

Items 5–9 and 13 touch different files from 6–7 and can run alongside them once the crates are free. Items 3 and 4 are the only ones that can start now.

## 8. Decisions

All decided 2026-11-26 by the owner via decision cards in the project chat, each as recommended.

| # | Question | Decided | Rejected |
|---|---|---|---|
| D1 | What "snap to areas of the screen" means for v1 | Snap and arrange inside the app window only; OS windows are left to the OS's own tools (Snap Layouts etc.) | Arranging OS windows programmatically: needs per-OS code and cannot exist on Wayland |
| D2 | Floating (cascaded) panes inside a tab | Yes, after tiling works (item 14) | Tiling only: leaves no way to cascade inside one window |
| D3 | Restore on start | Opt-in setting, default off; remote panes come back as Reconnect placeholders | Reconnecting everything at launch: surprise connections and password prompts |
| D3 exception | Reopen tabs after an in-app update | One time, only after an update installed from inside the app; Reconnect tabs, nothing connects; own setting "Bring my tabs back after an update" (default on); owner approved for rc.3 | A restart that loses all open sessions with no way back |
| D4 | Settings storage | The store (SQLite) stays the source; a JSON view for export, diffing and backup | A settings file as the source: splits sync, secrets separation and validation across two places |
| D5 | Toolbar scope | One global toolbar, the same in every window | Per-profile toolbars in v1 (the model still allows them later) |
| D6 | Title bar | Custom title bar with the tabs in it; system title bar available as a setting | System title bar only: less room, dated look |
| D7 | Profiles | Add named profiles with inheritance (store migration) | Per-bookmark overrides only: per-profile transparency and images would have nowhere to live |
| D8 | When to settle shared interfaces | Now: pane ids and actions with arguments, during the Linux tab rework. Pane ids land in its telnet/serial fix round; actions with arguments on `feat/action-arguments`. Both are the Linux session's to write (items 1–2) | After the SFTP UI: the tab rework would harden around tab ids and be redone |
| D9 | Default window effect | Opaque by default; blur (and transparency) as settings | Blur on by default: compositor cost outside our control, and no blur on X11 or non-KDE Wayland |

## 9. Direction from rc.1 testing (2026-11-28)

The owner tested 0.1.0-rc.1 as a new user and decided this direction ("let's run with your changes"). It refines sections 2, 3 and 5; where it differs, this section wins. Each line names the rc.1 item in `docs/TRACKER.md` it belongs to.

1. **Every feature has a visible way in.** Nothing is reachable only through the command palette or an unbound action. A first-run welcome tab offers quick connect, a local shell, import or add a bookmark, and Settings (follow-up).
2. **Quick connect is the start screen** (rc.1 #2 and a follow-up). The empty window shows one smart box: typing `user@host`, `telnet://host` or `serial:COM3` works out the protocol, small chips override it, and recent connections appear under the box as you type. Ctrl+Shift+N and a sidebar button open the same box. A **Private** option saves nothing (no history, no bookmark, no password offer, host keys trusted for that tab only), and private tabs look private: a mask icon and a tint, like a browser's incognito window. Non-private connections go to one **Recent** list (shared with the bookmarks you open, newest first, with an age and a mark) that can be promoted to bookmarks; nothing becomes a bookmark by itself.
3. **Left panel as an icon rail** (rc.1 #5): a narrow strip of icons (Bookmarks, Files, Recent, Transfers); clicking one shows it, clicking it again collapses the panel. Two views can be open at once, stacked.
4. **Transfer layout** (rc.1 #5): a local browser and a remote browser side by side with drag and drop between them, on the existing transfer queue. The remote side can follow the terminal's current folder; dropping a file onto a terminal offers to upload it or paste its path. The Files pane can dock left or beside the terminal.
5. **Appearance by plain names** (rc.1 #7): presets Solid, Translucent and Image with a live preview (the first cut had Frosted, Tinted and Clear tiles; now one Translucent tile plus a "Behind the window" choice of Blur, Wallpaper tint or None), on top of one opacity slider that turns the backdrop on below 100% and an info icon whose tooltip says the GPU blends the window. "Mica" and "Acrylic" appear only in tooltips. Background image with fit and dim, minimum contrast, and a theme editor (duplicate a built-in theme and edit its colours). Default stays opaque (D9).
6. **Colour by host** (rc.1 #7): a profile or a bookmark can tint its tab, so a production server is unmistakable.
7. **Mouse presets** (follow-up to rc.1 #3): one choice of "Windows Terminal style" (right-click menu, the default), "PuTTY style" (select copies, right-click pastes) or custom, instead of separate switches.
8. **Focus shows in one place only** (rc.1 #4): exactly one area shows the focus colour; the active terminal pane uses a quieter border while the keyboard is in the sidebar, the Files pane or a dialog.
9. **Dock a tab as a split** (rc.2 #6, built for rc.4, row "rc.4 #2"): drag a tab onto another tab's content and a drop-zone overlay (left, right, top, bottom half of the pane) shows where it will sit; releasing moves the dragged tab's whole pane tree into the shown tab as a split beside the pane. The drag starts on a tab in the strip and ends on the content of the tab that is shown; a tab cannot be dropped onto another tab's strip entry to dock it. A side that would leave a pane under its minimum size is shown as not allowed and refused with a toast. Builds on the tab drag of rc.2 #5 (`ui/tab_drag.rs`: the drag value carries the tab id, drop targets are variants of `DropTarget`).
10. **Files in the left panel** (planned for rc.4): the left panel gets a Bookmarks / Files switch, with both open at once as an option, and the Files view gains a local side with drag and drop to and from the remote side. A tab dragged onto another tab docks there as a split (item 9). Rows "rc.4 #1" and "rc.4 #2" in `docs/TRACKER.md`.
11. **Update mark** (built in rc.4, row "rc.4 #3"; hidden for a skipped version): when a newer version on the chosen channel is known, a small mark sits near the window controls: an icon with a tooltip naming the version, never colour alone. Clicking it opens the update details (notes, Install). It never opens a dialog or takes focus by itself. The same mark appears on the Settings update row. The strip under the tab bar stays as the first notice.
12. **Discoverability** (planned for rc.4, row "rc.4 #4"): a keyboard button in the window chrome opens a searchable shortcuts sheet made from the live keymap. The sheet is read-only, and a single "Edit shortcuts" button enters an explicit edit mode with Save and Cancel, so viewing never edits by accident. A palette button sits beside it. Every action that can be seen shows its shortcut, in tooltips, menus and palette rows. Every feature has a visible way in, not a shortcut alone.
13. **tmux session earmark** (2026-12-09, replaces the 3 px strip of PR 286): a tmux session's main-row tab and each item of its second row (Overview and the windows, not "+") carry a 9 px folded top-left corner in the session's colour, so the two rows read as one session. The owner chose the top-left corner; on the session tab the earmark is drawn under the left-edge mark bar, so a bookmark mark stays whole. The "tmux · N" badge says the same in words, so colour is never the only cue.
