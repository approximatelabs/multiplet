# Deleting a fleet's data

US-14: deleting a stopped fleet erases everything private of it. What may stay: a tombstone
(fleet id, time) and content-free usage totals. US-23: usage stays
exact, so the totals are taken before the records go.

The rule: **every private byte of a fleet has an owner that one `unlink`, `rm -r` or keyed
`DELETE` removes.** Deletion is then proportional to the fleet, and checking it is existence
checks and keyed queries, not reading the whole node.

## Where a fleet's private data lives

| Data | Where | Removed by |
|---|---|---|
| Workspace: volumes, VM disks, transcripts, captures, journals, runtime state | `projects/<id>/` | `rm -r` (host, after releasing mounts) |
| Saved runs, restores, secrets, exports, private datasets and assets | `run-archives/<id>/`, `archive-restores/<id>/`, `secrets/<id>/`, `archives/<archive>.*`, `exports/<x>/`, `datasets/<digest>*`, `assets/<sha>` no other fleet uses | `rm -r` / `unlink` of the paths the deletion job records |
| Usage records: model and tool calls, samples, starts, stops, reservations | **`effects/fleets/<id>/`**: the fleet's effects log, its lock and quarantine, its saved fold | `rm -r` of that directory (`meter::effects::fleets::erase`) |
| Node rows: fleet, revisions (the spec), events, operations, intents, settings | `control.sqlite`, by fleet id or uid (`control_erasure::fleet_rows`) | keyed `DELETE` under `secure_delete` |
| Public API rows | `control.sqlite` (`public_fleets`, `seeds`, `exports`, `copies`), by fleet id | keyed `DELETE`; the `deleted` tombstone stays |
| Host records | `resources.sqlite` by uid; `jobs/`, `resource-reclaim/` entries | keyed `DELETE`; `rm -r` |
| Content-free totals (kept) | `effects/retained.jsonl`, one line per deleted fleet | never |

Before, all fleets shared one append-only `effects/effects.log` (2.63 GB on a busy node, never
compacted): erasing one fleet read it twice and rewrote it whole, then a byte scan read ~4.4 GB
of node state for the fleet id. Now `effects/effects.log` keeps only node records (boots,
heartbeats) and records that name no fleet. Records are routed by owner (`fleets::route`); a
fleet log is an ordinary effects log (same framing, torn-tail repair, boot records), and each
fleet with an open incarnation gets the heartbeats. The node fold is the union of the per-log
folds, which are disjoint; a log last written in an earlier boot is closed at its last frame,
as the shared log closed it at the next boot record.

## What delete does

1. Refuse unless stopped and idle; record the job (uid, paths, receipt) and seal the writer
   fence in one write (unchanged).
2. Delete the fleet's rows by key, 64 at a time (unchanged).
3. Host: release cgroups, network, mounts, quotas; remove workspace and saved runs; erase its
   ledger rows; then `fleets::erase`: fold the fleet's log to its end, append its totals to
   `effects/retained.jsonl`, `rm -r effects/fleets/<id>/`. No other fleet's bytes are touched.
4. Remove the recorded paths and unreferenced assets, and the public rows (unchanged).
5. Check (below). Mark the fence verified; keep only the receipt until acknowledged.

## What the check reads

- **Existence**: workspace, `fleet-control/<id>`, `secrets/<id>`, `archive-restores/<id>`,
  `effects/fleets/<id>`, the saved-run directory and every path the job recorded are absent.
- **Keyed rows**: none of the fleet in `control.sqlite` (but its `deleted` tombstone)
  or `resources.sqlite` (by uid), after each WAL is checkpointed and truncated, so no older
  copy of a page `secure_delete` zeroed stays in it. A reader holding old pages makes it
  pending; the next pass asks again.

The vendored SQLite stays (the build pins archive bytes) with its `rebuildPage` scrub, which
is what makes `secure_delete` leave no copy of a deleted cell. The end-to-end test plants a
canary in a fleet's prompt, assets, datasets, exports, workspace, host jobs, rows and usage
records, deletes it, finds the canary in no file under the node's roots and finds its totals
in `retained.jsonl`. `multiplet node verify-deleted FLEET --marker TEXT` runs the same check
plus a plain byte search of every file.

## Encryption: not now

A per-fleet key shredded on delete makes leftovers unreadable where files and rows cannot be
reliably erased: filesystem slack, SSD remapping, snapshots, backups. That is not what US-14
checks (a search of Multiplet's storage), and covering only usage logs would give an uneven
promise: most of a fleet's private bytes are VM disks and volumes on XFS, which has no fscrypt,
so covering them means a dm-crypt device per fleet. With each fleet's data in its own
directories, adding that later is local: a key per fleet beside its fence, the workspace images
and `effects/fleets/<id>/` encrypted under it, the key unlinked first on delete.

## Existing nodes

The shared log is split once, by the drained switch (layout migration `effects-per-fleet`) or by
the first process that touches the node's effects, under the shared log's writer lock. Each
fleet's log keeps its frames' sequence, boot and time, plus the last frame of every earlier
boot and the next boot record, so its fold from zero equals the shared fold restricted to it;
its saved fold is cut from the shared one, so nothing refolds. Publishing is crash-safe
(`fleets.split/` renamed to `fleets/`, then the node-only log replaces the shared one; a marker
finishes an interrupted swap). A rollback is refused once split: the earlier release reads only
the shared log. On a synthetic 2.73 GB log (300 fleets) the split takes 40-47 s.

## Removed

`capture::forget` and `carry_fold`, `fold::forget_fleet`, `fold::remap_offsets` (the whole-log
rewrite); `nodecore::verification_scan` (byte scanner), `nodecore::sqlite_audit` (raw page and
WAL reader), the scan of `verify_deleted`; the host's verification subprocess and job pool
(`host_verify`); the hashed inventory in the deletion fence and `control_erasure::former_uid`.
