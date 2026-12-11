# alacritty_terminal 0.26.0, patched for NekoTerm

This is the unmodified `alacritty_terminal` 0.26.0 release from crates.io (`src/`, `Cargo.toml`,
`README.md`, the licence; without `tests/`, `CHANGELOG.md` and the lock file) plus NekoTerm's
patches (`NEKOTERM.patch`, unified diffs against the release). The workspace `Cargo.toml` selects it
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
   - The other `Row` accessors cope with a compacted row too: `IndexMut<Column>` and the `IndexMut`
     range forms grow the row with default cells (so they, `IndexMut<Point> for Grid<T>` and
     `Grid::cursor_cell` need `T: Default`), and the
     read-only range forms stop at the stored cells instead of panicking. Growing is capped at
     65536 cells (`Row::MAX_GROWN_CELLS`); a larger index panics with a clear message.
   - Never relies on `Row::occ` or `Cell::is_empty()` for trimming, so BCE colored backgrounds,
     tabs, SGR flags, `WRAPLINE`, `LEADING_WIDE_CHAR_SPACER`, and `CellExtra` (hyperlinks,
     underline color, zerowidth) are preserved losslessly.

Marks inside a synchronized update (mode 2026) need nothing from this crate: they use `vte`'s own
public `Processor::stop_sync` and `sync_bytes_count` (see `feed` in
`crates/nekoterm/src/shell_state.rs`).

### `src/term/mod.rs`

Each marked "NekoTerm patch":

- `alt_screen_epoch()`: monotonic counter incremented on every `swap_alt()` so fast
  exit+re-entry of the alternate screen within a single batch is observable by graphics sync.
- `push_keyboard_mode()`: pops `self.keyboard_mode_stack.remove(0)` instead of upstream's
  `self.title_stack.remove(0)` when the stack reaches `KEYBOARD_MODE_STACK_MAX_DEPTH`, preventing a
  remote panic when >4096 keyboard mode pushes occur with an empty title stack.
- `report_keyboard_mode()`: computes the reported `KeyboardModes` bitmask from `self.mode`
  (`DISAMBIGUATE_ESC_CODES`, `REPORT_EVENT_TYPES`, `REPORT_ALTERNATE_KEYS`,
  `REPORT_ALL_KEYS_AS_ESC`, `REPORT_ASSOCIATED_TEXT`) instead of reading only
  `keyboard_mode_stack.last()`, so `CSI = ... u` updates are reflected by `CSI ? u`.
- `clipboard_store()`: rejects OSC 52 payloads whose raw base64 length exceeds
  `(1024 * 1024) * 4 / 3 + 4` before calling `Base64.decode(base64)`, preventing memory
  amplification on oversized OSC 52 sequences.

## Rebasing on a new alacritty_terminal

1. Replace this directory's `src/`, `Cargo.toml`, `README.md` and licence files with the new
   release's (without `tests/`, `target/`). Keep `NEKOTERM.md` and `NEKOTERM.patch`.
2. `patch -p1 < NEKOTERM.patch` from inside this directory (the diff uses `a/` and `b/` prefixes).
   If upstream's patched files changed too much for it to apply, redo the changes by hand, then
   regenerate the patch: unpack the release as `a/`, copy this directory as `b/` (without
   `NEKOTERM.md`), and run `diff -ruN a/src b/src > NEKOTERM.patch`.
3. Change the `=` pin in `crates/nekoterm/Cargo.toml` and run the workspace tests (the shell
   integration tests in `crates/nekoterm/src/shell_state.rs` and `crates/nekoterm/src/terminal.rs`
   exercise them).
4. If upstream gained equivalents for the patches, drop them from `NEKOTERM.patch` (or delete this
   directory and the `[patch.crates-io] alacritty_terminal` line in the workspace `Cargo.toml` once
   no patches remain).
