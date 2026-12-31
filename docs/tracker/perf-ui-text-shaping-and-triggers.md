# UI text shaping caches and trigger highlight fast paths

- Session: Linux
- Branch: `perf/ui-text-shaping-and-triggers`
- State: in review
- Started: 2026-12-31
- Replaces: new
- Follows: `perf-ui-hot-path-quick-wins`
- PR: (pending)

Eliminates redundant per-frame text shaping and per-row trigger scanning across the UI:
1. `TextField` (`nekoterm-ui/src/ui/text_field.rs`): removed dead `ls_cache` allocation; added bounded versioned/style/scale-keyed `ShapeCache` (`Rc<ShapedLine>`) cleared immediately on content/mask/reveal/IME changes (preventing revealed secrets from lingering); culled off-screen line shaping in multiline buffers while keeping visible, hit-edge, caret, last, marked, and selection-start lines shaped.
2. `ellipsis_line` & `tabs` (`nekoterm-ui/src/ui/ellipsis.rs`, `nekoterm-ui/src/ui/tabs.rs`): added a bounded 256-entry `App`-scoped GPUI `Global` LRU cache (`EllipsisShapeCache`) keyed by `(text, width, size, font, color, scale_factor)`; replaced `Vec<f32>` + `format!` in `tab_min_width` with stack math (`decimal_digits`); computed `tab_tooltip` once per tab per render.
3. `TerminalView` & `TriggerMatcher` (`nekoterm/src/view.rs`, `nekoterm-store/src/triggers.rs`): added bounded `DurationPillCache` on `Frame` for OSC 133 gutter duration badges; added `RegexSet` pre-filters (`highlight_set` / `alert_set`) to `TriggerMatcher` with `(?i)` mixed-flag support and graceful size-limit fallback; added blank-row static-spaces fast path, ASCII 1:1 zero-`ranges` fast path, and binary-search fallback in `apply_row_highlights`.

Independent read-only review found 4 confirmed + 1 plausible issues, all fixed with regression tests:
- Gated `#[cfg(test)]` cache-hit instrumentation on `#[cfg(all(test, not(windows)))]` (or cross-platform tests) so Windows ARM64/x64 `--all-targets -- -D warnings` has zero `dead_code` warnings.
- Added missing `cx.notify()` in `TextField::unmark_text` when clearing `self.layout`.
- Scoped `ellipsis::EllipsisShapeCache` to a GPUI `Global` on `App` instead of a process-wide `thread_local!` so `TextSystem`-scoped `FontId`s never leak across `App` lifecycles.
- Changed mixed case-insensitive `RegexSet` wrapping from `(?i:{p})` to `(?i){p}` so extended-mode `#` comment patterns keep `RegexSet` active.
- Ensured multiline `TextField::prepaint` also shapes the selection-start line when a selection exists so `bounds_for_range` succeeds even when scrolled past line 0.

Verified locally on Linux with `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, and `NEKOTERM_SSH_TESTS=skip NEKOTERM_TELNET_TESTS=skip cargo test --profile ci-unit --workspace`. Not covered locally: Windows cross-compile (`cross-windows` CI) and Docker/Xvfb E2E suites (Forgejo CI).

## Follow-ups

- None yet.
