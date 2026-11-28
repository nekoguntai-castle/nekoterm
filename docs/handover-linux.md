# Handover from the Linux session

Written 2026-11-28 by the Linux coordinating session, for the session that carries on from the Windows machine. The owner is moving all development there. Everything the Linux session knew that is not elsewhere in the repository is on this page. `docs/TRACKER.md` stays the place for what is done and what comes next.

## Branches the Linux session left open

The state of each when this page was written. Check the branch and its pull request before relying on a line here.

| Branch | State | To finish |
|---|---|---|
| `feat/quick-commands` (PR 56) | Built, reviewed once, fixed, verified. CI failed once on an unrelated telnet test (fixed in the branch); waiting on the new run | Merge when CI is green |
| `feat/auto-update` | Built and pushed. Reviewed once. The fix round was in progress | See "Auto-update: the fix round" below, then verify, open the PR, merge |
| `feat/zoom-indicator` | Being built (a marker on the tab and a "Zoomed, 1 of N" chip in the pane). May have no commits | Finish or rebuild from the brief below, verify, PR |
| `ci/e2e-in-ci` | Being built: every `scripts/e2e*.sh` in CI | See "End-to-end scripts in CI" below |

Nothing else of the Linux session is unmerged. Its scratch files and helper scripts were temporary and are not needed.

## How a feature was taken to merge

The owner's rules are in `CLAUDE.md`. In practice each feature went through these steps, and skipping one cost time every time it was tried:

1. A build agent (a cheaper model) gets a brief that states the rules the design must follow, the tests that must exist, the gates to run, and what to put in its report. It pushes to the feature branch and does not open a pull request.
2. The coordinating session checks out the branch, merges `main`, and reruns everything itself: format, release build, clippy with `-D warnings`, the whole test suite with the fixtures up, the feature's end-to-end script twice, the neighbouring scripts once, and the Windows cross-compile. A build agent's "all passing" was wrong often enough that this was never skipped.
3. One independent reviewer (a stronger model, read-only, its own worktree) gets the diff and a required section on implicit state bugs. Every feature so far came back with at least one blocker.
4. One fix round by a build agent. The brief states a rule that removes the cause, not a list of patches. Each fix has a regression test that was shown to fail without the fix.
5. The coordinating session verifies again, opens the pull request, waits for CI, merges when it is green and merges cleanly with `main`, then looks at CI on `main`.

Things that went wrong and are worth knowing:

- Two jobs in one worktree corrupt each other's build. One worktree per job.
- A test or script that passes once under no load proves little for timing. Run the feature script several times with other work running.
- When a merge with `main` conflicts in `actions.rs`, it is usually two features taking the same action number (`VARIANTS` and the index match). Renumber the later one.
- `docs/TRACKER.md` conflicts on every merge. Keep both sides and move the feature's row to Done.
- Forgejo CI logs can be read through the API: `GET /api/v1/repos/{owner}/{repo}/actions/runs?limit=N` gives the real run ids (the number in the web address is not the id), `/actions/runs/{id}/jobs` lists the jobs, `/actions/jobs/{job_id}/logs` returns the text.

## End-to-end scripts in CI

Until now the `scripts/e2e*.sh` scripts were run by hand on Linux before each pull request. CI ran only `scripts/selftest.sh`. The Windows machine cannot run them (they need Xvfb and the container fixtures), so branch `ci/e2e-in-ci` moves them into CI. If that branch is not merged when you read this, it is the first thing to finish: without it, a change to the app is covered only by unit tests and the self-test.

