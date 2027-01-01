# Deduplicate FilesView/LocalView list controller and Transfer row rendering

- Session: Linux
- Branch: `refactor/files-and-transfers-dedup`
- State: in review
- Started: 2026-12-31
- Replaces: new
- Follows: `refactor-session-view-disconnect-chrome`
- PR: (pending)

Deduplicates list controller and transfer-row UI across `files/rows.rs`, `files/local.rs`, `files/mod.rs`, `transfers_view.rs`, `transfer_strip_view.rs`, and `transfers_panel.rs` (`-148` in `local.rs`, `-197` in `files/mod.rs`, `-57` in `transfer_strip_view.rs`, `-69` in `transfers_panel.rs`):
1. Shared `FilesView` / `LocalView` helpers in `files/rows.rs`: `ListKeyAction` / `classify_list_key` (also harmonizing `FilesView` `F2`/`F7`/`Delete` to require unmodified keys like `LocalView`), `header_cell`, `format_listing_counts`, `width_measure_canvas`, and `docked_head`.
2. Shared transfer chrome in `transfers_view.rs`: `clamp_progress` / `transfer_progress_bar`, `ledger_error_banner`, `UnifiedRowView` / `unified_row_tooltip` / `render_unified_transfer_row` (shared by `TransferStrip` and `TransfersPanel`), and `small_btn(SmallBtnStyle::Toolbar(enabled))` replacing `FilesView::small_button`.

Independent read-only review found 1 confirmed Medium issue, fixed with regression test:
- Added `cx.stop_propagation()` to action button clicks in `render_unified_transfer_row` (and `strip-dismiss` in `transfer_strip_view.rs`) so clicking `Remove`/`Retry`/`Resume`/`Show in folder` inside `TransfersPanel` does not bubble to the parent row's `on_click` and overwrite `selected`.

Verified locally on Linux with `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo check -p nekoterm --features test-hooks`, and `NEKOTERM_SSH_TESTS=skip NEKOTERM_TELNET_TESTS=skip cargo test --profile ci-unit --workspace`. Not covered locally: Windows cross-compile (`cross-windows` CI) and Docker/Xvfb E2E suites (Forgejo CI).

## Follow-ups

- None yet.
