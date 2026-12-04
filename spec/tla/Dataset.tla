------------------------------- MODULE Dataset -------------------------------
(***************************************************************************)
(* A node's dataset cache and the fleets that seed from it                 *)
(* (crates/nodecore/src/datasets.rs; spec/DATASETS.md):                    *)
(*   - a fleet is created with the version its name@ref resolves to now    *)
(*     (the caller writes the digest into its spec), and keeps it;         *)
(*   - the tag (latest) moves when a newer version is published;           *)
(*   - the caller asks the node for the version (POST .../pull), which     *)
(*     answers ready or pulls it, and then creates the fleet on the node;  *)
(*     the request reserves the version (datasets.reserve) for RESERVE_S;  *)
(*   - a fleet whose version is cached seeds its writable volumes from    *)
(*     it, or mounts it read-only, and starts;                             *)
(*   - a stopped fleet's resume pulls the version its spec recorded again  *)
(*     (the caller asks the node, as at create), or is refused             *)
(*     (dataset_deleted) when that version was deleted;                    *)
(*   - eviction removes a cached version only when no fleet on the node    *)
(*     that is not stopped references it (Controller.dataset_pins) and no  *)
(*     unexpired reservation holds it, read under the cache's exclusive    *)
(*     lock, which a seed's copy holds shared.                             *)
(*                                                                         *)
(* DatasetKept: a version that a running fleet references stays in the     *)
(* cache (a read-only volume is served from it at every start).            *)
(* ReadyKept: a version the node answered ready is still there when the    *)
(* fleet that asked is created and seeds from it. DatasetPinned: a fleet   *)
(* always runs on the version it was created with, even after the tag      *)
(* moved. NeverRunsDeleted: a version is deleted only while no fleet that  *)
(* is not stopped uses it, and a stopped fleet's resume is refused once    *)
(* it is deleted. The bug configs break each rule: DatasetBug.cfg evicts   *)
(* without reading the pins, DatasetResolveBug.cfg resolves the tag again  *)
(* on resume, DatasetReadyBug.cfg answers ready without a reservation.     *)
(*                                                                         *)
(* A reservation expires only when no caller that made it is between       *)
(* its request and its create: RESERVE_S (an hour) far outlasts those two  *)
(* calls (60 s timeouts each); after the create the fleet's pin holds it.  *)
(***************************************************************************)
EXTENDS FiniteSets

CONSTANTS Fleets, Versions,
          EvictIgnoresPins,   \* bug: eviction does not consult the pins
          ResumeReResolves,   \* bug: a resume resolves name@ref again
          ReadyUnreserved     \* bug: a pull request does not reserve the version

None == "none"
Live == {"created", "running"}

VARIABLES latest,   \* the version the tag points to
          cache,    \* versions materialized in the node's cache
          reserved, \* versions a pull request reserved, not yet expired
          st,       \* fleet -> none | queued | placing | created | running | stopped
          ref,      \* fleet -> the version its spec recorded at create
          ready,    \* fleet -> whether the node answered its pull request ready
          uses,     \* fleet -> the version its last start ran on
          deleted   \* versions deleted (dataset rm), never pulled again

vars == <<latest, cache, reserved, st, ref, ready, uses, deleted>>

TypeOK ==
    /\ latest \in Versions
    /\ cache \subseteq Versions
    /\ reserved \subseteq Versions
    /\ st \in [Fleets -> {"none", "queued", "placing", "stopped"} \cup Live]
    /\ ref \in [Fleets -> Versions \cup {None}]
    /\ ready \in [Fleets -> BOOLEAN]
    /\ uses \in [Fleets -> Versions \cup {None}]
    /\ deleted \subseteq Versions

Init ==
    /\ latest \in Versions
    /\ cache = {}
    /\ reserved = {}
    /\ st = [f \in Fleets |-> "none"]
    /\ ref = [f \in Fleets |-> None]
    /\ ready = [f \in Fleets |-> FALSE]
    /\ uses = [f \in Fleets |-> None]
    /\ deleted = {}

Publish(v) == v \notin deleted /\ latest' = v /\ UNCHANGED <<cache, reserved, st, ref, ready, uses, deleted>>

\* The caller resolves name@ref and queues the fleet.
Create(f) ==
    /\ st[f] = "none"
    /\ st' = [st EXCEPT ![f] = "queued"]
    /\ ref' = [ref EXCEPT ![f] = latest]
    /\ UNCHANGED <<latest, cache, reserved, ready, uses, deleted>>

\* The caller asks the node for the version: ready, or a pull in the background.
Ask(f) ==
    /\ st[f] = "queued"
    /\ st' = [st EXCEPT ![f] = "placing"]
    /\ ready' = [ready EXCEPT ![f] = ref[f] \in cache]
    /\ reserved' = IF ReadyUnreserved THEN reserved ELSE reserved \cup {ref[f]}
    /\ UNCHANGED <<latest, cache, ref, uses, deleted>>

\* Then it creates the fleet on the node: from now on the fleet's spec pins it.
Place(f) ==
    /\ st[f] = "placing"
    /\ st' = [st EXCEPT ![f] = "created"]
    /\ UNCHANGED <<latest, cache, reserved, ref, ready, uses, deleted>>

Pull(v) == v \notin cache /\ v \notin deleted /\ cache' = cache \cup {v} /\ UNCHANGED <<latest, reserved, st, ref, ready, uses, deleted>>

Expire(v) ==
    /\ v \in reserved
    /\ \A f \in Fleets : st[f] = "placing" => ref[f] # v
    /\ reserved' = reserved \ {v}
    /\ UNCHANGED <<latest, cache, st, ref, ready, uses, deleted>>

\* A fresh fleet seeds from the version its spec recorded; so does a resumed one
\* (ResumeReResolves: the bug resolves the tag again).
Seed(f) ==
    /\ st[f] = "created"
    /\ LET v == IF ResumeReResolves /\ uses[f] # None THEN latest ELSE ref[f] IN
         /\ v \in cache
         /\ st' = [st EXCEPT ![f] = "running"]
         /\ uses' = [uses EXCEPT ![f] = v]
    /\ UNCHANGED <<latest, cache, reserved, ref, ready, deleted>>

\* A stop (the owner's, or the node's own) of a fleet that is waiting or running.
Stop(f) == st[f] \in {"queued"} \cup Live /\ st' = [st EXCEPT ![f] = "stopped"] /\ UNCHANGED <<latest, cache, reserved, ref, ready, uses, deleted>>

\* A resume pulls again: the node is asked for the recorded version,
\* which it pulls again if it evicted it. Refused (dataset_deleted) once it is deleted.
Resume(f) ==
    /\ st[f] = "stopped" /\ ref[f] \notin deleted
    /\ st' = [st EXCEPT ![f] = "queued"]
    /\ UNCHANGED <<latest, cache, reserved, ref, ready, uses, deleted>>

\* The node's pins: fleets created on it that are not stopped, and reservations.
Pins == {ref[f] : f \in {g \in Fleets : st[g] \in Live}} \cup reserved
\* Catalog "in use": a fleet that is not stopped uses its version.
InUse == {ref[f] : f \in {g \in Fleets : st[g] \notin {"none", "stopped"}}}

Evict(v) ==
    /\ v \in cache
    /\ EvictIgnoresPins \/ v \notin Pins
    /\ cache' = cache \ {v}
    /\ UNCHANGED <<latest, reserved, st, ref, ready, uses, deleted>>

\* `dataset rm` of a version: refused while a fleet that is not stopped uses it, or the
\* tag points to it. Caches drop it in their own time (Evict).
Delete(v) ==
    /\ v \notin deleted /\ v \notin InUse /\ v # latest
    /\ deleted' = deleted \cup {v}
    /\ UNCHANGED <<latest, cache, reserved, st, ref, ready, uses>>

Next ==
    \/ \E v \in Versions : Publish(v) \/ Pull(v) \/ Evict(v) \/ Expire(v) \/ Delete(v)
    \/ \E f \in Fleets : Create(f) \/ Ask(f) \/ Place(f) \/ Seed(f) \/ Stop(f) \/ Resume(f)

Spec == Init /\ [][Next]_vars

DatasetKept == \A f \in Fleets : st[f] = "running" => ref[f] \in cache
ReadyKept == \A f \in Fleets : st[f] \in {"placing", "created"} /\ ready[f] => ref[f] \in cache
DatasetPinned == \A f \in Fleets : st[f] = "running" => uses[f] = ref[f]
NeverRunsDeleted == \A f \in Fleets : st[f] = "running" => uses[f] \notin deleted
=============================================================================
