------------------------------ MODULE SshPool ------------------------------
(***************************************************************************)
(* The shared SSH connection pool: crates/nekoterm-core/src/ssh/pool.rs.   *)
(*                                                                         *)
(* One share key (keys never interact in the pool). Each step below is one *)
(* critical section under the pool lock, or one await point between them,  *)
(* so TLC explores every order in which tasks can reach the lock.          *)
(* Names follow the code: entry = PoolState.entries[key], recs =           *)
(* PoolState.records, flight = PoolState.in_flight[key].                   *)
(*                                                                         *)
(* Left out (see specs/README.md): plain `register` (the app only calls   *)
(* `register_if_epoch`, modelled by RegBegin), `get`, unpooled leases'   *)
(* own counter, a failed `try_spawn` of the loss watcher,                *)
(* keys that grant forwarding (never pooled), `close_all` awaiting its     *)
(* disconnects, the `leases_tx` watch, and the content of SshError.        *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets, TLC

CONSTANTS Clients,     \* tasks that acquire, clone and drop leases
          MaxConns,    \* connections the leaders may open in one behaviour
          MaxEpoch,    \* how many detach_all / close_all may happen
          MaxHeld      \* leases one client may hold on one connection

None == 0
Conns == 1..MaxConns
\* Flight ids are reused once nothing refers to them (the code's ids grow; only identity matters),
\* which keeps the state space finite: at most one flight per waiting client plus the current one.
FlightIds == 1..(Cardinality(Clients) + 1)
Phases == {"Active", "Draining", "Disconnected"}
\* What a flight's watch channel carries: [kind |-> "pending" | "ready" | "Detached" | "Failed"
\* | "LeaderDropped", conn |-> the conn for "ready", else None].
O(k) == [kind |-> k, conn |-> None]
Ready(n) == [kind |-> "ready", conn |-> n]

VARIABLES
    epoch,      \* PoolState.epoch
    entry,      \* the conn in the key index, or None
    recs,       \* conn -> [leases, phase, watcher] for conns that still have a record
    flight,     \* the in-flight flight id for the key, or None
    out,        \* flight id -> what its watch channel carries
    nConns,     \* connections opened so far
    open,       \* conn -> TRUE while its transport is up
    pooled,     \* conn -> TRUE once inserted into the pool
    insEpoch,   \* conn -> the epoch it was inserted at
    pending,    \* conns with a polite disconnect spawned and not yet run
    polite,     \* conn -> polite disconnects spawned by the pool (not close_all)
    holds,      \* client -> conn -> leases this client holds
    pc, start, fl, mine,   \* per client: program counter, start epoch, flight, new conn
    badDisc                \* ghost: a polite disconnect spawned while a client held a lease

vars == <<epoch, entry, recs, flight, out, nConns, open, pooled, insEpoch,
          pending, polite, holds, pc, start, fl, mine, badDisc>>

RECURSIVE SumOver(_, _)
SumOver(S, n) == IF S = {} THEN 0
                 ELSE LET c == CHOOSE x \in S : TRUE IN holds[c][n] + SumOver(S \ {c}, n)
Held(n) == SumOver(Clients, n)

Init ==
    /\ epoch = 0 /\ entry = None /\ recs = [n \in {} |-> 0]
    /\ flight = None /\ out = [f \in FlightIds |-> O("unused")]
    /\ nConns = 0 /\ open = [n \in Conns |-> FALSE] /\ pooled = [n \in Conns |-> FALSE]
    /\ insEpoch = [n \in Conns |-> 0] /\ pending = {} /\ polite = [n \in Conns |-> 0]
    /\ holds = [c \in Clients |-> [n \in Conns |-> 0]]
    /\ pc = [c \in Clients |-> "idle"] /\ start = [c \in Clients |-> 0]
    /\ fl = [c \in Clients |-> None] /\ mine = [c \in Clients |-> None]
    /\ badDisc = FALSE

\* Record helpers (PoolState::mark_draining, mark_disconnected).
SetPhase(r, n, p) == [r EXCEPT ![n].phase = p]
Draining(r, n) == IF n \in DOMAIN r /\ r[n].phase = "Active" THEN SetPhase(r, n, "Draining") ELSE r
Disconnected(r, n) == IF n \in DOMAIN r THEN [r EXCEPT ![n].phase = "Disconnected", ![n].watcher = FALSE] ELSE r
Without(r, n) == [m \in DOMAIN r \ {n} |-> r[m]]
SetOut(f, o) == IF f \in DOMAIN out THEN [out EXCEPT ![f] = o] ELSE out
\* The flight ids something still refers to: the key's flight and those of clients in an acquire.
UsesFlight == {"follow", "lead", "connected", "insert"}
Referenced == ({flight} \cup {fl[c] : c \in {d \in Clients : pc[d] \in UsesFlight}}) \ {None}

\* A polite disconnect spawned by the pool for conn n (spawn_detached(c.disconnect())).
Spawn(n) == /\ pending' = pending \cup {n}
            /\ polite' = [polite EXCEPT ![n] = @ + 1]
            /\ badDisc' = (badDisc \/ Held(n) > 0)

Lend(c, n) == \* add_lease + the new SharedSshLease held by c
    /\ recs' = [recs EXCEPT ![n].leases = @ + 1]
    /\ holds' = [holds EXCEPT ![c][n] = @ + 1]

---------------------------------------------------------------------------
\* acquire_or_connect_with_wait_if

Begin(c) == \* `let start_epoch = self.epoch();`
    /\ pc[c] = "idle" /\ \A n \in Conns : holds[c][n] < MaxHeld
    /\ start' = [start EXCEPT ![c] = epoch] /\ pc' = [pc EXCEPT ![c] = "step"]
    /\ UNCHANGED <<epoch, entry, recs, flight, out, nConns, open, pooled, insEpoch,
                   pending, polite, holds, fl, mine, badDisc>>

Step(c) == \* one pass of the loop's locked section
    /\ pc[c] = "step"
    /\ IF epoch # start[c] THEN                                  \* Step::Unpooled
          /\ pc' = [pc EXCEPT ![c] = "done"]
          /\ UNCHANGED <<entry, recs, flight, out, holds, fl>>
       ELSE IF entry # None THEN
          IF entry \in DOMAIN recs /\ recs[entry].phase = "Active" /\ open[entry]
          THEN /\ Lend(c, entry)                                 \* Step::Hit
               /\ pc' = [pc EXCEPT ![c] = "done"]
               /\ UNCHANGED <<entry, flight, out, fl>>
          ELSE /\ entry' = None                                  \* Step::Retry
               /\ recs' = Disconnected(recs, entry)
               /\ UNCHANGED <<pc, flight, out, holds, fl>>
       ELSE IF flight # None THEN                                \* Step::Follower
          /\ fl' = [fl EXCEPT ![c] = flight] /\ pc' = [pc EXCEPT ![c] = "follow"]
          /\ UNCHANGED <<entry, recs, flight, out, holds>>
       ELSE                                                      \* Step::Leader
          /\ LET f == CHOOSE g \in FlightIds \ Referenced : TRUE IN
               /\ flight' = f
               /\ out' = [g \in FlightIds |-> IF g = f THEN O("pending")
                                               ELSE IF g \in Referenced THEN out[g] ELSE O("unused")]
               /\ fl' = [fl EXCEPT ![c] = f] /\ pc' = [pc EXCEPT ![c] = "lead"]
          /\ UNCHANGED <<entry, recs, holds>>
    /\ UNCHANGED <<epoch, nConns, open, pooled, insEpoch, pending, polite, start, mine, badDisc>>

\* register_if_epoch (ssh_view.rs, quick connect that asked for the user name): the app reads
\* `pool.epoch()`, connects outside any flight, then registers the connection under the key.
RegBegin(c) ==
    /\ pc[c] = "idle" /\ nConns < MaxConns
    /\ \A n \in Conns : holds[c][n] < MaxHeld
    /\ nConns' = nConns + 1 /\ open' = [open EXCEPT ![nConns + 1] = TRUE]
    /\ start' = [start EXCEPT ![c] = epoch] /\ fl' = [fl EXCEPT ![c] = None]
    /\ mine' = [mine EXCEPT ![c] = nConns + 1] /\ pc' = [pc EXCEPT ![c] = "insert"]
    /\ UNCHANGED <<epoch, entry, recs, flight, out, pooled, insEpoch, pending, polite,
                   holds, badDisc>>

\* The leader's connect future resolves with a connection.
LeadOk(c) ==
    /\ pc[c] = "lead" /\ nConns < MaxConns
    /\ nConns' = nConns + 1 /\ open' = [open EXCEPT ![nConns + 1] = TRUE]
    /\ mine' = [mine EXCEPT ![c] = nConns + 1] /\ pc' = [pc EXCEPT ![c] = "connected"]
    /\ UNCHANGED <<epoch, entry, recs, flight, out, pooled, insEpoch, pending, polite,
                   holds, start, fl, badDisc>>

\* Remove our own in-flight entry and publish an outcome (Err path, FlightGuard::drop,
\* should_pool = false, still_pooled = false).
EndFlight(c, o) ==
    /\ flight' = IF flight = fl[c] THEN None ELSE flight
    /\ out' = SetOut(fl[c], o)

\* The connect future fails, is cancelled, or the leader's future is dropped.
LeadErr(c) ==
    /\ pc[c] = "lead"
    /\ \E kind \in {"Failed", "Cancelled"} :
         EndFlight(c, O(IF epoch # start[c] THEN "Detached"
                        ELSE IF kind = "Cancelled" THEN "LeaderDropped" ELSE "Failed"))
    /\ pc' = [pc EXCEPT ![c] = "done"]
    /\ UNCHANGED <<epoch, entry, recs, nConns, open, pooled, insEpoch, pending, polite,
                   holds, start, fl, mine, badDisc>>

\* should_pool(&conn) answered false: the connection stays unpooled.
NotPooled(c) ==
    /\ pc[c] = "connected"
    /\ EndFlight(c, O("Detached"))
    /\ pc' = [pc EXCEPT ![c] = "done"]
    /\ UNCHANGED <<epoch, entry, recs, nConns, open, pooled, insEpoch, pending, polite,
                   holds, start, fl, mine, badDisc>>

\* `let still_pooled = { ... }` in its own lock.
StillPooled(c) ==
    /\ pc[c] = "connected"
    /\ IF epoch = start[c] /\ flight = fl[c]
       THEN /\ pc' = [pc EXCEPT ![c] = "insert"] /\ UNCHANGED <<flight, out>>
       ELSE /\ out' = SetOut(fl[c], O("Detached")) /\ pc' = [pc EXCEPT ![c] = "done"]
            /\ UNCHANGED flight
    /\ UNCHANGED <<epoch, entry, recs, nConns, open, pooled, insEpoch, pending, polite,
                   holds, start, fl, mine, badDisc>>

\* insert_entry_if_epoch(Some(start_epoch), key, conn, flight id or None), then tx.send(outcome).
\* With fl[c] = None (RegBegin) the flight and outcome parts do nothing.
Insert(c) ==
    /\ pc[c] = "insert"
    /\ LET n == mine[c]
           old == entry
           r1 == Draining(recs, old)
           \* `st.leases_of(old.id) > 0` reads the recorded count, not the true one
           dropOld == old # None /\ old \in DOMAIN recs /\ recs[old].leases = 0
           r2 == IF dropOld THEN Without(r1, old) ELSE r1
       IN IF epoch # start[c]
          THEN /\ out' = SetOut(fl[c], O("Detached"))
               /\ UNCHANGED <<entry, recs, flight, pooled, insEpoch, pending, polite, holds, badDisc>>
          ELSE /\ flight' = IF flight = fl[c] THEN None ELSE flight
               /\ entry' = n
               /\ recs' = [m \in DOMAIN r2 \cup {n} |->
                             IF m = n THEN [leases |-> 1, phase |-> "Active", watcher |-> TRUE]
                             ELSE r2[m]]
               /\ pooled' = [pooled EXCEPT ![n] = TRUE]
               /\ insEpoch' = [insEpoch EXCEPT ![n] = start[c]]  \* the epoch the task read before connecting
               /\ holds' = [holds EXCEPT ![c][n] = 1]
               /\ out' = SetOut(fl[c], Ready(n))
               /\ IF dropOld /\ recs[old].phase # "Disconnected" /\ open[old]
                  THEN Spawn(old)
                  ELSE UNCHANGED <<pending, polite, badDisc>>
    /\ pc' = [pc EXCEPT ![c] = "done"]
    /\ UNCHANGED <<epoch, nConns, open, start, fl, mine>>

