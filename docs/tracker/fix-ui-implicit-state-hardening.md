# UI implicit-state hardening pass across app views and dialogs

- Session: Linux
- Branch: `fix/ui-implicit-state-hardening`
- State: in review
- Started: 2026-12-31
- Replaces: new
- Follows: none
- PR: (pending)

Hardens stale-state, lifecycle, and concurrency edge cases across 31 files in `crates/nekoterm/src/` with paired regression tests: AI/MCP (`ai_panel`, `mcp_bridge`, `mcp_modal`), sessions/streams/RDP/Prod Shield (`ssh_view`, `streams/adapter`, `streams/view`, `remote_desktop_view`, `prod_shield`), Files/transfers (`files/mod`, `files/compare`, `files/edit`, `transfer_strip_view`, `transfers_view`), workspace/tmux/windows (`root`, `root/left`, `root/tab_menu`, `root/tmux`, `tmux_ui`, `view_window`, `window_hub`), and settings/secrets/editor/import-export/sync (`dialogs`, `editor/mod`, `import_export`, `secrets_ui`, `settings_ui/*`, `sync_auto`, `sync_ui`, `words_guard`).

Independent read-only review found 9 confirmed implicit-state issues (2 High, 4 Medium, 3 Low), all fixed with regression tests on this branch:
- `import_export`: monotonic `preview_gen` prevents stale previews started before `vault_locked` from cancelling or wiping a newer preview.
- `mcp_bridge`: `finish_kill_persist` refreshes `kill_reload_gen` on `mcp-kill-save` completion so a concurrent pre-commit `reload_all` cannot revive the killed bridge.
- `remote_desktop_view`: `probe_then_prompt` transitions out of `Phase::Connecting` immediately for background tabs, and `disconnect_now`/`teardown` clear `pending_pw_prompt`.
- `tmux_ui`: track `continue_pane` commands in `inflight` so `%error` for a dead pane clears `paused_panes`/`continue_sent`/`retry_continue`.
- `settings_ui`: `reconcile_from_persisted` runs `env_settle_after_write` before overwriting `self.s` on failed writes (`WriteFinish::Reconcile`).
- `ssh_view`: tag `pending_kept_pw` with its auth method and commit `Some(pw)` only when `last_method` matches.
- `files/mod`: call `cx.notify()` on `Msg::Home(_, Err)` when `cwd` is non-empty.
- `files/compare`: carry forward deferred `keep_unchecked` delete rows across consecutive rescans.
- `window_hub`: set `TemporaryProfile` global only after `on_store_opened_with_temp` accepts the transition.

Verified locally on Linux with `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, and workspace unit/integration tests (`NEKOTERM_SSH_TESTS=skip NEKOTERM_TELNET_TESTS=skip`). Not covered locally: Windows cross-compile (`clang`/`lld-link` not installed on this host) and Docker/Xvfb E2E suites (covered by Forgejo CI).

## Follow-ups

- none yet
