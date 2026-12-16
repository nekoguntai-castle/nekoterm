# Implicit-state audit 5 item 1: auto-sync pauses for review

- Session: Windows
- Branch: `fix/audit5-autosync-review`
- State: in review
- Started: 2026-12-16
- Replaces: new
- Follows: none
- PR: (to be filled in)

Finding D1. Unattended auto-sync applied any plan without conflicts, including plans the manual
Sync dialog gates (`SyncPlan::is_dangerous`: deletions here, risk warnings) and the very first
look at a sync file this computer had no baseline for.

Changed: `AutoDecision::NeedsReview { deletes, risks, first_run, remote_revision }`, returned by
`decide_auto_apply` when the plan is dangerous or the remote file exists and `baseline_revision == 0`
(after the conflict and up-to-date checks). `window_hub` handles it like a conflict (no apply,
completion recorded in order, one toast per revision with the "Open Sync" action, new
`AutoSyncState::NeedsReview` shown as a "Needs review" badge and a Settings status line).

Tests (`sync_auto::tests`): `auto_sync_pauses_for_delete_local_and_risk_warnings`,
`first_run_on_a_new_path_never_applies_unattended`; two older tests that expected `Apply` for a
first pull now expect `NeedsReview`. All are pure store tests and run on Windows.

Not covered: the `finish_auto_sync_run` arm and toast are not exercised by a test (they need a
gpui app); no gpui test was added.

## Follow-ups

- Audit 5 item 8 (D2, D6, D7, D9) reworks the same status model; the NeedsReview state should be
  folded into it there.

Review fixes: the pause also reports this computer's own pending pushes (`pushes`, "N changes
here not sent yet") and docs/usage.md says they wait too. The first-run wording is "has no sync
record for this file yet". `UpToDate` is still checked before the first-run test on purpose: a
first run whose data already matches on both sides has nothing to apply, and pausing it would
repeat on every poll. A local-only edit with a baseline is pinned to `Apply`. The pull test is
renamed (`a_pull_applied_by_hand_...`): it is a store-level property of a pull applied by hand.
