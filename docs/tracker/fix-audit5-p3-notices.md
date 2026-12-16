# Implicit-state audit 5 phase 3: notices (item 19)

- Session: Windows
- Branch: `fix/audit5-p3-notices`
- State: in review
- Started: 2026-12-16
- Replaces: new
- Follows: none
- PR: (not opened yet)

Plan item 19 of audit 5 (E2, E4, F6, F7, F8), one commit per finding.

- E2: bookmark Environment variables are sent with a reply requested; the ones the server did not accept (or did not answer) are named in one notice when the tab opens (`ShellEvent::EnvRefused`, `NoticeKind::EnvironmentRefused`, `env_refused_text`). The editor help says the server applies only what it allows. Test: `refused_environment_variables_are_named_in_one_notice`. Not covered: an sshd fixture with `AcceptEnv LANG LC_*` (needs Docker).
- E4: the toast for queued drop uploads thrown away (link lost, home folder unavailable) gives the count and the first file name. Test: `discarded_queued_uploads_are_counted_and_named`. No History row.
- F6: `ClipboardQueue::push_at` returns `Push`; dropped writes (too large, rate limited with none waiting) are counted and reported at most once per 10 s, never with the text. Test: `dropped_writes_are_reported_once_per_interval_with_the_reason`.
- F7: the in-tab notice toast already existed on main (`note(.., true)`); it now names the tab ("tab: message") since it can be about a tab nobody looks at. Test: `a_tab_message_as_a_toast_names_the_tab`.
- F8: the tmux output-loss toast names the tmux window (else the pane number) and says lost output is not drawn again. Test: `output_overflow_text` assertions in root/tmux.rs tests. Not covered: a lasting mark for the tab (belongs with the lasting-status work).

## Follow-ups

- tmux output loss: a lasting mark on the window's tab (waits for the lasting status entries).
- E4: a History row for discarded drop uploads.
