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

Code: `crates/nekoterm-core/src/ssh/pool.rs`. Model-based test of the real code:
`crates/nekoterm-core/src/ssh/pool_model_tests.rs`.

One share key, a few tasks that acquire, clone, drop and detach leases, and the pool-wide
operations (`evict`, `detach_all`, `close_all`), the network losing a transport and the loss
watcher. Every critical section under the pool lock is one step, and every await between them is
a separate step, so TLC tries every order in which tasks can reach the lock.

Must never happen (invariants):

| Name | In plain words |
| --- | --- |
| `LeaseCountIsExact` | The lease count the pool records for a connection equals the number of leases that exist on it. |
| `LeaseHasRecord` | A lease on a pooled connection always has the pool's record behind it. |
| `IndexHoldsOnlyActive` | The connection the pool hands out for the key is one it still lends from (Active). |
| `NeverLendFromNonActive` | No lease is handed out from a connection that was detached, evicted or disconnected. |
| `NoPoliteDisconnectWhileLeased` | The pool never starts a polite disconnect of a connection somebody still leases (only `close_all` may). |
| `AtMostOnePoliteDisconnect` | The pool starts at most one polite disconnect per connection. |
| `IndexIsCurrentEpoch` | A connection started before `detach_all` or `close_all` never ends up in the index after it. |

Must eventually happen (liveness, smaller model in `SshPoolLive.cfg`):

| Name | In plain words |
| --- | --- |
| `NoLeak` | A pooled connection nobody leases any more is closed (no transport left running). |
| `FollowersFinish` | A task waiting behind another task's connect attempt stops waiting. |

## LogRotation.tla: session-log rotation against a second session

Code: `rotate()` and `open_session_file()` in `crates/nekoterm-core/src/log/mod.rs`.

| Name | In plain words |
| --- | --- |
| `RotationNeverStops` | A rotating log never stops because another session took its name. |
| `RotatedFileIsOwn` | A rotated file (`x.log.1`) belongs to the session whose log it was. |
| `OneWriterPerFile` | Two sessions never write to one file. |

`LogRotationOneProcess.cfg` (one process, per-folder lock) passes. `LogRotationTwoProcesses.cfg`
(two processes on one log folder) is expected to fail `RotationNeverStops`: process B checks for
rotated siblings, process A moves `x.log` aside, B creates `x.log`, and A's `create_new(x.log)`
fails, so A's log stops. Known and documented in `log/mod.rs`; its line in `models.txt` says
`fail` until a fix flips it to `pass`.
