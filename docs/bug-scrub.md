# Bug scrub (rerunnable review pass)

Back to the [testing and CI notes](testing.md).

A bug scrub is one read-only review of the whole code base for defects that tests and the
implicit-state audits do not look for. It finds and rates problems; it does not fix them. Fixes go
into separate PRs afterwards, each with its failing regression test first.

One pass is a read-only snapshot, seven area reviewers working from one shared brief, a mechanical
sweep, and then the lead verifying every finding. The first pass took 3 to 8 minutes of reviewer time
per area and needed no build apart from one 15-line test program.

## Steps

1. **Snapshot.** Create a detached worktree of current `main` (`git worktree add --detach <dir> main`).
   Reviewers read it and nothing else: no edits, no cargo, no commits, no other worktree.
2. **Areas.** One reviewer each:
   - A: SSH core and the russh patch
   - B: SFTP, transfers, remote edit, sync
   - C: store, vault, keychain, import/export
   - D: terminal emulation, escapes, in-band transfers, tmux, the alacritty patch
   - E: update, platform, PTY, IPC, setup, every `unsafe` block
   - F: telnet, serial, RDP/VNC, containers, discovery, logs, MCP, AI
   - G: app shell: CLI and deep links, restore, quick commands, Prod Shield, UI-thread blocking
3. **Brief.** Every reviewer gets the same text (below), plus its area letter. A reviewer reads
   `CLAUDE.md` and the README of its crate first, reports at most 15 findings, and prefers 5 real ones
   to 20 guesses. A cheaper model is enough for the reviewers.
4. **Mechanical sweep** (the lead, in parallel with the reviewers):
   - `cargo audit` on the snapshot (see "Dependency advisories" below).
   - An inventory of `unsafe` sites (`grep -rn "unsafe" crates`), so area E can check each one.
5. **Lead verification.** The lead re-reads the cited lines of every finding. Wrong line numbers are
   corrected, ratings adjusted, and anything reproducible cheaply (a short test program) is
   reproduced. A finding the lead cannot confirm stays marked Plausible. A finding that turns out not
   to be a bug is dropped and noted.
6. **Write-up.** One document: the High and Medium findings in a table (ID, severity, confidence,
   location, finding, fix and regression test), the Lows in a list, the areas that held up, the
   "Not covered" lists, and the cargo audit result.
7. **Fix PRs.** Group the findings into a few PRs by area. Each fix starts with a failing regression
   test (committed alone), then the fix. A finding that does not trace to a bug is not "fixed".
8. **Next pass.** New snapshot, same brief, same prompts; give each reviewer the previous pass's
   "Not covered" list for its area as extra scope.

## Severity and confidence

- **High**: exploitable by a remote peer or hostile file (code execution, credential leak, host-key
  bypass, write outside the target folder), silent data loss, or a crash or hang of the app on
  reachable input.
- **Medium**: wrong result or a swallowed error the user would act on; a leak that grows over a long
  session; a panic on unusual but reachable input; Windows-only breakage.
- **Low**: edge case, misleading message, hardening.

Confidence is **Confirmed** (the path was traced from input to failure) or **Plausible** (say what
was not verified).

## Dependency advisories

Run `cargo audit` (RustSec database) on the snapshot. Vulnerabilities are fixed by bumping
`Cargo.lock` (`cargo update -p <crate> --precise <version>`, not a blanket `cargo update`). Yanked
crates are bumped to the nearest version that is not yanked. Warnings about unmaintained crates that
come in through gpui, and `unsound` notices for crates reached only through dev-dependencies, are
recorded in the write-up and left alone. CI also runs `cargo audit` on every run and fails on
vulnerabilities (the `audit` job in `.forgejo/workflows/ci.yml`), so a pass normally finds nothing new
here.

## The brief (give this to every reviewer)