What the job has to solve: the GUI needs the Debian 13 container (the runner's Ubuntu 22.04 image draws black screenshots, see the `selftest` job), the fixtures need the `docker-socket` runner, and the fixture-using scripts need both at once. Fixture names must come from `scripts/ci/fixture-id.sh`, because runs share a host. A flaky script is fixed by waiting for a condition, never by weakening a check.

Until it is merged, WSL2 on the Windows machine is the fallback for running a script by hand. That was not tried.

## Auto-update: the fix round

Owner decisions (2026-11-27): releases are published on the GitHub mirror by `.github/workflows/release.yml` on a tag; every release file has a minisign signature whose trusted comment is exactly `file:<asset name> version:<X.Y.Z>`; the public key (id `EA8BA53E8E3CAB99`) is built into the app; the app checks at start and daily, shows a notice, and downloads and installs only on a click.

The review found no way to install an unsigned or wrong-version file. It found the items below. Check each against the branch; fix what is still open, each with a test shown to fail without the fix.

1. **Test hooks can reach a normal binary.** `cargo build --workspace --all-targets` produced a `nekoterm` with the update test hooks on, through the self dev-dependency in `crates/nekoterm-core/Cargo.toml`. Remove it; give the hook tests `required-features`; run them with the feature in their own target directory, in CI too; let CI assert that `nekoterm --version` built the documented way does not say "test hooks". `Config::for_test` should allow plain http and other hosts for loopback only.
2. **A linked `updates` folder is followed.** Start-up cleaning listed through a symbolic link and deleted the target's contents. Use `symlink_metadata`; a link is removed itself and never listed or written through.
3. **A failed installer start leaves the app half shut down.** The install must be one tracked state: check the verified file and the start guard before shutting anything down; set the 70 s guard only after a successful spawn; write the pending-version row just before the spawn and remove it if the spawn fails; on failure drop the file, go back to idle, tell the user, and finish quitting.
4. **Cancel is ignored after the last byte.** Check the cancel flag after verification and before the rename, and again in the app when the download reports done.
5. **A version that is not `X.Y.Z` is read as 0.0.0.** It must disable updating instead.
6. An install-quit must always ask when a session is live, whatever "confirm on close" says. A download that finishes after the dialog was closed must not quit by itself; it becomes "ready to install".
7. Windows: rename first, then verify through a handle opened with read sharing only and held until the installer starts; or say less in the comments.
8. One deadline across redirect hops for the lookup; document the real download timeouts.
9. More invisible characters in the release-notes filter (U+00AD, U+034F, U+115F, U+1160, U+3164, U+FFA0); bound runs of combining marks.
10. Tests that prove less than their name: larger than declared; Content-Length mismatch; oversized JSON by declared length; the redirect cap being exactly 5; a wrong trusted comment refused before the installer is requested; the signature size bound.
11. Found against the real GitHub: `releases/latest` answers 404 when no release is published. That must be "no update", not an error.
12. From the Windows side: an installed copy is one where `HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\NekoTerm` exists, its `InstallLocation` is the folder of the running exe, and `install-manifest.txt` is in that folder. The update command is `NekoTerm-Setup-<v>-<arch>.exe /S /dir=<InstallLocation> /waitpid=<pid> /relaunch`. The setting `check_updates` needs its description and stays not portable.

Not run by anyone yet: the Windows install path, a real upgrade from one release to the next, proxies. The real lookup against GitHub was run from Linux and the TLS connection through the OS certificate store works.

## Zoom indicator: the brief

While a tab is zoomed, show a marker on the tab and a small chip in the zoomed pane reading "Zoomed, 1 of N"; clicking the chip unzooms through the same code path as the action. The indicator is computed from the workspace's zoom state and pane count when drawing, with no flag of its own. Tests from the model: not zoomed; zoomed with two and three panes; the zoomed pane closed; the others closed down to one (the tab must not stay marked zoomed); a second tab unaffected. Extend `scripts/e2e-panes.sh`.

## Decisions waiting on the owner

- Sync: where the data lives. Not started.
- Whether a named profile may choose the local shell. Both sessions recommended: not in the first version.
- Microsoft Authenticode signing of the Windows files.

## Agreed with the Windows session and not yet built

- Named profiles (`docs/profiles-proposal.md`): the store migration, the `Profile` type, the life-cycle rules and the resolver were to be written by the Linux session as a pull request with no UI. That work was not started. Quick commands is schema 6, so profiles are migration 7. Before writing it, check whether the bookmark fingerprint (confirmed key bindings, X11 trust) changes when `TerminalOverrides` is folded into `overrides`; if it does, say in the document that every confirmation is asked again once.

## Where the release signing key is

The private key is the GitHub Actions secret `NEKOTERM_RELEASE_SIGNING_KEY` on the mirror. The owner holds the only other copy. If both are lost, installed copies can no longer be updated: never generate a new key over the old one.
