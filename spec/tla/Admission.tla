------------------------------ MODULE Admission ------------------------------
(***************************************************************************)
(* The node's start queue (Controller::step_admission in                   *)
(* crates/controller/src/admission.rs): fleets that ask to                 *)
(* run are admitted priority then FIFO, within capacity. Queue protection  *)
(* (controller admission.rs, `protected`): a fleet that has waited for     *)
(* capacity long enough (maxWaitS, maxBypass) is protected, and while one  *)
(* is protected no other fleet starts ("waiting for reserved queue turn"), *)
(* so a large fleet is not bypassed for ever by small ones.                *)
(*                                                                         *)
(* A start can be refused by the host gate (GateRefused: a spent budget,   *)
(* no authority, ...): the fleet goes back to the queue and waits          *)
(* out a backoff before it is tried again (refused-start backoff), for as  *)
(* long as the cause lasts. A cold fleet waits for its restore the same    *)
(* way.                                                                    *)
(*                                                                         *)
(* Properties: capacity is never exceeded, and a fleet that asks to run,   *)
(* fits, and is not itself refused eventually runs: protection serves      *)
(* capacity fairness and must not let a fleet that cannot start block the  *)
(* others.                                                                 *)
(*                                                                         *)
(* ProtectWaiting: TRUE models an earlier bug where a fleet waiting out    *)
(* a refusal backoff keeps its protection (its resource_queue_waits entry  *)
(* is dropped only when it converges or stops asking to run).              *)
(* AdmissionBug.cfg shows the others starve. FALSE is the contract: only a *)
(* fleet that can be started now is protected.                             *)
(***************************************************************************)
EXTENDS Integers, FiniteSets

CONSTANTS Fleets,       \* fleets asking to run; their FIFO order is Rank
          Big,          \* the fleet that needs the whole node (the others need one unit)
          Capacity,     \* the node's capacity
          ProtectWaiting

VARIABLES ph,         \* fleet -> queued | starting | running | gone
          waited,     \* fleets with a resource_queue_waits entry old enough to protect
          backoff,    \* fleets waiting out a refused start's backoff
          refusing,   \* fleets whose start the host gate refuses (the cause lasts)
          used        \* capacity held by starting and running fleets

vars == <<ph, waited, backoff, refusing, used>>

Size == [f \in Fleets |-> IF f = Big THEN Capacity ELSE 1]
Rank == CHOOSE r \in [Fleets -> 1..Cardinality(Fleets)] : \A f, g \in Fleets : f # g => r[f] # r[g]

Init ==
    /\ ph = [f \in Fleets |-> "queued"]
    /\ waited = {} /\ backoff = {} /\ used = 0
    /\ refusing \in SUBSET Fleets

Fits(f) == used + Size[f] <= Capacity
\* The oldest protected fleet among those asking to run (`protected`), if any.
Protectable == {f \in waited : ph[f] = "queued" /\ (ProtectWaiting \/ f \notin backoff)}
Protected == IF Protectable = {} THEN {} ELSE {CHOOSE f \in Protectable : \A g \in Protectable : Rank[f] <= Rank[g]}

\* One admission decision for f, in the pass's order.
Admit(f) ==
    /\ ph[f] = "queued" /\ f \notin backoff
    /\ Protected \in {{}, {f}}               \* else "waiting for reserved queue turn"
    /\ IF Fits(f)
         THEN ph' = [ph EXCEPT ![f] = "starting"] /\ used' = used + Size[f] /\ UNCHANGED waited
         ELSE waited' = waited \cup {f} /\ UNCHANGED <<ph, used>>   \* it waits for capacity
    /\ UNCHANGED <<backoff, refusing>>

Started(f) ==
    /\ ph[f] = "starting" /\ f \notin refusing
    /\ ph' = [ph EXCEPT ![f] = "running"]
    /\ waited' = waited \ {f}                    \* converged: its wait entry goes
    /\ UNCHANGED <<backoff, refusing, used>>

\* GATE_REFUSED: back to the queue, holding nothing, with a backoff; its wait entry stays.
Refused(f) ==
    /\ ph[f] = "starting" /\ f \in refusing
    /\ ph' = [ph EXCEPT ![f] = "queued"] /\ used' = used - Size[f]
    /\ backoff' = backoff \cup {f}
    /\ UNCHANGED <<waited, refusing>>

BackoffOver(f) ==
    /\ f \in backoff
    /\ backoff' = backoff \ {f}
    /\ UNCHANGED <<ph, waited, refusing, used>>

\* A running fleet stops in time (its lifetime, a stop) and frees its capacity.
Leaves(f) ==
    /\ ph[f] = "running"
    /\ ph' = [ph EXCEPT ![f] = "gone"] /\ used' = used - Size[f]
    /\ UNCHANGED <<waited, backoff, refusing>>

Next == \E f \in Fleets : Admit(f) \/ Started(f) \/ Refused(f) \/ BackoffOver(f) \/ Leaves(f)

\* Admission passes run every tick: a decision enabled again and again is taken (strong
\* fairness), e.g. a fleet admitted during another's backoff.
Spec == Init /\ [][Next]_vars
        /\ \A f \in Fleets : SF_vars(Admit(f)) /\ WF_vars(Started(f)) /\ WF_vars(Refused(f))
                             /\ WF_vars(BackoffOver(f)) /\ WF_vars(Leaves(f))

RECURSIVE Held(_)
Held(F) == IF F = {} THEN 0 ELSE LET f == CHOOSE f \in F : TRUE IN
             (IF ph[f] \in {"starting", "running"} THEN Size[f] ELSE 0) + Held(F \ {f})
WithinCapacity == used = Held(Fleets) /\ used <= Capacity

\* A fleet the gate does not refuse, that fits on the empty node, eventually runs.
AdmittedOrRefused == \A f \in Fleets :
    (ph[f] = "queued" /\ f \notin refusing /\ Size[f] <= Capacity) ~> ph[f] # "queued"
================================================================================
