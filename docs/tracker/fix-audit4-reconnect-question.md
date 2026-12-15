# Implicit-state audit 4 item 14: the Reconnect question names lost forwards and the shared connection

- Session: Windows
- Branch: `fix/audit4-reconnect-question`
- State: in review
- Started: 2026-12-15
- Replaces: new
- Follows: none
- PR: <number, once opened>

Findings F4 and F5 of audit 4 (decision 5, option a: Reconnect keeps rejoining the shared connection, and says so).

What changed. `root/tab_menu.rs`: `reconnect_question(&ReconnectFacts)` is the one pure decision of the Reconnect question's words and buttons. A pane that shares its connection (`SharedWith`) gets "It rejoins the SSH connection it shares with ..." and `offers_separate`, which `reconnect_pane` turns into the dialog's alt button "Use a separate connection" (`connect_pane_again_fresh`: the existing `Dest::Pane { fresh }`; the one-shot `force_new_connection` is taken by the attempt, and the pane then stays `Independent(Fresh)` for its later reconnects, as with the Shared chip's action; the question says so). A pane that is the last user of its connection gets the forwards that end with it and that the bookmark does not list named ("will not come back", first three and a count, "Save them to the bookmark" only when it has a bookmark). The bookmark is read when the question opens (`reconnect_connection_facts`), so a forward added or removed in the editor while connected is judged right. `answer_reconnect_question` recomputes the facts when the dialog is answered and asks again if they changed (`facts_still_hold`). The tmux wording no longer says "starts a new connection".

`root.rs`: `Action::Reconnect` (palette, keybinding, toolbar) now calls `reconnect_pane`, the same builder as the tab menu (it had its own fixed-text confirm). The banner's R and Enter (`trigger_reconnect`, `SshEvent::ReconnectRequested`, `connect_pane_again`) ask nothing, as before: the session is already down, so no live forward exists to name; a pane that shared its connection still rejoins it.

`forwards_ui.rs`: `session_only_specs`, `session_only_against`, `forward_line`, `lost_note`, `ForwardMemory` (the forwards a last-user connection carried; the next connection says once which of them the re-read bookmark did not bring back; `forget()` when Edit and retry aims the pane at another host). `ssh_view.rs`: `forward_memory` field; `stop_and_clear_forwards` (the one place a connection is let go) records what it carried when this pane is the last user; both connected paths call `note_lost_forwards` (a pane notice; covers auto-reconnect); `shares_connection` uses the pool's holder count, the same fact as "last user" (the window roster only supplies the numbers in the words).

Tests (run on Windows, unit): `root::tab_menu::tests::{reconnect_question_names_session_only_forwards, reconnect_question_on_a_shared_pane_says_it_rejoins}` (failed first: the function did not exist, compile error), `a_reconnect_answer_on_facts_that_changed_asks_again`, `a_shared_pane_the_roster_does_not_know_is_still_worded_as_shared`, `the_reconnect_action_uses_the_one_question_builder` (source scan); `forwards_ui::tests::{session_only_forwards_are_the_ones_nothing_saved_lists, session_only_is_judged_against_the_bookmark_as_it_is_now, the_lost_forwards_are_noted_once_by_the_next_connection}`; `ssh_view::tests::retrying_an_edited_target_forgets_the_old_hosts_forwards` (source scan).

Not covered: no gpui test (the alt button, the reopen on changed facts, the pane notice after a real reconnect, `session_only_forwards` on a pooled connection are gpui or live-connection only); not seen on screen; the bookmark is read from the store on the UI thread when the question opens; a dead pane's Reconnect asks nothing.

A reconnect to a changed target (bookmark host edited, then Reconnect) also forgets the lost-forwards note, after the old connection's forwards are stopped (`start_connect`); this has no test.

## Follow-ups

- A gpui test that the Reconnect dialog on a shared pane has the alt button and that it reconnects fresh.
