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
(* Left out (see specs/README.md): `register` and `register_if_epoch`      *)
(* (post-connect registration by the app), unpooled leases' own counter,  *)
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
    nFlights,   \* flight ids handed out so far
    out,        \* flight id -> what its watch channel carries
    nConns,     \* connections opened so far
    open,       \* conn -> TRUE while its transport is up
    pooled,     \* conn -> TRUE once inserted into the pool
    insEpoch,   \* conn -> the epoch it was inserted at
    pending,    \* conns with a polite disconnect spawned and not yet run
    polite,     \* conn -> polite disconnects spawned by the pool (not close_all)
    holds,      \* client -> conn -> leases this client holds
    pc, start, fl, mine,   \* per client: program counter, start epoch, flight, new conn
    badLend, badDisc       \* ghosts: a lease lent from a non-Active entry; a polite
                           \* disconnect spawned while some client still held a lease

vars == <<epoch, entry, recs, flight, nFlights, out, nConns, open, pooled, insEpoch,
          pending, polite, holds, pc, start, fl, mine, badLend, badDisc>>

RECURSIVE SumOver(_, _)
SumOver(S, n) == IF S = {} THEN 0
                 ELSE LET c == CHOOSE x \in S : TRUE IN holds[c][n] + SumOver(S \ {c}, n)
Held(n) == SumOver(Clients, n)

Init ==
    /\ epoch = 0 /\ entry = None /\ recs = [n \in {} |-> 0]
    /\ flight = None /\ nFlights = 0 /\ out = [f \in {} |-> O("pending")]
    /\ nConns = 0 /\ open = [n \in Conns |-> FALSE] /\ pooled = [n \in Conns |-> FALSE]
    /\ insEpoch = [n \in Conns |-> 0] /\ pending = {} /\ polite = [n \in Conns |-> 0]
    /\ holds = [c \in Clients |-> [n \in Conns |-> 0]]
    /\ pc = [c \in Clients |-> "idle"] /\ start = [c \in Clients |-> 0]
    /\ fl = [c \in Clients |-> None] /\ mine = [c \in Clients |-> None]
    /\ badLend = FALSE /\ badDisc = FALSE

\* Record helpers (PoolState::mark_draining, mark_disconnected).
SetPhase(r, n, p) == [r EXCEPT ![n].phase = p]
Draining(r, n) == IF n \in DOMAIN r /\ r[n].phase = "Active" THEN SetPhase(r, n, "Draining") ELSE r
Disconnected(r, n) == IF n \in DOMAIN r THEN [r EXCEPT ![n].phase = "Disconnected", ![n].watcher = FALSE] ELSE r
Without(r, n) == [m \in DOMAIN r \ {n} |-> r[m]]
SetOut(f, o) == IF f \in DOMAIN out THEN [out EXCEPT ![f] = o] ELSE out

\* A polite disconnect spawned by the pool for conn n (spawn_detached(c.disconnect())).
Spawn(n) == /\ pending' = pending \cup {n}
            /\ polite' = [polite EXCEPT ![n] = @ + 1]
            /\ badDisc' = (badDisc \/ Held(n) > 0)

Lend(c, n) == \* add_lease + the new SharedSshLease held by c
    /\ recs' = [recs EXCEPT ![n].leases = @ + 1]
    /\ holds' = [holds EXCEPT ![c][n] = @ + 1]
    /\ badLend' = (badLend \/ recs[n].phase # "Active")

---------------------------------------------------------------------------
\* acquire_or_connect_with_wait_if

Begin(c) == \* `let start_epoch = self.epoch();`
    /\ pc[c] = "idle" /\ \A n \in Conns : holds[c][n] < MaxHeld
    /\ start' = [start EXCEPT ![c] = epoch] /\ pc' = [pc EXCEPT ![c] = "step"]
    /\ UNCHANGED <<epoch, entry, recs, flight, nFlights, out, nConns, open, pooled, insEpoch,
                   pending, polite, holds, fl, mine, badLend, badDisc>>

Step(c) == \* one pass of the loop's locked section
    /\ pc[c] = "step"
    /\ IF epoch # start[c] THEN                                  \* Step::Unpooled
          /\ pc' = [pc EXCEPT ![c] = "idle"]
          /\ UNCHANGED <<entry, recs, flight, nFlights, out, holds, fl, badLend>>
       ELSE IF entry # None THEN
          IF entry \in DOMAIN recs /\ recs[entry].phase = "Active" /\ open[entry]
          THEN /\ Lend(c, entry)                                 \* Step::Hit
               /\ pc' = [pc EXCEPT ![c] = "idle"]
               /\ UNCHANGED <<entry, flight, nFlights, out, fl>>
          ELSE /\ entry' = None                                  \* Step::Retry
               /\ recs' = Disconnected(recs, entry)
               /\ UNCHANGED <<pc, flight, nFlights, out, holds, fl, badLend>>
       ELSE IF flight # None THEN                                \* Step::Follower
          /\ fl' = [fl EXCEPT ![c] = flight] /\ pc' = [pc EXCEPT ![c] = "follow"]
          /\ UNCHANGED <<entry, recs, flight, nFlights, out, holds, badLend>>
       ELSE                                                      \* Step::Leader
          /\ flight' = nFlights + 1 /\ nFlights' = nFlights + 1
          /\ out' = [f \in DOMAIN out \cup {nFlights + 1} |-> IF f = nFlights + 1 THEN O("pending") ELSE out[f]]
          /\ fl' = [fl EXCEPT ![c] = nFlights + 1] /\ pc' = [pc EXCEPT ![c] = "lead"]
          /\ UNCHANGED <<entry, recs, holds, badLend>>
    /\ UNCHANGED <<epoch, nConns, open, pooled, insEpoch, pending, polite, start, mine, badDisc>>

\* The leader's connect future resolves with a connection.
LeadOk(c) ==
    /\ pc[c] = "lead" /\ nConns < MaxConns
    /\ nConns' = nConns + 1 /\ open' = [open EXCEPT ![nConns + 1] = TRUE]
    /\ mine' = [mine EXCEPT ![c] = nConns + 1] /\ pc' = [pc EXCEPT ![c] = "connected"]
    /\ UNCHANGED <<epoch, entry, recs, flight, nFlights, out, pooled, insEpoch, pending, polite,
                   holds, start, fl, badLend, badDisc>>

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
    /\ pc' = [pc EXCEPT ![c] = "idle"]
    /\ UNCHANGED <<epoch, entry, recs, nFlights, nConns, open, pooled, insEpoch, pending, polite,
                   holds, start, fl, mine, badLend, badDisc>>

\* should_pool(&conn) answered false: the connection stays unpooled.
NotPooled(c) ==
    /\ pc[c] = "connected"
    /\ EndFlight(c, O("Detached"))
    /\ pc' = [pc EXCEPT ![c] = "idle"]
    /\ UNCHANGED <<epoch, entry, recs, nFlights, nConns, open, pooled, insEpoch, pending, polite,
                   holds, start, fl, mine, badLend, badDisc>>

\* `let still_pooled = { ... }` in its own lock.
StillPooled(c) ==
    /\ pc[c] = "connected"
    /\ IF epoch = start[c] /\ flight = fl[c]
       THEN /\ pc' = [pc EXCEPT ![c] = "insert"] /\ UNCHANGED <<flight, out>>
       ELSE /\ out' = SetOut(fl[c], O("Detached")) /\ pc' = [pc EXCEPT ![c] = "idle"]
            /\ UNCHANGED flight
    /\ UNCHANGED <<epoch, entry, recs, nFlights, nConns, open, pooled, insEpoch, pending, polite,
                   holds, start, fl, mine, badLend, badDisc>>

\* insert_entry_if_epoch(Some(start_epoch), key, conn, Some(id)), then tx.send(outcome).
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
               /\ insEpoch' = [insEpoch EXCEPT ![n] = epoch]
               /\ holds' = [holds EXCEPT ![c][n] = 1]
               /\ out' = SetOut(fl[c], Ready(n))
               /\ IF dropOld /\ recs[old].phase # "Disconnected" /\ open[old]
                  THEN Spawn(old)
                  ELSE UNCHANGED <<pending, polite, badDisc>>
    /\ pc' = [pc EXCEPT ![c] = "idle"]
    /\ UNCHANGED <<epoch, nFlights, nConns, open, start, fl, mine, badLend>>

\* A follower wakes on its flight's outcome.
Follow(c) ==
    /\ pc[c] = "follow" /\ out[fl[c]].kind # "pending"
    /\ LET o == out[fl[c]] IN
       IF o.kind \in {"Detached", "Failed"} THEN
          /\ pc' = [pc EXCEPT ![c] = "idle"] /\ UNCHANGED <<recs, holds, badLend>>
       ELSE IF o.kind = "LeaderDropped" THEN
          /\ pc' = [pc EXCEPT ![c] = IF epoch # start[c] THEN "idle" ELSE "step"]
          /\ UNCHANGED <<recs, holds, badLend>>
       ELSE \* Ready(weak): try_lease_entry
          LET n == o.conn IN
          IF open[n] /\ n \in DOMAIN recs /\ recs[n].phase = "Active"
          THEN /\ Lend(c, n) /\ pc' = [pc EXCEPT ![c] = "idle"]
          ELSE /\ pc' = [pc EXCEPT ![c] = IF epoch # start[c] THEN "idle" ELSE "step"]
               /\ UNCHANGED <<recs, holds, badLend>>
    /\ UNCHANGED <<epoch, entry, flight, nFlights, out, nConns, open, pooled, insEpoch, pending,
                   polite, start, fl, mine, badDisc>>

---------------------------------------------------------------------------
\* Leases held by a client: Clone, Drop, detach_lease.

Clone(c, n) ==
    /\ pooled[n] /\ holds[c][n] > 0 /\ holds[c][n] < MaxHeld
    /\ holds' = [holds EXCEPT ![c][n] = @ + 1]
    \* `st.add_lease(entry.id).unwrap_or(1)`: no record, nothing counted.
    /\ recs' = IF n \in DOMAIN recs THEN [recs EXCEPT ![n].leases = @ + 1] ELSE recs
    /\ UNCHANGED <<epoch, entry, flight, nFlights, out, nConns, open, pooled, insEpoch, pending,
                   polite, pc, start, fl, mine, badLend, badDisc>>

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
                    \* holds' already has this lease gone: count what the others still hold.
                    /\ badDisc' = (badDisc \/ Held(n) > 1)
               ELSE UNCHANGED <<pending, polite, badDisc>>
    /\ UNCHANGED <<epoch, flight, nFlights, out, nConns, open, pooled, insEpoch, pc, start, fl,
                   mine, badLend>>

DetachLease(c, n) ==
    /\ pooled[n] /\ holds[c][n] > 0
    /\ recs' = Draining(recs, n)
    /\ entry' = IF entry = n THEN None ELSE entry
    /\ UNCHANGED <<epoch, flight, nFlights, out, nConns, open, pooled, insEpoch, pending, polite,
                   holds, pc, start, fl, mine, badLend, badDisc>>

---------------------------------------------------------------------------
\* Pool-wide operations and the environment.

Evict ==
    /\ entry # None
    /\ recs' = Draining(recs, entry) /\ entry' = None
    /\ UNCHANGED <<epoch, flight, nFlights, out, nConns, open, pooled, insEpoch, pending, polite,
                   holds, pc, start, fl, mine, badLend, badDisc>>

DetachAll ==
    /\ epoch < MaxEpoch
    /\ epoch' = epoch + 1 /\ entry' = None
    /\ recs' = [n \in DOMAIN recs |-> IF recs[n].phase = "Active"
                                      THEN [recs[n] EXCEPT !.phase = "Draining"] ELSE recs[n]]
    /\ flight' = None /\ out' = IF flight # None THEN SetOut(flight, O("Detached")) ELSE out
    /\ UNCHANGED <<nFlights, nConns, open, pooled, insEpoch, pending, polite, holds, pc, start,
                   fl, mine, badLend, badDisc>>

