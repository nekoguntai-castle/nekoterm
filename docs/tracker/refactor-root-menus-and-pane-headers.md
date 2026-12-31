# Unify Root context menus, tiled/floating pane headers, and Pane dispatch

- Session: Linux
- Branch: `refactor/root-menus-and-pane-headers`
- State: in review
- Started: 2026-12-31
- Replaces: new
- Follows: `refactor-root-chrome-entities`
- PR: (pending)

Reduces structural duplication across `root.rs`, `root/left.rs`, `root/toolbar.rs`, `root/tab_menu.rs`, and `root/ctx_menu.rs`:
1. Unified `ActiveMenu` (8 enum variants), 8 parallel `check_*_menu` staleness checkers, and 14 context menu builders into a single `ActiveMenu` struct with declarative `MenuStaleRule`, `MenuFocusPolicy`, `MenuDismissSlot`, `Root::show_context_menu(...)` (with entity-ID-guarded `take_active_menu_if`), and a single `Root::check_active_menu(window, cx)`.
2. Unified tiled and floating pane header badge/button chrome in `root.rs` (also fixing the missing `● CAST` badge on floating panes) and deduplicated the 4 identical Escape-cancels-drag `intercept_keystrokes` closures into `escape_cancels_drag`.
3. Promoted 17 recurring `match &ps.view { Pane::... }` queries/mutators onto `impl Pane`.

Independent read-only review found 1 confirmed Medium and 2 plausible Low issues, all fixed with regression tests:
- Added `pane_question_open` (`self.window_question(window, cx).is_some()`) to `MenuStaleContext` and base staleness guard in `MenuStaleRule::is_stale` so an arriving `PaneQuestion` expires any open menu instead of leaving `Layer::Menu` holding focus behind it.
- Moved `toolbar_editor_open` into the base overlay staleness guard in `MenuStaleRule::is_stale` so opening the toolbar editor expires any non-toolbar open menu as well.
- Removed redundant `casting: bool` parameter from `Root::pane_header_flags` (derived directly from `ps.view.is_casting(cx)`) and added GPUI regression coverage for toolbar-editor expiration and synchronous submenu replacement ignoring stale `Dismissed` events.

Verified locally on Linux with `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo check -p nekoterm --features test-hooks`, and `NEKOTERM_SSH_TESTS=skip NEKOTERM_TELNET_TESTS=skip cargo test --profile ci-unit --workspace`. Not covered locally: Windows cross-compile (`cross-windows` CI) and Docker/Xvfb E2E suites (Forgejo CI).

## Follow-ups

- None yet.
