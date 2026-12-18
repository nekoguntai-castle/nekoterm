# UI guard tests: ways in, menu length, one name per thing, dots on dialog labels

- Session: Windows
- Branch: `test/scrub2-ui-guards`
- State: in review
- Started: 2026-12-18
- Replaces: new
- Follows: none
- PR: (not opened yet)

Scrub 2 decision D3: UI rules are checked by normal unit tests, with one allow-list file where every
entry has a reason. The ways-in dump (`root/ui_map.rs`, from scrub 2 track B1) feeds one gate test,
`the_ui_guards_pass_with_the_allow_list`, which runs five pure guards in `root/ui_map/guards.rs`:
`no-way-in` (R2), `long-menu` (at most 12 rows), `label-two-actions` and `action-two-names` (R1),
`dialog-dots` (R1). `crates/nekoterm/src/ui_guards_allow.txt` lists today's breaks
(`rule | item | reason`; the reason must start with `scrub 2 finding ` or `by design: `); a line that
no longer matches a break fails the test, so fixing a finding means deleting its lines. The two CSV
dumps stay as ignored tests. `docs/testing.md` has a section on the guards and the allow-list.

Review round 1: the classifications are exhaustive matches next to `discover::group_of`
(`opens_dialog`, `keyboard_only`); the inline menus that were hand-copied now come from pure
builders the render code calls (group menu, SSH-config menu, pane options menu, snap menu, rail
place menu); the terminal menu is built from three full `MenuState` literals (everything on,
everything off, with a selection); a control inside a dialog or panel counts as a way in only when
the action that opens it has one (`via`); `like` and `via` are checked to name real actions; the
second action of a pair is covered by a twin row (baud list, tmux window row, divider drag).

Tests: unit tests of each guard on a fake menu (fails on the broken case, passes on the fixed one),
parse tests of the allow-list, the gate test on the real rows, `every_hand_recorded_row_still_matches_its_source`
and `every_like_and_via_names_a_real_action`.

Still hand-maintained (can go stale; each is checked by a needle test unless noted):
- Rows for controls drawn inline in a view (`d.code`, `d.other`): file and a piece of text in
  `root/ui_map/needles.rs`. The test fails when the text is gone or a row has no entry. It does not
  notice a new inline control that nobody recorded.
- The Files bar "..." menu (`root/left.rs`, built from live state, too entangled to extract): three rows, needle-checked.
- The `like` twins (a judgement of which control does the same job as an action) and the `via_of`
  table of dialog and panel places; a new `dialog/`, `panel/` or `files/` place without an entry fails.
- Menus are length-checked only when `Dump::menu` builds them from a builder.
- The Settings dump's control table (`settings_ui/ui_map.rs`) is hand-written; its guard fails on an unrecorded text row.

Not covered: the Settings page height budget (needs a layout probe, gpui test support, Linux only);
typed fields in Settings (the Settings dump has its own guard).

## Follow-ups

- Stream 8 (`feat/scrub2-ways-in`) deletes allow-list lines as it fixes B1-1 to B1-11. Lines tagged
  `B1-new-1` (no button for font size and the sidebar toggle) and `B1-new-2` (the stream bar and the
  palette name an action differently) are new findings from the guard, not in findings-B1.md.
- A layout probe in `settings_ui/layout_sweep.rs` for the page height budget (B1-16).
