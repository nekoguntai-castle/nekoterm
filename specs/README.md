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

### SshPool.tla: trace validation against real runs

The model-based test compares the real pool with the spec on invariants it can see through the
public API. Trace validation compares the transitions themselves: a real run is accepted only if
`SshPool.tla` has a behaviour that takes the same steps in the same order.

- **Recording.** The cargo feature `pool-trace` of `nekoterm-core` (off by default, never in a release
  build; test builds with `--all-features` compile it in, inert without `NEKOTERM_POOL_TRACE`;
  `scripts/ci/check-no-test-hooks.sh` fails if the workspace enables it or a normal binary
  contains the variable name) writes one JSON line per transition to the file named by
  `NEKOTERM_POOL_TRACE`. Code: `crates/nekoterm-core/src/ssh/pool/trace.rs` and the `ptrace!` calls
  in `pool.rs` (zero-sized and empty with the feature off). Every line has the pool, a sequence
  number taken under that pool's lock (state-changing events are written inside the critical
  section that changes the state, so the order is the real order), the share key as an opaque
  number, the epoch, the index entry, whether a flight is in progress, and the event's own fields
  (acquire call, entry id, lease count). Only counters, booleans and fixed words: no host names, no
  keys.
- **Events.** `begin`, `unpooled`, `hit`, `retry`, `follower`, `leader`, `lead_ok`, `lead_err`,
  `not_pooled`, `still_pooled`, `insert` (also refused), `follow_end`, `follow_retry`, `lease_ok`,
  `lease_miss`, `finish`, `reg_begin` (`register_if_epoch`), `clone`, `drop`, `detach`, `evict`,
  `detach_all`, `close_all`, `loss_watch`, `get_hit`, `get_stale`. A pool that calls plain
  `register` (outside the spec) is skipped and listed.
- **Checking.** `scripts/ci/pool-trace.js` splits a trace by pool and share key and writes the
  module `PoolTraceData.tla` (the trace as a sequence of records, calls and connections renamed to
  small numbers; TLC 1.7.4 has no `Json` module, so the data is generated instead of read).
  `SshPoolTrace.tla` extends `SshPool` and takes one event per step: the event's action runs
  with the spec's own definition (so SshPool's guards decide whether the step was allowed), and the
  state the pool logged afterwards (epoch, index entry, flight, lease counts, record phase, a
  flight's outcome) must equal the spec's. TLC chooses what the trace leaves open: which spec
  client makes a call or holds a lease, and whether a transport was already lost when an event
  looked at it. A step that is not an event of the trace (a transport being lost, a polite
  disconnect running) is not a step of the match: it is folded into the event that observes it.
  `scripts/ci/pool-trace.sh` runs TLC per trace and, if none matches, finds the first event no
  behaviour matches by checking shorter prefixes, and prints it with its source line.
- **Looser than SshPool.** `get` (hit and stale) and an observer's `try_lease` are steps of the
  trace that the spec leaves out (they reuse `Lend` and `Retry`); an acquire call dropped while it
  waits behind a leader ends without an outcome; `register_if_epoch` reads the epoch before it
  connects. The spec's abstractions still apply: `close_all` is one step, polite disconnects are
  not awaited.
- **Pull requests** (`models.txt`, fifth column `trace=`): three hand-written runs in
  `specs/traces/` that must be accepted (`basic`, `contention`, `loss`) and one that must be
  rejected (`bad-lease-count`, a reuse that reports the wrong lease count; `models.txt` requires rejection at event 8, `trace=...@8`, so it cannot fail for another reason; the checker prints event
  8). They show in seconds that the checker can fail.
- **Nightly** (`formal` workflow, job `pool-trace`, scheduled and manual runs only): the pool's
  unit tests and the randomized model test (100 sequences) run with the feature on, and every
  recorded run must be accepted. None of the Docker SSH tests uses the pool, so the Docker job
  has nothing to record; the in-process tests drive all of the pool's paths.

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

## RemoteEdit.tla: remote edit, upload on save

Code: the pure parts of `crates/nekoterm/src/files/edit.rs` (`EditState`, `poll_step`, `link_step`,
`stop_plan`, `rearm_unsent`, `end_upload`, `stop_all_keeping`, `keep_files`,
`sweep_stale_sessions`) and their use in `crates/nekoterm/src/files/mod.rs` (`on_edit_polled`,
`on_edit_read`, the `Msg::EditUploaded` arm, the conflict question, `set_link`, `attach`,
"Stop editing", `shutdown` and `Drop`).

One or two files under edit. The user saves them, a poll sees a save after two equal stamps, an
upload reads a snapshot and copies it to the server, someone else may change the server file,
the link goes Up, Connecting, Waiting (down while an automatic reconnect is pending: the sessions stay) and
Down (`ReconnectCancelled`: the reconnect was cancelled or gave up, so the sessions stop), the user clicks "Stop editing" (keep, discard or cancel),
the pane or window closes, the process crashes, and the next start sweeps the folders the crash
left. A file's content is a version number. Each file is edited in one session (a second edit of
the same file is a new session that behaves like the first). The upload task has three stages
(reading the snapshot, running on the server, finished with its result not yet handled), so a
stop or a crash can fall between the server writing the file and the app recording it.

