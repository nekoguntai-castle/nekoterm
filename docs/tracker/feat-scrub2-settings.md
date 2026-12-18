# Settings pages fit the window, no typed command, path or colour fields (scrub 2, stream 9)

- Session: Windows
- Branch: `feat/scrub2-settings`
- State: in review
- Started: 2026-12-18
- Replaces: new
- Follows: none
- PR: (not opened yet)

Scrub 2 items B1-12 to B1-16, B3-6, B3-7, B3-13, A1e-5, A1e-6, one commit each.

What changed:

- A1e-6: the list window keeps every stored blank entry (a shell argument of one space) once; a blank row typed in the window is still dropped.
- A1e-5: Esc in the quick command editor asks "Discard changes?" (starts on Keep) when the editor differs from what was loaded; the Cancel button stays immediate.
- B1-13: the quick command text is already in its own window (earlier change); the dump now records it as `window` and a guard fails on any typed command, path, colour or URL row outside an allow-list with reasons.
- B1-14: the theme editor shows a swatch per colour; a click opens one colour picker with one hex field for that colour (no 20 typed fields).
- B1-15: Background picture and the sync file are one line plus Browse (the typed path shows only after the system file picker failed, with a message without system error text); the AI endpoint and model are one line plus Change..., which opens a small window that checks the address. The AI key stays a masked field.
- B1-16: pages are kept under 1.5 page areas at 1000x640 (600 px) by folding rarely used rows into each page's existing Advanced fold: Window (tab numbers, tab activity, title bar, side toolbar names), Background (sidebar opacity, behind the window, fit, position, dimming, contrast, pane dimming, the background pack), Connections (host discovery), Terminal (notifications, bell). A unit test (`settings_ui::ui_map`) estimates each page with the dump's layout constants.
- B1-12: the quick command keys fold on Keybindings is named "Quick command keys"; the font and mouse preset hints say where the value is also set.
- B3-6: Settings opened by the drawer's "+ New" closes when the new command is saved.
- B3-7: the update setting is "Bring my tabs back after an update"; searching "reopen" finds only "When NekoTerm starts", which is now the first section of the Window page.
- B3-13: the file picker failure texts no longer carry the system error (a D-Bus name).

Tests: `list_edit` (A1e-6), `settings_ui::quick_commands` (A1e-5, B3-6 decision), `settings_ui::ui_map` (page height, typed fields), `settings_ui::page_plan` (what folds), `settings_ui::search` (reopen), `settings_ui::background` (picture row), `settings_ui` (AI windows' checks, theme editor state). gpui tests (`dialog_tests`, `layout_sweep`, `root` e2e coordinates) do not build on Windows: the Background dimming test now opens the fold first. Not run: the Linux-only gpui tests and the e2e scripts.

Not covered: the page height numbers are an estimate (no window here); the Keybindings page keeps its first area open because the end-to-end scripts click its rows; the Appearance theme list and the Quick commands and Profiles lists are not bounded; the B3-7 one-time toast on the first quit; the B3-13 footer rule and the picture preview check; the palette entry "New quick command" (B3-6) is left to stream 8.

Review round 1:

- Each Advanced fold bar now names what is inside (More: tint, behind the window, ...). Bell stays visible on Terminal; notifications fold. A hit on the Picture row opens the Background fold that holds the background pack; the pane dimming row opens its fold through its own registry key (tested).
- Appearance is listed as unbounded (theme list) in the height test.
- A source scan (_new_typed_field_in_the_settings_files_must_be_answered_for) counts TextField::new per Settings file against a table with reasons, so a new typed field fails the test.
- Theme colour chips: gpui's on_click fires on Enter and Space for a focused element (gpui 0.2.2 lements/div.rs, key-up handler), and the chip has 	ab_index(0), so no extra key handler.
- Discard question: Cancel stays the default (R4: Esc is habit and leaving loses typed text, so the safe button is first). ConfirmSpec has no cancel label (63 users), so the buttons read Discard and Cancel; a cancel_label field is a follow-up.
- The AI endpoint and model windows open a stored value longer than their usual cap whole. A stored blank list entry is kept verbatim even where entries are trimmed. The update restore comment and the Japanese name follow the new setting name.
- B3-13 is partly done: the picker failure texts. Left: one footer rule for all pages and the preview showing the chosen picture.

## Follow-ups

- Close every Keybindings fold by default and update `scripts/e2e-paths.sh` (needs a Linux run to pin the header click).
- Bound the Appearance theme list (its own scroll area).
- Add a content-height probe to `settings_ui/layout_sweep.rs` (Linux) to replace the estimate.
- Add a cancel_label to ConfirmSpec and use Keep editing in the quick command discard question.
- Import and export file paths (Settings, Updates and sync) are still typed fields with a picker beside them; listed in the typed-field table.
- B3-13 footer rule and picture preview; B3-7 toast on first quit.
