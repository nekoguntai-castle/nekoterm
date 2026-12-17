# Settings without typed command-line fields: pickers, list windows and edit windows

- Session: Windows
- Branch: `feat/settings-no-typed-fields`
- State: in review
- Started: 2026-12-17
- Replaces: new
- Follows: none
- PR: (placeholder)

Critique #3 (S2-S6, S13): no typed command-line style field in Settings. Freeform text goes in its own
window. Stored keys and formats are unchanged (`default_shell`, `default_shell_args`, `ui.prod_shield_custom_rules`,
`session_log.directory`, `session_log.pattern`, `ui.discovery_aws_profile`, `ui.discovery_aws_region`, `ui.env_label`,
`ui.triggers`, `ui.mcp_servers`).

## Every field found and what was done

| Where | Field | Kind | Done |
|---|---|---|---|
| Settings, Shell | Shell (program) | path / program | Drop-down of the detected shells (found off the UI thread, "System default" first) plus Browse...; an unknown stored program shows as "Other: path"; `shell_problem` warning kept. Choosing a detected shell also stores its arguments (WSL needs them). |
| Settings, Shell | Shell arguments | argument list | One-line summary + Edit...: list window, one argument per row, add / remove / up / down, "Passed as:" line made with `join_shell_args`. Stored `Vec<String>` as before. |
| Settings, Connections, Advanced | Extra blocked command patterns | comma list | Summary + Edit...: list window. A pattern may now contain a comma. Same limits (64 x 200 chars). |
| MCP servers dialog | Arguments | argument list | Summary + Edit... (same list window, with the server's own limits: 64 arguments of at most 1024 bytes, counted in bytes). |
| MCP servers dialog | Executable | program | Summary + Browse... + Edit...: Browse picks a program, Edit... opens a one-line text window for a bare name such as `npx` (checked as the server list checks it). |
| Settings, Logging | Folder | path | Summary + Browse... (+ Use default); permission check still runs for the chosen folder. |
| Settings, Logging | File name | template | Summary with an example name + Edit...: text window with Date / Time / Host / Title / Type / _ / - buttons, live validation message, example name. |
| Settings, Connections, Advanced | AWS CLI profile | name | Drop-down: "AWS default", profiles read from the AWS config and credentials files (off the UI thread), a stored value that is not found stays listed. Labels and hints reworded without command-line flags ("AWS profile", "AWS region"). |
| Settings, Connections, Advanced | AWS CLI region | name | Drop-down of regions ("AWS default" first, the current regions); a stored other value stays listed. Both AWS drop-downs end with "Other...", which opens a one-line text window checked by the same rule as the listing and connect. |
| Settings, Connections, Environment labels | colour (`#rrggbb`) | colour | Row of nine colour squares (a colour made earlier shows as a tenth, chosen). Name and badge text stay (short names). |
| Triggers dialog | highlight fg / bg (`#rrggbb`) | colour | "None" + the same colour squares. The pattern stays a field: it is already in its own window (the Triggers dialog). |
| Settings, Terminal / Appearance | font family | name | Kept (one name, combo with the installed fonts). |
| Settings, Appearance / Sync | theme import path, export path, sync file | path | Kept: each already has Browse... |
| Settings, Background | picture path, tint hex | path, colour | Kept: Browse... and a colour picker exist. |
| Settings, Connections / AI | AI endpoint, model | URL, name | Kept: one URL / one name. API key stays a masked field. |
| Settings, Profiles / Quick commands | names, descriptions, folder | names | Kept. |
| Settings, Quick commands | command text | freeform text (templates) | One-line summary (first line, line count) + Edit...: a window with an 8-row field, the store's own validation shown at once (Save disabled), and a line with the size, the variables and the line break warning. `scripts/e2e-quick-commands.sh` was rewritten to open it with the Edit... button (Tab, Return), type the lines and save with Ctrl+Enter; not run (Linux only). |
| Settings, Appearance, theme editor | colour slots (`#rrggbb`, about 20) | colour | NOT changed (a window of its own; picker reuse is a follow-up). |

## What changed in code

- `list_edit.rs` (list window and the pure rules), `text_edit.rs` (text window), `path_pick.rs` (Browse), `swatches.rs`
  (colour squares), `settings_ui/lists.rs`, `settings_ui/pickers.rs` (shell and AWS choices), `settings_ui/logging.rs`.
- Removed: the typed shell-arguments, blocked-patterns, log folder, log file name and AWS text boxes, `parse_custom_rules_input`,
  `format_custom_rules_input`, `aws_option_problem`, `shell_placeholder`. `split_shell_args_for` is test-only now (it proves
  that the text `join_shell_args_for` makes reads back as the same list, Windows quoting included).
- Search "reset to default" and the "jump to row" paths follow the new controls (drop-downs refresh from the settings).

## Tests

Unit (ran on Windows): list rules (blank rows dropped, spaces kept for arguments, comma allowed in a pattern, limits, control
characters), summary lines, moving rows, list <-> command-line text round trips on both systems, a Windows path as one
argument; shell drop-down choices and what a choice stores; AWS profile file parsing, stored-value-kept options; log
file name parts, validation text agrees with the store's own, example names; colour square choices.
Added in the review round: stored empty entries kept, byte-counted limits and the MCP rules against `McpServerConfig::validate`, the MCP program check against the same, "Other..." and "Looking..." options, the current AWS regions (no duplicates), Browse clearing the shell arguments, quick command text rules and summary.
gpui tests (`cfg(not(windows))`, `layout_sweep`, `dialog_tests`) were read for the removed fields and rows: none used them.
The `layout_sweep` row counts are unchanged (Shell 3, Logging 7). The new windows themselves and the look of the rows are
not covered by a test; they need a screen.

## Not covered

- e2e scripts were not run (Linux CI only). `scripts/e2e-paths.sh` clicks Settings pages by position only; no script fills
  the removed fields (searched `scripts/`).
- The Shell and Logging rows were made "stacked" rows (control under the label) so the drop-down and buttons fit the
  640 px window; the `layout_sweep` overflow check for them runs on Linux only.
- An empty argument (`""`) stored earlier is kept when the list is saved from the window (as many empty entries as were stored); a blank row added in the window is dropped.
- `scripts/e2e-quick-commands.sh` (new flow: Edit... button, window, Ctrl+Enter) was changed but not run; whether focus returns to the Edit... button after the window closes (the script then presses Tab to reach the Enter checkbox) is unconfirmed.

## Follow-ups

- Theme editor colour slots: colour picker instead of hex text.
- AI panel "MCP tool JSON args" field (not in Settings).
