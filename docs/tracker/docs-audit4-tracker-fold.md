# Implicit-state audit 4 item 18: docs drift (C7), the first tracker fold (F7), two CRLF test fixes

- Session: Windows
- Branch: `docs/audit4-tracker-fold`
- State: in review
- Started: 2026-12-15
- Replaces: new (also closes the audit 3 plan's item 23, tracker drift, listed in the folded `fix/audit3-phase3` row)
- Follows: none
- PR: <number, once opened>

C7: `docs/usage.md` ("RDP certificates") now describes what the code does: the banner of a changed certificate has "Review..." as its first button and no trust button; "Trust and reconnect" is in the "Certificate changed" window. `docs/features/disconnect-banner.md` now says every Reconnect (palette, tab menu, keybinding, toolbar) goes to the edited target of an edited tab, not to the saved bookmark. E4: the reconnect text in `docs/features/sftp-files.md` already matches item 13 (edits kept while an automatic reconnect is pending, `Down` when it ends); not changed.

F7, the first fold: all 75 item files whose branch is merged into `main` were folded into `docs/TRACKER.md` ("Folded item files" table, one row each, with its PR; follow-ups carried to "Follow-ups") and removed. The PR of each was found from the Forgejo pull list (branch label, head commit an ancestor of `main`); all 75 are. Rows in the older tables that said in progress, in review, verifying or built for work on `main` now say `merged (PR n)`; `fix/windows-unblock` (no PR under that name) is marked unverified, `windows/*` and the licence row are left as they were. Comments in `formal.yml`, `fuzz/Cargo.toml`, `specs/README.md` and `inband/model_tests.rs` that pointed to removed item files now point to `docs/TRACKER.md`.

Test hygiene: two source-scan tests (`the_window_writes_a_toolbar_into_settings_only_inside_the_store_update`, `retrying_an_edited_target_forgets_the_old_hosts_forwards`) scan `include_str!` text and failed in a CRLF checkout; both now turn `\r\n` into `\n` first.

Not covered: the PR numbers of the older rows (before PR 300) come from branch labels in the Forgejo pull list, not from reading each PR.

## Follow-ups

- Fold again once there are more than ten item files (weekly at most).
