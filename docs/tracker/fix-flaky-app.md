# App unit tests: the slowest test made fast, two timing-dependent tests made deterministic

- Session: Windows
- Branch: `fix/flaky-app`
- State: in review
- Started: 2026-12-09
- Replaces: new
- Follows: none

- `left_panel::side_by_side_kept_tests`: the two exhaustive walks (108 s and 43 s on CI, the first
  killed at the 120 s limit on 4 PRs) walked every action sequence; they now walk breadth first and
  expand each state once (steps and checks depend on the state alone, so every reachable state is
  still checked). Whole module (21 tests), `ci-unit` profile on the Windows ARM64 test machine:
  128.6 s before, 1.6 s after.
- `view::find_ui::...find_mark_stale_cancels_scan_and_step_defers_while_scanning`: assumed one 5 ms
  find slice ends the scan; it runs slices until the scan ends. 3 failures in 1200 loaded runs
  before, 0 in 1200 after.
- `inband_ui::gpui_tests` (escape / active transfer cancel): the abort bytes are queued to the writer
  after the UI sees the transfer end; the tests wait for the abort (five CAN bytes in a row).
- Already fixed on main before this branch: `files::focus_tests::shutdown_and_clear...` (303defd9),
  `view::ux_tests` hover link (4adb324c, 14ae108a), the tmux open-session test (8489ca74). The
  five window_hub failures of 12-07 were a re-entrancy bug in that PR, not a flake.

Independent review: no blocking findings. Not run here: the gpui tests are Linux-only (CI).

## Follow-ups

- Optional: `whole()` in the left_panel walks panics without the path that led there.
