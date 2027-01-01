# Global hotkey drop-down visor, system tray, SFTP UX depth, and accessibility groundwork

- Session: Linux
- Branch: `feat/visor-tray-and-sftp-ux`
- State: in progress
- Started: 2026-04-17
- Replaces: new
- Follows: none
- PR: pending

Implements three feature groups with zero new external crates:

1. **Global hotkey drop-down visor & system tray**:
   - Added `toggle_visor: bool` to `single_instance::Request` (wire version 2 + older-instance refusal) and `--toggle-visor` CLI flag (mutually exclusive with `--mcp`).
   - Registered `ui.visor_enabled` (default `false`), `ui.visor_height_pct` (`20..=90`, default `45`), and `ui.minimize_to_tray` (default `false`) in `Settings > Window` (Advanced fold).
   - Added `Action::ToggleVisor` (`"Toggle drop-down visor"`) wired into the `+` menu, Command Palette, and Toolbar Editor catalog, plus `visor::visor_bounds` and `window_hub::toggle_visor` / `handle_handoff`.
   - Added `nekoterm_core::platform::tray` (`TrayEvent`, `TrayHandle`, `SUPPORTED`) with Windows (`Shell_NotifyIconW` + hidden `HWND_MESSAGE` + Win32 popup menu + `platform::window_vis::{hide, show}`), Linux (`zbus` `org.kde.StatusNotifierItem`, graceful no-op without session bus/watcher), and no-op stub elsewhere, wired into `Root::request_close_window` for minimize-to-tray.

2. **SFTP UX depth**:
   - **Remote-to-remote server copy**: added `FilesEvent::CopyToServer`, `files/server_copy.rs::ServerCopyDialog` (with Prod-Lock warning, arm checkbox, grace period, and mid-dialog TOCTOU check), remote-to-remote drag planning in `files/drag.rs`, streaming directly via `run_transfer_with(&Place::Remote, &Place::Remote)` with `RemoteNames::Sanitize` and zero local temp files, plus toolbar `"Export & reveal..."`.
   - **Pure-SFTP remote search**: added `nekoterm_core::ssh::sftp::search` (BFS walk, no symlink follow, hard caps on depth/entries/matches, bounded UTF-8 content search skipping binary/NUL) and `files/search.rs::RemoteSearchDialog` (`Search...` toolbar button / `Ctrl+Shift+F`).
   - **Pure-SFTP `.tar.gz` archive create & extract**: added `nekoterm_core::ssh::sftp::archive` using `flate2` + strict POSIX ustar reader/writer with traversal, absolute-path, symlink/hardlink/device/FIFO, entry-count, and decompression-bomb guards, wired to `Choice::CompressTarGz` and `Choice::ExtractArchive` with Prod-Lock confirmation.
   - **Built-in remote file editor**: added `files/inline_edit.rs::InlineEditDialog` (`<= 512 KiB`, strict UTF-8 / no-NUL, works in Private tabs with zero local temp files, `SharedRegistry` claim, SHA-256 + `lstat` baseline conflict detection, Prod-Lock arming, atomic save via `write_file_atomic`), reachable from `Choice::QuickEdit` and Quick Preview's `"Edit in NekoTerm"` button.
   - Kept `files/menu.rs` `remote_items` strictly `<= 12` rows for every file type and selection state.

3. **Accessibility groundwork**:
   - Added OS high-contrast and reduced-motion detection in `nekoterm_core::platform` (`SPI_GETHIGHCONTRAST` on Windows; non-blocking `GTK_THEME` / `GTK_ENABLE_ANIMATIONS` + `NEKOTERM_HIGH_CONTRAST` / `NEKOTERM_REDUCE_MOTION` overrides on Unix).
   - Registered `ui.reduced_motion` (`auto`/`on`/`off`), `ui.high_contrast` (`auto`/`on`/`off`), and `ui.always_show_focus_ring` (`bool`) under `Settings > Appearance` (`Accessibility` section).
   - Added built-in WCAG AAA themes `builtin:high-contrast-dark` and `builtin:high-contrast-light`, `Palette::with_high_contrast()`, automatic WCAG AAA (`7.0`) terminal contrast in `readable.rs` under high contrast, persistent focus rings, reduced-motion gating of `view::cursor_blinking` and `view::visual_bell_alpha`, and zero-dep AccessKit-ready semantic metadata (`nekoterm_ui::ui::a11y`) attached to core primitives.

## Review fixes

- **Prod-Lock TOCTOU in `InlineEditDialog::save`**: shared `prod_lock_live: Arc<AtomicBool>` updated in `set_prod_lock` and checked both before and inside `write_file_atomic`'s `before_publish` hook so zero bytes land on Production if Prod-Lock turns on mid-save.
- **POSIX ustar hardening (`sftp/archive.rs`)**: replaced untrusted `vec![0u8; size]` pre-allocation with incremental bounded reading (`Vec::with_capacity(size.min(64 KiB))` + `take(size)`), enforced exact POSIX magic (`b"ustar\0"`), rejected PAX `x`/`g` headers fail-closed, skipped benign root `"."`/`"./"` directory entries, hardened `parse_octal` against signs and post-NUL junk, and added remote symlink refusal along intermediate/target extraction paths.
- **Tray & visor lifecycle (`tray/windows.rs`, `tray/linux.rs`, `window_vis.rs`, `window_hub.rs`)**: non-blocking background tray startup with 2s D-Bus method timeout, `WM_CANCELMODE`/`EndMenu` + `WM_NULL` + `WM_DESTROY` `NIM_DELETE` + `UnregisterClassW` on Windows, `IsIconic` -> `SW_RESTORE`, explicit `rt.tray = None` on app quit, auto-unhiding tray-hidden windows on handoff, Quit confirmation, and when `ui.minimize_to_tray` turns off, honoring `ui.visor_enabled` in `toggle_visor`, `prune_closed_windows` before visor toggle, and syncing `tray_hidden_windows`/`visor_visible` on window activation.
- **High-contrast & palette consistency (`window_hub.rs`, `root/look.rs`, `root.rs`, `palette.rs`)**: shared `effective_palette` helper across runtime & root, forced opaque `(1.0, 1.0)` in `sync_chrome_alpha` under high contrast, live OS high-contrast flip detection via `last_high_contrast`, WCAG AAA `accent`/`accent_text` + `pane_active` refresh, and non-racing pure unit tests in `view.rs`.
- **SFTP UX hardening (`files/mod.rs`, `root.rs`)**: RAII `ClaimGuard` for `SharedRegistry` in `open_inline_edit_path`, fail-closed destination liveness/connection check in `open_server_copy_dialog` and `FilesView::dropped`, explicit Prod-Lock `ConfirmSpec` before creating `.tar.gz` archives on Production, case-insensitive `.tar.gz`/`.tgz` check, monotonic `archive_gen` + cancel on drop/Prod-Lock activation, and batch-complete tracking for `Export & reveal`.

## Follow-ups

- None yet.