\* A follower wakes on its flight's outcome.
Follow(c) ==
    /\ pc[c] = "follow" /\ out[fl[c]].kind # "pending"
    /\ LET o == out[fl[c]] IN
       IF o.kind \in {"Detached", "Failed"} THEN
          /\ pc' = [pc EXCEPT ![c] = "done"] /\ UNCHANGED <<recs, holds>>
       ELSE IF o.kind = "LeaderDropped" THEN
          /\ pc' = [pc EXCEPT ![c] = IF epoch # start[c] THEN "done" ELSE "step"]
          /\ UNCHANGED <<recs, holds>>
       ELSE \* Ready(weak): try_lease_entry
          LET n == o.conn IN
          IF open[n] /\ n \in DOMAIN recs /\ recs[n].phase = "Active"
          THEN /\ Lend(c, n) /\ pc' = [pc EXCEPT ![c] = "done"]
          ELSE /\ pc' = [pc EXCEPT ![c] = IF epoch # start[c] THEN "done" ELSE "step"]
               /\ UNCHANGED <<recs, holds>>
    /\ UNCHANGED <<epoch, entry, flight, out, nConns, open, pooled, insEpoch, pending,
                   polite, start, fl, mine, badDisc>>

\* The acquire has returned: the task forgets its start epoch, flight and connection, so states
\* that differ only in those leftovers are one state.
Finish(c) ==
    /\ pc[c] = "done"
    /\ pc' = [pc EXCEPT ![c] = "idle"] /\ start' = [start EXCEPT ![c] = 0]
    /\ fl' = [fl EXCEPT ![c] = None] /\ mine' = [mine EXCEPT ![c] = None]
    \* outcomes nobody waits on any more are forgotten too
    /\ out' = [g \in FlightIds |->
                 IF g \in ({flight} \cup {fl[d] : d \in {e \in Clients \ {c} : pc[e] \in UsesFlight}})
                 THEN out[g] ELSE O("unused")]
    /\ UNCHANGED <<epoch, entry, recs, flight, nConns, open, pooled, insEpoch, pending,
                   polite, holds, badDisc>>

