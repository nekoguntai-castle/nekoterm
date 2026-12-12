# Formal verification phase 3, target 7: update restart and session restore ordering

- Session: Windows
- Branch: `verify/quit-restore`
- State: in review
- Started: 2026-12-11
- Replaces: new
- Follows: `verify-inband-model.md`

A typed quit sequence (`quit.rs`: snapshot before teardown, enforced by a proof value; steps only
forward; a second request runs nothing) and a model-based test (`quit/tests/model.rs`). No TLA+;
see `specs/README.md`, "Quit and restore order".

## Findings

- Confirmed, fixed: the update restart file kept at most 30 tabs in all windows together and
  dropped the rest without a word (the read side only counted records it found in the file).
  `Snapshot::build` now writes the count; the next start says so.
- Confirmed, fixed: the session file lost tabs over 30 per window (cut in `Root::session_window`
  before the builder saw them) and tabs of windows past 8 (cut in `build_windows`) without a word.
  `build_windows` now counts both, writes the counts, and the read adds them to `LeftOut`.
- Plausible, fixed (unit test only, no gpui): `collect_restart_records` does not skip a window with `closing_window`
  set (`session_window` does). A window closed in the same turn as an install quit, before the
  hub prunes it, would put its tabs in the restart file, with its tmux panes as plain shells. Not
  driven end to end without a gpui window; `update::restore::records_of_window` now returns
  no records for a closing window, with its own unit test.
- Not a bug: audit 3 T1 order is now enforced by `quit::start` (see `quit.rs`).

## Follow-ups

- The model sim repeats the `AppQuit` window glue field by field (`collect_restart_records`,
  gateway teardown); a gpui test of `quit_now_all` would need a throwaway data directory (it
  writes the real one).

## Not covered

- The model's `Sim` effects are separate from `AppQuit`, so a reorder inside
  `AppQuit::snapshot` / `AppQuit::teardown` is guarded only by the types (a teardown needs the
  `SnapshotTaken` proof), not by the model.
- Counts read from the two restore files are untrusted: all arithmetic on them saturates (tests
  `a_huge_dropped_count_saturates`, `huge_dropped_counts_saturate`).
