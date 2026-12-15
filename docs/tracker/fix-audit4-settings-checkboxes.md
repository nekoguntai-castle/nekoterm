# Implicit-state audit 4 item 3: settings check boxes read the value at the click

- Session: Windows
- Branch: `fix/audit4-settings-checkboxes`
- State: in review
- Started: 2026-12-15
- Replaces: new
- Follows: none
- PR: <number, once opened>

Finding F1. `bool_box` and `flag_box` read the value from `this.s` inside the click handler, but five
hand-built check boxes captured the value at render and wrote `!captured`: the sync auto-check, auto-sync,
the SSH resource bar, the Prod Shield firewall and the Prod Shield SFTP lock. `queue` applies the write to
`this.s` at once but redraws later, so two clicks before the next frame wrote the same value twice.

What changed: in `settings_ui.rs` each of the five listeners now reads the current value from `this.s` at
the click (the same read function the render uses). The Prod Shield rows and the SSH bar keep their
`flush`. No behaviour change otherwise.

Test: `settings_ui::checkbox_click_scan::every_settings_checkbox_reads_the_value_at_the_click` scans the
source of `settings_ui.rs` (above its test module) for a `cx.listener(` that negates a plain local name it
does not bind itself, and fails with the names. It failed on the unfixed code with the five names above.
A second test checks the scan on small samples.

Not covered: there is no gpui test of a double click (gpui tests do not run on Windows); the five rows
were not moved onto `bool_box` / `flag_box` because they carry a disabled state, a key row wrapper or a
flush the helpers do not. The scan covers `settings_ui.rs` only, not the `settings_ui/` submodules.

## Follow-ups

- Move the five rows onto the helpers once `bool_box` can take an enabled flag and a flush.
