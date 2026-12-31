# Fix fleet-capture disarm race and show chosen background picture in Settings preview (B3-13)

- Session: Linux
- Branch: `fix/backlog-fleet-race-and-preview`
- State: in review
- Started: 2026-12-31
- Replaces: `docs/tracker/docs-scrub2-followups.md` row B3-13 (picture preview portion)
- Follows: `feat-scrub2-settings.md`
- PR: (pending)

Two targeted backlog fixes:

1. **Fleet Diff capture disarm race (`crates/nekoterm/src/terminal.rs`)**: `push_fleet_mark` now re-checks `fleet_capture_armed` (`Ordering::SeqCst`) while holding the `fleet_marks` mutex and returns `bool`, preventing a parser thread from enqueuing a stale mark or waking the UI after `set_fleet_capture_armed(false)` returns. Fixes the intermittent `fleet_capture_tracks_atomics_and_captures_only_when_armed` failure under parallel load; covered by `disarm_never_leaves_a_racing_mark_in_queue`.
2. **Chosen background picture in Settings live preview (`B3-13`)**: adds `bg_image::load_preview` (bounded to 640 px for preview cards), `PreviewSpec::image_fit` + `preview_object_fit`, explicit `PreviewImageState` (`Idle`/`Loading`/`Ready`/`Failed`) with generation-guarded off-UI-thread decoding and GPU texture cleanup, and renders the actual chosen background picture in both the full and compact live terminal preview cards.

Independent read-only review found 6 confirmed issues (1 High, 2 Medium, 3 Low), all fixed with regression tests:
- Drop GPU preview and pack-thumbnail textures via `SettingsDialog::drop_gpu_images(window)` in `Root::remove_modal` so closing Settings never leaks window atlas VRAM.
- Represent `PreviewImageState::Failed` explicitly and fold it into `preview_in_force.picture_failed` so missing/corrupt pictures clear the preview instead of staying stuck on the placeholder landscape.
- Invalidate the preview cache on same-path re-selection (`bg_try_path_with_token`, `bg_pick_pack`), non-Background resets/reverts (`sync_widgets`), cross-window pack changes (`Root::on_picture_files_changed`), and on-disk changes (`Root::recheck_images`).
- Drop never-painted stale off-thread decodes immediately instead of pinning them in `retired`.
- Paint the terminal background fill behind `gpui::img` so `Contain`/`Center` letterboxing and transparent images show the theme colour rather than the dialog panel.
- Only compute/decode the preview in `render_terminal` for `Appearance` and `Background` (not `Terminal` or `Shell`).

Verified locally with `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, and the full `nekoterm` library test suite (`NEKOTERM_SSH_TESTS=skip NEKOTERM_TELNET_TESTS=skip`).

## Follow-ups

- `B3-13` footer consistency review if a future change unifies inline sub-editors with the dialog footer (keeping `Apply theme` next to `Close` per PR 364 and `scripts/e2e-app.sh`).
