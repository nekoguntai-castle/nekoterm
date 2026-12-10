# Tracker: one file per item, so tracker rows stop conflicting in the merge queue

- Session: Windows
- Branch: `fix/tracker-split`
- State: in review
- Started: 2026-12-09
- Replaces: new
- Follows: none

Measured from the merge queue's comments, 2026-12-02 to 2026-12-09: 15 of 25 removals from
the queue were merge conflicts. For 12 of the 15 the files shared with the PRs merged just
before could be worked out; `docs/TRACKER.md` was among them in all 12 and the only shared file
in 5. (Separately, as a base rate: it changed in 65 of the 122 commits on `main` since
2026-12-05.)

A `merge=union` attribute on `docs/TRACKER.md` was tried first and dropped: `git merge-tree`
in a bare repository (what the server merges in) ignores the attribute unless the server sets
`attr.tree`, and server settings are out of scope here. Per-item files avoid the cause instead:
PRs no longer touch the same lines.

Changed: `docs/tracker/README.md` (rules and template), "How to use this file" and the In
flight heading in `docs/TRACKER.md`, the tracker sentence in `CLAUDE.md`, a pointer in
`README.md` and `docs/status.md`, one line in `docs/handover-linux.md`. Reviewed by an
independent read-only agent; its findings (rows outside In flight, claims shown in two places,
who folds and when, file naming for a second branch, overclaimed wording) are addressed.

## Follow-ups

- First fold, by the coordinating session, once more than ten item files exist.
