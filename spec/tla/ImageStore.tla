----------------------------- MODULE ImageStore -----------------------------
(***************************************************************************)
(* A node's image store, its eviction and the fleets prepared from it      *)
(* (crates/nodecore/src/imagestore.rs,                                     *)
(* crates/controller/src/orchestration/builds.rs;                          *)
(* node/docs/operations.md "Image store"):                                 *)
(*   - a tag is in the store when the manifest records it and no           *)
(*     .evicting marker names it (ImageStore::has); its bytes are a        *)
(*     directory the host driver writes and deletes;                       *)
(*   - a caller may ask whether a tag is built (build-resolve, or a build  *)
(*     request) and create its fleet after the answer; an answer "built"   *)
(*     reserves the tag (ImageStore::reserve) for RESERVE_S;               *)
(*   - a fleet created on the node and not yet prepared waits for its tag; *)
(*     when the store does not have it, it queues a build of it;           *)
(*   - a build is started only while no marker names its tag               *)
(*     (build scheduler tick), publishes the bytes (a tag directory that   *)
(*     is already there is kept as it is via atomic copy), and then        *)
(*     records the tag;                                                    *)
(*   - a fleet is prepared from a tag the store has: it copies the bytes   *)
(*     and from then on boots its own copy, through stop, cold storage     *)
(*     and restore, so the store no longer matters to it;                  *)
(*   - a fleet stopped before it was prepared holds nothing: its resume    *)
(*     waits for its tag again, and builds it if the store lost it;        *)
(*   - eviction: the marker is written (only for a tag nothing holds: no   *)
(*     waiting or prepared fleet references it, no reservation, no build   *)
(*     of it queued or running; read under the writer lock that a fleet's  *)
(*     create takes), then the bytes are deleted, then the record and the  *)
(*     marker are dropped. Any step may be the last before a stop: every   *)
(*     state between two steps is a state the node restarts from.          *)
(*                                                                         *)
(* StoreConsistent: a tag the store has, has its bytes (a fleet is never   *)
(* handed a missing image), in every state, so also after a stop between   *)
(* any two steps. ImageKept: a fleet that was created while the store had  *)
(* its tag still finds it when it is prepared. ReadyKept: a tag answered   *)
(* "built" is still there when the fleet that asked is created.            *)
(* The bug configs break each rule: ImageStoreBug.cfg evicts without       *)
(* reading what holds a tag, ImageStoreReadyBug.cfg answers without a      *)
(* reservation, ImageStoreOrderBug.cfg deletes the bytes before the marker *)
(* is written, ImageStoreRebuildBug.cfg starts a build while its tag is    *)
(* being evicted.                                                          *)
(*                                                                         *)
(* A reservation expires only when no caller that made it is between its   *)
(* answer and its create: RESERVE_S (an hour) far outlasts that.           *)
(***************************************************************************)
EXTENDS FiniteSets

CONSTANTS Fleets, Tags,
          EvictIgnoresHolds,   \* bug: eviction does not read what holds a tag
          ReadyUnreserved,     \* bug: an answer "built" does not reserve the tag
          DeleteUnmarked,      \* bug: bytes are deleted before the marker is written
          BuildWhileEvicting   \* bug: a build starts while its tag has a marker

None == "none"

VARIABLES record,   \* tags the manifest records
          bytes,    \* tags whose bytes are on disk
          marker,   \* tags with an .evicting marker
          reserved, \* tags answered "built", not yet expired
          build,    \* tag -> idle | queued | running | published
          st,       \* fleet -> none | asked | waiting | prepared | stopped (stopped unprepared)
          ref,      \* fleet -> the tag it names or resolves to
          ready,    \* fleet -> whether its question was answered "built"
          seen      \* fleet -> whether the store had its tag when it was created

vars == <<record, bytes, marker, reserved, build, st, ref, ready, seen>>

Has(t) == t \in record /\ t \notin marker

TypeOK ==
    /\ record \subseteq Tags /\ bytes \subseteq Tags /\ marker \subseteq Tags /\ reserved \subseteq Tags
    /\ build \in [Tags -> {"idle", "queued", "running", "published"}]
    /\ st \in [Fleets -> {"none", "asked", "waiting", "prepared", "stopped"}]
    /\ ref \in [Fleets -> Tags \cup {None}]
    /\ ready \in [Fleets -> BOOLEAN]
    /\ seen \in [Fleets -> BOOLEAN]

Init ==
    /\ record = {} /\ bytes = {} /\ marker = {} /\ reserved = {}
    /\ build = [t \in Tags |-> "idle"]
    /\ st = [f \in Fleets |-> "none"]
    /\ ref = [f \in Fleets |-> None]
    /\ ready = [f \in Fleets |-> FALSE]
    /\ seen = [f \in Fleets |-> FALSE]

\* A caller asks whether tag t is built, for the fleet it will create.
Ask(f, t) ==
    /\ st[f] = "none"
    /\ st' = [st EXCEPT ![f] = "asked"]
    /\ ref' = [ref EXCEPT ![f] = t]
    /\ ready' = [ready EXCEPT ![f] = Has(t)]
    /\ reserved' = IF Has(t) /\ ~ReadyUnreserved THEN reserved \cup {t} ELSE reserved
    /\ UNCHANGED <<record, bytes, marker, build, seen>>

\* It creates the fleet on the node (under the writer lock).
Create(f) ==
    /\ st[f] = "asked"
    /\ st' = [st EXCEPT ![f] = "waiting"]
    /\ seen' = [seen EXCEPT ![f] = Has(ref[f])]
    /\ UNCHANGED <<record, bytes, marker, reserved, build, ref, ready>>

Expire(t) ==
    /\ t \in reserved
    /\ \A f \in Fleets : st[f] = "asked" => ref[f] # t
    /\ reserved' = reserved \ {t}
    /\ UNCHANGED <<record, bytes, marker, build, st, ref, ready, seen>>

\* A waiting fleet whose tag the store does not have queues a build of it.
Demand(f) ==
    /\ st[f] = "waiting" /\ ~Has(ref[f]) /\ build[ref[f]] = "idle"
    /\ build' = [build EXCEPT ![ref[f]] = "queued"]
    /\ seen' = [seen EXCEPT ![f] = FALSE]   \* it builds again: nothing was promised
    /\ UNCHANGED <<record, bytes, marker, reserved, st, ref, ready>>

Start(t) ==
    /\ build[t] = "queued"
    /\ BuildWhileEvicting \/ t \notin marker
    /\ build' = [build EXCEPT ![t] = "running"]
    /\ UNCHANGED <<record, bytes, marker, reserved, st, ref, ready, seen>>

Publish(t) ==
    /\ build[t] = "running"
    /\ bytes' = bytes \cup {t}
    /\ build' = [build EXCEPT ![t] = "published"]
    /\ UNCHANGED <<record, marker, reserved, st, ref, ready, seen>>

Record(t) ==
    /\ build[t] = "published"
    /\ record' = record \cup {t}
    /\ build' = [build EXCEPT ![t] = "idle"]
    /\ UNCHANGED <<bytes, marker, reserved, st, ref, ready, seen>>

\* Prepared from the store: the fleet copies the image and keeps its copy.
Prepare(f) ==
    /\ st[f] = "waiting" /\ Has(ref[f])
    /\ st' = [st EXCEPT ![f] = "prepared"]
    /\ UNCHANGED <<record, bytes, marker, reserved, build, ref, ready, seen>>

\* A fleet stopped before it was prepared: its reference goes. (A prepared fleet's
\* stop changes nothing here: it boots its own copy.)
Stop(f) ==
    /\ st[f] = "waiting"
    /\ st' = [st EXCEPT ![f] = "stopped"]
    /\ UNCHANGED <<record, bytes, marker, reserved, build, ref, ready, seen>>

\* Its resume waits for the tag again; nothing was promised.
Resume(f) ==
    /\ st[f] = "stopped"
    /\ st' = [st EXCEPT ![f] = "waiting"]
    /\ seen' = [seen EXCEPT ![f] = FALSE]
    /\ UNCHANGED <<record, bytes, marker, reserved, build, ref, ready>>

Held == {ref[f] : f \in {g \in Fleets : st[g] \in {"waiting", "prepared"}}}
        \cup reserved \cup {t \in Tags : build[t] # "idle"}

\* The decision: one atomic write, after which the store does not have the tag.
Begin(t) ==
    /\ t \in record /\ t \notin marker
    /\ EvictIgnoresHolds \/ t \notin Held
    /\ marker' = marker \cup {t}
    /\ UNCHANGED <<record, bytes, reserved, build, st, ref, ready, seen>>

Delete(t) ==
    /\ t \in bytes
    /\ t \in marker \/ (DeleteUnmarked /\ t \in record /\ t \notin Held)
    /\ bytes' = bytes \ {t}
    /\ UNCHANGED <<record, marker, reserved, build, st, ref, ready, seen>>

Finish(t) ==
    /\ t \in marker /\ t \notin bytes
    /\ record' = record \ {t}
    /\ marker' = marker \ {t}
    /\ UNCHANGED <<bytes, reserved, build, st, ref, ready, seen>>

Next ==
    \/ \E f \in Fleets : (\E t \in Tags : Ask(f, t)) \/ Create(f) \/ Demand(f) \/ Prepare(f) \/ Stop(f) \/ Resume(f)
    \/ \E t \in Tags : Expire(t) \/ Start(t) \/ Publish(t) \/ Record(t) \/ Begin(t) \/ Delete(t) \/ Finish(t)

Spec == Init /\ [][Next]_vars

StoreConsistent == \A t \in Tags : Has(t) => t \in bytes
ImageKept == \A f \in Fleets : st[f] = "waiting" /\ seen[f] => Has(ref[f])
ReadyKept == \A f \in Fleets : st[f] = "asked" /\ ready[f] => Has(ref[f])
=============================================================================
