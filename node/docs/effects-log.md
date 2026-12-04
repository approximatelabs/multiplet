# L2 effects log and the usage fold

Status: the only meter. Usage, calls, resource samples, reservations, lifecycle and
Multiplet overhead are folds of this log (`crates/meter/src/effects/`).

## Decisions

1. **Per-fleet framed JSON lines plus retained totals.** Each fleet's records live under
   `<controlRoot>/effects/fleets/<id>/` (with node-level frames in `<controlRoot>/effects/effects.log`,
   and content-free usage totals for deleted fleets preserved in `<controlRoot>/effects/retained.jsonl`
   when a fleet directory is removed). Each
   line is `<crc32 hex> <Frame JSON>\n`. A frame is one append: a batch of effects that
   share one instant, so a 2,048-VM start is one line and one flush, not 2,048. An operator can inspect the logs with `grep` and `jq`.
   The controller's SQLite database stays separate and is owned by the node service.

2. **Writers: the host service and the node service.** The meter's write path (host jobs),
   the resource ledger and the host agent; the node service's observation tick appends calls
   and samples. Files the host (root) makes in `effects/` and `projections/` get the control
   root's owner, so both can write them.
   Writers serialize on an flock of `effects.log.lock`. A writer process keeps the end
   offset it last wrote. If another process grew the file in the meantime, the writer
   reads only that process's last frame. A new process reads only the tail.

3. **Acknowledged = flushed; fdatasync runs outside the lock.** The lock covers one
   `write(2)`. `fdatasync` follows after the lock is released and flushes every earlier
   byte, so concurrent writers share flushes. The durable part of the log is therefore
   always a prefix.

4. **Torn tails are repaired by the next writer, never by readers.** A killed writer can
   leave only a partial or unverifiable *last* line. Readers stop before it. The next
   writer truncates back to the last verified frame. A bad line that has good lines
   after it is damage, not a torn append: readers raise `CorruptLog` and nothing
   truncates it.

5. **Instants are `(boot_id, CLOCK_MONOTONIC ns)`, read under the lock.** Durations are
   only ever taken within one boot, so a wall-clock step cannot change usage.
   The frame's `wall` is for humans.

6. **Reboot is a fact, not a latch.** The first frame of every boot is `boot`. Folding it
   closes every incarnation still open at the earlier boot's last recorded instant. While
   anything runs, the host agent appends a `heartbeat` every 15 s, so at most one
   heartbeat period is uncounted (TLA `UncertaintyHeals`).

7. **Usage is a fold.** It is the integral over the open incarnations of
   `usage.unit_rate(membership)`. Counters are integers in nanosecond units: `active_ns`,
   `agent_ns`, and `unit_ns` (= meter unit ticks × 1000). There is one cumulative counter
   per `(fleet, counter)`, so there are no epochs or rebases to hand over. The view "as of
   now" extends the open interval to now. Only the *recorded* value (up to the log's last
   instant) is monotonic; usage settlement should read that one.

8. **Membership records drive the meter.** VM and harness membership changes produce
   `vm_started`, `vm_exited`, `harness_started` and `harness_exited` records. A retracted
   pre-launch count becomes `vm_exited(cause=never_ran)`; the fold charges that interval
   without those VMs.

9. **Opening balances.** Counters older than the log are adopted once by the host agent at
   start (`adopted`). The record is taken under the meter's lock, so no meter write can
   fall between the reading and the record. It keeps the meter's epoch and carries its
   sequence; the counter's reported sequence is that sequence plus the counter's records,
   so it never moves backwards within the epoch. A counter adopted before adoptions
   carried the sequence takes it once from the meter's file (`sequence_carried`).

10. **Reservations.** Each resource-ledger replacement records `reserved` (uid, generation,
    slot, cpu, memory, VM count) for every reservation it made or changed, and `released`
    for every reservation it dropped. A measurement-only change records nothing. The fold
    of these records equals the ledger's reservations. The summary is read with SQLite
    `json_extract`.

11. **Projections are caches.** The cached fold carries the log offset and the sequence
    number of its last frame and is validated against the log on load. It can be rebuilt
    by replaying the log.

## Records (`crates/meter/src/effects/schema.rs`)

Counter records (`fleet`, `counter`): `boot`, `heartbeat`,
`vm_started(fleet, counter, vms[{id, cpu_units, memory_mib}], uid)`,
`vm_exited(fleet, counter, vms, cause)`, `harness_started(fleet, counter, agents[[id, vm]], uid)`,
`harness_exited(fleet, counter, cause)`, `ready`, `adopted` (opening balances written by
earlier releases), `sequence_carried(fleet, counter, sequence)`. Exit causes: `stopped`,
`resized`, `replaced`, `never_ran`, `crashed` (a process exited without a stop).

