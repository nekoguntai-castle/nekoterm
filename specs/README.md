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

The model-based test `crates/nekoterm-core/src/ssh/pool_model_tests.rs` is the link to the code. It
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

## RemoteEdit.tla: remote edit, upload on save

Code: the pure parts of `crates/nekoterm/src/files/edit.rs` (`EditState`, `poll_step`, `link_step`,
`stop_plan`, `rearm_unsent`, `end_upload`, `stop_all_keeping`, `keep_files`,
`sweep_stale_sessions`) and their use in `crates/nekoterm/src/files/mod.rs` (`on_edit_polled`,
`on_edit_read`, the `Msg::EditUploaded` arm, the conflict question, `set_link`, `attach`,
"Stop editing", `shutdown` and `Drop`).

One or two files under edit. The user saves them, a poll sees a save after two equal stamps, an
upload reads a snapshot and copies it to the server, someone else may change the server file,
the link goes Up, Connecting and Down, the user clicks "Stop editing" (keep, discard or cancel),
the pane or window closes, the process crashes, and the next start sweeps the folders the crash
left. A file's content is a version number. Each file is edited in one session (a second edit of
the same file is a new session that behaves like the first). The upload task has three stages
(reading the snapshot, running on the server, finished with its result not yet handled), so a
stop or a crash can fall between the server writing the file and the app recording it.

`RemoteEdit.cfg` (two files, one save each, one crash) runs on pull requests, `RemoteEditLive.cfg`
(one file, two saves, one crash) checks liveness, `RemoteEditBig.cfg` (two saves each) nightly.
`RemoteEditConflict.cfg` checks one property that is expected to fail (see below).

Left out: the download and its cancel (`pending`); the content hash (a save that leaves the
bytes equal to the server's, which the code treats as uploaded); a second server change while the
conflict question is open; the 24-hour age rule and the `alive` heartbeat for a folder without a
lock, and a second running process (a live folder is simply never swept); equal modified times on
a file system with a coarse clock (the sweep compares the marker's modified time only, the live
code the modified time and the length); a name clash inside `edit-kept`; a move into `edit-kept`
that fails half way through a folder; toasts; and an upload task that outlives its session (the
real stop awaits the cancelled tasks before it removes the session folder).

Assumptions for the liveness checks: the app's own steps run (the poll, the snapshot read once it
can succeed, the upload and its result, the sweep, the restart); a read that fails because the file
changed is retried and eventually succeeds; the user answers an open question; and the link does
not stay in Connecting or flap into it for ever (from some point on it is Up or Down).

Must never happen (safety). "Definitional" means the model's own actions make it true by
construction and the check only keeps a later edit of the spec honest; "interaction" means it
depends on the order and the combination of actions.

| Name | In plain words | Kind |
| --- | --- | --- |
| `NoLostEdit` | A saved edit the server does not have is never removed, unless the user chose to discard it. A copy in `edit-kept`, and a file left in a folder nobody owns (the sweep recovers it), are not removed. Covers link Down, "Stop editing", close, a crash and the sweep, with a failed move into `edit-kept` and an upload that landed after the stop. | interaction |
| `NoOverlappingUploads` | Two uploads of one file never run at once. | interaction: the poll must not start a read while one runs (the `in_flight` gate). The same gate in `force_upload_edit` is not reachable in the model, because a conflict blocks the poll; it is defence in depth. |
| `UploadedIsTruthful` | The "uploaded" stamp and the marker the sweep trusts are never ahead of the server: they are written after the server has the file, not at the start of the upload. | interaction |
| `SessionMatchesFolder` | A session record exists exactly while the file is in the folder this process owns, and a finished session leaves no upload, conflict or question behind. | mostly definitional |
| `QuestionHasConflict` | The conflict question is on screen only while the session has the conflict. | mostly definitional |
| `TaskCountMatches`, `TypeOK` | Bookkeeping: the upload task count is what the stage says; values stay in their ranges. | definitional |
| `KeptIsNeverRemoved` | A file in `edit-kept` stays there. An action property, so it is checked with its own config (`PROPERTIES`). | definitional for the code that is modelled (nothing there removes `edit-kept`); the sweep and the stops do touch folders, so a change that did would fail it |

The `cfl` (conflict) term of "unsent" never matters in the model: a session with a conflict
always has a local version newer than the uploaded one. It is kept because the code has it.

Must eventually happen (liveness, `RemoteEditLive.cfg`):

| Name | In plain words |
| --- | --- |
| `SavedEditSettles` | Every saved edit ends uploaded, or shown on screen as failed, declined or conflicted, or its session ends (the file is kept, or a crash left it for the sweep). |

Known failure, `RemoteEditConflict.cfg` (its line in `models.txt` says
`fail:ConflictGetsAnswered` until a fix flips it to `pass`):

| Name | In plain words |
| --- | --- |
| `ConflictGetsAnswered` | A conflict ("the server changed the file too, waiting for you") is answered, or its session ends. |

TLC finds: save, the server file changes, the upload finds the conflict and the question opens,
the link goes to Connecting (`set_link` closes the question, `close_all_edit_conflict_dialogs`,
and leaves `session.conflict` set), the link comes back Up. The bar still says "waiting for you",
the poll skips the session (a conflict is set) and `rearm_unsent` skips it, and nothing can open
the question again, so only "Stop editing", a disconnect or a close ends it (no edit is lost: all
of them keep the file). `SavedEditSettles` still holds because a session in Conflict counts as
shown on screen. The model with the question's closing also dropping the conflict passes both
this property and every safety check (checked while writing the model).

The model-based test `crates/nekoterm/src/files/edit_model_tests.rs` is the link to the code. It
drives the real `EditManager`, `EditSession`, `poll_step`, `link_step`, `stop_plan`,
`stop_all_keeping` and `sweep_stale_sessions` on real files in a temporary folder through random
sequences of the model's actions, with a stand-in server, and checks the safety invariants after
every step and `SavedEditSettles` at the end of each sequence. The glue in `mod.rs` needs gpui,
so the test repeats it field by field; a change there needs the same change in the test. The
ignored test `conflict_question_closed_by_a_link_change_can_still_be_answered` is the known
failure above.
