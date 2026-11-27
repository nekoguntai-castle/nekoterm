# alacritty_terminal 0.26.0, patched for NekoTerm

Copied from the crates.io release (src, Cargo.toml, licence); wired in through `[patch.crates-io]`.

The patch (about 20 lines, all in `src/grid/mod.rs`, each marked "NekoTerm patch") adds two
counters to `Grid` and their accessors:

- `scrolled_lines()`: lines that moved from the scrolling region into history since the grid was
  created. It keeps counting when the history limit drops the oldest lines. `scrolled_lines() + line`
  is a number for a row that does not change while the row scrolls, which command marks (shell
  integration) need: the emulator offers no other way to know how far the content moved once the
  history is full.
- `epoch()`: bumped when the grid is reset (RIS), so the numbers taken before it are void.

Drop this copy if upstream gains an equivalent.
