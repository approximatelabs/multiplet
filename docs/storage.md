# Run storage

How a fleet's run data is kept, saved and released (US-05, US-11, US-16, US-17,
SR-09). The code is `crates/nodecore/src/run_storage.rs`, which holds the record and
the runner rules. The work itself is done by `hostmisc::archive_job::archive` (pack) and
`nodecore::coldstore::release`. The runner executes up to `storage.job_workers` jobs
concurrently (default `4`), and `spec/tla/PackSlot.tla` models per-slot pack transitions.

## The record

There is one file per fleet, `<workspace>/runtime/run-storage.json`. The host service
writes it, and nothing else does. Everything else reads it.

| Field | Meaning |
|---|---|
| `local` | `present` or `released`, with the stop revision it holds. Each lasting stop is a new revision. |
| `saved` | The newest archive version (`<archive root>/<workspace>/<n>`), the revision it holds, and `verified_remote`: whether its destination verified it. |
| `job` | At most one job: `archive` or `release`. It has an `attempt` count, `next_at`, a `checkpoint` (the version it works on; for a release, set when it commits to removing data) and a `reason`. `parked` means it will not be retried. |
| `stopped_at` | The time of the newest stop the record holds. |

A fleet with a runnable job also has an entry in `<state>/storage-jobs/`. The runner reads
that directory only, never every fleet. A workspace without a record holds a fleet that
never stopped.

**Retry rule.** A failed attempt is retried after 60 s, and the wait quadruples each time up
to 1 h. A permanent failure (corrupt input, archiving switched off) parks the job after one
retry. Any failure parks it after 6 attempts. A parked job shows its reason in
`GET /fleets/{id}/storage` (`error`) and in the archives listing (`pack.state = failed`).
The next stop, resume or delete replaces it.

**Mounts** are held by their users:

- A running fleet holds its own images: its start mounts them and its stop unmounts them.
- A job or a reader takes a hold, which is a locked file under `runtime/holds/`. The hold
  ends when it is dropped or when its process dies.
- The last holder to let go asks the host to unmount (`exports let-go`); read-only mounts
  linger briefly (`storage.read_mounts_linger_s`, default `10 s`) before unmount so back-to-back
  reads reuse them.
- When the host service starts, it unmounts images that no running fleet uses and no one
  holds. Nothing is mounted in advance.

## What happens

- **Stop.** The record gets a new revision and an `archive` job. The controller tells the
  host when the stop completes. If that call is lost, the stop is still found in three
  places, because each compares the fleet's durable stop record (meter authority) with
  `stopped_at`:
  - every storage call for that fleet;
  - the controller's pass over fleets stopped in the last ten minutes, once a minute;
  - the host service's start.
- **Archive.**
  - The job snapshots the stopped run folder (a reflink copy) and starts the packer
    process, which is capped in the bulk group.
  - The packer writes version `n` and seals it (every new blob is re-read against its
    sha256).
  - The job logs progress every 60 s. It stops a packer whose heartbeat has not moved for
    600 s, and any pack past `storage.pack_limit_s` (default `21600 s` / `6 h`).
  - Two quick stops are saved one after the other.
- **Resume.** A fleet resumes only while its run is on its node. A resume of a released
  fleet, or of one whose release has committed, is refused `not_resumable` with the reason
  `run_archived`: its saved run is a dataset a new fleet mounts. A resume accepted just
  before the release commits ends stopped (`start_failed`), not waiting. Every other
  start goes ahead. If the stop has not been snapshotted yet, the start takes the snapshot
  first, or waits for the pack when snapshots are off. A release that has not committed is
  called off.
- **Release.** This runs `storage.hot_disk_retention_s` (8 h by default) after a stop whose
  save is verified. Under disk pressure (above the reclaim watermark) it runs earlier.
  - It first checks that the save still covers the folder: file sizes and times, and the VM
    disks. If the folder changed, the fleet is archived again instead.
  - It then records owners and empty folders, commits, and removes the bulk (`agents`,
    `requests`, `telemetry`, `executions`, `volumes`, the covered capture records, and the
    VM disks).
- **Delete.** Deleting a fleet cancels its job; the packer is killed within about a second.
  The host's erasure waits up to 10 s for the job to let go of the fleet.
- **Crash.** A job is in the record, so after a restart it is due again:
  - a pack starts over from its snapshot;
  - a committed release finishes its unlinks.

## Standalone and hosted

| | Standalone (no control plane link) | Hosted (linked) |
|---|---|---|
| Verified destination | The node's own archive root: a save is verified once sealed | Object storage: the control plane copies the version, verifies it, and calls `POST /fleets/{id}/archives/{n}/stored` |
| Release | Keeps the archive, which is where the run lives | Removes the local versions the verified copy covers, unless `keep_local_archive` is set |
| Reading a stopped run | The public listener reads the archive, and keeps it as dataset `fleet-<id>.run-<n>` when it is first read | The control plane reads its copy |

## Transfer modules

Three modules handle presigned-URL transfers between a node and an external control plane:

- `crates/nodecore/src/archive_copy.rs`: sealing and multipart upload of a saved run version;
- `crates/nodecore/src/coldstore.rs`: downloading and releasing saved run versions;
- `crates/nodecore/src/transfers.rs`: volume exports and asset pulls.

## Operator checklist after a deploy

Use one fleet with one VM. Times are what a healthy node shows; anything slower than twice
these numbers is worth a look.

1. **Stop it:** `multiplet stop --yes FLEET` ends `stopped` within about 15 s (the drain, then the
   VM).
2. **Saved run appears:** within about 60 s of the stop.
   - `multiplet dataset pull fleet-<id>.run-<n>@latest DIR`, then `multiplet archive ls DIR`
     and `multiplet archive verify DIR`, read it (as `checks/stories/US-16-saved-runs.sh`
     does).
   - `GET /fleets/{id}/archives` shows it in `saved`, with `pack.state = saved` and
     `pack_due = null`.
   - On the node, `<workspace>/runtime/run-storage.json` shows `saved.archive = n` and no
     `job` (standalone), or no job until the copy verifies (hosted).
3. **Resume:** `multiplet resume --yes FLEET` is running within about 30 s, with the same agent
   ids. The run folder is still local.
4. **Runs again:** an agent answers a message, and a sentinel file on the VM disk is still
   there.
5. **Stop again:** stopped within about 15 s. A second version appears within about 60 s,
   and `multiplet archive diff DIR2 PATH --against DIR1` shows only what changed.
6. **Release (optional):**
   - Set `storage.hot_disk_retention_s` to 60. About 60 s after the save, `GET
     /fleets/{id}/storage` shows `tier = archived` and the VM disk is gone from the node.
   - Resume: refused `409 not_resumable` (`run_archived`). `multiplet run` of a fleet file that
     mounts the saved run as a dataset starts a new fleet with its files.
7. **Delete:** `multiplet delete --yes FLEET` finishes within about 10 s. Its workspace and its
   entry in `<state>/storage-jobs/` are gone, and no packer process is left (`pgrep -af
   archive_job` shows none for it).
