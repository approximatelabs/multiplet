# Datasets (`multiplet-dataset/v1` and `v2`)

A **dataset** is a named, versioned set of files that an organization owns. A fleet
seeds a writable volume (here `shared`, the volume every fleet file gets by default,
mounted at `/shared`) from a version by reference:

```yaml
storage:
  shared:
    seed: {dataset: corpus@v3}           # or @latest, or @<64-hex digest>; no @ref means @latest
```

or mounts a version read-only in a volume of its own, served from the node's cache with no
copy, beside writable volumes ("Volumes" below):

```yaml
storage:
  corpus:
    mount: /data/corpus                  # default /<name>
    seed: {dataset: corpus@v3}
    access: {read: all}                  # read-only; archive: false is implied
  results: {}                            # writable, empty, mounted at /results
  shared: {seed: {dataset: atlas-run-7-results}}
```

A local directory seeds the same way: the CLI pushes it as a version first ("Local
seeds" below). A git repository or a download is seeded the same way: push its tree as a
dataset ("Git and URL seeds" below).

A stopped fleet's files seed the next run, and any fleet's files (running or not) become
a version without passing through your machine; any version comes down to a directory
with `multiplet dataset pull` ("Fleet results" and "Pull" below):

```yaml
storage:
  shared: {seed: {fleet: atlas-run-7}}               # the stopped fleet's first writable volume
  previous:
    seed: {fleet: atlas-run-7, volume: results}      # its writable volume /results, read-only here
    access: {read: all}
```

The dataset format and shared reader are implemented in `crates/spec/`. Run archive
packing, reading and restore are in `crates/archive/`. On a single machine the catalog,
its blobs and the transfers are the node's public API (`crates/node/src/public/`), the node
dataset cache is in `crates/nodecore/`, and the commands are in `crates/cli/`. The node dataset cache is modeled in
`spec/tla/Dataset.tla`.

## Names, tags and digests

- A dataset name and a tag match `[a-z0-9][a-z0-9._-]{0,62}`. A tag is at most 63
  characters, so a tag is never mistaken for a digest.
- A **version** is identified by its **digest**: the sha256 of its manifest's canonical
  bytes (below). The same tree pushed twice is the same version.
- A **tag** points at a complete version and can move. `latest` moves to every version
  that completes; `push --tag v3` also moves `v3`.
- **Resolution.** A fleet's `name@ref` is resolved to a digest when the fleet is validated
  or created (control plane), and the digest is written into the fleet's stored spec
  (internal form: `volumes.<name>.seed: {dataset: "name@ref", digest: "<hex>"}`). A stop, a
  resume or a clone never resolves again; a node runs only a resolved seed.
- Datasets are per organization: a name, a tag or a digest of another organization's
  dataset resolves to nothing.

## The manifest

```json
{"format": "multiplet-dataset/v1",
 "files": [{"path": "docs/a.txt", "size": 12, "mode": 420, "sha256": "<hex>", "data": [[0, 0, 12]]},
           {"path": "empty",      "size": 0,  "mode": 420, "sha256": "<sha256 of nothing>", "data": []},
           {"path": "run.sh",     "size": 30, "mode": 493, "sha256": "<hex>", "data": [[0, 12, 30]]},
           {"path": "weights.bin","size": 9000000, "mode": 420, "sha256": "<hex>", "data": [[1, 0, 9000000]]}],
 "blobs": [{"sha256": "<pack hex>", "size": 42}, {"sha256": "<hex>", "size": 9000000}]}
```

- `files`: every regular file, sorted by `path` (byte order), each once. `path` is
  relative, `/`-separated, without empty, `.` or `..` parts, at most 4096 bytes (255 per
  part); no path is both a file and a directory. `mode` is 420 (0644) or 493 (0755).
  `sha256` is the file's own digest. Empty directories, symlinks and special files are not
  part of a plain dataset (a run version keeps them: "Run versions" below).
- `data`: where the file's bytes are, in order: extents `[blob, offset, length]`, `blob`
  an index into `blobs`. The extents' lengths add up to `size`; an empty file has none.
- `blobs`: every object the version needs, each used by some file. A blob is an asset of
  the organization: uploaded once, verified by its
  sha256, shared by every version that uses it. What an upload creates is at most 1 GiB
  (the asset limit; a push with a larger blob is refused); a manifest may point into any
  verified blob, so a reader takes a file's pieces from its extents, never from the limit.
- A push holds at most 100,000 files and a 15 MiB manifest.
- **Canonical bytes**: the manifest as JSON with sorted keys, no whitespace (`,` and `:`
  separators), UTF-8 without escaping non-ASCII. The control plane stores exactly these
  bytes as the organization's asset at the version's digest, so a node fetches the manifest
  like any blob.

### Version 2

`multiplet-dataset/v2` is a strict superset of v1: every v1 manifest is read as it is,
with the same canonical bytes and digest, so no pinned seed moves. There is one parser
(`spec::datasets`) and one reader (`Reader`, below). A v2 manifest is
`{format, kind?, blobs, files or parts}`:

- **A codec per extent.** An extent is `[blob, offset, length]` (raw bytes) or `[blob,
  offset, length, "zstd"]`: one independent zstd frame whose decompressed bytes are the
  next piece of the file. A file is the concatenation of its decoded extents; `size` and
  `sha256` are always of the decoded bytes.
- **Run versions** (`kind: "run"`) hold a stopped fleet's run folder: entries of every
  kind, every permission bit and modification times ("Run versions" below). A manifest
  without `kind` is a plain dataset: files only, modes 0644 or 0755.
- **Parts.** A large version keeps its entries in parts instead of inline `files`:
  `parts: [{from, to, sha256, size, files, bytes}]`. Part *i* holds the entries whose
  paths are in `[from, to)` (the first `from` is `""`, each `to` is the next `from`, the
  last `to` is `null`), at most 50,000 of them; `files` and `bytes` are their count and
  their sizes' sum. A part is a blob of the version (listed in `blobs`): one zstd frame of
  the canonical JSON list of its entries. The top manifest's canonical bytes pin every
  part by sha256, so the digest covers the whole tree. A reader fetches a part when it
  needs a path in its range, and checks it against its sha256 and the format. Writers
  inline a version of up to 2,000 entries; a run version's `.multiplet/` entries are
  always parts of their own, so a viewer finds the fleet map with one part read.
- A blob is used by some entry or is a part.

### Reading

The dataset reader (`spec::datasets::Reader`) reads any version, wherever its
blobs are (opening each blob by sha256 as a seekable file: a local
`<folder>/blobs/<sha256>`, or ranges of an object in a bucket). It finds an entry by path
(the part holding it, cached), lists a folder, decodes extents (zstd or raw), checks a
file read whole against its sha256, reads a range of a file from the extents it is in
(`read_range`: an extent before it is skipped unread when its length is known), and
fetches adjacent small files of one blob in one
range read (gaps under 256 KiB merged, at most 64 MiB a read). Everything that reads a
version is built on it: `multiplet dataset pull`, `multiplet download`, `multiplet
archive`, the viewer, an external control plane's registrations, seeds and files routes for a
fleet whose node released its files, and a node's pull and restore. One materializer (`archive::restore`) writes entries out as
files, with their modes, times, holes and links; it never writes `.multiplet/` into a run
folder, never writes through a symlink and never outside its destination.

A version kept in a folder is `manifest.json` (its canonical bytes: the folder's sha256 of
it is the digest) and `blobs/<sha256>`.

## Packs

A **pack** is a blob that is the bytes of several small files laid end to end, nothing
between them, so 30,000 small files are a few uploads. Its index is the files' extents.
The CLI packs deterministically, so an unchanged tree gives the same packs and digest:

- files under 4 MiB, in path order, go into the open pack; a file that would take the pack
  past 64 MiB starts a new one;
- a file of 4 MiB or more is a blob of its own; one over 1 GiB is cut into 1 GiB pieces
  (the last shorter), one blob each;
- identical contents are stored once (later files point at the first copy's extents).

A changed small file changes its pack (and, if its size changed, the boundaries of the
packs after it); a changed large file changes only its own blob. A node writing a run
version packs the same way, each file as zstd frames: a small file one frame in the open
pack, a larger file a frame every 64 MiB (decoded) in blobs of its own of at most 1 GiB,
so a large file reads by range and a write can resume.

## Push

1. `POST /v1/datasets {name}` (idempotent).
2. `POST /v1/datasets/{name}/versions {manifest}` → `{digest, state, files, bytes,
   blobs, missing: [{sha256, size}]}`: the blobs the organization has not uploaded yet.
3. Upload each missing blob through `POST /v1/uploads {sha256, size}` (presigned part
   URLs; asking again resumes with the missing parts) and complete it.
4. `POST /v1/datasets/{name}/versions/{digest}/complete {tag?}`: 409 with `missing` (and
   `verifying`) until every blob is verified; then the version is `complete`, immutable,
   and `latest` (and `tag`) point at it.

`multiplet dataset push DIR --name NAME [--tag TAG]` does all four, hashing files with a
cache keyed by (path, size, mtime) so a re-push reads nothing unchanged and uploads nothing.

## Pull

`multiplet dataset pull NAME[@REF] DIR` is push in reverse. `GET
/v1/datasets/{name}/versions/{ref}` (a tag or a digest; `fleets:read`) answers the
version (`digest, files, bytes, tags`) with presigned GETs for its manifest and every
blob (`manifest: {size, url}, blobs: [{sha256, size, url}], urls_expire_at`), as a node
is sent them. The CLI checks the manifest against the digest, keeps every file already
in `DIR` with the right size and sha256 (hashes remembered by path, size and mtime, as
push does), downloads only the blobs that hold the others, several at a time, each
resumed from its partial file and checked against its sha256, writes each file from its
extents, checks its sha256 and sets its mode. Work in progress is in `DIR/.multiplet-pull/`
until the pull completes; running it again resumes. A re-pull of an unchanged version
reads and downloads nothing but the manifest. Files in `DIR` that the version does not
have are left alone, and a pull never writes through a symlink.

## Fleet results

A fleet's files become a version of the organization on the control plane, with no byte
through the caller's machine, and a version seeds the next fleet, or comes down with
`pull`. A running fleet's files are planned exactly as `push` plans a directory (the
packer above): the control plane uploads only the blobs the organization lacks and
registers the version. A stopped fleet's files are in its run
version already ("Run versions" below), so registering them is a **manifest rewrite**:
no byte is read or uploaded.

- **Register.** `POST /v1/fleets/{id}/exports {request_id, source?, path?, dataset,
  tag?}` (`fleets:write`): `source` is a writable volume's name (default: the fleet's
  first writable volume in name order, `shared` under the defaults) or a saved run
  version's stop number; `path` a directory or file inside the volume; `dataset` the
  dataset's name, or `true` for `fleet-<id>.<volume>` (`fleet-<id>.run-<n>`). A saved run
  version is the version `fleet-<id>.run-<n>` already:
  registering it reads and stores nothing, and under a name of your own it only names the
  same version. The export answers at once and is read back until `ready` (with `digest`,
  `files`, `bytes`, `blobs`, `uploaded_blobs`, `uploaded_bytes`, `snapshot`, `use`) or
  `failed` (`error`). `latest` moves to the version, and `tag` too. CLI: `multiplet
  dataset from-fleet FLEET [--volume V | --run N] [--path P] [--name X] [--tag T]`.
