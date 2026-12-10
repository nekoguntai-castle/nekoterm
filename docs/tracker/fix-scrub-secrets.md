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
- E-1: Windows session log files get the protected owner/SYSTEM/Administrators DACL (`platform::restrict_file` from `open_private`). Test: `a_new_log_file_carries_the_protected_owner_only_dacl`. The known limitation in `docs/windows-arm64.md` is adjusted.

## Follow-ups

- A URL such as `ssh://host:22/path@x` (an `@` in a path after a port) now loses `:22/path` in history text; the quick-connect parser also reads everything before the last `@` as the user part, so such an address is not a working SSH target anyway.
