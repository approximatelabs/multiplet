# Multiplet node API, v1

Resource semantics: `/info.resource_contract` describes `unconfigured` or `managed`
mode and explicitly reports qualification. Fleet GET optionally adds
the last observed `resource_contract`, scoped to that fleet: effective/requested
CPU minima, ceilings, backed RAM grants, observed usage, pending enforcement and
retiring allocations. `observed_at` and `stale` distinguish a recent observation
from an inactive fleet or a sample older than 60 seconds. No private cgroup paths
or other fleet records are included. See [host resource contract](../docs/resource-contract.md).

This is the contract between a control plane and one node daemon, and (below, "Public API") the API a single machine serves its own users. Only a control plane uses the node API (`/node/v1`), over the connection the node opens to it (see "Transport and auth"): the node has no listener for it.

## Public API (`/cp/v1`), served by the node

A single machine is its own control plane: the node answers the public API on its loopback
admin listener (`multiplet node serve`, port `service.port`, 8118 by default), the endpoint
the CLI logs in to (`multiplet login http://127.0.0.1:8118`, the installer does it). Callers
present the node's admin token (`<state>/admin.token`) as `Authorization: Bearer`; the caller
acts as the node's operator with every scope, and writes pass the node's lifecycle authority
as a `local` caller (a node joined to a control plane answers them `403 not_authority`).
Errors and lists have the node API's shapes. Unknown query parameters are `400`. Code:
`crates/node/src/public/`.

The node keeps what it does not otherwise know in `<state>/public/`: each fleet's display
name and create request id, registered models, secret values (AES-GCM under
`<state>/public/secrets.key`, bound to the name), the dataset catalog, uploads, exports and
the dataset versions each fleet was seeded from; blobs (and each version's canonical
manifest) are files under `public/blobs/<sha256>`. Lifecycle, usage and files stay the node
API's own: those routes are its answers.

| Method & path | Notes |
|---|---|
| `GET /cp/v1/fleets?name=&state=&q=&order=&cursor=&limit=` | the fleets created here: the node's summary plus `display_name`, `created_at`, `stopped_at`. `name` an exact display name, `state` `running`/`stopped`, `q` a substring of the name or a prefix of the id, `order=desc` newest first, `limit` ≤ 100, the cursor the last id |
| `POST /cp/v1/fleets` | `{request_id, display_name, spec, assets?, lifetime_s?}` (`display_name` defaults to `spec.metadata.name`, 1–100 printable characters, unique) → `202 {fleet_id, display_name, phase, operation_id, lifetime_s}`. The same `request_id` answers the same fleet. `spec` is a `fleet/v1` file: registered model names become their endpoints, it is lowered, every dataset and fleet seed is resolved to a complete version (pulled into the node's dataset cache), inline assets are put in the asset store and uploaded ones the spec names pulled, each secret its endpoints name is sealed to the node and put for the fleet, then the node's `POST /fleets` creates it. Granted lifetime: `lifetime_s`, else the file's, else 3600 (manual lifetime when the file says so) |
| `GET /cp/v1/fleets/{id}` | the node's fleet status plus `display_name`; a deleted fleet is `404 deleted` |
| `POST /cp/v1/fleets/{id}/operations` | `{request_id, op, args?, expect_display_name?}`: the node's operations (`stop`, `resume`, `extend`, `message`, `retry`, `restart_harness`; a message's `reply_id` is the caller's `request_id`) and `prioritize {priority}` (the node's queue order). A wrong `expect_display_name` is `409 conflict` with `details.display_name`. A resume puts the fleet's secrets on the node again first |
| `GET /cp/v1/fleets/{id}/operations/{request_id}`, `/events`, `/build-log`, `/messages`, `/outbox`, `/outbox/requests/{request_id}`, `/metrics`, `/agents`, `/agents/{agent}/transcript`, `/agents/{agent}/media/{task}`, `/vms`, `/files`, `/files/content`, `/view`, `/view/{source}/api/{name}` | the node's answers as they are (`files` paths are given from the volume's root, as in the VM; run-view data answers add `Content-Security-Policy: sandbox`) |
| `GET /cp/v1/fleets/{id}/live` | `{fleet_id, display_name, as_of, phase, state, agents, active_seconds, lifetime_s, timings, metrics, agent_states: {ids, states, truncated}}` (up to 4096 agents) |
| `POST /cp/v1/fleets/{id}/sleep`, `POST /cp/v1/fleets/{id}/wake` | forwards to the node's `/sleep` (`{vm?, force?}`) and `/wake` (`{vm?}`) endpoints to pause or resume sleep-enabled VMs |
| `GET /cp/v1/fleets/{id}/stream` | Server-Sent Events (SSE) stream of fleet phase changes, events, and outbox entries |
| `ANY /cp/v1/fleets/{id}/ingress/{name}/*` | HTTP, SSE, and WebSocket proxy to a declared `spec.ingress` service on a fleet VM (wakes a sleeping target VM on demand) |
| `DELETE /cp/v1/fleets/{id}?dry_run=1` | a stopped fleet only (`409` "stop it first"; `409` naming the fleets seeded from its saved runs). The node's forget (its inventory with `dry_run`), then its display name and records here go; a tombstone `(fleet_id, deleted_at)` remains |
| `GET /cp/v1/fleets/{id}/datasets` | the versions it was seeded from: `{items: [{volume, mount, name, digest, ref, read_only}]}` |
| `POST /cp/v1/fleets/{id}/exports`, `GET .../exports`, `GET .../exports/{export_id}` | `{request_id, source?, path?, dataset?, tag?}`: the node packs a writable volume (or a path in it); `ready` exports carry a `url` on this listener. With `dataset` (a name, or `true` for `fleet_dataset_name`) the bundle is registered as a version of it (`verifying` while every file's digest is checked) (`dataset`, `digest`, `files`, `bytes`). A stop number as `source` (with `dataset`; no `path`) registers that saved run, the version `fleet-<id>.run-<n>`, under the name at once (`ready`) |
| `GET /cp/v1/fleets/{id}/download?source=&path=` | a running fleet: `{origin: "node"}` (an export, or its files); a stopped one: its kept saved run (below, "Saved runs") |
| `GET /cp/v1/queue` | the node's queue: `{items: [{fleet_id, display_name, position, priority, phase, reason}], held}` |
| `GET /cp/v1/limits` | `{limits, standard_sizes, models: [{name, model, source: registered|node, url?, adapters?}], apps}` from the node's `/info` and the registered models |
| `GET /cp/v1/capacity` | the node's `/capacity` |
| `POST /cp/v1/validate` | `{spec, lifetime_s?, assets?}` → `{valid, errors, warnings, summary, datasets}`: the create path's preparation, limits check (`spec::limits`, with the node's `demand`) and the node's `POST /validate`; nothing is created |
| `GET /cp/v1/usage?fleet_id=&agent_id=` | the node's usage records from its effects log (`GET /node/v1/usage`) |
| `POST /cp/v1/builds`, `POST /cp/v1/builds/resolve`, `GET /cp/v1/builds/{tag}` | the node's builds; `seeds: {VOLUME: {dataset: NAME@REF, mount?}}` resolved to digests and pulled; `assets` put first |
| `GET /cp/v1/models`, `POST /cp/v1/models/{name}`, `DELETE /cp/v1/models/{name}` | registered model endpoints (as a fleet file writes one; checked by lowering; a key names a secret that must be set) |
| `GET /cp/v1/secrets`, `POST /cp/v1/secrets/{name}` `{value}`, `DELETE /cp/v1/secrets/{name}` | names and `updated_at` only; a value is one line of up to 8,192 visible ASCII characters |
| `POST /cp/v1/uploads` `{sha256, size}`, `GET /cp/v1/uploads/{id}`, `POST /cp/v1/uploads/{id}/complete` | a blob in 16 MiB parts: `urls: [{part_number, url, offset, length}]` for the parts still missing; `complete` hashes the parts and answers `verified` or `failed` |
| `GET /cp/v1/datasets`, `POST /cp/v1/datasets` `{name}`, `GET /cp/v1/datasets/{name}`, `DELETE /cp/v1/datasets/{name}` | the catalog (spec/DATASETS.md); deleting a dataset or version a fleet uses is `409` naming the fleets |
| `POST /cp/v1/datasets/{name}/versions` `{manifest}`, `POST .../versions/{digest}/complete` `{tag?}`, `GET .../versions/{ref}`, `DELETE .../versions/{ref}` | push protocol: the answer lists `missing` blobs; complete moves `latest` (and `tag`); a version read carries `manifest: {url, size}` and `blobs: [{sha256, size, url}]`. A saved run, `fleet-<id>.run-<n>`, is registered from the node's run version when first named |
| `POST /cp/v1/datasets/{name}/tags` `{tag, digest}`, `DELETE .../tags/{tag}`, `GET .../fleets?digest=` | tags and the fleets seeded from a dataset |