- **A running fleet** is read from a **snapshot**: its node clones the tree file by file
  (XFS reflink: seconds, no copy) and packs the clone, so each file is as it was at one
  instant, and the files are taken one after another in one quick pass. A file being
  written at that instant may be caught part-written; an agent that wants a clean cut
  writes a new file and renames it. Where the node's filesystem cannot clone, the live
  tree is packed and the export says `snapshot: false`.
- **A stopped fleet** is read from the run version of its last stop: the entries under
  `volumes/<name>/` (or `path` in it) with that prefix taken off, as a plain
  version whose extents are the run version's own. Nothing is read or uploaded but the
  new manifest (and its parts, for a large tree). A stop not yet copied to object storage
  is read from its node, as a running fleet is.
- **What a version holds:** regular files, with the executable bit. Symlinks, special
  files, sparse files and empty directories are left out and counted in `skipped`. A
  push holds at most 100,000 files; a manifest rewrite of a stopped fleet's files has no
  file-count limit (its entries go in parts). A read-only volume is not registered: it
  is a version already (its digest is in the fleet's `volumes.json`).
- **Fleet seeds.** `seed: {fleet: ID or display name, volume?}` (any volume a dataset
  seed may seed) is a stopped fleet's final files in its writable volume `volume`
  (default: its first writable volume in name order). Validate and create register them
  once as a version of `fleet-<id>.<volume>` and the seed becomes that version,
  `{dataset: "fleet-<id>.<volume>@<digest>", digest}`, pinned like every dataset seed: a
  resume never registers again. Every later fleet seeded from the same stopped
  fleet reuses that registration. A fleet that is not stopped is refused (register its
  files with `from-fleet` and seed from that dataset instead); so is one that never
  started. A request waits about 20 s for the registration, then answers `still fetching`
  while it goes on; `validate` and `run` ask again. Back-to-back runs chain this way:
  `atlas-run-8` seeds from `{fleet: atlas-run-7}`.
- **Download.** `multiplet download FLEET [PATH] [--volume V] [-o DIR]` writes the files
  into `DIR`; run again, it fetches only what changed.
  - **A stopped fleet** is downloaded from the run version of its last
    stop, where its files are stored already: no version is registered and nothing is
    stored a second time. The endpoint answers a plan (`GET /v1/fleets/{id}/download`);
    the CLI reads the version through the one reader,
    small files in merged range reads, each file checked against its sha256. A file with
    large holes comes back with its holes; symlinks and special files are counted in
    `skipped`; there is no file-count limit. Right after a stop the command waits while
    the version is written and copied.
  - **A running fleet** has no version of its files as they are: the command registers
    a snapshot of them (as `fleet-<id>...`, above) and pulls that version. Interrupted, it
    resumes with the same registration; run again later, it registers a new snapshot. The
    same holds for a stopped fleet whose stop was never copied to object storage.
  - `--tar` keeps the single-bundle download (one tar file straight from the export),
    and is what an endpoint that cannot register falls back to.
- **Pins.** A registered version pins nothing on the fleet: once complete, its blobs are
  the organization's, whatever happens to the fleet or its run versions, until the version
  is deleted or, under an automatic name, expires ("Storage" below); a blob several
  versions name stays until none does. Registering does not stop the fleet, change it, or
  hold its cold-storage release; the version cache's pin and eviction rules
  (`Dataset.tla`) are unchanged.

## On the node

The node keeps one cache, `<state>/datasets/<digest>/`, read-only once verified, shared by
every fleet. When a fleet that seeds from a version is placed, the control plane sends the
node presigned GETs for the manifest and every blob; the node fetches what it lacks in the
background (a blob that is a file of a version it already caches is copied from there),
checks every blob's and every file's sha256, materializes the tree once, and the fleet's
build step waits for it. Each writable volume it seeds is then a reflink copy of the
tree (`cp --reflink=always`; a full copy where the filesystem cannot share blocks), the
fleet's own and writable (with `scope: vm`, one copy per VM). The copy counts in full against the fleet's disk quota, so a version larger
than the quota is refused at validate and create (with the node's own quota formula,
`spec::limits`) and again on the node before it copies. A failed pull
is retried with fresh URLs, which the control plane sends when the fleet's summary says it
waits for the version (`datasets_wanted`). Versions that the spec of a fleet that is not stopped names are
never evicted, nor is one asked for within the last hour (placement asks, then creates the
fleet); others go least recently used first when the cache is over its quota
(`datasetCacheBytes` in platform.json, default 20% of the state filesystem).

## Volumes

`spec.storage` names the fleet's volumes (internal `spec.volumes`, at most 17). A fleet
file whose `storage` names none gets `shared: {}`: a writable volume named `shared`,
mounted at `/shared`. `shared` is otherwise an ordinary name: leave it out, rename it,
make it read-only or mount it elsewhere. Each volume is mounted in every VM of the fleet
at its `mount` (default `/<name>`), over the fleet's own NFS server (node/api/SPEC.md
"Volumes"), and lives in the run folder at `volumes/<name>/`.

