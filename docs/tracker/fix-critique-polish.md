# Critique polish: no duplicate or orphaned UI text (host-key question, side toolbar, bookmark editor)

- Session: Windows
- Branch: `fix/critique-polish`
- State: in review
- Started: 2026-12-17
- Replaces: new
- Follows: none
- PR: <number, once opened>

Three defects found on screenshots of main (v0.2.1 critique follow-up):

1. Unknown-host question said "No password was sent" twice (own line, and in the question). Now the
   own line (`host_question::NEW_NO_PASSWORD`) says it once; `NEW_REMEMBER` / `NEW_TAB_ONLY` are only
   the question. The changed-key question had no duplicate (only `CHANGED_INTRO` says it). Test:
   `host_question::tests::no_password_is_said_once_per_question`; `pane_question` fit shapes use the constant.
2. The side toolbar had the More button and a dim dotted grip one under the other. One button now:
   More opens the menu on click and moves the toolbar on drag (`rail-more` carries the drag; the dotted
   grip and `Root.grip_btn_bounds` are gone). The empty rest of the toolbar is still a drag area and
   right-click on the toolbar still opens the place menu. `rail_place::metrics::GRIP` (14) became `HANDLE`
   (= the 38 px More cell), so the floating window length now counts the More button and `floating_at` keeps
   the More button under the pointer. gpui tests that asked for `rail-grip` bounds ask for `rail-more`.
   Tooltip: "More: AI assistant, Widgets, Fleet diff. Drag to move the toolbar."
3. Bookmark editor: the User name hint said "Optional. If empty, you are asked when you connect." but
   Save refuses an empty name unless ssh_config has an entry (`validate_ssh`). `form::user_hint` now says
   "Required." or "Optional: the user from your SSH config file is used." (test checks it against
   `validate_form_with`). The long password help under "Show what I type" is removed; every secret row
   (password, key passphrase, proxy password, RDP password) has the short hint "Kept outside the bookmark."
   under its label (the status line under the field already names the keychain or vault).

Not covered: no screen check (the lead does it); gpui tests (Linux only) not run on Windows; the e2e
scripts have no coordinates for the grip. Whether the basics now fit 1000x640 without scrolling is not measured.

## Follow-ups

- Telnet's own password help line (stream_ui) is still long, under its checkbox.
