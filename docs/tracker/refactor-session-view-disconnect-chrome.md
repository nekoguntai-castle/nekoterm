# Share disconnect banner, auto-reconnect, question-mark chip, and notice stack across remote session views

- Session: Linux
- Branch: `refactor/session-view-disconnect-chrome`
- State: in review
- Started: 2026-12-31
- Replaces: new
- Follows: `refactor-root-menus-and-pane-headers`
- PR: (pending)

Eliminates `-477` net lines across `ssh_view.rs`, `streams/view.rs`, and `remote_desktop_view.rs` by sharing disconnect, auto-reconnect, and notice chrome:
1. Shared auto-reconnect driver (`reconnect::AutoReconnectHost`, `try_fire_due`, `fire_auto_reconnect`, `spawn_countdown`, plus `session_down::repaint_after`) shared by `SshView` and `StreamView`.
2. Shared `banner::question_mark`, `banner::window_banner_body`, and `session_down::Down<EditForm>` helpers (`edit_open`, `handle_edit_event`, `close_edit`, `validate_edit`, `banner_question_focus`, `banner_question_handles`, `press_gate`, `bring_banner_back`, `handle_banner_window_key`) across `SshView`, `StreamView`, and `RemoteDesktopView`.
3. Shared `banner::notice_stack` overlay between `SshView` and `StreamView` (with updated `~streambar.dismiss_one@streambar` needle in `root/ui_map/needles.rs`).

Independent read-only review found zero High or Medium bugs and 2 Low hardening items (both fixed with regression tests):
- Narrowed `AutoReconnectHost::auto_reconnect_mut` to `take_auto_reconnect_due` so `reconnect.rs` cannot bypass `cancel_auto_reconnect` at compile time, with a source-guard unit test.
- Updated `Down::close_edit(down)` to unconditionally drop `self.edit` while still returning `false` when `!down`.
- Extended tests for reversed/capped 6-item `notice_stack` dismissal and end-to-end `fire_auto_reconnect` / zero-delay `spawn_countdown` firing.

Verified locally on Linux with `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo check -p nekoterm --features test-hooks`, and `NEKOTERM_SSH_TESTS=skip NEKOTERM_TELNET_TESTS=skip cargo test --profile ci-unit --workspace`. Not covered locally: Windows cross-compile (`cross-windows` CI) and Docker/Xvfb E2E suites (Forgejo CI).

## Follow-ups

- None yet.