- **Read-only** (`access: {read: all}`, no write audience): its seed must be a dataset
  version, and the volume is that version in the node's cache, exported read-only
  (Ganesha `Access_Type = RO`, root squashed) and mounted read-only. Nothing is copied, so
  it costs the fleet's disk quota nothing, and 512 VMs read one copy on the node. Its
  `archive` is `false` (the default; `true` is refused): the run version records the
  dataset's name and digest (`volumes.json` in the run folder), not its bytes, and
  restoring the run needs that version.
- **Writable** (the default, or `access: {write: all}`): the fleet's own directory,
  empty or seeded from a dataset version as a reflink copy, counted by the disk quota and
  archived (`archive: false` is refused).
- **Private** (`scope: vm`, a writable volume only): each VM has its own directory
  (`volumes/<name>/vms/<vm>` in the run folder), seeded with its own copy of the seed;
  no VM sees another's. The seed must not have a top-level `vms` entry. A fleet with a
  private volume is a fleet of independent VMs: each VM's `/fleet` registry lists only
  itself.
- **Mounts** are absolute paths of plain segments that do not overlap each other, nor
  a guest system directory (`/bin`, `/boot`, `/dev`,
  `/etc`, `/fleet`, `/home`, `/lib*`, `/media`, `/opt`, `/proc`, `/root`, `/run`, `/sbin`,
  `/snap`, `/srv`, `/sys`, `/tmp`, `/usr`, `/var`) or under one. `/data/<name>` is a good
  place.
