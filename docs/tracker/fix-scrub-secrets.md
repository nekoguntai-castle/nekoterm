# Bug scrub 1: secrets handling fixes (F-1, C-1, C-5, E-1)

- Session: Windows
- Branch: `fix/scrub-secrets`
- State: in review
- Started: 2026-12-10
- Replaces: new
- Follows: none
- PR: not opened yet

Findings fixed, each with a regression test written first:

- F-1: `list_quick_commands` over `nekoterm --mcp` no longer returns the command text (`McpQuickCommand.command` removed). Test: `quick_command_text_never_leaves_over_mcp`.
- C-1: `strip_password_from_userinfo` treats everything between `://` and the last `@` of a URL as userinfo, so `ssh://bob:pa/ss@host` loses its password before quick-connect history. A bare `host:22/path@x` (no scheme) is still left alone. Test: `a_url_password_with_a_slash_or_an_at_sign_is_still_removed`.
- C-5: the database is created 0600 on Unix, the `-wal`/`-shm` sidecars are restricted after open (both OSes), and a failure to restrict the data directory or a database file is a warning on stderr, not an error (a volume without permissions must still open). Tests: `the_database_and_its_sidecars_are_owner_only_after_open` (Unix, Linux CI only), `the_database_and_its_wal_and_shm_files_carry_the_protected_dacl` (Windows).
- E-1: Windows session log files get the protected owner/SYSTEM/Administrators DACL (`platform::restrict_file` from `open_private`). Test: `a_new_log_file_carries_the_protected_owner_only_dacl`. The known limitation in `docs/windows-arm64.md` is adjusted.  If an existing log's ACL cannot be changed (shared folder) that is a warning and logging continues; test `a_failed_restrict_stops_a_new_log_but_not_an_existing_one`.

## Follow-ups

- C-1: only `ssh://` and `sftp://` (and a bare `user:pw@host`) read the last `@` as the end of the userinfo; other schemes use the RFC 3986 authority. An ssh-style address that starts like `host:22/` or `[::1]:22/` keeps its `@` path text. A password that looks like a port with a slash (`bob:12345/x@host`) is therefore read as an address and not stripped; the SSH path refuses a password in the target before history anyway.
- Not fixed: the `-wal`/`-shm` files recreated later in a foreign `NEKOTERM_DATA_DIR` on Windows are not restricted again until the next open; on Unix volumes without permission support the C-5 warning prints on every open.
