# Standardize modal chrome, trust consent dialogs, UI primitives, and Settings/Sidebar helpers

- Session: Linux
- Branch: `refactor/modals-and-ui-primitives`
- State: in review
- Started: 2026-12-31
- Replaces: new
- Follows: `refactor-files-and-transfers-dedup`
- PR: (pending)

Final PR of the UI duplication reduction track across 37 files:
1. Promoted reusable primitives into `nekoterm-ui/src/ui/widgets.rs` & `modal.rs`: `clamp_progress` / `progress_bar`, `panel_header_bar` / `panel_header`, `card_box`, `close_icon_btn`, keyboard-accessible `color_swatch_strip`, `backdrop_dismissable_with`, and `dialog_footer_centered`.
2. Parameterized `confirm::QuietGate::with_duration`, removed duplicate `AgentConsentGate`, and extracted shared trust-consent helpers (`WatchPoll` / `watch_request_gone`, `trust_key_capture`, `keyboard_click_in_grace`, `trust_consent_body`) used by `X11TrustDialog` and `AgentFwdTrustDialog`.
3. Standardized `dialog_root_close`, `dialog_root`, `dialog_footer` / `dialog_footer_centered`, `FloatFrame`, `backdrop_dismissable_with`, and `dialogs::open` (`open_settings` + `VaultAwareDialog` / `push_vault_modal`).
4. Adopted shared primitives across `ai_panel.rs`, `widgets_panel.rs`, `fleet_diff_panel.rs`, `inband_ui.rs`, `update/dialog.rs`, `swatches.rs`, `editor/mod.rs`, `toolbar_editor.rs`, `ssh_view.rs`, `streams/view.rs`, `root.rs`, `sidebar.rs` (`sidebar_section_header`), and `settings_ui.rs` (`render_trusted_host_list`, `WriteMode::{Debounced, Immediate}`, `edit_ai_text_field`).

Independent read-only review found zero High or Medium bugs and 4 Low polish items, all fixed with tests:
- Removed stale `Btn::small` mention from this tracker file.
- Switched `backdrop_dismissable_with` child IDs from `format!` to `ElementId::NamedChild` and added a GPUI test for top-offset click dismissal outside vs inside the card.
- Upgraded `watch_request_gone` to 3-state `WatchPoll::{Wait, Close, Stop}` so the 250 ms polling task exits immediately once `d.answered` is true.
- Sanitized non-positive/non-finite `height` in `widgets::progress_bar` with edge-case test coverage.

Verified locally on Linux with `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo check -p nekoterm --features test-hooks`, and `NEKOTERM_SSH_TESTS=skip NEKOTERM_TELNET_TESTS=skip cargo test --profile ci-unit --workspace`. Not covered locally: Windows cross-compile (`cross-windows` CI) and Docker/Xvfb E2E suites (Forgejo CI).

## Follow-ups

- None yet.