- Any volume may be seeded from a local directory ("Local seeds"). `scope: group`, and
  audiences naming groups, come later.
- The run's Files page lists each volume with its mount and source; the guest's
  `/fleet/volumes.json` lists them for agents. A read-only dataset
  volume can be inspected through the datasets API, which lists
  datasets, each version's files and the fleets seeded from it (`GET
  /v1/datasets/{name}/fleets`).

## Local seeds

`seed: DIR` (a directory relative to the fleet file, inside its directory) seeds any
volume. The CLI pushes the directory as a version of the dataset `local-<digest>` (the
version's own digest, cut to fit a dataset name) before it validates or submits the
fleet, and puts `{dataset: "local-...@<digest>"}` in its place: from there it is a
dataset seed like any other. Packing is deterministic, so running the same directory
again uploads nothing and gives the same version. `multiplet validate` computes the
digest without pushing. There is no other way to seed from your machine: a tar of a
directory is not a seed.

## Git and URL seeds

A seed is a dataset version or a fleet's files; the control plane and the node fetch
nothing from git or the web for a seed. A fleet file that names `seed: {git: ...}` or
`seed: {url: ...}` is refused at validation: "git and url seeds are not supported: push
the directory as a dataset (multiplet dataset push DIR --name NAME) and seed from {dataset:
NAME@ref}". Clone or download the tree yourself and push it; the push is
content-addressed, so pushing the same tree again uploads nothing. A fleet stored with
an existing resolved `{dataset, digest, source}` seed continues to run as a dataset seed.

## Storage and deletion

- **Shared blobs.** Blobs are content-addressed by sha256 and shared across versions and
  datasets. Pushing the same tree again uploads nothing new, and a blob referenced by
  another version stays intact when one version is deleted.
- **Delete.** `multiplet dataset rm NAME@TAG --tag-only` removes a tag (not `latest`,
  which follows the newest version); `multiplet dataset rm NAME@REF` deletes the version
  a tag or digest names, with its tags; `multiplet dataset rm NAME` deletes the dataset,
  every version of it, and its name. Each needs `--yes`. If a queued, running or stopped
  fleet uses a version as a seed or a read-only mount, deletion is refused and names
  the dependent fleets.
  If the deleted version was `latest`, `latest` moves to the newest version left. A
  deleted version no longer lists, resolves or pulls; pushing the same tree again brings
  it back.
- **Run versions.** A stopped fleet's run version (`fleet-<id>.run-<n>`) is stored as a
  dataset version; blobs shared across stops of the same fleet are stored once. A run
  version can be deleted with `multiplet dataset rm` once the fleet is stopped, after
  which resuming that fleet is refused `not_resumable` (`run_deleted`). On a standalone
  node, unreferenced blobs are reclaimed once no version references them.

## Run versions

A **run version** is everything a fleet produced, written when the fleet stops: its run
folder as a v2 version of kind `run`, named `fleet-<id>.run-<n>` for the fleet's stop *n*.
The node writes it in a folder (`manifest.json` and `blobs/`), seals it, and copies it to
object storage, where it is a version of the organization like any other.
It is read with `multiplet archive ls | tree | du | grep | cat | calls
| pull | diff`, in the viewer, and restored on the node; inspection never needs a VM, a
disk mount or the whole version.

### The tree

Paths mirror the node's run folder:

| Path | Contents |
|---|---|
| `volumes/<name>/` | Each writable volume of the fleet (`volumes/<name>/vms/<vm>/` per VM for a private one); results under `volumes/<name>/results/<agent>/` |
| `outbox/` | The fleet outbox: `log.jsonl`, one entry per line (what agents published with `publish`, and the operator's requests). The viewer's `outbox` and `outbox/request` read it. Agents' metrics are its `metric` entries (Metrics below) |
| `agents/<agent>/` | Harness records: `agent.json` (pins: app, model, tokenizer), `journal.jsonl` (ordered inputs; model replies as token ids), `snapshot.json`, `trace.jsonl` where present; `agents/blobs/` |
| `requests/<agent>/` | Every model request and response, verbatim |
| `history/`, `telemetry/`, `executions/`, `reports/`, `inputs/` | Control records, resource samples, command executions |
| `network/connections.log`, `network/connections.log.<n>`, `network/egress/` | The fleet's connections (the node's own addresses read `node`; `.1` and up are older segments, oldest highest) and, for proxied VMs, the egress proxy's connection and request records (segments `requests.jsonl.<n>` likewise) and bodies |
| `runtime/models.json`, `runtime/address-guard.json` | Which model profile each agent ran on (name, backend, prices); the mark of a run whose views are checked for internal addresses |
| `vms/<vm>/console.log` | The VM's console |

Everything the archive adds is in the reserved folder `.multiplet/` at the version's
root, which no run folder has at its top, as ordinary entries:

| Path | Contents |
|---|---|
| `.multiplet/run.json` | `run`, `agents`, `vms` (each VM's base image, changed files and raw disk), `tokenizers`, `models`, `totals`, `unreadable`, `packing` |
| `.multiplet/index.sqlite` | search, decoded calls and metrics (The index, below) |
| `.multiplet/ARCHIVE.md` | the run summary: what ran, outcome, per-agent table, how to search (start here) |
| `.multiplet/derived/calls/<agent>.jsonl` | one decoded record per model call |
| `.multiplet/derived/map/` | the fleet map: what a viewer draws (below) |
| `.multiplet/tokenizers/<name>.json` | every tokenizer the fleet's agents used, by hash (hybrid fleets ship several) |
| `.multiplet/vms/<vm>/files/` | the files that VM changed relative to its base image (`run.json` pins the image) |
| `.multiplet/disks/<vm>.sparse.zst` | best-effort raw disk changes for recovery, stored as they are: the entry's bytes (codec none) are one zstd stream of the disk's sparse encoding |
| `.multiplet/restore.json` | `rewritten`: each record written with host paths as tokens, and its tokens (Host paths); `replies`: each record whose model replies were reduced, and its size on the node (Model replies) |
| `.multiplet/owners.json` | the owner of each top-level folder of the run folder, the entries owned otherwise, and its empty folders |

Left out of run versions: the fleet's SSH keys (`keys/`), the base
image (`images/`, pinned by tag), and everything else under `runtime/` and `network/`,
which hold the node's working state for the fleet (the harness configuration with the
model servers' addresses and key locations, process, placement and storage records; the
egress proxy's CA, the proxy's and the collector's own logs, the file server's
configuration), and of each VM's folder everything but `console.log` (`VM_RECORDS`: the
node's records of running the VM: its jail, VMM configuration, disk preparation, process,
cgroup and network device): the node keeps it and never reads it back from a version. Raw
disk files are in `.multiplet/disks/`. A viewer never serves a left-out path, even from a
version that carries it.

### Entries

A run version's entries are of these kinds:

```json
{"path": "volumes/shared/a.txt", "size": 12, "mode": 384, "mtime": 1763300000123456789, "sha256": "<hex>", "data": [[0, 0, 21, "zstd"]]}
{"path": "volumes/shared/big.img", "kind": "sparse", "size": 1099511627776, "stored": 4194400, "mode": 420, "mtime": ..., "sha256": "<hex of the encoding>", "data": [...]}
{"path": "volumes/shared/latest", "kind": "symlink", "target": "results/7", "mtime": ...}
{"path": ".multiplet/vms/a/files/etc/hosts", "kind": "deleted", "mode": 0, "mtime": ...}
```

- `kind` is absent for a regular file; else `sparse` (a regular file with at least 64 MiB
  of holes), `symlink` (`target`), `deleted` (an overlay whiteout: the VM deleted a
  base-image file), `opaque` (an overlay opaque directory: the VM replaced a base-image
  directory; its path is also a directory) or `special` (FIFO, socket, device; no data).
- `mode` is the whole permission bits (a run keeps 0600, 0700, setuid and so on);
  `mtime` is the modification time in nanoseconds since the epoch.
- A `sparse` entry's `size` is the file's own size; its decoded bytes are the file's
  sparse encoding, not its bytes, so its holes cost nothing to write or store; `stored` is
  the encoding's length and `sha256` its digest. A reader writes it back (`pull`, a
  restore) with its holes; `cat` refuses it.
- **The sparse encoding** (`multiplet-sparse/v1`): a JSON line `{"format":
  "multiplet-sparse/v1", "size": <bytes>, "extents": [[offset, length], ...]}`, then the
  bytes of each data extent in order; everything else is a hole (zeros). It is the decoded
  content of a `sparse` entry and, compressed as one zstd stream, of a raw disk.
- Names that are not valid UTF-8 (Linux file names are bytes) are recorded with each
  invalid byte written as `\xHH`. Paths of any length are written (agents nest folders past
  `PATH_MAX`).
- An entry that cannot be read (a VM disk left damaged by a cold stop answers `EBADMSG`) is
  left out, not fatal: `run.json`'s `unreadable` lists `{path, error}` for each, and
  `totals.unreadable` counts them. A directory that cannot be listed is one entry there (its
  path); a disk that cannot be read at all is `.multiplet/vms/<vm>/files` (its raw disk is
  still kept).
- Identical contents, across VMs or anywhere else, are stored once.

### Host paths

No absolute path of the node leaves it. The node's own records name places on the
node: the run folder (and its VMs' jails and disks below it) and the node's own files
(its control root, the harness's views, releases, all below the node's root, the
folder holding its control root). In the records the version keeps of these
(`runfolder.REWRITTEN`: `current.json`, `history/`, `runtime/models.json`,
`agents/<agent>/agent.json`, `vms/<vm>/console.log`) such a path reads as a token: the
run folder as `<run>`, the node's root as `<node>` (`/data/node/control/projects/f1/vms/a/jail`
reads `<run>/vms/a/jail`, `/data/node/host/views/hub.tsx` reads `<node>/host/views/hub.tsx`).
A record that already holds a token's text gets the first of `<run-2>`, `<run-3>`, ...
(`<node-2>`, ...) that it does not hold, so every token in a rewritten file is one the
writer wrote. `run.json`'s `unreadable` errors read the same way, and its `run` names no
folder. Everything else is written byte for byte (but the model replies, below): what the
agents wrote (`volumes/`, their journals, the VMs' files and disks) is never rewritten.
`.multiplet/restore.json` lists each rewritten file with its tokens and how many of each
(`{"<run>": 3}`); a restore on the node writes the tokens back as its run folder and root,
so the node gets its records byte for byte (Restore, below).

### Model replies

A hosted model is often reached through a router, whose reply carries more than the
protocol: its own block (the upstream endpoint it chose, that provider's name and
regions) at the top of the body and in `usage`. Of every reply the harness kept
(`requests/<agent>/<id>.response.json` and a streamed call's `<id>.event-<n>.json`:
the body; `agents/<agent>/trace.jsonl`: each `generate` record's `model_meta`) the version
keeps only the protocol's fields (body and usage of an
OpenAI-compatible chat completion, an Anthropic Messages response or an OpenAI Responses
response; the `*_details` of usage keep their counts), and of an error body its error's
`message`, `type` and `code`. The reply's `model` is the fleet's name for the model (the
agent's profile, `runtime/models.json` `agents`), never the name the provider answered
with; so is every call's `model` in the decoded calls and the `calls` table. A native
model server's reply is kept as it is. Request captures are kept as they are (what the
harness sent). The node keeps its files as they were; `.multiplet/restore.json`'s
`replies` lists each record written with its replies reduced with its size on the node,
so the release check knows it (Restore, below); a record with nothing to reduce is not
listed. A restore writes the version's copy back.

### The index (`.multiplet/index.sqlite`)

```
files(path PRIMARY KEY, parent, name, kind, size, mode, mtime, object, target)
objects(id PRIMARY KEY, sha256 UNIQUE, size, text)
text, text_1 ... text_7
          FTS5 trigram, contentless, rowid = objects.id (text objects only)
