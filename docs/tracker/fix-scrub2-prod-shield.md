# Prod Shield: close the cheap gaps found by bug scrub 2 (safety net, not full coverage)

- Session: Windows
- Branch: `fix/scrub2-prod-shield`
- State: in review
- Started: 2026-12-18
- Replaces: new
- Follows: none
- PR: (number, once opened)

Owner decision D7: Prod Shield is a safety net. Fix the cheap gaps, ask when a line is too long to read,
say plainly what it cannot see. Findings A1g-1 to A1g-14 and A1e-4 of bug scrub 2.

What changed:

- A1g-1: a key is a submit key when the bytes it sends end a line (CR, LF, Ctrl+O, the Kitty protocol's
  Enter), decided from `key_to_bytes_with_mode`, not from a list of key names. Ctrl+Enter, Alt+Enter,
  Ctrl+O, Ctrl+Shift+M and Ctrl+Shift+J are checked now, also for broadcast receivers.
- A1g-2: a Production pane on the alternate screen (tmux, screen, an editor) shows "PROD limited" with the tip
  "Full-screen program: commands are not checked." (`prod_shield::firewall_limit`, `Limit`).
- A1g-3: with a prompt mark the command is read from the mark whatever the number of rows (byte limit still
  applies). A line cut by the 8-row limit of an unmarked read or by the byte limit is flagged (`InputRead::cut`) and the
  firewall asks (rule `line_too_long`).
- A1g-4: each terminal keeps what the user typed on the current line (`prod_shield::TypedLine`, written in
  `Terminal::type_input`). At Enter the typed line is checked as well as the screen. When keys the record cannot
  follow (history, Tab, cursor keys) were typed and nothing has been shown since, within one second, the firewall
  asks (rule `echo_pending`). Rule chosen: exact record -> check it; inexact and not yet shown -> ask; otherwise trust
  the screen.
- A1g-5: `eval`, a pipe into a bare shell (`| sh`, `| sudo bash`), here-strings (`sh <<< "..."`), `sudo -s/-i "cmd"`,
  `find ... -delete` and `-exec rm` from the root, home, a system folder or the current folder with no filter.
- A1g-6, A1g-11: `TRUNCATE` without TABLE, `DROP USER/ROLE/VIEW/INDEX`, `UPDATE ... SET` without `WHERE`. SQL words are
  read only on a line that is SQL (starts with a SQL verb, or runs a SQL client), so `git commit -m "delete from cache"`
  no longer asks.
- A1g-7: blocked patterns are words: capitals folded in every alphabet, quotes dropped, any white space one separator,
  options (and the word after one) allowed between the words; the second pass over a line whose prompt was stripped
  also runs the patterns.
- A1g-9: `Remove-Item -Recurse -Force` and `del/rd /s` on a drive path, share, root or home; `Stop-Computer`,
  `Restart-Computer`, `Format-Volume`, `Clear-Disk`, `format D:`.
- A1g-10: a paste with a line break is checked together with what is typed on the line of each Production target.
- A1g-12, A1e-4: the pattern list opens with every stored pattern, so Save names the limit an entry breaks instead of
  deleting it unseen.
- A1g-13: a confirmed quick command skips the firewall only when the question just answered was the firewall's own.
- docs/usage.md: "What Prod Shield checks and what it cannot see".

Not changed: A1g-14 (start-up input of a Production bookmark is still not checked; documented in usage.md). It needs a
question at connect time in the connect flow, which is a separate piece of UI.

Tests: table and near-miss tests in `prod_shield.rs` (every item above), `shell_state.rs` (long marked line, cut flag),
`settings_ui/lists.rs` (Save with unseen entries). Not covered by an automated test: the A1g-13 call site and the
wiring of A1g-2/A1g-4/A1g-10 into the view and root (gpui tests do not run on Windows); the delayed-echo timing needs a
real slow link.

## Follow-ups

- A1g-14: ask once at connect time for start-up input that hits the firewall on a Production bookmark.
- `ssh other-host 'rm -rf /'` is not looked into (the command runs on a host the pane does not mark as Production).
- Multi-line SQL typed over several lines is judged line by line for `DELETE FROM` and `UPDATE ... SET` (a `WHERE` on
  the next line does not clear the first line), as `DELETE FROM` already was.
- The "PROD limited" badge can flicker in a pager or editor started from a shell (it shows while the full-screen
  program runs and goes when it ends). Left as it is: D7 asks for the badge on the alternate screen.
- Review round 1 changes: SQL clients are found anywhere in a line (`docker exec db psql`, `ssh h 'mysql ...'`);
  patterns that are the prompt's own text do not count in the whole-text pass; the questions for `line_too_long` and
  `echo_pending` say why they ask (`block_wording`); the typed-line record counts keys it cannot follow against output
  batches, is dropped while the terminal does not echo, is cleared by Ctrl+D and by `View::send` writes; `CSI 13 ; 2 ~`
  is not Enter; the cut flag of the backslash join is set only for wrapped rows of the cursor line; `TRUNCATE x -- note`
  asks.
- Review round 2: key credit settles before a new key is counted (a late Tab no longer inherits old credit); input is
  dropped from the record when the prompt text asks for a password too (`input_hidden_now`), judged before the write
  and recorded only when the session accepted it; in the whole-text pass only the custom patterns that are the prompt's
  own text are left out; a SQL client counts only as the command, after `exec` / `--`, or in an `ssh` command text.
- Follow-up (left as is): the keys of a multi-key sequence written by a path other than `type_input` / `View::send` are
  not in the typed-line record.
