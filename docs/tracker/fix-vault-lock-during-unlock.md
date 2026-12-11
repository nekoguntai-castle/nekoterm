# Vault: a lock during unlock is not lost; lock calls its observers itself; no spurious wipe or fire

- Session: Windows
- Branch: `fix/vault-lock-during-unlock`
- State: in review
- Started: 2026-12-11
- Replaces: new
- Follows: verify-secrets-lease-model.md
- PR: not opened yet

Three fixes from the gaps the secrets-lease model work found, approved by the owner.

1. `Vault::lock` counts every request (`LockState::lock_requests`, under the key slot's mutex).
   `Vault::unlock` reads the count before deriving the key and compares it, under the same mutex,
   before it stores the key; if a lock was requested meanwhile it returns `Error::VaultLocked` and
   the vault stays locked. The only app caller (`secrets_ui.rs`, the unlock dialog) maps
   `VaultLocked` back to the password prompt with a message instead of the dead-end "broken" state
   (`phase_after_submit_error`). Test: `a_lock_during_unlock_is_not_lost` (not ignored; a
   test-only hook, `vault::test_hook`, lands the lock after the derivation and before the key is
   stored, no timing). It failed before the fix (`unlock` returned `Ok`).
2. `Vault::lock` calls `LockState::deliver_all` (snapshot and run without the `pending` swap), so it
   returns only after the observers registered before its bump were called, even if another thread's
   `deliver` already swapped the flag. Loom test `lease_loom_lock_returns_only_after_the_observers_ran`
   is no longer ignored (it failed before).
3. `Leased::locked` and `LockWatch::locked` act only when their token is stale (`LockWatch` now holds
   its token). Loom test `lease_loom_current_token_is_not_told_stale_one_is` and unit test
   `an_observer_call_with_a_current_token_changes_nothing` (both failed before). TLC:
   `SecretsLeaseSpurious.cfg` and `SecretsLeaseSpuriousCell.cfg` now pass.

`specs/SecretsLease.tla` models the unlock window (`UBegin`, `UEnter`, `ConnUnlock`, `VLockNoKey`,
`ulk`) and `deliver_all` (`Vl2` goes to the snapshot), with new invariants `LockReturnsAfterObservers`
and `LockDuringUnlockNotLost`; mutants in the author's scratch folder, listed in `specs/README.md`.

Not covered: `Vault::init` and `change_master_password` do not use the lock-request counter
(`change_master_password` has its own `was_unlocked` guard). A once-only watch callback that another
thread took may still be running when `lock` returns. The unlock dialog change was not seen on screen.

## Follow-ups

- <none yet>
