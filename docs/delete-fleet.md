# Delete a fleet

Stop the fleet and then delete it by name or ID. Use its ID to look up the receipt after deletion, when the name is free to use again.

```sh
multiplet delete FLEET --dry-run
multiplet delete FLEET --yes
```

A preview reads the node and any configured archive storage and reports the current inventory under `would_remove`. If a required place cannot be reached, try the preview again when it is available. A running fleet receives HTTP 409 with “stop it first”. If another fleet uses a saved version for a seed or mounted volume, the error names the dependents.

The CLI follows the accepted deletion and prints its JSON receipt. While work is pending, the API returns HTTP 202 with `complete: false` and the outstanding places. The fleet reads as `deleting` and its files, views and resume action are unavailable. A failed verification identifies the affected storage in the receipt. Each pending receipt includes the step, its latest failure or queued state, and a future `retry_at` for the next scheduler check or retry. Every receipt states where it stands in `outcome`: `pending` while work or a check is outstanding, `complete` once everything that can be verified was verified clean, or `failed` when a check found something of the fleet left (listed in `left`) or a historical receipt cannot be verified. `retrying` says whether the service will try again by itself. The CLI keeps following a pending receipt and exits with status 1 only when `outcome` is `failed`. The service resumes durable jobs after a restart and continues retrying if you close the CLI. Repeat the delete by ID to retrieve the receipt. At completion, status returns HTTP 404 with code `deleted` and `error.details.deleted_at`.

The receipt counts node files and their logical length in `removed.node.logical_bytes` (also `would_remove.node.logical_bytes` in a preview), node database records, saved versions and their logical bytes, unique stored blobs, other objects, and open multipart uploads. Versions can share blobs, sparse holes and shared extents contribute to logical file length, and database byte counts measure field values. Adding these numbers together would double-count some data.

| Place | Data covered |
| --- | --- |
| Node workspace and every local archive generation | VM disks, fleet-prepared images, writable volumes, export images, seeds copied into the run, agent files and journals, raw model requests and responses, outbox, checkpoints, keys, capture, egress and connection logs |
| Node control and host state | Secret deliveries, archive-copy journals, restore staging, export staging, execution authority, fleet and operation rows, events, projection journals, intents, retirement receipts, metering effects and fold caches, driver jobs and worker logs, model admission assignments and logs, dataset materializations and partial pulls, resource allocations, cgroups, leases and both XFS quota projects |
| Archive / object storage (if configured) | Every saved run and its tags, versions registered from the fleet's exports, manifests and blobs exclusive to those versions, export and proof objects, and open multipart uploads, including sessions missing from the local transfer journal |

The service keeps a small tombstone: the fleet ID, the deletion time and the aggregate receipt. It omits the display name. Content-free stop usage totals remain so each run's agent-seconds, CPU-seconds and token counts can still be accounted for. Other versions keep their referenced blobs. Separately uploaded inputs and shared content-addressed image builds belong to the node independently of the fleet.

Copies already downloaded and entries in shared operating-system journals follow their recipients’ or operators’ retention.

On a standalone node, the public API route is `DELETE /cp/v1/fleets/{id}` (accepts `?dry_run=1`). On a managed node, the control-plane node protocol uses `DELETE /node/v1/fleets/{id}`.

## Physical verification

The node's last forget step checkpoints its database and checks its storage. Complete means everything that can be verified was verified clean.

Every private byte a fleet has on a node belongs to something one removal deletes: its directories, the files its deletion recorded, its own usage log under `effects/fleets/FLEET/`, and its rows, found by fleet ID or node UID. The node's check after a deletion therefore reads nothing else:

