# alacritty_terminal 0.26.0, patched for NekoTerm

This is the unmodified `alacritty_terminal` 0.26.0 release from crates.io (`src/`, `Cargo.toml`,
`README.md`, the licence; without `tests/`, `CHANGELOG.md` and the lock file) plus one small patch
(`NEKOTERM.patch`, a unified diff against the release, one file, about 30 added lines). The
workspace `Cargo.toml` selects it with `[patch.crates-io]`, and `crates/nekoterm/Cargo.toml` pins
the dependency with `=0.26.0` so a bare `cargo update` cannot move it away from what is patched
here.

## What the patch adds

All in `src/grid/mod.rs`, each marked "NekoTerm patch": two counters on `Grid` and their accessors.

- `scrolled_lines()`: lines that moved from the scrolling region into history since the grid was
  created. It keeps counting when the history limit drops the oldest lines. `scrolled_lines() + line`
  is a number for a row that does not change while the row scrolls, which command marks (shell
  integration) need: the emulator offers no other way to know how far the content moved once the
  history is full.
- `epoch()`: bumped when the grid is reset (RIS), so the numbers taken before it are void.

Marks inside a synchronized update (mode 2026) need nothing from this crate: they use `vte`'s own
public `Processor::stop_sync` and `sync_bytes_count` (see `feed` in
`crates/nekoterm/src/shell_state.rs`).

## Rebasing on a new alacritty_terminal

1. Replace this directory's `src/`, `Cargo.toml`, `README.md` and licence files with the new
   release's (without `tests/`, `target/`). Keep `NEKOTERM.md` and `NEKOTERM.patch`.
2. `patch -p1 < NEKOTERM.patch` from inside this directory (the diff uses `a/` and `b/` prefixes).
   If upstream's `grid/mod.rs` changed too much for it to apply, redo the change by hand, then
   regenerate the patch: unpack the release as `a/`, copy this directory as `b/` (without
   `NEKOTERM.md`), and run `diff -ruN a/src b/src > NEKOTERM.patch`.
3. Change the `=` pin in `crates/nekoterm/Cargo.toml` and run the workspace tests (the shell
   integration tests in `crates/nekoterm/src/shell_state.rs` are the ones that exercise it).
4. If upstream gained an equivalent of the two counters, delete this directory, the
   `[patch.crates-io] alacritty_terminal` line in the workspace `Cargo.toml`, and use the upstream
   API in `shell_state.rs`.
