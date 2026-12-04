# Configuring a Multiplet node

This guide is written for a person or a coding agent deciding how to set a node up. It covers
the choices that matter, what each one does, and when to pick which. The complete key-by-key
reference is [node/docs/operations.md](../node/docs/operations.md), "Configuration".

## Where configuration lives

| What | Where | Who sets it | Takes effect |
|---|---|---|---|
| The machine: paths, how much fleets may use, models the node serves, storage policy | `ROOT/platform.json` (default `/data/multiplet/platform.json`) | The node's operator | Edit, then `sudo systemctl restart multiplet-host multiplet-console`. Running fleets keep running. |
| Every tunable: reserves, limits, quotas, admission timing, reclaim, retention | The node's configuration store (`sudo multiplet config list`, `sudo multiplet config set KEY VALUE [--dry-run]`); every key in [config-reference.md](config-reference.md) | The node's operator | Each key says: live, the next fleet or VM, or the next service restart (`config list` shows it pending) |
| A run: agents, VM sizes, model, network, storage, lifetime | The fleet file (`fleet.yaml`) | Whoever launches the fleet | Per fleet |
| Models and keys by name | The node's public API (`multiplet model set`, `multiplet secret set`) | Whoever uses the machine | Fleets created afterwards |

A tunable still written in `platform.json` under its old name (`hostReserveMiB`, `limits`, `diskQuota`, ...) is imported into the store once and read from there only; `multiplet config list` reports any value it could not import. The examples below show the old names.

`install.sh` uses `release-tree default-platform` to write the first `platform.json`. It leaves
an existing file in place. `release-tree default-platform --root ROOT --print` prints the
proposed configuration.

Two commands show the result of your choices:
- `multiplet capacity`: each node's budget, what its fleets hold, and what is free.
- `multiplet limits`: the limits a fleet file must fit, the models a fleet may name, and
  `available`, what one new fleet could reserve right now.

## Decision 1: how much of the machine fleets may use

```json
"capacity": {"memoryMiB": 36864, "vms": 72},
"hostReserveMiB": 12288,
"reserveHostCpus": 4
```

- `capacity.memoryMiB` and `capacity.vms`: the most that all fleets together may reserve.
  A fleet whose VMs need more than is free waits in the queue; one that could never fit is
  refused with the numbers.
- `hostReserveMiB`: memory kept for the machine itself (the node's services, the page cache,
  anything else you run).
- `reserveHostCpus`: CPUs kept for the machine's own work. The CPU budget for fleets is derived
  from the rest.

**Which to choose:**

| Your machine | Choose |
|---|---|
| Dedicated to Multiplet, model served elsewhere | The installer's default: a quarter kept for the host (2 to 16 CPUs, 4 to 64 GiB). You can lower the reserve on a large machine. |
| Also your workstation | Raise both reserves to what you need for your own work: `./install.sh --reserve-cpus 16 --reserve-memory-mib 65536`. |
| Also serves the model on its GPUs | The model server's CPU threads and host memory come out of the reserve. Keep at least the CPUs it pins and the memory it uses, plus the default quarter. |
| A small machine (8 to 16 GiB) | The default leaves 4 to 12 GiB for fleets: 8 to 24 small agents. Prefer fewer, larger VMs to many starved ones. |

How many agents fit is mostly memory. An agent's VM reserves its guaranteed memory, and several
agents can share one VM (`vm: {group: ...}` with `agentsPerVm` in the fleet file) when they do
not need isolation from each other.

## Decision 2: where models come from

A fleet file says which model its agents call in one of two ways. They can be mixed in one
fleet, one per agent group.

| Way | In the fleet file | Choose it when |
|---|---|---|
| A named model | `model: my-model` | Always, unless the fleet file should describe the server itself. The fleet file stays free of URLs and keys. |
| An inline model | `model: {url: https://host/v1, model: ID, key: {secret: NAME}}` | A one-off, or a fleet file that should be self-describing. Nothing to set up. |

A fleet author only writes the name. A named model comes from one of two places, and
`multiplet limits` lists every name with its source:

| Source | Set up by | What it is | Choose it when |
|---|---|---|---|
| Registered (`source: registered`) | `multiplet model set my-model --url ... --model ... [--key SECRET]` at the control plane | An endpoint and an optional key, for one organization | You use the same server for many fleets. This is the default to reach for; it needs no node restart. |
| Provided by the node (`source: node`) | The operator, under `models` in `platform.json` | A model the node runs or fronts itself, with more behind it than a URL: its own tokenizer and chat template, adapters, one admission limit shared by all fleets, a cache budget | Every fleet on the node should share one admission limit for an expensive server, or you serve a local model with its own template. |

When an organization registers a name that a node also provides, its fleets get the registered
one; `multiplet model set` warns when it sees this.

**Chat format and tokenizer.** Inline endpoints can set `template: messages` and
`tokenizer: name.json`. For registered endpoints, pass `--template messages` and
`--tokenizer name.json` to `multiplet model set`. OpenAI-compatible endpoints use `messages` by default and the
endpoint server applies its own chat template. The optional tokenizer is a file installed
alongside the node's default tokenizer.

