# Implicit-state audit 4 item 3: click listeners read the value at the click

- Session: Windows
- Branch: `fix/audit4-settings-checkboxes`
- State: in review
- Started: 2026-12-14
- Replaces: new
- Follows: none
- PR: <number, once opened>

Finding F1 and the review of it. `bool_box` and `flag_box` read the value inside the click handler, but
other click listeners captured the value at render and wrote `!captured`. `queue` applies a write to
`this.s` at once but the row redraws later, so two clicks before the next frame wrote the same value twice
(or, for lists copied at render, lost one change).

Fixed, each listener now reads the live value at the click:

- `settings_ui.rs`: sync auto-check, auto-sync, SSH resource bar, Prod Shield firewall, Prod Shield SFTP lock.
- `settings_ui/logging.rs`: time stamps, log what I type. `settings_ui/env_labels.rs`: built-in badge
  (`env_badge_now`). `settings_ui/profiles.rs`: on/off value of a profile (`pf_bool_now`; clicks not yet in
  the profile list are remembered in `bool_clicked` until the list changes).
- `editor/mod.rs`: `check` and the auth method list (`auth_list` now hands the live list to an `edit`
  closure; up, down and on/off act on it, with bounds checks). `editor/stream_ui.rs`: `st_check`.
  Both take a flip, not a value.
- `fleet_diff_panel.rs`: Use as baseline / Reset baseline is decided on the round at the click
  (`FleetDiff::toggle_baseline_override`, `window_hub::fleet_toggle_baseline_override`; the old
  `fleet_set_baseline_override` had no other caller and is gone).
- `ai_panel.rs`: the MCP tool button no longer tests a render-time `loading`; `confirm_mcp_tool_call`
  checks busy at the click.

Test: `settings_ui::checkbox_click_scan::every_settings_checkbox_reads_the_value_at_the_click` scans the
code (above the first test module) of `settings_ui.rs`, every `settings_ui/*.rs` page, `editor/mod.rs`,
`editor/stream_ui.rs`, `fleet_diff_panel.rs` and `ai_panel.rs` for a `cx.listener` that negates a plain
local name (`!x`) or branches on one (`if x {`) that the listener does not bind itself. Literals and
comments are blanked first; names are matched as whole words; the test fails if `settings_ui.rs` loses its
test-module marker. It failed on the unfixed code with nine names across those files. A second test checks
the scan on samples. The fleet toggle has an assertion in the `nekoterm-ui` fleet_diff test.

Review round 2: the profile `bool_clicked` map is cleared when the store refuses a write
(`forget_clicks`, test `a_refused_write_does_not_leave_a_stale_click_behind`), so the next click flips what
is stored. The scan treats a `let` or `for` name as bound only after its statement, so
`let on = !on;` is caught. `toolbar_editor.rs`: `toggle_send_enter` now flips the selected button's
"Press Enter" as it is at the click (`selected_send_enter`); the file is in the scan list.

Scan blind spots: a captured value passed as an argument or used in a way other than `!x` or `if x {`;
`!x.field`, `!x[i]`, `!(x)` and `!*x`; block comments and raw strings are not blanked; only the first
`|...|` of a listener is read as its parameters; a `let` name counts as bound up to the next `;` or `{`,
so `let v = if c { !on }` is excused.

Not covered: no gpui test of a real double click (gpui tests do not run on Windows). Other files with
click listeners are not scanned, and the scan sees only a negation or an `if` on a captured name, not every
way to use one (for example a captured value passed to a setter). The five original rows were not moved
onto `bool_box` / `flag_box` (disabled state, key rows, flush).

## Follow-ups

- Scan the remaining files that have click listeners, or make the scan crate-wide once the known
  false positives are cleared.
- Move the five hand-built rows onto the helpers once `bool_box` takes an enabled flag and a flush.