---------------------------------------------------------------------------
\* Leases held by a client: Clone, Drop, detach_lease.

Clone(c, n) ==
    /\ pooled[n] /\ holds[c][n] > 0 /\ holds[c][n] < MaxHeld
    /\ holds' = [holds EXCEPT ![c][n] = @ + 1]
    \* `st.add_lease(entry.id).unwrap_or(1)`: no record, nothing counted.
    /\ recs' = IF n \in DOMAIN recs THEN [recs EXCEPT ![n].leases = @ + 1] ELSE recs
    /\ UNCHANGED <<epoch, entry, flight, out, nConns, open, pooled, insEpoch, pending,
                   polite, pc, start, fl, mine, badDisc>>

Drop(c, n) ==
    /\ pooled[n] /\ holds[c][n] > 0
    /\ holds' = [holds EXCEPT ![c][n] = @ - 1]
    /\ IF n \in DOMAIN recs /\ recs[n].leases > 1
       THEN /\ recs' = [recs EXCEPT ![n].leases = @ - 1]
            /\ UNCHANGED <<entry, pending, polite, badDisc>>
       ELSE /\ entry' = IF entry = n THEN None ELSE entry
            /\ recs' = Without(recs, n)
            /\ IF n \in DOMAIN recs /\ recs[n].phase # "Disconnected" /\ open[n]
               THEN /\ pending' = pending \cup {n}
                    /\ polite' = [polite EXCEPT ![n] = @ + 1]
                    \* Held(n) still counts the lease being dropped: more than 1 means others hold it.
                    /\ badDisc' = (badDisc \/ Held(n) > 1)
               ELSE UNCHANGED <<pending, polite, badDisc>>
    /\ UNCHANGED <<epoch, flight, out, nConns, open, pooled, insEpoch, pc, start, fl,
                   mine>>

