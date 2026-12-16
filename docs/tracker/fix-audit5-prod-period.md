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

Changed: the Production question records the lock-on period it is asked in (`FilesView::prod_period`)
and hands it through its answer to `begin_edit_download`, which drops the start (toast "Production
lock changed; retry the action.") when the lock is off or the period moved. `Msg::EditStarted`
carries that period too, and the session is marked confirmed only through
`dialogs::edit_start_confirmation_holds(confirmed, lock_on_now, period_then, period_now)`:
confirmed, the lock still on, and the period unchanged. Otherwise the session starts unconfirmed
and the existing hold logic asks again.

Tests: `edit_start_confirmation_holds` is a pure function, so
`dialogs::tests::edit_started_after_a_lock_off_on_is_not_confirmed` ran on Windows, but it tests
only the decision and cannot fail on the old code (it was written against a stub of the old rule).
The test that guards the behaviour is the gpui test `files::tests::edit_started_after_a_lock_off_on_is_not_confirmed`
(a current answer is kept and not held; a download spanning lock off/on is held and asked once; a
start answered for an old period begins no download). It is `cfg(not(windows))`: it was NOT run on
Windows, and not seen failing on the old code; CI on Linux runs it.

Not covered: the optional bump of the period when the lock identity changes without going off.

## Follow-ups

- Optionally bump `prod_period` when the lock's identity changes without going off.