calls(id PRIMARY KEY, agent, seq, at, seconds, model, status, finish,
      input_tokens, cached_tokens, output_tokens, cost_microdollars, tool_calls,
      path, line, profile)
calls_text, calls_text_1 ... calls_text_7
          FTS5 trigram, contentless, rowid = calls.id (prompt delta + reply)
metrics(id PRIMARY KEY, metric, agent, t, value, labels, note, path, line)
metric_defs(metric PRIMARY KEY, better, unit, description, reference, reference_label)
meta(key PRIMARY KEY, value)
```

The index is read only for search, decoded calls and metrics: where bytes are is the
manifest's, so listing, reading files and the fleet map never wait for it. A file's
`object` keys `objects.id`, whose `sha256` is the file's; a reader goes from `files.path`
to the manifest entry. A converted archive's index also has the old location columns and
tables (`dirs`, `rewritten`, `replies`), unread.

Each search table is split into `meta.search_shards` shards (8) by rowid: row `r` is in
shard `r % 8`, and shard `k` is the table `text_k` (`calls_text_k`), shard 0 the plain
`text` (`calls_text`). A search queries every shard. An index without `search_shards`
has one table each, `text` and `calls_text`, and reads the same way.

Text search: text files (UTF-8, no NUL, at most 8 MiB) are indexed by trigram, except
the raw captures under `requests/`, which repeat the whole conversation on every call;
model calls are searched through `calls_text`. `grep` takes the literal runs a regular
expression requires, finds candidate files through the index, then runs the real
expression on just those. Patterns with no literal of three or more characters scan
every text file.

### Decoded model calls

`.multiplet/derived/calls/<agent>.jsonl` holds one JSON object per model call, in order:

```
{"seq", "agent", "request_id", "at", "seconds", "model", "profile", "status", "finish",
 "prompt": {"from": K, "total": N, "messages": [...]},   messages[K:] of this call
 "reply": {"text", "reasoning", "tool_calls": [{"name", "arguments"}]},
 "tokens": {"input", "cached", "output"}, "cost_microdollars", "error",
 "source": {"request", "response"} | {"journal", "line"},
 "tools": [{"name", "at", "seconds", "status"}],          only where the trace has them
 "queue_s", "admission_s"}                                only where known
