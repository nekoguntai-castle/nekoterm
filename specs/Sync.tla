------------------------------- MODULE Sync -------------------------------
(***************************************************************************)
(* Encrypted file sync: crates/nekoterm-store/src/sync.rs (prepare_sync,   *)
(* apply_sync, the sync-state baseline) and, in the app, the runs that     *)
(* start and finish them: sync_auto.rs (AutoSyncGuard: observe_remote_     *)
(* stamp, start_run, accept_completion) and sync_ui.rs / window_hub.rs.    *)
(*                                                                         *)
(* Two devices share one sync file (rem*, `ver` is its stamp, `rrev` the   *)
(* revision in its header). Each device has one synced entity (a bookmark: *)
(* 0 = deleted, a token = its content) and one saved password, plus a      *)
(* baseline (be, brev) of the last sync. A run is one slot: a manual slot  *)
(* (plan, then start, as in the dialog) or the automatic one (starts at a  *)
(* poll or a local edit). Phases of a run: plan (manual only), run (apply  *)
(* not yet done), done (applied, stamp not read), stat (stamp read, the UI *)
(* thread has not recorded it). Apply is one step: APPLY_LOCK, the stamp   *)
(* and local re-checks, the file write and the local commit.               *)
(*                                                                         *)
(* Left out (specs/README.md has the detail): several entities and all     *)
(* entity kinds, Keep both (a copy), the 2-poll settling of a stamp, the   *)
(* tear between the stamp check and the rename (two devices writing within *)
(* microseconds can lose one update; no check can prevent it), failures    *)
(* other than a stale plan, the vault lock, remembered passphrases, the    *)
(* clock and `updated_at_ms`, and the sync-state sidecar.                  *)
(***************************************************************************)
EXTENDS Naturals, TLC

CONSTANTS Devs, Slots,   \* Slots: "a" is the automatic run, any other name a manual one
          MaxTok,        \* how many values edits and password changes may create
          MaxRuns,       \* how many runs of one device may be open at once, counted from the last time none was
          Secrets,       \* TRUE: passwords exist and manual runs may include them
          Strict,        \* TRUE: passwords are compared with the last synced value (the design a fix needs)
          StatAfter,     \* TRUE: the stamp is read after the apply (the code); FALSE: the apply's own stamp
          Monotone       \* TRUE: a completion never moves the recorded stamp back (the code accepts by start order)

VARIABLES re, rs, rrev, ver,    \* the sync file: entity, password, header revision, stamp
          le, be, ls, inc, brev, \* per device: entity, baseline entity, password, "include passwords", baseline revision
          dirty, stamp, rseq, seqc, \* app: unsynced edit, recorded stamp, start number of the newest accepted run, run counter
          known, tok, pl,       \* ghost: password both sides had at the last include sync; value counter; the runs
          badEnt, badSec, back  \* ghost flags set by Apply and Finish

fileV == <<re, rs, rrev, ver>>
devV == <<le, be, ls, inc, brev>>
appV == <<dirty, stamp, rseq, seqc>>
ghostV == <<known, badEnt, badSec, back>>
vars == <<fileV, devV, appV, ghostV, tok, pl>>
Auto == "a"
Idle == [ph |-> "idle"]
\* No other run of the device is open: its run numbers start again (only their order matters).
Quiet(d, k) == \A j \in Slots \ {k} : pl[<<d, j>>].ph = "idle"
Conflict(e, r, b) == e # r /\ e # b /\ r # b

Init == /\ re = 1 /\ rs = 0 /\ rrev = 1 /\ ver = 1
        /\ le = [d \in Devs |-> 1] /\ be = le /\ ls = [d \in Devs |-> 0]
        /\ inc = [d \in Devs |-> FALSE] /\ brev = [d \in Devs |-> 1]
        /\ dirty = [d \in Devs |-> FALSE] /\ stamp = [d \in Devs |-> 1]
        /\ rseq = [d \in Devs |-> 0] /\ seqc = [d \in Devs |-> 0]
        /\ known = [d \in Devs |-> 0] /\ tok = 1
        /\ pl = [x \in Devs \X Slots |-> Idle]
        /\ badEnt = FALSE /\ badSec = FALSE /\ back = FALSE

