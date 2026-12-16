# Implicit-state audit 5 phase 3: notices (item 19)

- Session: Windows
- Branch: `fix/audit5-p3-notices`
- State: in review
- Started: 2026-12-16
- Replaces: new
- Follows: none
- PR: (not opened yet)

Plan item 19 of audit 5 (E2, E4, F6, F7, F8), one commit per finding.

- E2: bookmark Environment variables are sent with a reply requested. The server is given `ENV_REPLY_WAIT` (3 s) in all to answer; names it refused and names it did not answer for are told apart in one notice when the tab opens (`ShellEvent::EnvRefused(EnvNotAccepted)`, `NoticeKind::EnvironmentRefused`, `env_refused_text`). A server that ignores the reply flag still opens the shell at once (unanswered requests are counted in `LateReplies.unsure`: refusals are dropped up to that count, the first success is the shell's). The editor help says the server applies only the names it allows. Tests: `refused_environment_variables_are_named_in_one_notice`, and with the in-process server in `ssh/pool.rs`: silent server (shell and exec), partial refusal, all accepted or none, an answer after the wait. Not covered: an sshd fixture with `AcceptEnv LANG LC_*` (needs Docker). Not exact: with a conforming but slow server (more than 3 s per answer) the late env Successes arrive before the shell's reply, so the first one is taken for the shell's and a refused shell request would look accepted (a reply carries no id, and a silent server and a slow one cannot be told apart before a reply comes; the cost is a shell that then closes at once).
- E4: the toast for queued drop uploads thrown away (link lost, home folder unavailable) gives the count and the first file name; it says "once connected" only when the link is down. Tests: `discarded_queued_uploads_are_counted_and_named`, `a_lost_link_drops_every_queued_upload_and_says_to_drop_them_when_connected`, `a_failed_home_lookup_drops_only_the_uploads_that_waited_for_it` (the decisions are pure functions; the pane itself needs gpui). No History row.
- F6: `ClipboardQueue::push_at` returns `Push`; dropped writes (too large, rate limited with none waiting) are counted and reported at most once per 10 s, never with the text. Test: `dropped_writes_are_reported_once_per_interval_with_the_reason`. The notice travels as `ViewEvent::ClipboardDropped` and the window shows it only for a pane whose writes it would accept (`clipboard_write_allowed`), so it never blames the visible tab for a background one.
- F7: the in-tab notice toast already existed on main (`note(.., true)`); it now names the tab ("tab: message") since it can be about a tab nobody looks at. Test: `a_tab_message_as_a_toast_names_the_tab`.
- F8: the tmux output-loss toast names the tmux window (else the pane number) and says lost output is not drawn again. Test: `output_overflow_text` assertions in root/tmux.rs tests. Not covered: a lasting mark for the tab (belongs with the lasting-status work). The window name is cut like a tab title (`window_name_of_pane`, test `the_window_name_in_a_toast_is_cut_like_a_tab_title`).

## Follow-ups

- tmux output loss: a lasting mark on the window's tab (waits for the lasting status entries).
- E4: the toast for queued drop uploads thrown away (link lost, home folder unavailable) gives the count and the first file name; it says "once connected" only when the link is down. Tests: `discarded_queued_uploads_are_counted_and_named`, `a_lost_link_drops_every_queued_upload_and_says_to_drop_them_when_connected`, `a_failed_home_lookup_drops_only_the_uploads_that_waited_for_it` (the decisions are pure functions; the pane itself needs gpui). No History row.