Saved runs (US-11, US-05, US-16). On a standalone node, the node's archive root is the
verified destination: when a stopped fleet's saved run `n` is first read (via `/download`,
`/files`, `/files/content`, or dataset lookup), it is registered lazily as version
`fleet-<id>.run-<n>` in the public store (its manifest and blobs hard-linked from the run
folder, nothing copied). The node keeps the fleet's hot disks for `storage.hot_disk_retention_s`
(default `28800 s` / `8 h`), then releases them once the save is verified (Cold storage). An
archived fleet does not run again: its saved run is mounted into a new
fleet as a dataset. For a stopped
fleet `GET /cp/v1/fleets/{id}/download` answers `{origin: "archive", state: "ready", archive,
digest, prefix: "volumes/<volume>[/<path>]", manifest: {url, size}, blobs, total}` from the
kept copy (the volume asked for, else the run's first), and `/files` and `/files/content` of a
released fleet (the node's `409 archived`) are read from it. Deleting a fleet deletes its kept
copies and every blob only they named. Blobs no version names leave the store: at once when a
version named them, else seven days after their upload.

Upgrade from a separate local control plane. Earlier releases installed one on
`127.0.0.1:8200` and joined the node to it. Their one-time import into the node's public
store (layout feature `node-public-api`) is complete: this release no longer runs it,
and a switch from a release without that feature is refused. Usage records an earlier import
brought in are still served with the node's by `GET /cp/v1/usage`.

Capability URLs. Upload parts (`PUT /cp/v1/uploads/{id}/parts/{n}`), blobs and manifests
(`GET /cp/v1/blobs/{sha256}`, with `Range: bytes=N-`) and export bundles carry `e`, an expiry 24 h out, and `k`, an HMAC-SHA256 of the path and
expiry under the node's own secret (`public/capability.key`, 0600; none is handed out or
accepted when it cannot be read), compared in constant time, instead of the bearer: what a
control plane would hand out as presigned object-store URLs. A request without the bearer
is refused before its body is read unless it is one of these or the dashboard's. The
dashboard's session cookie is such a key for `/dashboard`, good for 12 h. The node's dataset cache and asset store pull from
them exactly as from those.

Seeds. A git or url seed is refused at validation (spec/DATASETS.md "Git and URL seeds"):
push the tree as a dataset instead. `{fleet, volume?}` registers that
fleet's volume from a snapshot export (`still fetching` while it packs: the CLI asks again).

Local dashboard (US-21, US-22). The same listener serves `/dashboard/` (and redirects `/`
there): a fleet list with search and a state filter, a fleet file pasted, validated (errors
or the plan) and launched, and each fleet's page with its state, agent counts, tokens/s,
times, events, saved runs and the stop, resume, extend, message and delete actions. The page
keeps the admin token in the tab and calls the routes above (`validate` and `POST /fleets`
also take `fleet_file`, the file's YAML text, instead of `spec`). Signing in
(`POST /dashboard/session {token}`) also sets an HttpOnly, same-site cookie with which
`/dashboard/fleets/{id}/{source}/` serves the run viewer (`multiplet view`'s pages: live map
and message lines, transcripts, searchable messages, files, metrics, replay of a saved run)
over the node's run view (`/dashboard/fleets/{id}/{source}/api/...` is
`GET /node/v1/fleets/{id}/view/{source}/api/...`).

Not served by a single machine (they exist only on the hosted service): accounts and keys,
`/requests/{id}`, funding, storage usage, the console, operator routes under
`/cp/v1/admin/`, `/cp/v1/health` (the node's own `GET /health` on this listener serves it).

## Principles

- **One node, many fleets.** The node runs fleets: VMs, model access, harnesses and files. It knows nothing about organizations, users, credits or billing.
- **Fleets are named by id.** A fleet id is a UUIDv7 chosen by the control plane at create time. Node-internal names never leave the node, and customer-chosen display names never reach it. (Display names live in the control plane; two orgs may both have a fleet called "duckdb".)
- **Every mutation carries a `request_id`** (UUIDv7, chosen by the caller). The same `request_id` with the same body returns the original result without repeating the effect. The same `request_id` with a different body is `409 conflict`. Node records are kept for at least 7 days.
- **Reads are bounded.** Every list is paginated and every content read has a byte cap. Agent-written content is served as data, never interpreted: no symlink following, descriptor-relative paths confined to the fleet.
- **Versioned by path.** `/node/v1/...`. Within v1, changes are additive only: new endpoints, new optional request fields, new response fields. Clients must ignore unknown response fields. The node rejects unknown request fields with `400`, so typos fail loudly. A breaking change means `/node/v2`, served alongside v1 until callers move.

## Transport and auth

- The node dials in to an external control plane: it keeps one outbound WebSocket to its control plane, authenticated by signing the control plane's challenge with the node's Ed25519 key (`multiplet node join` makes it; the control plane holds only the public key). Each request comes down as `{type: request, id, method, path, query, content_type, accept_encoding, body}`, with `path` below `/node/v1` as written here, and goes back as `{type: response, id, status, headers, body}`: the methods, paths, bodies, status codes and errors in this document, HTTP-shaped, with bodies as base64url. The node sends a heartbeat (`GET /info` and `GET /capacity`) on connect and every 20 s. The node exposes no port for this API and holds no control plane credential.
- Bodies are at most 16 MiB either way (`413 bulk_transfer_required` otherwise): bulk data (archives, images, big assets, large logs) moves through object storage by presigned URL, not this connection ("Bulk transfers").
- Bodies are JSON (UTF-8), except asset uploads, file content and run-view answers (bytes).
- Errors: HTTP status plus `{"error": {"code": "<snake_case>", "message": "...", "details": {...}}}`.
  Codes: `bad_request`, `not_found`, `conflict`, `capacity` (does not fit now), `not_resumable`, `unsupported`, `model_unavailable` (a named model the fleet uses is missing or down here), `unavailable`, `provider_failure`, `internal`, `internal_address` (a fleet route's or run view's answer would have shown an internal address: a model endpoint, the node's own addresses, any tailnet address; refused, never cleaned, and raised as an `incident.internal_address` event naming the route, never the address).

## The fleet file: `fleet/v1`

The `spec` a fleet is created from is a fleet file. Users write `fleet/v1`; the node stores and runs the **internal normalized form**, and the rest of this document names fields in that form. The `spec` crate (`crates/spec/`) defines both: lowering turns a `fleet/v1` document into the internal form, normalization accepts either, and an external control plane lowers a `fleet/v1` file before sending it, so a node sees only the internal form.

```yaml
apiVersion: fleet/v1
kind: Fleet
metadata: {name: my-fleet}            # optional; the CLI's display name
spec:
  command: Make the parser in /shared/parser faster.
  model: default                      # the fleet default: a model's name, {name, adapter}, or an inline model endpoint {url, model, ...} (see Model endpoints)
  lifetime: {seconds: 3600, warnings: [600], finish: cold}   # or {mode: manual}
  images:
    work: {setup: ./setup.sh}         # or {tag: img-sha256-...}; golden is built in
  agents:                             # agent groups
    - name: worker
      count: 8                        # <name>-0000...; or members: [a, {name, prompt}]; neither: one agent named name
      naming: ids                     # ids | common-names | famous-names | random-readable | random-hex | random-any
      prompt: You own the tests.
      app: session                    # or {name}
      model: {url: https://models.example.com/v1, model: your-model, key: {secret: my-key}}
                                      # optional: this group's own model: a name the node serves ({name, adapter}), or your own endpoint and key (see Model endpoints); default spec.model
      vm: {image: work, cpuQuota: 0.5, memoryMiB: 2048}   # own VMs (agentsPerVm: K packs them)
         # or {group: G} (spread over vms G), {group: G, agentsPerVm: K}, {id: V}, none
         # omitted: an own VM of the standard shape (golden, 1 vCPU, 2048 MiB)
  vms:                                # VM groups agents share, or service VMs
    - {name: db, vcpu: 4, memoryMiB: 8192, startup: ./db.sh}   # no count: the VM id is the name
  apps:
    session: {config: {fold: {c_hi: 96000, c_lo: 32000}}}
    channels:                         # the built-in hub
      enabled: true
      config:
        fullFleetChannel: false
        allow: [list, join]
        channels: [{name: squad, size: 8}]   # size | modulo | grid | members | groups | per: group
  storage:
    shared: {seed: ./seed, scope: fleet}     # mounted at /shared; scope vm: each VM its own copy; seed: a local directory or {dataset: name@tag} ("Datasets")
    corpus: {mount: /data/corpus, seed: {dataset: corpus@v3}, access: {read: all}}  # read-only, from the node's cache ("Volumes")
    results: {}                              # writable, mounted at /results (or seed: {dataset: ...})
    quota: {diskMiB: 65536, inodes: 2000000} # optional: its VM disks and writable volumes (the tenant's data)
  network:
    default: {peers: all, egress: none, capture: connections}
    groups:
      worker: {egress: internet, bandwidthMbps: {down: 50, up: 10}}
      scraper: {egress: {allow: [sec.gov, "*.sec.gov"]}, capture: requests}
      db:
        peers: none
        expose: [{port: 5432, to: [worker]}]          # protocol tcp (default) or udp; to: all | [groups]
        publish: [{port: 5432, hostIP: 192.0.2.10, hostPort: 25432}]  # hostIP: one of the node's publish addresses
  permissions:
    default: {message: all}
  tools:
    publish: false                    # optional: no publish tool (the fleet outbox); default true
```

Lowering, in declared order: agent groups become explicit agents (named as `agentGroups[].naming` names them; a `members` prompt follows the group prompt); `vms` entries become VMs (`<name>-0000...`, or `name` without `count`), then each group's own VMs (`<group>-0000...`; a single agent's own VM takes its name); `{group: G}` is `roundRobin` (`oneToOne` when the counts match) and `agentsPerVm` is `packed`; `network.default`, merged with the entry of a VM's `vms` group (else of the agent groups on it, which must agree), becomes each VM's `network` (`egress: internet` is `internet: true`; `capture: requests`/`content` is `proxy` without/with `captureContent`; `egress: {allow: [hosts]}` is `internet: true`, `capture: proxy` and `allow` (lowercased, sorted); `bandwidthMbps.down` is `bandwidthMbps` and `.up` is `uploadMbps`; `publish` is `ports` with `port` as `guestPort`); `peers: none` for every VM with no `expose` is `spec.network.peerNetwork: false`, and any other `peers` or any `expose` is a per-VM policy (see Network policy below), `message: none` is `messaging: false`; `tools` is `spec.tools`, stored only when it differs from `{publish: true}`; each `storage` volume is `volumes.<name>: {mount, readOnly, archive, scope, seed?}` (see Volumes; a `storage` that names no volume is `{shared: {}}`, the writable volume `shared` at `/shared`), its seed a dataset seed `{dataset: "name@ref"}` (`@latest` when no ref is given; the control plane adds `digest`, see "Datasets") (a git or url seed is refused); a local directory seed is pushed by the CLI as a dataset version before anything else sees the fleet; `storage.quota` is `diskQuota`; `apps.channels` is `apps.session.config.channels` (`channels` as `groups`, a rule's `groups` resolved to `members`, `per: group` as one members rule per agent group named `<name>-<group>`); `model.adapter` is each agent's `adapter`; `spec.model` is the fleet's `model.profile` when some group uses it (else the model of the first group), and an agent of a group on another model carries it as `agents[].model` (a hybrid fleet; see Named models).

Today's node runs this subset. A v1 field outside it fails validation (`400`) naming the field: "`<path>: <feature> is not supported by this node yet`". That covers, for a volume, `scope: group`, an audience other than `all`/`none`, and `archive: true` on a read-only one (`archive: false` on a writable scratch volume is supported and skipped during run archiving); `message` that differs between groups or names groups (lists, `group`), `inspect`, per-group app `config`, and `secrets`. An inline app's `kind: service` lowers to one VM-less participant named after the app (the agent group `{name: <app>, vm: none, app: <app>}`). A model endpoint needs a node that reports `model_endpoints: 1` in `/info` (see Model endpoints). Several named models in one fleet need a node with capability `agent_models`; a node without it refuses such a fleet (`unsupported`). Teams (`teamSize`, the `team` audience and scope) and metrics are not part of `fleet/v1`. Groups are not stored: the stored spec is the expanded internal form, as before; a VM's groups are kept only as its `network.groups` under a per-VM network policy.

Interactive / deployment & sleep-on-idle extensions:
- `spec.start: active | idle` (and per-group `spec.agents[].start`): when all agents start `idle`, `spec.command` is optional and agents boot directly into `/wait` until messaged.
- `spec.sleep` / `spec.vms[].sleep: {mode: off | idle | manual, after?: "15s".."24h", cpuThresholdPct?: 0.1..50.0}`: pauses idle VMs to sparse XFS-quota Firecracker snapshots (`0` compute credits while sleeping via `Meter::slept`/`Meter::woke`) and transparently wakes them on agent `vm_exec`, managed `ingress:`, `POST /node/v1/fleets/{id}/wake`, or `fleet.internal` `lifecycle` calls. `POST /node/v1/fleets/{id}/sleep` (`{vm?, force?}`) sleeps eligible VMs; `GET /node/v1/fleets/{id}/vms` reports `state: "sleeping"` and `sleep_blocked_reason`.
- `spec.vms[].fleetApi: true | [events, messages, status, lifecycle]`: enables peer-IP-authenticated `http://fleet.internal/{self,fleet,outbox,events,messages}` (plus `/self/inhibit`, async `202` `/self/sleep`, `/vms/:id/{sleep,wake}`, `/groups/:name/wake`, `/fleet/stop` under `lifecycle`) via per-fleet nftables DNAT to port `8119`.
- `spec.ingress: [{name, vm, port, auth: org | link | public}]`: exposes HTTP, SSE, and WebSocket services over multiplexed node-link TCP tunnels (`tunnel_open`/`tunnel_opened`/`tunnel_data`/`tunnel_close`) without public node IPs.

Size (the limits registry's fixed rows; `spec::bounds`, run by lowering and by normalization, so the CLI, an external control plane and the node refuse the same documents with `400` naming the field and the limit): `spec.command` at most 32 KiB of UTF-8 (`max_command_bytes`); each agent's prompt, its group's then its own, at most 32 KiB (`max_prompt_bytes`); an app's `config` as JSON, or an inline app's `props`, at most 16 KiB (`max_app_config_bytes`; the session app's config is checked field by field); the whole document, as written and lowered (every group's prompt in each of its agents), at most 32 MiB as JSON (`max_spec_bytes`); objects and lists nested at most 64 levels (`max_spec_depth`; the runtime refuses props nested past 128); and no lone surrogate (U+D800 to U+DFFF without its pair) in any key or string. They apply to new input (create, validate); the node does not hold a fleet's stored spec to them again, so a bound added or tightened later never blocks that fleet's stop. The CLI also refuses a fleet file whose YAML aliases written out pass `max_spec_bytes`. The runtime's deployment format has no text shared between agents, so the node writes each agent's own copy of the command (in its task), its prompt and its app's config; a start whose agent runtime configuration would pass 256 MiB (`max_runtime_config_bytes`, each copy the node keeps: `runtime/affordance.json`, `affordance.run.json`, each incarnation's record) fails before anything is written, naming the limit.

`fleet/v1` is the only fleet file format: the CLI and the control plane refuse anything else. Specs a node already stored keep loading, `spec.coordination` included (read where each key moved). A `fleet/v1` document that still uses an old key (`vmGroups`, `agentGroups`, `shared`, `coordination`, a VM `network`, `images.<n>.image`, `apps.session.config.channels`, ...) fails with where it moved.

## Resources

### Node
`GET /node/v1/info` returns:
```json
{"node_id": "uuidv7", "api_version": "1", "software": {"commit": "a1b2c3d4e5f6", "runtime_sha256": "..."},
 "capabilities": ["cold_stop", "message", "internet", "proxy_capture", "bandwidth_limit", "coordination", "app_config", "agent_apps"],
 "limits": {"max_agents_per_fleet": 4096, "max_vm_memory_mib": 32768, "max_vm_cpu": 16, "max_lifetime_s": 2592000,
            "max_fleet_disk_mib": 4194304, "max_fleet_inodes": 67108864, "max_published_ports": 0,
            "max_endpoint_admission": 256},
 "models": [{"name": "default", "model": "example-model", "backend": "local-sglang"}],
 "apps": [{"name": "session", "machine": "optional", "description": "Long-session agent: ..."}]}
```
`limits` are published fleet limits, not host inventory: this node's value of every row of the limits registry a node may set (`spec::limits`), and what it enforces. `max_agents_per_fleet`, `max_vm_memory_mib`, `max_vm_cpu` and `max_lifetime_s` are the registry's defaults unless the node's `platform.json` `limits` section sets them (e.g. `"limits": {"max_agents_per_fleet": 512}`; at most the row's hard maximum, and a bad section stops the node reading its config, naming the key). `max_endpoint_admission` is the most `admission` a fleet may ask for at a model endpoint it names itself (platform `modelEndpoints.maxAdmission`, default 256): create and validate refuse more. `reservation_bounds: 1` in `/info` says summaries carry `reservation` (`{cpu, memory_mib, vms}`: the sums of the fleet's VMs' reserved cores and memory, and their count, without the node's overheads). `max_vm_cpu` caps a VM's guest vCPU count (`vcpu`), however it is given: as `vcpu` or derived when omitted. It is never more than the CPUs the node gives fleets (its resource profile's workers), so a VM that could not be placed is refused at validate. The least a VM may guarantee is the registry's `min_vm_memory_mib` (512 MiB), which the grammar and the node's resource profile both read. A VM with a ceiling above its guarantee guarantees at least `min_vm_memory_mib` plus `min_vm_memory_mib_per_ceiling_gib` (32 MiB) per GiB of its ceiling, and its ceiling is at most `max_vm_memory_burst_ratio` (8) times its guarantee (`spec::fleet`, one rule for the CLI, an external control plane and the node): the guest kernel's page tables for all the RAM it sees (measured at about 1.6% of the ceiling) come out of the guarantee, so 512 MiB under a 32 GiB ceiling never boots. Create and validate refuse a shape below it; a fleet stored before the rule keeps its shape for stop, resume, extend and priority, and its start logs it. `burst_admission: {share, headroom_mib, max_burst_mib}` in `/info` (a node with memory reclaim) is the node's rule for starting VMs with a ceiling above their guarantee: a fleet starts when its guarantees plus `share` of its VMs' burst fit the memory budget less `headroom_mib`, and the node's total burst (every VM's ceiling less its guarantee, this fleet's included) stays within `max_burst_mib` (4 times the pool, whatever the node measures; a fleet past it waits as `memory_queue`). A fleet that cannot fit an empty node by that rule, or whose own burst is above `max_burst_mib`, is `never fits`: a control plane refuses it at launch, and the node says so on a fleet queued without one. `max_fleet_disk_mib` and `max_fleet_inodes` cap `storage.quota` (the node's `diskQuota.maxMiB`/`maxInodes`); `default_fleet_disk_mib`, `default_vm_disk_mib`, `default_fleet_inodes` and `default_vm_inodes` are its `diskQuota.fleetMiB`/`vmMiB`/`fleetInodes`/`vmInodes`, so a caller computes a fleet's default quota as the node does (`spec::limits`). `max_published_ports` caps a fleet's published ports (`publish`, internal `network.ports`; platform `publish.maxPortsPerFleet`, 0 when the node has no publish addresses; see VM services).

Disk quotas (tenant data only): `storage.quota` (internal `spec.diskQuota`, `{diskMiB?, inodes?}`, `diskMiB` ≥ 1024, `inodes` ≥ 1000) is a hard limit on the tenant's data on the node (a fleet that reached it gets the node's stop headroom, 1024 MiB and 10000 files by default, once, so it can resume and clean up: never more than the limit plus that, however often it is started again): what its guests write, its VM disks (with their console logs) and its writable volumes, and a reset VM's preserved disk. Each writable volume is an XFS image on the node (File server isolation, below): the limit counts their allocated blocks, about 65 MiB each when empty, and the same block and file limits are set inside each image, where a guest's `df` reads them. Multiplet's own records for the fleet (its image copies and builds, model request captures, the agents' journals, command records, history, telemetry, network and proxy logs and bodies) are measured beside it and never count against it. They have no limit and no fleet is stopped for them; admission holds a journal allowance for a running fleet (`diskQuota.journalMiB` and `journalAgentMiB` per agent). Each time a fleet's records pass another `diskQuota.growthIncidentGB` (default 1000, 1 TB), the node raises one operator incident, `incident.storage_growth` `{severity: warning, fleet, bytes, passed_bytes, growing: {captures, egress, journals, commands, telemetry, history, images, other: bytes}, summary}`; the fleet keeps running. An absent field is the node's default for the fleet's size (`diskQuota.fleetMiB + vmMiB` per VM). It is fixed once the fleet is prepared. A full fleet gets `ENOSPC` on its guests' writes (guest disks see I/O errors); other fleets are unaffected. Allocated blocks are counted: sparse holes are free, reflinked extents count in full, and a guest's deleted files are freed (overlay disks with discard enabled free them). A start that the node's free space cannot hold (after what running fleets may still write, their journal allowances and the node reserve) waits in the queue (`waiting_disk`); one that can never fit fails. `info.disk` is the host's last published view: `{at, filesystem, free_mib, size_mib, reserve_mib, committed_mib, available_mib, used_mib, tenant_mib, overhead_mib, fleets, max_fleet_disk_mib, max_fleet_inodes}` (`used_mib` is `tenant_mib + overhead_mib`); `GET /capacity` carries the same `disk`, and a fleet view carries `disk: {state: new|active|stopped|released, accounting: tenant|workspace, limit_mib, limit_inodes, used_bytes, used_inodes, full, overhead, final?, measured_at}` (refreshed about every 30 s while running). `used_bytes`/`used_inodes` are what the limit counts. `overhead` is `{project, bytes, inodes, allowance_mib, images_bytes, growth}`: Multiplet's records for the fleet (`allowance_mib` the journal allowance admission holds while it runs), of which `images_bytes` are its image copies (reflinked from the node's image store, so mostly shared on disk); `growth` is null, or the last growth step its records passed, `{steps, step_bytes, bytes, parts: {part: bytes}, at}`. A standalone image build (`POST /builds`, or a fleet's `images.<name>.setup`) has a disk bound of its own: its workspace, with the setup VM's disk and its `/shared`, is held to twice the image's disk size plus the node's `diskQuota.buildMiB` (default `fleetMiB`) and to `diskQuota.buildInodes` files. It is admitted for what a build is expected to write (twice the golden disk's allocated blocks plus `buildMiB`; 49152 MiB of limit and about 25600 MiB admitted for a 16 GiB golden disk with 4.5 GiB allocated) and waits in the build queue while the node's free space cannot hold that. When a build ends, built or failed for good, its workspace keeps its log and records and loses its disks and `/shared`; the stored image is a file of its own. A build that reaches the bound fails, not retried, with `storage: the image build exceeded its disk bound of N MiB ...` as the build's `error` and the waiting fleets' build failure. `accounting: workspace` (with `overhead: null`) is a legacy fleet whose limit still counts its whole workspace; it becomes `tenant` at its next start. `final` is the usage when a stopped fleet's project was released with its run data (with `overhead_bytes`, `overhead_inodes`).

Named adapters (additive): `agentGroups[].adapter` and `agents[].adapter` (in
`fleet/v1`, an agent group's `model: {name, adapter}`) may
select an alias from the selected named model's `models[].adapters` list.
Omission selects the base model. Capability `agent_adapters` is required and is
advertised only when the installed binary reports native adapter-binding support.
The driver also checks the current installed runtime before launch.
Unknown aliases are refused before admission. Customers supply aliases, while
the operator provisions and loads the corresponding SGLang weights. All variants
retain the same endpoint admission budget and prices. Assignment is
fixed once prepared; clones inherit it. Request captures retain the actual
native adapter selector. Named adapters support independent sessions.

Named models (capability `agent_models`). A fleet file says which model its agents call in two ways: a named model (`model: NAME`, or `{name: NAME, adapter: ALIAS}`) or an inline endpoint (`{url, model, ...}`, see Model endpoints). A name is one this node provides (`info.models[]`: `{name, model, backend, adapters?, healthy, detail?}`, where `name` is what a fleet writes and `model` the upstream model id) or one the fleet's organization registered at its control plane, which the control plane replaces with its endpoint before the node sees the fleet. `{profile: NAME}` in a `fleet/v1` file is refused (`spec.model.profile is not fleet/v1; it moved to spec.model.name`). The internal form keeps its stored field name: there `spec.model.profile` is the fleet's model; `agents[].model` (and `agentGroups[].model`) is an agent's own model, one of `info.models[].name`. A value equal to the fleet's normalizes away, so a single-model fleet is stored and run exactly as before; a fleet whose agents use more than one model is a hybrid fleet (in `fleet/v1`, a group's `model` differs from `spec.model`). Every model the fleet uses must be served by the node (`unsupported` otherwise), and only a node advertising `agent_models` accepts a hybrid fleet. An adapter belongs to its agent's model (`models[].adapters` of that model).
- Each agent runs on its own model's endpoint, tokenizer, `maxNewTokens`, template, summary options and `fold`. The fleet's model is the harness's default model binding; each other model is a named binding (`profile:<name>`, its adapters `profile:<name>:adapter-<alias>`). Fold precedence per key stays `apps.session.config.fold` > the agent's model `fold` > the session app's defaults, and the fleet's fold must fit every model it uses.
- Admission: one fixed admission cap per managed SGLang endpoint (its `models` entry `admission`, else `harnessAdmission`), apportioned among the node's live harnesses by agent count (or overridden by control-plane grants via `/node/v1/admission`); a hosted model (`openai-chat`, `anthropic`, `responses`, `vllm`) likewise keeps a fixed share bounded by its agent count, added to the fleet's cap. A hosted endpoint is the gateway URL and its provider model, so two models behind one router keep their own admission. A hybrid fleet uses at most one managed SGLang endpoint. The harness has one model gate per fleet, so a model can use slots another leaves idle.
- An agent's model is fixed once the fleet is prepared.
- Names, not endpoints. A fleet selects models by name only: the grammar takes an identifier, never a URL or address, so no fleet steers a host-side connection (the harness's model calls run on the host). The node's platform config maps each name to its endpoint. `info.models[]` adds `healthy` (and `detail` when false): whether the model's endpoint accepts a TCP connection now (probed at most every 10 s; nothing is sent, no credential read; a model the platform config does not name is reported healthy). The control plane places by it. A create whose model this node does not offer, or reports down, is refused with `422 model_unavailable` before anything is recorded (a resent create that was already applied replays its answer): the control plane fails that fleet as `model unavailable`, and its `retry` queues it again, possibly for another node.
- Observation: `agents` rows carry `model` (the agent's model), `metrics.model.models` (hybrid fleets only) gives `{agents, turns, generated_tokens}` per model, and `/fleet/fleet.json` lists `models` for a hybrid fleet. The host writes `runtime/models.json` (the fleet's model, each named model's display name, backend, tokenizer and `max_new`, binding -> model name, agent -> model name; its keys keep the stored names `fleet_profile` and `profiles`). Request captures name the provider model for hosted models; the run archive records each agent's and call's `profile` and sums usage per model (calls, tokens, cost: provider-reported, or priced at the model's configured `prices` for providers that report none).

Burst memory: a VM may set `memoryLimitMiB` (`memoryMiB <= memoryLimitMiB <= max_vm_memory_mib`, and `memoryMiB` at least the memory shape floor under `limits` above). `memoryMiB` stays the guarantee: reserved by placement, counted in `capacity` and charged, never reclaimed. The guest sees `memoryLimitMiB`, and the part above the guarantee is lent on need and preemptible: when host memory is above the floor plus hysteresis, the single-tier reclaimer (`crates/driver/RECLAIM.md`) lends burst to VMs near their grant; when host memory falls below `reclaim.floor_mib`, the pool cap is reached, or waiting fleets are owed pool MiB, it reclaims burst by inflating balloons (unused grant first, then active burst, never below the guarantee) and, if a reclaim does not land within `reclaim.deadline_s` while still short, kills and restarts the VM at its guarantee (holding it at its guarantee after `reclaim.restart_limit` restarts), messaging the bound agents when memory is reclaimed or restarted and whenever a guest's own OOM killer stops a process. A limit equal to `memoryMiB` is normalized away; without one nothing changes. A VM with a limit boots with its balloon inflated to its limit less its grant, and is ready only once the balloon holds that much (or the reclaimer's lower target): until then the guest sees memory it may not use. A VM that stalls at its own memory limit for 30 s of its boot, or is killed for memory during boot, fails at once (`memory:` below), is stopped and is not restarted in place. Only a node advertising capability `memory_burst` (its reclaimer is enabled) accepts a limit above the guarantee; others reject it as `unsupported`.

Network (in `fleet/v1`, `network.default.peers` and `permissions.default.message`): `spec.network` switches a fleet between coordinating agents (the default) and N independent agents, for best-of-N comparisons. `{peerNetwork: true|false, messaging: true|false}`, every field optional, defaults `true`, `true`. A block that only spells out defaults normalizes away (byte-identical to no block); otherwise the stored spec carries both fields. A volume private to each VM is the volume's own `scope: vm` (see Volumes), not a switch. The switches cannot change once the fleet is prepared (`unsupported`). Only a node advertising capability `coordination` accepts a switch that is off; others reject it as `unsupported`. Pricing does not depend on them.

Legacy `spec.coordination` is read where each key moved: `messaging` and `peerNetwork` to `spec.network` (same names and values), `channels` to `spec.apps.session.config.channels`. A document with both `spec.coordination` and `spec.network` is `400`. Fleets a node stored before the change are read in the new shape whenever their spec is loaded (resume, resize, the driver), so stopped fleets keep working; the next revision they record is stored in the new shape.

All fleets use the installed runtime and the locked Affordance dependency.
Per-fleet runtime selectors, frozen executors/SDKs and model-to-runtime default
maps are unsupported. Customer inline source remains data and imports the
current library. Journals resume strictly on the installed runtime or report an
explicit incompatibility; no other binary is chosen.

- `messaging: false`: agents get no `send_message` tool, and the harness refuses agent-to-agent `send` (the agent lacks the `send` capability). Operator `message` operations still deliver: they come from `operator`, not a peer. The agent's instructions no longer say it is one of N or how to message peers (its environment facts drop `fleet_agents` and `fleet_vms`); they say it works alone on the task. Task, resource facts and every other tool are unchanged.
- The fleet registry `/fleet` (see below) lists no other agents or VMs when `messaging` and `peerNetwork` are both false. With a private volume (`scope: vm`, see Volumes), each VM's registry lists only that VM and its agents. Otherwise it lists every agent and VM.
- `apps.session.config.channels` (optional; needs `spec.network.messaging`; in `fleet/v1`, `apps.channels`): `{enabled, fullFleetChannel, groups, allow}`, defaults `true`, `true`, `[]`, `[create, join, leave, list]`. `allow` lists what agents may do beyond posting in their own channels; the hub enforces it (joining a channel one already belongs to always succeeds) and agents get only those tools, so `allow: [list]` fixes membership. `enabled: false` removes the channel tools (direct `send_message` stays). `fullFleetChannel: false` starts without `full_fleet`. `groups` assigns memberships at start, by agent order, with up to 16 rules `{name, size: N}` (consecutive blocks `name-1`, `name-2`, ...), `{name, modulo: N}` (agent i in `name-(i mod N)`), `{name, members: [ids]}` (these agents), `{name, agentGroups: [names]}` (every agent of these agentGroups; stored as `members`), or `{name, grid: N}` (agent i in row `name-r(i mod p)` and column `name-c(i mod q)` for distinct primes p, q giving groups of about N, preferring p×q ≤ agents so every row meets every column and any agent reaches any other through one relay). The block is stored only when it differs from the defaults.
- `/fleet` is the fleet registry, mounted read-only in every VM and kept current by the host (rewritten on every start and resize): `README.md`, `fleet.json` (id, task, agent and VM counts, named model, `models` for a hybrid fleet, `network`, lifetime, `startedAt`), `agents.json` (every agent: `id`, `vm`, `ip`, `app`, `model`: its own model), `agents/<id>.json` (one agent), and `vms.json` (every VM: `id`, `ip`, `vcpus`, `cpuQuota`, `cpuLimit`, `memoryMiB`, `image`, `agents`; under a per-VM network policy also `groups`, `peers` and `expose`), and `egress-ca.pem` (the egress proxy's CA certificate, for a fleet whose egress goes through it; agent-boot trusts it from here, never from a volume). Each file carries `sequence` (rising with every rewrite) and `writtenAt`. It lives beside the volumes on the host, never inside one, so agents cannot change it.
- `peerNetwork: false`: guests on the fleet network cannot reach each other (no ICMP, TCP or UDP between VM addresses: isolated bridge ports, and VM-to-VM routing between the fleet's bridges is dropped). They still reach the gateway for NFS, the egress proxy when internet is on, and the host's SSH (harness exec). Agents bound to the same VM still share that VM.

Network policy (fleet/v1 `spec.network.default` and `.groups.<group>`; additive). A VM's settings are the entry of its `vms` group, else of the agent groups homed on it (which must agree), over `default`. Audiences (`peers`, `expose[].to`) are `all`, `none`, `group` (the VM's own groups) or a list of group names (agent groups with VMs and `vms` groups; `group` may be one entry). A VM belongs to its `vms` group and to every agent group homed on it.

- `peers` (default `all`) says which VMs this VM may open connections to, on any port and protocol, ICMP included. It is directional: replies to an allowed connection pass, but a VM that others may reach does not thereby reach them. Symmetric isolation is both sides naming each other (for example `peers: group` in `default`). `expose: [{port, protocol: tcp|udp, to}]` (default `to: all`) opens one port of this VM to an audience whatever the audience's `peers` say. A new VM-to-VM connection is allowed if the destination is in the source's `peers` or exposes that port to the source; anything else is dropped. Agents find addresses and ports in `/fleet/vms.json` (each VM's `groups`, `peers` and `expose`).
- Lowered: `peers` all for every VM with no `expose` is today's default; `none` for every VM with no `expose` is `peerNetwork: false`; anything else is a per-VM policy, each VM's `network` carrying `groups`, `peers` (`group` resolved) and `expose`. The node then makes every tap an isolated bridge port and the fleet's bridges answer ARP for the other VMs (private-VLAN proxy ARP), so every VM-to-VM packet is routed through the host, where one nftables table per fleet (`mp_<uid>`, forward hook, one address set per audience) decides it. The fleet's iptables chain accepts VM-to-VM traffic in this mode, and a drop in either is final. Whether a fleet has a per-VM policy cannot change once prepared (`unsupported`).
- `egress`: `none`; `internet` (direct NAT with `capture: connections`, through the fleet's proxy with `requests` or `content`); `{allow: [hosts]}`, through the proxy, which accepts only those hosts (`example.com` exactly, `*.example.com` any name below it; no scheme, port or path; at most 256) on CONNECT, on each request's `Host` and on every upstream connection, and answers `403` otherwise. `capture` (`requests` default with an allowlist) is per VM, `content` included: the proxy keeps bodies only for the VMs that capture content, and only bodies of at most 1 MiB: a larger one (or one of unknown length) is streamed through, never held in the proxy's memory, and its request record has its declared length and no `content`. The proxy writes its records in `network/egress/`: `connections.jsonl`, `requests.jsonl` and the bodies in `content/` (a request record's `content` paths are relative to that directory). Each log rotates at 128 MiB and keeps its newest 4 segments (`requests.jsonl`, then `requests.jsonl.1` and older); a segment that follows a dropped one begins with a `{"schema": "multiplet.egress.dropped/v1", "type": "dropped", "bytes": N}` record. The bodies of a fleet stop at 2 GiB: past that a request record has no `content` and carries `content_omitted: "budget"`. VMs learn the proxy from `/etc/environment` (`http_proxy`, `https_proxy`, their upper-case forms, `no_proxy`), which agent-boot writes on every boot and every SSH, su and sudo session reads through PAM, login shell or not; an image must keep sshd's `UsePAM yes` with `pam_env`. The proxy reads each VM's allowlist and capture from `network/egress-policy.json` (rewritten on every start and resize; a client it does not list is refused). A fleet whose proxy was started before this change must be stopped and resumed before VMs with an allowlist or differing content capture are added.
- The proxy connects only to public unicast addresses that are not the host's own: it resolves the name, refuses loopback, private, link-local, CGNAT/tailnet, multicast and reserved addresses, and connects to the address it checked.
- `bandwidthMbps: {down, up}` per VM: `down` is the tap's token bucket (what the host sends the guest, NFS reads included), `up` a policer on the tap's ingress (what the guest sends, NFS writes included; packets above the rate are dropped, with a bucket of 50 ms at the rate and at least 128 KiB).
- Connections: a VM may have at most 16384 connections in the host's connection-tracking table at once; a packet that would open another is dropped until some end.
- Source guard: when a fleet's VMs differ in reachability, internet, capture or allowlist, each tap accepts only IPv4 from the VM's own MAC and address and ARP announcing exactly those, so no VM can take another's address, rights or proxy policy, or poison the host's ARP or the bridge's forwarding table. A resize that makes the VMs differ installs it on the running VMs' taps too.
- Capabilities: `peer_policy` (per-VM `groups`, `peers`, `expose`; advertised only where `nft` is installed), `egress_allowlist` (`allow`), `upload_limit` (`uploadMbps`) and `capture_per_vm` (content capture on some proxied VMs and not others). A node without one refuses the spec as `unsupported`; a node from before these fields rejects the new keys as unknown. Nothing changes for fleets that use none of them: no table, no proxy ARP, no ingress filter.
- Unchanged isolation: fleets keep their own bridges and `/16`; VMs reach the host only for NFS, and ICMP echo and their fleet's proxy port at their fleet's own host addresses (its `10.<slot>.0.0/16`); a published port DNATed to a VM is still subject to the fleet's VM-to-VM policy when the client is a VM of the fleet.

Heterogeneous fleets: each `vmGroup` (and each explicit VM) has its own size and names its own entry in `images`, and every image is built separately from its own `base`/`setup` and reused by content tag (two images with identical content share one tag). Each VM boots its own image on start, resume and recovery; `/fleet/vms.json` and `GET .../vms` list each VM's `image`, and each VM is placed and priced by its own size. `images` may be omitted (or `{}`) when the fleet has no VMs.

VM services (additive, capabilities `vm_startup` and `vm_ports`): a VM may have
no bound agents. `startup: {asset: "<sha256>"}` supplies a shell script; the CLI
also accepts a relative script path and freezes its bytes. After the guest has
mounted its volumes and reported its identity, the native driver launches that
script as user `agent` in a detached systemd unit. It runs once per VM boot,
including cold resume/recovery, and an uncertain SSH response checks the same
unit instead of replaying the script. The launch receipt lives at
`vms/<id>/startup.json`; dispatch does not claim application readiness. Scripts
can read `/fleet/vms.json` to find other service VMs. VM disk contents
persist across a stop; the guest processes stop with that VM.

`network.ports: [{hostIP: "192.0.2.10", hostPort: 25567,
guestPort: 25565, protocol: "tcp"}]` publishes a guest TCP port on one explicit
host IPv4 address. `protocol` defaults to `tcp`. Native network setup installs
kernel forwarding (a `PREROUTING` DNAT: connections from the network and from
guests), and a stop or VM removal removes the owned rules. Resume restores
them. Host bindings must be unique within and between fleets and must not
conflict with a host listener. A fleet publishes at most 64 bindings. The grammar
refuses a `hostIP` that is unspecified, loopback, link-local, multicast,
broadcast or reserved, or in the node's fleet networks (`10.128.0.0/9`: guest,
gateway and NFS addresses). The node then admits only its operator's publish
addresses (platform `publish.addresses`; default none, so a node publishes no
ports until its operator configures them), at most `limits.max_published_ports`
bindings per fleet (0 on a node without publish addresses), and no host port it
keeps for itself (its admin endpoint, its model and health endpoints, the egress
proxy range 28000–28999, and any the operator reserves). A refused binding is a
`400` at create and is reported by `validate`; the message never names the node's
addresses. The host checks every binding again before it writes a rule. The
host's own connections to a published address reach the guest only where the
operator marks the address `hostLocal`. This works with `internet: false`; ordinary same-fleet HTTP/TCP
uses the default `peerNetwork: true` and the service VM's address. Startup and
port configuration follow the existing immutable VM configuration rule.


Assignment (additive, capability `agent_apps`):
- `agentGroups[].binding`: `{vmGroup, mode: oneToOne}` (agent i on VM i; counts must match, unchanged), `{vmGroup, mode: packed, perVm: K}` (agents `iK .. iK+K-1` on VM i, in order; more than `K × VMs` agents is `400`; VMs past the last agent stay empty), `{vmGroup, mode: roundRobin}` (agent i on VM `i mod VMs`), or `null` / `{mode: none}` (no VM). Several groups may bind to one `vmGroup`. Explicit `agents: [{id, vm}]` take any VM id or `null`. Groups expand into explicit agents in the stored spec (`<group>-0000`, ...).
- `agentGroups[].naming` (optional): how the group's agents are named. `ids` (default: `<group>-0000`, ...), `common-names` (ordinary given names from many cultures), `famous-names` (historical figures: `turing`, `curie`, `monroe`), `random-readable` (`slipperywalnut`), `random-hex` (`a3f9c2`), `random-any` (a mix of these, chosen per agent), or a list of names used in order. Names are deterministic for a group name and naming (growing a group keeps its first names), unique within the fleet, and valid ids; a pool that runs out repeats with `-2`, `-3`, ... suffixes. The name is the agent's id everywhere: messages, `/shared/results/<id>/`, the archive.
- `prompt` (optional text, on an agentGroup or an explicit agent): the agent's own role or instructions. Rendering rule: the agent's task is `spec.command` (shared by all), then `"Your role (these instructions are for you; the task above is shared):"` and the prompt, then `"Your environment:"` and its facts. Without a prompt the text is unchanged.
- `app` (optional name, on an agentGroup or an explicit agent): the Affordance app the agent runs, one of `info.apps` (`{name, machine, description}`; `machine` is `optional`, `required` (needs a VM) or `none` (must have no VM)). Default `session` (views/agents/session.tsx), which adapts to an agent without a VM (no shell tool, told it has no VM), so `app: session` with `vm: null` is the machine-less agent. `app: session` normalizes away. Operators add apps in the platform config (`apps`). An app the node does not offer is `unsupported`; a binding the app's `machine` forbids is `400`.
- An existing agent's `prompt` and `app` cannot change once the fleet is prepared (`unsupported`): its journal holds them. Add a new agent (resize `addAgents: [{id, vm, prompt?, app?}]`). A clone keeps its source's `prompt` and `app`.
- A node without capability `agent_apps` refuses `prompt` and `app` (`unsupported`). Pricing: an agent without a VM is 1 standard unit, whatever its app or prompt (spec/tests/standard_units_vectors.json).

Fleet-local overrides (capability `custom_apps`) are inline in the same manifest:

```yaml
spec:
  apps:
    session:
      entry: Main
      code: |
        import { SessionAgent } from "@affordance/multiplet/session.tsx";
        export function Main(props) {
          return SessionAgent({...props, task: "My application. " + props.task});
        }
```

`apps` maps names to `{code, entry?, machine?, props?, files?}`. `code` is literal
TSX, `entry` defaults to `Main`, and `machine` defaults to `optional` (`required`
and `none` have the same meaning as registered apps). `props` supplies application
configuration; the platform retains the actual `id`, `n_agents`, and `home_vm`.
Optional `files` maps relative `.tsx`/`.tss` paths to inline source strings for
helpers. Side-effect imports can reference these files (`import "./helper.tsx";`)
or the pinned standard library (`import "@affordance/lib/tool.tsx";`). Imports
outside those two trees are rejected.

An override named `session` replaces the default application for this fleet.
Other names are selected with the existing agent/agentGroup `app` field. The
manifest itself contains every source byte; no archive upload, separate app
registration, or image rebuild is needed. The node snapshots the source beside
the fleet's pinned runtime. Overrides do not alter node defaults, other fleets,
or an existing fleet's code; changing code requires a new fleet. State and events
use the ordinary Affordance journal and resume mechanism. See
`node/examples/spatial-inline.yaml` for a complete inline world/agent example.

App configuration (capability `app_config`): `apps.<name>.config` configures an
app without supplying source. An entry without `code` names an app the node
offers and holds only `config`; an inline entry may carry `config` too. Empty
configs normalize away. A `config` for an app the node does not offer is
`unsupported`. Config, like `spec.network`, cannot change once the fleet is
prepared (`unsupported`). The built-in `session` app takes:

```yaml
spec:
  network: {peerNetwork: false, messaging: true}
  apps:
    session:
      config:
        fold: {c_hi: 120000, c_lo: 32000, min_freed: 24000, cooldown: 4000, keep_recent: 3}
        channels:
          fullFleetChannel: false
          allow: [list]
          groups: [{name: team, size: 8}]
```

- `fold` (optional; every key optional): context-fold thresholds in the model's
  tokenizer tokens. While a prompt passes `c_hi` (1024..4194304; or 75% of the
  model's window, if lower), take one fold step per turn: shorten long tool
  outputs, then drop old reasoning, then summarize everything before the last
  `keep_recent` (1..64) turns. Summarize only if that frees `min_freed` (below
  `c_hi`); after a summary that is skipped or fails, wait `cooldown` more tokens
  (at most `c_hi`). `c_lo` (256..; below `c_hi`) is still accepted and validated,
  but it no longer steers folding. Precedence, per
  key: this `fold` > the `fold` of the node's `models` entry > the session app's defaults
  (64000/24000/16000/4000/3). The merged values must keep `c_lo` and `min_freed`
  below `c_hi`; a fleet that breaks that against its model fails its start
  before any VM or agent starts. Only the keys given are stored.
- `channels` (optional): as above. Stored only when it differs from the defaults.

Another app's `config` is any object, passed to that app as its `config` prop.

`GET /node/v1/capacity` returns admission headroom in the units a spec requests (`memory_mib`, `cpu`, `vms`, `network_slots`), plus `queue_depth` and `disk` (see Disk quotas). It is for placement by the control plane only. Customers never see it.

Shared model servers (`nodecore/src/model_grants.rs`). For an external control plane only. `GET /node/v1/admission` returns `{at, endpoints: [{url, demand: {agents, running, starting, queued}, fixed: {admission, cacheShare}, grant, in_effect: {admission, cacheShare}}]}`, one entry per managed SGLang endpoint the node's models name: `demand.agents` is the agents of its live fleets there, of starts holding a model cache reservation and of fleets queued or building to start there; `fixed` the model's `admission` and `cache.share`; `grant` the control plane's grant as in effect now (`{server, url, admission, cacheShare, state: granted|decaying|floor, age_s, seq, granted, floor, total}`), or null; `in_effect` what the endpoint's fleets share now (the grant, else `fixed`). `POST /node/v1/admission {grants: [{server, url, admission, cacheShare, floor: {admission, cacheShare}, total: {admission, cacheShare}, seq, issued_at, hold_s, half_life_s}]}` stores the grants (a lower `seq` than the one stored is ignored; an endpoint the node does not use is `400`) and answers as GET. A grant replaces the model's `admission` and `cache.share` for that endpoint: it is held `hold_s` after `issued_at` (or arrival, whichever is earlier plus 5 s), then decays toward `floor` (the excess halves every `half_life_s`). The control plane refreshes it every few seconds.

### Fleets
- `POST /node/v1/fleets`: `{request_id, fleet_id, spec, lifetime_s?, funded_seconds?, placement?}`. Create-only, from a validated spec (a fleet file without `metadata.name`: the normalized internal form an external control plane sends, or `fleet/v1`, which the node lowers the same way; the node uses `fleet_id`). Finite fleets use `lifetime_s`. Manual fleets omit it; funded manual fleets supply a positive `funded_seconds` initial reservation. Returns `202 {fleet_id, phase, operation_id}`. `placement` (`/info` advertises `placement_fencing: 1`): the control plane's placement epoch. The fleet is held (a `placement` constraint, owner `control-plane`) and never starts until `POST /node/v1/fleets/{id}/placement {placement}` confirms that epoch; a create with a newer epoch for a fleet held unconfirmed here takes it over (the fleet placed here again); any other create of an existing fleet is 409. Fleet views carry `placement: {epoch, confirmed}`.
- `POST /node/v1/fleets/{id}/placement`: `{placement}` confirms the placement the control plane created: the hold is lifted and the fleet starts. Any other epoch is 409 `conflict` (stale: the fleet is not this node's). Idempotent. This trusted node operation is not a public customer endpoint.
- `POST /node/v1/fleets/{id}/withdraw`: `{request_id}` withdraws a create (its `request_id`) before the caller places the fleet elsewhere. `{state: "withdrawn"}` leaves a tombstone: a later create with that `request_id` is refused 409 `withdrawn`. `{state: "applied"}` means this node has the fleet. 409 `applying`: the create is being applied; ask again. It never deletes a fleet. With `placement` (additive), `applied` means the node holds the fleet at that epoch; a copy held at another one is not it, and that create is tombstoned. `release: true` (with `placement`) also ends a copy held here unconfirmed, which never started: `{state: "released"}`; a confirmed fleet is never released (`applied`). This trusted node operation is not a public customer endpoint.
- `POST /node/v1/fleets/{id}/funding`: `{request_id, ceiling_seconds}` renews a funded manual fleet's cumulative active-time ceiling idempotently. It does not resume a stopped fleet; it lifts the funding brake that reaching the previous ceiling caused (the fleet stays `running`, phase `queued`, `waiting_for: "funding"`, until it is renewed). The node never stops a fleet for funding: the caller sends `stop {reason: credits}` when funding is spent. A ceiling can decrease only while stopped, when a fresh reservation replaces unused time. Views expose `funding: {ceiling_seconds, remaining_seconds}` and `/info` advertises `funding_leases: true`. This trusted node operation is not a public customer endpoint.
- `GET /node/v1/fleets?cursor=&limit=` (limit ≤ 100): fleet summaries: every fleet on the node, including fleets submitted to it directly. `GET /node/v1/fleets?ids=<id>,<id>...` (1..100 fleet ids, not combined with `cursor` or `limit`): the summaries of those fleets in the order named, a fleet the node does not have left out, `next_cursor` null: the control plane reads a page of its fleet list in one request. A summary carries `models` (the names of the models its agents use), `secrets` (the names, never the values, of the secrets its endpoints use, sorted, from its stored spec: what a resume after a release must give the node again; see Secrets), `name` for an operator-named fleet, and `archive` (`state`, `started_at`, `finished_at`, `totals` with `calls`, `cost_microdollars`, `output_tokens`) once a stop was archived; a pack that failed and will be tried again has `state: retrying`, `error` (a fixed sentence, `the archive of this stop could not be packed; the node packs it again later`: the cause, which can name host paths, is in the node's log), `attempts` and `retry_at`; one that gave up (every retry failed) has `state: failed`, the same `error`, `attempts`, `gave_up: true`, `gave_up_runs` (packs of this fleet in a row that gave up) and `retry_at`, when the node packs it again, in one attempt, after every other fleet waiting for a pack (a backoff that doubles with each run that gave up, at most 24 h) (a pack whose supervisor died, e.g. in a reboot, is `failed` without `gave_up`; the next stop packs again); a pack cancelled because the fleet started before it began is `state: cancelled`; and `totals.unreadable` counts entries a saved pack had to leave out (the archive manifest lists them).
  The control plane requests `view=console` with the same cursor and limit for its operator fleet index. Each row contains the identity, lifecycle, model names, counts, lifetime, activity, archive and error fields used by that index. The node reads current lifecycle and archive state on each refresh. Spec counts and model names can be reused for the same fleet UID and generation.
- `GET /node/v1/fleets/{fleet_id}` returns:
```json
{"fleet_id": "...", "state": "running|stopped",
 "phase": "queued|building|starting|running|degraded|stopping|stopped",
 "resumable": true, "stop": {"reason": "requested", "at": "...", "by": "customer", "error": "..."},
 "not_resumable": {"reason": "lifetime_spent", "message": "..."}, "waiting_for": "room|maintenance|funding",
 "generation": 3, "observed_generation": 3, "created_at": "...", "active_seconds": 1234.5, "lifetime_s": 14400,
 "agents": 256, "vms": 256, "harness": "installed", "error": null, "timings": {"last_build": {...}, "last_start": {...}, "last_stop": {...}}}
```
  `state` and `phase` are words of `spec::phases` (below, "Phases"). `stop` is present while the fleet is `stopping` or `stopped`: its `reason` (one of `STOP_REASONS`), when it was asked for, `by` (`customer`, `operator`, `node`, `edge`) when known and `error`, a readable reason, for a stop the node made because something failed. The view's `error` is the fleet's current note: while an operation of the fleet that failed waits to be tried again it is that failure, `<class>: <kind> attempt <n> failed; trying again in <s> s: <reason>` (the whole error is in the operation's record, `operations`). `resumable` says whether `resume` can continue a stopped fleet (false while it runs); a stopped fleet that cannot be resumed carries `not_resumable: {reason, message}` (one of `NOT_RESUMABLE`). `waiting_for` is present while a `running` fleet is `queued` for a known cause: `room` (admission), `maintenance` (the node's maintenance drain) or `funding` (its funded ceiling is reached until the funding is renewed).
  Each timing is `{status, started_at, total_seconds, elapsed_seconds, phases: [{name, seconds}]}`. A start retried after a failed attempt keeps one record from its first attempt, with an `earlier_attempts` phase; `last_build` (additive) times the image reuse, setup and publish of the fleet's build.
  `timings.stages` is when the fleet reached each stage of its last start: `submitted` (accepted here), `built`, `admitted` (reserved; its boot began), `booted` (start acknowledged) and `first_model_call` (the earliest request dispatch captured in this start, which can precede the boot acknowledgment), each `{at, since_submitted_s}`; only stages reached so far are present, and a resume starts a new cycle from `admitted`. Each stage is also a `fleet.stage` event `{stage, since_submitted_s, previous?, since_previous_s?}` (`booted` adds `reclaim_wait_s` when the start waited in the host for other fleets' memory to come back before its reservation), with `slow: true, budget_s` when `booted` came over 120 s after `admitted` or `first_model_call` over 60 s after `booted` (also logged as `slow-path:`).
  `startup_seconds` and `remaining_seconds`: a finite lifetime counts from when the fleet runs. Time metered while it started with no agent at work yet (booting, failed start attempts), `startup_seconds` (at most 3,600 s), is added to the lifetime; `remaining_seconds` is what is left of it.
  **Boot is not billed.** `active_seconds` and `usage` (`agent_seconds`, `unit_seconds`, `unit_ticks`) report billed usage: the host meter less everything metered before the start cycle's first agent was at work, and less every start that never completed (failed, stalled, or stopped before its acknowledgment: its agent time while starting is held back until the start is acknowledged and is never billed otherwise, nor is its teardown). The counters only grow. Funding bounds billed seconds, so the unbilled seconds extend the funded ceiling. The billed counter is derived from the [effects log](../docs/effects-log.md). Slow boots stay visible as `fleet.stage` events with `slow: true`. **A stop's drain is not billed.** From the moment a stop is asked for (the owner's stop, a release's maintenance drain, a constraint such as a spent allowance, a full overhead budget or a failed recovery) the agents' time is Multiplet's: the stop's checkpoint drain (up to 180 s) and the harness exit are never billed. A stop withdrawn before it reached the fleet (a resume while it still runs) is billed again from the withdrawal. Image builds a launch starts are Multiplet's too (they run under the build's own meter, never the fleet's; `timings.last_build`, stage `built`).
- `POST /node/v1/validate`: `{spec, lifetime_s?, assets?: {sha256: base64}}` → `200 {valid, errors: [str], warnings: [str], demand?}`. `demand` is `{cpu, memory_mib, vms}`: what admission would reserve for the fleet on this node, per-VM and harness overheads included, in the units of `GET /capacity`; present whenever the spec parses. The control plane's queue places by it. Runs everything create would check, with no side effects (no database writes, no asset-store writes, no build):
  - the spec normalization, limits and driver-capability checks of `POST /fleets` (no `fleet_id` is needed; `lifetime_s`, when given, replaces `spec.lifetime.seconds` as on create);
  - sha256 verification of every provided asset;
  - `image:` references that are neither built nor pending.

  Problems with the spec or assets are `200 {valid: false}`; only a malformed request (unknown fields, `assets` not an object, bad `lifetime_s`) is `400`. A referenced asset that is neither provided nor already on the node is a warning, not an error: callers usually send assets with the launch. Provided assets the spec does not reference are warnings. The body cap is the node link's 16 MiB (assets as base64, plus the spec); bigger assets are a bulk transfer. An older node answers `404 not_found` for this path.
- `POST /node/v1/fleets/{fleet_id}/operations`: `{request_id, op, args}` → `202 {operation_id, status}`.

| op | args | notes |
|---|---|---|
| `stop` | `{reason?: requested\|operator\|credits}` | agents drain at their next turn boundary within a bounded wait, the VMs stop, disks and the run folder are kept, the network lease is released, the run is archived and copied to object storage, and the node's copy is released after `storage.cold.releaseHours`. The default reason is `requested` (a caller sets `operator` for an operator or `credits` for a funding stop). A queued or building fleet is stopped at once, its request kept. Stopping a stopped fleet keeps its reason. Requests with `args.mode` receive `400` |
| `resume` | `{}` | continues a stopped fleet whose run is still on its node: its evicted seeds and images pulled again, then built, queued and started as any start. Refused `409 not_resumable` with `details.reason` (`lifetime_spent`: extend first; `runtime_incompatible`; `dataset_deleted`; `run_deleted`; `run_archived`: the node released its files, and its saved run is mounted into a new fleet as a dataset; `not_this_authority`). Resuming a running fleet changes nothing |
| `extend` | `{seconds}` | adds funded runtime |
| `message` | `{targets?: [agent_id], text, reply_id?}` | omitted targets = broadcast. Every message is a request in the fleet outbox (below) whose id is `reply_id` (the control plane sends the caller's request_id) or else this `request_id`; agents get it with the text and answer with `publish(reply_to=<id>)`. Delivered at once, not on the next reconciler tick. Concurrent messages are accepted together: the node API's message intake records everything queued in one transaction, its outbox requests in one append, and one WAL fsync (group commit) before any `202`; one delivery worker per node sends each fleet's pending messages to the driver as one operation `messages` (capability `message_batch`; a single message, or a driver without it, goes one by one); a failed fsync is `503 unavailable`, so nothing acknowledged is lost to a crash. Its projection and publication are left to delivery and the reconciler |
| `restart_harness` | `{}` | |
| `retry` | `{operation_id?: controller_operation_id}` | Only for a `degraded` fleet: retry the selected failed VM recovery (`recover`), or the latest one if omitted; anything else is `409 conflict` (`resume` continues a stopped fleet). Recovery details supply these IDs. |

An unknown op is `400`, including the retired `resize` and `clone` (a running fleet is not resized or cloned; a lifetime change through `extend` applies with its agents running).

- `GET /node/v1/fleets/{fleet_id}/operations/{request_id}`: `{status: pending|running|done|failed, result, error}`.

Exhausted runtime recovery leaves healthy peers running. Such fleets report `phase: degraded`, `lifecycle_phase: running` and `recovery: {status: degraded|recovering, failed_vms, retry_operations, components}`. Each component includes its kind, VM if applicable, failed operation ID, attempts and error. VM views report `state: failed|recovering` with matching recovery details. Automatic recovery stops after three attempts; repeated observations do not reset this budget. Other VM failures can still recover while open VM gates remain excluded. Explicit retry enables only the selected operation's components. If intent has changed since the frozen failed recovery, retry creates a new operation against the current revision instead of restoring old membership. Stop/resume and controller restart preserve VM recovery gates. A fleet whose runtime (harness) or egress proxy cannot be recovered does not run without it: its recovery latches the `recovery-failed` constraint (owner `recovery`, cause `recovery_exhausted`, a readable `reason`), so the fleet stops (stop reason `recovery_failed`) and is not billed from the stop's request; a start while that gate is open is refused before anything boots. The owner's `resume` clears it and re-arms one bounded recovery cycle for the runtime and the proxy (their failed recovery operation is superseded); a failure after it stops the fleet again. A fresh process plus this incarnation's ready proof can also close a stale VM failure. Running lifetime and reservation accounting continue while peers work; resources are released by acknowledged removal or a stop. A retry does not silently resize the fleet or change pricing.
- `GET /node/v1/fleets/{fleet_id}/build-log?image=&tail_bytes=` (`tail_bytes` ≤ 1 MiB, default 65536): the image builds of the fleet's images: `{fleet_id, items: [{image, tag, status: queued|building|built|failed|evicted|null, error, setup, log, log_size, truncated, failures, submitted_by, built_at}]}`. `log` is the tail of the setup script's output with progress rows (curl/apt bars) removed; `failures` lists each failed attempt's reason. A build is shared by content tag, so the log is that of the build of identical inputs; `submitted_by` is whom its latest attempt ran for (a fleet name, or `request:<request_id>` for `POST /builds`) and `built_at` when the image was stored. The control plane shows log and reasons only to that attempt's org. Fleet-scoped text (`error`, `timings.last_build.error`, the build-failed constraint, operation and event errors) carries a shared build's readable reason only when the attempt ran for that fleet; any other fleet sees `<class>: the shared image build for these inputs failed`. `GET /builds/{tag}` and `POST /builds` include `submitted_by` too. `image` not in the fleet is `404`.
- **Errors are readable reasons.** A fleet's `error`, an operation's `error`, `timings.last_build.error`, a `build-failed` constraint's `reason` and an event body's `error` are one line with a class prefix: `capacity:`, `infrastructure:` (an internal VM command timeout, a busy node database, a build VM that died), `network:` (a reset or failed download), `storage:` (disk quota full, or an image build past its disk bound), `memory:` (a VM that cannot boot in its memory: it stalled at its own limit or was killed for memory during boot; the reason names its `memoryMiB` and `memoryLimitMiB` and the guarantee that would hold its ceiling), `setup script failed: <last output line>`, or the plain message. They never carry host paths, key paths, argv or progress output. An image build waiting for placement capacity is checked again every 30 s without spending its build retry budget. Other capacity, infrastructure and network faults are retried automatically (a build up to 5 times for capacity or 3 times for infrastructure and network, with exponential backoff starting at 30 s; a fleet operation up to 6 attempts); a `memory:` failure is not (one attempt: the same shape fails the same way), and when the start's other VMs run, that VM is held out by its recovery gate while its peers run; `timings.last_build` carries `attempts` and `retrying`. A failed fleet always has an `error`. `retry` right after a build failure is accepted: it retries the failed build step, or queues the failed image build again (as `resume` does).
- `GET /node/v1/fleets/{fleet_id}/events?after=<seq>&limit=` (≤ 500): append-only event log. Burst memory events (body: `vm`, `guarantee_mib`, `limit_mib`, `resident_mib`, balloon target/actual, `agents`, host `available_mib`, and a per-fleet ledger `seq`): `vm.memory_reclaimed` (a reclaim's balloon landed: `balloon_before_mib`, `reclaimed_mib`, `effect_s`, `message_id`, `message` when it took memory the guest was using), `vm.preempted` (the VM did not give memory back in time and was restarted at its guarantee: `restart: {stop_s, boot_to_ready_s, total_s, sync_confirmed}`, `preemptions`, `burst_held` (it stays at its guarantee from now on), `message_id`), `vm.preempt_failed`, `vm.memory_returned` (lent up to its limit: the VM may use its whole limit), `vm.memory_reclaim_error`, `vm.guest_out_of_memory` (the guest's own OOM killer stopped a process: `oom_kills`, `cause` `reclaim` (the node was taking memory back), `ceiling` (it used its whole limit), `held` (the node could not lend more, or the VM is held at its guarantee), `guarantee` (it used its whole guarantee) or `grant` (it outgrew what it had been lent), `grant_mib`, `guest_total_mib`, `guest_available_mib`, `message_id`), and `vm.out_of_memory` (the kernel killed the VM: `limit` is the cgroup whose limit fired, `vm` (its own), `fleet`, `domain`, `pool` (all VMs), `service` or `slice` (Multiplet's), `host` (no Multiplet limit fired: the host ran out, memory used outside Multiplet included) or `above` (a limit above the VM, not known which); `limit_group`, `detail`). Runs saved by earlier releases may also hold `vm.memory_squeeze_started`, `vm.memory_squeeze_failed`, `vm.guest_oom_triggered` and `vm.memory_unreclaimable`. Messages quote the guest's own memory figures and what the node ran short of.

### Observability (per fleet; customer-safe)
`GET /node/v1/fleets/{fleet_id}/metrics?window_s=300` returns:
```json
{"at": "...", "agents": {"model": 120, "queued_for_model": 4, "tool": 30, "waiting": 90, "folding": null, "stopped": 0, "failed": 0},
 "model": {"output_tokens_per_s": 812.0, "requests": 3410, "ttft_p50_s": 0.2, "latency_p95_s": 40.1, "admitted_immediately_pct": 97.5},
 "vms": {"allocated": {"memory_mib": 262144, "cpu": 64}, "used": {"memory_mib_p50": 41000, "memory_mib_max": 88000, "cpu_p50": 9.5, "cpu_max": 31.0}},
 "tools": {"shell": {"calls": 900, "p95_s": 12.0, "timeouts": 3}, "send_message": {"calls": 40}}}
```
`vms.used` against `vms.allocated` is the utilization-versus-allocation signal. `vms.memory` is `{guarantee_mib, limit_mib, preemptible_vms, ballooned_mib, preemptions, reclaims}`: summed memoryMiB guarantees, summed memoryLimitMiB (equal to the guarantee for VMs without one), how many VMs opted into burst RAM, the balloon currently inflated in them, and the fleet's tier-3 preemptions and tier-1/2 reclaims so far. `vms.allocated.memory_mib` stays the guarantee.

`vms.utilization` (additive) sets what each VM reserved against what it used, from the host's VM cgroups. It is null when there are no samples (a fleet that never ran):
```json
{"as_of": "2026-01-15T18:00:00Z", "stale": false, "window_s": 300, "sample_interval_s": 15, "vms_measured": 64, "under_pct": 20,
 "cpu": {"vcpu": 64, "quota": 64.0, "limit": 64.0, "used_mean": 5.9,
         "per_vm_p95": {"p50": 0.09, "p95": 0.14, "max": 0.31}, "per_vm_p95_pct_of_quota": {"p50": 9.0, "p95": 14.0, "max": 31.0},
         "vms_under_20pct": 61, "vms_throttled": 0, "throttled_s": 0.0},
 "memory": {"guarantee_mib": 262144, "limit_mib": 262144, "resident_mib": 40960.0,
            "per_vm_p95_mib": {"p50": 610.0, "p95": 820.0, "max": 1490.0}, "per_vm_p95_pct_of_guarantee": {"p50": 14.9, "p95": 20.0, "max": 36.4},
            "vms_under_20pct": 58},
 "hints": [{"resource": "cpu", "field": "cpuQuota", "vms": 64, "current": 1.0, "p95": 0.12, "suggested": 0.25, "text": "cpuQuota 1.0, p95 0.12: consider 0.25"},
           {"resource": "memory", "field": "memoryMiB", "vms": 64, "current": 4096, "max_mib": 1490.0, "suggested": 2048, "text": "memoryMiB 4096, peak resident 1490 MiB: consider 2048"}]}
```
- The window is the last `window_s` before the newest sample (`as_of`), not before now, so a stopped fleet keeps its last figures; `stale` is true when the newest sample is over 60 s old. The store keeps 30-60 minutes, so `window_s` is the span actually covered.
- `cpu.quota`, `cpu.limit` and `cpu.vcpu` sum cpuQuota, cpuLimit (default vcpu) and vcpu. `memory.guarantee_mib` and `memory.limit_mib` sum memoryMiB and memoryLimitMiB. `cpu.used_mean` is the summed mean cores used and `memory.resident_mib` the summed latest resident memory.
- `per_vm_*` is the spread across VMs (p50, p95, max) of each VM's own p95 over the window: CPU in cores and as a percent of its cpuQuota, memory in MiB and as a percent of its memoryMiB.
- `vms_under_20pct` counts VMs whose p95 is under 20% of their cpuQuota (CPU) or memoryMiB guarantee (memory). `vms_throttled` counts VMs held at cpu.max (their cpuLimit) in at least 10% of CPU periods; `throttled_s` is the total throttled time.
- `hints` are advisory; nothing is resized. There is one hint per reservation shape (the VMs sharing a cpuQuota/cpuLimit/vcpu, or a memoryMiB/memoryLimitMiB). Each has `resource`, `field`, `vms`, `current`, `suggested` (null when only the direction is known) and `text`. CPU: the p95 over all of the shape's 15 s intervals, with 25% headroom rounded up to 0.25 cores. A reservation at least 4/3 of that gets a lower `suggested`; a p95 above the reservation gets a higher one, capped at cpuLimit; throttling in 10% or more of periods says to raise cpuLimit, or vcpu and cpuLimit. Memory: the highest resident memory of any of the shape's VMs, with 25% headroom rounded up to 256 MiB. A guarantee at least 4/3 of that gets a lower `suggested`; guest available memory under 5% of the limit (balloon VMs only) says to add memory.
- Resident memory is the VM cgroup's anon + shmem + unreclaimable kernel memory (the reclaimer's basis), so it includes the VMM's own overhead. It also counts every guest page the guest has touched, its page cache included. It is an upper bound on what the guest needs: a guest that once read a large file keeps showing that memory. Guest available memory (balloon VMs, `memoryLimitMiB` above `memoryMiB`) is the guest's own view.

Nothing here exposes host-wide or other-fleet data: no SGLang server internals, no host inventory.

### Data views (per fleet; read-only; bounded)
- `GET /node/v1/fleets/{fleet_id}/agents?cursor=&limit=` (≤ 100): `[{agent_id, vm, app, model, state, current_tool, last_turn_at, turns, prompt_tokens}]` (`app` and `model`, the agent's model; `vm` null: no VM).
- `GET /node/v1/fleets/{fleet_id}/agents/{agent_id}/transcript?tail_bytes=` (≤ 65536, default 32768): the most recent turns as structured JSON (role, text, tool call/result, truncated flag). Raw request captures and egress logs are never served.
- `GET /node/v1/fleets/{fleet_id}/vms?cursor=&limit=&window_s=` (≤ 100; `window_s` 10-86400, default 300): `[{vm_id, image, state, memory_mib, cpu, vcpu, agents, used: {memory_mib, cpu}}]`. `cpu` is the reserved CPU time (cpuQuota, default vcpu); `vcpu` is the guest vCPU count. `memory` is `{guarantee_mib, limit_mib, preemptible, used_mib, ballooned_mib, preemptions, reclaims}`; `memory_mib` stays the guarantee. A VM being restarted by a tier-3 preemption reports `state: "preempting"`. `utilization` is that VM's reserved against used over `window_s`, or null without samples:
  `{window_s, intervals, cpu: {vcpu, quota, limit, used_1m, used_5m, mean, p50, p95, max, p95_pct_of_quota, throttled_s, throttled_pct}, memory: {guarantee_mib, limit_mib, resident_mib, p50, p95, max, p95_pct_of_guarantee, guest_available_mib, guest_available_min_mib}, under_20pct: {cpu, memory}}`.
  CPU figures are cores. `used_1m` and `used_5m` are mean rates over the last 1 and 5 minutes before the newest sample, and `mean` over the window. `p50`/`p95`/`max` are taken over the 15 s intervals. `throttled_pct` is the share of CPU periods held at cpu.max (cpuLimit). Memory figures are MiB of resident memory, as in metrics. `guest_available_mib` is null for VMs without a balloon.
- **Fleet outbox (capability `outbox`).** An append-only log per fleet, `<run>/outbox/log.jsonl` (see [run versions](../../spec/DATASETS.md#run-versions)). Session agents append through the `publish` tool (on by default; `spec.tools.publish: false` removes it), which the harness runs as the command machine `outbox` (`outbox_post`): the runtime stamps the author, so an entry's `agent` is never the agent's own claim, and the same (agent, task) posts once across a harness crash. Entry: `{seq, at, agent, kind, reply_to, text, data, files}`: `seq` 1, 2, 3, ...; `kind` `[a-z][a-z0-9_.-]{0,31}` (`request` is the operator's); `text` ≤ 4000 characters; `data` JSON ≤ 16 KiB; `files` ≤ 32 paths, each normalized and in a writable volume (a relative path is in the fleet's default volume; the executor is given the writable volumes' mounts, default first). Each `message` adds `{agent: "operator", kind: "request", request_id, text, data: {targets}}`. Limits: an agent posts 60 at once, then 1 per second (`rate_limited`, `retry_after_s`); past 500,000 entries or 256 MiB the fleet's posts are refused (`outbox_full`) and the log is never truncated.
- `GET /node/v1/fleets/{fleet_id}/outbox?after=&limit=&agent=&kind=&reply_to=&wait_s=`: `{items, next_after, head}`, oldest first; `limit` ≤ 1000 (default 100); `agent` and `kind` comma-separated (≤ 64 each); pass `next_after` back as `after` (it moves past entries a filter skipped). `wait_s` (0-20) holds the request until a matching entry lands (long poll; polled every 50 ms, config key `viewer.outbox_poll_s`); at most 8 long polls wait at once per node, the rest answer at once.
- `GET /node/v1/fleets/{fleet_id}/outbox/requests/{request_id}?limit=`: who has answered a request: `{request_id, request, targets, answered, answered_by_others, pending (≤ limit ids, default 1000), pending_truncated, replies, first_reply_at, last_reply_seq, head}`; `404` for an id with no request entry.
- `GET /node/v1/fleets/{fleet_id}/files?volume=<name>&path=<dir>` lists one directory of one of the fleet's writable volumes (≤ 1000 entries; `truncated` flag): `[{name, type: file|dir|symlink|other, size, mtime}]`. `volume` defaults to the fleet's default volume, its first writable one in name order (`shared` under the fleet-file defaults); a read-only volume is `409 dataset` with `details.digest`, the dataset version it mounts, which the control plane lists and reads (an export of one is `400`: it is that version already), an unknown one `404`, and so is a fleet with no writable volume. `path` is relative to the volume; a private volume's (`scope: vm`) files are `vms/<vm-id>/...`. A stopped fleet whose run data was released to object storage ("Cold storage") has no files on the node: `files`, `files/content` and an export of a volume answer `409 archived` with `details.archive`, the stop whose run version `fleet-<id>.run-<n>` holds them; an external control plane lists and reads them from the stored run version.
- `GET /node/v1/fleets/{fleet_id}/files/content?volume=&path=&offset=&length=` (length ≤ 1 MiB): raw bytes as `application/octet-stream`, with `X-Multiplet-File-Size`; `volume` as for `files`. Paths are resolved component by component with `O_NOFOLLOW` from the volume's directory `volumes/<name>/`, by the host service, which passes the open file back (see Reading guest files). Symlinks, devices and anything outside it are refused with `400`.

### Run views (per fleet; operator; read-only; bounded)
The run viewer's data API (`crates/viewer`, the same API `multiplet view` serves under `/api/`) over a fleet's run, so a control plane can show any fleet without a viewer process per run. `GET /info` advertises `run_views: 1` (and `hostname`, the node's host name); an older node answers `404 not_found`.

- `GET /node/v1/fleets/{fleet_id}/view` returns the fleet's *sources*:
```json
{"fleet_id": "...", "default": "live|<n>", "running": true,
 "sources": [{"source": "live", "kind": "run_folder", "running": true, "best_metric": null},
             {"source": "1", "kind": "archive", "state": "saved|incomplete|packing|failed", "agents": 64, "models": ["default"],
              "run": {"name", "created", "first_call", "last_call", "active_seconds", "phase_at_pack"},
              "totals": {"calls", "input_tokens", "output_tokens", "cost_microdollars", "entries", "stored_bytes"},
              "best_metric": {"name": "mean_gap_pct", "value": 1.0017, "unit": "%", "better": "lower", "agent": "agent-0007", "records": 134}}]}
```
  `live` is the fleet's run folder, tailed in memory by the viewer; a stopped fleet's folder can still be read this way, frozen. `1`, `2`, ... are the run versions of each stop (`<archive root>/<fleet>/<n>`, `crates/hostmisc/src/archive_job.rs`; spec/DATASETS.md "Run versions"); `saved` once `manifest.json` is written. The last stop's pack is listed while it runs (`state: packing`) and after it failed (`state: failed`, `error` a fixed sentence: the cause, which can name host paths, is in the node's log); neither can be opened. `default` is `live` while the fleet is not `stopped`, else the newest saved archive (else `live`). `best_metric` is the best value of the run's most-reported self-reported metric with a direction (`multiplet-metrics/v1`); for `live` only while that run is already open.
- `GET /node/v1/fleets/{fleet_id}/view/{source}/api/{name}?...`: `source` is `default`, `live` or an archive number; `name` and the query are the viewer API's (`map/summary`, `map/texture`, `map/tiles`, `map/lines` (every direct message as a line, `since` a cursor), `map/window`, `map/agent`, `map/matrix`, `map/messages`, `map/transcript`, `live`, `metrics`, `metrics/series`, `metrics/recent`, `ls`, `file`, `search`; unknown query parameters are `400`). Answers are the viewer's own: JSON or bytes with its headers (`X-Level`, `X-Bins`, `X-Agents`, `X-Size`, `X-Truncated`, `Content-Disposition`), gzip-compressed when the request accepts it; its errors are `{"error": "<message>"}`. A missing source, or one that cannot be opened (`the run cannot be opened on this node`; the cause is in the node's log), is the node's `404 not_found`. At most 32 `live?wait=` polls wait at once on a node (a quarter of its link workers); past that a poll is answered at once, as with `wait=0`, and the page asks again.
- A live run answers `map/summary` and `live` at once from what its tailing thread last published (the summary at most a few seconds behind while it is read), never waiting for the run to be read: while a run folder is opened for the first time (every capture read once; a minute or more for hundreds of agents on a busy host) the summary carries `live.catching_up` (`{done, total, stage}`: `stage` `calls`, captures read, then `journals`, agents whose journals are read) and fills in as it goes. Until the folder's first listing is done, any request of that source is `503` `{"error": "...", "retry_after": 3}` with `Retry-After: 3`; ask again.
- Bounded: at most 6 run folders are tailed and 16 archives held open, least recently used first; an archive idle for 10 minutes is closed, a tailed run folder idle for 30 minutes (one nobody has read for 2 minutes is tailed every 15 s). A live poll waits at most 25 s; previews are 2 MiB; a whole-file download (`file?full=1`) over 64 MiB is `413`.
- Inside the run only: archive paths are entries of the run version, never under `keys/` or `images/`; run-folder paths refuse `..`, any symlinked directory on the way, `keys/`, `images/` and VM disks, and files are opened `O_NOFOLLOW` (a symlink is described, never followed). Agent-written content is served as data (text as `text/plain`).

### Images
Images are content-addressed: the tag is `img-sha256-` + sha256 of the base, the setup.sh digest, the node's build config and platform digests, and the build's seeds when there is a setup that can read them. A build's seeds are the seeded volumes of the fleet (writable or read-only) whose mount the setup names: the build VM mounts each of them read-only at its mount, from the node's cache of its dataset version, and sees no other volume. A setup reaches a volume only by naming its mount (the path without its leading `/`: `shared` for `/shared`), so a setup whose bytes never name a seeded volume's mount mounts none and has a seed-free tag: fleets that differ only in their seeds share its one build (a setup not yet on the node is assumed to read every seed). The tag hashes the seeds as `seed`: the version's digest itself when the only seed is the volume `shared` (so a fleet seeding only `shared` keeps the tags it had before other volumes could seed a build), else `{volume: digest}`. The same inputs on the same node give the same tag, built once however many fleets or requests ask for it. A build waits `queued` until each of its versions is in the node's cache, as a fleet does ("Datasets"); a failed pull fails the build.
- `POST /node/v1/builds`: `{request_id, base, setup_sha256, seeds?, sizing?}` → `202 {tag, status, error, queued_at, started_at, finished_at, duration_s, enqueued}`. Enqueues the build, joins one already queued or building, or reuses a built tag; a `failed` tag is queued again (a new attempt). The setup must already be on the node (`PUT /assets`). `seeds` is `{VOLUME: {"digest": SHA256, "mount": "/path"}}`, the fleet's seeded volumes with their dataset versions and mounts (names, mounts and digests are checked as a fleet's volumes are: `400`); those whose mount the setup names are mounted in the build VM and hashed into the tag, the others ignored.
  - `status`: `queued | building | built | failed | evicted`. `evicted`: the tag was built and the node's image store has since evicted it ("Image store" below); `error` then says so. The same request builds it again (`enqueued: true`, a new attempt).
  - `enqueued`: true when this request started a build attempt (a new queue row, or a failed tag queued again); false for a built tag or an attempt already queued or building. Callers bill the build VM to the request that enqueued it. A retry with the same `request_id` returns the stored response.
  - Timings of the tag's latest attempt (ISO-8601 or null): `queued_at` (the attempt was queued), `started_at` (the first poll that found the build VM's job in progress), `finished_at` (built or failed). `duration_s` is the build VM's running time once finished: `finished_at - started_at`, or 0 when the attempt never ran asynchronously; null while unfinished.
- `POST /node/v1/builds/resolve`: `{base, setup_sha256, seeds?}` → `200 {tag, status, ...}`. The tag the request resolves to and its current state, with no side effects: nothing is queued and the assets need not be on the node (a tag answered `built` is held in the image store for an hour, so the fleet created after the answer finds it). `status` is null for a tag the node has never seen.
- `GET /node/v1/builds/{tag}`: the same view without `enqueued`; 404 for a tag the node has never seen.
- **Image store** (`crates/nodecore/src/imagestore.rs`, node/docs/operations.md "Image store", model: `spec/tla/ImageStore.tla`). Built images are a cache with a byte budget (`imageStoreBytes` in platform.json, default 15% of the state filesystem): over it the least recently used are evicted, and an image unused for `imageStoreIdleDays` (default 30) is evicted in any case. Never evicted: an image a fleet that is not stopped references (`ImageKept`), a tag with a build queued or running, a tag answered `built` by `POST /builds` or `POST /builds/resolve` within the last hour (`ReadyKept`; for a built tag those two calls record that hold, and `POST /builds` a use, and nothing else), and an image a `POST /builds` named until it has been unused for `imageStorePrebuiltDays` (default 30). A prepared fleet boots its own copy of its images, so an eviction never changes a fleet that has started, stopped or been released to cold storage; a stopped fleet whose image was evicted pulls or builds it again when it resumes. After an eviction a base+setup fleet builds the image again; a fleet that references the tag by name is refused at create (`409`) and by `POST /validate` with `image reference <tag>: the image was evicted from this node's image store after it went unused; submit the build again to rebuild it`. Events (node-level): `image.evicted {tag, reason: idle|budget, bytes, freed_bytes, last_used}`, `image_store.full {bytes, limit_bytes, images, held_bytes, held_images}`; a rebuild's `build.queued` carries `evicted: true`.
- **Using a built image.** A fleet skips the build of an image whose tag is built, in either of two ways:
  - by reference: `images: {worker: {image: img-sha256-...}}`. Create refuses a tag that is neither built nor pending. The fleet's seeds do not matter.
  - by content: the same `{base, setup: {asset: <setup_sha256>}}` block. It resolves to the same tag only if, for every seeded volume whose mount the setup names, the fleet's seed digest and mount equal the build's `seeds` entry of that volume (both absent also matches); a volume the setup does not name is not part of the tag and any seed of it matches.
  The fleet's events then show `image.reused` with the tag and `cached: true` when the image was built for someone else (a prebuild, or another fleet), never who built it; no build row is added.
- Assets (setup.sh, startup scripts) are referenced by sha256 and are at most 1 GiB. Small ones are uploaded with `PUT /node/v1/assets/{sha256}` (at most the link's 16 MiB; the node accepts up to 64 MiB); larger ones are pulled from object storage (`POST /node/v1/assets/{sha256}/pull`, "Bulk transfers").
- **Seeds** are dataset versions only (`{dataset, digest, source?}`; "Datasets"): a local directory is pushed by the CLI as a version. There are no seed archives.

## Mapping to today's code

The node API is a thin layer over the existing controller (`crates/controller/src/controller/`) and its verbs. `fleet_id` is the controller's internal name for fleets created through this API. Existing operator fleets keep their current names and are listed with `"name"`. The `/v1/commands` operator endpoint (loopback only) stays for the CLI and operator tooling on the node host, and is not part of this contract. It is a local caller: what it accepts depends on the node's lifecycle authority ("Lifecycle authority" below; `403` for a refused verb).

## Lifecycle authority: standalone and managed nodes

This is the boundary between the standalone node and a managed one. Each node has exactly
one authority for fleet lifecycle:

| Mode | Who creates and runs fleets | Local CLI (`multiplet node --state <dir>`) and loopback HTTP API (`POST /v1/commands`, `/cp/v1`) |
|---|---|---|
| `local` (standalone) | the node's operator | every verb |
| `control-plane` (managed) | only the linked control plane, over the node API on its link | read and ops verbs only |

- **The setting** is the node's link state, `<state>/link.json`, and nothing else: no file
  means `local`; a file means `control-plane` (its `lifecycle_authority` field, written by
  `multiplet node join`; a file from before the field counts as `control-plane`). A link
  file naming any other value is invalid and every lifecycle command is refused until it is
  fixed: a linked node cannot be its own authority.
- **One table, one decision.** `crates/nodecore/src/lifecycle_authority.rs` classifies every
  controller verb and node CLI command (`VERBS`, `CLI_ONLY`); `decide()` admits or refuses.
  A verb missing from the table is refused. Callers name themselves: the CLI and the admin
  endpoint are `local` (`Controller.command(..., caller="local")`); the node API over the
  link is `control-plane` (`dialin.request`: a write, any non-GET, needs the
  `control-plane` mode). The node's own calls (reconciler, node API handlers) are not
  checked. The Rust authority tests exercise both modes through the CLI and admin endpoint.
- **Classes.**
  - *read* (any caller, any mode): `list`, `get`, `capabilities`, `capacity`,
    `incidents`, `losses`, `queue`, `events`, `operations`, `summary`, `archives`, `builds`,
    `build-get`, `build-resolve`, `tags`, `overview`, `health`, `inspect`; CLI
    `validate`, `search`.
  - *ops* (any caller, any mode; none starts a fleet or gives one more time or work):
    `hold`, `maintenance`, `maintenance-clear`, `authority-reconcile`, `tick`, `project`,
    `capacity-set`, `inference-sample`, `inference-policy`; CLI `init`,
    `join`, `unlink`, `serve`, `run`, `upload`.
  - *stop* (the authority; on a managed node a local caller too, but only for a fleet
    the control plane did not create): `stop`.
  - *lifecycle* (the authority only): `submit`, `apply`, `fund`,
    `message`, `resume`, `extend`, `restart-harness`, `retry`, `prepare`, `priority`,
    `run-next`, `request`, `build-submit`.
- **Why stop is refused locally for the control plane's fleets.** The control plane owns
  their lifecycle and accounting: a local stop would change a fleet out of band and
  leave the control plane's record out of step with the node. To stop work on a
  managed node, use `hold` (no new starts) or `maintenance` (node-wide, which the control
  plane sees), or stop the fleet through its org's API. A fleet the control plane did
  *not* create has no metering to protect; stopping it can only reduce unmetered work, so
  a local operator may stop it (never resume, extend or message it). A refused `resume`
  is also `not_resumable` with reason `not_this_authority`: a stopped fleet of the other
  authority is never continued by this caller.
- **The decision and its record are one step** (spec/tla/Authority.tla). A *stop* or
  *lifecycle* command is judged and runs until it has recorded what it does holding the
  node's authority lock (`<state>/lifecycle-authority.lock`, shared); `join` and `unlink`
  check the node's fleets and write or move `link.json` holding it exclusively. A move
  waits (up to 120 s, then refuses) for every admitted command to record, so a create
  admitted under the old mode is a fleet the move sees and refuses on, never an unowned
  fleet under the new one. Reads and ops verbs do not take the lock.
- **Which fleets the control plane created**: those with a node API create recorded
  (`node_requests` kind `create`, not withdrawn; `node::handlers::h_create_fleet`).
- **Refusals.** The CLI exits 2 with the message; the admin endpoint answers `403`. On a
  managed node the message names the control plane and the way in: an org's API token,
  `multiplet login <control-plane-url>`, `multiplet run FILE` (or `POST /v1/fleets`).
  The control plane writing to a node whose mode is `local` gets `403 not_authority`.
- **Visibility.** `overview` and the health report carry `lifecycle_authority`:
  `{mode, control_url?, unowned_fleets?}` (`unowned_fleets`: fleets not stopped that the
  control plane did not create, managed nodes only). The control plane flags
  `node.unowned_fleets` for running fleets it has no record of.
- **Moving between modes.**
  - *Standalone to managed:* `multiplet node join CONTROL_URL TOKEN`. `CONTROL_URL` must be
    `https://` (`http://` only to the node's own loopback, for local tests). Refused while any
    fleet on the node is not stopped (the control plane would not own it, nothing would meter
    it, and locally it could then only be stopped): stop them, then join. A rekey
    of a linked node (join again) is not affected.
  - *Managed to standalone:* `multiplet node unlink` (on the node host). Refused while any
    fleet the control plane created is not stopped: stop them through their org's API (hold
    the node at the control plane first so nothing new lands), then unlink. The link file
    is renamed `link.json.unlinked-<UTC time>`, kept for the record. The running service
    keeps its link until it restarts, but from that moment the node refuses the control
    plane's writes. Then restart the node service and revoke the node at the control
    plane. Stopped fleets stay readable in both
    modes.
- **Limits.** This is policy for the supported tools, not a sandbox: whoever owns the
  state directory can edit it. Anything that bypasses it still shows up as
  `fleets.unowned` on the node and `node.unowned_fleets` at the control plane.

## Implementation notes (node daemon)

The node API is implemented in `crates/node/src/handlers/` (routes and handlers) over `crates/node/src/api.rs`.

- **Transport.** `node::api::handle` serves each request the node's link (`crates/nodecore/src/dialin.rs`) receives. The node's local HTTP server (`crates/node/src/api.rs`) listens on a loopback address only and serves `/v1/commands` (admin token, bearer-only) and `/healthz`; it has no `/node/v1` routes. `<state>/link.json` names the control plane once the node joined.
- **Lists** return `{"items": [...], "next_cursor": "<opaque>"|null}`. Events return `{"items": [{seq, at, kind, body}], "next_after": <seq>}`. Default page 50 (events 100). Unknown query parameters are `400` too.
- **Fleet ids.** API fleets use `fleet_id` as the controller's fleet name (`metadata.name` now also accepts a canonical UUID). `spec.metadata.name` must be omitted or equal `fleet_id`. Operator-named fleets are listed with `fleet_id` set to their existing controller `uid` (a UUIDv4) plus `name`, and are addressable by it. Ids must be canonical lowercase UUID strings. Any version is accepted.
- **Phases.** The list of phases and what each means (which hold machines, which are billed, which wait, which are stopped) is `crates/spec/src/phases.rs`, the one list every component reads; `spec/generated/contract.ts` is the same table for browser clients. A node reports the rows whose source is `node` or `both`.
- **Fleet view.** `created_at` and other times are ISO-8601 UTC. The node stores six
  phases (`building`, `queued`, `starting`, `running`, `stopping`, `stopped`) and reports
  them as the table's words (`spec::phases`): a fleet is `stopped` only when
  a stop was requested, by its owner (`requested`), an operator (`operator`), a funding
  stop (`credits`) or the node itself, which records why: `lifetime` (its finite lifetime or
  funded allowance is spent; `resume` is refused `lifetime_spent` until `extend`),
  `build_failed` (an image build failed for good; `resume` builds again), `start_failed`,
  `recovery_failed`, `disk_full` (the `stop` watermark, below) and `runtime_incompatible`
  (the fleet could not be continued on this node's runtime, not even from its files).
  The node's own stops keep their gate (a latched constraint: `build-failed`,
  `recovery-failed`, `runtime-incompatible`) beside the stop; `resume`
  lifts it. A fleet whose machines a passing hold stopped (a maintenance drain, the
  funding brake) is still `running`, phase `queued`, with `waiting_for`. A running fleet
  with VMs failed past recovery is `degraded` (`lifecycle_phase: running`). A failed
  `message` does not stop a fleet.
- **Idempotency.** Table `node_requests` (schema v8) maps `request_id` → (fleet, op kind, sha256 of the canonical JSON body, stored response, target). The check, the effect and the record run under the controller's writer lock. The same id with a different body, fleet or op returns `409 conflict`. A request whose effect raised is not recorded, so the id can be retried. A row left mid-apply by a crash returns `409` rather than repeating the effect. `operation_id` is always the `request_id`. For `message` and `restart_harness`, the `request_id` is also the controller operation's `request_key`. Records are kept indefinitely (≥ 7 days).
- **Operation status** is derived from live state and memoized once terminal. `extend` is `done` at once. `stop` is `done` when the fleet is stopped (also once a later revision moved on), and `failed` when the stop operation it caused (key `stop:<uid>:...:<generation>`, at the target generation or later) is parked as failed. `resume`/`create` are `done` when running at the target generation (a create of a stopped fleet, or a later requested stop, also `done`), and `failed` when their own start operation (key `converge:<uid>:<generation>`) is parked as failed, when the node stopped the fleet (its stop's `error` or reason), or, before its images are built, when a build the fleet needs failed for good. Queued controller operations map `retry`→`pending` and `superseded`→`done`.
- **`stop`** records the stop intent (`stop {reason}` in the intents log, node/docs/intents-log.md) and the reconciler stops the fleet: `stopping` while its VMs stop and its run is checkpointed, then `stopped`; a queued or building fleet is `stopped` at once. A repeated `stop` keeps the recorded reason. A failed stop operation is retried with backoff; it never leaves the fleet running.
- **`resume`** is refused `409 not_resumable` with `details.reason`: `lifetime_spent` (a finite lifetime spent: `extend` first), `runtime_incompatible` (the node stopped it so: not even a from-files start on the current runtime was possible), `dataset_deleted` (a pinned dataset version it is seeded from is gone), `run_deleted` (its saved run is gone and the node released its copy), `run_archived` (the node released its files, `storage.tier: archived`: a fleet resumes only while its run is on its node, and afterwards its saved run is a dataset a new fleet mounts), `not_this_authority`. A resumed fleet's evicted seeds and images are pulled and it builds, queues and starts as any start. A fleet whose saved state was written by a runtime with another contract starts its agents again on the current runtime from its run folder's files and disks (no harness checkpoint); only when that is impossible is it stopped `runtime_incompatible`.
- **Status codes** for error codes: `unsupported` 422, `model_unavailable` 422, `capacity` 503, `unavailable` 503 with `Retry-After` and `details.retry_after_s` (the node's driver cannot be reached, e.g. while it restarts, or the host is busy: a locked database, a timeout, a reset connection; retry later), `provider_failure` 500 (the driver failed a request the node had accepted: a node fault, never `400`), `internal` 500, `internal_address` 500, `not_resumable` (with `details.reason`) and `conflict` 409, wrong method 405 (`bad_request`), non-JSON body 415 (`bad_request`), a body over the node link's 16 MiB 413 (`bulk_transfer_required`).
- **Limits** (`info.limits`) are enforced on create and extend. `builds.sizing` is not supported in v1 (`422 unsupported`). `PUT /assets/{sha256}` takes raw bytes (≤ 64 MiB) and verifies the digest.
- **info.** `commit` and `runtime_sha256` come from the installed release's `build.json` (`multiplet_commit`, `runtime_binary_sha256`) when no source overlay is present. With `sourceOverlay`, `commit` retains the baseline value, while `runtime_sha256` is the overlay's explicitly read binary hash or `null` if unobserved. Additive `software.provenance` identifies the mixed source commit, baseline commit scope/historical runtime hash, recorded observation time and binary/sidecar verification scope. Older overlays lacking a binary observation report an unknown runtime hash; an API request does not rescan the binary. `models` comes from the host driver's `capabilities` receipt (`name` as a fleet writes it, `model` the upstream model id, backend mode; never URLs). `apps` (additive) comes from the same receipt (name, machine, description; never view paths); a driver that predates it offers `session` only. `capabilities` is the driver set filtered to the public names. An additive `backend` field is included.
- **capacity.** `memory_mib`/`cpu`/`vms` are the controller's per-node headroom summed. `network_slots` is the 112-slot lease pool minus unreleased leases. `queue_depth` counts running-intent fleets in building, queued or starting. An additive `held` field is included. `pending` `{cpu, memory_mib, vms}` is the demand of running-intent fleets the node has accepted but holds no reservation for yet (building, or queued here); the control plane subtracts it from the headroom and places alongside the node's builds and boots instead of waiting for `queue_depth` to reach 0. `starting` counts fleets booting now. The node boots several fleets at once, at most 16 fleets or 2,048 VMs together (setting `start_concurrency`), one always when none is booting; a fleet over the bound waits with `waiting for a boot slot (N fleets, M VMs starting)`.
- **metrics.** `agents` comes from the harness poll. `queued_for_model` uses the harness's `model_queued` count. `folding` is null, because the poll does not distinguish it. An additive `other` count is included. Model call counts, latency percentiles and tool statistics come from the fleet's meter projection over its recorded effects. `admitted_immediately_pct` is the share of generations whose harness admission wait was ≤ 1 s. `output_tokens_per_s` is the fleet-wide rate from successive harness polls seen by this node process within `window_s` (null until two polls have been seen). `vms.used` is the fleet total over `window_s`, from the per-VM cgroup samples the observer records (`telemetry/resources.jsonl`: `memory.current`, `cpu.stat` against quota), with an additive `samples` count. It is null when there are no samples.
- **utilization.** The host driver's observe (about every 5 s per running fleet) samples each running VM's cgroup at most every 15 s. It records the `cpu.stat` counters `usage_usec`, `throttled_usec`, `nr_periods` and `nr_throttled`, resident memory from `memory.stat`, and the guest's available memory from the balloon statistics the observer already fetches for balloon VMs. Samples go to `telemetry/utilization/{current,previous}.jsonl`. A segment rotates after 30 minutes or 32 MiB, so storage is bounded at two segments. Rates are computed at read time from consecutive counters. An interval over 120 s, or one in which a counter went down (a VM restart, a new cgroup), is not used as a rate. Stopped VMs are not sampled, because their cgroups are removed. No guest is contacted.
- **vms** `used` comes from the latest cgroup observation (`health.json`, < 60 s old) and is null otherwise.
- **agents.** `last_turn_at` is the harness's last activity time. `prompt_tokens` is the last render's prompt size from the trace tail. `current_tool` is set only when the last trace event names a tool.
- **transcript** is built from the tail (`tail_bytes`, 1024..65536) of `agents/<id>/journal.jsonl`, joined with `trace.jsonl` generate records. Model replies are journaled as token ids, so `text` is null for replies (`reply_text_available: false`); their token count, prompt tokens and `cut_off` are given. Tool results and events (messages) are text, with blob references resolved under `agents/blobs/` and capped at 4096 characters (`truncated`). Output is trimmed to the newest records that fit `tail_bytes`. Journals and blobs are opened with `O_NOFOLLOW` (a symlinked journal reads as empty). `requests/` and egress logs are never read for this.
- **files.** Every component is opened relative to its parent's descriptor with `O_NOFOLLOW|O_DIRECTORY`, starting from the volume's directory `volumes/<name>/`. The final file uses `O_NOFOLLOW|O_NONBLOCK` and must be a regular file. `..`, absolute paths, NUL, symlinks, FIFOs and devices are refused with `400`; a missing path is `404`. Paths deeper than `PATH_MAX` work. A listing returns the first 1000 entries in directory order, sorted by name, with `truncated`. `size` is null for non-files. Content responses add `X-Multiplet-Offset`.

### Mutable controller admission budget (administrator only)

The existing authenticated admin `POST /v1/commands` accepts
`{"action":"capacity","payload":{}}` and
`{"action":"capacity-set","payload":{"capacity":{"cpu":64,"memoryMiB":131072,"vms":1024}}}`.
This is not a new customer write endpoint. The normal node-API bearer token is
insufficient for admin commands. The CLI exposes the same `capacity` and
`capacity-set '<JSON>'` operations locally or through its admin URL/token options.

Replacement requires all existing total fields: integer `cpu>=1`,
`memoryMiB>=128`, `vms>=1`; optional `nodes` is a nonempty list with unique
nonnegative integer `id` and nonnegative integer `cpu,memoryMiB,vms`, summing
exactly to the respective totals. Unknown/missing fields, booleans, fractions and
non-finite values are errors. Replacements serialize with admission and creation;
one changed setting plus previous/new `capacity.changed` audit event is atomic.
Identical replacement is a no-op. The last serialized replacement wins; there is
no implicit merge, migration, default activation or compare-and-swap token.

Both commands return `{capacity,committed,over_budget,over_by}` inside the existing
admin `{result:...}` wrapper. Lowering below committed succeeds with visible
over-budget status, blocks new reservations/growth and never preempts existing
fleets. Already committed operations finish; stops/lifetimes continue. Every
admission reservation rereads this budget under the same writer lock, including
in an already-running controller. No host availability query is needed.

`GET /node/v1/capacity` additionally returns `admission_budget` with the same
structure; old free-headroom fields keep their units/meaning. The controller's
fleet reservation budget differs from the host driver's physical configured
capacity; neither this setting nor the API count is a physical VM census.
Standalone image-build VMs remain in their separate ledger/host-placement path
and do not consume this fleet budget. This change provides no selected-campaign
allowlist and does not resume a stopped fleet or alter hold/run-next semantics.

Replacing budget NUMA IDs does not free reservations on removed nodes: their
unlocated committed charge is conservatively distributed over current budget
nodes without changing the fleet's placement. The same applies to frozen growth
not yet mapped in that placement. Aggregate free fields are bounded by both
per-node headroom and nonnegative global budget minus committed demand; negative
per-node headroom is not advertised as positive global capacity. This corrects
headroom reporting and does not evict/move running fleets or change the global
admission gate.

## Explicit manual lifetime (additive v1 feature)

`GET /info` advertises `lifetime_modes: ["finite", "manual"]`. Finite
creation remains unchanged: `lifetime_s` is a positive bounded integer and
overrides `spec.lifetime.seconds`. Existing finite specs are not rewritten.

For a NEW operator-managed fleet, explicitly declare
`spec.lifetime: {mode: manual, finish: cold}` and OMIT top-level `lifetime_s`.
Manual lifetime forbids `seconds` (including null/zero) and nonempty `warnings`.
An omitted mode remains finite; omitted lifetime retains its existing finite
default. `mode: finite` may also be explicit. A malformed/mixed create is400;
`POST /validate {spec}` validates manual manifests without creating resources.
The same request with `lifetime_s`, even null, is400.

Manual runs accumulate active seconds normally, including across controller
restart. They have no lifetime countdown, scheduled ending messages or lifetime
stop. They still consume normal CPU/RAM/admission reservations until an
explicit stop; manual does not promise infinite resources or reliability.
Ordinary stop/resume work unchanged. Extend is rejected because
there is no deadline to extend. Lifetime mode is immutable after creation.
List/status/live expose `lifetime_mode: manual`, `lifetime_s: null` and controller
views expose `remaining_seconds: null`, distinguishing manual from an unknown
observation. Old clients/nodes must fail closed on this mode; check advertisement
before using it. No runtime binary or existing fleet repin is implied.

## Execution authority extension (version 1)

`GET /info` advertises `execution_authority.version` and `runtime_control` from
the current installed runtime/helper. Create accepts optional
`authority_version: 1` (default `1`). Every scope uses managed authority.
Unsupported authority versions are rejected. There is no alternate authority
mode, per-fleet runtime selection or upgrade command.

Fleet `control` separates the `requested` state (`running` | `stopped`) from the
`effective` state, with `stop_reason`, `stopped_at`, `epoch`, publication
`sequence` and `enforced_sequence`. Every blocking constraint reports version, key,
owner, cause, scope, latch, creation/request provenance and clear authority. Operator
maintenance and component/host safety restrictions cannot be cleared by customer
resume. Every stop, the node's own included, is a requested stop with its reason.

Operation responses add `control_epoch`, `control_sequence`, `disposition`,
`completion_kind` and `acknowledgment` (`accepted`, `recorded`, `enforced`,
`effect_verified`). These stages have different meanings: a recorded constraint
may still await host acknowledgment; an enforced fence may still await teardown.
`completion_kind: configuration` never asserts a physical run or retirement.
Dispositions include pending, blocked, configuration_applied, verified, failed,
superseded and unverified. `blocking_causes` includes all current owners/scopes.
Old successful receipts cannot acknowledge a newer execution epoch. Existing
status fields stay compatible, including pending/done/failed.

Fleet `execution` provides version/mode, control epoch, recorded/enforced
sequences, `requested_state`/`effective_state` (`running` | `stopped`), `retired`,
retirement receipt and `restart_requires_request` (the requested state is `stopped`, or a
latched fleet constraint holds it). A stopped phase alone is never retirement proof.
A running request blocked only by maintenance may later execute without another
customer request, even while currently retired; its spending reservation stays.
Private workspace paths, process identities and complete internal effect payloads
are removed from public execution receipts.

`usage` adds counter epoch, sequence, quality, cumulative `agent_seconds` and
normalized `unit_seconds` (integer ticks are retained internally). Exact physical
boundaries preserve each interval's resource rate across resize. A VM stops
counting when its process exits and every agent when the harness exits (seen by
the next health observation, or by the stop), not when a stop completes. Legacy estimates
and uncertainty are explicitly labelled; counter reset/restore never supplies
fresh execution authority or proof that a hold can be released.

Request acceptance anchors the mutation, target generation/control version and
logical operation in one SQLite commit. Lost replies can be reconciled by GET
operation or replaying the same request ID/body. Changed input conflicts. Old
unanchored ambiguous rows return a retryable reconciliation_required outcome;
they must not be treated as refused and used to release reservations.

Build views add execution mode, attempt operation ID, retired and usage_quality.
A shared build retains its first enqueue owner and accepted funded_seconds
allowance (at most 15300 seconds), independent of consumer stops. Setup teardown
failure retains backing and final accounting uncertainty. Duration is the
physical per-attempt interval; no failed-phase inference releases a managed hold.

See the [operating guide](../docs/execution-authority.txt) for repair and operational details.

## Bulk transfers

The node holds no object-store credentials: an external control plane sends presigned URLs
and the node moves the bytes itself.

- `POST /node/v1/assets/{sha256}/pull` `{url, size}` → `200 {sha256, size}`: fetch the
  asset from a presigned GET into the asset store, resuming a partial download
  (`<state>/assets/.<sha256>.partial`), and keep it only if its sha256 matches (else
  `400`, and the partial file is dropped). At once when the node holds it already.
  One pull per digest at a time. A transient failure (connection, expired or refused
  URL) is `503 unavailable`: resend with a fresh URL.
- `POST /node/v1/fleets/{id}/exports` `{export_id, source?: "<volume>", path?,
  snapshot?}` → `202` with the export's status: pack a writable volume's `path` (default
  all of it; `source` its name, `volumes/<name>` in the workspace, default the fleet's
  default volume, its first writable one in name order: `shared` under the fleet-file
  defaults; a read-only volume is `400`, it is a dataset version already; an unknown one,
  or no `source` in a fleet without a writable volume, `404`; a stop number is `400`: a
  run version is pulled as the dataset version it is) into one uncompressed PAX tar
  (`kind: tar`), or, for
  a `path` that is one regular file, that file's bytes as they are (`kind: file`),
  under `<state>/exports/<export_id>/` in the background. Every file is `0644` in the
  tar. `snapshot: true` (a directory of a volume) first clones the tree into
  the staging folder file by file (`FICLONE`: XFS shares the blocks, so it takes seconds
  and no space) and packs the clone, then removes it: each file is as it was at one
  instant, taken in one quick pass while agents keep writing; and a file with an
  executable bit is `0755` in its tar (a dataset version records the bit). Where the filesystem cannot clone, the live tree is packed and the status says
  `snapshot: false` (`true` when it cloned; absent without `snapshot`). `info.exports:
  {volumes: 1, snapshot: 1}` advertises both. Agent-written trees are
  walked by descriptor with `O_NOFOLLOW`: a symlinked path is `400`; symlinks, devices
  and FIFOs inside are left out and counted in `skipped`; a file that shrinks while it
  is read is padded. A repeat is a no-op; an export interrupted by a restart starts
  over. An `export_id` used by another fleet is `409`. A fleet keeps at most 4 exports
  staged: a new one removes its oldest idle one (`404` afterwards; asked for again, it
  is packed again), and is `409` while all 4 are being packed or uploaded. A file's
  holes are exported as zeros, so a bundle of a volume is bounded by what the
  fleet's disk limit lets its files hold (`disk.limit_mib`, and 2048 bytes for each of
  `disk.limit_inodes`): one that passes it ends `failed` with `packing failed: the export
  is larger than its fleet's disk limit allows ...` and stages nothing (preventing a
  sparse file from exhausting the node's state disk).
- `GET /node/v1/fleets/{id}/exports/{export_id}` → `{export_id, state, kind, size, sha256,
  parts: {n: etag}, skipped, error, upload_error, snapshot?}`; `state` is `packing`, `packed`
  (idle; parts may be missing), `uploading`, `interrupted` (packing stopped with the
  process) or `failed`. `404` for another fleet's export.
- `POST /node/v1/fleets/{id}/exports/{export_id}/upload` `{part_size, parts:
  [{part_number, url}]}` → `202`: PUT those byte ranges of the bundle to their URLs
  (4 at a time), recording each part's ETag in `export.json` as it lands, so after a
  restart only missing parts are offered again. A repeat while an upload runs is
  ignored; `409` unless `packed`.
- `DELETE /node/v1/fleets/{id}/exports/{export_id}` → `200`: drop the staged bundle
  (the control plane calls it once the object is complete and verified). Staged
  exports older than 7 days are swept.

## Datasets

A volume's seed is a dataset version (spec/DATASETS.md): `volumes.<name>.seed: {dataset:
"name@ref", digest: "<hex>"}` in the stored spec, the only seed form. The digest is the
control plane's resolution of `name@ref` at create; the node never resolves a name and
refuses a dataset seed without `digest` (`400`). `info.datasets: 1` says the node has
this; a control plane places a dataset-seeded fleet only on such a node.

A `{git}` or `{url}` seed is refused (spec/DATASETS.md "Git and URL seeds"). A fleet stored
by an earlier release keeps its resolved `{dataset, digest, source}` seed; the node runs it
as any dataset seed (`source` is a record) and never fetches from git or the web.

- `POST /node/v1/datasets/{digest}/pull` `{manifest: {url, size}, blobs: [{sha256, size,
  url}]}` → `200 {state: ready|pulling|failed, error?, files?, bytes?, fetched?}` at once.
  `ready`: the version is in the cache (`<state>/datasets/<digest>/`). Otherwise the request
  (its presigned GETs) is recorded and the node fetches in the background: the manifest
  (the organization's asset at the version's digest, checked against `digest` and the
  format), then every blob it lacks (`transfers.pull`: resumed, sha256 checked, transient
  failures retried; a blob that is a file of a version already cached, such as an unchanged
  large file, is copied from that version instead), then writes every file, checking its sha256, makes the tree read-only
  (files 0444/0555, directories 0555); the version is ready once its `<digest>.json` is
  written. On a node with the host driver the version's directory is an export image (File
  server isolation, below): made empty before the first file is written, mounted read-only
  once complete, unmounted before an eviction removes it. A new request replaces the
  recorded URLs (a failed pull starts again). Every request reserves the version for an hour
  (below). A malformed body is `400`.
- **A fleet waits for its version** in its build step (phase `building`, a progress note
  `waiting on dataset name@ref (<digest>): <fetched> of <bytes> bytes`). A failed pull is a
  failure note. It is never retried with the recorded URLs, which expire (24 h):
  the fleet's summary (`GET /fleets`, `GET /fleets/{id}`) carries
  `datasets_wanted: [digest]` while it waits for a version this node was never asked for,
  or whose pull failed at least 5 minutes ago, and the control plane answers with a new
  pull request with fresh URLs. A pull under way when the node restarted resumes with its
  URLs. Once every version is cached, each writable volume seeded from one becomes the
  fleet's own copy of it (see Volumes). This happens once: a stop, resume or retry keeps
  the fleet's volumes and their recorded digests. `launch.json` in the run folder records
  each seed with its digest; the version's bytes are not copied into the run's inputs.
- **Size against the quota.** XFS charges a reflink copy in full to the
  fleet's project, so before it copies the node checks that the versions copied into the
  fleet fit its disk quota (`storage.quota`, else the node's default for its size:
  `spec::limits`, the formula an external control plane uses too, with the
  defaults published in `limits`: `default_fleet_disk_mib`, `default_vm_disk_mib`,
  `default_fleet_inodes`, `default_vm_inodes`). A version that does not fit, or a copy that
  fails (`ENOSPC`, its cause from `cp`), fails the build step for good, as an image build
  does: constraint `build-failed`, the fleet stopped with the reason (`storage.<name>.seed:
  the dataset (N bytes, F files) does not fit the fleet's disk quota of M MiB ...`); a
  resume runs the step again. A version no longer cached when the copy starts
  makes the fleet wait (and want it) instead.
- **Pins and eviction.** The versions that fleets on the node reference and that are not
  stopped (each volume's `seed.digest` in their stored spec), and those a queued or
  running image build is seeded from, are pinned and never
  evicted (spec/tla/Dataset.tla, `DatasetKept`). So is a version a pull request asked for in
  the last hour (`<state>/datasets/.reserved/<digest>`): placement asks for the version and
  then creates the fleet, and the fleet pins it only once it exists; the reservation holds
  it in between (`ReadyKept`). A pull that needs room evicts unpinned versions least
  recently used first (each use touches `<digest>.used`) until the version (and its staged
  blobs) fit the quota: `datasetCacheBytes` in platform.json, default 20% of the
  filesystem holding the node's state. If pinned versions leave no room, the pull fails
  with that reason. Eviction holds the cache lock exclusively and a seed's copy holds it
  shared, so a version is never removed mid-copy.
- The cache is shared by every organization's fleets on the node, by digest, like the
  asset store: the control plane only sends a pull for a version the fleet's organization
  owns, and a digest names its manifest, which names every blob by sha256.

## File server isolation

A fleet's guests reach its files through the fleet's own NFS server. The server opens
files by handle and does not confine a handle to an exported directory, and it adopts the
filesystems above and below an export, so the node's rule is about what the server can
see at all: **everything in the mount namespace of a fleet's file server is something
that fleet's guests may reach, and what they may only read is read-only by the kernel.**
Nothing here changes what a guest mounts or the node API.

- **Every export is a filesystem of its own**: an XFS image, the file `export.img`
  inside the directory it is mounted on (`crates/disk/src/exports/exportfs.rs`). A fleet's
  registry `fleet/`; each writable volume `volumes/<name>`; each dataset version of the
  node's cache. The image belongs to the XFS project of its directory (the tenant's data
  for volumes), and the fleet's
  limits are also set inside it.
- **The server starts sealed** (`crates/disk/src/exports/sealed.rs`, `crates/disk/src/exports/nfs.rs`): in a mount namespace with only
  its own program files (read-only), its configuration (read-only), a state directory, and
  the fleet's export images, the registry and read-only volumes read-only; with a hostname
  of its own. An export's pseudo path, what a guest mounts, is unchanged.
- **A directory becomes an image** when the fleet next starts from stopped: a seed, a
  volume restored from cold storage or a directory of an earlier version is moved into
  a new image, with everything it held, without the directory leaving its place (its XFS
  project differs from its workspace's, and XFS refuses such a rename). The start takes as long as that copy. A fleet
  that runs across the upgrade keeps its earlier server until it is stopped and resumed;
  a resize or recovery of it before then is refused (`stop and resume the fleet`).
- **Images stay mounted until the fleet's run data is released, or a stopped fleet's
  are idle.** An unmount can hang in the kernel, and every unmount on the machine after
  it (below). A fleet's images are mounted from its start, also after it has stopped,
  until a cold release (`storage.cold.releaseHours`, by default 8 h after its stop, once
  its archive is verified in object storage) removes the writable volumes and unmounts
  the registry. After a restart only fleets that are not stopped are mounted;
  `files`, `files/content`, an export, an archive pack or a cold release mount a stopped
  (or released) fleet's images again when they read them (the first read takes about
  0.1 s longer). At most once an hour the node unmounts the images of stopped (or
  released) fleets that no reader has asked for in 6 h, each through the guard below. The answers do not change.
- **A stuck unmount stops every unmount.** Every unmount the node makes is refused while
  an earlier one is stuck in the kernel (a task asleep without a break for more than
  60 s with an unmount function in its kernel stack, such as `cgroup_writeback_umount`,
  or an unmount the node started that long ago) or while a writeback drain runs: what
  needed it (a cold release, a stop's file server stop, an eviction, an idle image
  release) fails with that cause and is tried again later. Each unmount runs in
  a child process with a deadline the node never waits past, and an image is never
  detached lazily.
- **While an image cannot be mounted** the fleet's `files`, `files/content`, exports,
  archive pack and cold release answer `503` `this fleet's files cannot be read now:
  the storage image of <name> is not mounted`, never the empty directory underneath;
  its next start fails with the cause.
- **What a guest mounts names no host path**: `<server>:/volumes/<name>`
  for each volume and `<server>:/fleet`; for a private volume (`scope: vm`)
  `<server>:/volumes/<name>/<vm-id>`, and in a fleet with one `<server>:/fleet/<vm-id>`;
  the same in its mount table, its boot arguments (`nfs=`, `volume=`, `registry=`) and the
  server's pseudo tree (each VM sees only its own `<vm-id>` there).
- **A private volume**: each VM's `volumes/<name>/vms/<vm-id>` and
  `fleet/vms/<vm-id>` is an image of its own, inside the volume's and the registry's
  images, and the fleet's server exports those alone. The server knows only the
  exports' filesystems (its filesystem table lists nothing else) and refuses a handle
  whose filesystem is not that of the export it names, or whose export does not list
  the asking VM: a VM forging handles reaches nothing of another VM. The fleet's limits
  are set inside each VM's image too (the file limit holds for each VM's directory
  alone; blocks stay within the fleet's limit). A resize that adds or removes VMs of
  such a fleet restarts its file server (new mounts need a new namespace): every VM's
  mounts wait out the grace period, about 15 s, as after a server crash.
- **What it costs.** About 65 MiB of the fleet's quota per image on the node's
  filesystem (the registry, each writable volume); a private volume's per-VM images
  about 2.5 MiB each more. A copy between an image and anything else is a full copy (a
  dataset seed, the archive snapshot of a volume, the seed copy each VM of a private
  volume gets). A private fleet's first start makes its VMs' images about 7 ms each, side
  by side (about 14 s for 1,024 VMs); later starts find them made.

## Reading guest files

Guests write a fleet's exports (the registry `fleet/` and each writable volume
`volumes/<name>`) as their own users with whatever modes they choose (`mkstemp` makes
0600). The node API process (`multiplet-console`) holds no capability: it cannot read a
file it does not own, so a read bug in it reaches nothing of the host's (keys, other
fleets, the node's credentials). Every read of guest-written content goes through one
function, `crates/nodecore/src/guest_files.rs` `Files`, which asks the root host service:
`files`, `files/content`, exports, `archive` (`multiplet node archive`), and the run view's listings, files,
search and downloads (its tail of the volumes too). Nothing in the answers changes.

- **Operation `guest`** on the host service's socket (`multiplet-host`):
  `{operation: guest, action, workspace: <name>, ...}`, where `workspace` names a
  directory of the host's own `<controlRoot>/projects`. `list` (`dirs: [[path,
  known_mtime_ns | null]]`, `after`, `limit`) answers each directory's mtime and, unless
  it equals the known one, its entries in name order (`[name, mode, size, mtime_ns]`
  from lstat; at most 200,000 per directory, and per answer at most 32 MiB as JSON,
  counted by each name's encoded size since a name that is not UTF-8 takes six bytes per
  byte: a page that reaches it ends early with `more`, directories it leaves unlisted are
  answered `again`); the console splits a `list` request at 32 MiB of encoded paths;
  `stat` (`paths`, at most 64) answers each path's lstat and a symlink's text; `open`
  (`paths`, at most 64) opens each regular file read-only and sends the descriptors with
  the answer (`SCM_RIGHTS`; `{fd: <index>}`). A path is a list of names; each fails on its
  own with its `errno` (`kind` when it is not a regular file).
- **Confinement.** A path must begin with an export root of the named workspace
  (`fleet`, `volumes/<name>` but not a hidden or `.adopting` one; else
  `EPERM`). Every component, the workspace and the roots included, is opened relative to
  its parent's descriptor with `O_NOFOLLOW` from the host's own descriptor of
  `<controlRoot>/projects`: a symlink anywhere is refused (`ELOOP`/`ENOTDIR`), `..`, `.`,
  `/` and NUL in a name are `EINVAL`. A file is opened `O_PATH` first and reopened for
  reading only when that descriptor shows a regular file, so a FIFO or device is never
  opened (`EINVAL`, `kind: other`). Each export root must be a filesystem of its own (its
  image mounted); one on the workspace's device is an image that is not mounted, whose
  directory holds the raw `export.img`, and every path in it fails `EIO`.
- **Load.** At most 2 `guest` requests run in the host service at once (a page of a
  directory of millions takes seconds); the rest wait up to 20 s for a turn, then fail.
  Fleet lifecycle operations never wait for them. A directory is streamed for each page:
  only the page's names are kept and sorted.
- **Failures.** The host service not answering, or refusing a request, reaches readers as
  an `IoError` (`EIO`) that is also the node's "unavailable" (503): the run view skips the
  item (a search goes on, a listing fails alone), while an export or an archive build
  fails rather than leave a directory out.
- **Connections.** A console thread keeps its connection for further `guest` requests
  (the host closes one idle for 15 s; every other operation is one request per
  connection, as before).
- **What it costs** (2,041 directories and 21,001 files in one volume, warm cache): a run
  view `ls` of a 1,000-entry directory 5.4 ms before, 2.5 ms now; `files` (a page of
  1,000) 0.77 ms before, 1.2 ms now; opening a file 0.02 ms more; a 100 MB download
  3.4 ms from cache either way (+0.04 ms); the run view's tail of the volume 3.3 ms per
  unchanged pass before, 9.6 ms now (one request per pass), 41 ms per full pass (every
  30 s) before, 66 ms now.

## Volumes

Every folder a fleet's guests share is a volume (fleet/v1 `storage.<name>`; spec/DATASETS.md
"Volumes"): stored as `spec.volumes: {<name>: {mount, readOnly, archive, scope, seed?}}`,
every field but `seed` present, at most 17. A fleet file without volumes gets one, `shared`
mounted at `/shared`; no name is special otherwise (a fleet may have no writable volume,
or none at all). `seed` is a dataset version `{dataset, digest}` (digest required);
`readOnly: true` needs one and has `archive: false`, a writable volume defaults to `archive:
true` (and accepts `archive: false` for scratch volumes skipped during run archiving). `scope` is `fleet` (one directory every VM mounts) or, for a writable volume, `vm`
(a private volume: each VM its own directory). Mounts are checked by
`spec::volumes`: plain absolute paths, no overlap, not a guest system directory.
Fixed once the fleet is prepared (`unsupported`). Needs capability `volumes`
(`info.volumes: 1`). A fleet's default volume, which `files`, `files/content` and exports
read without `volume`/`source`, is its first writable volume in name order.

- **Before the first start** (build step): the fleet waits until every version its volumes
  name is in the cache (`datasets_wanted` in its summary). Then each writable volume gets
  `volumes/<name>` in the workspace: a copy of its version (a full copy with the host
  driver, whose versions are images of their own; `cp -R --reflink=always` where the
  version and the copy share a filesystem), made writable (0644/0755, directories 0755), or
  empty (event `volumes.prepared {volumes: {name: {dataset?, digest?, files, bytes,
  reflink?}}}`). The copies must fit the disk quota (checked before any copy; `volumes/` is
  a tenant directory, so the quota counts it). A read-only volume is not copied.
- **Private volumes** (`scope: vm`): the volume's seed is copied into `volumes/<name>`
  as above, and each VM gets its own copy of it, `volumes/<name>/vms/<vm-id>`, at its first
  start (a VM added later gets a fresh copy; existing directories are kept across stop,
  resume and resize). So the version must not have a top-level `vms` entry: the build step
  fails for good on one, naming it. Each VM mounts only its own directory; `files` and
  `files/content` of the volume list it as `vms/<vm-id>/...`. Each VM's registry lists only
  that VM and its agents (a fleet with a private volume is a fleet of independent VMs).
- **Pins.** Every version a fleet that is not stopped names in its volumes is pinned
  (`Controller.dataset_pins`): a read-only volume is served from the cache at every start.
- **NFS.** The fleet's Ganesha exports every volume the same way, at the top of the
  16-bit export id space (65536 - 17 + k in name order), pseudo path `/volumes/<name>`
  (guests never see a host path), clients the fleet's /16. A read-only volume exports
  `<state>/datasets/<digest>` itself, `Access_Type = RO` with `Root_Squash`: the version is
  an image mounted read-only, in the cache and again in the server's namespace, the export
  refuses writes, and a guest's root cannot write through. A writable one exports
  `volumes/<name>` read-write, `No_Root_Squash`, its tree owned by the guest user; a
  private one exports each VM's directory to that VM alone at `/volumes/<name>/<vm-id>`.
  A start whose read-only version is missing from the cache fails, naming it. A fleet with
  a private volume has a bound on its VMs (export ids), which a start beyond it names.
- **Guests.** `network/nfs/volumes.json` lists the exported volumes; each VM boots with
  `volume=<name>:<mount>:<ro|rw|vm>` per volume, and agent-boot mounts each there (`ro`
  read-only) before its ready marker; a volume that does not mount fails the boot. The
  registry carries `/fleet/volumes.json` (`{volumes: [{name, mount, access, source}]}`,
  every volume) and the VM note names each mount.
- **Run folder and archive.** `volumes.json` (`multiplet-volumes/v1`): every volume in
  name order, with `mount`, `access` (`read`/`write`), `archive`, `scope`, `path` in the
  run folder (`volumes/<name>`, or null for a read-only one) and `source` (`{dataset,
  digest, origin?, files?, bytes?}` or null; `origin` is a fetched version's `source`, its
  git commit or URL and hash). The guest's `/fleet/volumes.json` carries `origin` the same
  way. A writable volume's files are in the run folder and its archive under
  `volumes/<name>` (released and restored with the rest of the run data, "Cold storage");
  a read-only one's are not: its archive records the reference. The run viewer's Files
  page lists each volume with its mount and source.
- **Meanings.** The agents' intro names each mount: shared with every VM, private to the
  VM, or a read-only dataset. The outbox's `files` are paths in a writable volume.

## Archive copies

An external control plane copies each stop's run archive, a run version (spec/DATASETS.md "Run
versions": the folder `<n>/` holds `manifest.json` and `blobs/<sha256>`), to object
storage as the organization's version `fleet-<id>.run-<n>`; the node holds no object-store credentials and only reads the version
(`crates/nodecore/src/archive_copy.rs`).

- A pack (`crates/hostmisc/src/archive_job.rs`) is `saved` only once the version is on stable
  storage (every blob it wrote and every folder fsynced, the manifest written last, the
  rename and its folder fsynced) and **sealed**: every blob it wrote re-read and checked
  against its sha256, every other blob of the manifest present with its size
  (`archive::seal`), recorded in `<n>.seal.json` beside `<n>`. A stop after a
  saved earlier one reuses that version's extents for every file unchanged since (same
  path, size, modification time, kind and mode) and hard-links their blobs, so each
  version folder is whole on its own and a stop writes, seals and uploads only what
  changed. A version without a seal (a pack killed after its rename) is sealed on the
  first request below, every blob re-read, in the background, into
  `<state>/archive-copies/`.
- `GET /node/v1/fleets/{id}/archives` → `{fleet_id, enabled, pack, saved: ["1", ...],
  latest, pack_due, nothing_to_pack}`: whether the node keeps archives, the last stop's
  pack (`state` `packing`, `saved` or `failed`, as in fleet summaries) and the saved
  archives; and why there is no archive yet. `pack_due` is why
  the node packs the fleet next (`never packed`, `last pack failed`, `ran since its
  last pack`), else `null` (not stopped, packing, waiting out a failed pack's retry, or
  covered). `nothing_to_pack` is `"the fleet never ran: no run to archive"` when there
  is no run to archive, else `null`: the fleet is stopped and not asked to run (a
  resume clears it), no start or recover operation of it was ever made, its run folder
  has no `runtime/phase.json` (written when a start is admitted into it and at every
  stop) and it has no pack status and no archive folder. A fleet whose image build
  failed before it started is one; a later start clears it. The control plane then
  closes its copy (`nothing_to_copy`) instead of waiting for a pack that never comes.
- `GET /node/v1/fleets/{id}/archives/{n}` → `{source, state, files: [{path, size,
  sha256}], bytes, error, digest, manifest, upload}`: `state` is `sealing`, `sealed`
  (`files` lists every blob, `blobs/<sha256>`, then `manifest.json` last; `digest` is the
  version's, the sha256 of `manifest.json`; `manifest` its top manifest, which the
  control plane registers before any blob is sent) or `failed` (the version does not
  match its manifest;
  `error` names the files; or an I/O error while sealing, tried again 10 minutes later). `upload` is `{active, files: {path: {upload_id, parts: {n:
  etag}, etag}}, error, started_at, finished_at, bytes, seconds}`. A missing archive is
  `404`.
- `POST /node/v1/fleets/{id}/archives/{n}/upload {files: [{path, url} | {path,
  upload_id, part_size, parts: [{part_number, url}]}], rate_bps?}` → `202` with the
  status: PUT each listed file (one presigned PUT) or part (of multipart upload
  `upload_id`), 128 at a time, recording durably as it lands each ETag and the MD5 of the
  bytes sent (`etag`, `md5`; per part `parts`, `md5s`), so after a restart only what is
  missing is offered again and the control plane can compare what landed with what was
  sent. `rate_bps` (at least 1 MiB/s) caps all of the request's PUTs together (a
  backfill leaves the link to running fleets). Paths must be files of the sealed version
  and part numbers within the file; `409` otherwise, or while the archive is not sealed.
  A repeat while an upload runs is ignored; one that could not start (its record not
  written) answers an error and holds nothing.

## Health (`docs/health.md`)

The node answers two cheap questions on its loopback admin port, both without a token:

- `GET /healthz`: whether the node's service can work and, if not, why. Constant time (no
  per-fleet read): the node database answers a read; the host service's socket accepts a
  connection; the memory reclaimer, while on, passed within three of its intervals (at
  least 30 s); every named model's endpoint accepts a connection (the same probe as
  `info.models[].healthy`, cached 10 s); no platform model profile is refused by its
  provider; the configuration store applied every value. `200` with `status: "ok"` or
  `"degraded"`, `503` with `"down"` when the database cannot be read:

```json
{"service": "multiplet", "status": "degraded",
 "reasons": [{"check": "model.unreachable", "key": "default", "severity": "critical",
              "detail": "model default: its endpoint does not answer (...)"}]}
```

  `check` is one of `database`, `service.host`, `memory.reclaimer`, `model.unreachable`,
  `model.platform_refusal`, `config.refused`, and two warnings the node recorded where they
  happened: `storage.image_store` (the last eviction pass found the store over budget with
  every image held) and `effects_log.damaged` / `effects_log.torn_tail` (bytes quarantined
  since the service started).
- `GET /metrics`: counters, gauges and histograms in the Prometheus text format (0.0.4),
  updated where things happen; the catalogue is `crates/kernel/src/metrics.rs`. Over the link,
  `GET /node/v1/metrics` answers `{"content_type": "text/plain; version=0.0.4", "text": ...}`. No
  label names a fleet or agent (`multiplet_model_output_tokens_total` carries a `model` label for
  the fleet's model name, and each metric keeps at most 64 label sets). What happens to a fleet (a VM killed for memory, a
  lost agent, a failed start, a provider refusal) stays a fleet event and is also counted
  in `multiplet_events_total{kind}`.

`GET /node/v1/health` (over the link), `GET /health` (admin token) and the read-only verb
`health` return the healthz reasons as a report the control plane and the release tool
read, computed on request; nothing is stored and nothing runs in the background:

```json
{"scope": "node", "status": "critical", "at": 1793660000.0,
 "counts": {"critical": 1, "warning": 0, "info": 0},
 "signals": [{"id": "model.unreachable", "key": "default", "severity": "critical",
              "summary": "model default: its endpoint does not answer (...)", "source": "healthz"}],
 "checked": ["database", "service.host", ...], "coverage": {},
 "packing": {"vms": {"capacity": 256, "committed": 64}, "cpu": {...}, "memory_mib": {...},
             "queue_depth": 0, "running_fleets": 12,
             "model": {"default": {"tokens_per_s": 1200.0, "rated": 4000, "running": 41, "queued": 3, "token_usage": null}},
             "fleets": [{"name", "phase", "vms", "cpu", "memory_mib", "resident_mib", "disk_mib",
                         "disk_limit_mib", "disk_tenant_mib", "disk_overhead_mib", "agents", "in_model",
                         "network"}], "queue": [{"name", "phase", "waited_s", "reason"}]},
 "lifecycle_authority": {"mode": "control-plane", ...}, "process": {"started_at": 1793600000.0}}
```

`status` is the worst severity, or `ok`. `packing.fleets` are the fleets that hold a
reservation; `packing.queue` the fleets building, queued or starting, waiting since their
last `built` or `admitted` stage, with their recorded reason. `packing.model` has every model the node
offers or an active fleet uses: `running` and `queued` sum the harnesses' own counts of calls
in flight and waiting (`agents/observed.json`), `tokens_per_s` is the output-token rate
between two reads (`multiplet_model_output_tokens_total`), `rated` is platform.json
`health.models.<name>.rated_generation_tokens_per_s` (still read, for this), and
`token_usage` (the model server's KV cache) is null: the node no longer reads the server's
`/metrics`.

## Agent losses

Every agent that is lost while its fleet runs is one `incident.agent_lost` event: an agent
that stopped short of its task (any stop but a finished one: an app's own result, its done
vocabulary, `max_turns`), one that failed (a harness panic fails only its agent), one idle
after a handler error (the harness's `handler_errors`), or one with no progress for 30
minutes while its harness reports (`stuck`; a model call being retried is progress). The host reads each
cause once (`crates/nodecore/src/agent_stops.rs`); a resume that replays a stop is the same
loss. `GET /node/v1/losses?fleet=<fleet_id>&limit=<n>` (and the read verb `losses [name]`)
lists them, newest first, at most 1,000:

```json
{"items": [{"seq": 912, "at": "2026-01-15T16:20:41Z", "fleet_id": "01a1...", "agent": "worker-0157",
            "cause": "panicked", "kind": "agent.stopped", "reason": "agent_error",
            "error": "panicked: begin <= end (22 <= 1) when slicing ...",
            "detail": "Stopped: agent error: panicked: ...", "stopped_at": "2026-01-15T16:20:40Z",
            "evidence": {"journal": "agents/worker-0157/journal.jsonl", "trace": "agents/worker-0157/trace.jsonl",
                         "captures": "requests/worker-0157/"}}],
 "by_cause": {"panicked": 1}}
```

An agent stopped by its hosted model provider has cause `model_provider` in its stop record.
Fleet detail includes `model_provider_refusals` with each affected agent's ID, state and
readable reason. Its stop is recorded as an event.

HTTP 401, 402, 403 and a 404 identifying an unknown model or route are attributed to
the agent's binding (its model or the fleet default). A fleet endpoint in `spec.endpoints`
takes precedence over a same-named node profile. A refused fleet endpoint reports the
customer action. A refused node profile reports the HTTP status. A start that exits on
either refusal waits for resume after one attempt.

The node opens one critical `incident.platform_model_provider` per affected profile. It
clears when a later successful HTTP model call on that profile is captured
or after five minutes with no active fleet using it. While open, it tracks distinct fleets
and agents and the latest refusal time. A new refusal may open another incident ten minutes
after the previous opening. Only the refusal that opened an incident reports an operator alert.

A loss's `cause` is one of `context_over_limit`, `out_of_memory`, `panicked`, `model_error`,
`budget_exhausted`, `cancelled`, `app_error`, `unknown`, `handler_error`, `stuck`. `error` is the last
error text, at most 300 characters, without URLs, hosts, host paths or argv; `evidence`
names the agent's journal, trace and model captures in the fleet's workspace (and
`log`, the harness log, when the error came from it). A lost agent is never a
`runtime_failure` incident; a crashed one is still replaced (`agent.replaced` events).

## Model endpoints

A fleet file can name its own OpenAI- or Anthropic-compatible server (`mode: openai-chat`, `responses`, or `anthropic`; default `openai-chat`) wherever it takes a model name (`spec.model`, `agents[].model`), so a new model needs no node configuration:

```yaml
model:
  mode: openai-chat               # optional: openai-chat (default), responses, or anthropic
  url: http://host:8001/v1        # the API base; http(s), no credentials, query or fragment (optional for responses/anthropic)
  model: some-model               # the server's /v1/models id
  context: 131072                 # optional: the window; else read from GET {url}/models (max_model_len, context_length)
  maxNewTokens: 8192              # optional: default min(8192, context/4); below context
  template: messages              # optional: chat format; messages is the default and the only supported value
  tokenizer: name.json            # optional: a tokenizer installed next to the node's own (a file name)
  sampling: {temperature: 0.6}    # optional: flat request fields
  admission: 64                   # optional: concurrent requests (capped by the node, default cap 256)
  key: {secret: NAME}             # optional: the API key, by the name of a secret (see Secrets); never the value
```

Lowering keeps each distinct endpoint once under `spec.endpoints`, named `ep-` and the first 12 hex digits of the SHA-256 of its normalized settings (canonical JSON), and agents name it as they name a model; the same settings in two groups are one endpoint. Validation refuses a name that does not match its settings, an agent naming an undefined endpoint and an endpoint no agent names. A node reporting `model_endpoints: 1` in `/info` takes such a fleet; the control plane places it only there, and the node's own model availability check skips endpoint names.

At start the node turns each endpoint into a named model of that fleet only (`openai-chat`, `responses`, or `anthropic`, matching its `mode`, defaulting to `openai-chat`; nothing else sees it), using its secret key file or a placeholder key when keyless. Messages mode only: the server applies its own chat template. The harness host connects to the URL, so its host must resolve only to public unicast addresses, the egress proxy's own rule: loopback, private, carrier-grade NAT, link-local, multicast, reserved and documentation ranges are refused, and an IPv6 form that carries an IPv4 address (IPv4-mapped, IPv4-compatible, NAT64) is judged by that address (the start fails naming the host) unless `platform.json` lists the address (CIDR) or host name under `modelEndpoints.allow`. The window probe (`GET {url}/models`) connects to the address that was checked and follows no redirect. The runtime resolves the host again for each model call (it has no setting to pin an address), so a name whose answer changes after the start is caught in the kernel instead: every fleet's harness runs under egress rules of its own (an nftables table, `mph_` and the fleet id's first 10 characters, matching the sockets of the fleet's harness cgroup) that drop a new connection to any address that is not public (the same list, IPv4 and IPv6, with the IPv6 forms that carry a private IPv4 address) or that is one of the host's own, except to the node's own model servers (the addresses its `models` URLs name or resolve to when the harness starts, each on its URL's port only), `modelEndpoints.allow` (its CIDRs, and the addresses its host names resolve to then, on the ports of the fleet's own endpoints only), the host's resolvers (`/etc/resolv.conf`, port 53 only) and the fleet's own VMs (TCP 22 to its own network, never another fleet's). Public addresses that are not the host's own stay reachable and nothing outside the harness is matched. The table is replaced at each harness start, before the harness runs or is rejoined, and deleted with the fleet's network; a node that cannot install it starts no harness. The calls follow no redirect; `modelEndpoints.maxAdmission` (published as `limits.max_endpoint_admission`) is the most `admission` a fleet may ask for: more is refused at validate and create, and at start for any stored fleet exceeding it. An endpoint that states none gets 64, or the node's value when that is lower. A server that reports no window needs `context` in the file. A window too small for the session's default fold gets a fold scaled to it.

Not yet: token mode with a chat template.

## Secrets

A fleet file names a secret and never holds its value: `key: {secret: NAME}` on a model endpoint (a name is lowercase letters, digits and hyphens, starting with a letter; a value is one line of up to 8,192 visible ASCII characters). The caller keeps the values and gives a node the ones a fleet names before it creates the fleet:

- `PUT /fleets/{fleet_id}/secrets/{name}`, body the value sealed to this node's secrets key for this fleet and name (the node makes an X25519 key on first use, `<controlRoot>/secrets/.node.key`, and publishes the public half as `/info` `secrets_key`; a body that does not open is refused, `400`). The node writes the value to `<controlRoot>/secrets/<fleet_id>/<name>.env` (mode 0600 in a 0700 folder) and answers `{name}`. The value is in no record, event, log or answer, and the folder is outside the fleet's run folder: no archive, export, dataset or guest holds it.
- A create whose spec names a secret the node was not given is refused (`400`).
- At start the endpoint's binding takes that file as its credential source; Affordance reads it at call time and sends it as the bearer key. A stopped fleet keeps its secrets while the node keeps its run data, and resumes with them. A value set again at the control plane reaches fleets created afterwards.
- The node removes a fleet's secrets with its run data (cold storage, below), and a value whose create never came after an hour. A cold-released fleet is not resumed in place; to continue from its files, a new fleet mounts its saved run as a dataset seed and receives its own secrets at placement.

A node that takes secrets reports `secrets: 1` and `secrets_key` in `/info`; the control plane places a fleet that names secrets only there.

## Cold storage

A stopped fleet's run data can leave the node once its newest archive is verified in
object storage. It does not come back: a released fleet is not resumed, and its saved run
is a dataset a new fleet mounts (`crates/nodecore/src/coldstore.rs`).

- **Tiers** (fleet summaries' `storage`): `hot` (all on the node), `releasing`,
  `archived` (released; `source` names the archive in object storage, with
  `released_at`, `bytes_released`). A stopped fleet that is `archived` is still `stopped`,
  and its resume is refused `not_resumable` with the reason `run_archived`.
- **Release** (as root, by the host service: driver operation `storage`) deletes
  `agents/`, `requests/`, `telemetry/`, `executions/`, `volumes/` and every VM disk, and
  the local archive (unless `keepLocalArchive`; `<n>` becomes a small file so the next
  pack takes `n + 1`), only when all of these hold: the fleet is stopped and its last
  stop's pack is saved as archive `n`; the control plane confirmed copy `n` verified
  (below); every file and symlink under those folders is in the archive with the same
  size and time (a message delivered after the pack keeps the fleet hot); every VM disk
  is in it with the same size and unchanged since the pack began. Owners and empty
  folders are recorded for the rebuild. `runtime/`, `history/`, `vms/<vm>/` records,
  `keys/` and `images/` stay.
- **Network capture records** go with the release: `network/connections.log`
  (every fleet writes it; about 100 KB per agent-hour) with each of its older segments
  (`connections.log.1` and up; it rotates at 128 MiB and keeps 4), and the egress proxy's
  directory `network/egress/`. Each goes when it was last written before the pack began
  and is an entry of the version with the same size and time; one that is not stays and holds up
  nothing. The storage record's `records` lists those released, and a rebuild brings
  exactly those back. The rest of `network/` (the NFS server's state, the proxy's CA,
  which is never archived, and process records) stays. A fleet released before this
  kept them; the prune pass (below the release in the same policy loop, event
  `storage.prune` with `records`) releases them by the same rule, without the version
  (which is no longer on the node).
- **Policy** (platform.json `storage.cold`, defaults shown): `{"enabled": true,
  "releaseHours": 8, "keepLocalArchive": false, "checkSeconds": 30,
  "watermarks": {"admission": 85, "reclaim": 92, "stop": 97}}`, percent of the data
  filesystem in use. Released when a stopped fleet's stop is `releaseHours` old, or, at
  `reclaim`, every eligible fleet oldest stop first. At `admission` no fleet starts (it
  waits, saying why). At `stop` the running fleet whose disk grew most since the last
  check is stopped, stop reason `disk_full` (event `storage.pressure_stop`). Watermarks
  apply on nodes that keep archives. The keys of earlier releases (`pausedHours`,
  `endedHours`, `watermarks.pause`) are refused at node start, the message naming
  `releaseHours` or `watermarks.stop`.
- `POST /node/v1/fleets/{id}/archives/{n}/stored {bytes?, saved_at?, files?, release_after_s?}` → `200`:
  the control plane's word that copy `n` is in object storage and verified there
  (`<state>/archive-copies/<fleet>-<n>.stored.json`). `release_after_s` (copies on this
  machine's own disk) replaces `releaseHours` while the latest confirmation carries it, unless
  platform.json sets `releaseHours` (`coldstore::settings_at`). `404` for an archive
  the node never had.

- `GET /node/v1/fleets/{id}/storage` → `{fleet_id, tier, ...}` as in the summary.
- **Resume of an archived fleet** is refused `409 not_resumable` with `details.reason`
  `run_archived`: a fleet resumes only while its run is on its node. Its saved run is a
  dataset: a new fleet mounts it (the copy in object storage stays the version).
- The run views of an archived fleet answer `404`, so the control plane serves the run
  from its stored copy.

## Database retention

The node database (`<state>/control.sqlite`) keeps a per-fleet journal (`project_changes`)
that grows with every fleet that runs. `crates/nodecore/src/retention.rs` retires
obsolete rows once nothing can need them.

**What the rows are for.**
- `project_changes`: the per-fleet journal. Triggers copy every insert into
  `revisions`, `events` and `archives`, and every insert and update of
  `operations` and `identities`. `project.sync` appends each row once to
  `history/<stream>.jsonl` and moves the checkpoint cursor (`history/projection.json`)
  past it. The rows are read again only to rebuild a history file that is missing or
  shorter than its checkpoint (from cursor 0), and for each fleet's newest seq (which
  fleets have new history).
  An external control plane does not read it; nor does a pack (the run archive packs the run
  folder, `history/` included).

**When a fleet's rows go.** All of these hold:
1. the fleet is stopped (with condition 3 it does not start again: a released fleet is
   not resumed), and a clone needs a running or stopped source;
2. no operation of it is pending, queued or running;
3. its run data is released (cold storage tier `archived`, above): cold storage
   checked that archive `n` covers the run folder, and object storage holds `n`
   verified (`archive-copies/<fleet>-<n>.stored.json`, still present), at least
   `afterHours` ago;
4. its history projection is complete and intact: the checkpoint's cursor is at or
   past the fleet's newest journal row and every history file is exactly its recorded
   length (checked under the fleet's folder lock, so no projection runs meanwhile).

Then its `project_changes` rows up to the cursor are deleted. What they held is in the fleet's `history/` files, which never leave the node
(cold storage does not release `history/`), and in archive `n`. From then on the history
files, not the journal, are the fleet's record: a missing checkpoint or short file is
never rebuilt from cursor 0 (the files are kept up to their last complete line, and
only newer rows are appended, each once). Rows the fleet gets later (its
`storage.records_retired` event) are kept and projected as before.

Fleets that are not stopped keep every row: a missing history file is rebuilt from the
journal. Retirement runs only for a stopped, released fleet, so active records are
preserved and cold stopped fleets eventually settle.

**Crash safety and pace.** A retirement is recorded in `retired_records` (`fleet`,
`through` seq, archive `source`, counts, `done`) in its own transaction under the
fleet's folder lock, before any row goes. Each batch deletes at most `batchRows` rows and
adds them to the record's counts in one transaction, so a crash loses at most an
uncommitted batch and the next pass continues from the record; nothing above `through`
is ever deleted. The pass runs in the reconciler tick after cold storage: it looks for
newly eligible fleets every `checkSeconds` and deletes for at most `budgetSeconds` per
tick, each batch a short writer-lock hold of its own. A finished fleet gets the event
`storage.records_retired {changes, requests, bytes, through, source}`. Setting
`retention` holds the totals, the last pass (`rows`, `bytes`, `seconds`, `freed_bytes`)
and why stopped fleets still wait.

**Settings** (platform.json `storage.database`, defaults shown): `{"enabled": true,
"afterHours": 24, "batchRows": 2000, "budgetSeconds": 0.5, "checkSeconds": 60}`. `batchRows`
is capped at 10,000. The file's size and free pages are the metrics `multiplet_database_bytes`
and `multiplet_database_free_bytes` (`warnGB` is no longer read).

**Space.** SQLite does not shrink its file on DELETE: freed pages go to its free list
and new rows reuse them, so retention stops the growth but the file keeps its size.
Retention never runs `VACUUM`: on a live node it would hold the writer lock for the
whole rewrite. Incremental vacuum would need `auto_vacuum=INCREMENTAL`, which takes a
full `VACUUM` to switch on anyway and adds pointer-map writes to every transaction for
little gain once growth has stopped. To return the space to the filesystem, an operator
compacts the file once, offline, after retention has caught up:

    sudo systemctl stop multiplet-console multiplet-host
    sudo -u multiplet sqlite3 /data/multiplet/control/control.sqlite 'VACUUM'
    sudo systemctl start multiplet-host multiplet-console

It needs free disk for one more copy of the live data (temporary files, `SQLITE_TMPDIR`).

## Forget a fleet

`DELETE /node/v1/fleets/{id}` inventories and forgets a stopped managed fleet by immutable ID. The controller locks its projection and writes the original inventory and cleanup work list durably before unlinking files. It waits for active operations and archive or export workers. A repeated request finishes outstanding work and returns the original counters. The last forget step checkpoints and truncates the SQLite WALs, verifies by indexed queries that no fleet rows remain (apart from its `deleted` tombstone), and checks that the fleet's directories and recorded paths are absent. It returns the counters only after those checks pass. A failed check identifies the storage in the response and can be retried. `?dry_run=1` returns the inventory. `?ack=1` confirms the saved scoped proof and releases the temporary counters. The control plane retries a busy or offline node. See the [deletion inventory](../../docs/delete-fleet.md).

The forget inventory includes private dataset materializations, raw inference indices, the fleet's per-fleet usage log under `effects/fleets/<fleet>/` (after appending content-free totals to `effects/retained.jsonl`), host job spools, and model-admission assignments. No other fleet's usage log is read or rewritten. The host verifies and releases cgroups, leases, and quota projects before acknowledging.

## Configuration

The node's configuration store (`docs/config-reference.md`; `multiplet config` on the node)
over the API, answered with the command's text as `{"output": "..."}`:

- `GET /node/v1/config`: every key with its value, default, range, unit and effect; import
  problems and Restart keys pending.
- `GET /node/v1/config/{key}`: one key, when to change it, its platform.json origin and history.
- `POST /node/v1/config/{key}` `{"value": V, "reason": "...", "dry_run": true}`: a dry run
  names the fleets that would wait, stop or be refused and changes nothing; without it the
  value is committed as a new version (`null`: back to the default). A bad key or value is
  `400 invalid_config`.

The change is recorded as made by the caller the transport authenticated: the control plane
over the dial-in link, or the local user who ran `multiplet-node api`. No request field can
name it.