\* The three-way merge of the entity (classify_kind); `ce` answers a conflict.
Merge(p) == IF p.e = p.r THEN p.e ELSE IF p.e = p.b THEN p.r
            ELSE IF p.r = p.b THEN p.e ELSE IF p.ce = "L" THEN p.e ELSE p.r
\* Is the user asked about the password? (Only in a run that includes passwords.)
SecAsked(p) == IF Strict THEN p.ks # p.rs /\ p.ks # p.s
               ELSE Conflict(p.e, p.r, p.b) \/ (p.e = p.r /\ ~(p.br > 0 /\ p.rev = p.br))
\* The password after a run that includes passwords. Code: a bookmark that is in the diff takes
\* the winning side's password with no question; otherwise a differing pair is a push when
\* the baseline is the file's revision, else a conflict.
SecMerge(p, ne) ==
  IF ne = 0 \/ p.s = p.rs \/ p.rs = 0 THEN (IF ne = 0 THEN 0 ELSE p.s)
  ELSE IF p.s = 0 THEN p.rs
  ELSE IF ~Strict /\ p.e # p.r THEN (IF ne = p.e THEN p.s ELSE p.rs)
  ELSE IF Strict /\ p.ks = p.rs THEN p.s
  ELSE IF Strict /\ p.ks = p.s THEN p.rs
  ELSE IF ~Strict /\ p.br > 0 /\ p.rev = p.br THEN p.s
  ELSE IF p.cs = "L" THEN p.s ELSE p.rs

\* Strict: a password deleted here (p.s = 0) while the file still holds the one both sides had at the
\* last include sync (p.rs = p.ks) stays deleted here and the file keeps it (sync.rs: the
\* (Absent, Some) arm of prepare_sync, `secrets_kept_deleted`). No delete is pushed.
Kept(p) == Strict /\ p.i /\ p.s = 0 /\ p.rs # 0 /\ p.ks = p.rs

Snap(d, i, ce, cs, ph, seq) ==
  [ph |-> ph, ver |-> ver, rev |-> rrev, e |-> le[d], r |-> re, b |-> be[d], s |-> ls[d],
   rs |-> rs, i |-> i, br |-> brev[d], ks |-> known[d], ce |-> ce, cs |-> cs, seq |-> seq,
   av |-> 0, st |-> 0]
ChoiceE(d) == IF Conflict(le[d], re, be[d]) THEN {"L", "R"} ELSE {"L"}
ChoiceS(d, i) == IF i /\ ls[d] # 0 /\ rs # 0 /\ ls[d] # rs THEN {"L", "R"} ELSE {"L"}

Edit(d) == /\ tok < MaxTok /\ le[d] # 0
           /\ tok' = tok + 1 /\ le' = [le EXCEPT ![d] = tok + 1] /\ dirty' = [dirty EXCEPT ![d] = TRUE]
           /\ UNCHANGED <<fileV, be, ls, inc, brev, rseq, stamp, seqc, ghostV, pl>>
Delete(d) == /\ le[d] # 0
             /\ le' = [le EXCEPT ![d] = 0] /\ ls' = [ls EXCEPT ![d] = 0] /\ dirty' = [dirty EXCEPT ![d] = TRUE]
             /\ UNCHANGED <<fileV, be, inc, brev, rseq, stamp, seqc, ghostV, tok, pl>>
SetSecret(d) == /\ Secrets /\ tok < MaxTok /\ le[d] # 0
                /\ tok' = tok + 1 /\ ls' = [ls EXCEPT ![d] = tok + 1]
                /\ UNCHANGED <<fileV, le, be, inc, brev, appV, ghostV, pl>>
\* The user deletes the saved password but keeps the bookmark (only in the Strict design, where a
\* delete is told from a change by the last synced value).
DelSecret(d) == /\ Secrets /\ Strict /\ le[d] # 0 /\ ls[d] # 0
                /\ ls' = [ls EXCEPT ![d] = 0]
                /\ UNCHANGED <<fileV, le, be, inc, brev, appV, ghostV, tok, pl>>
