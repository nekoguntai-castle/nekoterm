# Implicit-state audit 4 item 15: say what was decided silently (F2, F3, A4)

- Session: Windows
- Branch: `fix/audit4-visible-status`
- State: in review
- Started: 2026-12-14
- Replaces: new
- Follows: none
- PR: not opened yet

Three places decided something without telling the user.

F2, host keys. `StrictHostKeyChecking accept-new` and `no` (from ssh_config) add a first-seen key
without a question. The decision is now one pure function (`unknown_key_action`: refuse, ask or
auto-add) and an auto-add raises a `Progress::Warning` naming the policy, the host, the
fingerprint and where the key went (`auto_add_note`; shown in the tab's log and in the editor's
test steps). The bookmark editor's "from ssh_config" line names the effective policy
(`strict_policy_text`; a policy alone, such as one from `Host *`, now makes the line appear).
"Test connection" runs as a private connection (`private_for_test`: `session_trust` set), so it
never writes `known_hosts` (owner decision 6: session trust only).

F3, start folder. `choose_cwds` (pure, in `pty/dir_check.rs`) picks the folders a shell may
start in and returns the one asked for that was dropped with its reason (`CwdFallback`). Both
spawn backends carry it out as `Session::cwd_fallback()`, and a stream session's first event is a
`NoticeKind::StartFolderUnavailable` notice, which the app already shows as one warning toast per
pane. A full stuck-check list is derived at each spawn (`stuck_checks_full`, no flag) and the
notice no longer says anything about the list.

A4, Windows "Transparency effects". `backdrop::check` takes the setting (`EnableTransparency`
under HKCU, read each time, absent counts as on); off reports Blur and Wallpaper tint as "not
available" with the reason, like an unsupported build. It is re-read whenever a window becomes
active (`sync_window_globals`) and each time the Look page is drawn.

Review round (all on this branch): the auto-add note is a new `Progress::HostKeyAdded`, raised after
`known_hosts` was handled so it carries the real outcome (added, session only, could not record),
and the tab sends it to the pane notice (a toast) as well as the log. A saved start folder dropped
on restore (`restored_cwd`, layouts, restart-shell) is named with the same sentence. The per-tab
notice no longer talks about the stuck list; when it is full one app-wide lasting toast says so
once per episode (`stuck_folders::next`, pure; the record of "said" is process-wide and resets when
the list empties). Windows "Transparency effects" off makes a Blur or Wallpaper tint window Solid
(`bg_effect::plan`), not plain see-through, and the Look row stays visible so its disabled options
say why. Other windows pick up a changed Transparency setting when they are activated (no
WM_SETTINGCHANGE listener). `test_connection` is scanned to build its options through
`private_for_test`.
Tests: `auto_added_host_key_is_reported`, `auto_added_key_of_a_private_connection_is_not_written`,
`unknown_key_action_follows_the_policy`, `the_auto_add_note_names_the_policy_the_key_and_where_it_went`
(core); `test_connection_never_writes_known_hosts`,
`the_editor_hint_names_the_effective_host_key_policy` (app); `choose_cwds` and notice tests in
`dir_check.rs`, `spawn_reports_the_folder_it_could_not_use` (Windows unit test, and a Unix twin in
`tests/core_suite/pty.rs`); `transparency_off_reports_not_available` (core backdrop).

Not covered: a folder that exists but cannot be entered (permission) is not reported on Unix; the editor hint names the target's policy only (jump hosts have their own); the Unix spawn code and its test were not built here (Linux CI only); no on-screen
run. A full stuck list raises one lasting toast per episode; once it expires nothing else says the
list is still full (each tab still says its folder could not be checked). `Test connection` still
cannot answer a question, so a host that needs one stays refused.

## Follow-ups

- A place in the app (Settings, About) that shows the stuck folder checks count.
