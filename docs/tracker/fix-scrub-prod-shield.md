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

- `eval "rm -rf /"` is still not unwrapped.
