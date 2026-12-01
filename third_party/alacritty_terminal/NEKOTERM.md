# alacritty_terminal 0.26.0, patched for NekoTerm

This is the unmodified `alacritty_terminal` 0.26.0 release from crates.io (`src/`, `Cargo.toml`,
`README.md`, the licence; without `tests/`, `CHANGELOG.md` and the lock file) plus NekoTerm's
patch (`NEKOTERM.patch`, a unified diff against the release). The workspace `Cargo.toml` selects it
with `[patch.crates-io]`, and `crates/nekoterm/Cargo.toml` pins the dependency with `=0.26.0` so a
bare `cargo update` cannot move it away from what is patched here.

## What the patch adds

Each addition is marked "NekoTerm patch":

1. **Grid scroll/reset counters (`src/grid/mod.rs`)**:
   - `scrolled_lines()`: lines that moved from the scrolling region into history since the grid was
     created. It keeps counting when the history limit drops the oldest lines. `scrolled_lines() + line`
     is a number for a row that does not change while the row scrolls, which command marks (shell
     integration) need: the emulator offers no other way to know how far the content moved once the
     history is full.
   - `epoch()`: bumped when the grid is reset (RIS), so the numbers taken before it are void.

2. **Opt-in lossless scrollback row compaction (`src/grid/mod.rs`, `src/grid/row.rs`, `src/grid/storage.rs`, `src/grid/resize.rs`, `src/term/cell.rs`, `src/term/mod.rs`)**:
   - `Term::compact_scrollback(&mut self) -> usize` and `Grid::compact_scrollback(&mut self) -> usize`:
     compacts trailing default cells (`*cell == *T::default_cell()`) from scrollback history rows
     (`Line < 0`) across both primary and inactive (alt-screen) grids via `Row::compact`, and trims
     excess unused resize-cache rows beyond `len + 64` (plus oversized outer `Vec` capacity) via
     `Storage::trim_unused_cache`. `Row<T>` retains its 4-`usize` (32-byte) layout required by
     `Storage::swap`.
   - `GridCell::default_cell() -> &'static Self` and `Cell::DEFAULT`: transparent out-of-bounds
     read fallback in `Index<Column> for Row<T>`, with `PartialEq for Row<T>` treating trailing
     default cells as equal, and guards in `LineLength::line_length`, `Row::reset`,
     `Row::reset_to_len` (used in `Grid::scroll_up` and `Grid::scroll_down`), `Grid::grow_lines`,
     `Grid::grow_columns`, and `Term::write_at_cursor`.
   - Never relies on `Row::occ` or `Cell::is_empty()` for trimming, so BCE colored backgrounds,
     tabs, SGR flags, `WRAPLINE`, `LEADING_WIDE_CHAR_SPACER`, and `CellExtra` (hyperlinks,
     underline color, zerowidth) are preserved losslessly.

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