> You are one reviewer in a read-only bug scrub of NekoTerm, a native Rust terminal and SSH client.
> Snapshot: the detached worktree of `main` named in your prompt. Read only. Do NOT edit, build, run
> cargo, commit, or touch any other worktree. Use Read/Grep/Glob and read-only shell (cat, grep,
> sed -n, git log/blame). Read `CLAUDE.md` and the README of the crate you review first.
>
> **What to look for (in your assigned area only)**
> 1. Logic errors: wrong condition, off-by-one, wrong unit, inverted check, wrong variable,
>    mis-ordered steps.
> 2. Error handling that swallows or mislabels failures (`let _ =`, `.ok()`, `unwrap_or_default` on
>    results the user acts on; wrong error kind or message; success reported on failure).
> 3. Panics on reachable paths: unwrap/expect/indexing/slicing/arithmetic overflow/`as` truncation
>    on input from a server, file, user, or OS.
> 4. Concurrency: races, lock ordering, holding a std Mutex across `.await`, blocking calls on async
>    runtime threads or the UI thread, lost wakeups, unbounded channels fed by a remote party.
> 5. Resource and handle leaks: tasks never cancelled, child processes not reaped or killed, file
>    handles or temp files left, channels kept open.
> 6. Cancellation and timeout gaps: operations that can hang forever on a silent peer, a cancel that
>    leaves partial state.
> 7. Security: credential, key and passphrase handling (logs, Debug, errors, disk, zeroize), host key
>    verification, command/argument/path injection (remote file names, shell quoting, ProxyCommand,
>    container or kube names), path traversal on downloads and in-band transfers, escape-sequence
>    abuse (OSC 52 clipboard, OSC 8 links, title, reports that echo text back), unsafe blocks, update
>    signature and version checks, file permissions on secrets.
> 8. Protocol and parser edge cases: truncated, oversized or malformed input from a peer.
> 9. Windows pitfalls: path separators, case-insensitivity, reserved names (CON, NUL, `x:`, trailing
>    dot or space, ADS `::$DATA`), CRLF, handle inheritance, process quoting.
> 10. Data loss: transfers, remote-edit save-back, sync, overwrite without backup, partial writes that
>     are not atomic (write then rename), truncation before a successful write.
>
> **Out of scope (covered elsewhere; do not report)**
> - "Implicit state" findings (stale flags or caches, values written separately that must change
>   together, unrepresented lifecycle states): earlier audits cover them. Skip unless it is a
>   concrete crash, security or data-loss bug.
> - Dead code, unused dependencies, style, naming, refactor ideas, performance unless it is an
>   unbounded resource issue.
> - Formal modelling or TLA+.
> - Upstream code in `third_party/` (only the NekoTerm patches: `third_party/*/NEKOTERM.patch` and
>   lines marked "NekoTerm patch").
> - Test code (`#[cfg(test)]`, `tests/`, `*_tests.rs`) except where a test hides a real bug.
> - Known items: check `docs/status.md`, `docs/TRACKER.md` and `docs/tracker/*.md` for "known
>   limitation" or "not done" before reporting; if already tracked, say so.
>
> **Rules for each finding.** Only report what you read in the code. Trace the path: where the input
> comes from, which line fails, what the user sees. If you could not trace it fully, say "plausible"
> and what is missing. Prefer 5 real findings over 20 guesses. At most 15 findings.
>
> Format each finding exactly:
>
> ```
> ### <AREA>-<n>: <one-line title>
> - Severity: High | Medium | Low
> - Confidence: Confirmed (path traced end to end) | Plausible (say what is unverified)
> - Category: logic, error-handling, panic, concurrency, leak, timeout, security, parser, windows, data-loss
> - Location: path:line (and other relevant path:line)
> - Trigger: concrete input or sequence
> - Effect: what goes wrong for the user
> - Evidence: the key code lines quoted briefly (under 10 lines)
> - Fix idea: one or two sentences
> - Regression test: what failing test would show it
> ```
>
> The severity and confidence definitions are the ones in the previous section. End with a short
> "Areas read" list (files you actually read) and a "Not covered" list.

## Not covered

Each pass ends with the reviewers' "Not covered" lists, merged into the write-up. The next pass
takes them as its first scope, so coverage grows instead of repeating the same files.
