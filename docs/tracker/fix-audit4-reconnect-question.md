# Implicit-state audit 4 item 14: the Reconnect question names lost forwards and the shared connection

- Session: Windows
- Branch: `fix/audit4-reconnect-question`
- State: in review
- Started: 2026-12-15
- Replaces: new
- Follows: none
- PR: <number, once opened>

Findings F4 and F5 of audit 4 (decision 5, option a: Reconnect keeps rejoining the shared connection, and says so).

What changed. `root/tab_menu.rs`: `reconnect_question(&ReconnectFacts)` is the one pure decision of the Reconnect question's words and buttons. A pane that shares its connection (`SharedWith`: other tabs, other panes of its tab) gets "It rejoins the SSH connection it shares with ..." and `offers_separate`, which `reconnect_pane` turns into the dialog's alt button "Use a separate connection" (it calls `connect_pane_again_fresh`: the existing one-shot `Dest::Pane { fresh }` / `force_new_connection`, taken by the attempt, so no flag stays). A pane that is the last user of its connection gets the session-only forwards named ("will not come back", first three and a count, "Save them to the bookmark" only when it has a bookmark). The tmux wording no longer says "starts a new connection". `forwards_ui.rs`: `session_only_specs`, `forward_line`, `lost_note` and `ForwardMemory` (forwards saved after connecting; session-only ones a connection took with it, said once by the next connection). `ssh_view.rs`: `forward_memory` field; `stop_and_clear_forwards` (the one place a connection is let go) records the session-only forwards when this pane is the last user; both connected paths call `note_lost_forwards` (a pane notice; covers auto-reconnect); `session_only_forwards`, `note_forward_saved`. `root.rs`: the Save to bookmark callback tells the pane.

Tests (run on Windows, unit): `root::tab_menu::tests::{reconnect_question_names_session_only_forwards, reconnect_question_on_a_shared_pane_says_it_rejoins}` (failed first: the function did not exist, compile error), `forwards_ui::tests::{session_only_forwards_are_the_ones_nothing_saved_lists, the_lost_forwards_are_noted_once_by_the_next_connection}`.

Not covered: no gpui test (the dialog's alt button, the pane notice after a real reconnect, `SshView::session_only_forwards` on a pooled connection are gpui or live-connection only); not seen on screen; a dead pane's Reconnect still asks nothing (it has no live forwards to name); the question counts sharers from the window roster, the forward list from the connection's holder count.

## Follow-ups

- A gpui test that the Reconnect dialog on a shared pane has the alt button and that it reconnects fresh.
