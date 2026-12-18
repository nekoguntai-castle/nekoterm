# UI guard tests: ways in, menu length, one name per thing, dots on dialog labels

- Session: Windows
- Branch: `test/scrub2-ui-guards`
- State: in review
- Started: 2026-12-18
- Replaces: new
- Follows: none
- PR: (not opened yet)

Scrub 2 decision D3: UI rules are checked by normal unit tests, with one allow-list file where every
entry has a reason. The ways-in dump (`root/ui_map.rs`, from scrub 2 track B1) now feeds five pure
guards in `root/ui_map/guards.rs`: `no-way-in` (R2), `long-menu` (at most 12 rows), `label-two-actions`
and `action-two-names` (R1), `dialog-dots` (R1). `crates/nekoterm/src/ui_guards_allow.txt` lists
today's breaks (`rule | item | reason`); a line that no longer matches a break fails the test, so
fixing a finding means deleting its lines. The two CSV dumps stay as ignored tests. `docs/testing.md`
has a section on what the guards check and how to add an allow-list line.

Tests: unit tests of each guard on a fake menu (fails on the broken case, passes on the fixed one),
parse tests of the allow-list, and `the_ui_guards_pass_with_the_allow_list` on the real rows.

Not covered: the Settings page height budget (needs a layout probe, gpui test support, Linux only);
typed fields in Settings (the Settings dump has its own guard); controls drawn inline that the dump
records by hand (`built=code` rows can go stale); menus not built by a pure builder.

## Follow-ups

- Stream 8 (`feat/scrub2-ways-in`) deletes allow-list lines as it fixes B1-1 to B1-10.
- A layout probe in `settings_ui/layout_sweep.rs` for the page height budget (B1-16).
