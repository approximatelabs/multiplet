---------------------------- MODULE RevisionIntent ----------------------------
(***************************************************************************)
(* Models controller L1 requested state (`running` / `stopped`) and spec   *)
(* revisions (`fleets.generation` + `revisions.spec.state`) under          *)
(* concurrent `Stop`, `Resume`, `Apply`, `Mutate` (`cmd_priority`/         *)
(* `cmd_extend`), and `ReplaceFailedAgent` racing with `WriteRevision`.    *)
(*                                                                         *)
(* Key subtlety: `Stop` and `Resume` append `Intent::Stopped` /            *)
(* `Intent::Resumed` without incrementing `gen` (`fleets.generation`).     *)
(* Non-lifecycle writers (`Mutate`, `ReplaceFailedAgent`) read the fleet   *)
(* before acquiring `write_lock`, so they can hold a stale `running` spec  *)
(* after a concurrent `Stop`.                                              *)
(*                                                                         *)
(* Safety mechanism (controller/{mod.rs,revisions.rs}):                    *)
(*   1. `WriteRevision` takes `mode \in {"PreserveRequested",              *)
(*      "ApplyRequested"}`; only `Apply` passes `"ApplyRequested"`.        *)
(*   2. `MutateCommit` re-checks BOTH `gen = mutateGen` AND                *)
(*      `requested = mutateReq` under `write_lock`.                        *)
(*   3. `ReplaceCommit` re-checks `gen = replaceGen` AND                   *)
(*      `requested = "running"` under `write_lock`.                        *)
(*                                                                         *)
(* Proves `StoppedStaysStoppedUntilExplicitResume`: once stopped, a fleet  *)
(* NEVER returns to `running` unless an explicit `Resume` or               *)
(* `Apply("running")` commits.                                             *)
(***************************************************************************)
EXTENDS Integers

CONSTANTS MaxGen

ASSUME MaxGen >= 2

States == {"running", "stopped"}

VARIABLES requested,      \* L1 folded head.requested: "running" | "stopped"
          gen,            \* fleets.generation: 1..MaxGen
          storedState,    \* revisions[gen].spec.state: "running" | "stopped"
          lastIntent,     \* last L1 intent emitted: "created" | "stopped" | "resumed" | "updated"
          explicitResume, \* TRUE iff the last step was an explicit Resume or Apply("running")
          \* In-flight Apply (reads gen before write_lock)
          applyState,     \* "idle" | "preflight"
          applyGen,       \* generation observed during preflight
          applyTarget,    \* desired run state of the applied spec
          \* In-flight Mutate (cmd_priority / cmd_extend)
          mutateState,    \* "idle" | "preflight"
          mutateGen,      \* generation observed before write_lock
          mutateReq,      \* requested state observed before write_lock
          \* In-flight ReplaceFailedAgent (observe -> replace_failed_agents)
          replaceState,   \* "idle" | "observed"
          replaceGen,     \* generation observed by observe()
          replaceReq      \* requested state observed by observe()

vars == <<requested, gen, storedState, lastIntent, explicitResume,
          applyState, applyGen, applyTarget,
          mutateState, mutateGen, mutateReq,
          replaceState, replaceGen, replaceReq>>

Init ==
    /\ requested = "running"
    /\ gen = 1
    /\ storedState = "running"
    /\ lastIntent = "created"
    /\ explicitResume = FALSE
    /\ applyState = "idle"
    /\ applyGen = 1
    /\ applyTarget = "running"
    /\ mutateState = "idle"
    /\ mutateGen = 1
    /\ mutateReq = "running"
    /\ replaceState = "idle"
    /\ replaceGen = 1
    /\ replaceReq = "running"

\* `write_revision(..., mode)` under `write_lock`:
\* Only `"ApplyRequested"` may emit `Intent::Resumed` or `Intent::Stopped`.
WriteRevision(specState, mode) ==
    /\ gen' = gen + 1
    /\ storedState' = specState
    /\ IF mode = "ApplyRequested" /\ specState # requested
         THEN /\ requested' = specState
              /\ lastIntent' = IF specState = "running" THEN "resumed" ELSE "stopped"
              /\ explicitResume' = (specState = "running")
         ELSE /\ UNCHANGED requested
              /\ lastIntent' = "updated"
              /\ explicitResume' = FALSE

\* `cmd_stop`: appends Intent::Stopped without incrementing `gen`.
Stop ==
    /\ requested = "running"
    /\ requested' = "stopped"
    /\ lastIntent' = "stopped"
    /\ explicitResume' = FALSE
    /\ UNCHANGED <<gen, storedState,
                   applyState, applyGen, applyTarget,
                   mutateState, mutateGen, mutateReq,
                   replaceState, replaceGen, replaceReq>>

\* `cmd_resume`: appends Intent::Resumed without incrementing `gen`.
Resume ==
    /\ requested = "stopped"
    /\ requested' = "running"
    /\ lastIntent' = "resumed"
    /\ explicitResume' = TRUE
    /\ UNCHANGED <<gen, storedState,
                   applyState, applyGen, applyTarget,
                   mutateState, mutateGen, mutateReq,
                   replaceState, replaceGen, replaceReq>>