`RemoteEdit.cfg` (two files, one save each, one crash) and `RemoteEditOneFile.cfg` (one file, two
saves, two crashes) run on pull requests, `RemoteEditLive.cfg` (one file, two saves, one crash)
checks liveness, `RemoteEditBig.cfg` (two files, one save each, two crashes) nightly. The constants `LastingReadError` (a file that stays unreadable) and `FailAfterWrite` (an upload that errors after its write landed) switch those behaviours on; `FailAfterWrite` is off in the three liveness configs because it doubles their size (`RemoteEditLive.cfg` took 3 min 54 s with it, 39 s without) and changes nothing for them.
`RemoteEditConflict.cfg`, `RemoteEditReadErr.cfg` and `RemoteEditBaseline.cfg` each check one
property that used to fail; the first two now pass, the third still fails for the lost-connection
case (see below).

Left out: the download and its cancel (`pending`); the content hash (a save that leaves the
bytes equal to the server's, which the code treats as uploaded); a second server change while the
conflict question is open; the 24-hour age rule and the `alive` heartbeat for a folder without a
lock, and a second running process (a live folder is simply never swept); equal modified times on
a file system with a coarse clock (the sweep compares the marker's modified time only, the live
code the modified time and the length); a name clash inside `edit-kept`; a move into `edit-kept`
that fails half way through a folder; toasts; and an upload task that outlives its session (the
real stop waits for the cancelled tasks, but only up to `SHUTDOWN_BOUND`, `mod.rs:5038`; a task
that ignores the cancel for longer is not modelled).

Assumptions for the liveness checks: the app's own steps run (the poll, the snapshot read once it
can succeed, the upload and its result, the sweep, the restart); a read that fails because the file
changed, or by a passing I/O error, is retried and eventually succeeds (a read error that never
goes away is the separate `RemoteEditReadErr.cfg` below); the user answers an open question; and the link does
not stay in Connecting or flap into it for ever (from some point on it is Up or Down).

Must never happen (safety). "Definitional" means the model's own actions make it true by
construction and the check only keeps a later edit of the spec honest; "interaction" means it
depends on the order and the combination of actions.

