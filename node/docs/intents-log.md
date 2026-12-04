# L1 intents log

Status: **the source**. The intents log and its fold are the controller's only
control state: requested state (`running` | `stopped`), stop reason, funding,
constraints, the host's permission epoch, and the node's hold and maintenance. Stop and
resume are rows, not spec revisions, so they do not change a fleet's generation.
L2 is described in `effects-log.md`.

## Decisions

1. **A table in the controller's database, insert-only.**
   `intents(seq, request_id UNIQUE, scope, body, at, follows)`. Triggers abort any
   `UPDATE` or `DELETE`.
   - A row is one batch of intents for one scope: `fleet:<uid>` (uid, not name, so a
     reused name is a new history) or `node`.
   - The body is a tagged union:
     `create(name, generation, requested: running|stopped, lifetime_s?)`, `update`
     (generation or lifetime), `stop(reason)`, `resume`,
     `fund(ceiling)`, `constraint_set(key, owner, cause, scope, latched)`,
     `constraint_cleared(key)`, `adopt(epoch, host_stop_epoch)`,
     `host_stop_seen(epoch)`, `hold(enabled)`, `maintenance(on)`.
   - `stop.reason` is one of the stop reasons in `crates/spec/src/phases.rs`. The owner's stop is
     `requested`; the node's own stops record theirs (`lifetime`, `build_failed`,
     `start_failed`, `recovery_failed`, `disk_full`, `runtime_incompatible`) beside the
     latched constraint that gates them.

2. **The only write.** Every intent and constraint transition goes through `Controller::record`:
   it appends one row (via `nodecore::control`, which also updates the head) and publishes
   the authority snapshot of the new fold, in the transition's transaction. A row
   that fails fails the transition. Node scope (`hold`, `maintenance`) goes through
   `Controller::node_record`; the queue is held while either is on (`NodeState::queue_hold`).

3. **`request_id` is unique.** A request's first row carries its id. Later stagings of
   the same request carry `follows=<id>`. If an id that an earlier request already used
   arrives again, the authoritative path applied that request twice. That is a
   `RequestsResolve` violation: it is counted (`capture.COUNTS["duplicates"]`), logged,
   and recorded with `follows`.

4. **`effective`, the stop and the epoch are derived.** `fold.decide` applies the same
   rule as `control.decide` (requested `stopped`, or any fleet-scope constraint, means
   `stopped`). A stop records its reason and time (`stop_reason`, `stopped_at`) once:
   stopping a stopped fleet preserves both. A resume clears them. The epoch the
   host's permissions carry is 1 at creation and +1 at every later flip of `effective`.

5. **Heads are a cache.** `intent_heads(scope, seq, state)` holds each scope's fold. It
   is stamped with the seq it reflects and written only by the capture. Replaying the
   rows (`fold.replay`) reproduces it byte-identically, so it can always be rebuilt
   from the rows. Deleting it without rebuilding makes the next staging write a fresh
   opening row.

6. **The controller owns intent writes.** The executor, host jobs and admission
   daemons read the published authority and gates.

## The one rewrite

The log is insert-only, with one exception: the release that made a fleet `running`
or `stopped` rewrote it once (store schema version 13), with the services stopped, in
one transaction: the insert-only triggers dropped, every row's earlier words rewritten
to the stop lifecycle, the heads rebuilt by `fold.replay`, and the triggers
created again. No decoder for the earlier words is kept.

## Verification cases

- Insert-only triggers; request-id uniqueness.
- Intent invariants as properties over 300 random logs:
  - a fleet stopped by request alone runs again on `resume`;
  - effective = `control.decide` over the fold;
  - `epoch_seq` = the row of the flip.
- Replay is byte-identical however the rows are split and reloaded.
- The real controller through apply, stop, resume, hold, maintenance and clear, and
  extend:
  - replay equals the heads byte for byte;
  - the published snapshot (epoch, effective, requested, stop reason) is the fold's;
  - a stop leaves the generation unchanged;
  - every record kind appears.
- Epochs: 1, +1 per later flip, none for a mode change.
- Request id on the first row, `follows` on the rest.
- Crash: 8 kills of a writer committing (row + mutation) in a loop. Every acknowledged
  row is present, and rows equal mutations, so nothing was split.
- Lifecycle walks, after every step: replay equals heads, and the published snapshot is
  the fold's.

## Performance

Measured on a node:
- capture per staging, inside the writer lock: p50 0.025 ms, p99 0.031 ms;
- fold of 300 fleets and 9,300 rows (a month of a busy node): 6 ms;
- comparison round: one query per fleet, every 60 s.
