# Formal verification phase 2: secrets lock generation and leases

- Session: Windows
- Branch: `verify/secrets-lease-model`
- State: in review
- Started: 2026-12-10
- Replaces: new
- Follows: `verify-pool-tla-pilot.md`

TLA+ model `specs/SecretsLease.tla` (TLC: safety on pull requests, a bigger model nightly, two
liveness configs), a randomized multi-threaded model test of the real store and vault
(`crates/nekoterm-store/src/lease/tests/model.rs`) and loom tests of the lock generation, leases and
watches (`lease_loom_tests.rs`, a `formal` workflow job). The only product change is a cfg(loom)
import shim in `lease.rs`; the normal build uses the same std types as before.

## Follow-ups

- A lock requested while `unlock` is deriving the key is lost: the vault ends up unlocked
  (`a_lock_during_unlock_is_not_lost`, ignored, fails today).
- `Vault::lock` can return before any observer ran when another thread's `deliver` already took
  the pending flag (loom test `lease_loom_lock_returns_only_after_the_observers_ran`, ignored). Safety
  holds through the check in `with`; the module doc overstates it.
- A watch or lease registered between a lock's bump and its deliver is fired or wiped although its
  token is current (`fail:` lines in `specs/models.txt`). Harmless but spurious: a fresh password can
  be wiped right after an unlock.
