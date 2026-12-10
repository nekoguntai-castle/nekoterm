# Prod Shield: commands hidden behind shell syntax (bug scrub G-1)

- Session: Windows
- Branch: `fix/scrub-prod-shield`
- State: in review
- Started: 2026-12-10
- Replaces: new
- Follows: none
- PR: not opened yet

Fixes bug scrub finding G-1. The pre-Enter firewall now also sees a destructive command after a
lone `&`, inside `( )`, `{ }`, `$( )` and backticks (also inside double quotes), after the
keywords `if`, `then`, `else`, `elif`, `do`, `while`, `until` and `!`, and in `sh -c` style calls
with any short-flag cluster containing `c` (`-ec`, `-xc`, `-lec`). `rm -rf` of `$HOME/`,
`${HOME}/` and their `/*` forms counts as the home directory, like `~/`. Redirections (`2>&1`,
`&>`) and text inside quotes are not split. SQL is still checked on the old segments.

Verified by two table-driven tests in `prod_shield.rs` (bypass strings must hit; safe strings must
not). Not covered: `eval`, here-documents, aliases and functions that wrap a destructive command.

## Follow-ups

- `eval "rm -rf /"` is still not unwrapped. `xargs --long-flag VALUE` (separate value) is not skipped.

## Review round (C1-C9)

Also covered after review: `time`/keywords/wrappers in any order, `function NAME` and `coproc`,
`env -S`, `$'...'` ANSI-C quotes (splitters, `$( )` scanner and tokenizer), leading redirections,
the wrappers `xargs`, `setsid`, `stdbuf`, `flock`, `busybox`, the shells `fish`, `csh`, `tcsh`,
`mksh`, `su -c`, an escaped `>` before `&`, quote-aware `$( )` scanning, and a fail-closed rule
past the nesting limit: text nested deeper than `MAX_SUBSHELL_DEPTH` is refused only if it still
names a guarded command (rule `nested_too_deep`). The splitters, the `$( )` scanner and the
tokenizer each have their own small quote state machine; they handle the same quote forms but
are not one shared scanner.

Round 3: `\c` in `$'..'` no longer swallows the closing quote; `$(` scanning inside double quotes
is capped at 32 levels (unterminated past that, so the rest is inspected as the payload); named
descriptor redirections (`{fd}>f`) are skipped as leading redirections; wrapper options that take a
separate value (short and long) are skipped per wrapper by `skip_options`. Still not changed:
quoted text in SQL scans, e.g. `git commit -m "drop table x"` hits `sql_drop`.
