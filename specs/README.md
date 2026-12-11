# Specs

TLA+ models of NekoTerm parts where tasks, threads or processes race. `scripts/ci/tlc.sh` checks
every line of `models.txt` with TLC; the `formal` workflow runs it on pull requests that touch a
spec or a modelled module, and nightly.

A model is only as good as what it leaves in. Each spec's header says what it leaves out. A PR that
changes a modelled module either updates the spec (and the model-based test that mirrors it) in
the same PR, or says why the change is outside the model.

Run locally (Linux or macOS; needs curl and sha256sum, downloads a pinned JRE and tla2tools.jar
into `target/tlc-tools`): `scripts/ci/tlc.sh`, or `scripts/ci/tlc.sh SshPool` for one spec.
`TLC_JAVA=/path/to/java` uses a Java 11+ you already have.

## SshPool.tla: the shared SSH connection pool

Code: `crates/nekoterm-core/src/ssh/pool.rs`.

One share key, a few tasks that acquire (`acquire_or_connect`, and `register_if_epoch` as the
quick-connect path in `ssh_view.rs` uses it), clone, drop and detach leases, the pool-wide
operations (`evict`, `detach_all`, `close_all`), the network losing a transport and the loss
watcher. Every critical section under the pool lock is one step, and every await between them is
a separate step, so TLC tries every order in which tasks can reach the lock. `SshPool.cfg` (two
tasks) runs on pull requests, `SshPoolBig.cfg` (three tasks) nightly.

Assumptions: a leader's connect eventually ends, with a connection or an error (a password prompt
nobody answers keeps followers waiting, which is the intended behaviour); spawned disconnects run.

The model-based test `crates/nekoterm-core/src/ssh/pool/tests/model.rs` is the link to the code. It
drives the real pool (against an in-process SSH server) through random sequences of the same
actions and checks the same invariants through the public API after each one. It runs each
action to completion, plus one leader and follower pair at a time, so it covers far fewer
interleavings than TLC: the races between lock sections are checked only in the model.

Must never happen (invariants):

| Name | In plain words |
| --- | --- |
| `LeaseCountIsExact` | The lease count the pool records for a connection equals the number of leases that exist on it. |
| `LeaseHasRecord` | A lease on a pooled connection always has the pool's record behind it. |
| `IndexHoldsOnlyActive` | The connection the pool hands out for the key is one it still lends from (Active): no lease is lent from a detached, evicted or disconnected connection. |
| `NoPoliteDisconnectWhileLeased` | The pool never starts a polite disconnect of a connection somebody still leases (only `close_all` may). |
| `AtMostOnePoliteDisconnect` | The pool starts at most one polite disconnect per connection. |
| `IndexIsCurrentEpoch` | A connection started before `detach_all` or `close_all` never ends up in the index after it. |

Must eventually happen (liveness, smaller model in `SshPoolLive.cfg`):

| Name | In plain words |
| --- | --- |
| `NoLeak` | A pooled connection nobody leases any more is closed (no transport left running). |
| `FollowersFinish` | A task waiting behind another task's connect attempt stops waiting (it may then retry and wait again behind a new leader). |

## LogRotation.tla: session-log rotation against a second session

Code: `rotate()` and `open_session_file()` in `crates/nekoterm-core/src/log/mod.rs`.

| Name | In plain words |
| --- | --- |
| `RotationNeverStops` | A rotating log never stops because another session took its name. |
| `RotatedFileIsOwn` | A rotated file (`x.log.1`) belongs to the session whose log it was. |

`LogRotationOneProcess.cfg` (one process, per-folder lock) passes. `LogRotationTwoProcesses.cfg`
(two processes on one log folder) is expected to fail `RotationNeverStops`: process B checks for
rotated siblings, process A moves `x.log` aside, B creates `x.log`, and A's `create_new(x.log)`
fails, so A's log stops. Known and documented in `log/mod.rs`; its line in `models.txt` says
`fail:RotationNeverStops` until a fix flips it to `pass`. Not modelled: a second process that
appends to the planned name without `unique`.

## SecretsLease.tla: the lock generation and the leases on decrypted secrets

Code: `crates/nekoterm-store/src/lease.rs` (`LockState`, `LockToken`, `Leased`, `LockWatch`,
`Store::lease`, `Store::watch_lock`), the `with_conn` / `with_tx*` wrappers in `store.rs`, and
`Vault::lock`, `unlock`, `clear_if` and `key_on` in `vault.rs`.