**Keys.** A key is never written in a fleet file. Store it once (`multiplet secret set NAME`,
which prompts without echo) and refer to it by name. It is encrypted at rest and sealed to the
node that runs the fleet; it is in no run archive and no agent can read it.

**Private addresses.** The node connects to the URL a fleet names. It refuses addresses on its
own or private networks unless you list them:

```json
"modelEndpoints": {"allow": ["10.0.0.5/32", "gpu.lan"], "maxAdmission": 256}
```

List exactly the model servers you run. Do not allow whole private ranges on a node that runs
other people's fleets: a fleet file could then make the node call any internal service.
`maxAdmission` (default 256, at most 4096) is the most requests one fleet may ask to have in
flight at an endpoint it named; a fleet file asking for more is refused when it is validated,
never lowered silently. `multiplet limits` shows it as `max_endpoint_admission`.

**Providing a named model on the node.** Add an entry under `models`; its key is the name
fleets write. A model the node provides is offered to every organization granted the node, and
its calls use the node's own credentials, so provide only model servers you run yourself. An
organization that wants another provider brings its own endpoint and key: a model endpoint in
the fleet file with `key: {secret: NAME}`, or `multiplet model set` at the control plane.

```json
"models": {
  "local-qwen": {"mode": "openai-chat", "url": "http://127.0.0.1:8000/v1", "model": "Qwen/Qwen3-32B",
                 "key_file": "/etc/multiplet/secrets/vllm.env", "key_name": "VLLM_API_KEY",
                 "contextTokens": 131072, "admission": 64}
}
```

- `mode: openai-chat` is any OpenAI-compatible chat API. `anthropic` and `responses` bind those
  two APIs. `local-sglang` binds an SGLang server at the token level, with the node applying
  the chat template and tokenizer itself.
- `key_file` is a root-readable `NAME=value` file on the node; `key_name` is the variable.
- `admission` is how many calls all fleets together may have in flight at that server. Set it
  to what the server handles well; calls beyond it wait in order.
- `contextTokens` is the model's window. A local server reports its own; a hosted API needs it
  stated.

Provide a model on the node rather than registering a name when every fleet on the node should
share one admission limit for an expensive server, or when you serve a local model with its own
template. Otherwise a registered name is simpler and needs no node restart.

## Decision 3: disk, and how much one fleet may write

Every fleet has a disk quota (an XFS project quota), so one fleet cannot fill the node.

```json
"diskQuota": {"fleetMiB": 16384, "vmMiB": 1024, "maxMiB": 4194304}
```

- A fleet that states no quota gets `fleetMiB` plus `vmMiB` per VM (16 GiB + 1 GiB per VM by
  default). At the quota, writes inside the fleet fail with "no space"; nothing else is
  affected.
- A fleet asks for more with `storage.quota` in its fleet file, up to `maxMiB`.

**Which to choose:** leave the defaults unless your fleets build large artifacts (raise
`fleetMiB`) or the disk is small (lower `maxMiB` to what you can afford one fleet to take).
`multiplet limits` shows the values fleets see.

VM disks themselves are copy-on-write clones of the image, so a hundred VMs do not cost a
hundred images.

## Decision 4: what happens to a run's data afterwards

