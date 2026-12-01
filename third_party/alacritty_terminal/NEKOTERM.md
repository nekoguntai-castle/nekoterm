# alacritty_terminal 0.26.0, patched for NekoTerm

This is the unmodified `alacritty_terminal` 0.26.0 release from crates.io (`src/`, `Cargo.toml`,
`README.md`, the licence; without `tests/`, `CHANGELOG.md` and the lock file) plus NekoTerm's
patches (`NEKOTERM.patch`, unified diffs against the release). The workspace `Cargo.toml` selects it
with `[patch.crates-io]`, and `crates/nekoterm/Cargo.toml` pins the dependency with `=0.26.0` so a
bare `cargo update` cannot move it away from what is patched here.

## What the patch adds

### `src/grid/mod.rs`

Each marked "NekoTerm patch": two counters on `Grid` and their accessors.

- `scrolled_lines()`: lines that moved from the scrolling region into history since the grid was
  created. It keeps counting when the history limit drops the oldest lines. `scrolled_lines() + line`
  is a number for a row that does not change while the row scrolls, which command marks (shell
  integration) need: the emulator offers no other way to know how far the content moved once the
  history is full.
- `epoch()`: bumped when the whole grid is reset (RIS), so numbers taken before it are void.

Marks inside a synchronized update (mode 2026) need nothing from this crate: they use `vte`'s own
public `Processor::stop_sync` and `sync_bytes_count` (see `feed` in
`crates/nekoterm/src/shell_state.rs`).

### `src/term/mod.rs`

Each marked "NekoTerm patch":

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