DetachLease(c, n) ==
    /\ pooled[n] /\ holds[c][n] > 0
    /\ recs' = Draining(recs, n)
    /\ entry' = IF entry = n THEN None ELSE entry
    /\ UNCHANGED <<epoch, flight, out, nConns, open, pooled, insEpoch, pending, polite,
                   holds, pc, start, fl, mine, badDisc>>

---------------------------------------------------------------------------
\* Pool-wide operations and the environment.

Evict ==
    /\ entry # None
    /\ recs' = Draining(recs, entry) /\ entry' = None
    /\ UNCHANGED <<epoch, flight, out, nConns, open, pooled, insEpoch, pending, polite,
                   holds, pc, start, fl, mine, badDisc>>

DetachAll ==
    /\ epoch < MaxEpoch
    /\ epoch' = epoch + 1 /\ entry' = None
    /\ recs' = [n \in DOMAIN recs |-> IF recs[n].phase = "Active"
                                      THEN [recs[n] EXCEPT !.phase = "Draining"] ELSE recs[n]]
    /\ flight' = None /\ out' = IF flight # None THEN SetOut(flight, O("Detached")) ELSE out
    /\ UNCHANGED <<nConns, open, pooled, insEpoch, pending, polite, holds, pc, start,
                   fl, mine, badDisc>>

