# Enhanced Search, Keyboard Split Pane Ergonomics, and Tab Management Ergonomics

- Session: Linux
- Branch: `feat/search-and-pane-ergonomics`
- State: in progress
- Started: 2027-01-01
- Replaces: new
- Follows: `docs/tracker/feat-vi-copy-mode-and-quick-select.md`
- PR: pending

Implemented three ergonomics feature groups with pure core/UI data models, full window/menu/settings/persistence integration, and unit + GPUI tests:

- **Feature Group 1 — Enhanced Search**:
  - **Whole-word search (`nekoterm-term-core::find`, `view/find_ui.rs`)**: added `FindOptions::whole_word` enforced in `Scan::step()` via `span_has_word_boundaries` (never emitting regex `\b`, which `alacritty_terminal`'s hybrid DFA rejects), stepping across `Flags::WRAPLINE` and skipping wide-char spacers while keeping `self.steps` bounded by `MAX_STEPS`; generalized `FindToggle` (`Case | WholeWord | Regex`), added `Alt+W` and `"find-word"` (`"Ab"`) in `FindBar`, and raised `FIND_BAR_ONE_LINE` to `680.0`.
  - **Filter / extract matching lines (`nekoterm-term-core::find`, `view/find_ui.rs`)**: added `extract_matching_lines` deduplicating by logical line (joining `Flags::WRAPLINE`, tidying control characters) and `Finder::set_current_for_row`; added collapsible read-only `"Lines"` drawer (`max_h(220px)`, `"Copy lines"`, click-to-jump row selection) and `TerminalView::jump_to_find_row`.
  - **Search Across All Open Tabs (`search_all.rs`, `Action::SearchAllTabs`)**: in-memory-only modal (`DialogKind::SearchAllTabs`, `cmd-shift-f` on macOS, unbound by default on Linux/Windows, reachable via `termmenu/output` at 12/12 rows and FindBar `"All tabs"`) scanning only open terminal panes in the current window with 150 ms debounce, chunked `find::Scan` (`PER_PANE_CAP = 200`, `TOTAL_CAP = 2_000`), Private tabs excluded by default with opt-in `"Include Private tabs"` checkbox + `"Private"` pill badge, and click/Enter jumping directly to the matching pane and row.
- **Feature Group 2 — Keyboard Split Pane Ergonomics**:
  - Added `Layout::rotate_split_of`, `Layout::equalize`, `Workspace::rotate_split`, and `Workspace::equalize_splits` in `nekoterm-ui::ui::panes`, preserving n-ary normalization and invariants (`Layout::check` / `Workspace::check`).
  - Registered `Action::SwapPaneNext`, `Action::SwapPanePrev`, `Action::RotateSplit`, and `Action::EqualizeSplits` in `actions.rs`, `discover.rs`, `toolbar_editor.rs`, `root.rs`, `term_menu.rs` (`termmenu/pane`: 10/12 rows), `root/tab_menu.rs` (`tabmenu/arrange`: 8/12 rows), `entry_menus.rs` (`tabbar/splitmenu`: 10/12 rows), and `root/ui_map.rs`.
- **Feature Group 3 — Tab Management Ergonomics**:
  - **Pinned tabs (`Action::TogglePinTab`)**: added `Tab::pinned` with pinned-first partition (`0..pinned_count`) enforced in `Workspace::check`, `set_tab_pinned`, `move_tab`, and `insert_tab`; refused pinning virtual tmux tabs; filtered pinned tabs from batch close (`Close other tabs` / `Close tabs to the right`); always prompt (`"Close pinned tab?"`) on single close even when `confirm_on_close` is off; compact pinned chip without inline `×` button + pin indicator + `"Pinned"` tooltip; backward-compatible `RestoredTab::pinned` (`FORMAT = 1`).
  - **Lightweight named & colored tab groups (`Action::AssignTabGroup`)**: added `TabGroup` and `Tab::group_id` on `Workspace` with create/assign/rename/recolor/collapse/delete and auto-pruning; thin accent bar + clickable collapsible group pills (`"Name (N)"`) in horizontal and vertical strips; `"Tab group..."` submenu in `tabmenu`; backward-compatible `RestoredTabGroup` persistence with `clean_name` sanitization, color clamping, and Private-tab scrubbing.
  - **Vertical tab bar (`ui.tab_bar_position`, `Action::ToggleVerticalTabs`)**: registered `"ui.tab_bar_position"` (`"top"` | `"left"` | `"right"`) in `settings_registry.rs`, `settings_ui/page_plan.rs`, and `settings_ui.rs` (`SettingsSection::Window`); added `vertical_tab_strip` in `nekoterm-ui::ui::tabs` mounted on the left or right edge of `Root`'s body while keeping the 30 px top chrome bar; invalidated `measured` and updated `tile_rect` / `apply_sizes` on toggle.
  - Folded `"Close other tabs"`, `"Close tabs to the right"`, and `"Reopen closed tab"` into `"Close & reopen..."` (`tabmenu/close`) so `tabmenu` stays within `MAX_MENU_ROWS = 12`.

- **Review hardening (4 High, 7 Medium, 2 Low findings fixed with regression tests)**:
  - **H1**: Added `Root::vertical_tab_insets()`, subtracting vertical tab bar width from `drawn_side_widths`, offsetting `set_side_width`/`nudge_side_width`, and clamping `tile_rect` width to `>= 1.0`.
  - **H2**: Added vertical-axis drag-and-drop helpers (`slot_in_vertical_tab`, `hover_slot_vertical`, `attach_vertical_tab`, `vertical_trailing_space`, top/bottom insertion line) in `tab_drag.rs`, attached `attach_row` on `vertical_tab_strip` for hover clearing & tear-off, and computed `visible_slots` in `vertical_tab_strip` so `next_slot` skips collapsed groups.
  - **H3**: Included the run's starting index in group header GPUI `ElementId`s (`tab-group-pill-{gid}-{i}` / `vtab-group-{gid}-{i}`) so non-contiguous runs of the same group never collide.
  - **H4**: Added dedicated `vertical_tab_scroll: ScrollHandle` on `Root` so vertical scroll never leaks into the horizontal `tab_strip`.
  - **M1**: Exposed `prune_empty_tab_groups()` as `pub(crate)` and called it in `Workspace::detach_from_tab` (when emptied) and `Workspace::dock_tab`.
  - **M2**: Changed `launch_restored_tab` to return `Option<u64>` and tracked `saved.active` by `tab_id` in `restore_window_tabs` so pinning-induced index shifts never select the wrong active tab.
  - **M3**: Enforced pinned tabs are always ungrouped (`set_tab_pinned(id, true)` clears `group_id` and prunes empty groups; `assign_tab_group(id, Some(_))` refuses pinned tabs; `Workspace::check()` enforces the invariant; `"Tab group..."` disabled in `tabmenu` and refused with toast for pinned tabs).
  - **M4**: Added `partition_drop_move` in `root/tab_menu.rs` clamping drag indicator targets to pinned vs unpinned partitions so cross-partition no-ops suppress the insertion line.
  - **M5**: Stamped `last_query` and `last_opts` on `SearchAllTabsDialog` when hits are populated, passed them in `SearchAllJump`, and ignored `Submit` while `scanning` or empty.
  - **M6**: Cleared `FindBar::matching_lines` and `matching_lines_truncated` in `find_mark_stale()`.
  - **M7**: Resolved `start` and `end` off `WIDE_CHAR_SPACER` / `LEADING_WIDE_CHAR_SPACER` onto their base cell points before stepping backward/forward in `span_has_word_boundaries`.
  - **L1 & L4**: Updated `toggle_vertical_tabs` to call `resize_all`, `update_settings_optimistic`, and cross-window `reload_all`; ensured `tab_group_items` always displays `current_group` even when more than 6 groups exist.

## Follow-ups

- none yet
