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

Not covered: gpui rendering (nothing here was seen on screen); Linux-only gpui tests and the e2e scripts were not run
(`scripts/e2e-secrets-offers.sh` clicks the offer's Save button at x+850, which depends on the narrower new button;
e2e scripts answering a new host key with `y` are unaffected). The key type is no longer shown in the new-host
question (the pane-fit tests left no room); the "different key type is already known" warning stays.

## Follow-ups

- Check on screen that the offer bar's Save button still sits under the e2e click point.
- A dialog that opens within 30 s of the shell hint drops it for good (the hint is marked shown); showing it again
  later was not built.
