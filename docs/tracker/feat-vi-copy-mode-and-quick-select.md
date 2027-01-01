# Keyboard Vi / Copy Mode and Quick-Select Hints Overlay

- Session: Linux
- Branch: `feat/vi-copy-mode-and-quick-select`
- State: in progress
- Started: 2026-12-31
- Replaces: new
- Follows: `docs/tracker/feat-undo-close-tab-and-scrollbar-ticks.md`
- PR: pending

Implemented Keyboard Vi / Copy Mode (`Action::CopyMode`, default `Ctrl+Shift+M` / macOS `Cmd+Shift+M`) and Quick-Select Hints Overlay (`Action::QuickSelect`, default `Ctrl+Shift+I` / macOS `Cmd+Shift+I`) with pure terminal-core logic, full UI/menu/status-bar integration, and unit + GPUI tests:

- **Pure terminal logic (`nekoterm-term-core`)**:
  - `vi_mode.rs`: `CopyModeState`, `VisualKind` (`Char`/`Line`/`Block`), `SearchDir` (`Forward`/`Backward`), pure key decoder (`decode_key`), and execution over `alacritty_terminal::Term` (`hjkl`/arrows, `0`/`^`/`$`, `w`/`b`/`e`/`W`/`B`/`E`/`ge`/`gE`, `H`/`M`/`L`, `gg`/`G`, `Ctrl+u`/`d`/`b`/`f`/`PageUp`/`PageDown` with clamping, `v`/`V`/`Ctrl+v` anchor-preserving visual selection with `include_all()`, `y`/`Enter` yank, `/` & `?` literal inline search + `n`/`N` wrap-around, `Escape`/`q`/`Ctrl+c` restoring `saved_display_offset`).
  - `quick_select.rs`: linear-time ReDoS-proof viewport scanner (joining soft-wrapped lines and handling wide-char spacers) detecting OSC 8 hyperlinks, URLs, UUIDs, IPv4 (`:port`/`/cidr`) & IPv6, Kubernetes pod names, file paths (`:line[:col]`), git/SHA hex hashes, and quoted strings; overlap deduplication; strictly prefix-free home-row-first 1+2-letter label generator (up to 676 hints); incremental filter state machine with lowercase copy and Shift/uppercase paste.
- **App & UI wiring (`nekoterm-ui`, `nekoterm`)**:
  - Registered `Action::CopyMode` and `Action::QuickSelect` in `actions.rs`, `icons.rs`, `discover.rs`, `toolbar_editor.rs`, `term_menu.rs` (`Sub::Output`, 11 rows max <= 12), `root/ctx_menu.rs`, `root/ui_map.rs`, and `root.rs`.
  - Wired `TerminalView` (`view.rs` & `view/find_ui.rs`) with mutual exclusion between Find / Copy Mode / Quick-Select, pre-PTY keyboard interception (works on ended and Observe panes with zero PTY leaks), IME gating, mouse-reporting suppression, auto-cancellation of Quick-Select on click/scroll/resize/restart, `sync_term_state` + `bump_selection` cache refresh, high-contrast solid Copy Mode block cursor, Quick-Select highlight/underline/clamped badge rendering, top-right floating mode pills, and `ViewEvent::ModeChanged` forwarding through `SshView`/`StreamView` to `StatusBarView`.

- **Review hardening (12 findings fixed with regression tests)**:
  - Clamped `vi_mode_cursor` across `swap_alt`, `set_options`, `Snapshot::update_incremental`, `apply_command`, `preview_search`, and `SearchCancel` (prevents OOB panics on alt-screen swap, history shrink, resize, or scrollback clear).
  - Stamped Quick-Select with `(grid_gen, display_offset)` under `term.lock()` and auto-cancelled on live PTY output (eliminates TOCTOU stale-hint paste).
  - Handled `Ctrl+Shift+C` in Copy Mode to copy selection without exiting or clearing visual mode.
  - Eliminated all $O(N^2)$ paths in `quick_select.rs` (single-pass URL trailing punctuation trim + scan cap, bounded IPv6 `]` scan, bounded escaped/unclosed quote scan, `BTreeMap` $O(C \log C)$ overlap dedup).
  - Guarded Copy Mode / Quick-Select against `inband_blocks_input()` and `tmux_blocks_input()`, reconciled `CopyModeState.visual` when `term.selection` is cleared externally, exited Copy Mode before gutter-click / Paste / SelectAll, prevented Quick-Select click-dismiss from leaking mouse reports to PTY apps, cancelled Quick-Select on focus loss / window deactivation / hide, dispatched context-menu Copy Mode / Quick-Select directly on the right-clicked pane, and added paste-mode pill tint + ended-session notice.

## Follow-ups

- none yet
