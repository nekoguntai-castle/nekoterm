# Undo Close Tab, Scrollbar Overview Ticks, SFTP Symlink UI, and Clickable `file:line:col` Paths

- Session: Linux
- Branch: `feat/undo-close-tab-and-scrollbar-ticks`
- State: in progress
- Started: 2027-01-01
- Replaces: new
- Follows: none
- PR:

## What changed

1. **Undo Close Tab (`Action::ReopenClosedTab`)**:
   - Added `Action::ReopenClosedTab` (`reopen_closed_tab`, `"Reopen closed tab"`, default `Ctrl+Shift+A` on Linux/Windows and `Cmd+Shift+T` + `Ctrl+Shift+A` on macOS, listed in `NEW_DEFAULTS`, non-external, `once_per_press`), classified in `discover.rs`, `toolbar_editor.rs`, and `icons.rs`.
   - Added bounded per-window in-memory `closed_tabs: VecDeque<RestoredTab>` (cap 20) on `Root`, recording non-tmux tabs before removal in both `Root::close_tab` and `Root::close_pane` (while `Root::close_replaced` skips undo recording so replaced `NoticeKind::Reconnect` placeholders never enter the stack). Private tabs are filtered out via `session_restore::capture_tab` and mixed tabs scrub private panes/titles. `reopen_closed_tab` loops past unlaunchable entries and toasts if the stack drains.
   - Added `"Reopen closed tab"` entry to the tab context menu (`tab_menu.rs` / `ui_map.rs`, 12/12 `MAX_MENU_ROWS`).

2. **Scrollbar Overview Ticks**:
   - Added `Finder::matches(&self) -> &[Span]` and `ShellState::scrollbar_marks_for` (`ScrollbarPromptMark`).
   - Added bounded epoch-synced `AlertLines` (`MAX_ALERT_LINES = 256`) on `terminal::Shared`, synchronized in `sync_stores` and populated at the end of `parse_batch` from per-batch alert newline offsets (skipping `alt_screen`).
   - Added pure `compute_scrollbar_ticks` with 2 px bucket coalescing by priority (`FindCurrent > FindMatch > TriggerAlert > PromptFailed > PromptOk`), cached `scrollbar_marks` / `scrollbar_alerts` on `Frame`, and painted overview ticks underneath the semi-transparent scrollbar thumb.

3. **SFTP Symlink Creation in Files UI**:
   - Added `files::model::check_symlink_target` and `files::symlink::SymlinkDialog` (two `TextField`s, live sanitized preview via `safe_text`, Production-lock warning/arming/grace guard, `Esc` cancel, `Enter` submit).
   - Wired `Choice::CreateSymlink` (`"Create symlink..."`) in `files/menu.rs`, `"New symlink"` button in standalone Files pane, `"New symlink..."` in `root/left.rs` bar menu (`BarAction::NewSymlink`), disconnect cleanup, `open_dialog_entities`, `set_prod_lock`, TOCTOU `prod_lock_mid_dialog_aborted` guard, and `c.symlink(target_path, link_path)` (target first, link second).

4. **Clickable `file:line:col` Paths in Terminal Output**:
   - Added `platform::editor_location_args` and `platform::open_in_editor_at` on `mod.rs`, `unix.rs`, and `windows.rs` (enforcing `is_dangerous_edit_extension`, zero shell invocation, dash-arg guard).
   - Added `FileLink`, `LinkTarget`, pure zero-I/O `parse_file_link`, `link_at_with_files`, `Cmd::OpenFile` (`"Open file in editor"` sharing the URL menu slot) in `term_menu.rs`.
   - Enabled `TerminalView::local_file_links` strictly for plain local shell panes (`LocalOrigin::DefaultShell | LocalOrigin::ShellProfile { .. }`), emitting `ViewEvent::OpenFileLink` on Ctrl/Cmd+Click and resolving/verifying/opening files off the UI thread via `app::bg_in`.

## Review Fixes

- Hardened `parse_file_link` and `resolve_local_file_path` against mixed-slash UNC prefixes (`//`, `\\`, `/\`, `\/`), `~otheruser/...`, `Path::join` replacement tails (root/prefix/drive in relative or `~/` tails), and Windows UNC/device prefixes (`is_unc_or_device_path`).
- Added `canonicalize` + dangerous-extension + UNC/device validation on both supplied and canonicalized targets in `open_in_editor_at` and `open_terminal_file_link`.
- Guarded leading `+` relative paths in `guard_dash_arg` (prevents `gvim`/`emacs`/`gedit` `+cmd` injection) and made dash/plus path tests use OS-native `Path::new(".").join(...)`.
- Added `LocalOrigin::allows_local_file_links()` excluding `wsl:*` profiles alongside containers and discovered hosts.
- Switched non-macOS `REOPEN_CLOSED_TAB` default from `ctrl-shift-u` (IBus collision) to `ctrl-shift-a` (keeping `cmd-shift-t` primary on macOS).
- Remapped `AlertLines` via `LineAnchors` across `Terminal::resize` reflow and cleared them on alternate-screen resize.
- Split `close_pane_with_undo` so `Root::close_replaced` does not push replaced `NoticeKind::Reconnect` placeholders onto `closed_tabs`; looped `reopen_closed_tab` past unlaunchable entries.
- Bounded `SymlinkDialog` folder display and preview to 200 chars via `display_text`.
- Expanded `is_domain_tld_like` for modern/ops TLDs (`dev`, `io`, `app`, `ai`, `internal`, `svc`, `cloud`, etc.).

## Verification

- `cargo fmt --all --check`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo check -p nekoterm --features test-hooks`
- Unit & GPUI tests across `nekoterm-core`, `nekoterm-term-core`, `nekoterm-ui`, and `nekoterm` (`root::`, `view::`, `files::`, `term_menu::`, `words_guard::`).

## Follow-ups

- None yet.
