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
`Vault::lock` (take the key, `generation.fetch_add`, `pending.store`, then `deliver`), or a
connection call (`with_conn` and friends) in which it can notice that another handle re-keyed
the vault (`clear_if`, then `bump_changed`: `fetch_add`, `changed_at.store`, `pending.store`) or
unlock; when the connection is released the task calls `deliver` (`pending.swap`, then the
snapshot of the observers, then each observer, one step each). Each critical section under a
mutex is one step; each separate atomic operation is a step of its own. The environment re-keys the
vault from another handle. `SecretsLease.cfg` (one lock, two tasks) runs on pull requests,
`SecretsLeaseBig.cfg` (two locks, so a lock, an unlock and a second lock) nightly.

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

Must eventually happen (liveness; `SecretsLeaseLive.cfg` checks the first, `SecretsLeaseLiveWatches.cfg` the second, each with one lock, tasks that only lease or only watch, no release or drop and no symmetry, because TLC needs over twelve minutes for the temporal check of the whole model):

| Name | In plain words |
| --- | --- |
| `LockWipesLeases` | After a lock, a registered lease that still holds a value of an old generation is wiped. |
| `WatchesFire` | After a lock, a registered watch armed on an old generation fires. |

Known and harmless, expected to fail in `SecretsLeaseSpurious.cfg` (its line in `models.txt` says
`fail:WatchFiresOnlyAfterItsLock`): `WatchFiresOnlyAfterItsLock` says that a watch fires only for a
lock after its token was taken. It does not hold: `bump` sets `pending` before `deliver` takes its
snapshot, so a watch registered in between (on an already locked vault, with the new generation as
its token) is told about the lock that came before it. The same holds for a lease, which is then
wiped although its token is current (`Leased::locked` ignores the token, like `LockWatch::locked`),
pinned by `SecretsLeaseSpuriousCell.cfg` (`fail:CellWipedOnlyAfterItsLock`). Both errors are on the safe side (a spurious cancel or wipe,
never a missed one).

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

Not modelled / known gaps:

* A single `pending` flag. If another thread's `deliver` already swapped it to false, a
  `Vault::lock` (vault.rs:317-322) can return before any observer ran: the other thread is still
  between its swap and its snapshot. Safety still holds, because `Leased::with` compares the token
  with the generation itself, but the module doc's "the lock itself calls the observers" is not
  strictly true. The spec has the same flag, so it shows this behaviour (a lease stays held for a
  while after a lock) but does not call it out.
* A `Vault::lock` that lands while `unlock` derives its key (vault.rs:292-313) does nothing: no key
  is held yet, so `had` is false and the generation does not move. Then `unlock` caches the key and
  the vault is unlocked, so the lock is lost. The model cannot express it: `VLock` needs a held key
  and `ConnUnlock` is one atomic step (the derivation is not a step). The test
  `a_lock_during_unlock_is_not_lost` in `lease/tests/model.rs` fails against the real code (a costly KDF stored in the vault row makes the derivation long, and the lock lands in its middle); it is
  `#[ignore]`d until a follow-up decides what the behaviour should be.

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
is never true of a current token. Known gap (a) is the `#[ignore]`d test
`lease_loom_lock_returns_only_after_the_observers_ran`: `--ignored` shows loom finding the
interleaving where `lock` returns before any observer ran.

Run (own target directory recommended):

```
RUSTFLAGS="--cfg nekoterm_loom" cargo test -p nekoterm-store --lib --release lease_loom -- --nocapture
```

The preemption bound is 6 (`LOOM_MAX_PREEMPTIONS` overrides it); the six tests explore 26 to 2,994
interleavings each and finish in about a second after the build. Only `--lib` works under `--cfg nekoterm_loom` (the cfg is `nekoterm_loom`, not `loom`, so other crates that react to `cfg(loom)` build normally; loom is a dev-dependency, so the plain library build and `--all-targets` do not compile with the flag). CI runs them in the `loom` job of
`.forgejo/workflows/formal.yml`.
