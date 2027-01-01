# UI list virtualization and per-render cache reductions

- Session: Linux
- Branch: `perf/ui-list-virtualization`
- State: in review
- Started: 2026-12-31
- Replaces: `docs/tracker/docs-scrub2-followups.md` row F7 (bounded scroll area for Quick Commands list)
- Follows: `perf-ui-text-shaping-and-triggers`
- PR: (pending)

Eliminates eager unvirtualized list rendering and repeated per-render filtering, JSON parsing, sanitization, and keymap cloning across panels, sidebar, and dialogs:
1. `nekoterm-ui/src/ui/list.rs`: added shared `list_thumb_overlay`, `minimal_splice_range`, and `sync_list_state_keys` (common prefix + suffix minimal splicing for `gpui::ListState` so scroll position and wheel events stay intact on top/mid updates).
2. `AiPanel`: cached parsed AI settings + enabled MCP servers (ABA-free `Arc::ptr_eq`) and pre-sanitized chat/tool/command display strings on append; virtualized chat history with `gpui::list` (`ListState`).
3. `FleetDiffPanel`: shared `Arc<FleetRound>` / `Arc<RoundAnalysis>` across selection and mode changes without deep cloning; virtualized host list and flattened diff/raw lines via `virtual_list`.
4. `TransfersPanel` & expanded `TransferStrip`: virtualized variable-height transfer rows via `gpui::list` (`ListState`) + `list_thumb_overlay`.
5. `CommandPalette` & `QuickDrawer`: stopped cloning `KeymapGlobal` per render; cached flattened `QuickDrawer` rows (`Arc<Vec<DrawerRow>>`) and virtualized with `gpui::list`.
6. `CompareDialog`: cached `visible_indices` (`Arc<Vec<usize>>`) on `CompareState` (enforced via private fields) so checkbox toggles never recompute indices.
7. `Sidebar` (Recent & SSH Config via `virtual_list`), `McpBridgeActivityDialog` (`virtual_list`), and `HostDiscoveryDialog` / `ContainersDialog` / `SshConfigImportDialog` (`gpui::list` + `list_thumb_overlay`): virtualized lists and cached filtered rows/counts on input/data change.
8. `SettingsDialog` (Keybindings & Quick Commands): cached `KeysCache` (grouped rows + fold sections) and `QuickCache` (`bm_map`, placeholder counts, filtered indices), with a bounded `virtual_list` for Quick Commands (F7).

Independent read-only review + full workspace test run found 1 `ui_map` needle mismatch and 5 review items, all fixed with regression tests:
- Restored loop index name `i` in `Sidebar::render_recents` so `root::ui_map::every_hand_recorded_row_still_matches_its_source` matches `small(("sb-recent-save", i), RECENT_SAVE_LABEL)`.
- Replaced prefix-only `ListState` splicing with minimal prefix+suffix `sync_list_state_keys` in `AiPanel`, `TransfersPanel`, `TransferStrip`, and `QuickDrawer` to stop scroll jumps/dropped wheel events on top/mid updates.
- Moved `list_thumb_overlay` into `nekoterm-ui/src/ui/list.rs` (deduplicating 4 copies) and added scrollbar thumb overlays to `HostDiscoveryDialog`, `ContainersDialog`, and `SshConfigImportDialog`.
- Added missing `KeysCache` generation bumps in `SettingsDialog::record_when_known` (`quick_meta_gen`, `bookmarks_gen`) and `settings_ui/search.rs` (`folds_gen`), and `data_gen` guard in `quick_selected`.
- Changed `McpBridgeActivityDialog` audit list from `.flex_none()` to `.flex_shrink().min_h(px(60.0))`, raised `HOST_ROW_ESTIMATE_H` to `96.0`, synced `AiPanel::finish_send_with_tools` early return & error scroll behavior, and privatized `CompareState::{rows, show_unchanged}`.

Verified locally on Linux with `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo check -p nekoterm --features test-hooks`, and `NEKOTERM_SSH_TESTS=skip NEKOTERM_TELNET_TESTS=skip cargo test --profile ci-unit --workspace`. Not covered locally: Windows cross-compile (`cross-windows` CI) and Docker/Xvfb E2E suites (Forgejo CI).

## Follow-ups

- None yet.