| Name | In plain words | Kind |
| --- | --- | --- |
| `WaitingHasPending` | A link that waits for a reconnect has a reconnect pending, so the sessions never wait for one that is not coming (a cancelled, declined or exhausted reconnect takes the link Down, which stops the sessions). `PendingOnlyWhileReconnecting`: a reconnect is pending only while the link is Waiting or Connecting. The property `PendingEndsWithTheLink`: no step ends the pending reconnect and leaves the link Waiting (a cancel that clears the reconnect state but not the browser's link). In the spec these hold by construction and guard later spec edits; the code side is guarded by the source scan `auto_reconnect_is_only_cancelled_through_one_helper`. | interaction |
| `NoLostEdit` | A saved edit the server does not have is never removed, unless the user chose to discard it. A copy in `edit-kept`, and a file left in a folder nobody owns (the sweep recovers it), are not removed. Covers link Down, "Stop editing", close, a crash and the sweep, with a failed move into `edit-kept` and an upload that landed after the stop. | interaction |
| `NoOverlappingUploads` | Two uploads of one file never run at once. | Plainly: this checks the spec's own bookkeeping, a `tasks` counter that only the spec's actions change. The real guard is `in_flight`, and the spec's poll step that checks `uph = "idle"` stands for it; the model-based test checks `in_flight` against the real task. Dropping that check from the poll makes the check fail (a mutant, run while writing the model). The same gate in `force_upload_edit` is not reachable in the model, because a conflict blocks the poll; it is defence in depth. |
| `UploadedIsTruthful` | The "uploaded" stamp and the marker the sweep trusts are never ahead of the server: they are written after the server has the file, not at the start of the upload. | interaction |
| `SessionMatchesFolder` | A session record exists exactly while the file is in the folder this process owns, and a finished session leaves no upload, conflict or question behind. | mostly definitional |
| `QuestionHasConflict` | The conflict question is on screen only while the session has the conflict. | mostly definitional |
| `TaskCountMatches`, `TypeOK` | Bookkeeping: the upload task count is what the stage says; values stay in their ranges. `TaskCountMatches` checks the spec's own `tasks` counter, not the code (the code has no counter; `in_flight` is the guard). | definitional |
| `KeptIsNeverRemoved` | A file in `edit-kept` stays there. An action property, so it is checked with its own config (`PROPERTIES`). | holds by construction: no action of the spec removes a file from `edit-kept`, so TLC cannot find anything unless an action is added that does. It guards later edits of the spec. The model-based test checks the real folder the same way, which is the part that can fail. |

The `cfl` (conflict) term of "unsent" never matters in the model: a session with a conflict
always has a local version newer than the uploaded one. It is kept because the code has it.

Must eventually happen (liveness, `RemoteEditLive.cfg`):

| Name | In plain words |
| --- | --- |
| `SavedEditSettles` | Every saved edit ends uploaded, or shown on screen as failed, declined or conflicted *for this version of the file*, or its session ends (the file is kept, or a crash left it for the sweep). |

"For this version" matters: `unsent_reason` is for the stamp in `local_handled`. When a poll sees
another stamp (a new save) it forgets the old reason (`EditSession::forget_stale_reason`), so the
bar says "saved, not uploaded yet" instead of the earlier failure. The spec keeps whether a reason
is for the current version (`whyc`; a save makes it false and the next poll clears the reason), so
a stale reason does not count as the answer to the new save. A mutant that never polls a file that
has a reason is caught.

Three expected failures found by the model: two were fixed (the configs stay, now `pass` in
`models.txt`; each would fail again if its fix were removed), one is fixed except for the lost
connection (`fail:ConflictIsReal` stays in `models.txt`):

`RemoteEditConflict.cfg`, `ConflictGetsAnswered`: a conflict ("the server changed the file too,
waiting for you") is answered, or its session ends. It used to fail: the link going to Connecting
closed the question (`close_all_edit_conflict_dialogs`) and left `session.conflict` set, so the
poll and `rearm_unsent` skipped the session and nothing could open the question again. Now
`set_link` drops the conflict with the question (`EditSession::drop_conflict_to_reask`, called
from `close_edit_conflict_dialogs_for_link_change`; not while an "Overwrite" upload runs), so the
next `rearm_unsent` uploads the file again, the upload checks the server, and the question opens
again if the server still differs. The dropped session goes back to "saved, not uploaded yet" with
`local_handled` set to `uploaded` (also when no upload was ever recorded, which `rearm_unsent`
would skip), and the old "server copy kept" reason is cleared. In the spec `Connecting` drops
`cfl` with `dlg`, resets `hnd` to `up` and the reason. `force_upload_edit` uses its answer once
(it bumps the dialog sequence, so a repeated click is stale) and returns silently when an upload
is running: that upload's result settles the session.

`RemoteEditReadErr.cfg` (`LastingReadError = TRUE`), `SavedEditSettles`: a file that becomes
unreadable for good (permissions, a disk fault). It used to be read again every two polls with
nothing shown. Now `on_edit_read` on an `Io` error calls `EditSession::read_failed`: the stamp is
handled, the reason is "could not read the file" and a toast says so once; a new save is a new
stamp and is read again. The first two failures of one stamp are retried quietly
(`READ_RETRIES`; the count resets on a new stamp or a successful read), as is a read that fails
because the file changed. A failure to write our own copy for the upload (the local temporary
folder) has its own reason, "could not save a copy for upload". The spec does not count the quiet
retries: `ReadBad` is the lasting failure after them.

`RemoteEditBaseline.cfg` (`FailAfterWrite = TRUE`), `ConflictIsReal` (an invariant): an upload
that errors after the rename landed (the final `lstat`) used to leave the session's baseline old,
so the next save reported "changed on the server" for our own write. Now `upload_from_edit`, on
an error other than a cancel (and not when the transfer was cancelled: `landed_copy` is skipped),
reads the server copy back and, when it is the snapshot (`landed_baseline`: same content hash),
reports `Uploaded` with the new baseline and the same mode warning as a normal upload
(`mode_warning`). The spec models both outcomes: recovered (a plain success) or the read back
failing too (the connection is gone as well): the error stays, the baseline stays old (`own`),
and a later save can report a false conflict (the owner can answer Overwrite; no edit is lost).
`ConflictIsReal` therefore still fails with `FailAfterWrite`, and `models.txt` keeps
`fail:ConflictIsReal` for this lost-connection case (tracker follow-up). The Rust model picks
recovered or not at random and counts the false conflicts it reports (`known_false_conflicts`).

Not modelled in any config: a server change that is also an own write on top of another change.

The model-based test `crates/nekoterm/src/files/edit/tests/model.rs` is the link to the code. It
drives the real `EditManager`, `EditSession`, `poll_step`, `link_step`, `stop_plan`,
`stop_all_keeping` and `sweep_stale_sessions` on real files in a temporary folder through random
sequences of the model's actions, with a stand-in server, and checks the safety invariants after
every step and `SavedEditSettles` at the end of each sequence. It also counts what the sequences
did and fails if a branch is never reached (for example an upload that landed during a stop).

The glue in `mod.rs` needs gpui, so the test copies it, it does not call it. What the copy
leaves out or does differently:

- `read_done` has no conflict-or-question check and no sequence-number check (`on_edit_read`
  ignores a result when the session has a conflict or an open question, or when the epoch moved).
- "Overwrite" uses the session's conflict stamp. The real `force_upload_edit` uses the values the
  dialog's closure captured, and reads the file again when the snapshot is gone.
- `register_upload`, `finish_upload` as the real task bookkeeping, and `active_uploads` are not
  exercised; `in_flight` is the only guard that is.
- `connecting()`, `link_down()` and `link_up()` are the test's copies of `set_link`.

The tests `model_of_glue_conflict_question_closed_by_a_link_change` and
`model_of_glue_lasting_read_error_is_shown` drive the copy (`connecting()`, `read_done()`), which
now calls the real `EditSession::drop_conflict_to_reask` and `read_failed`, as `poll()` calls the
real `forget_stale_reason`; the copy of the rest of the glue can still drift from `mod.rs`. The
gpui tests `conflict_question_closed_by_a_link_change_is_asked_again` and
`a_poll_that_sees_a_newer_save_drops_the_old_failure_reason` in `mod.rs` drive the real
`set_link` and `on_edit_polled` (gpui tests build and run on Linux and in CI only, not on
Windows). The clean fix for the drift is to move the rest of this glue into plain `EditManager`
functions that `mod.rs` and the test both call; then the test runs the real code and a change
cannot drift from the copy.

Overwrite with the link not Up is reachable in the real code (the `Msg::EditUploaded` arm opens
the question without looking at the link) and in the model (`OverwriteNoClient`), and the test
reaches it (the "overwrite not connected" count is checked).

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

## Quit and restore order: no TLA+ spec

The quit sequence (ask, snapshot of what the next start restores, teardown of windows and tmux
gateways, exit) has no TLA+ spec: it is one short, single-threaded sequence, and what can go wrong
is what each step reads, not an interleaving of threads. Two things stand in for a spec.

* `crates/nekoterm/src/quit.rs` makes the order a type. `quit::start` runs commit (update install
  only), snapshot, teardown, and `Effects::teardown` takes a `&SnapshotTaken`, which only `start`
  can make after the snapshot step. `Quit` holds the step (`Running`, `Snapshot`, `Teardown`,
  `Exit`), which only moves forward; a second request finds it past `Running` and does nothing.
  `window_hub::quit_now_all` runs it with `AppQuit`. Audit 3 T1 (the restore file written after
  the tmux gateways were gone) can no longer be written by moving a line.
* `crates/nekoterm/src/quit/tests/model.rs` is a randomized model test (400 sequences by
  default; `NEKOTERM_QUIT_MODEL_SEED=<n>` replays one, `NEKOTERM_QUIT_MODEL_CASES=<n>` sets the
  count). It runs the real `quit::start`, `quit_question`, `session_restore::{capture_window,
  plan_save, parse_counted}` and `update::restore::{record_for, Snapshot, parse, decide}` against a
  small world with random events (tab closes, gateway detaches, link drops, window closes, second
  quit request, install request, cancel, refused install). Invariants: snapshot before any
  teardown, each step once, a cancelled or refused quit changes nothing, the files hold what the
  reference says, and every tab is restored or counted as left out when the file is read.
  Not covered: the gpui side of `AppQuit`, files on disk, the installer, the SFTP waits.

## Sync.tla: encrypted file sync between two devices

Code: `crates/nekoterm-store/src/sync.rs` (`prepare_sync`, `apply_sync`, the sync-state baseline),
`sync_fs.rs`, and in the app `sync_auto.rs` (`AutoSyncGuard`: `observe_remote_stamp`, `start_run`,
`accept_completion`) with `sync_ui.rs` and `window_hub.rs` (where runs start and finish).

Two devices and one sync file. Per device one synced entity (a bookmark: absent, or a token for its
content), one saved password, a baseline (the entity and the file's revision at the last sync) and
a flag "include passwords". A run is a slot: a manual one (the dialog plans, later the user starts
it) or the automatic one (the poll or a local edit starts it, it plans inside the worker, never
includes passwords and never answers a conflict). `apply_sync` is one step (it holds `APPLY_LOCK`,
re-checks the file stamp and the local data, writes the file, commits locally); reading the stamp
after the apply, and the app recording it when the run completes, are steps of their own. So plans
overlap with edits, with the other device's writes and with the device's other run.

The model-based test `crates/nekoterm-store/src/sync/tests/model.rs` drives the real
`prepare_sync` and `apply_sync` on two in-memory stores (each with its own vault, never the OS
keychain) and one temporary sync file, through seeded random sequences of the model's actions
(two bookmarks, title edits, deletes, password changes, include on and off, manual and automatic
plans that are applied later). After every apply it checks that the plan was refused exactly when
the file or the local titles had changed since it was made, that each entity equals the three-way
merge of the plan's values (a conflict is in the plan), that a run without passwords left them
alone, and that no password was dropped without a question; at the end both devices sync until
nothing is left and must hold the file's content. 24 sequences of 40 steps take about 4 s; set
`NEKOTERM_SYNC_MODEL_CASES` to run more and `NEKOTERM_SYNC_MODEL_SEED` to replay one.

Must never happen:

| Name | In plain words |
| --- | --- |
| `NoSilentEntityLoss` | An entity value is dropped only if it is the baseline (the other side moved on from it) or the user answered a conflict. |
| `NoSilentSecretLoss` | A password is dropped only if it is the one both sides had at the last include sync, or the user was asked. |
| `StampNeverBack` | The stamp the app records as "already synced" never goes back. |
| `RevisionsGrow` (action property) | The file's revision and stamp, and each baseline revision, only grow. |
| `Converges` (liveness) | With edits stopped and automatic runs only, the devices end with the file's content (or a conflict waits for the user). |

Configs. `Sync.cfg` (pr): safety for the code's rules without passwords and with the stamp taken
from the apply. `SyncSecretsStrict.cfg` (pr): passwords compared with the value both sides had at
the last include sync (`Strict`), which no silent drop can get past. In `Strict` the user can also delete the password alone (`DelSecret`): a run that includes passwords then keeps it deleted when the file still holds the value both sides had (`Kept`: no delete is pushed, the file keeps its copy), checked by `KeptDeleteStays`. This part of the model was written without a TLC run (no Java was available on the machine it was edited on): run `scripts/ci/tlc.sh Sync` before relying on it, and expect the state counts below to grow. `SyncLiveFixed.cfg` (pr).
`SyncBig.cfg` (nightly): one manual run per device, passwords with the strict rule, five values (measured in CI: 98M states, 465 s). Measured in CI: `Sync.cfg` 9.6M states, 39-44 s; `SyncSecretsStrict.cfg` 1.63M (1,633,381 distinct, measured with TLC 2026.12.16: 26 s locally); the liveness configs and the three known failures 1-3 s each.

Findings (the `fail:` lines in `models.txt` keep them visible; each is a tracker follow-up in
docs/TRACKER.md, Follow-ups, `verify/sync-model`):

- `SyncSecrets.cfg`, `NoSilentSecretLoss` (confirmed on the code by the ignored tests
  `a_pulled_title_does_not_replace_a_password_rotated_here` and
  `a_first_include_sync_does_not_overwrite_the_files_password`): the password comparison in
  `prepare_sync` only looks at bookmarks that are not in the diff, and decides a differing pair by
  `remote_rev == baseline_revision`, which a device that never synced passwords satisfies as well.
  A bookmark in the diff takes the winning side's password with no question.
- `SyncStampOrder.cfg`, `StampNeverBack` (plausible; benign): `accept_completion` orders by start,
  the stamp is read in the worker, so an older run can record an older stamp after a newer one.
  Cost: one redundant poll cycle.
- `SyncLive.cfg`, `Converges` (plausible; needs the other device to write in the window between
  the apply and the stamp read): the stamp is read from the file after the apply
  (`inspect_sync_header` in `start_apply`, `stat_remote_file` in the auto worker), so a write by the
  other device in between is recorded as "already synced" and the poll never pulls it.

Left out: several entities and all entity kinds, Keep both, the two-poll settling of the stamp, the
tear between the stamp check and the rename (two devices writing within microseconds can lose one
update; no check can prevent it in a shared folder), failures other than a stale plan, the vault
lock, remembered passphrases, clocks and `updated_at_ms`, the sidecar of the sync state. The Rust
test does not drive `AutoSyncGuard` (it lives in the app crate and its completion handlers need gpui).

## tmux control mode (`tmux_cc`): model-based test, decoder properties, fuzz targets

No TLA+ spec: the client is one thread and one byte stream, so the checks run on the real code with
a reference model written in the test. Code: `crates/nekoterm-core/src/tmux_cc/` (`mod.rs`
`TmuxClient`, `parser.rs`, `layout.rs`, `codec.rs`).

`tmux_cc/tests/model.rs` drives the real `TmuxClient` against an in-process fake tmux server. The
fake answers each command the client wrote with a `%begin`/`%end` (or `%error`) block with its own
numbering and flags 1, sends blocks of its own with flags 0 (the implicit attach block, hook output),
and interleaves `%output` and `%extended-output` with octal escapes, window, layout, session, pause,
subscription notices, `%exit` and a lone ST. It re-attaches after an exit and sends terminal text
between sessions. The stream is cut at random chunk boundaries (one byte, small, large, whole) and
uses `\n` or `\r\n`. Faults, by case: a long but valid line, more windows than the client tracks, a
block that never closes (no `%end`, or one with a wrong number, time or flags), a line over the
limit, a response over the line cap; at any time garbage lines, unknown and malformed notifications,
a stray `%end`, content lines that look like guards, bad layout checksums. The model says what each
line means once its last byte is delivered (events, phase, the queue of commands, the tracked
windows, layouts, session, active window and paused panes); the real client is compared with it
after every feed.

Must always hold (checked on every case):

| Name | In plain words |
| --- | --- |
| Events | The events are exactly the expected ones, in order, however the stream is cut. |
| Matching | A reply is matched to the command it answers: the first line of the reply is the command text; the model writes the expected text of every command itself (including quoted names) and checks the bytes on the wire against it, in order; a command is answered once. |
| Output | The `%output` bytes of a pane arrive in order, never past what was sent, and all of it at the end. |
| State | The tracked state equals the model's after every line; the phase equals the model's. |
| Passthrough | Terminal text outside control mode comes out unchanged and in order (a partial `ESC P 1000 p` is held back, no more than 6 bytes). |
| Injection | Every line the client writes is one command it queued: a name with a newline, quote or NUL never makes a second line. |
| Bounds | The parser buffer stays under its caps; windows <= 64, paused panes <= 128, in-flight commands <= 256. |
| Liveness | After the server goes quiet and answers what it received, every command has had its one reply, unless the client left `Active` or the stream carried a block that never closes. |

The last exception is by design: inside a block the client takes everything as content until a
`%end`/`%error` with the same time, number and flags, so a damaged guard hides all that follows
(also `%exit` and ST) until a cap is hit or the stream ends. The test models this exactly (the
events stop), counts such a case as "excused" and caps them at 15% of a run (measured about 9%).

`tmux_cc/parser/tests/props.rs` and `tmux_cc/layout/tests/props.rs` feed random bytes, token-biased
bytes, valid streams and mutations of them (and every prefix of a layout, deep nesting, thousands of
panes, huge numbers) to the parser, the client and the layout parser. Checked: no panic; the result
does not depend on how the stream is cut (whole, byte by byte, random, every two-way split of a
session); events and the bytes they carry are bounded by the input; the parser never holds more than
it was given; input without ESC is passthrough unchanged; the line cap is exact at the byte, also
with a CR; time is bounded (a flood of small `%layout-change` lines against a full window table
costs under 20 times the same flood with no paused pane, measured in the same process; it was about 400 times before the fix); the octal decoder never grows its input and inverts tmux's escaping; an
accepted layout respects the limits, has the right checksum, finite ratios that sum to one, and
parses to the same tree after printing; a layout the test builds comes back exactly with
consistent geometry. `fuzz/` (outside the workspace) has cargo-fuzz targets `tmux_parser` and
`tmux_layout` with the same properties. CI fuzzes every target in `fuzz/` nightly (`.forgejo/workflows/fuzz.yml`; stable compiler plus `RUSTC_BOOTSTRAP=1`, commands in `fuzz/Cargo.toml`).

Replay: `NEKOTERM_TMUX_MODEL_SEED=<case>` runs one case of a test, `NEKOTERM_TMUX_MODEL_CASES=<n>`
sets the number of cases (defaults: model 1500 in about 1.5 s, parser properties 3000, layout 6000).

Not modelled / known gaps:

* The app side (`crates/nekoterm/src/tmux_ui.rs`, `root/tmux.rs`): channels, redraw after overflow,
  tabs. Only the protocol engine is checked.
* `TmuxClient::reset`, and a client that is fed after `flush_passthrough`.
* Real tmux: the fake follows the notes in the code and `scripts/e2e-tmux.sh` covers the real server.
* The layout parser does not check that children fit their parent (a layout with children that do
  not fill it is accepted; the app uses normalised ratios, so it is harmless there).
* Block content that is not valid UTF-8 is made lossy (`U+FFFD`), by design; the model expects it.
* Memory is checked as buffer sizes against the caps, not as heap use; the largest holdings are one
  response (16 MiB), one line (256 KiB) and two layout strings of up to 256 KiB per window.

## Kani: bounded proofs of small pure functions

`#[cfg(kani)] mod proofs` blocks next to the functions; the `kani` job of the `formal` workflow
runs `scripts/ci/kani.sh` (every harness on its own, `cargo kani --harness`, 10 minute limit each), nightly and
on manual dispatch only (Kani 0.68.0, pinned; it downloads its own nightly toolchain, CI only).
Kani cannot run on the Windows laptop. The cfg is declared to rustc's check-cfg in each crate's
`[lints.rust]`, so stable builds, clippy and tests do not see the harnesses.

| Harness | File | Property | Bound |
| --- | --- | --- | --- |
| `incomplete_tail_len_is_bounded_and_a_real_prefix` | `core/src/utf8.rs` | tail held back by the pty output coalescer is at most 3 and at most the buffer (so `flush` cannot underflow); a non-zero tail is a lead byte plus continuation bytes, still incomplete | buffers of 0 to 6 bytes |
| `crc16_table_equals_bitwise` | `core/src/inband/crc.rs` | table CRC-16 equals the bitwise definition | any start value, 0 to 3 bytes |
| `crc32_remainder_equals_bitwise` | same | the CRC-32 byte-wise (remainder) path equals the bitwise definition | any register, 2 bytes |
| `format_timestamp_parts_fields_in_range` | `core/src/log/mod.rs` | no overflow; month 1-12, day 1-31, h/m/s in range | any `u64` |
| `format_timestamp_stack_total_and_digits` | same | `Some` exactly up to year 9999; digits only in digit positions | any `u64`, millis < 1000 |
| `split_ratios_of_zero_extents_are_equal_shares` | `core/src/tmux_cc/layout.rs` | two panes with zero extent give [0.5, 0.5] | 2 panes, any other field (the non-zero branch divides symbolic `f32`, which ran out of memory in CBMC: unit tests only) |
| `leaf_has_no_ratios`, `parse_hex_u16_4_matches_hex_digits` | same | leaf gives `None`; hex parse agrees with the digits | 4 ASCII bytes |
| `is_port_means_one_to_five_digits` | `report/src/redact.rs` | true only for 1 to 5 ASCII digits | ASCII, up to 7 bytes |

Tried and dropped (each hit the 600 s limit or ran out of memory in CBMC): the slicing-by-4 chunk step of
`crc32_update` against the bitwise CRC-32 (4 bytes, even with the start register fixed, also with kissat),
`split_host_port` (3 to 7 ASCII bytes), and the non-zero branch of `split_ratios` (symbolic `f32`
division, out of memory). These stay covered by unit tests (published CRC vectors, redaction tests, layout tests).

Not covered: `pty/coalesce.rs` `Out` itself (it needs `Instant::now()` and `BytesMut`; only the
UTF-8 tail arithmetic it relies on is proved); the layout string parser; the whole of the
redactor (strings built with `format!` and char iteration are too costly for Kani; the proofs cover
only the host/port helpers); non-ASCII input in the redactor helpers; anything beyond the bounds
above (the proofs say nothing about longer inputs).
