---------------------------- MODULE LogRotation ----------------------------
(***************************************************************************)
(* Session-log rotation against a second session claiming the same planned *)
(* name: crates/nekoterm-core/src/log/mod.rs, `rotate()` and               *)
(* `open_session_file()` with `unique` set.                                *)
(*                                                                         *)
(* Session A owns the planned file P (x.log) and rotates it with keep = 1: *)
(* the shift moves P to P1 (x.log.1), then `create_new(P)`. Session B      *)
(* opens a log with the same planned name: it skips P when a rotated       *)
(* sibling exists, else tries `create_new(P)`, and on "exists" takes a     *)
(* unique name U (x-<token>.log).                                          *)
(*                                                                         *)
(* SharedLock = TRUE: both sessions are in one process and the per-folder  *)
(* lock makes each claim and each rotation one step. FALSE: two processes, *)
(* no lock in common.                                                      *)
(*                                                                         *)
(* Left out: keep > 1, the 32-try limit on unique names, I/O errors, the   *)
(* retry after a failed shift, and B rotating later.                       *)
(***************************************************************************)
CONSTANT SharedLock
VARIABLES owner,  \* file name -> session, for the files that exist
          a, b,   \* program counters of A and B
          lock    \* who holds the folder lock: "none", "A" or "B"
vars == <<owner, a, b, lock>>

Files == {"P", "P1", "U"}
Nobody == "-"

Init == /\ owner = [f \in Files |-> IF f = "P" THEN "A" ELSE Nobody]
        /\ a = "idle" /\ b = "idle" /\ lock = "none"

Exists(f) == owner[f] # Nobody
Take(who) == IF SharedLock THEN lock = "none" ELSE TRUE
Hold(who) == lock' = IF SharedLock THEN who ELSE lock
Release == lock' = IF SharedLock THEN "none" ELSE lock

\* rotate::shift: P -> P1.
AShift == /\ a = "idle" /\ Take("A") /\ Hold("A")
          /\ a' = "shifted"
          /\ owner' = [owner EXCEPT !["P1"] = owner["P"], !["P"] = Nobody]
          /\ UNCHANGED b
\* open_private(path, exclusive = true) after the shift.
ACreate == /\ a = "shifted" /\ Release /\ UNCHANGED b
           /\ IF Exists("P")
              THEN /\ a' = "stopped" /\ UNCHANGED owner
              ELSE /\ a' = "done" /\ owner' = [owner EXCEPT !["P"] = "A"]

\* rotated_siblings_exist(path)
BCheck == /\ b = "idle" /\ Take("B") /\ Hold("B")
          /\ b' = IF Exists("P1") THEN "unique" ELSE "tryP"
          /\ UNCHANGED <<owner, a>>
\* open_private(path, exclusive = true) on the planned name.
BCreate == /\ b = "tryP" /\ UNCHANGED a
           /\ IF Exists("P")
              THEN /\ b' = "unique" /\ UNCHANGED <<owner, lock>>
              ELSE /\ b' = "open" /\ Release /\ owner' = [owner EXCEPT !["P"] = "B"]
\* with_unique_part(...): a name nobody has.
BUnique == /\ b = "unique" /\ b' = "open" /\ Release /\ UNCHANGED a
           /\ owner' = [owner EXCEPT !["U"] = "B"]

Next == AShift \/ ACreate \/ BCheck \/ BCreate \/ BUnique
Spec == Init /\ [][Next]_vars

\* A rotating logger never stops because another session took its name.
RotationNeverStops == a # "stopped"
\* Every rotated file belongs to the session whose log it was.
RotatedFileIsOwn == Exists("P1") => owner["P1"] = "A"
\* Two sessions never write to one file: B's file is never A's.
OneWriterPerFile == b = "open" => \E f \in Files : owner[f] = "B"
=============================================================================
