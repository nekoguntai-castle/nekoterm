# Implicit-state audit 5 item 4: Production confirmation tied to its lock-on period

- Session: Windows
- Branch: `fix/audit5-prod-period`
- State: in review
- Started: 2026-12-16
- Replaces: new
- Follows: none
- PR: (set when opened)

Finding A4. A Files edit started with the Production confirmation ("Edit on Production?") marked
its session confirmed when the download ended, without checking that the confirmation still
belonged to the lock-on period it was given in. A download that spanned the lock going off and on
again therefore produced a confirmed session, and its uploads were not held.

Changed: `Msg::EditStarted` carries `prod_period` (the `FilesView::prod_period` seen when the
download started, which is when the user had just confirmed). The session is marked confirmed only
through `dialogs::edit_start_confirmation_holds(confirmed, lock_on_now, period_then, period_now)`:
confirmed, the lock still on, and the period unchanged. Otherwise the session starts unconfirmed
and the existing hold logic asks again.

Tests (run on Windows): `edit_started_after_a_lock_off_on_is_not_confirmed` (the pure decision;
failed before the fix at the lock-off-on case).

Not covered: no gpui test drives `Msg::EditStarted` through a `FilesView` (the decision is the
pure function above, called from the one message arm); the optional bump of the period when the
lock identity changes (lock on for another host) was not done.

## Follow-ups

- Optionally bump `prod_period` when the lock's identity changes without going off.
