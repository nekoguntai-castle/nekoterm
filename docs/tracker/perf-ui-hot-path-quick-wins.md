# UI hot-path performance quick wins (ShareRoster, ToolbarConfig, Files lock scan, hidden SSH metrics, RemoteDesktopView pacing, off-thread fs inspect)

- Session: Linux
- Branch: `perf/ui-hot-path-quick-wins`
- State: in review
- Started: 2026-12-31
- Replaces: `docs/tracker/docs-scrub2-followups.md` row A1d-2 (LocalView symlink open & FilesView download inspect)
- Follows: none
- PR: (pending)

Targets seven verified UI hot-path bottlenecks identified in the UI performance audit:
1. `ShareRoster`: zero-clone `tab_summary_for_conn` / `tab_count_for_conn` lookup so `Root::tab_specs`, docked Files header (`root/left.rs`), and closed-popover `SshView::shared_chip` stop deep-cloning all sharers across all windows on every render (`O(T^2)` -> `O(T)`).
2. `Root`: cache parsed `Arc<ToolbarConfig>` alongside `self.settings` (updated via `Root::set_settings`) instead of deserializing & validating JSON 2–4x per `Root::render()`.
3. `Root::observe_self`: replace allocating/sorting `files_lock_tabs()` on every `Root` notify with a zero-allocation `files_lock_matches()` check (preserving the audit 2 K8 safety invariant).
4. `SshView`: propagate pane visibility from `Root::sync_pane_visibility` (including `Placement::ReplaceInPlace`) and pause `/proc` resource metrics polling while hidden (resuming immediately when shown, without blanking the last reading).
5. `RemoteDesktopView`: propagate pane visibility, bound/coalesce (`MAX_COALESCE = 256`) and pace (`FRAME_PACE_INTERVAL = 16ms`) `FrameUpdated` bursts, skip repaints while hidden (`hidden_dirty`), gate background builds on presentation (`current_image_presented`) so minimized/occluded windows never leak `retired_images` or churn snapshots, and build `RenderImage` off the UI thread with monotonic `image_gen` guards and GPU `drop_image` cleanup.
6. `TerminalView::on_mouse_leave` / `clear_pointer_state` & `window_hub::touch_activity`: stop notifying on `last_mouse_pos`-only leave, remove duplicate bubble `touch(cx)` handlers on `root` where `activity_capture` already captures mouse/scroll events, and throttle unlocked `touch_activity` writes to 1 s.
7. `LocalView::open_row` & `FilesView::download_to`/`download_merge`: offload synchronous `std::fs::metadata` / `dest::inspect` checks to `cx.background_executor()` with staleness guards.

Independent read-only review found 6 confirmed and 1 plausible issue (plus 1 bonus cleanup in `root/left.rs`), all fixed with regression tests:
- Added missing `#[cfg(not(windows))]` guard on `view::tests::on_mouse_leave_does_not_notify_when_only_last_mouse_pos_was_set` for Windows ARM64/x64 cross-compilation.
- Added `current_image_presented` tracking and presentation gating in `RemoteDesktopView` to prevent unbounded `retired_images` growth and snapshot churn when minimized/occluded.
- Routed `RemoteDesktopView::render()` through `maybe_start_or_pace_build` so pacing is never bypassed and removed premature double-notify from `flush_paced_frame`.
- Cancelled in-flight pre-resize `RenderImage` builds in `CoreEvent::Resized` and `CoreEvent::Connected` so stale completions cannot overwrite `self.fb_size`.
- Captured `origin_cwd` in `LocalView::open_row` and bumped `open_gen` in `nav.arrived` so an in-flight `list()` completing first cancels a stale symlink probe.
- Cancelled in-flight `RemoteDesktopView` builds on `set_visible(false)` and discarded hidden completions without accumulating `retired_images`.
- Bounded `coalesce_frame_event` at 256 iterations per poll turn.

Verified locally on Linux with `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, and `NEKOTERM_SSH_TESTS=skip NEKOTERM_TELNET_TESTS=skip cargo test --profile ci-unit --workspace`. Not covered locally: Windows cross-compile (`cargo xwin` not run locally; covered by Forgejo `cross-windows` CI) and Docker/Xvfb E2E suites (covered by Forgejo CI).

## Follow-ups

- None yet.