ToggleInc(d) == /\ Secrets /\ inc' = [inc EXCEPT ![d] = ~@]
                /\ UNCHANGED <<fileV, le, be, ls, brev, appV, ghostV, tok, pl>>

\* A manual run: the dialog plans (reads the file and the store), later the user starts it.
Plan(d, k) == /\ k # Auto /\ pl[<<d, k>>].ph = "idle"
              /\ \E ce \in ChoiceE(d), cs \in ChoiceS(d, inc[d]) :
                   pl' = [pl EXCEPT ![<<d, k>>] = Snap(d, inc[d], ce, cs, "plan", 0)]
              /\ UNCHANGED <<fileV, devV, appV, ghostV, tok>>
Start(d, k) == /\ pl[<<d, k>>].ph = "plan"
               /\ seqc[d] < MaxRuns /\ seqc' = [seqc EXCEPT ![d] = @ + 1]
               /\ pl' = [pl EXCEPT ![<<d, k>>].ph = "run", ![<<d, k>>].seq = seqc[d] + 1]
               /\ UNCHANGED <<fileV, devV, dirty, stamp, rseq, ghostV, tok>>
\* The automatic run starts when the polled stamp changed or an edit is waiting, never next to
\* a manual apply (`should_auto_sync`); it plans inside the worker and never includes passwords.
Trigger(d) == /\ Auto \in Slots /\ pl[<<d, Auto>>].ph = "idle"
              /\ \A k \in Slots \ {Auto} : pl[<<d, k>>].ph \notin {"run", "done"}
              /\ stamp[d] # ver \/ dirty[d]
              /\ \E ce \in ChoiceE(d) :
                   pl' = [pl EXCEPT ![<<d, Auto>>] = Snap(d, FALSE, ce, "L", "run", seqc[d] + 1)]
              /\ seqc[d] < MaxRuns /\ seqc' = [seqc EXCEPT ![d] = @ + 1] /\ stamp' = [stamp EXCEPT ![d] = ver] /\ dirty' = [dirty EXCEPT ![d] = FALSE]
              /\ UNCHANGED <<fileV, devV, rseq, ghostV, tok>>

Apply(d, k) ==
  LET p == pl[<<d, k>>]
      ne == Merge(p)
      ns == SecMerge(p, ne)
      lsN == IF ne = 0 THEN 0 ELSE IF p.i THEN (IF Kept(p) THEN 0 ELSE ns) ELSE ls[d]
      rsN == IF ne = 0 THEN 0 ELSE IF p.i THEN (IF Kept(p) THEN p.rs ELSE ns) ELSE p.rs
      wr == ne # p.r \/ rsN # p.rs
      nrev == IF wr THEN rrev + 1 ELSE p.rev
      done == [p EXCEPT !.ph = "done", !.av = IF wr THEN ver + 1 ELSE ver]
  IN /\ p.ph = "run"
     /\ IF p.ver # ver \/ le[d] # p.e \/ (p.i /\ ls[d] # p.s)
        THEN \* the file or the store changed after the plan: nothing is written, the worker retries
             /\ pl' = [pl EXCEPT ![<<d, k>>] = Idle]
             /\ dirty' = [dirty EXCEPT ![d] = dirty[d] \/ k = Auto]
             /\ seqc' = [seqc EXCEPT ![d] = IF Quiet(d, k) THEN 0 ELSE @] /\ rseq' = [rseq EXCEPT ![d] = IF Quiet(d, k) THEN 0 ELSE @]
             /\ UNCHANGED <<fileV, devV, stamp, ghostV, tok>>
        ELSE IF k = Auto /\ Conflict(p.e, p.r, p.b)
        THEN \* the automatic run reports a conflict and writes nothing (`decide_auto_apply`)
             /\ pl' = [pl EXCEPT ![<<d, k>>] = done]
             /\ UNCHANGED <<fileV, devV, appV, ghostV, tok>>
        ELSE /\ re' = ne /\ rs' = rsN /\ rrev' = nrev /\ ver' = IF wr THEN ver + 1 ELSE ver
             /\ le' = [le EXCEPT ![d] = ne] /\ be' = [be EXCEPT ![d] = ne]
             /\ ls' = [ls EXCEPT ![d] = lsN] /\ brev' = [brev EXCEPT ![d] = nrev]
             /\ known' = IF p.i /\ ~Kept(p) THEN [known EXCEPT ![d] = lsN] ELSE known
             /\ badEnt' = (badEnt \/ \E v \in {p.e, p.r} :
                              v # ne /\ v # 0 /\ v # p.b /\ ~Conflict(p.e, p.r, p.b))
             /\ badSec' = (badSec \/ (p.i /\ ne # 0 /\ \E v \in {p.s, p.rs} :
                              v # 0 /\ v # ns /\ v # p.ks /\ ~SecAsked(p)))
             /\ pl' = [pl EXCEPT ![<<d, k>>] = done]
             /\ UNCHANGED <<inc, appV, tok, back>>

