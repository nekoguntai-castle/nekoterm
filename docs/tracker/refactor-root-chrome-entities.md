# Extract StatusBarView GPUI entity and split Root monolith submodules

- Session: Linux
- Branch: `refactor/root-chrome-entities`
- State: in review
- Started: 2026-12-31
- Replaces: new
- Follows: `perf-ui-list-virtualization`
- PR: (pending)

Isolates high-frequency status-bar redraws from `Root` and reduces the 30,022-line `root.rs` compilation unit to 21,362 lines:
1. `StatusBarView` (`crates/nekoterm/src/status_bar.rs` + `root.rs`): dedicated GPUI `Entity<StatusBarView>` mounted via `AnyView::cached` and observing `Root`, pulling `status_bar_model` & `palette` live on render (zero stale cached state). `ScrollChanged` and `GridResized` (`ViewEvent` / `SshEvent` / `StreamEvent`) notify only `StatusBarView` instead of invalidating all of `Root`.
2. `Root::refresh_transfers_from_other_window`: diffs `RailTransferBadge` (`running`, `unfocused`, `attention`, `inband_attention`) so transfer updates that don't change rail/tab/pane-header indicators notify only `StatusBarView` instead of rebuilding all of `Root`.
3. `root.rs` modularization: extracted `enum Pane` + `impl Pane` into `crates/nekoterm/src/root/pane_type.rs` and extracted ~8,560 lines of inline test modules into `crates/nekoterm/src/root/tests/` (`mod.rs`, `unit.rs`, `gpui.rs`, `subsystems.rs`); skipped `tests/` directories in `words_guard::walk()` and removed the stale test-only `root.rs` entry in `PROFILE_USES`.

Independent read-only review + full workspace test run found 3 `words_guard` test failures and 6 confirmed implicit-state issues (4 High, 1 Medium, 1 Low), all fixed with regression tests:
- Skipped `tests/` subdirectories in `words_guard.rs` and removed the stale test-only `root.rs` `PROFILE_USES` entry.
- Added `GridResized` events (`ViewEvent`/`SshEvent`/`StreamEvent`), deferred via `cx.defer` from `TerminalView::set_bounds_cx` (avoiding GPUI 0.2.2 `DrawPhase::Prepaint` notify suppression), so font zoom and internal pane flex chrome (e.g., `ssh-resource-bar`) refresh `cols×rows` in cached `StatusBarView`.
- Notified `Root` on `SshEvent::Established`, `StreamEvent::Established`, `RemoteDesktopViewEvent::Established`, non-clean `ViewEvent::Ended`, `SshEvent::Disconnected`, and `StreamEvent::Disconnected` so cached `StatusBarView` and chrome never stay stuck without dimensions or with a stale `LOG` badge.
- Added `inband_attention` to `RailTransferBadge` and emitted `ViewEvent::InbandTransferChanged` in `TerminalView::dismiss_inband_done` so background tab in-band failures and dismissals always notify `Root`.
- Removed redundant `|| self.widgets_panel_visible` from `refresh_transfers_from_other_window` since `WidgetsPanel` refreshes on its own 1 s timer.

Verified locally on Linux with `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo check -p nekoterm --features test-hooks`, and `NEKOTERM_SSH_TESTS=skip NEKOTERM_TELNET_TESTS=skip cargo test --profile ci-unit --workspace`. Not covered locally: Windows cross-compile (`cross-windows` CI) and Docker/Xvfb E2E suites (Forgejo CI).

## Follow-ups

- Further `TabBarView` / `GlobalToolbarView` entity extraction and lazy `SettingsDialog` page splitting after PR #1–#4 merge.
