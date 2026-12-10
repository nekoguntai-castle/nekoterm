# End-to-end scripts: wait on real conditions where CI kept failing

- Session: Windows
- Branch: `fix/flaky-e2e`
- State: in review
- Started: 2026-12-09
- Replaces: new
- Follows: none

Scripts that failed on several unrelated PRs between 2026-12-05 and 2026-12-09 (from the CI logs):
e2e-sftp-browser (5 failures, a trace line printed on only one of two racing paths), e2e-quick-commands
(asynchronously loaded list, clicks after fixed sleeps), e2e-bindings (the question's Tab grace counted
from the key press), e2e-focus, e2e-ssh, e2e-panes, e2e-batch (fixed sleeps before checks). The scripts
now wait on test-hooks-only `E2E_EVENT` lines (`modals n=`, `quick_list n=`, `quick_editor_open`,
`quick_saved`) or on the state they check. About half of all e2e failures in that week were "Failed to
initialize X11 client", which main fixed on 2026-12-09 (Xvfb `-noreset`); none is in this change.

Verified: fmt, clippy (with and without `test-hooks`), `bash -n`, `e2e-run.sh check`. The scripts only
run on Linux CI; this PR's CI run is the first real run. Independent review: no blocking finding; its
two stale-event points in e2e-bindings and the count-bounded `until_ok` are fixed.

## Follow-ups

- "holding the chord for 2 s is one run (5, want 4)" in e2e-quick-commands (2 failures): a key-repeat
  release/press pair taken as a new press under load. Raising `KeyRepeat::BOUNCE` from 100 to 200 ms
  would likely fix it but changes what users get (a same-chord double tap under 200 ms); left for the owner.
- Split e2e-sftp-browser (176 s, the long pole of group ssh-2).