\* close_all / close_all_in_background: every recorded conn is disconnected now, leased or not.
CloseAll ==
    /\ epoch < MaxEpoch
    /\ epoch' = epoch + 1 /\ entry' = None
    /\ recs' = [n \in DOMAIN recs |-> [recs[n] EXCEPT !.phase = "Disconnected", !.watcher = FALSE]]
    /\ open' = [n \in Conns |-> IF n \in DOMAIN recs /\ recs[n].phase # "Disconnected"
                                THEN FALSE ELSE open[n]]
    /\ flight' = None /\ out' = IF flight # None THEN SetOut(flight, O("Detached")) ELSE out
    /\ UNCHANGED <<nFlights, nConns, pooled, insEpoch, pending, polite, holds, pc, start, fl, mine,
                   badLend, badDisc>>

\* The transport is lost (network, server).
Lose(n) ==
    /\ open[n] /\ open' = [open EXCEPT ![n] = FALSE]
    /\ UNCHANGED <<epoch, entry, recs, flight, nFlights, out, nConns, pooled, insEpoch, pending,
                   polite, holds, pc, start, fl, mine, badLend, badDisc>>

\* spawn_loss_watcher: the watcher task sees the loss (unless aborted).
LossWatch(n) ==
    /\ ~open[n] /\ n \in DOMAIN recs /\ recs[n].watcher
    /\ recs' = IF entry = n THEN Draining([recs EXCEPT ![n].watcher = FALSE], n)
               ELSE [recs EXCEPT ![n].watcher = FALSE]
    /\ entry' = IF entry = n THEN None ELSE entry
    /\ UNCHANGED <<epoch, flight, nFlights, out, nConns, open, pooled, insEpoch, pending, polite,
                   holds, pc, start, fl, mine, badLend, badDisc>>