```

`queue_s` is how long the call was queued for the model, not worked on: its wait for
the node's admission (`admission_s`, the trace's `generate` record's `harness_queue_ms`)
and then the model server's own queue (SGLang `/generate` replies'
`meta_info.queue_time`; hosted APIs report none, so theirs is admission only).
Admission comes before the call was sent, so before its capture's `at`; the server's
queue is the start of its `seconds`. The call was queued from `at - admission_s` for
`queue_s`, then the model decoded (prefill and generation) until `at + seconds`.
Without either source a record has no `queue_s` (unknown, not zero); without the trace
no `admission_s`.

`tools` are the tools the reply asked for, from the agent's harness trace
(`agents/<agent>/trace.jsonl`): a `tool` record names the `turn` whose reply asked for
it, that turn's `render` the `task` of its model call, and that task's `generate` the
call's `request_id` and start. `at` is the tool's start in absolute seconds (the call's
`at` plus the tool's offset from its call's start, both in the journal's clock),
`seconds` its duration to its first answer and `status` `ok` or `error`, in start order.
A reply whose tool calls are not decoded (native SGLang `/generate` captures) gets
`reply.tool_calls` as the traced names with `arguments: null`; the reply's text is never
parsed for them. Calls of older traces (no `at_ms`, no `turn`) have no `tools`: no tool
information, not zero tools.

`prompt.messages` is the delta since that agent's previous call: if the previous call's
messages are a prefix, only the new ones; otherwise (compaction, a rewritten context)
`from` is the length of the common prefix. Calls come from the request captures when
they exist. Agents without captures (token-id backends) get calls from their journals:
each `reply` is decoded with the agent's pinned tokenizer.

`profile` (a stored field name) is the name of the model the call ran on, as the fleet
names it, and `model` the provider's model id (from the reply, else the named model's
display name). The node records which named model each agent uses in
`runtime/models.json` (a hybrid fleet runs several); an agent keeps one for the whole
run. Runs written without that file have `profile: null`. `run.json`'s `models` (and the
fleet map summary's) sum usage per named model, or per provider model where no name is
known: `{profile, model, backend, agents, calls, input_tokens, cached_tokens,
output_tokens, cost_microdollars}`. The cost is what the provider reported; the version
applies no prices.

Derived records are a convenience: the raw journals, traces and captures stay in the
version and are the record.

### Metrics (`multiplet-metrics/v2`)

Agents report measurements of their own work to the fleet outbox (`outbox/log.jsonl`)
as entries of kind `metric`, with the record as `data`, e.g. `publish(kind="metric",
data={"metric": "error_cm", "value": 9.8, "note": "bigger batch"})`. `metric` and
`value` are required; `t` (epoch seconds or milliseconds, or ISO 8601), `labels` (short
strings), `note`, `unit` and `better` (`higher`, `lower`) are optional. The agent is the
entry's author; a missing `t` is the entry's `at`. Data without `metric` holds one record
per numeric field. Data with `metric` and no `value` declares the metric: `better`,
`unit`, `description` and a `reference` value (with `reference_label`). Entries with no
number are counted (`meta.metrics_rejected`). The writer stores every record in `metrics`
(absolute `t`; `path` is `outbox/log.jsonl` and `line` the entry's `seq`) and the
declarations in `metric_defs`. Undeclared directions are guessed from the name by
readers, never stored. An index without records is read from the outbox log.

Runs from before the fleet outbox reported metrics as JSON lines under
`volumes/shared/outbox/`. Readers do not treat those as metrics: they are ordinary files of the
run. A version of such a run keeps its `metrics` table, which is read as it is.

### Fleet map (`.multiplet/derived/map/`, `multiplet-fleet-map/v1`)

What `multiplet view` draws, computed once from the decoded calls and the file tree, so
that viewing a long run never reads all of it: like map tiles, a viewer reads a small
summary, then only the texture rows, tiles and transcripts on screen. Times are seconds
since the run's first call (`run.t0`); agents are numbered by their order in
`summary.json` (`run.json` order, services left out).

```
.multiplet/derived/map/
  summary.json            the run at a glance; its size grows with agents, not time
  texture/<bins>.bin      whole-fleet activity at 256, 1024 and 4096 bins across the run
  tiles/<block>/<chunk>.json    calls, actions and direct messages: 16 agents x 900 s
  labels/<block>/<chunk>.json   the text of each tile's actions, separately
  agents/<agent>.json     one agent: its whole row, last notes and todo, peers, results
                          (the children of its volumes/<name>/results/<agent>/ in every
                          volume, each with its `path`), and per call {t, d, s, k, i, o, q}
  messages/<chunk>.json   every message in that 900 s, [t, from, to, text, seq]
  matrix.json             who wrote to whom: {agents, channels, cells: [[from, column, n]]}
  lines.bin               every direct message as a line (time, sender, receiver), for the map at any zoom
