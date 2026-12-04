# One lifecycle machine per fleet

Each fleet's lifecycle is governed by one canonical record and one derived phase, unifying
control intent, execution authority, operations, and observed host state. Storage state
machines (tier, archival, release, and transfers) are documented separately in
[docs/storage.md](storage.md).

## The record

One row per fleet, written by one owner per field:

| Field | Values | Writer |
|---|---|---|
| `desired` | `running` / `stopped{reason}` / `deleting` | controller, from the user's or operator's verb and from its own decisions (lifetime, start failure, recovery failure, runtime break) |
| `epoch` | integer, bumped on every change of `desired` or of a constraint | controller (the L1 intent log fold) |
| `constraints` | operator and system gates (`maintenance`, `recovery-failed`, `runtime-incompatible`, `cleanup-pending`, `funding-stop`) | their issuer, through the L1 intent log |
| `observed` | `stopped` / `live{boot, ready}` | fold of the host's L2 effects log (`boot`, `started`, `ready`, `exited`) |
| `job` | none / `start` / `stop` / `delete`, with `attempt`, `next_at`, `error` | controller |
| `prepared` | images ready | image store |

`desired`, `epoch` and `constraints` are the L1 head (`intent_heads`, folded from `intents/`).
`observed` (`stopped` / `held` / `live`: what the host holds) and `job` live in
`fleets.observed` and `fleets.job`; the `operations` rows keep attempts, errors and request ids.

## The derived phase

```rust
pub fn phase(desired: Desired, observed: Observed, job: Option<JobKind>, prepared: bool) -> Phase
```

- `job == Some(Stop)` or (`desired != running` and `observed` live) -> `stopping`
- `desired != running` -> `stopped`
- `observed` live and ready -> `running`
- `job == Some(Start)` -> `starting`
- `prepared` -> `queued`, else `building`

`phase` is never stored: `core_verified::fleet_phase::phase`, called through the
`fleet_phase` SQL function (with `held`, a stop in L1 is `stopping`).

## Authority epochs, constraints, revocation

- Epochs and constraints stay. They are what a host actuator checks under the authority gate
  (`fleet-control/NAME/execution-authority.lock`); the epoch is what revokes a worker that
  already holds a permission. A stop or delete bumps the epoch, the host refuses any effect of
  an older epoch, and the host's stop path runs under the same gate.
- Allowance exhaustion: the host refuses every new effect at admission
  (`nodecore::authority::check`). Stopping what already runs is handled by
  `Controller::lifetime_and_stop` in its pass over active fleets (settled fleets are skipped by
  `store::phases::settled_sql`).
- Start timeout: enforced in the same controller pass — a fleet whose current start has not
  reached `running` within `controller.start_timeout_s` (in the central config store; imported
  from the legacy `platform.json` key `executionStartupTimeoutS`) is stopped with reason
  `start_failed` (resumable).
- Deletion: the deletion fence (`project-locks/<hash>.writers`) is the cross-process writer
  exclusion and outlives the fleet's database row (it carries the erasure inventory). It is
  kept as is: it is not a second lifecycle machine, and `desired = deleting` in a row that
  forget erases cannot revoke a worker that already holds a file.
