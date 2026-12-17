# Plain-word bars, failure next steps and host-key question

- Session: Windows
- Branch: `fix/plain-messages`
- State: in review
- Started: 2026-12-17
- Replaces: new
- Follows: none
- PR: (not opened yet)

Stream 5 of the v0.2.1 new-user critique (items 9, 10, 11), one commit each.

#9 One-line bars: save-password bar is "Save the password for "X"?" with Save / Not now / Details; the first-run
shell-integration toast is one line and is dismissed when a dialog opens (`Root::dismiss_shell_hint`); the broadcast
bar says only "Typing goes to N panes" (breakdown in its tooltip, `broadcast::bar_details`); "Private: save nothing"
has a tooltip. `bar_text.rs` and `broadcast.rs` tests pin headlines to `BAR_HEADLINE_MAX` (80).

#10 `Reason::explain()` gives a plain next step for host not found, refused, timed out and auth rejected (pointing at
Edit and retry); the revoked-key line no longer says known_hosts. Tests in `disconnect.rs`.

#11 Both host-key questions (new, changed) are Trust / Cancel buttons; Cancel is the default (Enter, Esc, N cancel);
only a click trusts a changed key, and a click or Y trusts a new one (after the quiet period). No typed "yes" any more.
Plain wording in `host_question.rs` constants. U11: bare C no longer closes a down pane (Close is a button only,
`Action::bare_key`). Pure tests in `host_question.rs` and `disconnect.rs`; fit tests in `pane_question.rs` and
`ssh_view.rs` updated to the new texts.

Review fixes: a changed key can now be trusted (`answer_prompt` sends `ok`; it still wanted a typed "yes"); a
keyboard-originated click on Trust never trusts a changed key (`host_question::click_trusts`); the shell hint is
stored as shown only when closed, used or run out, a dialog taking it back lets the checks resume
(`Root::shell_hint_resolved`, `shell_hint::toast_over`); the changed-key fit fixture uses the real shape; the key type is
shown again (fits at the script pane sizes); e2e click points (offer Save x+876, Private box 745) and comments updated.

Not covered: gpui rendering (nothing here was seen on screen); Linux-only gpui tests and the e2e scripts were not run
(`scripts/e2e-secrets-offers.sh` clicks the offer's Save button at x+850; now x+876, computed from the layout, not measured;
e2e scripts answering a new host key with `y` are unaffected). The Private box click (738 to 745) is also computed, not measured.

## Follow-ups

- Check on screen that the offer bar's Save button sits under x+876 and the Private box under x+745 at 1000x640.
