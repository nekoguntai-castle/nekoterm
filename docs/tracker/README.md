# Tracker item files

One file per piece of work, named after its branch with `/` written as `-`:
`fix/tmux-close` is `docs/tracker/fix-tmux-close.md`. The file is the item's row in
[`docs/TRACKER.md`](../TRACKER.md): read both before starting work.

Why: every feature PR used to add or edit a row near the top of the In flight table in
`docs/TRACKER.md`. Two PRs doing that at the same time conflict, and the merge queue then
drops the second one, which needs a rebase and a full CI run again. Each PR writing only its
own file cannot conflict with another PR this way.

Rules:

- A feature PR adds or edits only its own item file here, not `docs/TRACKER.md`.
- Claim an item by adding its file (session and branch filled in) before or with the first commit.
- Change `State` in the same PR that changes the state. States are the ones listed in
  `docs/TRACKER.md` ("How to use this file").
- Follow-ups found during the work go under "Follow-ups" in the same file.
- Merged item files are folded into `docs/TRACKER.md` (Done, Follow-ups) and deleted by a
  separate PR at a quiet moment.

Template (copy into `docs/tracker/<branch>.md`):

```markdown
# <Item: what it does, in a few words>

- Session: <Windows | Linux | ...>
- Branch: `<branch>`
- State: in progress
- PR: <number, once opened>

<Notes: what changed, how it was verified, what is not covered.>

## Follow-ups

- <none yet>
```
