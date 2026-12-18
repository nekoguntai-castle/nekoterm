# Scrub 2 workflow fixes: toasts, reconnect all, tmux, delete questions, editor and Settings keys

- Session: Windows
- Branch: `feat/scrub2-workflows`
- State: in review
- Started: 2026-12-18
- Replaces: new
- Follows: none
- PR: (not opened yet)

Seven small fixes from bug scrub 2, one commit each:

- A1f-4: the plain Delete question (remote and local browser) and the "put the files into it" folder question start on their action button (`files::dialogs::delete_question_starts_on_confirm`). The Production-lock delete keeps Cancel and its typed phrase.
- B3-2: the "Shared connection reused." notice is one short line and shows once for each connection (`share_chip::ReuseTold`, an app-wide set keyed by the share key).
- B3-8: with two or more restored placeholders waiting, each card shows "Reconnect all (N)" (`notice_view::reconnect_all_label`, `Root::reconnect_all_restored`, `Root::sync_reconnect_all`).
- B3-9: "Open tmux session as tabs" attaches when tmux answers; the Attach/Keep raw banner stays for a `tmux -CC` typed by hand (`TmuxEntryTracker::on_offer` returns whether the start was asked for). Trade-off: `START_WINDOW` is now 3 s; an offer inside that window after the person used the entry attaches without asking, even if something else caused it, and a slow link whose offer comes later is asked as before.
- B3-16: a local editor that cannot start is named in the message ("The editor X could not be started: it was not found"), the copy is removed and no "Editing locally" bar starts (`platform::editor_start_error`, `edit::editor_failed_message`).
- B3-17: a "Save as bookmark?" bar that is up goes when the address becomes a bookmark by any path (`Tracker::bookmarked`, `Root::quick_offers_recheck`, run when the bookmark tree changes). The saved-from-the-bar path already cleared the bar in the state machine; the screenshots in the finding do not show a Save, so the new check covers every other way a bookmark appears.
- B3-18: the Settings page list is one Tab stop (the marked page); arrow keys move the focus with the page (`settings_ui::nav_tab_stops`). Initial focus was already the search box.

Review round 1 (D8 sweep, app-wide): Delete/Remove questions about something the person asked to delete now start on their action. Changed: files remote Delete and local Delete (`dialogs::delete_confirm_spec`), folder merge (`merge_confirm_spec`), sidebar Delete bookmark, sidebar Delete saved layout, Settings Delete theme, Delete profile, Delete quick command, Delete label, secrets Delete saved passwords, known hosts Remove known host key. Left on Cancel, with reason: every PROD LOCK / PROD SHIELD question (typed phrase or production), host key changed, trust X11, "Reset the password vault?" (wipes every saved password; a security question, D4), overwrite SSH key (keygen), Changed elsewhere / Keep mine (editor, toolbar), Discard changes?, "Quick command not found" / Remove shortcut (asked after a shortcut was run, not asked for), "Reset all shortcuts?" (a reset, not a delete; say if it should follow), "Close these files?" (a close that interrupts transfers, like Close tab with running transfers), and the Run/Open/Paste/Broadcast/Search questions (not deletes). Guard: `confirm::tests::delete_and_remove_questions_start_on_their_action` scans the sources of the delete-style questions for a Delete/Remove label with `starts_on_confirm: false`.
Tests: unit tests next to each decision (see the commit messages); they ran on Windows. Not covered: gpui tests (none added; the repo's gpui tests are `cfg(not(windows))`), anything that needs a screen (the one-line fit of the notice, the Reconnect all button placement, the Settings Tab order), and the e2e scripts (Linux CI only; none of them presses Tab through the Settings page list or reads the changed texts).

## Follow-ups

- Reconnect all opens each connection's usual questions one after another; a single shared host-key or password question for all of them is not done.
- Look at B3-17 again on a screen: the screenshot shows a pre-existing bookmark for another port, not a Save.