- The fleet workspace, `fleet-control/FLEET`, `secrets/FLEET`, `archive-restores/FLEET`, `effects/fleets/FLEET` and the fleet directory under the configured archive root (default `control/run-archives`) must be absent. This covers volumes, disks, private images, pack snapshots, partial generations and the fleet's usage records. Every other path the deletion removed (local archive and timing files, export directories, exclusive dataset cache entries and assets no other fleet uses, and host `jobs`, `execution-scopes` and `resource-reclaim` entries) must be absent too.
- No row of the fleet may remain in `control.sqlite` (apart from its `deleted` tombstone) or the host's `resources.sqlite`. Each is checked by indexed queries after its WAL was checkpointed and truncated. Rows are deleted with secure deletion, so no copy of their bytes stays in the file.
- The fleet's content-free usage totals (integrated seconds, model call and token totals, tool calls, CPU-seconds and memory) are appended to `effects/retained.jsonl` before its usage log is removed.

The fleet's digest-named writer fence in `project-locks` keeps only its revocation and verification flag. The deletion job keeps its node UID and the paths it removed until the check passes, then only the receipt until acknowledged.

Operators can repeat the check independently, with an optional known marker. With a marker, it also searches every file under the node's control, host and archive roots for its literal bytes, file names included, and reports the files and bytes it read. A non-clean check exits nonzero.

```sh
sudo multiplet node --state /data/multiplet/control verify-deleted FLEET_ID --marker TEXT
```

For a historical fleet, `--uid` supplies a previously recorded UID to check the ledger for.

| Serving database or directory | Physical handling |
| --- | --- |
| Node `control.sqlite` | Secure deletion on writing connections, including during B-tree page rebuilds (the vendored SQLite scrubs the gap a rebuild leaves). The node checkpoints and truncates the WAL, then checks the fleet's records by key. |
| Host `resources.sqlite` | Secure deletion of allocations, transitions, grants, demands and waiters. The host checkpoints and truncates its WAL, then checks them by UID. |
| Node per-run search/viewer databases | Secure deletion on index writers. Remove the owning workspace, local archive, pack scratch, saved run or viewer cache, including `index.sqlite`, search shards, `entries.sqlite` and their sidecars. A packed index is removed with its archive or exclusive object blob. |
| Node usage records | Each fleet's effects log, its lock, quarantine and saved fold live in `effects/fleets/FLEET/`; deletion removes the directory after appending the fleet's content-free totals to `effects/retained.jsonl`. No other fleet's records are read or rewritten. |
| Host directories | The `jobs` and `resource-reclaim` entries of the fleet are removed by name and checked absent. |

Each large history table is purged in transactions of at most 64 rows. Row selection runs outside write transactions. The worker checks a 25 ms time budget between row deletes. A single row, commit or filesystem sync can exceed it. The node and the host each ask for a WAL TRUNCATE checkpoint with a 5-second lock wait; a reader still holding older pages leaves the deletion pending, and the next pass asks again.

The local API gives pending verification two minutes before reporting a conflict. Deletion time includes settlement, purging rows in batches, and checking shared storage. A healthy fleet can finish while another fleet waits for an outstanding checkpoint.

The busy-node regression has a 90-second end-to-end completion budget (eight simulated 32-agent fleets alongside the stopped two-agent target, four writers, overlapping readers and about 71 GB of controller data). A reader pinned indefinitely or a continuing residual keeps the receipt pending.

On a synthetic 9.15 GB node database with 1,048,576 indexed request records, deleting 32,768 interleaved records took 1,061 ms with secure deletion and 781 ms with it disabled. The final secure checkpoint took 1.4 ms and the longest secure batch took 6.7 ms. Across both runs, 269 competing commits had p99 18.6 ms and maximum 37.3 ms. Filesystem latency, the WAL backlog and blob sizes affect actual timings.

A scan establishes the presence or absence of the literal byte sequence in the accessible serving files. Historical free-page bytes created before secure deletion was enabled may require separate database maintenance. Compression, encryption, filesystem journals and unallocated blocks, snapshots, already-issued backups and downloaded copies are outside the literal-byte proof.
