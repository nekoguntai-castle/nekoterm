---------------------------- MODULE RemoteEdit ----------------------------
(***************************************************************************)
(* Remote edit, upload on save: crates/nekoterm/src/files/edit.rs (the     *)
(* pure parts) and its use in crates/nekoterm/src/files/mod.rs.            *)
(*                                                                         *)
(* One or two remote files are opened for local editing. The user saves   *)
(* them, a one-second poll notices the saves (two equal stamps in a row),  *)
(* an upload copies a snapshot to the server, the link goes Up, Connecting *)
(* and Down (or Waiting: down while an automatic reconnect is pending),    *)
(* the user clicks "Stop editing", the pane or window closes, the process  *)
(* crashes and the next start sweeps the folders it left.                  *)
(*                                                                         *)
(* A file's content is a version number: 0 is the downloaded content, each *)
(* save adds one. The code's local stamp (modified time, length) is the    *)
(* version, so "the stamp differs" is "the version differs".               *)
(*                                                                         *)
(* Each file is edited in one session: after the session ends (stopped,    *)
(* closed, crashed) the file is not opened again. A second edit of the     *)
(* same file is a new session and behaves like the first.                  *)
(*                                                                         *)
(* Names follow the code. up = EditSession.uploaded, hnd = local_handled,  *)
(* seen = local_seen, uph = in_flight plus how far the upload got,         *)
(* cfl = conflict.is_some(), dlg = an edit_conflict_dialogs entry,         *)
(* why = unsent_reason, retry = retry_when_idle, mark = the per-file       *)
(* ".synced" marker, live = a session record in EditManager.sessions.      *)
(* whyc = why is for the version now in the file (a save makes whyc FALSE; *)
(* the next poll that sees the new stamp forgets the old reason,           *)
(* EditSession::forget_stale_reason). own = our own write is on the server *)
(* but the session's remote_baseline was not updated (the upload errored   *)
(* after the rename landed and reading the server copy back failed too),   *)
(* so the next upload sees "changed on the server".                        *)
(*                                                                         *)
(* Left out (see specs/README.md): the download and its cancel, the        *)
(* content hash (a touch or an undone edit that makes the file equal the   *)
(* server's), a second server change during a conflict question, the       *)
(* 24-hour age rule and heartbeat for folders without a lock, a second     *)
(* running process, equal modified times on a coarse file system, name     *)
(* clashes inside edit-kept, the toasts, and an upload task that outlives  *)
(* its session (stop waits for the cancelled tasks, but only up to         *)
(* SHUTDOWN_BOUND, mod.rs:5038: a task that ignores the cancel for longer  *)
(* is not modelled).                                                       *)
(***************************************************************************)
EXTENDS Naturals, Integers, FiniteSets, TLC

CONSTANTS Files,       \* remote files the user opens for editing
          MaxVer,      \* saves per file are at most MaxVer (versions 0..MaxVer)
          MaxCrash,    \* process crashes in one behaviour
          LastingReadError, \* BOOLEAN: a file can become unreadable for good (BreakRead)
          FailAfterWrite    \* BOOLEAN: an upload can error after its write landed; upload_from_edit
                            \* then reads the server copy back: when it is the snapshot the upload
                            \* is reported as done (recovered), otherwise it is an error and the
                            \* baseline stays old (off for the liveness configs: it doubles their size)

NoVer == -1
Locs == {"none", "tmp", "orphan", "kept", "gone"}
\* tmp: in this process's session folder (it owns the lock). orphan: in a session folder no
\* process owns (after a crash, or after a failed move into edit-kept). kept: in edit-kept
\* (a Stop-editing copy, or recovered by the sweep). gone: removed.
Reasons == {"None", "Saved", "Failed", "Declined", "ServerChanged", "TooLarge", "ReadFailed"}

VARIABLES
    fs,        \* file -> record, see below
    link,      \* "Up" | "Connecting" | "Waiting" | "Down": FilesView.link (Waiting: down, an automatic reconnect is pending)
    pending,   \* an automatic reconnect is scheduled or under way (AutoReconnect::is_pending)
    proc,      \* "run" | "dead": the app process
    crashes,   \* crashes so far
    todo,      \* orphan folders the start-up sweep of this process has not looked at yet
    ask,       \* the "Stop editing with changes not uploaded?" question is open
    askset     \* the files that question named

vars == <<fs, link, pending, proc, crashes, todo, ask, askset>>

\* The fields of fs[f]:
\*   loc   where the user's file is (Locs)
\*   ver   version of the local file; srv version the server has of it (from our uploads)
\*   rem   the server file as someone else left it: "same" | "changed" | "notfile"
\*   mark  the .synced marker: version when it last matched, as the sweep reads it (disk)
\*   dis   ghost: the user chose to discard this file's unsent edit
\*   live  an EditSession exists for it; the fields below are that session's
\*   up    EditSession.uploaded: version when the file last matched the server
\*   hnd   local_handled, seen  local_seen (NoVer = None)
\*   uph   "idle" | "read" (in_flight, reading the snapshot) | "up" (upload task running)
\*         | "ack" (the task finished; EditUploaded not handled yet)
\*   snap  the version being uploaded; out  what the task found; frc  an "Overwrite" upload
\*   cfl   conflict.is_some(); dlg  the conflict question is on screen
\*   why   unsent_reason; whyc  why is for the current version; retry  retry_when_idle; tasks  upload
\*   tasks running; own  see above; rbad  reading the file fails for good (LastingReadError only)

\* What a session leaves behind when it ends is blanked, so states that differ only in
\* leftovers are one state. ver, srv, mark and dis stay.
Blank == [live |-> FALSE, rem |-> "same", up |-> 0, hnd |-> 0, seen |-> NoVer,
          uph |-> "idle", snap |-> NoVer, out |-> "none", frc |-> FALSE, cfl |-> FALSE,
          dlg |-> FALSE, why |-> "None", whyc |-> FALSE, retry |-> FALSE, tasks |-> 0,
          own |-> FALSE, rbad |-> FALSE]
FileInit == [loc |-> "none", ver |-> 0, srv |-> 0, mark |-> 0, dis |-> FALSE,
             live |-> FALSE, rem |-> "same", up |-> 0, hnd |-> 0, seen |-> NoVer,
             uph |-> "idle", snap |-> NoVer, out |-> "none", frc |-> FALSE, cfl |-> FALSE,
             dlg |-> FALSE, why |-> "None", whyc |-> FALSE, retry |-> FALSE, tasks |-> 0,
             own |-> FALSE, rbad |-> FALSE]

Init ==
    /\ fs = [f \in Files |-> FileInit]
    /\ link = "Up" /\ pending = FALSE /\ proc = "run" /\ crashes = 0 /\ todo = {}
    /\ ask = FALSE /\ askset = {}

\* r with the fields of b replaced.
Merge(r, b) == [k \in DOMAIN r |-> IF k \in DOMAIN b THEN b[k] ELSE r[k]]
\* The session ends; the file goes to newloc. `w`: an upload task still running when the
\* session is stopped or the process dies may have landed on the server (the task is only
\* cancelled; its result is ignored).
Ended(r, newloc, w) ==
    LET landed == w /\ r.uph = "up" /\ (r.frc \/ (r.rem = "same" /\ ~r.own))
    IN Merge([r EXCEPT !.loc = newloc, !.srv = IF landed THEN r.snap ELSE r.srv], Blank)

\* derive_edit_state(...).is_unsent(): not Synced.
Unsent(r) == r.ver # r.up \/ r.cfl
UnsentSet == {f \in Files : fs[f].live /\ Unsent(fs[f])}
LiveSet == {f \in Files : fs[f].live}

Set(f, upd) == fs' = [fs EXCEPT ![f] = Merge(fs[f], upd)]
Rest == UNCHANGED <<link, pending, proc, crashes, todo, ask, askset>>

---------------------------------------------------------------------------
\* The user and the server.

\* "Edit locally": the download finished and activate() made a session (mark_synced_file).
StartEdit(f) ==
    /\ fs[f].loc = "none" /\ link = "Up"
    /\ Set(f, [loc |-> "tmp", live |-> TRUE, ver |-> 0, srv |-> 0, up |-> 0, mark |-> 0,
               hnd |-> 0, rem |-> "same"])
    /\ Rest

\* The editor saves the file. The editor may still have an orphaned file open after a crash.
Save(f) ==
    /\ fs[f].loc \in {"tmp", "orphan"} /\ fs[f].ver < MaxVer
    /\ Set(f, [ver |-> fs[f].ver + 1, whyc |-> FALSE])
    /\ Rest

\* Somebody else changes or replaces the file on the server (from another place, any time).
ServerChange(f) ==
    /\ fs[f].loc \in {"tmp", "orphan"} /\ fs[f].rem = "same"
    /\ \E k \in {"changed", "notfile"} : Set(f, [rem |-> k])
    /\ Rest

---------------------------------------------------------------------------
\* poll_edits / on_edit_polled / on_edit_read / the upload task / Msg::EditUploaded

\* One poll tick for one file. The Read decision needs the link up (`self.link != Link::Up`
\* skips) and no upload, conflict or open question for that file.
Poll(f) ==
    LET r == fs[f] IN
    /\ r.live /\ link = "Up" /\ r.uph = "idle" /\ ~r.cfl /\ ~r.dlg
    \* A stamp that is not the handled one: the reason on screen is for an older save, forget it.
    /\ IF r.ver = r.hnd THEN Set(f, [seen |-> NoVer])                       \* PollStep::Idle
       ELSE IF r.seen = r.ver
            THEN Set(f, [uph |-> "read", snap |-> r.ver, why |-> "None", whyc |-> FALSE]) \* PollStep::Read
       ELSE Set(f, [seen |-> r.ver, why |-> "None", whyc |-> FALSE])        \* PollStep::Wait
    /\ Rest

\* The snapshot read finished and the connection is gone: nothing is uploaded, the file stays
\* as it was (in_flight cleared, nothing handled).
ReadNoClient(f) ==
    /\ fs[f].live /\ fs[f].uph = "read" /\ link # "Up"
    /\ Set(f, [uph |-> "idle", snap |-> NoVer])
    /\ Rest

\* The file changed during the read: tried again on the next polls.
ReadFail(f) ==
    /\ fs[f].live /\ fs[f].uph = "read" /\ link = "Up" /\ ~fs[f].rbad
    /\ Set(f, [uph |-> "idle", snap |-> NoVer, seen |-> NoVer])
    /\ Rest

\* The file becomes unreadable for good (permissions changed, a disk fault), only when
\* LastingReadError. (A passing Io error is treated like a changed file: ReadFail.)
BreakRead(f) ==
    /\ LastingReadError /\ fs[f].live /\ ~fs[f].rbad
    /\ Set(f, [rbad |-> TRUE])
    /\ Rest

\* The same step for a lasting error: on_edit_read -> EditSession::read_failed. The stamp is
\* handled (no more reads of it) and the reason is shown; a new save is read again.
ReadBad(f) ==
    /\ fs[f].live /\ fs[f].uph = "read" /\ link = "Up" /\ fs[f].rbad
    /\ Set(f, [uph |-> "idle", hnd |-> fs[f].snap, snap |-> NoVer, seen |-> NoVer,
               why |-> "ReadFailed", whyc |-> (fs[f].snap = fs[f].ver)])
    /\ Rest

\* EditReadError::TooLarge: the stamp is handled and a reason shown.
ReadTooLarge(f) ==
    /\ fs[f].live /\ fs[f].uph = "read" /\ link = "Up" /\ ~fs[f].rbad
    /\ Set(f, [uph |-> "idle", hnd |-> fs[f].snap, snap |-> NoVer, seen |-> NoVer,
               why |-> "TooLarge", whyc |-> (fs[f].snap = fs[f].ver)])
    /\ Rest

\* The snapshot is read and differs from the server's content: runtime::spawn(upload_from_edit).
ReadOk(f) ==
    /\ fs[f].live /\ fs[f].uph = "read" /\ link = "Up" /\ ~fs[f].rbad
    /\ Set(f, [uph |-> "up", frc |-> FALSE, tasks |-> fs[f].tasks + 1])
    /\ Rest

\* upload_from_edit on the server: it checks the server copy against the session's baseline
\* first, then writes it (replacing it); or the transfer fails, before the write or after it
\* (the final lstat can fail once the rename landed). Then upload_from_edit reads the server
\* copy back (landed_copy): when it is the snapshot the upload is reported as done with the new
\* baseline (recovered, same as a plain success); when that read fails too (the connection is
\* gone) the error stands and the baseline stays old (`own`). With own set, the next upload finds
\* the server copy different from the baseline and reports a conflict that is only our own
\* earlier write (a follow-up, see specs/README.md).
UploadStep(f) ==
    LET r == fs[f]
        canwrite == (r.rem = "same" /\ (~r.own \/ r.frc)) \/ (r.frc /\ r.rem = "changed")
    IN
    /\ r.live /\ r.uph = "up"
    /\ \/ Set(f, [uph |-> "ack", out |-> "fail"])
       \/ /\ canwrite /\ FailAfterWrite   \* an error after the write, the server copy read back: recovered
          /\ Set(f, [uph |-> "ack", out |-> "ok", srv |-> r.snap, rem |-> "same", own |-> FALSE])
       \/ /\ canwrite /\ FailAfterWrite   \* the same error, and the read back fails too
          /\ Set(f, [uph |-> "ack", out |-> "fail", srv |-> r.snap, rem |-> "same", own |-> TRUE])
       \/ /\ canwrite
          /\ Set(f, [uph |-> "ack", out |-> "ok", srv |-> r.snap, rem |-> "same", own |-> FALSE])
       \/ /\ ~r.frc /\ (r.rem = "changed" \/ (r.own /\ r.rem = "same"))
          /\ Set(f, [uph |-> "ack", out |-> "conflict"])
       \/ /\ r.rem = "notfile"
          /\ Set(f, [uph |-> "ack", out |-> "notfile"])
    /\ Rest

\* Msg::EditUploaded: finish_upload, end_upload, then the result.
Ack(f) ==
    LET r == fs[f]
        replaced == r.retry          \* end_upload() returns it and spends it
        common == [uph |-> "idle", tasks |-> 0, retry |-> FALSE, seen |-> NoVer,
                   snap |-> NoVer, out |-> "none", frc |-> FALSE]
    IN
    /\ r.live /\ r.uph = "ack"
    /\ CASE r.out = "ok" ->                          \* mark_uploaded: stamp, marker, no reason
              Set(f, [hnd |-> r.snap, up |-> r.snap, mark |-> r.snap,
                                    why |-> "None", whyc |-> FALSE, cfl |-> FALSE,
                                    dlg |-> FALSE] @@ common)
         [] r.out = "conflict" ->                    \* the conflict question opens
              Set(f, [hnd |-> r.snap, why |-> "Declined", whyc |-> (r.snap = r.ver), cfl |-> TRUE,
                                    dlg |-> TRUE] @@ common)
         [] r.out = "notfile" ->
              Set(f, [hnd |-> r.snap, why |-> "ServerChanged", whyc |-> (r.snap = r.ver), cfl |-> FALSE,
                                    dlg |-> FALSE] @@ common)
         [] r.out = "fail" ->    \* a connection replaced while it ran: left unhandled
              Set(f, [hnd |-> IF replaced THEN r.up ELSE r.snap,
                                    why |-> "Failed", whyc |-> (r.snap = r.ver), cfl |-> FALSE,
                                    dlg |-> FALSE] @@ common)
    /\ Rest

\* The conflict question: "Overwrite" (force_upload_edit). Needs the client and no upload.
Overwrite(f) ==
    LET r == fs[f] IN
    /\ r.live /\ r.dlg /\ link = "Up" /\ r.uph = "idle"
    /\ Set(f, [dlg |-> FALSE, uph |-> "up", frc |-> TRUE, snap |-> r.hnd,
               tasks |-> r.tasks + 1])
    /\ Rest

\* "Overwrite" with no connection: the conflict is dropped ("Not connected").
OverwriteNoClient(f) ==
    /\ fs[f].live /\ fs[f].dlg /\ link # "Up"
    /\ Set(f, [dlg |-> FALSE, cfl |-> FALSE])
    /\ Rest

\* The conflict question: "Cancel": the server copy stays, the reason is Declined.
Decline(f) ==
    /\ fs[f].live /\ fs[f].dlg
    /\ Set(f, [dlg |-> FALSE, cfl |-> FALSE, why |-> "Declined", whyc |-> (fs[f].hnd = fs[f].ver)])
    /\ Rest

---------------------------------------------------------------------------
\* Link changes: FilesView::set_link, attach.

\* set_link(Connecting): sessions stay; the questions are closed and their conflicts dropped
\* (close_edit_conflict_dialogs_for_link_change, EditSession::drop_conflict_to_reask), so
\* the next rearm uploads the file again and the upload asks again if the server still differs.
\* A conflict with no question open is an Overwrite upload running: it stays.
Connecting ==
    /\ link # "Connecting"
    /\ link' = "Connecting"
    /\ fs' = [f \in Files |-> IF fs[f].dlg THEN [fs[f] EXCEPT !.dlg = FALSE, !.cfl = FALSE, !.hnd = fs[f].up, !.seen = NoVer, !.why = "Saved", !.whyc = FALSE] ELSE fs[f]]
    /\ UNCHANGED <<pending, proc, crashes, todo, ask, askset>>

\* set_link(WaitingReconnect): the connection dropped and an automatic reconnect is scheduled
\* (Link::lost(why, true); link_step = Nothing). Like Connecting for the sessions: they stay,
\* the questions close, uploads wait (the poll reads nothing while the link is not Up).
LinkWaiting ==
    /\ link \in {"Up", "Connecting"}
    /\ link' = "Waiting" /\ pending' = TRUE
    /\ fs' = [f \in Files |-> IF fs[f].dlg THEN [fs[f] EXCEPT !.dlg = FALSE, !.cfl = FALSE, !.hnd = fs[f].up, !.seen = NoVer, !.why = "Saved", !.whyc = FALSE] ELSE fs[f]]
    /\ UNCHANGED <<proc, crashes, todo, ask, askset>>

\* StopAll(mode, fail, land, chosen): stop_all_keeping ("keep") or stop_all ("discard") on every live
\* session. A file the server does not have that cannot be moved to edit-kept stays in its
\* session folder (fail), which nobody owns any more.
StopAll(mode, fail, land, chosen) ==
    fs' = [f \in Files |->
        LET r == fs[f] IN
        IF ~r.live THEN r
        ELSE IF mode = "discard" THEN [Ended(r, "gone", (f \in land)) EXCEPT !.dis = r.dis \/ f \in chosen]
        ELSE IF ~Unsent(r) THEN Ended(r, "gone", (f \in land))
        ELSE IF f \in fail THEN Ended(r, "orphan", (f \in land))
        ELSE Ended(r, "kept", (f \in land))]
\* The choices: which unsent files cannot be moved, which running uploads had landed.
Fails == SUBSET UnsentSet
Lands == SUBSET {f \in Files : fs[f].live /\ fs[f].uph = "up"}

\* link_step(.., Down) = StopKeepingUnsent: stop_edits_keeping_unsent.
LinkDown ==
    /\ link # "Down"
    /\ link' = "Down" /\ pending' = FALSE
    /\ \E fail \in Fails, land \in Lands : StopAll("keep", fail, land, {})
    /\ UNCHANGED <<proc, crashes, todo, ask, askset>>

\* The automatic reconnect is cancelled, declined or gives up, or an attempt is cancelled
\* (SshView::cancel_auto_reconnect, the one helper, which also settles the browser link via
\* files_reconnect_ended and Link::without_reconnect): the link goes Down for good and the sessions
\* stop. It is LinkDown with a reconnect pending; there is no way to end the pending reconnect
\* that leaves the link Waiting (PendingEndsWithTheLink).
ReconnectCancelled ==
    /\ pending
    /\ LinkDown

\* A new SFTP session (attach, or set_link Up = link_step Resume): rearm_unsent.
Rearm(r) ==
    IF ~r.live THEN r
    ELSE IF r.uph # "idle" THEN [r EXCEPT !.retry = TRUE]
    ELSE IF r.cfl THEN r
    ELSE IF r.hnd # r.up THEN [r EXCEPT !.hnd = r.up, !.seen = NoVer, !.why = "Saved", !.whyc = FALSE]
    ELSE r

LinkUp ==
    /\ link' = "Up" /\ pending' = FALSE
    /\ fs' = [f \in Files |-> Rearm(fs[f])]
    /\ UNCHANGED <<proc, crashes, todo, ask, askset>>

---------------------------------------------------------------------------
\* "Stop editing", pane or window close, crash and restart.

\* stop_editing_clicked: nothing unsent: stop; else ask.
StopClick ==
    /\ LiveSet # {} /\ ~ask
    /\ IF UnsentSet = {}
       THEN /\ \E land \in Lands : StopAll("discard", {}, land, {})
            /\ UNCHANGED <<ask, askset>>
       ELSE /\ ask' = TRUE /\ askset' = UnsentSet /\ UNCHANGED fs
    /\ UNCHANGED <<link, pending, proc, crashes, todo>>

\* "Keep copy and stop".
AskKeep ==
    /\ ask
    /\ ask' = FALSE /\ askset' = {}
    /\ \E fail \in Fails, land \in Lands : StopAll("keep", fail, land, {})
    /\ UNCHANGED <<link, pending, proc, crashes, todo>>

\* "Discard changes": when other files are unsent now (or fewer), the question is asked again.
AskDiscard ==
    /\ ask
    /\ IF UnsentSet = askset \/ UnsentSet = {}
       THEN /\ ask' = FALSE /\ askset' = {}
            /\ \E land \in Lands : StopAll("discard", {}, land, askset)
       ELSE /\ askset' = UnsentSet /\ UNCHANGED <<fs, ask>>
    /\ UNCHANGED <<link, pending, proc, crashes, todo>>

AskCancel ==
    /\ ask
    /\ ask' = FALSE /\ askset' = {}
    /\ UNCHANGED <<fs, link, pending, proc, crashes, todo>>

\* shutdown, Drop, keep_unsent_before_drop: stop_edits_keeping_quietly.
CloseView ==
    /\ \E fail \in Fails, land \in Lands : StopAll("keep", fail, land, {})
    /\ ask' = FALSE /\ askset' = {}
    /\ UNCHANGED <<link, pending, proc, crashes, todo>>

\* The process dies: every session ends where it stands. The lock goes with it, so each folder
\* is unowned. Disk files, markers and the server stay.
Crash ==
    /\ proc = "run" /\ crashes < MaxCrash
    /\ crashes' = crashes + 1 /\ proc' = "dead" /\ link' = "Down" /\ pending' = FALSE
    /\ ask' = FALSE /\ askset' = {} /\ todo' = {}
    /\ \E land \in Lands :
         fs' = [f \in Files |-> IF fs[f].live THEN Ended(fs[f], "orphan", (f \in land)) ELSE fs[f]]

\* The next start: sweep_once_in_background will look at the folders that exist now.
Restart ==
    /\ proc = "dead"
    /\ proc' = "run" /\ link' = "Connecting" /\ pending' = FALSE
    /\ todo' = {f \in Files : fs[f].loc = "orphan"}
    /\ UNCHANGED <<fs, crashes, ask, askset>>

\* sweep_stale_sessions for one unowned folder: unsent_in_stale_session reads the marker, not
\* the session. A file edited after its last sync is moved to edit-kept ("recovered-...")
\* first; when the move fails the folder is left for the next start. Then the folder goes.
Sweep(f) ==
    /\ proc = "run" /\ f \in todo
    /\ todo' = todo \ {f}
    /\ IF fs[f].loc # "orphan" THEN UNCHANGED fs
       ELSE IF fs[f].ver # fs[f].mark
       THEN \/ Set(f, [loc |-> "kept"])
            \/ UNCHANGED fs
       ELSE Set(f, [loc |-> "gone"])
    /\ UNCHANGED <<link, pending, proc, crashes, ask, askset>>

Next ==
    \/ Crash \/ Restart
    \/ \E f \in Files : ServerChange(f) \/ Sweep(f)
    \/ /\ proc = "run"
       /\ \/ \E f \in Files :
                StartEdit(f) \/ Save(f) \/ Poll(f) \/ ReadNoClient(f) \/ ReadFail(f)
                \/ BreakRead(f) \/ ReadBad(f) \/ ReadTooLarge(f) \/ ReadOk(f) \/ UploadStep(f) \/ Ack(f)
                \/ Overwrite(f) \/ OverwriteNoClient(f) \/ Decline(f)
          \/ Connecting \/ LinkWaiting \/ ReconnectCancelled \/ LinkDown \/ LinkUp
          \/ StopClick \/ AskKeep \/ AskDiscard \/ AskCancel \/ CloseView

\* Assumptions for the liveness checks: the app's own steps run eventually (the poll, the
\* snapshot read once it can succeed, the upload and its result); the user answers an open
\* question; a crashed process starts again and sweeps.
Fairness ==
    /\ \A f \in Files :
         /\ WF_vars(Poll(f)) /\ SF_vars(ReadOk(f)) /\ WF_vars(ReadNoClient(f))
         /\ WF_vars(ReadBad(f))   \* the app keeps trying; nothing makes a lasting error go away
         /\ WF_vars(UploadStep(f)) /\ WF_vars(Ack(f))
         /\ WF_vars(Overwrite(f) \/ OverwriteNoClient(f)) /\ WF_vars(Decline(f))
         /\ WF_vars(Sweep(f))
    /\ WF_vars(Restart)

Spec == Init /\ [][Next]_vars
\* The link does not stay in Connecting or Waiting, or flap into them for ever: from some point on
\* it is Up or Down (a reconnect that is pending is answered by an attempt, which ends in Up or
\* in a cancel or give-up, which is Down).
LiveSpec == Spec /\ Fairness /\ <>[](link \in {"Up", "Down"})

\* Files are interchangeable: TLC may check one order of them (safety only).
FileSymmetry == Permutations(Files)

---------------------------------------------------------------------------
\* Safety (plain words in specs/README.md).

TypeOK ==
    /\ link \in {"Up", "Connecting", "Waiting", "Down"} /\ pending \in BOOLEAN /\ proc \in {"run", "dead"}
    /\ \A f \in Files :
         LET r == fs[f] IN
         /\ r.loc \in Locs /\ r.rem \in {"same", "changed", "notfile"}
         /\ r.ver \in 0..MaxVer /\ r.srv \in 0..r.ver
         /\ r.up \in 0..MaxVer /\ r.mark \in 0..MaxVer /\ r.hnd \in 0..MaxVer
         /\ r.seen \in -1..MaxVer /\ r.why \in Reasons /\ r.whyc \in BOOLEAN
         /\ r.own \in BOOLEAN /\ r.rbad \in BOOLEAN
         /\ r.uph \in {"idle", "read", "up", "ack"}

\* An edit the server does not have is never removed, except one the user chose to discard.
\* A copy in edit-kept, and a file left in an unowned folder (the sweep recovers it), are not
\* removed.
NoLostEdit == \A f \in Files : fs[f].loc = "gone" => (fs[f].srv = fs[f].ver \/ fs[f].dis)

\* A link that waits for a reconnect has one pending, and a reconnect is pending only while the link
\* is Waiting or Connecting: the sessions only wait while something is coming
\* (link_step(WaitingReconnect) = Nothing).
WaitingHasPending == link = "Waiting" => pending
PendingOnlyWhileReconnecting == pending => link \in {"Waiting", "Connecting"}

\* No step ends the pending reconnect and leaves the link Waiting: the bug class where a cancel
\* clears the state machine but not the browser's link (SshView::cancel_auto_reconnect settles
\* both; a bare cancel did not).
PendingEndsWithTheLink == [][pending /\ ~pending' => link' # "Waiting"]_vars

\* Two uploads of one file never run at once.
NoOverlappingUploads == \A f \in Files : fs[f].tasks <= 1

\* The session record and the folder agree: a live session is in the folder this process owns
\* and only a live session is; a finished session has no leftovers (no upload, no conflict).
SessionMatchesFolder ==
    \A f \in Files :
        /\ (fs[f].live <=> fs[f].loc = "tmp")
        /\ ~fs[f].live => (fs[f].uph = "idle" /\ ~fs[f].cfl /\ ~fs[f].dlg /\ fs[f].tasks = 0)

\* The conflict question is only on screen while the session has the conflict.
QuestionHasConflict == \A f \in Files : fs[f].dlg => fs[f].cfl

\* "Uploaded" is never ahead of the server, and neither is the marker the sweep trusts.
UploadedIsTruthful == \A f \in Files : fs[f].up <= fs[f].srv /\ fs[f].mark <= fs[f].srv

\* The upload task count is what the stage says. (This and NoOverlappingUploads check the spec's
\* own bookkeeping, tasks; the code's guard is in_flight. See specs/README.md.)
TaskCountMatches ==
    \A f \in Files : fs[f].tasks = IF fs[f].uph \in {"up", "ack"} THEN 1 ELSE 0

\* Action property: a copy in edit-kept stays there (the sweep and Stop editing never touch it).
KeptIsNeverRemoved == [][\A f \in Files : fs[f].loc = "kept" => fs'[f].loc = "kept"]_vars

---------------------------------------------------------------------------
\* Liveness.

\* The conflict question, or a reason for the version now in the file. A reason for an older
\* version (the code keeps unsent_reason when the file is saved again) is no answer for the
\* new save.
Shown(r) == r.cfl \/ (r.why \in {"Failed", "Declined", "ServerChanged", "TooLarge", "ReadFailed"} /\ r.whyc)

\* Every saved edit ends uploaded, or shown on screen as failed, declined or conflicted for
\* this version, or the session ends (the file is kept, or a crash left it for the sweep).
SavedEditSettles ==
    \A f \in Files :
        (fs[f].live /\ fs[f].ver # fs[f].up)
            ~> (~fs[f].live \/ fs[f].ver = fs[f].up \/ Shown(fs[f]))

\* A conflict reported is a change someone else made. Fails with FailAfterWrite (RemoteEditBaseline.cfg):
\* an upload that errors after its write landed, and whose server copy cannot be read back either,
\* leaves the baseline old; the next save is reported as changed on the server.
ConflictIsReal == \A f \in Files : fs[f].out = "conflict" => fs[f].rem = "changed"

\* A conflict is answered (Overwrite or Cancel) or its session ends.
ConflictGetsAnswered ==
    \A f \in Files : fs[f].cfl ~> (~fs[f].cfl \/ ~fs[f].live)
=============================================================================
