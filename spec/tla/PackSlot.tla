------------------------------- MODULE PackSlot -------------------------------
(***************************************************************************)
(* Concurrent run-version archive worker pool (`storage_runner.rs` and     *)
(* `run_storage.rs`):                                                      *)
(*   - Up to `Workers` archive workers run concurrently, sharing a         *)
(*     `running` set so no two workers pack the same fleet at once.        *)
(*   - Eligible due fleets are ordered newest stop first (`-stopped_at`).  *)
(*   - A failed attempt backs off (`backoff`) and retries up to            *)
(*     `MaxAttempts` (`storage.job_attempts`), then parks (`parked`).      *)
(*   - A parked job is not retried until a new stop replaces it.           *)
(*   - A fleet that stops again while packing finishes its in-flight       *)
(*     attempt (saving the revision it started on), then schedules a fresh *)
(*     archive job for the newer revision.                                 *)
(*                                                                         *)
(* Properties:                                                             *)
(*   - At most `Workers` archive jobs run simultaneously.                  *)
(*   - Attempts never exceed `MaxAttempts`; parked implies `MaxAttempts`.  *)
(*   - `done` implies the latest stop revision is saved.                   *)
(*   - Every good fleet's due archive settles to `done` (no starvation).   *)
(*   - Every bad fleet's due archive eventually parks (no infinite loop).  *)
(***************************************************************************)
EXTENDS Integers, Sequences, FiniteSets

CONSTANTS Fleets,       \* stopped fleets on the node
          Bad,          \* fleets whose archive attempts always fail
          Workers,      \* concurrent archive workers (storage.job_workers)
          MaxAttempts,  \* attempts before parking (storage.job_attempts)
          MaxStops      \* additional stops each fleet may undergo (model bound)

ASSUME Bad \subseteq Fleets
ASSUME Workers >= 1
ASSUME MaxAttempts >= 1

VARIABLES st,        \* fleet -> "done" | "need" | "packing" | "backoff" | "parked"
          attempts,  \* fleet -> attempts started in current job (0..MaxAttempts)
          revision,  \* fleet -> latest stop revision (>= 1)
          savedRev,  \* fleet -> latest archived revision (0..revision)
          snapRev,   \* fleet -> revision being packed by the current attempt
          order,     \* sequence of fleets with stops, oldest first (newest at tail)
          stops      \* fleet -> additional stops taken so far (0..MaxStops)

vars == <<st, attempts, revision, savedRev, snapRev, order, stops>>

Init ==
    /\ st = [f \in Fleets |-> "need"]
    /\ attempts = [f \in Fleets |-> 0]
    /\ revision = [f \in Fleets |-> 1]
    /\ savedRev = [f \in Fleets |-> 0]
    /\ snapRev = [f \in Fleets |-> 0]
    /\ order \in {s \in [1..Cardinality(Fleets) -> Fleets] :
                    \A i, j \in DOMAIN s : i # j => s[i] # s[j]}
    /\ stops = [f \in Fleets |-> 0]

Packing == {f \in Fleets : st[f] = "packing"}
Rank(f) == CHOOSE i \in DOMAIN order : order[i] = f
Remove(s, f) == SelectSeq(s, LAMBDA g : g # f)

\* A free worker picks the most recently stopped fleet (highest Rank) that is due.
Begin(f) ==
    /\ Cardinality(Packing) < Workers
    /\ st[f] = "need"
    /\ \A g \in Fleets : st[g] = "need" => Rank(f) >= Rank(g)
    /\ st' = [st EXCEPT ![f] = "packing"]
    /\ attempts' = [attempts EXCEPT ![f] = @ + 1]
    /\ snapRev' = [snapRev EXCEPT ![f] = revision[f]]
    /\ UNCHANGED <<revision, savedRev, order, stops>>

\* A good fleet finishes packing `snapRev[f]`. If stopped again while packing,
\* schedule a fresh archive job immediately for the newer revision.
Saved(f) ==
    /\ st[f] = "packing"
    /\ f \notin Bad
    /\ savedRev' = [savedRev EXCEPT ![f] = snapRev[f]]
    /\ attempts' = [attempts EXCEPT ![f] = 0]
    /\ IF snapRev[f] < revision[f]
         THEN st' = [st EXCEPT ![f] = "need"]
         ELSE st' = [st EXCEPT ![f] = "done"]
    /\ UNCHANGED <<revision, snapRev, order, stops>>

\* A bad fleet's attempt fails: park once attempts reach MaxAttempts, else back off.
Fails(f) ==
    /\ st[f] = "packing"
    /\ f \in Bad
    /\ IF attempts[f] >= MaxAttempts
         THEN st' = [st EXCEPT ![f] = "parked"]
         ELSE st' = [st EXCEPT ![f] = "backoff"]
    /\ UNCHANGED <<attempts, revision, savedRev, snapRev, order, stops>>

\* Retry backoff expires; the job becomes due again.
BackoffDue(f) ==
    /\ st[f] = "backoff"
    /\ st' = [st EXCEPT ![f] = "need"]
    /\ UNCHANGED <<attempts, revision, savedRev, snapRev, order, stops>>

\* Environment: a fleet stops again (newest stop moves to tail of `order`).
\* An active archive job keeps running and will reschedule once it finishes;
\* a done or parked fleet immediately schedules a new archive job with attempts = 0.
StopsAgain(f) ==
    /\ stops[f] < MaxStops
    /\ st[f] \in {"done", "parked", "packing"}
    /\ revision' = [revision EXCEPT ![f] = @ + 1]
    /\ stops' = [stops EXCEPT ![f] = @ + 1]
    /\ order' = Append(Remove(order, f), f)
    /\ IF st[f] \in {"done", "parked"}
         THEN /\ st' = [st EXCEPT ![f] = "need"]
              /\ attempts' = [attempts EXCEPT ![f] = 0]
         ELSE UNCHANGED <<st, attempts>>
    /\ UNCHANGED <<savedRev, snapRev>>

Next ==
    \E f \in Fleets :
        \/ Begin(f)
        \/ Saved(f)
        \/ Fails(f)
        \/ BackoffDue(f)
        \/ StopsAgain(f)

Spec ==
    /\ Init
    /\ [][Next]_vars
    /\ \A f \in Fleets :
         /\ WF_vars(Begin(f))
         /\ WF_vars(Saved(f))
         /\ WF_vars(Fails(f))
         /\ WF_vars(BackoffDue(f))

AtMostWorkersRunning == Cardinality(Packing) <= Workers
AttemptsBounded == \A f \in Fleets : attempts[f] <= MaxAttempts
ParkedOnlyAfterMaxAttempts == \A f \in Fleets : st[f] = "parked" => attempts[f] = MaxAttempts
DoneCoversLatestRevision == \A f \in Fleets : st[f] = "done" => savedRev[f] = revision[f]

\* A good fleet's due archive always settles to done (never starved by bad fleets).
GoodPacksSettle == \A f \in Fleets \ Bad : st[f] = "need" ~> st[f] = "done"
\* A persistently failing fleet eventually parks instead of retrying forever.
BadPacksEventuallyPark == \A f \in Bad : st[f] = "need" ~> st[f] = "parked"
================================================================================