```

A message is a `send_message`/`send_channel_message` tool call, or, for a sender
whose calls carry no decoded tool calls (journal and native SGLang backends, whose
tool names come from the trace without arguments), a
`message`/`channel_msg` event in a recipient's journal (one per channel post;
`seq` is null).

`summary.json`: `format`; `run` (`run.json`'s, plus `t0` and `duration`);
`totals`; `T` (calls, tokens, cost, commands, events, messages, direct,
agentHours, writes, summaries); `latency` (`p50`, `p95` seconds); `agents` (per
agent: model name (`profile`), calls, tokens, cost, model seconds, action kinds, commands, messages sent
and received, compactions, summaries, results, VM files, and `notes` as
`[t, first 280 characters, full length]`); `commands`, `tools`, `hot_files`,
`volumes` (the writable volumes as a tree: `files`, `bytes`, and `children`, one per volume), `channels`, `models` (as in `run.json`); `messages` (count, direct, first, last); `talk_order` (a
row order seating correspondents together); `telemetry` (1000 bins of `busy`,
agents waiting on the model; `out`, tokens written; `msgs`, `writes`, `events`);
and `map`: `levels`, `cell` (bytes per texture cell), `block`, `chunk`, `blocks`, `chunks`, `max_call` (the
longest call, to find calls that started in an earlier tile), `kinds` (the
action kinds below, by index), `bits`, and `message_offsets` (chunk `c` holds
messages `offsets[c]` to `offsets[c + 1]`, numbered in time order).

Kinds: `shell plan talk post think read wait branch error other write result metric cancelled`.
A call's kind is its first tool's (by start), else `think` (a reply without tool
calls), `error` or `cancelled`. A tool's action is placed at its start where the
call has `tools`, else at the call's end; a tool known only by name is labelled with it.
`talk` is a direct message, `post` a channel message, `write` and `result` a file
last written to a writable volume (by the agent whose shell command named it in the
two minutes before, or under `volumes/<name>/results/<agent>/`), `metric` a record the agent
reported (labelled `name = value unit · note`). The summary's `metrics` is
`{records, names}`.

A texture level is `agents x bins` cells of `map.cell` bytes, agent-major (a range of
agents is one byte range): the fraction of the bin the agent spent in model calls
(queued and decoding) in 15ths `<< 4 | min(15, actions)`, then a bitmask of the kinds of
action (shell 1, plan 2, talk 4, post 8, write 16, result 32, error 64, any
other 128), then (`map.cell` 3) the fraction it was queued for the
model `<< 4 |` the fraction a tool was running, in 15ths. Model time less queued is
decoding; the rest of the bin is overhead. Spans are summed and capped at the whole bin
(tools can run side by side). A map without `map.cell` has two-byte cells: its model
time is one state, queued and decoding together.

A tile is `{b, c, agents: [{calls: {t, d, s, k, i, o, q}, events: {t, k, s, d}}],
messages: [[id, t, from, to]]}`: per agent of the block, the calls that started
and the actions that happened in the chunk (the first and last chunks also take
anything before or after), columnar; and the direct messages a block member sent
or received. `s` is the call's seq (-1 for a volume write); `i`, `o` are tokens; `q`
the seconds it was queued for the model (`queue_s`), -1 unknown. A
call's `t` is when it was asked for: its capture's `at` less its `admission_s`, and `d`
runs to its answer, so it is queued from `t` for `q` and then decoding. An event's
`d` is a tool's seconds from its start to its first answer, from the trace (the
call's `tools`), else -1 (not a tool, or no trace); older maps have no `d`.
Its labels file is a list per agent, aligned with `events`.

`lines.bin` (a map without it gives the same from its message chunks) holds the direct
messages the tiles carry, all of them, so a viewer draws them zoomed out without every
tile: a 16-byte header (`MPL1`, u32 count, u32 next, u16 width of an agent number, 2
below 65,536 agents else 4, u16 0), then `count` int32 times, `count` sender and `count`
receiver agent numbers, little-endian, in time order. A time is in hundredths of a
second, as the difference from the one before (the first from 0).
`/api/map/lines?since=k` answers the same from entry `k` on, with `next` the cursor to
ask next; a live run numbers its lines in the order they arrived, so `since` is what a
page already has.

Why files in the tree, not rows in the index: map files are entries like any other
(labels compress about 5x), one tile is one range read, and a copy in object storage
serves tiles without a database. Agents x time tiles keep both a zoomed-out pan (many
agents, a few chunks) and a deep zoom (a few agents, one chunk) to a handful of reads.
Map files are not text indexed; the calls' own text is searched through `calls_text`.
A version without a fleet map is still complete: a viewer builds the same files in
memory from the decoded calls and the tree.

A running fleet has no version yet: `multiplet view --live RUN_FOLDER` (on the node)
derives the same map from the run folder as it grows (read-only). Its
agents' traces are tailed too: a tool answers after its call is on the map, and is
placed on it then, at its start. It serves the same summary, textures and tiles, plus
`/api/live?since=VERSION&wait=S`: the agents' states, calls still waiting on the model,
and which tiles and texture columns changed since that version. A live summary adds
`run.live`, `live` (`version`, `states`), `telemetry_span` and `map.horizon`: live
textures and telemetry bins span a horizon past now that doubles as the run grows,
rather than the run itself.

The local server (`multiplet view`) answers only requests whose `Host` is an IP
address, `localhost` or its `--host` (any port): a page elsewhere that points a
DNS name of its own at the viewer (DNS rebinding) is refused. Every answer carries
`Content-Security-Policy: default-src 'self'` (a served file keeps its stricter
sandbox), `X-Content-Type-Options: nosniff` and `X-Frame-Options: DENY`. A
whole-file download (`/api/file?full=1`) is copied a chunk at a time into a spool
that moves to disk past 2 MiB, checked by the internal-address guard chunk by
chunk, and sent from there; it is never compressed again.

### Writing a stop

The node writes the run version directly from a snapshot of the stopped run folder
(`archive::pack`; node/api/SPEC.md "Archive copies"):

- **Snapshot.** The run folder is cloned file by file (XFS reflink) and the clone is read.
- **Reuse.** The node keeps the previous stop's version folder. A file whose `(path, size,
  mtime, kind, mode)` equals the previous entry (and that is not a record written with
  host paths as tokens) keeps the previous entry's extents: nothing of it is read,
  framed or uploaded, and its blobs are hard-linked into the new folder, so every
  version folder is whole on its own. A VM whose raw disk has the size and modification
  time it had keeps its changed files and disk as they were. Only new or changed files
  are framed. The index and the derived files are computed again at every stop (a
  reused text file's text is decoded from its earlier blob for the search index).
- **Compaction.** Reused extents keep old packs alive. A previous blob of which what is
  reused would reference less than half is not reused: its files are framed again into
  new packs, so stored bytes stay within about twice the live bytes. The organization's
  storage GC deletes a blob only when no version names it.
- **Durability.** Every blob written and every folder is fsynced, then the manifest is
  written and fsynced last, the folder `<n>.partial` is renamed to `<n>` and the folder
  holding it fsynced. Sealing (`archive::seal`) verifies a version
  folder: the blobs it wrote are re-read against their names, every blob the manifest
  names must be there with its size, and nothing else may be there. It returns `{format:
  multiplet-archive-seal/2, digest, files: [{path, size, sha256}], bytes}` with
  `manifest.json` last: the order an object-store copy uploads in. A blob the
  organization already has (a reused one) is not uploaded again.

### Restore

Restore (`archive::restore`) writes a version
back into a run folder: every file (a sparse one with its holes) and symlink under the
given top-level folders, with its mode and modification time (each file checked against
its sha256), and every VM disk from `.multiplet/disks/<vm>.sparse.zst`, bit for bit,
holes kept. `version` is a version folder or a `Reader` (blobs read from object storage
as they arrive). A rewritten record (Host paths) is written with `<run>` as `run` and
`<node>` as `node_root` (without one, `<node>` stays): on the node that wrote it, the
original bytes. A record with reduced model replies is written as the version holds it.
`.multiplet/` is never written into the run folder; nothing is written outside the run
folder or through a symlink. `covered(version, run, prefixes, node_root=)` says whether
the version still holds the run folder as it is (same files, sizes, times and link
targets; a rewritten record's size as a restore with the same `run` and `node_root`
writes it; a record with reduced replies, its size on the node or the version's, as a
restore writes it): what a node checks before it releases a stopped fleet's run data,
and what a stop's reuse rule follows. A folder it cannot list is a problem, never passed
unchecked. Both read and write paths of any length.

## Not yet (later phases)

Per-group volumes (`scope: group`), symlinks inside a
dataset, and sharing a dataset with another organization.

### Fleet deletion

Deleting the owning fleet deletes its saved run versions for every stop and the versions registered from its exports. The control plane removes their tags through the version deletion path. It checks dependent fleets by resolved name and digest, including read-only volume mounts and stopped dependents. An unreferenced object's deletion is retried until acknowledged. Shared blobs remain available through their other versions. The [fleet deletion receipt](../docs/delete-fleet.md) reports version bytes and unique object bytes separately.
