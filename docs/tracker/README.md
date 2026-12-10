# Tracker item files

One file per branch, named after the branch with `/` written as `-`: `fix/tmux-close` is
`docs/tracker/fix-tmux-close.md`. Together with [`docs/TRACKER.md`](../TRACKER.md) these files
are the tracker: read both before starting work. A file here is newer than anything
`docs/TRACKER.md` says about the same item.

Why: every feature PR used to add or edit a row near the top of the In flight table in
`docs/TRACKER.md`. Two PRs doing that at the same time conflicted, and the merge queue then
dropped the second one, which needed a rebase and a full CI run again. PRs that each write
their own file no longer touch the same lines.

Rules:

- A feature PR adds or edits only its own item file, not `docs/TRACKER.md` and not another
  branch's file.
- Claim an item by adding its file (session and branch filled in) before or with the first
  commit. If the item already has a row in `docs/TRACKER.md` (Build order, Follow-ups, In flight,
  an rc table, anywhere), name that row on the `Replaces:` line; leave the row itself alone.
- A second branch for the same item gets its own file with a `Follows:` line naming the first.
- Change `State` in the same PR that changes the state (`in progress`, `in review`). A PR does
  not mark itself `merged`; the fold does that.
- Follow-ups found during the work go under "Follow-ups" in the same file.
- The fold (described in `docs/TRACKER.md`, "How to use this file") moves files of merged or
  abandoned work into `docs/TRACKER.md` and deletes them; it never deletes the file of an open PR.
  If your file was folded while your PR was open, add it again.

Template (copy into `docs/tracker/<branch>.md`):

```markdown
# <Item: what it does, in a few words>

- Session: <Windows | Linux | ...>
- Branch: `<branch>`
- State: in progress
- Started: <YYYY-MM-DD>
- Replaces: <section and row in docs/TRACKER.md, or "new">
- Follows: <earlier item file, or "none">
- PR: <number, once opened>

<Notes: what changed, how it was verified, what is not covered.>

## Follow-ups

- <none yet>
```