Workspace records (`fleet` only, whatever counter meters it):
- `model_call`: one completed capture; ordered per agent by `(mark_ns, request_id)`
  (`mark_ns`: the response file's mtime). A capture the harness rewrote under the same
  id (a refused session resent) has a later mark: a second attempt, recorded as such.
  `model` is the spec's name for it, `upstream_model` and `error` are for operators;
  `usage: false` means the provider reported no token counts (unknown, not zero).
  `meter::effects::ingest::model_calls` pages a fleet's records out of the log (the
  archive's `metadata/requests.jsonl`, search); there is no other index of them.
- `trace_chunk(agent, ino, start, end, tools, renders, render_ns, admissions,
  admitted_immediately, reset_from)`: the complete lines of one agent's `trace.jsonl`; a
  tool call's id is its line's byte offset. `reset_from`: the trace was truncated in
  place below that cursor, and its lines are read again from 0.
- `resource_sample_batch(samples, ticks)`: one record per VM per sample window
  (`usage.sample_window_s`): the CPU counter and memory at the window's end, its peak
  and sum of memory and how many ticks it summarizes; `ticks` sum each fleet's memory
  over the window's ticks (a batch without them is one tick).
- `overhead_span(kind, duration_ns)` and `fleet_lifecycle(kind, cause, operation_id,
  duration_ns, stages)`: Multiplet spans that ended at the frame's instant; an
  operation's lifecycle kind counts once, however often a retry records it.

Node records: `reserved`, `released`.

## The fold

- Per counter: the time integrals, the opening balance (`epoch`, `opened_sequence`,
  `opened_billable_ns`) and the last few Multiplet-window intervals. A counter reports
  its epoch (the adopted meter's, else `u:<uid>`) and `opened_sequence + records`, so an
  upgrade never moves the control plane's counter backwards.
- Per workspace: aggregates only (per agent, model name, tool and VM; fleet memory as
  the per-tick sum over VMs; log-bucket histograms of call latency and time to first
  token for p50/p95; the last 240 sample windows of a running fleet; the last 64
  lifecycle entries; the last reservation). Raw records stay in the log; captures and
  traces stay in the run.
- A workspace is ingested under its lock against the fold caught up under it, so the
  log holds each record once; the fold still refuses a duplicate with bounded state:
  one capture watermark `(mark_ns, request_id)` and one trace cursor `(ino, end)` per
  agent.
- SR-04: `untraced_seconds = multiplet_seconds - traced_window_seconds`, where only the
  part of a span inside the counter's Multiplet window counts; the rest of a span is
  Multiplet time inside agent time (`agent_overhead_seconds`). A span reads the window
  as the last counter record left it and never moves a counter.
- Customer-facing accounting holds no provider model name, error text or operation id;
  the control plane stores it through an allowlist of numbers and names from the
  fleet's own spec.

## Ingestion

The node's observation tick appends each running fleet's new captures (complete,
settled for 2 s) and trace lines; a capture directory is remembered as read only once
that append succeeded. The VM readings of each tick are summarized per VM over the
sample window and appended once it ends (a restart loses at most one window). No append
carries more than `usage.frame_records` records: a large backlog is written as several
frames (a sample batch splits between fleets, never within one). A stop reads the rest once the harness has stopped; if that fails the stop
still succeeds, records the error in its timing, and the archive takes what was left.
Reads of usage never write; reading streams the log, and the fold's cache
(`projections/usage-fold.json`) is shared by every reader, the heartbeat included.

## Upgrade and rollback

A log written by an earlier release replays as it is (`adopted` and receipt-start
records decode); a verified frame is never truncated, and one this version cannot read
fails closed (`CorruptLog`). Counters adopted without a sequence take it once from
`runtime/execution-usage.json` (`sequence_carried`); afterwards that file is read only as
proof that a workspace was metered (`never_metered`).

The one-time migrations that moved model calls into the log (`usage-effects-log`) and split
the shared log into one log per fleet (`effects-per-fleet`) are finished; both remain listed
in `node/ops/layout.json`.

## Verification and performance

Rust tests in the meter crate exercise framing, torn-tail repair, corruption detection,
and equivalence between replay and incremental folds. The design targets durable append
p99 under 1 ms, a maximum write lock hold of 100 ms with eight concurrent writers, and
usage folding under 50 ms for 300 fleets and 2,048 VMs.