A stopped fleet is packed into a run archive: every volume file, transcript and model call (plus raw VM disks when `archive.disks` is set to `true` in `platform.json`; default `false`), checked and indexed. On a single machine the node keeps that saved run in its own store (`control/public/blobs`, the run's blobs hard-linked so the run lives on disk once) as the version `fleet-<id>.run-<n>`.

A stopped fleet's hot data (VM disks, volumes, transcripts) stays on the machine for `storage.hot_disk_retention_s` (default 28,800 seconds / 8 hours). While those hot disks are still on the machine, `multiplet resume` continues the fleet directly. Once the retention window elapses and the saved run is verified, the hot disks are released: `multiplet download`, the fleet's files, `multiplet archive` and seeding a new fleet from the saved run continue to read the saved copy, while `multiplet resume` refuses with `run_archived` (mount the saved run as a dataset into a new fleet instead). Deleting the fleet erases the saved copy with it (node/api/SPEC.md "Public API").

Disk watermarks (`storage.admission_watermark_pct`, `storage.reclaim_watermark_pct`, `storage.stop_watermark_pct`; imported from `storage.cold` in `platform.json`) protect the data filesystem: above 85% full new starts wait, above 92% stopped fleets are released early, and above 97% the fastest-growing running fleet is stopped (reason `disk_full`; `resume` continues it once there is room). Lower them on a disk shared with other work.

## Decision 5: what agents may reach on the network

This is set per fleet, in the fleet file (`network`); the node only decides what is possible.

- By default a fleet's VMs reach each other and nothing else. Internet access is asked for per
  group (`egress: internet`, or an allow list of hosts) and always goes through a per-fleet
  proxy that records the requests.
- A node publishes no guest ports unless the operator sets `publish.addresses` in
  `platform.json`. Leave it unset unless a fleet must serve something to the outside (a game
  server, a web app under test).
- `egressSourceIp` sends fleets' outbound traffic from a dedicated address. Set it when fleets'
  traffic should be distinguishable from the machine's own.

## Decision 6: memory beyond the guarantee

**Recommendation:** Reserve the RAM your workload actually needs directly with `memoryMiB` and leave `memoryLimitMiB` unset unless you have a specific reason to pack spiky workloads that can tolerate reclamation under host pressure.

A VM states a guaranteed memory (`memoryMiB`) and may optionally state a higher ceiling (`memoryLimitMiB`). When a workload is mostly idle and only briefly spikes (e.g. compiling or testing) and can safely be reclaimed or restarted under host pressure, a smaller guarantee with a higher ceiling lets more VMs pack onto one host:

```yaml
vm: {vcpu: 2, cpuQuota: 0.5, memoryMiB: 1024, memoryLimitMiB: 4096}
```

The guest kernel's overhead for its whole ceiling comes out of the guarantee, so a VM that
bursts guarantees at least 512 MiB plus 32 MiB per GiB of ceiling, and its ceiling is at most 8
times its guarantee (4 GiB for a 32 GiB ceiling). A node admits at most 4 times its memory pool
of burst (ceilings less guarantees) in all.

Placement counts only the guarantee. For bursting above it to be safe on a full node, the
memory reclaimer (`reclaim.enabled`, imported from `memoryReclaim.enabled`) is **enabled by
default** (`true`). With it on, idle guest memory is taken back when the host runs short, and in
the last resort a VM is restarted at its guarantee. If you turn it off (`sudo multiplet config set
reclaim.enabled false`), VMs stay at their guarantees and cannot burst above `memoryMiB`.

Burst is lent only from memory that no guarantee holds, and never into the margin the reclaimer
keeps free (`reclaim.floor_mib` plus `reclaim.hysteresis_mib` of the host's available memory).
A node whose guarantees fill its memory pool therefore has no burst to lend, however little of
those guarantees is in use: leave room beside the guarantees for the bursts you expect.

**Which to choose:** leave `reclaim.enabled` at its default (`true`). Set `memoryLimitMiB` only
on VMs whose workloads are spiky and can tolerate reclamation under pressure.

## Limits for whoever uses the node

`multiplet limits` publishes what a fleet file must fit: at least 512 MiB and at most 16 vCPUs and 32 GiB per VM,
4,096 agents per fleet, 30 days of lifetime, and the disk values above. Its `registry` lists
every limit with its value here, who set it (the default, this node, or the operator for your
organization) and the most it could ever be.

Those four are defaults, and a node may change its own in `platform.json`:

```json
"limits": {"max_agents_per_fleet": 512, "max_vm_memory_mib": 65536}
```

A small node lowers what it will take; a large one raises a limit, up to the hard maximum
(10,000 agents per fleet, 32 vCPUs and 1,048,576 MiB per VM; `max_lifetime_s` can only be
lowered). The node refuses to read a `limits` section with an unknown name or a value out of
range and names the key. `release-tree check-host` also checks the configuration. The other limits a node sets
live with what they configure: `diskQuota`, `publish.maxPortsPerFleet` and
`modelEndpoints.maxAdmission`.

A fleet file's size has fixed limits, the same in the CLI, the control plane and the node,
because its text is copied: the command into every agent's task, an app's config into every
agent of the app, the whole fleet with its groups written out into what a node stores.

| Limit | Value | Bounds |
|---|---|---|
| `max_command_bytes` | 32 KiB | `spec.command` (UTF-8 bytes). |
| `max_prompt_bytes` | 32 KiB | One agent's prompt: its group's `prompt`, then its own. |
| `max_app_config_bytes` | 16 KiB | One app's `config` as JSON, or an inline app's `props` (the session app's config is checked field by field). |
| `max_spec_bytes` | 32 MiB | The whole fleet as JSON with its groups written out as agents and VMs, and a fleet file with its YAML aliases (`&name`, `*name`) written out. |
| `max_spec_depth` | 64 | Levels of nested objects and lists. |
| `max_runtime_config_bytes` | 256 MiB | The agent runtime configuration a node writes for one start of a fleet: every agent's entry has its own copy of the command, its prompt and its app's config, so a start over this fails with the limit named. |

Text must be Unicode: a lone surrogate (`"\ud800"` without its pair) anywhere in a fleet
file is refused. Long material belongs in a file in a volume (a local directory as the
volume's seed, `storage.shared.seed: DIR` for the default `/shared`; `multiplet run` pushes it
as a dataset version) that the command points to.

On a single machine the node's limits (`multiplet limits`, set in its configuration store) bound
every fleet. Limits per organization (one fleet, all of an organization's fleets together, its
dataset storage) are a hosted-service feature.

## Settings you can ignore at first

`resourceContract` (derived by the installer from the CPUs: which CPUs run the controller, the
agent harnesses and the VMs), `hostCpuWeights`, `harnessAdmission`, `health`, `apps`,
`jailIds`, `readiness`, `extraBootArgs`, and the fold and summary settings of the models a node provides.
Their defaults suit a first node; operations.md documents each.
