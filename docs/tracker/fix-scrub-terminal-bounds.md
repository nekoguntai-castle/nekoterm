# Bug scrub 1, terminal bounds: D-1, D-2, D-5, D-6

- Session: Windows
- Branch: `fix/scrub-terminal-bounds`
- State: in review
- Started: 2026-12-10
- Replaces: new
- Follows: none
- PR: not opened yet

Fixes from the bug scrub, each with its regression test written first:

- D-1 (High): an OSC that never ends is cut at 2 MiB (`MAX_PASSTHROUGH_OSC_BYTES`); the emulator is
  sent CAN, the rest is dropped up to BEL / ST, and text after it prints. Before, the emulator
  buffered every byte (256 MiB in gave 256 MiB in one OSC).
- D-2 (owner decision): OSC 52 writes stay on by default, but only the pane with focus in the
  window with focus may set the clipboard (`osc52::write_allowed`, decided by the root like a
  notification); each accepted write shows the toast "Clipboard set by the remote" (the toast
  queue merges a burst). Refused writes are logged only in debug builds, without the text.
- D-5: a ZMODEM file whose ZEOF comes before the announced size is a failed (short) file, no
  longer `Done`.
- D-6: when the OSC 52 token bucket is empty the newest write replaces the older pending one
  (as the module doc said), instead of being dropped.

- Review follow-ups: the scanner also ends a skipped OSC at CAN and SUB; the "set" toast is limited to one per pane per 5 s and a refused background write shows one "blocked" toast per pane per 2 minutes (`osc52::PaneGate`, tested).

Not covered: the root's `pane_clipboard_write` (focus rule and toast) has no automated test on
Windows (the root toast tests are `not(windows)`); the decision itself is tested.

## Follow-ups

- <none yet>