\* close_all / close_all_in_background: every recorded conn is disconnected now, leased or not.
CloseAll ==
    /\ epoch < MaxEpoch
    /\ epoch' = epoch + 1 /\ entry' = None
    /\ recs' = [n \in DOMAIN recs |-> [recs[n] EXCEPT !.phase = "Disconnected", !.watcher = FALSE]]
    /\ open' = [n \in Conns |-> IF n \in DOMAIN recs /\ recs[n].phase # "Disconnected"
                                THEN FALSE ELSE open[n]]
    /\ flight' = None /\ out' = IF flight # None THEN SetOut(flight, O("Detached")) ELSE out
    /\ UNCHANGED <<nConns, pooled, insEpoch, pending, polite, holds, pc, start, fl, mine,
                   badDisc>>

\* The transport is lost (network, server).
Lose(n) ==
    /\ open[n] /\ open' = [open EXCEPT ![n] = FALSE]
    /\ UNCHANGED <<epoch, entry, recs, flight, out, nConns, pooled, insEpoch, pending,
                   polite, holds, pc, start, fl, mine, badDisc>>

\* spawn_loss_watcher: the watcher task sees the loss (unless aborted).
LossWatch(n) ==
    /\ ~open[n] /\ n \in DOMAIN recs /\ recs[n].watcher
    /\ recs' = IF entry = n THEN Draining([recs EXCEPT ![n].watcher = FALSE], n)
               ELSE [recs EXCEPT ![n].watcher = FALSE]
    /\ entry' = IF entry = n THEN None ELSE entry
    /\ UNCHANGED <<epoch, flight, out, nConns, open, pooled, insEpoch, pending, polite,
                   holds, pc, start, fl, mine, badDisc>>

