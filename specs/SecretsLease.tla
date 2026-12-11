---------------------------- MODULE SecretsLease -----------------------------
(***************************************************************************)
(* The lock generation and leases on decrypted secrets:                    *)
(* crates/nekoterm-store/src/lease.rs (LockState, LockToken, Leased,       *)
(* LockWatch, Store::lease, Store::watch_lock) and the places in           *)
(* store.rs (with_conn, with_tx and friends) and vault.rs (Vault::lock, unlock, *)
(* clear_if / key_on) that move the generation and deliver to observers.   *)
(*                                                                         *)
(* One vault key (`vault_key`), one connection mutex (`conn`), and per     *)
(* task one lease cell and one lock watch. Every critical section under a  *)
(* Mutex is one step; every separate atomic operation (the `generation`    *)
(* fetch_add, the `changed_at` store, the `pending` store or swap) is a    *)
(* step of its own, so TLC tries every order in which threads reach them.  *)
(*                                                                         *)
(* Left out (see specs/README.md): the value inside a lease (only whether *)
(* it is still there), `Vault::reset` and `change_master_password` (they   *)
(* call `bump` inside a transaction exactly as the notice path does, but   *)
(* without `changed_at`), idle locks (they call `Vault::lock`), several    *)
(* leases or watches per task, a watch or lease dropped after `deliver`   *)
(* took its snapshot (the snapshot keeps it alive in the code), the        *)
(* database itself, and the content of errors.                             *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets, TLC

CONSTANTS Tasks,     \* threads that decrypt, lease, watch, lock and unlock
          MaxGen,    \* how many times the key may be dropped in one behaviour
          Leases,    \* TRUE: tasks lease values (FALSE in a liveness config that looks only at watches)
          Watches,   \* TRUE: tasks register lock watches (FALSE in a liveness config that looks only at leases)
          Unlocks,   \* TRUE: tasks also run `Vault::unlock` (its key derivation is a window a lock can land in)
          MaxReq,    \* how many times `Vault::lock` may be called in one behaviour (bounds lockReq)
          Churn      \* TRUE: tasks also release, drop and cross-read leases;
                     \* FALSE (liveness config): those steps are off, to keep the graph small

None == "none"
Obs == {"c", "w"} \times Tasks   \* observers: a task's lease cell ("c") and lock watch ("w")

VARIABLES
    gen,        \* LockState.generation (AtomicU64)
    hi,         \* ghost: the highest generation ever reached
    changedAt,  \* LockState.changed_at
    pending,    \* LockState.pending (AtomicBool)
    keyHeld,    \* Store.inner.vault_key holds a key
    stale,      \* another handle re-keyed the vault: the key we hold no longer matches
    conn,       \* the task that holds the connection mutex, or None
    taken,      \* how many times the key was dropped (bounds the run)
    reg,        \* LockState.observers: the observers registered (and still alive)
    cst, ctok,  \* task -> its lease cell: "none" | "held" | "wiped" | "released", and its token
    wst, wtok,  \* task -> its lock watch: "none" | "armed" | "fired", and its token
    wfires,     \* task -> how many times its watch callback ran
    pc,         \* task -> program counter
    tok,        \* task -> the LockToken it took and has not yet handed to a lease or watch
    bg,         \* task -> the generation its own fetch_add produced
    snap,       \* task -> the observers `deliver` collected and has not yet called
    noneSeen,   \* ghost: task's cell has already answered "no value"
    badWith,    \* ghost: `Leased::with` returned a value after the generation moved past the token
    badRevive,  \* ghost: a cell that answered "no value" later answered with a value
    uact,       \* task -> it is inside `Vault::unlock` (from before the derivation until the connection is released)
    lockReq,    \* LockState.lock_requests: how many times `Vault::lock` was called, key held or not
    usnap,      \* task -> the value of lockReq its unlock read as its first statement
    lkd,        \* ghost: a `Vault::lock` was called, key held or not, since the task's unlock read its snapshot
    viaLock,    \* task -> its delivery is the one `Vault::lock` runs after its own bump (`deliver_all`)
    badLockRet, \* ghost: a `Vault::lock` returned while an observer from before its bump still held a value / was armed
    badUnlock   \* ghost: an unlock stored its key although a lock was requested while it ran

LS == <<gen, hi, changedAt, pending, keyHeld, stale, conn, taken>>
OB == <<reg, cst, ctok, wst, wtok, wfires>>
UL == <<uact, usnap, viaLock, lkd, lockReq>>
TV == <<pc, tok, bg, snap, UL>>
GH2 == <<badLockRet, badUnlock>>
GH == <<noneSeen, badWith, badRevive, GH2>>
vars == <<LS, OB, TV, GH>>

Max(a, b) == IF a > b THEN a ELSE b

Init ==
    /\ gen = 0 /\ hi = 0 /\ changedAt = 0 /\ pending = FALSE /\ keyHeld = TRUE /\ stale = FALSE
    /\ conn = None /\ taken = 0 /\ reg = {}
    /\ cst = [t \in Tasks |-> "none"] /\ ctok = [t \in Tasks |-> 0]
    /\ wst = [t \in Tasks |-> "none"] /\ wtok = [t \in Tasks |-> 0] /\ wfires = [t \in Tasks |-> 0]
    /\ pc = [t \in Tasks |-> "idle"] /\ tok = [t \in Tasks |-> 0] /\ bg = [t \in Tasks |-> 0]
    /\ snap = [t \in Tasks |-> {}]
    /\ noneSeen = [t \in Tasks |-> FALSE] /\ badWith = FALSE /\ badRevive = FALSE
    /\ uact = [t \in Tasks |-> FALSE] /\ lockReq = 0 /\ usnap = [t \in Tasks |-> 0] /\ lkd = [t \in Tasks |-> FALSE] /\ viaLock = [t \in Tasks |-> FALSE]
    /\ badLockRet = FALSE /\ badUnlock = FALSE

---------------------------------------------------------------------------
\* Leased::with (also is_live, was_wiped_by_lock): under the cell's mutex, compare the cell's
\* token with the generation *now*, wipe a held value of an old generation, answer.
CellWith(o) ==
    /\ cst[o] # "none"
    /\ LET old == ctok[o] # gen
           s1 == IF old /\ cst[o] = "held" THEN "wiped" ELSE cst[o]
           some == s1 = "held"
       IN /\ cst' = [cst EXCEPT ![o] = s1]
          /\ badWith' = (badWith \/ (some /\ hi > ctok[o]))
          /\ noneSeen' = [noneSeen EXCEPT ![o] = @ \/ ~some]
          /\ badRevive' = (badRevive \/ (some /\ noneSeen[o]))

\* LockObserver::locked for observer o: a lease drops a held value; a watch runs its callback
\* once (the callback is taken out of its Option). Each acts only if its token is no longer current.
LeaseActs(o) == o[1] = "c" /\ cst[o[2]] = "held" /\ ctok[o[2]] # gen
WatchActs(o) == o[1] = "w" /\ wst[o[2]] = "armed" /\ wtok[o[2]] # gen
Locked(o) ==
    /\ cst' = IF LeaseActs(o) THEN [cst EXCEPT ![o[2]] = "wiped"] ELSE cst
    /\ wst' = IF WatchActs(o) THEN [wst EXCEPT ![o[2]] = "fired"] ELSE wst
    /\ wfires' = IF WatchActs(o) THEN [wfires EXCEPT ![o[2]] = @ + 1] ELSE wfires

---------------------------------------------------------------------------
\* Store::lease(token, value): lock_token(), the decryption, then the lease.

TakeTok(t) == \* Store::lock_token: one atomic load of the generation
    /\ Leases /\ pc[t] = "idle" /\ cst[t] = "none"
    /\ pc' = [pc EXCEPT ![t] = "dec"] /\ tok' = [tok EXCEPT ![t] = gen]
    /\ UNCHANGED <<LS, OB, bg, snap, GH, UL>>

\* Decrypt over-approximates the code: `Vault::get_on` runs inside `with_read_tx` (connection mutex
\* held) and `key_on` refuses a key the database no longer matches (vault.rs:148-170,
\* store.rs:233-245). Here the step runs outside the connection mutex and accepts a stale key
\* (`stale` is not looked at): more behaviours than the code has, so a pass still covers it.
Decrypt(t) == \* needs the key; without it the task gives up
    /\ pc[t] = "dec"
    /\ IF keyHeld THEN /\ pc' = [pc EXCEPT ![t] = "mk"] /\ UNCHANGED tok
       ELSE /\ pc' = [pc EXCEPT ![t] = "idle"] /\ tok' = [tok EXCEPT ![t] = 0]
    /\ UNCHANGED <<LS, OB, bg, snap, GH, UL>>

Mk(t) == \* Arc::new(Leased { token, slot }) and LockState::register (the observers mutex)
    /\ pc[t] = "mk"
    /\ cst' = [cst EXCEPT ![t] = "held"] /\ ctok' = [ctok EXCEPT ![t] = tok[t]]
    /\ reg' = reg \cup {<<"c", t>>}
    /\ noneSeen' = [noneSeen EXCEPT ![t] = FALSE]
    /\ pc' = [pc EXCEPT ![t] = "chk"] /\ tok' = [tok EXCEPT ![t] = 0]
    /\ UNCHANGED <<LS, wst, wtok, wfires, bg, snap, badWith, badRevive, GH2, UL>>

Chk(t) == \* `l.with(|_| ())`: the lock may have happened between taking the token and now
    /\ pc[t] = "chk"
    /\ CellWith(t)
    /\ pc' = [pc EXCEPT ![t] = "idle"]
    /\ UNCHANGED <<LS, reg, ctok, wst, wtok, wfires, tok, bg, snap, GH2, UL>>

UseCell(t, o) == \* any thread that holds the Arc calls with / is_live / was_wiped_by_lock
    /\ pc[t] = "idle" /\ CellWith(o)
    /\ UNCHANGED <<LS, reg, ctok, wst, wtok, wfires, TV, GH2>>

ReleaseCell(o) == \* Leased::release
    /\ cst[o] = "held" /\ cst' = [cst EXCEPT ![o] = "released"]
    /\ UNCHANGED <<LS, reg, ctok, wst, wtok, wfires, TV, GH>>

InSnapshot(o) == \E t \in Tasks : o \in snap[t]

DropCell(o) == \* the last Arc goes away: the Weak in `observers` dies
    /\ cst[o] # "none" /\ pc[o] # "chk" /\ ~InSnapshot(<<"c", o>>)
    /\ cst' = [cst EXCEPT ![o] = "none"] /\ ctok' = [ctok EXCEPT ![o] = 0]
    /\ reg' = reg \ {<<"c", o>>}
    /\ UNCHANGED <<LS, wst, wtok, wfires, TV, GH>>

---------------------------------------------------------------------------
\* Store::watch_lock(token, f): lock_token(), register, then `if !token.is_current() { w.locked() }`.

WTake(t) ==
    /\ Watches /\ pc[t] = "idle" /\ wst[t] = "none"
    /\ pc' = [pc EXCEPT ![t] = "wreg"] /\ tok' = [tok EXCEPT ![t] = gen]
    /\ UNCHANGED <<LS, OB, bg, snap, GH, UL>>

WReg(t) == \* Arc::new(LockWatch) and LockState::register
    /\ pc[t] = "wreg"
    /\ wst' = [wst EXCEPT ![t] = "armed"] /\ wtok' = [wtok EXCEPT ![t] = tok[t]]
    /\ reg' = reg \cup {<<"w", t>>}
    /\ pc' = [pc EXCEPT ![t] = "wchk"] /\ tok' = [tok EXCEPT ![t] = 0]
    /\ UNCHANGED <<LS, cst, ctok, wfires, bg, snap, GH, UL>>

WChk(t) == \* the token is no longer current: call the watch now (its own callback slot is taken once)
    /\ pc[t] = "wchk"
    /\ IF wtok[t] # gen THEN Locked(<<"w", t>>)
       ELSE UNCHANGED <<cst, wst, wfires>>
    /\ pc' = [pc EXCEPT ![t] = "idle"]
    /\ UNCHANGED <<LS, reg, ctok, wtok, tok, bg, snap, GH, UL>>

DropWatch(o) == \* dropping the guard cancels the callback
    /\ wst[o] # "none" /\ pc[o] # "wchk" /\ ~InSnapshot(<<"w", o>>)
    /\ wst' = [wst EXCEPT ![o] = "none"] /\ wtok' = [wtok EXCEPT ![o] = 0]
    /\ wfires' = [wfires EXCEPT ![o] = 0]
    /\ reg' = reg \ {<<"w", o>>}
    /\ UNCHANGED <<LS, cst, ctok, TV, GH>>

---------------------------------------------------------------------------
\* The connection mutex: Store::with_conn / with_tx / with_tx_then / with_tx_rollback /
\* with_read_tx. The closure runs with the mutex held (pc = "conn" and the "nb" steps), then the
\* guard is dropped, then `lock_state.deliver()` runs.

ConnEnter(t) ==
    /\ pc[t] = "idle" /\ conn = None
    /\ conn' = t /\ pc' = [pc EXCEPT ![t] = "conn"]
    /\ UNCHANGED <<gen, hi, changedAt, pending, keyHeld, stale, taken, OB, tok, bg, snap, GH, UL>>

\* Vault::key_on / state / unlock inside the closure notice that another handle re-keyed or reset
\* the vault: clear_if takes the key out of the slot (the slot mutex), drops it, then bump_changed.
NoticeBegin(t) ==
    /\ pc[t] = "conn" /\ keyHeld /\ stale /\ taken < MaxGen
    /\ keyHeld' = FALSE /\ stale' = FALSE /\ taken' = taken + 1
    /\ pc' = [pc EXCEPT ![t] = "nb1"]
    /\ UNCHANGED <<gen, hi, changedAt, pending, conn, OB, tok, bg, snap, GH, UL>>

\* bump_changed: `let g = generation.fetch_add(1) + 1;`
Nb1(t) ==
    /\ pc[t] = "nb1"
    /\ gen' = gen + 1 /\ hi' = Max(hi, gen + 1) /\ bg' = [bg EXCEPT ![t] = gen + 1]
    /\ pc' = [pc EXCEPT ![t] = "nb2"]
    /\ UNCHANGED <<changedAt, pending, keyHeld, stale, conn, taken, OB, tok, snap, GH, UL>>

Nb2(t) == \* `changed_at.store(g)`
    /\ pc[t] = "nb2"
    /\ changedAt' = bg[t] /\ pc' = [pc EXCEPT ![t] = "nb3"]
    /\ UNCHANGED <<gen, hi, pending, keyHeld, stale, conn, taken, OB, tok, bg, snap, GH, UL>>

Nb3(t) == \* `pending.store(true)`; back in the closure
    /\ pc[t] = "nb3"
    /\ pending' = TRUE /\ pc' = [pc EXCEPT ![t] = "conn"] /\ bg' = [bg EXCEPT ![t] = 0]
    /\ UNCHANGED <<gen, hi, changedAt, keyHeld, stale, conn, taken, OB, tok, snap, GH, UL>>

\* Vault::unlock. Its first statement reads the count of lock requests (UBegin), before anything that
\* can wait; then `with_conn(read_meta_on)` (UConn1: waits for the connection mutex, reads, releases),
\* then the key derivation (not a step: a lock can land anywhere in it), then `with_conn` with the
\* compare and the store under the slot mutex, which `lock` also holds when it counts: if the count
\* moved, the unlock fails with VaultLocked and stores nothing. Does not touch the generation.
UBegin(t) ==
    /\ Unlocks /\ pc[t] = "idle" /\ ~uact[t]
    /\ pc' = [pc EXCEPT ![t] = "uconn1"]
    /\ uact' = [uact EXCEPT ![t] = TRUE] /\ usnap' = [usnap EXCEPT ![t] = lockReq]
    /\ lkd' = [lkd EXCEPT ![t] = FALSE]
    /\ UNCHANGED <<LS, OB, tok, bg, snap, viaLock, lockReq, GH>>

UConn1(t) == \* with_conn(read_meta_on)
    /\ pc[t] = "uconn1" /\ conn = None
    /\ pc' = [pc EXCEPT ![t] = "uder"]
    /\ UNCHANGED <<LS, OB, tok, bg, snap, UL, GH>>

UEnter(t) == \* the closure of the second with_conn starts: the connection mutex is taken
    /\ pc[t] = "uder" /\ conn = None
    /\ conn' = t /\ pc' = [pc EXCEPT ![t] = "conn"]
    /\ UNCHANGED <<gen, hi, changedAt, pending, keyHeld, stale, taken, OB, tok, bg, snap, GH, UL>>

ConnUnlock(t) == \* under the slot mutex: compare the count, then set_cached
    /\ pc[t] = "conn" /\ uact[t] /\ lockReq = usnap[t]
    /\ keyHeld' = TRUE /\ stale' = FALSE
    /\ badUnlock' = (badUnlock \/ lkd[t])
    /\ UNCHANGED <<gen, hi, changedAt, pending, conn, taken, OB, TV, noneSeen, badWith, badRevive, badLockRet>>

ConnRelease(t) == \* the ConnGuard drops
    /\ pc[t] = "conn"
    /\ conn' = None /\ pc' = [pc EXCEPT ![t] = "d1"]
    /\ uact' = [uact EXCEPT ![t] = FALSE] /\ lkd' = [lkd EXCEPT ![t] = FALSE]
    /\ UNCHANGED <<gen, hi, changedAt, pending, keyHeld, stale, taken, OB, tok, bg, snap, GH, viaLock, usnap, lockReq>>

---------------------------------------------------------------------------
\* Vault::lock: under the slot mutex, count the lock request (every unlock that is running will
\* see it) and take the key; if there was one: bump (fetch_add, then pending.store), then
\* `deliver_all`, which skips the `pending` swap and goes straight to the snapshot, so it does not
\* depend on what other threads' `deliver` did. Takes no connection mutex.

Seen == [u \in Tasks |-> IF uact[u] THEN TRUE ELSE lkd[u]]

VLock(t) == \* a key was held
    /\ pc[t] = "idle" /\ keyHeld /\ taken < MaxGen /\ lockReq < MaxReq
    /\ keyHeld' = FALSE /\ stale' = FALSE /\ taken' = taken + 1
    /\ lockReq' = lockReq + 1 /\ lkd' = Seen /\ viaLock' = [viaLock EXCEPT ![t] = TRUE]
    /\ pc' = [pc EXCEPT ![t] = "vl1"]
    /\ UNCHANGED <<gen, hi, changedAt, pending, conn, OB, tok, bg, snap, GH, uact, usnap>>

VLockNoKey(t) == \* no key held (maybe one is being derived): only the request is counted
    /\ pc[t] = "idle" /\ ~keyHeld /\ lockReq < MaxReq
    /\ lockReq' = lockReq + 1 /\ lkd' = Seen
    /\ UNCHANGED <<LS, OB, pc, tok, bg, snap, GH, uact, usnap, viaLock>>

Vl1(t) == \* bump: `generation.fetch_add(1)`
    /\ pc[t] = "vl1"
    /\ gen' = gen + 1 /\ hi' = Max(hi, gen + 1) /\ bg' = [bg EXCEPT ![t] = gen + 1]
    /\ pc' = [pc EXCEPT ![t] = "vl2"]
    /\ UNCHANGED <<changedAt, pending, keyHeld, stale, conn, taken, OB, tok, snap, GH, UL>>

Vl2(t) == \* bump: `pending.store(true)`; then `deliver_all` (no swap of `pending`)
    /\ pc[t] = "vl2"
    /\ pending' = TRUE /\ pc' = [pc EXCEPT ![t] = "d2"]
    /\ UNCHANGED <<gen, hi, changedAt, keyHeld, stale, conn, taken, OB, tok, bg, snap, GH, UL>>

\* Another handle or process re-keys the vault: the key we hold no longer matches the database.
Rekey ==
    /\ keyHeld /\ ~stale /\ stale' = TRUE
    /\ UNCHANGED <<gen, hi, changedAt, pending, keyHeld, conn, taken, OB, TV, GH>>

---------------------------------------------------------------------------
\* LockState::deliver, run after the connection is released (or by Vault::lock directly).

\* Something registered before the lock's bump (token older than `g`) that still holds a value / is
\* still armed. Observers in the middle of their own registration (chk, wchk) are not counted: they
\* check their token themselves.
StaleBefore(g) ==
    \E o \in Tasks :
        \/ <<"c", o>> \in reg /\ pc[o] # "chk" /\ cst[o] = "held" /\ ctok[o] < g
        \/ <<"w", o>> \in reg /\ pc[o] # "wchk" /\ wst[o] = "armed" /\ wtok[o] < g

D1(t) == \* `if !self.pending.swap(false) { return; }` (`Vault::lock` does not come here; only the old
          \* flag-based lock did, and a lock that returns here is checked like one that returns from Run)
    /\ pc[t] = "d1"
    /\ IF pending THEN /\ pending' = FALSE /\ pc' = [pc EXCEPT ![t] = "d2"]
                      /\ UNCHANGED <<bg, viaLock, badLockRet>>
       ELSE /\ UNCHANGED pending /\ pc' = [pc EXCEPT ![t] = "idle"]
            /\ badLockRet' = (badLockRet \/ (viaLock[t] /\ StaleBefore(bg[t])))
            /\ viaLock' = [viaLock EXCEPT ![t] = FALSE]
            /\ bg' = [bg EXCEPT ![t] = IF viaLock[t] THEN 0 ELSE @]
    /\ UNCHANGED <<gen, hi, changedAt, keyHeld, stale, conn, taken, OB, tok, snap, noneSeen, badWith, badRevive, badUnlock, uact, usnap, lkd, lockReq>>

D2(t) == \* the observers mutex: drop dead Weaks, upgrade the rest into `live`
    /\ pc[t] = "d2"
    /\ snap' = [snap EXCEPT ![t] = reg] /\ pc' = [pc EXCEPT ![t] = "run"]
    /\ UNCHANGED <<LS, OB, tok, bg, GH, UL>>

Run(t) == \* `for o in live { o.locked(); }`, one observer per step, outside every lock of the store
    /\ pc[t] = "run"
    /\ \E o \in snap[t] :
          /\ snap' = [snap EXCEPT ![t] = @ \ {o}]
          /\ Locked(o)
    /\ UNCHANGED <<LS, ctok, wtok, reg, pc, tok, bg, GH, UL>>

RunEnd(t) ==
    /\ pc[t] = "run" /\ snap[t] = {}
    /\ pc' = [pc EXCEPT ![t] = "idle"]
    /\ badLockRet' = (badLockRet \/ (viaLock[t] /\ StaleBefore(bg[t])))
    /\ viaLock' = [viaLock EXCEPT ![t] = FALSE]
    /\ bg' = [bg EXCEPT ![t] = IF viaLock[t] THEN 0 ELSE @]
    /\ UNCHANGED <<LS, OB, tok, snap, noneSeen, badWith, badRevive, badUnlock, uact, usnap, lkd, lockReq>>

---------------------------------------------------------------------------
Forced(t) == \* steps a thread takes on its own once it is in the middle of something
    \/ Decrypt(t) \/ Mk(t) \/ Chk(t) \/ WReg(t) \/ WChk(t)
    \/ Nb1(t) \/ Nb2(t) \/ Nb3(t) \/ ConnRelease(t) \/ UConn1(t) \/ UEnter(t) \/ Vl1(t) \/ Vl2(t)
    \/ D1(t) \/ D2(t) \/ Run(t) \/ RunEnd(t)

TaskNext(t) ==
    \/ Forced(t)
    \/ TakeTok(t) \/ WTake(t) \/ ConnEnter(t) \/ NoticeBegin(t) \/ UBegin(t) \/ ConnUnlock(t) \/ VLock(t) \/ VLockNoKey(t)
    \/ (Churn /\ \E o \in Tasks : UseCell(t, o))

Next ==
    \/ \E t \in Tasks : TaskNext(t)
    \/ Churn /\ (\E o \in Tasks : ReleaseCell(o) \/ DropCell(o) \/ DropWatch(o))
    \/ Rekey

\* Threads in the middle of an operation finish it; starting operations, re-keying and dropping
\* are free choices.
Fairness == \A t \in Tasks : WF_vars(Forced(t))

Spec == Init /\ [][Next]_vars /\ Fairness

\* Tasks are interchangeable (safety only).
TaskSymmetry == Permutations(Tasks)

---------------------------------------------------------------------------
\* Safety (plain words in specs/README.md).

ConnPcs == {"conn", "nb1", "nb2", "nb3"}

\* `Leased::with` never answers with a value once the generation has moved past its token.
WithNeverStale == ~badWith
\* No thread calls an observer while it holds the connection mutex.
NoObserverWhileConnHeld == \A t \in Tasks : pc[t] \in {"d2", "run"} => conn # t
\* An unlock never revives a lease: a cell that answered "no value" never answers with one.
UnlockNeverRevives == ~badRevive
\* The generation never goes down, so an old token never becomes current again.
GenerationOnlyGrows == gen = hi
\* A watch callback runs at most once.
WatchFiresAtMostOnce == \A t \in Tasks : wfires[t] <= 1
\* `lost_to_another_handle` (changed_at > token) is never true of a current token.
ChangedAtNeverAhead == changedAt <= gen
\* Model sanity: the connection mutex has one owner, and a task is inside it exactly while it owns it.
ConnIsExclusive == \A t \in Tasks : (pc[t] \in ConnPcs) <=> (conn = t)
\* No lost wake-up: when no thread is in the middle of anything, no registered lease holds a
\* value of an old generation and no registered watch is still armed on one.
NoLostDelivery ==
    (\A t \in Tasks : pc[t] = "idle") =>
        /\ \A o \in Tasks : <<"c", o>> \in reg => ~(cst[o] = "held" /\ ctok[o] # gen)
        /\ \A o \in Tasks : <<"w", o>> \in reg => ~(wst[o] = "armed" /\ wtok[o] # gen)

\* `Vault::lock` returns only after the observers registered before its bump have run (the lease
\* wiped, the watch fired): its own `deliver_all`, not the shared `pending` flag.
LockReturnsAfterObservers == ~badLockRet
\* An unlock never stores its key if a lock was requested after it began: a lock that lands while
\* the key is being derived is not lost.
LockDuringUnlockNotLost == ~badUnlock

\* Was a known, harmless behaviour (it failed before `Leased::locked` and `LockWatch::locked`
\* checked their token); now holds (SecretsLeaseSpurious.cfg): a watch registered after a lock whose
\* `deliver` has not yet taken its snapshot is not told about that earlier lock.
WatchFiresOnlyAfterItsLock == \A t \in Tasks : wst[t] = "fired" => wtok[t] # gen

\* Now holds (SecretsLeaseSpuriousCell.cfg): the same for a lease. A lease born after a lock whose
\* `deliver` has not yet taken its snapshot is not wiped by that lock.
CellWipedOnlyAfterItsLock == \A t \in Tasks : cst[t] = "wiped" => ctok[t] # gen

\* Liveness. After a lock, every live lease is wiped and every watch fires.
LockWipesLeases == \A o \in Tasks :
    (<<"c", o>> \in reg /\ cst[o] = "held" /\ ctok[o] # gen) ~> cst[o] # "held"
WatchesFire == \A o \in Tasks :
    (<<"w", o>> \in reg /\ wst[o] = "armed" /\ wtok[o] # gen) ~> wst[o] # "armed"
=============================================================================