Stat(d, k) == /\ pl[<<d, k>>].ph = "done"
              /\ pl' = [pl EXCEPT ![<<d, k>>].ph = "stat", ![<<d, k>>].st = IF StatAfter THEN ver ELSE pl[<<d, k>>].av]
              /\ UNCHANGED <<fileV, devV, appV, ghostV, tok>>
\* The UI thread records the completion (`accept_completion`, `mark_remote_synced_for_path`).
Finish(d, k) ==
  LET p == pl[<<d, k>>]
      ok == p.seq >= rseq[d] /\ (~Monotone \/ p.st >= stamp[d])
  IN /\ p.ph = "stat"
     /\ pl' = [pl EXCEPT ![<<d, k>>] = Idle]
     /\ seqc' = [seqc EXCEPT ![d] = IF Quiet(d, k) THEN 0 ELSE @]
     /\ rseq' = [rseq EXCEPT ![d] = IF Quiet(d, k) THEN 0 ELSE IF ok THEN p.seq ELSE @]
     /\ IF ok THEN /\ stamp' = [stamp EXCEPT ![d] = p.st] /\ back' = (back \/ p.st < stamp[d])
              ELSE UNCHANGED <<stamp, back>>
     /\ UNCHANGED <<fileV, devV, dirty, known, badEnt, badSec, tok>>

Next == \E d \in Devs : \/ Edit(d) \/ Delete(d) \/ SetSecret(d) \/ DelSecret(d) \/ ToggleInc(d) \/ Trigger(d)
                        \/ \E k \in Slots : Plan(d, k) \/ Start(d, k) \/ Apply(d, k) \/ Stat(d, k) \/ Finish(d, k)
Spec == Init /\ [][Next]_vars
Fair == \A d \in Devs : WF_vars(Trigger(d)) /\ \A k \in Slots :
          WF_vars(Start(d, k)) /\ WF_vars(Apply(d, k)) /\ WF_vars(Stat(d, k)) /\ WF_vars(Finish(d, k))
LiveSpec == Spec /\ Fair
DevSymmetry == Permutations(Devs)

\* A conflicting entity is never overwritten, and no edit disappears, without the user answering.
NoSilentEntityLoss == ~badEnt
\* A password that is neither the one both sides had at the last include sync nor asked about is never dropped.
NoSilentSecretLoss == ~badSec
\* A password deleted here whose file copy did not change since the last include sync is not
\* brought back by the run that applies, and the file keeps its copy (Strict only).
KeptDeleteStays == [][\A d \in Devs, k \in Slots :
    (pl[<<d, k>>].ph = "run" /\ pl'[<<d, k>>].ph = "done" /\ Kept(pl[<<d, k>>]) /\ le'[d] # 0)
      => (ls'[d] = 0 /\ rs' = pl[<<d, k>>].rs)]_vars
\* The recorded stamp (what the poll treats as "already synced") never goes back.
StampNeverBack == ~back
\* The file's revision and stamp, and each baseline revision, only grow.
RevisionsGrow == [][rrev' >= rrev /\ ver' >= ver /\ \A d \in Devs : brev'[d] >= brev[d]]_vars
\* Without conflicts, edits stopped and polling on, the devices end with the file's content.
Converges == <>[](\A d \in Devs : le[d] = re) \/ <>[](\E d \in Devs : Conflict(le[d], re, be[d]))
=============================================================================