\* A spawned polite disconnect runs.
Disconnect(n) ==
    /\ n \in pending
    /\ pending' = pending \ {n} /\ open' = [open EXCEPT ![n] = FALSE]
    /\ UNCHANGED <<epoch, entry, recs, flight, out, nConns, pooled, insEpoch, polite,
                   holds, pc, start, fl, mine, badDisc>>

ClientNext(c) ==
    \/ Begin(c) \/ RegBegin(c) \/ Step(c) \/ LeadOk(c) \/ LeadErr(c) \/ NotPooled(c) \/ StillPooled(c)
    \/ Insert(c) \/ Follow(c) \/ Finish(c)
    \/ \E n \in Conns : Clone(c, n) \/ Drop(c, n) \/ DetachLease(c, n)

Next ==
    \/ \E c \in Clients : ClientNext(c)
    \/ Evict \/ DetachAll \/ CloseAll
    \/ \E n \in Conns : Lose(n) \/ LossWatch(n) \/ Disconnect(n)

\* The pool's own steps run eventually; users, the network and the leader's choice of
\* outcome are free. A leader's connect eventually ends one way or the other.
Fairness ==
    /\ \A c \in Clients :
         /\ WF_vars(Step(c)) /\ WF_vars(Follow(c)) /\ WF_vars(StillPooled(c) \/ NotPooled(c))
         /\ WF_vars(Insert(c)) /\ WF_vars(LeadOk(c) \/ LeadErr(c)) /\ WF_vars(Finish(c))
    /\ \A n \in Conns : WF_vars(Disconnect(n)) /\ WF_vars(LossWatch(n))

Spec == Init /\ [][Next]_vars /\ Fairness

\* Clients are interchangeable: TLC may check one order of them (safety only).
ClientSymmetry == Permutations(Clients)

\* What identifies a state for TLC (safety configs): leftovers of finished acquires (an idle
\* client's start epoch, flight and connection, outcomes nobody waits on) are blanked.
Canonical ==
    <<epoch, entry, recs, flight,
      [f \in FlightIds |-> IF f \in Referenced THEN out[f] ELSE O("unused")],
      nConns, open, pooled, insEpoch, pending, polite, holds, pc,
      [c \in Clients |-> IF pc[c] = "idle" THEN 0 ELSE start[c]],
      [c \in Clients |-> IF pc[c] \in UsesFlight THEN fl[c] ELSE None],
      [c \in Clients |-> IF pc[c] \in {"connected", "insert"} THEN mine[c] ELSE None],
      badDisc>>

---------------------------------------------------------------------------
\* Safety (plain words in specs/README.md).

LeaseCountIsExact == \A n \in DOMAIN recs : recs[n].leases = Held(n)
LeaseHasRecord == \A c \in Clients, n \in Conns : holds[c][n] > 0 => n \in DOMAIN recs
IndexHoldsOnlyActive == entry # None => entry \in DOMAIN recs /\ recs[entry].phase = "Active"
NoPoliteDisconnectWhileLeased == ~badDisc
AtMostOnePoliteDisconnect == \A n \in Conns : polite[n] <= 1
IndexIsCurrentEpoch == entry # None => insEpoch[entry] = epoch

\* Liveness.
\* A pooled transport that nobody leases any more is eventually closed (no leaked connection).
NoLeak == \A n \in Conns : (pooled[n] /\ open[n] /\ Held(n) = 0) ~> ~open[n]
\* A task waiting behind a leader eventually stops waiting.
FollowersFinish == \A c \in Clients : pc[c] = "follow" ~> pc[c] # "follow"
=============================================================================
