# Windows shell arguments keep backslashes; dotted program names are found

- Session: Windows
- Branch: `fix/windows-shell-args-and-names`
- State: in review
- Started: 2026-12-17
- Replaces: new
- Follows: none
- PR: <number, once opened>

Two bug fixes from the v0.2.1 new-user critique.

Critique #4 (`crates/nekoterm/src/settings_ui.rs`): `split_shell_args` treated an unquoted backslash
as an escape everywhere, so Shell arguments `-File C:\Users\me\x.ps1` were stored as
`C:Usersmex.ps1` (MCP server arguments use the same function). Now `split_shell_args_for(s, windows)`
and `join_shell_args_for(args, windows)` hold the rules; the plain names pick `cfg!(windows)`. On
Windows a backslash is a literal; inside double quotes it follows the `CommandLineToArgvW` rule
before a quote. Unix rules and the old tests are unchanged (the old tests now call the Unix form
explicitly). Tests: Windows path, quoted path with spaces, UNC path, trailing backslash, quote
rule, and exact split/join round trips in both modes. Fail-before: the two new Windows tests failed
with `C:Usersmex.ps1`.

Critique #18 (`crates/nekoterm-core/src/pty/win_cmdline.rs`): `has_extension` counted any dot, so
`python3.11` never got the PATHEXT suffixes. A name now has an extension only when it ends in a
PATHEXT entry (case-insensitive); otherwise the suffixes are tried first, then the bare name. Test:
`only_a_pathext_extension_counts_as_an_extension` (python3.11, node.v20, foo.EXE, a.b.cmd, a.b.zip,
no dot, trailing dot); it failed before the fix.

Review fixes: on Windows a single quote is an ordinary character (as CommandLineToArgvW reads it), so `C:\Users\O'Brien\x.ps1` needs no quoting; a PATHEXT entry that is only `.` is ignored. Arguments already stored with their backslashes stripped by the old rule cannot be recovered; they have to be typed again.

Not covered: the Settings field is still a typed text field (critique S2 asks for a picker and a
one-row-per-argument list; separate item). No GUI test of the field was run.

## Follow-ups

- Shell picker and per-argument list editor on the Settings Shell page (critique S2).
