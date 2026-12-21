# Scrub 3 guards: step budgets for the ten common tasks, Settings and Menu pointers, the word "profile"

- Session: Windows
- Branch: `test/scrub3-guards`
- State: in review
- Started: 2026-12-20
- Replaces: new
- Follows: `fix/scrub3-words` (builds on its `words_guard.rs`)
- PR: (set when opened)

Scrub 3 stream 10. Tests only (plus one word and one `pub(crate)`): nothing changes on a screen.

- **Step budgets** (`crates/nekoterm/src/step_budgets.rs`): the ten most common tasks of the UI workflow review
  (T1, T2, T4, T5, T6, T7, T11, T15, T17, T22) each have a walk of steps (click, key, typed text, answer = 1) built
  from the pure seams (default key map, `bookmark_menu_items`, quick connect's Enter decision, the host-key keys,
  the Files key, the reconnect group, the kept password, `ThemePick`, the Prod Shield check, the SSH config import
  candidates). A seam that says "one more step is needed" adds a step; a step only a screen can show is *declared*
  (counted, not proved). The test fails when the count passes the budget, or when it falls two below it (lower the
  budget). Budgets: T1 6, T2 2, T4 3 (quick connect by title) and 4 (bookmark search), T5 6, T6 1, T7 1 (key login, two
  panes, kept password) and 3 (password not kept), T11 1, T15 5, T17 1, T22 4. T15 is 5, not the review's 3: the label
  dialog is a list and a Save button. T22 stays 4 (B5-1 is not fixed). `SKIPPED` lists every declared step, per task
  (typed fields, dialog buttons) and what needs a window (double-click on a bookmark row, connection sharing, the
  question's default button, T11's keyboard landing in the panel on the first press); a test checks both ways, and
  that each walk has exactly the listed number of proved and declared steps. T5 takes the typed text and the list state
  as parameters: a bare name while the bookmark list loads costs one more Enter (7), a typed user@host never waits.
  T6 and T22 are proved only as far as the key map and `ThemePick`; the rest is declared.
- **Settings and Menu pointers** (`words_guard.rs`): string literals continued with a trailing backslash are joined, so
  a path split over two lines is seen; "Menu > A > B" must name rows of the app menu (top rows, then the rows of the
  list they open); both scans have tests on bad text, and fail if they find no pointer at all.
- **"profile"**: `PROFILE_USES` lists, per file and line text, the exact number of lines of readable text that may say "profile" and
  why (look preset, AWS profile, PowerShell `$PROFILE`, report folder, single-instance message). A line no entry takes
  fails; a count that is too high or too low fails (with the instruction to lower it). Ids and keys (lower case, no space) are not text. The
  phrase "throwaway profile" is now on the deny list, and `update/status.rs` says "data folder".
- `settings_ui::theme_pick` is `pub(crate)` so the budget test can reach `ThemePick`.

Not covered: how any of it looks; the declared steps; the Linux-only gpui tests.

## Follow-ups

- When B5-1 (a click on a theme saves it) lands, lower T22 to 2; B1-8 / B5-2 / B3-3 rows (sync, first save, Prod Shield
  install) have no budget yet (not in the ten).