Two tasks, one vault key, one connection mutex, and per task one lease cell and one lock watch.
A task takes a token, decrypts (needs the key), leases the value (the cell is registered, then
checked once more), reads a lease with `with` (any task may read any lease), releases it, registers
a watch (register, then call it at once if the token is already stale) and drops it. A task runs
`Vault::lock` (count the lock request and take the key, `generation.fetch_add`, `pending.store`, then `deliver_all`, which takes the snapshot without looking at `pending`), `Vault::unlock` (a lock requested
between its start and the moment it would store the key makes it store nothing), or a
connection call (`with_conn` and friends) in which it can notice that another handle re-keyed
the vault (`clear_if`, then `bump_changed`: `fetch_add`, `changed_at.store`, `pending.store`) or
unlock; when the connection is released the task calls `deliver` (`pending.swap`, then the
snapshot of the observers, then each observer, one step each). Each critical section under a
mutex is one step; each separate atomic operation is a step of its own. The environment re-keys the
vault from another handle. `SecretsLease.cfg` (one lock, no unlock, leases and watches with release and drop; 6 s) and `SecretsLeaseUnlock.cfg`
(unlocks, leases only; 2 s) run on pull requests with the two liveness configs and the two `Spurious` configs (about 30 s together);
`SecretsLeaseTwoLocks.cfg` (MaxGen 2, unlocks and watches, no churn or leases; 9 s) also runs on pull requests; `SecretsLeaseBig.cfg` (two locks with an unlock between, leases only; about 2 min) and `SecretsLeaseBigWatches.cfg` (the same with leases and watches, no churn; about 6 min) run nightly. Unlocks multiply the state count, so they are off in the configs
that do not look at them. Which mutants each config kills: `SecretsLease.cfg` m1, m2, m5, m6, m8, m9, m10; `SecretsLeaseUnlock.cfg` m3, m4, m12, m16-m19;
the liveness configs m8L, m9L, m11L; the `Spurious` configs m15 (watch) and m14 (lease); `SecretsLeaseTwoLocks.cfg` m7 and m13 (they need two key drops).

Must never happen (invariants):

