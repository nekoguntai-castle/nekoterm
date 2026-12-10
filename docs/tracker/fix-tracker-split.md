# Tracker: one file per item, so tracker rows stop conflicting in the merge queue

- Session: Windows
- Branch: `fix/tracker-split`
- State: in review

Measured over 2026-12-02 to 2026-12-09: 15 of 25 removals from the merge queue were merge
conflicts. For 12 of them the conflicting files could be worked out, and `docs/TRACKER.md` was
one of them every time (the only one for 5). It changed in 65 of the 122 commits on `main`
since 2026-12-05.

A `merge=union` attribute on `docs/TRACKER.md` was tried first and dropped: `git merge-tree`
in a bare repository (what the server merges in) ignores the attribute unless the server sets
`attr.tree`, and server settings are out of scope here. With per-item files, conflicts go away
in the repository itself, whatever the server does.

Changed: `docs/tracker/README.md` (rules and template), "How to use this file" and the In
flight heading in `docs/TRACKER.md`, the tracker sentence in `CLAUDE.md`, one line in
`docs/handover-linux.md`.

## Follow-ups

- Fold the item files of merged work into `docs/TRACKER.md` at a quiet moment.
