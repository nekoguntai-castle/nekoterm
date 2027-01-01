# Independent UI chrome scale, customizable status bar segments, Command Palette MRU, and Asciinema `.cast` replay viewer

- Session: Linux
- Branch: `feat/chrome-scale-status-bar-palette`
- State: in review
- Started: 2026-04-17
- Replaces: new
- Follows: none
- PR: pending

Implements four UX and productivity improvements:

1. **Independent UI chrome scale (`ui.chrome_scale`)**:
   - Registered `ui.chrome_scale` (`Float` in `0.85..=1.35`, default `1.0`) under `Settings > Appearance` with a 5-preset segmented control (`90%`, `100%`, `110%`, `125%`, `135%`).
   - Added `BASE_REM`, `srem()`, `scaled_px()`, `clamp_chrome_scale()`, `chrome_scale()`, and `set_chrome_scale()` in `nekoterm-ui::ui::scale`, converting primary chrome `.text_size(px(T_*))` calls to `.text_size(srem(T_*))` and scaling chrome bar heights via `scaled_px` (bit-for-bit identity at `1.0`).
   - `Root` updates `window.set_rem_size(px(16.0 * scale))` and resizes panes on scale change; `TerminalView` grid font size stays 100% independent of `ui.chrome_scale`.

2. **Customizable status bar segments**:
   - Added `ui.status_bar_cwd` (default `true`), `ui.status_bar_git` (default `true`), `ui.status_bar_command_status` (default `true`), and `ui.status_bar_clock` (default `false`) under `Settings > Window` (Advanced fold).
   - Reads CWD synchronously from `TerminalView::shown_dir()`, OSC 133 last finished command exit code & duration via `ShellState::last_finished_command()` + atomic `shell_status_dirty` wake flag, pure-Rust off-UI-thread local Git branch (no subprocesses, rejects UNC/device paths & symlinks, bounded 4 KiB reads, 3s TTL cache), and on-demand `HH:MM` clock timer using `crate::clock::local_hour_minute()` (zero timer when hidden or disabled).

3. **Command Palette MRU & broader indexing**:
   - Indexed all 13 `Settings: <Page>` sections (`Entry::Settings`) and recent quick-connects (`Entry::Recent`, gated by `history_enabled`), closing the palette before dispatching `AppRequest::Open(_)` and `AppRequest::ConnectQuick(_)`.
   - Added bounded in-memory `PaletteMru` (cap 32, newest first) on `Root`: floats MRU items to the top on empty queries and breaks ties within the same match tier on non-empty queries, while never recording `Entry::Tab` or any execution originating from a Private tab.

4. **Asciinema `.cast` replay viewer**:
   - Added strict, bounded, zero-dependency v2 `.cast` parser (`parse_cast_reader`, `parse_cast_file`) in `nekoterm-core::terminal::asciinema` (refuses symlinks & UNC/device paths, caps file size at 32 MiB, line length at 4 MiB, events at 500k, clamps dimensions `1..=500` x `1..=200`, enforces finite non-negative monotonic timestamps, ignores `"i"`/`"m"`/unknown codes, sanitizes title).
   - Added headless read-only `CastReplayView` (`Pane::CastReplay`) backed by `Term<VoidListener>` + `Processor` (zero PTY, zero OSC 52, zero notifications/network/shell hooks) with Play/Pause (`Space`), clickable scrub bar, `Left`/`Right`/`Home`/`End` seek, speed cycle (`0.5x`/`1x`/`2x`/`4x`), sanitized title, and dimensions badge.
   - Wired `Action::OpenCastReplay` (`"Open recording..."`) into the tab bar's `+` menu, Command Palette, and Toolbar Editor catalog, skipping `Pane::CastReplay` in `session_restore`.

## Review fixes

- Gated `CastReplayView::{is_playing, dimensions}` with `#[cfg(all(test, not(windows)))]` for clean Windows ARM64 builds under `-D warnings`.
- Updated the `.cached(...)` `StatusBarView` height in `Root::render` to `self.status_bar_height()` so scaled status bars are never clipped at 22 px.
- Added `nekoterm_core::platform::open_regular_nofollow` (`O_NOFOLLOW` on Unix + fd regular-file verification) used by both `parse_cast_file` and `read_git_branch`, plus UNC prefix and symlinked-`gitdir` rejection.
- Clipped `CastReplayView` terminal canvas painting via `.overflow_hidden()`, zero-size guard, and `window.with_content_mask(...)`.
- Hardened `GitBranchCache` invalidation (`git_branch_gen` bumped on early returns, `force` bypasses `in_flight`, refreshed on intra-tab `focus_pane`).
- Stripped optional UTF-8 BOM on line 1 in `.cast` parsing and clamped `CastReplayEngine` header/resize dimensions.
- Deduplicated palette `Entry::Recent` against saved bookmarks, added `PaletteMru::clear_recents()` on `history_enabled = false` and `AppRequest::RecentChanged`, and surfaced `Private` in `TabEntry::hint()`.
- Converted remaining chrome sub-element heights/sizes in `tabs.rs`, `toolbar.rs`, and `ellipsis.rs` to `srem(...)`.

## Follow-ups

- None yet.