| Name | In plain words |
| --- | --- |
| `WithNeverStale` | `Leased::with` never gives back a value once the generation has moved past the lease's token. |
| `NoObserverWhileConnHeld` | A thread never calls a lock observer (a lease wipe or a watch callback) while it holds the connection mutex, so a watch may use the store. |
| `UnlockNeverRevives` | A lease that answered "no value" never answers with a value later, whatever unlocks happen. |
| `GenerationOnlyGrows` | The generation never goes down (an unlock never gives an old generation back). |
| `WatchFiresAtMostOnce` | A watch callback runs at most once. |
| `ChangedAtNeverAhead` | `changed_at` is never ahead of the generation, so `lost_to_another_handle` is never true of a current token. |
| `NoLostDelivery` | When no task is in the middle of anything, no registered lease still holds a value of an old generation and no registered watch is still armed on an old generation: every lock reached every observer. |
| `LockReturnsAfterObservers` | When a `Vault::lock` that took the key returns, every lease registered before its bump holds no value and every such watch has fired (it does not depend on another thread's `deliver`). A concurrent second `lock` finds no key, bumps nothing and returns at once; that call is outside the guarantee. |
| `LockDuringUnlockNotLost` | An unlock never stores its key if a `Vault::lock` was called (key held or not) after its first statement. The check is on a ghost (`lkd`, set by every lock step) that is independent of the mechanism (the counter `lockReq`, the snapshot `usnap`, compared in `ConnUnlock`), so a wrong snapshot point or compare shows up. |
| `ConnIsExclusive` | Model sanity: one task at a time holds the connection mutex. |

What these checks can and cannot catch. Five invariants are definitional: they cannot fail unless
the definition of an action changes (`GenerationOnlyGrows`, `ChangedAtNeverAhead`,
`WatchFiresAtMostOnce`, `NoObserverWhileConnHeld`, `ConnIsExclusive`; each is true because the
action that writes the variable is written that way). `WithNeverStale` and `UnlockNeverRevives`
restate what `CellWith` and `Mk` do, so they hold by construction of those two actions. They
guard the spec against a later edit and tie the model to the Rust test, nothing more. The checks
that test interactions between threads are `NoLostDelivery` and the two liveness properties
(`LockWipesLeases`, `WatchesFire`): they depend on the order of `pending`, the snapshot, the
final check after registering and the delivery steps.

To show that each property can fail, the spec was mutated by hand (the mutants are in the
author's scratch folder, not in the repository) and TLC run on each:

| Mutant (one change to the spec) | TLC reports |
| --- | --- |
| `with` does not compare the token with the generation | `WithNeverStale` |
| `deliver` runs observers inside the connection mutex | `NoObserverWhileConnHeld` |
| unlock gives the old generation back | `GenerationOnlyGrows` (and `WithNeverStale` when only the lease is stale) |
| a "no value" cell answers with a value again | `UnlockNeverRevives` |
| a watch callback runs twice | `WatchFiresAtMostOnce` |
| `changed_at` stored before the `fetch_add` | `ChangedAtNeverAhead` |
| `pending` cleared after the snapshot | `NoLostDelivery` |
| lease or watch without the final check after registering | `NoLostDelivery`; `LockWipesLeases` / `WatchesFire` in the liveness configs |
| `Vault::lock` does not call `deliver` | `NoLostDelivery` |
| `deliver` never runs the observers | `LockWipesLeases` (liveness config) |
| `unlock` stores its key although a lock was requested meanwhile | `LockDuringUnlockNotLost` |
| `lock` counts no request when it finds no key | `LockDuringUnlockNotLost` |
| `unlock` takes its snapshot after the first `with_conn` (which can wait) | `LockDuringUnlockNotLost` |
| `unlock` takes its snapshot after the key derivation | `LockDuringUnlockNotLost` |
| `unlock` compares the count and stores the key as two steps (outside the slot mutex) | `LockDuringUnlockNotLost` |
| `Vault::lock` goes through the shared `pending` swap again | `LockReturnsAfterObservers` |
| `Leased::locked` / `LockWatch::locked` act on a current token | `CellWipedOnlyAfterItsLock` / `WatchFiresOnlyAfterItsLock` |

Must eventually happen (liveness; `SecretsLeaseLive.cfg` checks the first, `SecretsLeaseLiveWatches.cfg` the second, each with one lock, tasks that only lease or only watch, no release or drop and no symmetry, because TLC needs over twelve minutes for the temporal check of the whole model):

| Name | In plain words |
| --- | --- |
| `LockWipesLeases` | After a lock, a registered lease that still holds a value of an old generation is wiped. |
| `WatchesFire` | After a lock, a registered watch armed on an old generation fires. |

`SecretsLeaseSpurious.cfg` (`WatchFiresOnlyAfterItsLock`) and `SecretsLeaseSpuriousCell.cfg` (`CellWipedOnlyAfterItsLock`) pass: a watch or lease registered after a `bump` but before the delivery snapshot has a current token, and `LockWatch::locked` / `Leased::locked` now act only when the token is stale, so that earlier lock's delivery leaves it alone (before, it fired or wiped it: on the safe side, but not what the module doc says). A stale one is still told (the liveness configs). The two invariants are checked in their own configs because the main ones do not name them.

Assumptions and what is left out: a thread in the middle of an operation finishes it (fairness);
starting an operation, re-keying and dropping a watch or lease are free choices; the value in a
lease is only "there or not" (no `Drop` order, no zeroising); one lease and one watch per task, so
the registered set is at most four; `Vault::reset` and `change_master_password` call `bump` inside
a transaction like the notice path does (without `changed_at`) and are not modelled
separately; the idle lock calls `Vault::lock`; a lease or watch dropped after `deliver` took its
snapshot is not modelled (the snapshot keeps it alive, so in the code its callback still runs
once); `with` is one step (the check and the read happen under the cell's mutex; the generation
may move while the caller's closure runs, which is outside the guarantee). `Vault::lock` takes no
connection mutex, so it can run observers while another thread holds the connection: the
invariant is per thread, which is what matters (the observer's own store call would deadlock
only on its own thread's guard). Between `Vault::lock` taking the key and its `fetch_add`, a
`with` on a lease of the old generation still answers (the key is already gone, the generation has
not moved yet): the guarantee is about the generation, not the key.

Fixed since the pilot (`fix/vault-lock-during-unlock`): a `Vault::lock` that returned before any observer ran (it now calls `deliver_all`, which does not depend on the `pending` flag another thread may have swapped; the spec shows it as `LockReturnsAfterObservers`), and a `lock` that landed while `unlock` derived its key being lost (`lock` counts every request under the key slot's mutex, `unlock` compares the count before it stores the key and otherwise fails with `Error::VaultLocked`; the spec shows it as `LockDuringUnlockNotLost`; the snapshot is read as the first statement of `unlock`, before the first `with_conn`, which can wait; the key derivation itself is not a step: a lock may land anywhere after the snapshot. The spec models `unlock` only. `init` and `change_master_password` use the same counter in the Rust code (a lock requested meanwhile leaves the vault locked; a password change on a vault that was locked at its start, or unlocked with the old password meanwhile, also ends locked; `Vault::change_master_password_unlocked` tells the caller which) and are covered by Rust tests only, in `lease/tests/model.rs`.

Not modelled / known gaps:

* A once-only callback (a watch) that another thread has already taken may still be running on that thread when `Vault::lock` returns: `lock` guarantees every observer was *called*, not that every callback finished.
* The guarantee in `LockReturnsAfterObservers` is for the `lock` call that took the key. A second `lock` that runs at the same time finds no key, bumps nothing and returns at once, possibly before the first has finished delivering.
* `Vault::lock` that finds no key (another thread already dropped it) does not call the observers itself: that thread delivers after its transaction. `init` and `change_master_password` are not in the spec (see above).

The model-based test `crates/nekoterm-store/src/lease/tests/model.rs` is the link to the code. It
drives the real store (two handles on one database file, the weak key-derivation settings, no
keychain) with three threads that run random actions in rounds (lease, use, release, watch,
drop a watch, store calls, lock, unlock, re-key from the other handle), checks the first six
invariants as they happen, and `NoLostDelivery` and the watch half of the liveness properties when
the threads of a round have all stopped. The random choices of each thread follow the sequence
number; the thread schedule does not. `NEKOTERM_LEASE_MODEL_SEED=<n>` replays one sequence,
`NEKOTERM_LEASE_MODEL_CASES=<n>` sets how many (default 40).

### Loom: the same properties on the code, every interleaving

`crates/nekoterm-store/src/lease_loom_tests.rs` runs the real `LockState`, `Leased` and `LockWatch`
code under [loom](https://github.com/tokio-rs/loom) (0.7, a test-only dependency built only with
`--cfg nekoterm_loom`). A small shim at the top of `lease.rs` swaps `std`'s atomics and `Mutex` for loom's
under `cfg(nekoterm_loom)`; the normal build is unchanged. Loom runs each test body under every thread
interleaving (up to a preemption bound), so unlike the randomized test it cannot miss a schedule
within the bound. No `Store` is involved (SQLite cannot run under loom): the tests call `bump`,
`bump_changed`, `deliver` and the `lease` / `watch_lock` bodies directly.

Checked: `Leased::with` answers `None` when it begins after a lock returned, and a lease stays dead
(no revival); a lease taken during a lock is wiped by the observer call itself, not only at the next
use; a stale lease is wiped and a stale watch fires exactly once after `bump` + `deliver`, including a
watch registered while the lock lands; with two threads locking at once, every observer registered
before has run once both returned (the guaranteed part of `NoLostDelivery`); a watch never fires
twice (two `deliver`s and the immediate fire of `watch_lock` race for it); `lost_to_another_handle`
is never true of a current token. The former gap (a) is the test
`lease_loom_lock_returns_only_after_the_observers_ran` (another thread drops the key through a transaction and delivers through the flag; the `lock` that took the key later returns only after the observer ran), and `lease_loom_current_token_is_not_told_stale_one_is` checks that a current token is left alone and a stale one told. Both failed before the fix (reverting `deliver_all` to `deliver`, and the token checks, makes loom report them).

Run (own target directory recommended):

```
RUSTFLAGS="--cfg nekoterm_loom" cargo test -p nekoterm-store --lib --release lease_loom -- --nocapture
```

The preemption bound is 6 (`LOOM_MAX_PREEMPTIONS` overrides it); the eight tests explore up to about 7,400
interleavings each and finish in about a second after the build. Only `--lib` works under `--cfg nekoterm_loom` (the cfg is `nekoterm_loom`, not `loom`, so other crates that react to `cfg(loom)` build normally; loom is a dev-dependency, so the plain library build and `--all-targets` do not compile with the flag). CI runs them in the `loom` job of
`.forgejo/workflows/formal.yml`.