\* A spawned polite disconnect runs.
Disconnect(n) ==
    /\ n \in pending
    /\ pending' = pending \ {n} /\ open' = [open EXCEPT ![n] = FALSE]
    /\ UNCHANGED <<epoch, entry, recs, flight, nFlights, out, nConns, pooled, insEpoch, polite,
                   holds, pc, start, fl, mine, badLend, badDisc>>

ClientNext(c) ==
    \/ Begin(c) \/ Step(c) \/ LeadOk(c) \/ LeadErr(c) \/ NotPooled(c) \/ StillPooled(c)
    \/ Insert(c) \/ Follow(c)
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
         /\ WF_vars(Insert(c)) /\ WF_vars(LeadOk(c) \/ LeadErr(c))
    /\ \A n \in Conns : WF_vars(Disconnect(n)) /\ WF_vars(LossWatch(n))

Spec == Init /\ [][Next]_vars /\ Fairness

\* Clients are interchangeable: TLC may check one order of them (safety only).
ClientSymmetry == Permutations(Clients)

---------------------------------------------------------------------------
\* Safety (plain words in specs/README.md).

LeaseCountIsExact == \A n \in DOMAIN recs : recs[n].leases = Held(n)
LeaseHasRecord == \A c \in Clients, n \in Conns : holds[c][n] > 0 => n \in DOMAIN recs
IndexHoldsOnlyActive == entry # None => entry \in DOMAIN recs /\ recs[entry].phase = "Active"
NeverLendFromNonActive == ~badLend
NoPoliteDisconnectWhileLeased == ~badDisc
AtMostOnePoliteDisconnect == \A n \in Conns : polite[n] <= 1
IndexIsCurrentEpoch == entry # None => insEpoch[entry] = epoch

\* Liveness.
\* A pooled transport that nobody leases any more is eventually closed (no leaked connection).
NoLeak == \A n \in Conns : (pooled[n] /\ open[n] /\ Held(n) = 0) ~> ~open[n]
\* A task waiting behind a leader eventually stops waiting.
FollowersFinish == \A c \in Clients : pc[c] = "follow" ~> pc[c] # "follow"
=============================================================================