\* Explicit apply begins preflight against current `gen`.
ApplyStart(target) ==
    /\ applyState = "idle"
    /\ target \in States
    /\ applyState' = "preflight"
    /\ applyGen' = gen
    /\ applyTarget' = target
    /\ explicitResume' = FALSE
    /\ UNCHANGED <<requested, gen, storedState, lastIntent,
                   mutateState, mutateGen, mutateReq,
                   replaceState, replaceGen, replaceReq>>

\* Explicit apply commits under `write_lock` with `ApplyRequested`.
ApplyCommit ==
    /\ applyState = "preflight"
    /\ applyState' = "idle"
    /\ IF gen = applyGen /\ gen < MaxGen
         THEN WriteRevision(applyTarget, "ApplyRequested")
         ELSE /\ explicitResume' = FALSE
              /\ UNCHANGED <<requested, gen, storedState, lastIntent>>
    /\ UNCHANGED <<applyGen, applyTarget,
                   mutateState, mutateGen, mutateReq,
                   replaceState, replaceGen, replaceReq>>

\* Non-lifecycle `mutate` (`cmd_priority` / `cmd_extend`) reads fleet before `write_lock`.
MutateStart ==
    /\ mutateState = "idle"
    /\ mutateState' = "preflight"
    /\ mutateGen' = gen
    /\ mutateReq' = requested
    /\ explicitResume' = FALSE
    /\ UNCHANGED <<requested, gen, storedState, lastIntent,
                   applyState, applyGen, applyTarget,
                   replaceState, replaceGen, replaceReq>>

\* `mutate` commits under `write_lock`: checks BOTH `gen` and `head.requested`,
\* and writes with `PreserveRequested` (never synthesizes Resumed/Stopped).
MutateCommit ==
    /\ mutateState = "preflight"
    /\ mutateState' = "idle"
    /\ IF gen = mutateGen /\ requested = mutateReq /\ gen < MaxGen
         THEN WriteRevision(mutateReq, "PreserveRequested")
         ELSE /\ explicitResume' = FALSE
              /\ UNCHANGED <<requested, gen, storedState, lastIntent>>
    /\ UNCHANGED <<applyState, applyGen, applyTarget,
                   mutateGen, mutateReq,
                   replaceState, replaceGen, replaceReq>>

\* `observe()` snapshots a running fleet before calling `replace_failed_agents`.
ReplaceStart ==
    /\ replaceState = "idle"
    /\ requested = "running"
    /\ replaceState' = "observed"
    /\ replaceGen' = gen
    /\ replaceReq' = requested
    /\ explicitResume' = FALSE
    /\ UNCHANGED <<requested, gen, storedState, lastIntent,
                   applyState, applyGen, applyTarget,
                   mutateState, mutateGen, mutateReq>>

\* `replace_failed_agents` commits under `write_lock`: re-checks `gen` AND
\* `head.requested = "running"`, and writes with `PreserveRequested`.
ReplaceCommit ==
    /\ replaceState = "observed"
    /\ replaceState' = "idle"
    /\ IF gen = replaceGen /\ requested = "running" /\ gen < MaxGen
         THEN WriteRevision(replaceReq, "PreserveRequested")
         ELSE /\ explicitResume' = FALSE
              /\ UNCHANGED <<requested, gen, storedState, lastIntent>>
    /\ UNCHANGED <<applyState, applyGen, applyTarget,
                   mutateState, mutateGen, mutateReq,
                   replaceGen, replaceReq>>

Next ==
    \/ Stop
    \/ Resume
    \/ \E t \in States : ApplyStart(t)
    \/ ApplyCommit
    \/ MutateStart
    \/ MutateCommit
    \/ ReplaceStart
    \/ ReplaceCommit

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ requested \in States
    /\ gen \in 1..MaxGen
    /\ storedState \in States
    /\ lastIntent \in {"created", "stopped", "resumed", "updated"}
    /\ explicitResume \in BOOLEAN
    /\ applyState \in {"idle", "preflight"}
    /\ applyGen \in 1..MaxGen
    /\ applyTarget \in States
    /\ mutateState \in {"idle", "preflight"}
    /\ mutateGen \in 1..MaxGen
    /\ mutateReq \in States
    /\ replaceState \in {"idle", "observed"}
    /\ replaceGen \in 1..MaxGen
    /\ replaceReq \in States

\* Core safety theorem: a stopped fleet NEVER becomes running unless an explicit
\* Resume or Apply("running") occurred in that step.
StoppedStaysStoppedUntilExplicitResume ==
    [][(requested = "stopped" /\ requested' = "running") => explicitResume']_vars

\* No non-lifecycle revision ever emits Intent::Resumed.
NoSpuriousResumeIntent ==
    [][(lastIntent' = "resumed" /\ lastIntent # "resumed") => explicitResume']_vars

\* Whenever a new revision is written, its stored spec.state agrees with L1 requested state.
WrittenRevisionMatchesRequested ==
    [][(gen' > gen) => (storedState' = requested')]_vars
================================================================================
