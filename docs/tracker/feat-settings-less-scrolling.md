# Settings with less scrolling: folds, Advanced rows, one scope tag per section

- Session: Windows
- Branch: `feat/settings-less-scrolling`
- State: in review
- Started: 2026-12-17
- Replaces: new
- Follows: none
- PR: (not opened yet)

Critique items 1 and 12 (v0.2.1 new-user critique).

What changed:

- Keybindings: the rows sit in folds by the existing shortcut areas (Tabs, Panes, Terminal,
  Connections, sidebar, passwords and data, Application, then Quick commands), closed except the
  first, each with a count. Text in the filter opens every area with a match. Close tab shows
  Ctrl+Shift+W with "via Close pane" under it instead of "unbound" (Ctrl+Shift+W is Close pane,
  which closes a one-pane tab; the pane menu shows the same key under "Close tab"). Chosen over
  rewriting the row to "Ctrl+Shift+W (via Close pane)" on one line because the key column is
  narrow and the chord stays easy to scan; the filter finds it by that key.
- Terminal, Connections, Security and Updates and sync: topic sections and an "Advanced" fold
  (closed each time the page is opened, remembers nothing). Terminal: Mouse and clipboard, Alerts;
  Advanced holds in-band transfers, inline images, triggers, OSC 52, SSH resource bar, tmux.
  Connections: reconnect, history, host discovery, environment labels, then Production safety
  (Prod Shield moved here from Terminal; the registry page of its four rows follows); Advanced
  holds SSH timeout/keepalive/sharing, history caps, AWS profile/region, Prod Shield rules and
  broadcast guard. Security: saved passwords, keys, known hosts; trusted X11/agent hosts and RDP
  pins under Advanced. Updates and sync: update channel and reopen-tabs under Advanced. No setting
  dropped; a search hit on a row in a fold opens the fold.
- Scope tag: `settings_ui/page_plan.rs` lists the sections and their rows. The header says the
  scope most rows have, a row says its own only when it differs. The stray tag under the theme
  list is gone. "Show inline terminal images" has a left label.
- "New tabs only" (default shell and its arguments) and "New connections only" (SSH timeout,
  keepalive, sharing) under those rows.

Tests: `page_plan` (fold plan, first open, filter opens all, Close tab key, Advanced membership,
the plan covers every registry row of the planned pages exactly once, scope-tag dedup, applies
notes), `sync_tag` (section scope, tie, row tag), store test for the Prod Shield page. Each was
run failing before the code and passing after (Windows, `cargo test --release`).

Not covered: nothing was seen on screen, and gpui tests do not run on Windows. The click
coordinates in `scripts/e2e-paths.sh` (keybinding rows now open through the filter at about
(400, 203), then the first row at (756, 288)) and the pinning test
`e2e_paths_click_coordinates_hit_targets_at_1000x640` (opens the Application fold before the
Settings row) are estimates and need a Linux run. The `overflow_report` test was not changed
beyond reading; it is hand-run. Appearance (theme export/import fields), Logging, Quick commands
and Profiles keep their layout.

## Follow-ups

- Mouse preset duplicates two rows below it (S7), jargon labels (S9), Sync in its own page (S11).
- Typed fields to pickers (later stream).
