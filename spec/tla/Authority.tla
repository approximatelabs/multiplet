------------------------------ MODULE Authority ------------------------------
(***************************************************************************)
(* Lifecycle authority (node/api/SPEC.md "Lifecycle authority",            *)
(* crates/nodecore/src/lifecycle_authority.rs): a node's fleet lifecycle   *)
(* is commanded either locally (its CLI and admin API) or by a linked      *)
(* control plane, never both. The mode is per node: no link.json is local; *)
(* `node join` makes it control-plane, refused while a fleet made locally  *)
(* is running; `node unlink` makes it local, refused while a fleet the     *)
(* control plane made is running. A lifecycle verb (create, resume, fund,  *)
(* ...) from the other side is refused, and so is the resume of a stopped  *)
(* fleet the other side made (not_resumable, not_this_authority): an       *)
(* unlinked node cannot run a fleet owned by another authority.            *)
(* Stops (the owner's, and the node's own: lifetime, disk pressure, a      *)
(* failed start, a release's maintenance) are not modelled as commands:    *)
(* any fleet may stop.                                                     *)
(*                                                                         *)
(* Properties: a lifecycle intent is recorded only from the authority in   *)
(* force when it is recorded, and every running fleet was made by the      *)
(* node's current authority.                                               *)
(*                                                                         *)
(* AtomicCheck: TRUE is the contract: the authority is judged under the    *)
(* same lock as the record it admits, and join and unlink take that lock.  *)
(* FALSE is an earlier node: `decide` runs before the controller's writer  *)
(* lock (Controller.command, dialin.request), and join and unlink do not   *)
(* take it. AuthorityBug.cfg shows a local create that passed the check,   *)
(* a join, then the create committed: an unowned fleet on a managed node.  *)
(***************************************************************************)
EXTENDS Integers, FiniteSets

CONSTANTS Fleets, AtomicCheck

Sources == {"local", "cp"}
Verbs == {"create", "resume"}

VARIABLES mode,      \* the node's lifecycle authority
          owner,     \* fleet -> the side that made it ("none": not made yet)
          stopped,   \* fleets that are stopped
          inflight,  \* requests that passed the check and are not yet recorded
          stray      \* ghost: a request was recorded from a side that was not the authority

vars == <<mode, owner, stopped, inflight, stray>>

Init == mode \in Sources /\ owner = [f \in Fleets |-> "none"] /\ stopped = {} /\ inflight = {}
        /\ stray = FALSE

\* A create of a new fleet, or the resume of a stopped fleet this authority made.
Allowed(src, verb, f) ==
    /\ src = mode
    /\ IF verb = "create" THEN owner[f] = "none" ELSE owner[f] = src /\ f \in stopped

Record(src, verb, f) ==
    /\ owner' = IF verb = "create" /\ owner[f] = "none" THEN [owner EXCEPT ![f] = src] ELSE owner
    /\ stopped' = IF verb = "resume" THEN stopped \ {f} ELSE stopped
    /\ stray' = (stray \/ src # mode)

\* A command arrives: judged, then recorded under the writer lock.
Request(src, verb, f) ==
    /\ Allowed(src, verb, f)
    /\ IF AtomicCheck
         THEN Record(src, verb, f) /\ UNCHANGED inflight
         ELSE inflight' = inflight \cup {<<src, verb, f>>} /\ UNCHANGED <<owner, stopped, stray>>
    /\ UNCHANGED mode

Commit(r) ==
    /\ r \in inflight
    /\ Record(r[1], r[2], r[3])
    /\ inflight' = inflight \ {r}
    /\ UNCHANGED mode

\* Stopped by its owner, or by the node itself.
Stop(f) ==
    /\ owner[f] # "none" /\ f \notin stopped
    /\ stopped' = stopped \cup {f}
    /\ UNCHANGED <<mode, owner, inflight, stray>>

NoRunningFleetOf(side) == \A f \in Fleets : owner[f] = side => f \in stopped

Join ==
    /\ mode = "local" /\ NoRunningFleetOf("local")
    /\ AtomicCheck => inflight = {}       \* under the writer lock: nothing is between check and record
    /\ mode' = "cp"
    /\ UNCHANGED <<owner, stopped, inflight, stray>>

Unlink ==
    /\ mode = "cp" /\ NoRunningFleetOf("cp")
    /\ AtomicCheck => inflight = {}
    /\ mode' = "local"
    /\ UNCHANGED <<owner, stopped, inflight, stray>>

Next == \/ \E src \in Sources, verb \in Verbs, f \in Fleets : Request(src, verb, f)
        \/ \E r \in inflight : Commit(r)
        \/ \E f \in Fleets : Stop(f)
        \/ Join \/ Unlink

Spec == Init /\ [][Next]_vars

\* Every recorded lifecycle intent came from the authority in force when it was recorded.
IntentsFromTheAuthority == ~stray
\* Every running fleet is the current authority's.
FleetsOfTheAuthority == \A f \in Fleets : owner[f] # "none" /\ f \notin stopped => owner[f] = mode
================================================================================
