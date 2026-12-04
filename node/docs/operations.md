# Running a node

See [execution authority](execution-authority.txt) for control ownership, local
enforcement, usage receipts, repair and coordinated migration/rollback.
See [host resource contract](resource-contract.md) for CPU minima, backed RAM
grants, separate harness budgets, recovery and managed-host activation.

A node is one Linux host that runs fleets in Firecracker VMs, with the agents' harness on the host and any OpenAI-compatible or Anthropic model endpoint (including local SGLang/vLLM) for inference. This guide covers installing, configuring and operating one.

## Requirements

`sudo ROOT/app/bin/release-tree check-host PLATFORM.json` checks all of these at once
and prints the fix for each. The native release tool runs it before preparing a release.

- Linux with KVM, cgroup v2 (cpu, cpuset, memory and pids controllers) and IPv4 forwarding enabled.
- XFS with reflinks (VM disks and images are reflink copies) mounted with
  `prjquota` (each fleet's disk quota is an XFS project quota; see
  [Disk quotas](#disk-quotas)): `controlRoot`, `hostRoot` and the golden image on
  that one filesystem. ext4 has no reflinks and btrfs no project quotas. Without a
  spare disk, a sparse XFS file works (4 TiB costs only what is written):

  ```bash
  sudo truncate -s 4T /data/multiplet-xfs.img
  sudo mkfs.xfs -m reflink=1 /data/multiplet-xfs.img
  sudo mkdir -p /data/multiplet && sudo mount -o loop,discard,prjquota /data/multiplet-xfs.img /data/multiplet
  ```

  and a `data-multiplet.mount` unit (`What=` the file, `Options=loop,discard,prjquota`,
  `WantedBy=local-fs.target`) to mount it at boot. A disk partition instead gets
  an `/etc/fstab` line such as `UUID=... /data/multiplet xfs defaults,prjquota 0 2`.
- xfsprogs (`xfs_quota`, `xfs_io`).
- Firecracker, its jailer, a guest kernel and a golden ext4 root image: `images/fetch.sh DIR`
  downloads the pinned Firecracker and jailer (v1.17.0) and kernel (6.18.51) and checks their
  sha256; `sudo images/build-golden.sh DIR/golden.ext4` builds the image (Ubuntu
  24.04 with the agents' toolchain, about 6 minutes; needs `debootstrap`).
- NFS-Ganesha 4.3 with its VFS backend (Ubuntu 24.04's `nfs-ganesha` and `nfs-ganesha-vfs`; every fleet runs its own server, see Shared storage), and no kernel NFS server running (`nfs-kernel-server` may stay installed but `nfs-server.service` must be disabled and not running), xfsprogs (`mkfs.xfs`, `xfs_quota`) and the loop driver with `losetup --direct-io` (util-linux 2.30 or later): every exported directory is an XFS image of its own (Shared storage), NFS client tools, iproute2 (with `tc` flower, matchall, mirred and police; the `veth`, `tun`, `sch_ingress`, `cls_matchall` and `act_mirred` modules), iptables and ip6tables, conntrack, numactl and OpenSSH.
- nftables (`nft`) for per-group VM reachability (`network.peers`, `expose`): the node advertises `peer_policy` only where `nft` is installed. Every harness also runs under egress rules that match its cgroup (`socket cgroupv2` in the output hook; Ubuntu 24.04's kernel and nftables 1.0.9 have it, and the kernel network test checks it): a node that cannot install them starts no harness.
- e2fsprogs (`e2fsck`, `debugfs`) and util-linux (`unshare`, `setpriv`, `prlimit`): a fleet's key is written into its built image, which a setup VM wrote, without mounting it. Both tools parse that guest-written filesystem, so they run confined (`images.image_tool`): as uid and gid 2147483647 (no account; nothing else uses it), with no groups, capabilities or new privileges, in their own mount, network, IPC, UTS and PID namespaces, with at most 300 s of CPU, 2 GiB of address space, a bounded task limit (`cpus * 4`, clamped to `32..=1024`, to accommodate `libext2fs` 1.47+ bitmap threads), no core and no file grown past the image, given the image only as an inherited descriptor (`/proc/self/fd/N`). For the run the image file is that uid's, 0600; its owner and mode are restored after.
- The native `multiplet-egress` executable handles per-fleet internet access. It runs as `multiplet-proxy` with no supplementary groups or capabilities. The service installer creates that account.
- A Rust toolchain on the machine that builds the release.
- An SGLang endpoint or another supported backend for the named models the node provides.

The native host checks its PNG, JPEG and WebP codecs before binding its socket.
New guest images include ImageMagick for resizing previews.

Image validation is an explicit `view_image_v1` machine-result intent; arbitrary
shell output is never guessed to be an image. The node validates immutable
captured bytes before publishing the durable final tool result. Each worker
accepts at most 5 MiB, 4,194,304 pixels/frame, 128 frames and 128 MiB of cumulative
decoded RGBA-equivalent pixels. Full-frame decoding is mandatory. Workers have
192 MiB address space, 4 CPU seconds and 5 wall seconds; two shared host-owned
flock slots under `<controlRoot>/image-validation` bound decoders across fleets.
A busy pool waits at most two seconds, then returns an actionable text error.
Resource limits can refuse a valid image: reduce dimensions/frames and retry.
No failed image is projected to the model. PNG/JPEG/WebP bytes are unchanged on
success; the app requires a v1 node-validation receipt and refuses older nodes.

Image execution records retain `capture.json` before validation and `result.json`
afterward. A crash during validation may revalidate the captured bytes, never
repeat SSH. A crash before a durable capture reports uncertainty. A durable final
result, including its exact validation receipt, is reused without revalidation
or policy changes on replay. The capture is internal unvalidated evidence, not
a successful image result. Existing pinned v2 apps do not issue this new intent;
keep their bundles/journals separate rather than rewriting their tool history.

## Configuration: platform.json

Host-specific settings live in `/data/multiplet/platform.json` by default.
`node/examples/platform-gpu-node.json` illustrates a GPU node configuration, and
`node/examples/platform-dev-mock.json` shows a minimal development configuration.
For tunables imported from the platform file, use the [configuration store](../../docs/config-reference.md)
to see their current names, values and defaults.

| Key | Meaning |
|---|---|
| `controlRoot` | Controller state: SQLite database, projects, telemetry |
| `hostRoot` | Host service state: allocations, jobs, sockets, admission daemons; the control socket is `<hostRoot>/control.sock` |
| `goldenImage`, `kernel`, `firecracker`, `jailer`, `guestBoot` | VM assets. `jailer` is required: every VM runs under it ([VM isolation](#vm-isolation-the-jailer)) |
| `jailIds` | Optional `{base, count}`: the uid/gid range jailed VMMs run as (default 1900000000 and 65536). No user, group or `/etc/subuid` range may overlap it (preflight checks) |
| `harnessBinary`, `appView`, `tokenizer` | Harness binary and its session view and tokenizer |
| `apps` | Optional extra Affordance apps agents may name with `app` (`crates/nodecore/src/apps.rs`): `{name: {view, entry?, machine?: optional\|required\|none, description?}}`. `session` (the `appView`) is always offered. Advertised in the driver's capabilities receipt and node `info.apps` without view paths |
| `capacity` | `cpu`, `memoryMiB` and `vms` available to fleets, and optional per-NUMA `nodes` (grammar below). The node's one capacity: controller admission and host placement both read it, and `memoryMiB` is also the kernel cap on the VM pool and harnesses together (VM pool `memory.max` = `memoryMiB` less the harness reservations). When deploy derives the `resourceContract`, it sets `cpu` to the worker pool if unset or larger. Restart the node services after changing it |
| `reserveHostCpus`, `inferenceCpus` | Optional; read only when deploy derives the `resourceContract` (remove `resourceContract` to derive it again). `reserveHostCpus: N` keeps the first N CPUs for the host's own work (a shared workstation); `inferenceCpus` lists a local model server's cpuset. Neither is in any Multiplet pool |
| `hostReserveMiB`, `vmOverheadMiB`, `harnessBaseMiB`, `harnessFloorMiB`, `agentOverheadMiB`, `toolTransportMiB` | Reservation knobs. A VM reserves its guest RAM plus `vmOverheadMiB`. A harness reserves `harnessBaseMiB + max(harnessFloorMiB, agents × agentOverheadMiB) + slots × charge` (`placement.harness_memory_mib`). `slots` is `harnessRuntime.execThreads` when that is a positive integer, otherwise one per agent. `toolTransportMiB` is the per-slot guarantee (default 32, what an in-flight command holds; large results burst into the base). `0` disables that term. See `node/docs/harness-tool-transport.md` |
| `multipletMemoryMiB` | Optional. `MemoryMax` of `multiplet.slice`, the one parent of everything Multiplet uses (VM pool, harnesses, host services, the node's daemons). Default `capacity.memoryMiB + hostReserveMiB`; at least `capacity.memoryMiB + hostReserveMiB / 2` (the services' cap). Re-run `bin/release-tree install-services` after changing it |
| `hostCpuWeights` | Optional. Host-wide CPU weights the installer sets, by slice: `{"system.slice": 1000, "user.slice": null}` by default. `system.slice` at 1000 keeps the VMs (in `multiplet.slice`, weight 100) 1:10 against system services, docker included; `null` leaves a slice to systemd and the operator. `user.slice` is never lowered below systemd's 100: a workstation node can raise it (e.g. 1000) so terminals are not starved under fleet load. A slice with the operator's own `CPUWeight` (`systemctl set-property`, or a drop-in of theirs) is left alone. Re-run `bin/release-tree install-services` after changing it |
| `memoryReclaim` | Burst-RAM reclaimer settings; enabled by default (`reclaim.enabled = true`). `floorMiB` (default `max(2048, hostReserveMiB / 2)`) is the host floor: the MemAvailable the reclaimer defends and, enabled or not, what admission keeps free after backing every guarantee (`placement.host_room`: other fleets' untouched guarantees plus the floor must fit in free RAM; burst above guarantees counts once the reclaimer can take it back). `hostReserveMiB` itself is not charged against MemAvailable: what Multiplet's services hold is already outside it. Also `hysteresisMiB`; the deadline and restart limit are store keys only (`reclaim.deadline_s`, `reclaim.restart_limit`). See "Resources and placement" |
| `diskModel` | How a fresh VM disk is made. `clone` (default): a reflink copy of the image. `overlay`: the image is attached read-only and shared by every VM of it, plus a small per-VM writable ext4 (`upper.ext4`, a reflink of an empty template under `<hostRoot>/disk-templates`); agent-boot mounts an overlayfs root. Existing disks keep their model; images whose agent-boot predates `overlay-root` fall back to `clone`. `overlayUpperMiB` sizes the writable disk (default: the image's size) |
| `readiness` | `auto` (default): wait for agent-boot's `MULTIPLET_READY` line on the serial console without holding a host slot, then confirm once over SSH; older images are polled over SSH. `ssh`: always poll SSH |
| `extraBootArgs` | Appended to every guest's kernel command line. `quiet i8042.noaux i8042.nomux i8042.nopnp i8042.dumbkbd` (`vms.FAST_BOOT_ARGS`) cuts about 2 s from each boot; `quiet` hides non-error kernel and systemd lines from `console.log` |
| `harnessAdmission` | Cap on concurrent model calls per endpoint for endpoints whose `models` entry sets no `admission`; an integer, default 1024. See [Model admission](#model-admission) |
| `harnessSummary` | `maxNewTokens` (default 4096) and optional `temperature` of summary renders. A `models` entry's `summary` overrides them. No temperature is sent unless configured: hosted reasoning models (OpenAI Responses, Anthropic with thinking) refuse one. On `anthropic` and `responses` models the summary render also sends the provider's "no tools" `tool_choice`, since their bindings send the agent's tools with every request. A refused summary render, or a reply without summary text, skips that fold (logged as a `summary_failed` event) and the agent continues |
| `models` | The named models this node provides: each key is a name a fleet file writes (`model: NAME`), never an endpoint, and the node reports each model's health (its endpoint accepts a connection) to its control plane, which places fleets where their models are healthy. A fleet author does not see where a name comes from: an organization can also register a name at the control plane (`multiplet model set`: an endpoint and an optional key, used before a node's model of the same name), while a model provided here can do more (its own tokenizer and template, adapters, admission shared by every fleet, a cache budget). Per entry: `mode` (`local-sglang` default, `remote`, `vllm`, `openai-chat`, `anthropic`, `responses`, `mock`), `name`, `url`, ranks and sampling. Each mode accepts only its own fields; see [OpenAI-compatible chat backends](#openai-compatible-chat-backends), [Anthropic Messages backends](#anthropic-messages-backends) and [OpenAI Responses backends](#openai-responses-backends). Optional per-model harness settings override the platform ones: `tokenizer`, `template` (the model binding's template app, which Affordance's `ModelContext` renders the session with: `deepseek_v41` default, `glm53`), `templateOptions` (Multiplet defaults to `keep_replies: true` for both native templates. Each past reply keeps its generated token IDs, including thinking and tool calls, so the model server can reuse the previous prompt and reply from its prefix cache. Set `keep_replies: false` to render past replies as the model publisher does. Both templates accept `reasoning_effort`; `glm53` also accepts `clear_thinking`, and `deepseek_v41` accepts `enable_thinking` and `drop_thinking`), `maxNewTokens`, `summary` (over `harnessSummary`), `fold` (session.tsx context-fold thresholds in that tokenizer's tokens: `c_hi`, `c_lo`, `min_freed`, `cooldown`, `keep_recent`; unset keys keep the app's defaults, 64000/24000/16000/4000/3; a fleet's `spec.apps.session.config.fold` overrides them per key), `contextTokens` (the model's context length: the binding's Affordance `context`, so every prompt is laid out in `contextTokens - maxNewTokens` and one that does not fit is never sent; the session app folds from 75% of that window when `c_hi` is higher, and its history drops whole turns past 85%; without it there is no window) `admission` (over `harnessAdmission`, for the endpoint at that `url`), `cache` (the endpoint's model cache budget, see [Model cache budget](#model-cache-budget)) and `prices` (see [Pricing hosted calls](#pricing-hosted-calls)). A fleet picks one by name (`model: NAME`); one SGLang port per model serves families side by side. A hybrid fleet's agents may name other models (a group's `model`, capability `agent_models`): each agent then runs on its own model's endpoint, tokenizer, `maxNewTokens`, template and fold. A hosted (`openai-chat`) model's `admission` is keyed by its `url` and provider `model`, so two models behind one router (two models through one router) keep separate fixed limits; a hybrid fleet uses at most one managed SGLang endpoint. The driver advertises the models when `multiplet-host` starts: restart it after adding one |
| `health` | No longer read (a warning): node health is `GET /healthz` and `GET /metrics` on the admin port ([docs/health.md](../../docs/health.md)). |
| `service` | `user` (the account that runs the node server and telemetry and owns the control socket; default the owner of `controlRoot`) and `port` (the local admin endpoint on 127.0.0.1, default 8118). There is no `bind`: the node dials in to its control plane |
| `imageStoreBytes`, `imageStoreIdleDays`, `imageStorePrebuiltDays` | Optional. The built-image store's budget in bytes (default 15% of the filesystem that holds `controlRoot`), the days after which an unused image is evicted even under the budget (default 30; 0: never for idleness alone), and the days an image named by a build request is held after its last use (default 30). See [Image store](#image-store) |
| `egressSourceIp` | Optional source address for fleet egress through a dedicated secondary NIC configured with source-based policy routing. Off when unset |
| `limits` | Optional. This node's own fleet limits, where they differ from the defaults: `max_agents_per_fleet` (default 4096, at most 10000), `max_vm_memory_mib` (32768, at most 1048576), `max_vm_cpu` (16, at most 32) and `max_lifetime_s` (2592000, which is also the most). A small node lowers one, a large one raises one; the node enforces and publishes them (`/info` `limits`, `multiplet limits`). An unknown name, a value that is not an integer or one out of range stops the node reading its config with an error naming the key. The limits registry (`crates/spec/src/limit_registry.rs`) has every limit; the others a node sets are in `diskQuota`, `publish.maxPortsPerFleet` and `modelEndpoints.maxAdmission`. |
| `modelEndpoints` | Optional. `allow`: addresses (CIDRs) or host names a fleet's own model endpoint may use although private; every harness may connect to them (the names' addresses as resolved when it starts; see [Harness egress](#harness-egress)). `maxAdmission` (default 256, at most 4096): the most concurrent calls a fleet may ask for at such an endpoint (published as `limits.max_endpoint_admission`); a fleet asking for more is refused at validate and create. |
| `publish` | Optional. Where fleets may publish guest ports (`network.ports`; fleet/v1 `network.groups.<g>.publish`). `addresses`: the only `hostIP`s a fleet may use (default none: **the node publishes no ports**; a loopback, link-local, multicast, reserved or fleet-network (`10.128.0.0/9`) address is refused). `hostLocal`: those of `addresses` where the host's own processes are redirected to the guest too (an `OUTPUT` DNAT rule; default none: published ports serve the network and guests only). `maxPortsPerFleet` (default 16, at most 64) is published as `limits.max_published_ports` (0 without `addresses`). `reservedPorts`: host ports kept for the node beyond the derived ones: `service.port` (default 8118), the port of every `models.*.url` (an implicit 80/443 only when the URL is on this host) and the egress proxy range 28000-28999. Checked at submit and validate, and again by the host before it writes any rule; a stored fleet whose binding the policy no longer allows fails its next start or resume with the reason, and its stop and end still work |
| `diskQuota` | Optional; see [Disk quotas](#disk-quotas). `fleetMiB` (default 16384) + `vmMiB` (1024) per VM and `fleetInodes` (1000000) + `vmInodes` (10000) per VM are the limits of a fleet without `storage.quota`; `maxMiB` (4194304) and `maxInodes` (67108864) cap every fleet and are published as `limits`; `reserveMiB` (default 5% of the filesystem) is the free space admission never hands out; `stopHeadroomMiB` (1024) and `stopHeadroomInodes` (10000) are what a start and a stop may write above the limit; `journalMiB` (1024) and `journalAgentMiB` (64) per agent are what admission keeps for a running fleet's journals and resume records (Multiplet's overhead, outside its limit and never limited itself); `growthIncidentGB` (1000) is the step of a fleet's overhead that raises an `incident.storage_growth` (0: never); `buildMiB` and `buildInodes` (default: `fleetMiB` and `fleetInodes`) are what a standalone image build's workspace may hold beyond twice its image's disk size |


### OpenAI-compatible chat backends

`mode: openai-chat` binds any OpenAI-compatible `POST {url}/chat/completions` API
(vLLM's OpenAI server and other servers you run) through Affordance's stock `chat` client.
There is no provider-specific code: the provider is only configuration. A node can
define any number of these models; a fleet selects one by name (`model: NAME`),
and a fleet naming a model that is neither registered nor provided by a node is refused.

A model the node provides is offered to every organization granted the node, and its calls
use the node's credentials. Do not point one at a paid provider account: an organization that
wants another provider brings its own endpoint and key (a fleet's model endpoint with
`key: {secret: NAME}`, see node/api/SPEC.md "Model endpoints", or `multiplet model set`).

| Field | Meaning |
|---|---|
| `url` | API base, `http(s)`, without `/chat/completions`, credentials, query or fragment |
| `model` | The provider's model selector (also the advertised name) |
| `key_file`, `key_name` | Credential source: an absolute path on the node to a `NAME=value` file (`export` allowed) and the variable name. Required (use any placeholder value for a server without auth). The file must be a regular file with no access for other users (`chmod 600`/`640`). The node checks only its metadata; the runtime reads it at call time and sends it only as `Authorization: Bearer`. The key is never written into `affordance.json`, captures or logs; rotate it in place |
| `headers` | Optional fixed, non-secret request headers (for example a client name); `Authorization` and `Content-Type` belong to the binding |
| `stream` | Optional; stream the provider reply |
| `request_timeout_s` | Whole-request timeout (Affordance default 600) |
| `sampling` | Default sampling fields placed at the top level of the request; per-call values override |
| `provider_options` | Fixed provider extensions copied to the top level of the request (for example vLLM `chat_template_kwargs`). Affordance refuses protected fields (model, messages, tools, stream, limits, auth) |

Harness keys also apply: `tokenizer`, `maxNewTokens` (sent as `max_tokens`),
`summary`, `fold` and `admission` (the concurrent-request cap for this model's
endpoint). The template is always `messages` (implied); `templateOptions`,
`adapters`, `name` and `ranks` are refused. Prices and dollar budgets are not
model-client settings: spending is controlled by the host. The
tokenizer only encodes the JSON prompt/reply locally and estimates context size; any
installed tokenizer works, but fold thresholds are measured in its tokens.

A local vLLM OpenAI server (`vllm serve Qwen/Qwen3-32B --port 8000`):

```json
"local-qwen": {
  "mode": "openai-chat",
  "url": "http://127.0.0.1:8000/v1",
  "model": "Qwen/Qwen3-32B",
  "key_file": "/etc/multiplet/secrets/vllm.env",
  "key_name": "VLLM_API_KEY",
  "request_timeout_s": 1800,
  "tokenizer": "/data/multiplet/app/runtime/tokenizers/Qwen__Qwen3-32B.json"
}
```

Chat backends have no SGLang admission daemon, images
or LoRA adapters.

### Anthropic Messages backends

`mode: anthropic` binds the Anthropic Messages API (`POST {url}/v1/messages`) through
Affordance's stock `anthropic` client. It takes the same fields and harness keys as
`openai-chat` with these differences:

| Field | Meaning |
|---|---|
| `url` | Optional; default `https://api.anthropic.com`, without `/v1/messages` |
| `key_file`, `key_name` | As for chat; the runtime sends the key only as `x-api-key` |
| `headers` | Fixed non-secret headers such as `anthropic-beta`; `x-api-key` and `anthropic-version` belong to the binding |
| `cache_ttl` | `5m` (default) or `1h`: the TTL of the prompt-cache breakpoints |
| `retry` | What a failed call does: `{for_s, wait_s, on, refused}` (Affordance's retry policy). Unset: tried again for 7 s, about three resends, honouring `retry-after` |
| `provider_options` | Request fields such as `thinking`, `output_config` (`effort`), `metadata` |

Prompt caching needs no configuration: the binding marks the tool list, the system prompt
and the newest history block before the live screen, so each turn reads the previous turn's
prefix. Thinking blocks travel back unchanged as the reply's opaque `provider_state`; the
session app clears it when a fold drops a reply's reasoning. Captures and archives report
input as uncached input + cache writes + cache reads, with cache reads as `cached`. The
runtime must declare the `model_anthropic_messages` feature (`node/runtime/affordance.lock.json`);
otherwise configuration is refused.

Example Anthropic backend configuration with optional provider controls:

```jsonc
"claude-sonnet": {
  "mode": "anthropic",
  "model": "claude-sonnet-4-5",
  "key_file": "/etc/multiplet/secrets/anthropic.env",
  "key_name": "ANTHROPIC_API_KEY",
  "headers": {"anthropic-beta": "example-beta-feature"}, // placeholder beta header name
  "provider_options": {
    "thinking": {"type": "adaptive", "block_binding": {"prefix_mismatch_behavior": "drop_block"}},
    "output_config": {"effort": "high"}
  },
  "maxNewTokens": 32000,
  "request_timeout_s": 1800,
  "prices": {"input": 4, "cacheRead": 0.2, "cacheWrite": 5, "output": 20},
  "admission": 8
}
```

### OpenAI Responses backends

`mode: responses` binds the OpenAI Responses API (`POST {url}/responses`) through
Affordance's stock `responses` client: native reasoning (encrypted and replayed with
`store: false`), function tools answered by the provider's `call_id`, and a stable
per-agent `prompt_cache_key`. It takes the same fields as `openai-chat`, except:

| Field | Meaning |
|---|---|
| `url` | Optional; default `https://api.openai.com/v1`, without `/responses` |
| `strict_tools` | Ask the provider for strict tool-schema validation (default false) |
| `retry` | What a failed call does: `{for_s, wait_s, on, refused}` (Affordance's retry policy). Unset: tried again for 7 s, about three resends, honouring `Retry-After` and rate-limit resets |
| `provider_options` | `reasoning`, `text`, `prompt_cache_options`, `service_tier`, ...; `max_output_tokens`, `store` and `include` belong to the binding |

The runtime must declare the `model_openai_responses` feature.

```json
"gpt": {
  "mode": "responses",
  "model": "gpt-4.1",
  "key_file": "/etc/multiplet/secrets/openai.env",
  "key_name": "OPENAI_API_KEY",
  "provider_options": {"reasoning": {"effort": "high", "context": "all_turns"}, "text": {"verbosity": "low"},
                       "prompt_cache_options": {"ttl": "30m"}},
  "prices": {"input": 2.5, "cacheRead": 0.1, "output": 10,
             "longContext": {"above": 272000, "input": 5, "cacheRead": 0.2, "output": 15}},
  "admission": 8
}
```

### Pricing hosted calls

Anthropic and OpenAI report no cost in their responses, so a run's model cost would show as
$0. A `models` entry's optional `prices` (USD per million tokens: `input` and `output` required,
`cacheRead` and `cacheWrite` default to `input`; `longContext: {above, ...}` replaces rates
for prompts over `above` tokens) is written to the fleet's `runtime/models.json`. The run
archive and the live viewer price each call without a provider-reported cost from its usage:
uncached input, cache reads, itemized cache writes and output. These are observations, not
limits: the node enforces no spend cap.

### Model admission

Each managed SGLang endpoint has one cap: the most model calls that all fleets on
this node using it may have in flight there at once. Set it on the endpoint's `models`
entry, one integer:

```json
"local": {"mode": "local-sglang", "url": "http://192.0.2.10:30001", "ranks": 8, "admission": 2560}
```

Entries that share a url must give the same cap. An entry without `admission` takes
platform `harnessAdmission`, else 1024. (The earlier policy mapping,
`{"initial", "minimum", "maximum", ...}`, is still read: its `maximum` is the cap and
its tuning keys are ignored. There is no adaptive dial any more.)

For a managed SGLang endpoint one detached daemon per endpoint
(`<hostRoot>/model-admission/<url hash>/`) splits the cap among the live fleets by
agent count, at least one slot each, and writes each fleet's `agents/model_inflight`;
the harness applies its share within 2 s. Calls past a fleet's share wait in its
own harness gate, first in first out within each data-parallel rank: at the node,
counted by the observer as `model.admission`, not in SGLang's queue (`model.queue`).
A fleet that stops returns its share within 10 s. Hosted endpoints
(`openai-chat`, `anthropic`, `responses`) have no daemon: their cap applies to each
fleet separately.

To change a cap on a running node without stopping a fleet: edit the `models` entry in
`/data/multiplet/platform.json`, preview with
`sudo ROOT/app/bin/resource-io reload-admission ROOT/platform.json`, then add `--apply`.
It rewrites the endpoint registries and restarts their native workers. Calls in
flight finish, and the new caps apply to subsequent calls. A fleet start between
the edit and the reload is refused while the registry and config differ. Record
the new cap in your deployment configuration as well.

The cap is per node. When fleets on two nodes use one model server, each node caps its
own fleets and the server sees the sum. Set the server's budget once, at the external control plane: it grants
each linked node a part in proportion to its agents there, every 3 s, and never more in all
than the total. The grant replaces the entry's `admission` and `cache.share` for that
endpoint (`<controlRoot>/model-grants.json`, written by the node service; the endpoint's
daemon applies a change within a second, and `state.json` shows `reason: grant`, the
`grant` with its `total`, and the fixed `cap`). A node cut off from its control plane keeps
its grant 120 s, then it decays toward its floor (the excess halves every 60 s). Without a
grant (a standalone node, or a server the control plane does not list) the entry's fixed
`admission` and `cache.share` apply, as below. `GET /node/v1/admission` shows the demand
and what is in effect.

### Model cache budget

The cap bounds a server's concurrency; the model cache budget bounds its KV cache. A
fleet starts only if the KV its agents are expected to hold at steady state fits the
endpoint beside the fleets already there; otherwise it waits in the queue as
`waiting for host capacity: model cache budget: ...`, naming the rank that is full,
like a fleet waiting for memory. It is checked before any VM is placed, for a start,
a recovery and a restarting resize; a restart no larger than what the fleet holds
never waits, and nothing running is ever stopped.

- **Expected context** per agent: `contextFraction` (default 0.85) x its fold threshold,
  `c_hi` (the fleet's `apps.session.config.fold`, over the model's `fold`, over the
  session's 64000), or 75% of the window when `contextTokens` makes that lower.
  In practice the steady mean prompt stays below `c_hi`; `c_lo` does not set it.
- **Budget** per data-parallel rank: the server's KV pool per rank (SGLang
  `/get_server_info` `max_total_num_tokens`, read at most once a minute and kept as
  last known; or the entry's `cache.tokensPerRank`) x (1 - `buffer`, default 0.10)
  x `share`. Agents are pinned to a rank, and placed on the rank with the fewest
  expected tokens, so each rank is its own budget. A hybrid-SWA server also bounds
  agents per rank: its `swa_prefix_tails` reusable prefix tails / `tailsPerAgent` (2).
- **Correction**: the endpoint daemon reads each running agent's last prompt from its
  trace every minute; a fleet holding more than its estimate is charged what it holds.
- **Several nodes on one server**: each node admits its own fleets within its `share`
  (default 1). With a grant from the control plane (above, Model admission), the
  grant's `cacheShare` is the share and follows the node's demand; a fleet larger than
  the node's share but within the server's total waits for the grant to grow. Without
  one, give each node its part, as with the cap: two nodes with caps of 2,048 and 512 on
  one server would take 0.8 and 0.2. Shares that add up to more than 1 over-admit the
  server, as caps that add up to more than it takes do.

```json
"local": {"mode": "local-sglang", "url": "http://192.0.2.10:30001", "ranks": 8, "admission": 2048,
          "cache": {"share": 0.8}}
```

Entries at one url must give the same `cache`. Other settings: `buffer`,
`contextFraction`, `tokensPerRank`, `prefixTailsPerRank`, `tailsPerAgent`, and
`enabled: false` to turn the budget off. With no pool size known (server unreachable,
never read, none configured) a start is not held by the budget, and the node logs
`cache-budget-unknown`. The endpoint's `state.json` shows each rank's `budget_per_rank`,
what the fleets are `charged` and what they `held` when last read.

## Install

The node lives in one directory, `ROOT` below (`/data/multiplet` by default):
`ROOT/app` (the code), `ROOT/platform.json`, and the paths it names. Install from
a checkout of this repository on the node:

1. Prerequisites: the packages under Requirements, and XFS with reflinks, mounted with `prjquota`, at `ROOT`.
2. VM assets: `images/fetch.sh ROOT/platform` and `sudo images/build-golden.sh ROOT/platform/golden.ext4`.
3. Write `ROOT/platform.json` using the Configuration section and `node/examples/platform-gpu-node.json`.
   The minimum fields are `controlRoot` (`ROOT/control`), `hostRoot` (`ROOT/host`),
   `goldenImage`, `kernel`, `firecracker`, `jailer`, `guestBoot` (`ROOT/app/platform/guest/agent-boot`),
   `harnessBinary` (`ROOT/platform/agents`), `appView`
   (`ROOT/app/runtime/views/multiplet/session.tsx`), `tokenizer`, `capacity`
   (`memoryMiB`, `vms`; `cpu` is derived), `hostReserveMiB`, `models` and `service`.
   On a shared machine, `reserveHostCpus` keeps CPUs for its owner. Put model
   tokenizer JSON files under `ROOT/shared/runtime/tokenizers/` (every release links
   `runtime/tokenizers` there, so `ROOT/app/runtime/tokenizers/` names them) and key files in a root-only directory.
4. Run `./install.sh --no-control-plane --root ROOT`. The installer checks the host,
   writes missing configuration, builds the native release and the pinned Affordance
   harness, then initializes the controller and installs the service units. See the
   [installer guide](../../docs/install.md#what-the-installer-does).
5. Join a control plane: on the control plane, issue a join token for the organizations it may serve
   (single-use, 15 minutes); on the node, as root, `sudo ROOT/app/multiplet --state ROOT/control
   join https://CONTROL -`, with the token on standard input (`-`: an argument would be in the
   process list; the token itself as the argument also works). It generates the node's Ed25519 key, writes the private key
   root-only to `/etc/multiplet/node-link.key` (`--key` to change it), sends only the public
   key, and writes `ROOT/control/link.json` (`lifecycle_authority: control-plane`). From then on
   the node is managed: only the control plane creates and runs its fleets, and the local CLI
   keeps read and ops commands ([Lifecycle authority](#lifecycle-authority-standalone-and-managed-nodes)).
   Join is refused while a fleet on the node is not stopped, and for a control plane URL that is
   not `https://` (`http://` only to the node's own loopback, for local tests). Then `sudo bin/release-tree install-services`,
   so the console unit loads the key (systemd `LoadCredential`) and dials in.
6. Open admission when ready: `ROOT/app/multiplet --state ROOT/control hold off`.

The node opens no port to the network. `multiplet-console` dials in to its control plane
over one WebSocket (through any HTTPS reverse proxy or tunnel) and answers
the node API on it; it reconnects by itself, and the
control plane resends what was in flight. Its local admin endpoint (`/v1/commands`,
`/healthz`, and `/cp/v1`) listens on 127.0.0.1 only: local accounts with access to the admin token
can call `http://127.0.0.1:8118` with `Authorization: Bearer` (or `multiplet login http://127.0.0.1:8118 --token-file ROOT/control/admin.token` for `/cp/v1`), while the state's
owner can run `multiplet node --state ROOT/control ...` directly. To move a node to another control plane, join again; the
operator there may revoke it. To make it standalone again, `multiplet
node unlink` (below).

Host-wide changes made by `bin/release-tree install-services` (deploy runs it, and lists
them before a first install): every Multiplet unit runs in a top-level
`multiplet.slice` (below), `system.slice` and `user.slice` get the CPU weights of
`hostCpuWeights` (default: `system.slice` at 1000, so every system service, docker
included, outweighs the VMs 10:1; `user.slice` untouched, and never lowered; a slice
the operator weighted with `systemctl set-property` is left alone), the packaged whole-host
`nfs-ganesha.service` and `nfs-ganesha-lock.service` are masked (each fleet's server
runs under multiplet-host instead), the kernel nfsd tuning of earlier versions is
removed (it is read only when `nfs-server` starts, so a running host is unchanged)
along with any dependency of a `multiplet*` unit, drop-in or `.wants` link on
`nfs-server.service`,
and needrestart defers restarts of the services listed below. The installer refuses
while a fleet with VMs still uses the kernel NFS server (started by an earlier
version): stop it first. Removing a node: disable the `multiplet-*` units, delete them and
`/etc/systemd/system/multiplet.slice`, these drop-ins (`/etc/systemd/system/{system,user}.slice.d/50-multiplet.conf`,
`/etc/needrestart/conf.d/99-multiplet-critical-services.conf`), `daemon-reload`,
then `ROOT`.

`sudo bin/release-tree install-services` alone rewrites the units of an installed
node. It prints the user and local address it used. Pass `--user` or `--port` to
override the config. A platform config with `service.bind` is refused: the node
listens on loopback only.

The installer also configures `needrestart` to defer restarts of Multiplet,
NFS, Docker and SSH services until a
coordinated maintenance window. Security package updates stay enabled. Package
maintainer scripts that restart services directly, explicit operator restarts,
and kernel reboots are outside this policy.

To apply only this policy on a running node, use
`sudo bin/release-tree install-services --restart-policy-only`. This command does
not read platform configuration, change units, contact NFS, or restart services.
The ordinary installer does restart services and must not be used as a repair
for a hung NFS shutdown. A blocked kernel NFS thread can survive service timeouts
and SIGKILL; collect its stack and assess recovery before retrying restarts.

The host API starts independently of NFS. Its capabilities and `/node/v1/info`
receipt include `storage` (`ready`, `checked_at`, `detail`, and `check`): ready when
the node can start a fleet's NFS server (`ganesha.nfsd` is installed). Each start
waits for its own fleet's server with a bounded `rpc-null` check, which tests NFSv4
responsiveness, not export correctness or guest data durability, and never touches
an NFS mount.
New lifecycle workers wait on a storage outage, without consuming fleet retry
budgets or marking image builds started. Completed receipts, host observations,
and durable messages remain accessible. An operation already inside a blocked
kernel call cannot be recovered by this check.

New VMs receive a deterministic `nfs.nfs4_unique_id` derived from their fleet UID
and VM ID. It remains unchanged across cold restarts and IP reallocations;
fleet-local hostnames alone are not globally unique NFS client identities.
Existing VMs must have their recorded current NFS identity. A missing identity
is rejected rather than booted through a previous protocol. Retire incomplete
incarnations and create current ones without deleting their data.

The node server prints the admin token's path (`<controlRoot>/admin.token`) and its control plane when it starts. `/v1/commands` accepts only the admin bearer token; being on a particular network grants nothing. The control plane holds only the node's public key; the node holds no control plane secret.

The node serves a dashboard at `http://127.0.0.1:8118/dashboard/` (sign in with its admin token): every fleet, paste-and-launch, each fleet's actions and the run viewer for every run (node/api/SPEC.md "Public API"); `multiplet view` (add `--live` for a running fleet) shows a run folder too. Operator actions (`hold`, `maintenance`, `maintenance-clear`, `authority-reconcile`, `capacity-set`) and reads (`overview`, `inspect`, `get`, `events`, `operations`, `queue`, `incidents`, `capacity`) are `multiplet node` commands on any node. Fleet commands (`submit`, `apply`, `stop`, `resume`, `extend`, `message`, `retry`, `restart-harness`, `priority`, `run-next`, `prepare`, ...) work only on a standalone node; see below.

## Lifecycle authority: standalone and managed nodes

A node has one authority for fleet lifecycle (api/SPEC.md "Lifecycle authority"), and
`multiplet node overview` shows it (`lifecycle_authority.mode`), as does the health report.

- **Standalone (`local`; no `ROOT/control/link.json`).** The
  operator runs everything: `multiplet run FILE --yes` (and the low-level controller verbs
  `multiplet node --state ROOT/control submit JSON`, `stop`, `resume`, `extend`,
  `message`, `retry`, ...), and the same verbs
  through the loopback HTTP API (`POST /v1/commands` or `/cp/v1`, with the admin token).
- **Managed (`control-plane`; after `join`).** Fleets are created and run only through the
  control plane, in an org: they are funded, metered, audited, visible in the console and
  copied to object storage. The local CLI and admin endpoint keep reads and node operations
  (`overview`, `get`, `events`, `operations`, `inspect`, `capacity`, `hold`,
  `maintenance`, `maintenance-clear`, `authority-reconcile`, `capacity-set`, ...); a fleet
  command is refused with the way in (`multiplet login <control-plane-url>` with an org's
  token, then `multiplet run FILE`). Operator work, such as administrative or test fleets, runs the same way,
  in an org of the operator's own on that control plane.
- **Stopping work on a managed node.** `hold on` stops new starts; `maintenance` stops
  every fleet node-wide (the control plane sees it; `maintenance-clear` resumes them). A
  single fleet on a managed node is stopped through the control-plane API, not locally: the
  control plane reconciles its stop accounting. A fleet the control plane did not create
  (`lifecycle_authority.unowned_fleets`, e.g. one submitted before the node was managed) has
  no external state to reconcile: `multiplet node stop NAME` works for it locally; resume and
  extend do not.
- **Standalone to managed:** stop every fleet, then `join`
  (refused while one is not stopped).
- **Managed to standalone:** hold the node at the control plane, stop its fleets there,
  then `multiplet node --state ROOT/control unlink` (refused while a fleet the control plane
  created is not stopped). It keeps the old link as `link.json.unlinked-<time>`. Restart
  `multiplet-console` so the link closes (until then the node refuses the control plane's
  writes), and revoke the node at the control plane.

## Services

| Unit | Runs as | Role |
|---|---|---|
| `multiplet-console` | service user | Controller, reconciliation loop, node API and admin API (`multiplet-node serve`). No capabilities (`CapabilityBoundingSet=` empty, `NoNewPrivileges`); `ProtectSystem=strict` with only `controlRoot` writable, `PrivateTmp`, `ProtectHome` (read-only when the release, state or platform file is in a home directory), `RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6 AF_NETLINK`, `SystemCallFilter=@system-service`. It reads the files guests write only through `multiplet-host` (operation `guest`) |
| `multiplet-host` | root | VM provider behind a mode-0600 Unix socket (`multiplet-host`); runs lifecycle operations as detached jobs, and opens guest-written files for the console (confined to the named fleet's exports; descriptors passed back over the socket). Owns the cgroup tree below its own group (`Delegate=yes`); the host service makes and caps the pools there |
| `multiplet-memreclaim` | root | Burst-RAM reclaimer; enabled by default (`reclaim.enabled = true`) |

Every unit runs in `multiplet.slice`:

```
multiplet.slice                 MemoryMax multipletMemoryMiB; MemoryMin the sum of guarantees (runtime)
  multiplet-console.service ...
  multiplet-host.service        Delegate=yes, MemoryMin=infinity
    daemon                      multiplet-host and its jobs, on the control CPUs
    vm-pool                     domains, fleets, VMs; memory.max capacity.memoryMiB less harnesses, no swap
    harness                     memory.max the sum of reservations (outside the VM cap)
      slot-<n>                  one fleet's harness at a time: memory.min its reservation, memory.max
                                four times it, its CPU weight and cpuset; kept when the harness ends
        <fleet-uid>             the harness's processes; no controller of its own
    services                    archive packer, egress proxy, conntrack; half of hostReserveMiB
    nfs                         every fleet's file server, memory capped together (an eighth to a quarter
                                of hostReserveMiB)
      <fleet-uid>               one fleet's server: a CPU quota and pids.max, no memory controller
    bulk                        bulk file I/O and the archive packer
```

**No group the node removes has a memory controller of its own and writes many
files.** When a group with one is removed, the kernel moves every inode the group
dirtied or cached to its parent's writeback. On kernels without the fix
"writeback: bound cleanup_offline_cgwb() rescans by rotating scanned inodes"
(Ubuntu 6.8 kernels before 6.8.0-149, for one) the move is quadratic in the inodes:
a million take about 40 s, tens of millions hours. Every unmount on the machine waits
for it, a service start with credentials included, and nothing reports it as hung
(see Unmounts below). So:

- a fleet's file server writes every file its guests write: its group has the cpu and
  pids controllers only, and memory is capped in `nfs` for every server together. A
  fleet's server can take more of that shared cap than another's (the others' page
  cache is reclaimed first), and an OOM at the cap kills the largest server, which its
  supervisor restarts (the guests recover within the grace period). A server's own
  memory is small beside the cap; the rest is page cache, which reclaim takes back.
  On a node whose servers started under an older release, new servers' groups get a
  memory controller (without limits) until no server runs: taking the controller
  away from `nfs` would offline every running server's at once. It is taken away at
  the first server start or stop that finds no server group left; stopping every
  fleet forces it.
- a harness writes a capture per model request and its journals, and needs a memory
  cgroup of its own (its reservation is protected, its cap keeps it from taking other
  harnesses' reservations, an OOM kills it whole): its memory cgroup is a slot of the
  harness pool that is never removed. When the harness ends its process group goes
  (no controller, nothing moves) and the slot is kept, protecting nothing, for the
  next fleet. The pool grows to the most harnesses the node has run at once; an idle
  slot holds its percpu bookkeeping (funded in the harness pool's cap). The page
  cache a fleet leaves in its slot is reclaimed when the slot is released (at most
  2 s, the rest under pressure), and a harness's cap (four times its reservation)
  is raised only for its heap (`anon` in the slot's `memory.stat`, plus 256 MiB),
  never for cache an earlier fleet left; a cap lowered under what the slot holds
  reclaims the excess first. A harness's egress rules match its own process group,
  new for every start.
- a VM's group keeps its memory controller (its guarantee, its cap and an OOM that
  takes the VM whole are the resource contract): the VMM writes a handful of files,
  its disks and console log, each one inode however large, so removing it moves a
  handful of inodes.
- the daemon, services, bulk and the pools themselves are never removed.

CPU weights keep the ratios of the old layout:
- The slice has the default weight (100), so VMs stay 1:10 against `system.slice`.
- The console and memreclaim services are at 1000.
- `multiplet-host`, which holds the VM pool, is at 100. Inside it, `daemon` is at 1000 against the pools.

Busy VMs therefore never outweigh the node's own services, preventing guest CPU load from starving host observations and control daemons.

The slice's `MemoryMax` bounds everything from boot, before any Multiplet process
runs. A node with VMs or harnesses in the old layout (`/sys/fs/cgroup/multiplet`,
`multiplet-harness`, `multiplet-services`) is not switched: deploy and
`release-tree install-services` refuse until it is drained (stop every fleet with the
installed version); live VMs are never moved between trees.

`multiplet-host` and `multiplet-memreclaim` use `KillMode=process`, so restarting them leaves VMs, harnesses and running jobs alone. Stopping a unit is not a fleet shutdown: hold the queue with `multiplet node maintenance` and wait for observed stop first.

Run exactly one controller per node. SQLite serializes controller commands; the host service serializes per-fleet lifecycle jobs and reservations with filesystem locks.

## Deploying changes

Rerun `./install.sh` from a clean product checkout to update a node. Use
`--no-control-plane` if it connects to a separate control plane. The installer
builds and seals the release before holding admission and preserves an operator's
existing admission hold.

On an installed node, the same operation can be run in two steps from a clean
checkout. Set `ROOT` to the node directory and `OWNER` to its database owner.

```bash
cargo build --locked --release -p multiplet-node --bin release-tree
target/release/release-tree prepare-upgrade "$ROOT" "$PWD/node"
```

The JSON receipt contains the exact prepared release name. Hold admission before
switching, then use the prepared tool and name.

```bash
sudo -u "$OWNER" "$ROOT/app/bin/multiplet-node" --state "$ROOT/control" hold on
sudo "$ROOT/releases/$RELEASE/bin/release-tree" switch-upgrade "$ROOT" "$RELEASE" --live
```

For rollback, pass the previous Rust release name to the same switch command.
Prepare is unnecessary for a release already on the node. Preserve the original
platform file through the first cutover if you need to roll back to a Rust
release built before it. Release switches require the current controller schema
and matching storage layout (`ops/layout.json`), except that a target adding a
registered layout feature runs its migration: drained only (`--live` is refused),
with the services stopped, as the database owner, before the target is activated.
The only registered migration is `effects-per-fleet`; the features listed before it in
`ops/layout.json` are finished one-time migrations, and a switch to or from a release
without them is refused. If a switch fails after a migration ran, its recovery runs it
back before the previous release starts again. Roll back with the newer release's
`release-tree`. Open admission again if it was open before. Point the CLI at the node with `sudo cat "$ROOT/control/admin.token" | "$ROOT/app/bin/multiplet" login http://127.0.0.1:8118`
(install.sh does this, and its `multiplet` wrapper runs the active release's CLI).

### Node upgrade contract: prepare-switch, then switch-upgrade

A release that changes the storage layout is applied in two stages, both run as root
with the prepared release's tool (`R=$ROOT/releases/$RELEASE/bin/release-tree`):

```bash
sudo "$R" prepare-switch "$ROOT" "$RELEASE"   # the old release keeps serving
sudo "$R" switch-upgrade "$ROOT" "$RELEASE"   # admission held, fleets drained
```

`prepare-switch` does the switch's heavy data work while the old release serves. It
needs no hold or drain and changes nothing the old release reads. No registered migration
has such work now, so it checks the release and prints `"needed": false`.

`switch-upgrade` refuses before anything changes unless admission is held (operator
hold or maintenance) and no harness runs, and refuses a rollback the older release
cannot take before stopping a service. It stops the services, gives the console the
files it shares with the root host (`effects/`, `projections/`, each fleet's
`runtime/execution-usage.lock`), runs the layout migrations, activates the release and
starts and verifies the services. Neither command takes or
releases a hold.

While migrations run, `app` points at no release (`releases/.switching`), so a reboot
starts no service on a half-changed schema. `releases/.switch.json` records each
completed step durably; rerun the same `switch-upgrade` to resume an interrupted switch.

Both commands write progress to stderr at least every 5 s as JSON lines
(`{"progress":STEP,"done":N,"total":M,"elapsed_s":T}`) and print one summary line on
stdout at the end (`{"summary":{"command","ok","exit","from","to","active","serving",
"elapsed_s","drained_s","steps","usage_import","holds","error"}}`). `drained_s` is
services stopped to services verified; `holds` is read at exit. Exit codes: 0 done;
1 refused or failed and the release that was serving still serves; 2 the switch failed
after a migration whose rollback is refused, and the target serves (fix forward);
3 the switch and its recovery failed, and services are stopped. Do not kill a switch
that is still printing progress.

Roll back by running the newer release's `switch-upgrade` with the older release as the
target. After `effects-per-fleet` split the effects log, a rollback to a release without
it is refused (exit 1, nothing stopped): the older release cannot read it. Open
admission again if it was open before.

The switch restarts the three node services. `KillMode=process` keeps Firecracker
VMs and harnesses running. A live switch requires matching runtime contracts and
compatible service units. For in-place nodes it also requires an unchanged
harness binary and apps. A refused live switch leaves the active release in place.

`ROOT/app` points to an immutable release. Each fleet keeps its own release's
harness and views. Release collection keeps active and pinned trees, recent
releases, and trees that live processes still use.

### Runtime and deployment policy

`runtime/affordance.lock.json` pins the unmodified upstream dependency. Product apps
live in `apps/affordance/views/multiplet`. The Rust `build-runtime` program
composes the views, builds the locked dependency, and records its provenance.

Each fleet runs the runtime (harness binary and apps) of the release it first started
on, stopped or not (`crates/hostmisc/src/runtime_release.rs`).
A fresh fleet starts on the current release and is pinned to it
(`runtime/runtime-pins.json`, `release`); every resume, recovery or drain's resume runs
that release again, never an implicit upgrade: its owner upgrades by starting a new
fleet. The executor and the node services are always the current release's. The
runtime contract they speak is the lock's `runtime_break`, Multiplet's explicit break
flag, bumped by a change to the interface the services give a runtime that an earlier
release's runtime cannot take (deployment JSON, control inbox, CLI, the files the node
reads, the executor's interface to the apps). Affordance's `harness_contract` is between
a binary and its own journals, which a pinned fleet keeps together: a change to it alone
retires nothing. Only a release that changes the contract
changes how fleets continue: one pinned to another contract, or whose release is gone,
starts its agents again on the current runtime from its run folder's files and disks at
its next start (no harness checkpoint); only if that is impossible is it stopped with
reason `runtime_incompatible`. Release GC keeps every release a fleet that is not
stopped is pinned to.

Deployments ship source, apps, executor and binary together as one release. Existing journals and run data are
preserved. Databases must match the current schema; startup never converts an
earlier software schema or invents execution authority or usage history.

## Resources and placement

The whole initial allocation of a fleet must fit before it is admitted. Placement records CPU and memory reservations per NUMA node. Each VM is pinned to one node's worker CPUs and prefers memory on the same node. Placement subtracts other fleets' reserved but not yet resident memory, so simultaneous starts cannot book the same free pages. CPU quotas are CPU time, not guest-visible cores. CPU and memory limits are hard cgroup limits; the `multiplet.slice` cap bounds everything Multiplet uses even if every Multiplet process is down.

Burst RAM (`memoryLimitMiB` above `memoryMiB`) is opt-in per VM and needs the reclaimer (`multiplet-memreclaim`). Its one decision and the state it keeps are in `crates/driver/RECLAIM.md`: it lends burst while the node has room and takes it back by ballooning when the node is short; a VM that does not give memory back in time is restarted at its guarantee.

- **Grants.** What a VM may use is its grant: its ceiling less its balloon. The resource ledger backs every grant from the workload pool, sets the VM's cgroup to it, refuses growth the pool or the VM pool's own `memory.max` cannot back (`shared RAM burst pool is fully allocated`, `VM pool memory limit is fully lent`), and lowers a grant only once the balloon has reached it. Admission backs guarantees only.
- **Lending.** A VM using nearly all of its grant (less than an eighth unused, by its resident memory) is lent up to its ceiling, fullest first, within what the pool may still grant and what the host has above `floor_mib + hysteresis_mib`. Nothing is lent while a start waits for memory. When only the pool's grants are short, grant other VMs are not using moves to the VM that needs it. A VM killed `reclaim.restart_limit` times is never lent again.
- **Reclaim.** The node is short when the host's MemAvailable (less page cache `memory.min` protects) or the room under `multiplet.slice`'s cap is below `floor_mib` (raised by a start waiting for host memory), when the room under the VM pool's cap is below half the hysteresis, or when fleets waiting to start are owed pool grants. It then takes back, to `floor_mib + hysteresis_mib`: first grant a VM is not using (only for what fleets are owed: it holds no host memory), then burst in use, the VM with the most first, each VM keeping what it uses less what is taken and never less than its guarantee. A reclaim that lands is `vm.memory_reclaimed`; its agents are told when it took memory the guest was using.
- **Deadline.** A VM that has not given memory back within `reclaim.deadline_s` (at most 30 s), or holds more than its grant, while the node is still short is killed and restarted at its guarantee (`vm.preempted`, the agents told, the time recorded as overhead), only as many as the shortfall needs, most burst first. After `reclaim.restart_limit` kills (default 1) it stays at its guarantee. Once the shortfall has passed, an overdue balloon is held where it got instead (`hold`).
- **OOM preference.** Every pass sets each VM's `oom_score_adj` from how far its resident memory is over its guarantee (`vms.oom_score_vm`: 100 within it, 600 to 1000 above it; harnesses -500), so the kernel's OOM killer takes a VM within its guarantee last.
- **OOM reports.** A guest's own OOM kill (balloon statistics' `oom_kill`) is `vm.guest_out_of_memory` with its cause, and its agents are told. A VM killed by the kernel is `vm.out_of_memory` naming the cgroup whose limit fired: its own, an ancestor whose `memory.events.local` `oom` moved since the previous observation (`runtime/memory/limit-events.json`), or the host itself when none did.
- **Health.** `memory.reclaimer` is critical while VMs that can burst run and the reclaimer is off or has not finished a pass for 3 × `interval_s` (at least 30 s): without it nothing lends or takes back burst memory.

- **Shape.** The guest kernel's page tables for its whole ceiling (about 1.6% of it, measured) come out of the guarantee. A VM that bursts therefore guarantees at least 512 MiB plus 32 MiB per GiB of ceiling, and its ceiling is at most 8 times its guarantee (registry rows `min_vm_memory_mib_per_ceiling_gib`, `max_vm_memory_burst_ratio`): 4 GiB for a 32 GiB ceiling, 128 GiB for 1 TiB. Create, validate and resize refuse less. A fleet stored before the rule starts as stored, and the driver logs `... (stored before this rule: started as stored; a resize is held to it)` for each shape.
- **Admission.** Memory admission (`resources/src/memory.rs`) starts a fleet when its guarantees plus the expected share of its burst fit beside what running VMs use. Whatever the node measures, the node's total burst (every VM's ceiling less its guarantee) stays within 4 times the pool (`MAX_BURST_POOLS`, published as `burst_admission.max_burst_mib`): a fleet past it waits with `memory_queue: the node's VMs would burst ... past ...`.
- **Readiness.** A VM that bursts boots with its balloon inflated to its ceiling less its grant, and is ready only once the balloon holds that (or the reclaimer's lower target). A balloon that makes no progress for the readiness timeout fails the start (`did not become ready: its balloon holds ...`).
- **A boot without memory.** A VM whose group stalls on memory at its own `memory.high`/`memory.max` for 30 s of its boot (`vm.boot_memory_stall_s`), or counts an OOM kill during boot, fails at once with `memory: VM <id> cannot boot in its memory (memoryMiB ..., memoryLimitMiB ...)` and the guarantee that would hold its ceiling. The VM is stopped (left thrashing, its stall reads as pressure on the whole VM pool), never restarted in place, and the start is not retried: it fails with that one error. When another VM of the fleet has a live process, that VM is held out by its recovery gate instead and the start completes with its peers; the acknowledgment does not verify the held VM's group, which keeps what its failed boot left.

## Disk quotas

A fleet's quota counts its tenant's data, what its guests write: its VM disks
(`vms/`: each VM's `upper.ext4` or `root.ext4`, with its console log and a few small
records), its writable volumes (`volumes/`) and a reset VM's preserved disk
(`crashed-unrecovered/`), in its workspace `<controlRoot>/projects/NAME`. They are
one XFS project with hard block and inode limits: the fleet's `storage.quota`
(`{diskMiB, inodes}`), else the node's `diskQuota` defaults for its size. A full
fleet gets `ENOSPC` on its own writes (inside a guest, its disk returns I/O
errors) and nothing else on the node notices.

Everything else in the workspace is Multiplet's overhead for the fleet, a second
XFS project that is measured and published but never limited: the per-fleet image
copies and image builds (`images/`, `preparations/`), model request captures
(`requests/`, all kept), the agents' journals, traces and blobs (`agents/`), command
records (`executions/`), history, telemetry, network and proxy logs and bodies
(`network/`), the staged guest kernel and the run folder's small files. No guest
writes any of it, so the tenant cannot fill it on purpose; the harness, checkpoints,
stops and resumes need it, so it is never what makes a fleet full.

The overhead records a fleet's agents drive are bounded where they are written
(`hostmisc/src/log_bounds.rs`, one constant each), sized so a normal fleet
never reaches them:

- the connection log and the proxy's connection and request logs rotate at 128 MiB and
  keep their newest 4 segments (`connections.log`, then `connections.log.1` and older);
  a segment that follows a dropped one begins with a line (`[multiplet] ...`, or a
  `multiplet.egress.dropped/v1` record) giving the bytes dropped;
- the proxy stores at most 2 GiB of request and response bodies per fleet; past that a
  request record has no `content` and carries `content_omitted: "budget"`;
- only an agent's newest 64 command outputs over 64 KiB keep every byte
  (`executions/<key>/result.json`); an older one keeps its last 64 KiB, marked
  `truncated`, with a first line saying how many bytes were dropped.

XFS counts allocated blocks: an empty overlay layer is nearly free, while a
reflinked image copy or `clone` disk counts in full against every project holding
it, though it is shared on disk (the overhead view names the image copies'
share). A guest's deleted files give their blocks back: a new overlay layer has
`discard` as a default mount option and its drive passes discards to the file
(Firecracker punches holes), so the quota counts what the guest keeps, not all it
ever wrote. Older overlay layers lacking the mount option and `clone` disks keep
previously allocated blocks. The guest's weekly
`fstrim.timer` cannot help an overlay layer: after agent-boot's pivot it is
mounted nowhere the guest can see. Discards cost the VMM a hole punch per freed
extent. Run archives are node work, outside every project; the reserve covers them.

A standalone image build (`projects/_build-<tag>`: a fleet file's
`images.<name>.setup`, or `POST /builds`) runs a tenant's setup script in a VM with
internet access, in a workspace that belongs to no fleet. The whole workspace is one
XFS project of its own with hard limits, preventing a runaway setup script from
filling the node's filesystem under other fleets. The bound is twice the image's disk size (`sizeMiB`, else the
golden disk's size: the base copy, then the setup VM's disk, a reflink clone XFS
charges in full once written) plus `buildMiB`, and `buildInodes` files: 49152 MiB for
a 16 GiB golden disk with the defaults. `buildMiB` holds everything else the build
keeps: its logs and records (a build's seeds are dataset versions of the node's cache,
mounted read-only, so they are not in the workspace). It defaults to `fleetMiB`.
What lands in the workspace, and so counts: the base copy (`images/`), the setup VM's
disk, console log and network records (`preparations/<name>/`, which inherits the
build's project and is never a project of its own), the setup script and the build's
logs. The finished image's copy in `<controlRoot>/image-store` is outside
it: a reflink of a disk the bound already held to its size.

A build is admitted like a fleet, but for what it is expected to write, not for its
limit: twice the golden disk's allocated blocks plus `buildMiB`. The base copy and
the setup disk are reflinks that cost what the golden disk has allocated until
setup writes more, and an image grown with `sizeMiB` grows sparse, so `sizeMiB`
raises the limit and not the reservation. A 16 GiB golden disk with about 4.5 GiB
allocated: limit 49152 MiB, reservation about 25600 MiB. The limit is where a
runaway build is stopped; reserving it would make ordinary builds wait, or never
fit, on a single machine with 40-120 GiB of storage. The node's reserve and storage
watermarks cover a build that writes more than it was admitted for. The build waits
in the build queue (`waiting_disk`) unless the free space, less what running fleets
may still write, what running builds are still expected to, and the reserve, holds
its reservation, and it fails if the filesystem can never hold that (lower
`buildMiB` on a very small node). At the bound the build's own writes get `ENOSPC` (in the guest: I/O
errors from its disk) and nothing else on the node notices. The build fails
as that build, not retried, with `storage: the image build exceeded its disk bound
of N MiB ...` as its error (the fleet it ran for shows the same reason), the raw
failure below it in the build log; the cleanup gets the stop headroom first. The limit stays
on the workspace after the build and is lifted when the workspace is removed (the
next admission forgets removed workspaces).

Build workspaces are kept: the build log (`images/image/setup.log`, `failures.log`)
and the build's status (`runtime/`) are read from them. Their bulk disk files are not. When a build op ends for good, built or failed, the host
removes the base copy with its `prepared.json` and the setup VM's disk, and leaves the logs, `runtime/`, `inputs/`, the keys and the
preparation's console log and records. Nothing reads the removed files again: the
image store's `root.ext4` is a copy of its own (a reflink shares blocks, not the
file), which fleets copy their disks from; a later attempt starts from the golden
disk, as a retry always did. A built image is trimmed
only once it is in the image store. An attempt the node runs again under the same
operation (no capacity yet, a transient fault) keeps its staged inputs, and nothing
is removed while a setup VM runs or its allocation is retained.
The build section of the workspace's fleet record names the trimmed operation and its outcome. Workspaces
of builds from before this are trimmed the next time a build ends in them; until
then an operator may remove those files by hand.

The two projects meet only in a VM's jail chroot, which hard-links the image and
kernel (overhead) and the VM's disk (tenant): it does not inherit a project, so XFS
accepts both links (an inheriting directory refuses a file of another project with
`EXDEV`, and so does a rename into it). No writer moves files between the two:
temporary files are made beside their final names and copies are new files.

The node's own control state for a fleet is outside its quota too: its execution
authority (`execution-authority.json`, its lock and the derived
`lifecycle-intent.json`) lives in `<controlRoot>/fleet-control/NAME`, never in the
workspace, so a full fleet can still be stopped and put under maintenance. The one control file still in the workspace is
the runtime's pause request (`agents/control/pause.json`, read by the stock
runtime there); a full workspace defers it to the host's stop, which grants the
stop headroom before it writes anything.
Node-wide commands (`maintenance`, `maintenance-clear`) are applied fleet by fleet:
one that fails for a fleet still applies to the others, prints the result with
`failed: {fleet: error}` and one line per failed fleet, and exits 3; the node
retries the failed fleet's publication.

The host (`disk/src/disk_quota.rs`) gives a fleet its two project ids
(from 1000000, never reused) the first time it builds or starts, and labels the
workspace (an ioctl walk that never follows a link, opens a device or enters a
jail). Admission keeps every running fleet's remaining limit available, and its
journal allowance: `journalMiB` plus `journalAgentMiB` per agent. Its captures, egress logs and bodies, command records
and telemetry are neither reserved nor limited, and no fleet is stopped for them. The
journals have no XFS limit either: one on the overhead project would be reached by
the captures beside them, and the journal write would fail. What keeps space for them
is the node's reserve and its storage watermarks, which stop the fastest-growing
fleet before the filesystem fills. Each time a fleet's overhead passes another
`growthIncidentGB` (1 TB), the host walks its records once and the controller raises
one `incident.storage_growth` naming the fleet and what grows (captures, egress,
journals, commands, telemetry, history, images, with sizes); the fleet keeps running.
A start, or a resize that raises the
default limit or adds agents, waits in the queue (`waiting_disk: ...`) unless the
free space, less what running fleets may still write and less `reserveMiB`, holds
it; one the filesystem can never hold fails. On a loop file the backing filesystem's free
space counts too. A stopped fleet holds no reservation. A fleet under its limit
starts with `stopHeadroomMiB` free and a stop allows the limit plus it, so a full
fleet still checkpoints, resumes and can clean up; the limit plus one headroom is the
most its tenant data ever gets (a fleet that filled the headroom too resumes full). Releasing a stopped fleet's run data
lifts the limits (its next start sets them again); the files stay accounted to the
released id until the workspace is removed, and the next admission forgets removed
workspaces. A fleet's quota cannot change once it is prepared.

Usage is published under `<hostRoot>/disk-quota/` (`fleets/<uid>.json`,
`status.json`, refreshed about every 30 s while fleets run) and appears in node
API fleet views (`disk`: the tenant's usage against the limit, and `overhead`),
`/info` and `/capacity` (`disk`: `tenant_mib` and `overhead_mib` beside
`used_mib`), and the health report's packing view (each fleet's `disk_mib`
footprint, `disk_tenant_mib` and `disk_overhead_mib`). To inspect directly:

```bash
sudo xfs_quota -x -c 'state -p' /data/multiplet         # Accounting: ON, Enforcement: ON
sudo xfs_quota -x -c 'report -p -b -i -n' /data/multiplet
sudo xfs_io -r -c lsproj /data/multiplet/control/projects/NAME          # overhead
sudo xfs_io -r -c lsproj /data/multiplet/control/projects/NAME/volumes  # tenant
```

Legacy fleets admitted with one project for the whole
workspace, held to the limit (their view says `accounting: workspace`), are
split at their next start or resume, when nothing of them runs: its project becomes
its overhead project and only `vms/`, `volumes/` and `crashed-unrecovered/` are
walked into a new tenant project (seconds; a large volume takes longer). A
running fleet is never relabelled, since a guest's rename between a volume's
directories during the walk would fail; to split a running fleet now, stop and
resume it. Each start also checks those directories' labels (a cold-storage
restore makes a volume again under the workspace's) and walks any that changed.

The release switch checks that the target release has the current storage layout.
See [Deploying changes](#deploying-changes) for rollback steps.

Turning quotas on for an existing node: XFS cannot enable quotas on a remount.
Hold admission and drain the node (`multiplet node maintenance`, wait for every
fleet to be observed stopped, stop the `multiplet-*` services; every fleet's NFS server stops with its fleet),
add `prjquota` to the mount's options (the `.mount` unit's `Options=` or
`/etc/fstab`; `rootflags=prjquota` on the kernel command line for an XFS root),
`systemctl daemon-reload`, unmount and mount it (the first quota mount checks
the filesystem, minutes on a large one), check `state -p` above, then run
preflight and deploy. Existing fleets become projects on their next start.

The quota checks against a real filesystem are opt-in (root, xfsprogs; a 6 GiB
sparse loop file under `/tmp`, removed afterwards):

```
cd crates/disk
sudo MULTIPLET_XFS_QUOTA_TESTS=1 cargo test --locked --test test_disk_quota_xfs -- --ignored --test-threads=1
```

## Network and images

Each running fleet gets a /16 network lease from a pool of 112; a stopped fleet releases it. The provider manages only its own `mt*` taps, `mp*` gateway devices, `MP*` firewall chains and `mp_*`/`mpg_*`/`mph_*` nftables tables, and never flushes other firewall state. Guests reach their own fleet and its own NFS server (`10.<slot>.0.1`, port 2049 only; see Shared storage), and VMs declaring `fleetApi` reach `http://fleet.internal` via per-fleet nftables DNAT to port `8119` (non-`mt+` traffic to port `8119` is dropped in `mangle PREROUTING`). Other fleets, host control ports, IPv6 and private address ranges are blocked. Internet access is per VM and goes through the fleet's intercepting proxy, which logs connections (`capture: connections`) or terminates TLS (`capture: proxy`, with `captureContent` to keep bodies, per VM), and enforces a VM's host allowlist (`allow`). The proxy connects only to public addresses that are not the host's own, and passes a body over 1 MiB through without holding or capturing it. `bandwidthMbps` caps a VM's download and `uploadMbps` its upload.

Every VM's tap is a routed point-to-point link, with no bridge: the host holds a /32 route to the VM through its tap and answers its ARP (`proxy_arp`), and the fleet's gateway addresses (one per /24, as guests are configured) live on its dummy device `mp<uid[:7]>`. So every packet a VM sends, to the gateway, a peer or the internet, passes the host's policy: the fleet's chains, and its source guard, the nftables table `mpg_<uid[:10]>`, which drops anything a tap sends from another address than its VM's, and holds each VM to 16384 connections in the host's connection-tracking table (config key `network.vm_connections_max`; a packet opening another is dropped until some end). The bound keeps one VM from filling the table; keep `net.netfilter.nf_conntrack_max` many times larger than it (the default of 262144 gives one VM at most a sixteenth). `peerNetwork: false` drops all VM-to-VM traffic. A fleet with a per-VM peer policy (`network.peers` or `expose` on some VM) also gets the nftables table `mp_<uid[:10]>`, which decides each new VM-to-VM connection. Deleting a tap that is no bridge port takes about 3 ms (a bridge port waited 37 ms for an RCU grace period under rtnl). To inspect a running fleet: `nft list table ip mpg_<uid[:10]>`, `nft list table ip mp_<uid[:10]>`, `ip route show dev <tap>`, `sysctl net.ipv4.conf.<tap>.proxy_arp`, and `network/egress-policy.json` in its workspace.

### Harness egress

A fleet's harness runs on the host, in the host's network namespace, and makes its model calls itself; a fleet may name its own model endpoint (api/SPEC.md "Model endpoints"), checked to be public at start, but the runtime resolves its name again for every call. So each fleet's harness cgroup (`harness/slot-<n>/<uid>` below the node's cgroup, made anew each time the harness is placed and removed when it ends) has an nftables table of its own, `inet mph_<uid[:10]>` (`network/src/harness_egress.rs`), on the output hook: an established flow is accepted at once; a new connection from a socket of that cgroup (the harness, its command helpers and their `ssh`) to an address that is not public (`egress.not_public`, the one list the proxy's guard and the endpoint check use, IPv4 and IPv6) or that is one of the host's own (`fib daddr type local`: a service bound to every address answers on the host's public address too) is dropped unless it goes to

- the node's own model servers: each address the `models` URLs name or resolve to, on that URL's port only (TCP; a harness without the key gets 401 from them);
- `modelEndpoints.allow`: its CIDRs, and the addresses its host names resolve to, on the ports of the model endpoints the fleet's own file names (`spec.endpoints`) only (TCP); a fleet that names none reaches nothing through the list;
- the host's resolvers (`nameserver` lines of `/etc/resolv.conf`), port 53 (UDP and TCP) only;
- the fleet's own VMs: TCP 22 to its `10.<slot>.0.0/16`, never another fleet's.

Public addresses that are not the host's own stay reachable; processes outside harness cgroups are not matched. Names are resolved and the table is installed (atomically replaced) at every harness start, before the harness runs or is rejoined: a changed resolver, model server address or allow list applies from a fleet's next start, and an nftables flush is repaired by it, as the fleet's other tables are by its network setup. A failure to install it fails the start. The fleet's network teardown deletes it. Its cost is one connection-tracking state test per packet the host sends and one cgroup lookup per new connection. To inspect: `nft list table inet mph_<uid[:10]>`.

Checks that need root and real binaries (opt-in tests; run them on a node after changing this code):

```
cd crates/network
sudo ip netns add mpk-host
sudo MULTIPLET_KERNEL_NET_TESTS=1 ip netns exec mpk-host cargo test --locked --test test_network_policy_kernel -- --ignored --test-threads=1
sudo ip netns del mpk-host
sudo MULTIPLET_LIVE_PROXY_TESTS=1 cargo test --locked --test test_egress_proxy_live -- --ignored
```

The first runs the driver's own network setup, taps and teardown inside the scratch namespace `mpk-host` (it refuses to run anywhere else), with a namespace per VM, and checks reachability, `expose`, the source guard, the upload policer, the harness egress rules (for a scratch cgroup of its own at the cgroup root, removed afterwards; it mounts the cgroup filesystem in its private mount namespace, which `ip netns exec` leaves without one) and a clean teardown; the second runs `multiplet-egress` as `multiplet-proxy` (it needs root and the installed proxy account) and checks allowlists, unlisted clients, the upstream guard and per-VM content capture (the allowed-host case needs the internet).

Images are built once and stored by content hash. A build copies the golden image, runs `setup.sh` once in a build VM with internet, and publishes the result without any fleet's keys; each fleet's copy gets that fleet's SSH key. Fleets that use the same base and setup reuse the stored image. VM disks are reflink copies, so summing `du` over them overstates disk use.

### Image store

Built images live in `<controlRoot>/image-store/<tag>/` and are listed in its
`manifest.json`. The store is a cache of builds for fleets that are not prepared yet,
and nothing else reads it: when a fleet is prepared it gets its own copy of each
image (`<workspace>/images/<name>/prepared.ext4`, a reflink with the fleet's SSH
key), boots that copy, and keeps it through stop, release to cold storage and
restore (a restore writes the VM disks back over that same file; it never needs the
stored image and could not use a rebuilt one). Evicting a stored image therefore
never changes a fleet that already has it.

The reconciler measures the store every 5 minutes and evicts (at most 8 images a pass):

- images nothing has used for `imageStoreIdleDays` (default 30). A tag includes the
  hashes of the golden image, `agent-boot` and `aff-watch`, so once any of them
  changes no base+setup fleet resolves to the older tags again;
- then, while the store is over `imageStoreBytes` (default 15% of the data
  filesystem), the least recently used. An image is used when it is built, when a
  fleet is prepared from it and when a build request names it.

Never evicted:

- an image that a fleet which is not stopped references (building, queued, starting,
  running, stopping). A fleet not yet prepared still needs it; a prepared one shares
  its blocks, so deleting it would free nothing. A stopped fleet's references go: a
  stopped fleet not yet prepared builds or fetches its images again when it resumes;
- a tag with a build queued or running;
- a tag a build request or `POST /builds/resolve` was answered `built` for in the
  last hour (the fleet that asked is created after the answer);
- an image a build request (`POST /builds`) named, until it has been unused for
  `imageStorePrebuiltDays` (default 30). Tenants reference such tags by name;
- the golden image: it is not in the store, and the host deletes only
  `img-sha256-*` directories that the controller has marked.

What a tenant sees after an eviction: a fleet in the base+setup form builds the
image again (its build log shows the new attempt; the fleet pays the build as for
any new setup). The build's status is `evicted`, with the reason, on
`GET /builds/{tag}`. A fleet that names an evicted tag (`image: img-sha256-...`) is
refused at create with `the image was evicted from this node's image store after it
went unused; submit the build again to rebuild it`: a named tag is never rebuilt
silently, because a setup script that downloads would not produce the same image.
Sending the same build request again rebuilds it under the same tag (a new, billed
attempt) as long as the node's golden image and guest files are unchanged;
otherwise the request resolves to a new tag.

How an eviction runs: the controller writes `image-store/.evicting/<tag>` under the
writer lock (after reading what holds images; a fleet's create registers its images
under the same lock), from which moment the store no longer has the tag; the host
service then deletes `image-store/<tag>/` and the image copy in the tag's build
workspace (`projects/_build-<hash>/images/image/prepared.ext4`, a reflink of the
same blocks; its `setup.log` stays), as root; then the manifest entry and the marker
go. A stop at any point leaves the marker, and the next tick finishes from it; a
build of the tag waits meanwhile. Each eviction is an `image.evicted` event
(`{tag, reason: idle | budget, bytes, freed_bytes, last_used}`) and a
`lifecycle: image store: evicted ...` journal line.

The node setting `image_store` keeps the last pass (`{at, bytes, limit_bytes, images,
held_bytes, held_images, evicting, evicted, full, idle_days}`), and `/metrics` carries
`multiplet_image_store_bytes`, `..._limit_bytes` and `..._full`. When the store is over
its budget and every image left is held, `full` is true and the node records one
`image_store.full` event: stop fleets that are done, or raise `imageStoreBytes`.

Sizes are allocated bytes as `du` counts them. An image's blocks are shared with
every fleet copy made from it, so the filesystem gets them back only when the last
copy goes too. Stopped fleets keep their image copy in their workspace (cold storage
releases their disks and run data, not `images/`), so an image whose only users have
stopped is evicted from the store but its blocks stay allocated until those copies
are removed.

## Shared storage (per-fleet NFS-Ganesha)

Every running fleet has its own userspace NFS server, `ganesha.nfsd` (NFS-Ganesha
4.3), serving that fleet's volumes and its read-only registry `/fleet`. Guests
mount them `vers=4.2,hard` (from `agent-boot`).
The host kernel's NFS server is no longer used. It served every fleet from one
in-kernel state machine, where a leaked delegation callback could block its cleanup
worker, then every stop, export flush and unmount until reboot. A fleet's server is an ordinary
process: it can be killed and restarted, and a failure affects that fleet alone.

- **Address.** The server binds `10.<slot>.0.1` on the fleet's gateway device and
  nothing else. Only that address accepts port 2049 from the fleet's taps.
- **Exports.** Every volume the same way (no name is special; `shared` is the
  volume the fleet-file defaults give a fleet): a volume of scope `fleet` to the
  fleet's /16 (a writable one its `volumes/<name>`, a read-only one the dataset
  version in the node's cache), and `fleet` read-only; in a fleet with a private
  volume (scope `vm`), one export per VM of each private volume
  (`volumes/<name>/vms/<id>`) and of the registry (`fleet/vms/<id>`) to that VM's
  address alone. The pseudo path, what a guest mounts and sees in its mount table,
  kernel command line (`nfs=`, `volume=<name>:<mount>:<ro|rw|vm>`, `registry=`) and the
  server's pseudo tree, names no host path: `/volumes/<name>` (private:
  `/volumes/<name>/<vm id>`) and `/fleet` (`/fleet/<vm id>`).
- **Every disk a fleet boots has the node's agent-boot.** An image's tag hashes its
  agent-boot, so every base+setup image is built again once after an agent-boot
  change. A fleet's own copies of its images (`images/<name>/prepared.ext4`, which
  overlay VMs boot under their upper layer) and its clone VMs' `root.ext4` are older
  when the fleet was stopped before the change or prepared from a prebuilt tag built
  before it: at every start from stopped, before any VM boots, the node writes its
  own agent-boot into each such disk whose agent-boot lacks `volume-mounts` (the
  confined `debugfs` that writes a fleet's key, `images.renew_guest_boot`), as a
  build's base copy does. Nothing of a running fleet is changed.
- **Every export is a filesystem of its own, and the server sees nothing else.**
  Ganesha's VFS backend opens files by handle and does not confine a handle to the
  exported directory: a guest that forges one reaches any file of any filesystem the
  server process can see, and the server adopts the filesystem above an export and
  those mounted below it by itself. So nothing a server exports is a directory of the
  data filesystem, and the server does not run in the host's mount namespace:
  - *Export images* (`crates/disk/src/exports/exportfs.rs`). A fleet's registry
    `fleet/`, each writable volume `volumes/<name>` and each version of the dataset
    cache (`<controlRoot>/datasets/<digest>`) is an XFS image, the sparse file `export.img` inside the directory, loop-mounted
    (direct I/O) on that same directory with `noatime,discard,prjquota,nosuid,nodev`.
    Everything else on the node keeps using the same paths. The file is 4 TiB sparse
    (the largest fleet quota) and about 65 MiB when empty; it belongs to the XFS
    project its directory already has, so a fleet's quota counts its images'
    allocated blocks, and the same block and file limits are also set inside each
    image of tenant data (`xfs_quota -x -c 'report -p' <workspace>/volumes/<name>`
    shows them). Blocks a guest frees return through `discard`. When the outer limit is
    reached first, writers get `ENOSPC`; the image stays mounted and readable.
  - *The sealed start* (`crates/disk/src/exports/sealed.rs`). Each (re)start of `ganesha.nfsd` enters a new
    mount namespace holding only: a read-only root with the server's own program
    files (a tmpfs at `/run/multiplet/nfs-root/<key>`, built once per boot and per
    version of the Ganesha package, shared by all fleets; no `/proc`, `/dev`, `/sys`
    or D-Bus socket); `/conf`, the fleet's configuration, read-only; `/var`, the
    server's state; and the fleet's export images, the registry and read-only volumes
    remounted read-only by the kernel. It also gets a UTS namespace (hostname
    `fileserver`). To look inside: `sudo nsenter -t <server pid> -m cat
    /proc/self/mountinfo` shows exactly those mounts (`findmnt` is not there to run).
    The server's filesystem table (`/conf/mtab`, its `/etc/mtab`) lists the exports
    alone: Ganesha follows a lookup across a mount boundary into any filesystem it
    knows, and refuses a handle whose filesystem is not that of the export it names
    or whose export does not list the client. A forged handle therefore reaches the
    exports its client may mount, and nothing else: not the server's configuration,
    state or program files, nothing of the node or of another fleet, nothing of
    another VM's private exports.
  - *Private volumes* (scope `vm`). Each VM's `volumes/<name>/vms/<id>` and
    `fleet/vms/<id>` is an image of its own, inside the volume's and the registry's
    images (a loop file in a loop-mounted filesystem; measured as fast as a
    one-level image for 4 GiB direct writes and reads and for 5,000 small files), and
    the server exports those alone. Each such image costs the node about 2.5 MiB of
    written blocks (an image's 64 MiB log is allocated but not written inside another
    image; its file there carries no XFS project, so that allocation is not counted
    against the fleet's limit). They are made at the VM's first start, about 7 ms each
    with 32 side by side (256 in 1.7 s), and remounted at the node's start, 16 side by
    side (257 in 0.5 s). Adding or removing VMs changes the server's mounts, so a
    resize of such a fleet restarts its server: its VMs' volumes wait out the grace
    period (about 15 s). Each VM's seed copy is a full copy (it was a reflink inside
    one image).
- **A directory becomes an image at the fleet's next start from stopped.** A seed the
  controller copied and a volume restored from cold storage are plain directories
  with content: the start moves the
  content into a new image (owners, modes, times, extended attributes, hard links and
  holes kept), which takes as long as the copy and needs that much free space until
  the old directory is removed (the tenant limit is lifted for the move). The directory is
  never renamed (XFS refuses to move a tenant directory into the workspace, the
  overhead project): the image is filled while mounted aside on
  `<name>.adopting`, then named inside the directory, and only then is the old content
  removed. A crash leaves `<name>.adopting` beside a directory that is either whole
  or holds the complete image (`.export.img.<random>`) with what was still to be
  removed; the next start finishes either. A fleet that is running when the node
  is upgraded keeps its unsealed server and plain directories until it is stopped and
  resumed, and until then a resize or a recovery of it is refused with `... is not a
  storage image yet: this fleet still runs with the file server it was started with
  ... (stop and resume the fleet)`. **Upgrade a node with every
  fleet stopped** (`multiplet node maintenance`): a running fleet stays exposed, and
  a dataset version it serves read-only is moved into its image by the first fleet
  that starts after the upgrade.
- **Which images are mounted: every fleet's until its run data is released or, once
  it has stopped, it has been idle for hours.** A fleet's images are mounted at its start
  and stay mounted, also once it has stopped, until its cold release (platform.json
  `storage.cold.releaseHours`, default 8, after its stop, only once its archive is
  verified in object storage, and earlier at the `reclaim` watermark) removes the
  volumes and unmounts the registry. Whatever reads a stopped or released fleet's files whose
  images are not mounted (after a restart, after a release) mounts them again: the
  archive pack and the cold release mount them themselves, and the files API and
  exports ask the host service (operation `exports`), at the cost of one mount (about
  0.1 s) on the first read. The controller's storage step, at most once an hour, asks
  the host service to unmount the images of fleets that have stopped (or whose run data
  was released) that are mounted and that no reader has asked for in 6 h since their
  stop (`IMAGES_IDLE_S` in the controller); the host service unmounts them in a
  thread, one fleet after another, skips a fleet that is no longer stopped, leaves a
  busy image mounted, and stops at the first refused unmount (Unmounts, below). This is
  the one scheduled unmount, and it is acceptable because every one goes through the
  guard (none starts while an unmount is stuck in the kernel or a writeback drain
  runs, each runs in an abandoned-on-deadline child, never lazily) and it is rare (an
  hourly pass, only images idle for hours). So a node holds, per fleet that is
  running, or stopped and not yet idle or released, 1 + its writable volumes
  image mounts (with private volumes, 1 more per VM for the registry and one per VM
  and private volume) and as many loop
  devices, plus one per cached dataset version, two tmpfs per running fleet and the
  one program root. Health warns above 8192 image mounts (`storage.image_mounts`, the
  host service counts XFS-on-loop mounts under the control root).
- **Unmounts** (`crates/disk/src/exports/unmounts.rs`, the one way the node unmounts:
  export images, a file server's tmpfs and program roots, an image build's loop mount,
  older archive packs' leftover mounts). Unmounting the last mount of a filesystem
  shuts it down, and on the kernels a node runs that first waits for every
  cgroup-writeback inode switch in flight on the machine (`cgroup_writeback_umount`
  flushes one global workqueue). If a switch never completes, the unmount waits in
  uninterruptible sleep for good, and so does every later unmount of any filesystem:
  systemd's credential mounts (a restarted service then cannot start), the sysfs of
  an exiting network namespace, the node's own. Only a reboot ends it. So the node
  unmounts only when something asks (a cold release, a removal, a file server's stop,
  an eviction, the hourly release of idle stopped fleets' images); before each unmount
  it looks for one already stuck (a task asleep in state `D` with an unmount function
  in `/proc/<pid>/stack` for more than 60 s without a break, counted from the first
  look that saw it there, kept in `/run/multiplet/unmount-waits.json` with its context
  switches, which must not change; or a marker under `/run/multiplet/unmounts` of an
  unmount it started over 60 s ago whose process still runs) and, with one, starts
  none: the operation fails naming the task and is tried again later. A task's age
  does not count: a long-lived process passes through an unmount path for a moment.
  Each unmount runs in a child process with a 120 s deadline that
  the node never waits past (a child in uninterruptible sleep cannot be killed); an
  image is never detached lazily. The host service's operation `unmounts` lists such
  tasks (the node service no longer asks; docs/health.md). **When there is one: do not restart node
  services (a restart does not come back); the kernel's writeback is stuck; reboot in
  a window.** To look by hand: `ps -eo pid,stat,etimes,wchan:32,comm | awk '$2 ~ /^D/'`,
  then `sudo cat /proc/<pid>/stack` for each.

  The same wait has a slow cause that ends by itself: a **writeback drain**. When a
  memory cgroup is removed, the kernel moves every inode it dirtied or cached to its
  parent (`cleanup_offline_cgwbs_workfn`, `inode_switch_wbs_work_fn`), quadratic in
  the inodes on kernels without the rescan fix (Ubuntu 6.8 before 6.8.0-149); every
  unmount waits meanwhile, and the kernel workers stay runnable (state `R`), so no
  hung-task warning appears. Before each unmount the node also looks for one: a
  kernel worker named `kworker/...+inode_switch_wbs` in state `R`, or any worker whose
  kernel stack is in one of those functions, in two looks a second apart. During one
  no unmount starts: the operation fails with "the kernel is draining a removed
  cgroup's writeback; any unmount now would wait for it" and is tried again later.
  Health reports it as `storage.writeback_drain` (a warning; critical after 10
  minutes), and the release tool refuses to restart a node's services while one
  runs (an undo waits up to 30 minutes for it to end instead). A task waiting in
  `cgroup_writeback_umount` during a drain (an unmount the node started before it, a
  service's credential unmount) waits for the drain: it is named in that warning as
  waiting ("will end when it does"), not as a stuck unmount, and its 60 s count
  starts when the drain ends. Unmounting a tmpfs waits too (on Ubuntu 6.8
  `cgroup_writeback_umount` flushes the inode-switch workqueue for every superblock
  whenever a switch is in flight), so a file server's tmpfs unmount is deferred
  during a drain like any other. The node does not start large drains itself (see the cgroup layout above);
  one comes from a group something else removed. **When it is reported: let it
  finish; do not restart node services meanwhile.** To look by hand:
  `ps -eo pid,stat,comm | grep -E '\+(inode_switch_wbs|events_unbound)'`, then
  `sudo cat /proc/<pid>/stack`.
- **After a reboot** the host service mounts the images of the fleets that are not
  stopped again before it accepts work (`exportfs.mount_all`; its log names one it could
  not mount). While an image is not mounted its directory holds only `export.img`,
  and nothing reads that as the fleet's data: a reader that cannot get it mounted
  answers `this fleet's files cannot be read now: the storage image of shared is not
  mounted`, and the fleet's next start fails with the mount's own error. To mount one by hand: `sudo losetup --find --show
  --direct-io=on <dir>/export.img`, `sudo mount -t xfs -o
  noatime,discard,prjquota,nosuid,nodev /dev/loopN <dir>`, `sudo losetup --detach
  /dev/loopN`. **Before removing a workspace by hand, unmount its images**
  (`findmnt -R <workspace>`; `sudo umount <workspace>/volumes/<name> ...`): `rm -rf` on a
  mounted image deletes the tenant's files and then fails on the mount point.
- **What no longer shares blocks.** An image is a filesystem of its own, so a copy
  into or out of it is a full copy: a volume seeded from a dataset, the archive
  pack's snapshot of the volumes (VM disks are still cloned), and a snapshot export
  of a running fleet's volume (which reads the live tree
  where it cannot clone).
- **Settings that differ from Ganesha's defaults:** NFSv4.1/4.2 only;
  `Delegations = false` (avoids leaked delegation callbacks);
  `RPC_Max_Connections = 10000` (the default 1024 is too low for large fleets and triggers
  reconnect storms); NLM, RQUOTA and UDP off;
  `Attr_Expiration_Time = 0` (the host writes the registry and the volumes beside the
  guests); grace period 90 s, lease 60 s. A start with no VM of the fleet running
  skips the grace period (there is no client to wait for).
- **Process and limits.** A small shell supervisor, outside the server's namespace,
  runs the sealed start again when the server exits; guests on their hard mounts wait and resume once the grace period ends
  (measured: about 15 s with 4,096 guests). Both run in the fleet's own cgroup,
  `multiplet.slice/multiplet-host.service/nfs/<fleet-uid>`, on the harness CPUs, with
  a CPU quota and `pids.max` 8192. Memory is capped in `nfs` for every fleet's server
  together (`memory.high` an eighth of `hostReserveMiB`, `memory.max` a quarter, no
  swap); a fleet's group has no memory controller of its own, so its removal moves
  none of the inodes the server wrote (the cgroup layout above says why and what that
  costs). The server's state tmpfs (at most 64 MiB) is charged to `nfs` too.
- **Requires multiplet-host's delegated cgroup tree.** Without
  `/sys/fs/cgroup/multiplet.slice/multiplet-host.service` a fleet start fails with
  a clear error. There is no fallback mode.
- **Stop** (any stop, a failed image build's too) runs after the fleet's VMs are gone:
  SIGTERM to each member of the fleet's own NFS cgroup, then `cgroup.kill` of that
  group alone, bounded at 15 s; if anything survives, the operation fails and the
  allocation is kept. The group is derived from the fleet UID and checked to be a
  direct child of the `nfs` group; a PID from a record or from the server's pid file
  is never signalled (the server is found by its membership of the group). Then the
  server's two tmpfs are unmounted (through `crates/disk/src/exports/unmounts.rs`, detached only when busy),
  and only then the empty group is removed (an unmount right after a removal would
  wait for any drain it started); the export images stay mounted (the files API and the archive read them) until a
  cold release or a build's trim.
- **State and logs.** `<workspace>/network/nfs/` holds the host's own records:
  `supervisor.json`, `plan.json` (the mounts of the server's namespace),
  `volumes.json` and `stop`. In it are two tmpfs, mounted while the server runs:
  `conf/` (`ganesha.conf`, `fresh.conf` for the graceless first start, the static
  mount table the server reads, the exports' mount points), which the host writes
  and the server sees read-only, and `var/` (the pid file, `recovery/` with the client
  records for the grace period, `tmp/`), which the server writes and the host never
  reads. A guest that forges handles can read `conf/` and write `var/`. Logs go to the
  journal: `journalctl -t multiplet-nfs-<first 12 characters of the fleet UID>`; at
  each start the server logs that it has no D-Bus connection, no Kerberos keytab and
  no portmapper, and runs. Observation reports `nfs-server-exited` when a running
  fleet's supervisor is gone, and recovery restarts it.

Checks that need root, a real Ganesha and loop mounts (opt-in tests; run them on a
node after changing this code, with a scratch directory on the data filesystem):

```
cd crates/disk
sudo MULTIPLET_EXPORT_TESTS=1 MULTIPLET_EXPORT_SCRATCH=/path/to/scratch \
    cargo test --locked --test test_export_isolation -- --ignored --test-threads=1
sudo MULTIPLET_EXPORT_TESTS=1 MULTIPLET_EXPORT_SCRATCH=/path/to/scratch \
    cargo test --locked --test test_export_images -- --ignored --test-threads=1
```

The first starts a sealed server on a loopback port through the node's own code and
attacks it with a raw NFSv4.1 client that sends forged handles: the data filesystem's
root through every export, the read-only export through the read-write one, the
directories above an export, the server's configuration. The second makes real images:
`ensure`'s idempotence, an adoption with everything a guest can leave in a volume, a
crash at each step of one, the limits inside an image, and the remount at node start.

**Never hard-mount a fleet's volume on the host.** If that fleet's server is gone
and does not come back, the host's NFS client thread waits uninterruptibly until a
server answers on the same address again. In a VM that thread is inside the guest.

**Locks.** `mkdir` and `rename` claims, one file per writer and `O_EXCL` lock files
(git's `index.lock`) are exact and fast. Blocking POSIX locks
(`fcntl(F_SETLKW)`, `lockf`, `flock`) contended by several guests are not: Ganesha's
VFS backend never offers lock-available callbacks, so the Linux client polls with a
backoff of 1, 2, 4, 8, 16 and then 30 s, and a waiter can starve while others take
the lock between its polls. With 8 guests on one lock for 120 s, four got it once
(waiting up to 226 s) and four about 1,550 times each. Ganesha 6.5 queues waiters
fairly but each handoff waits for the next poll: 16 locks in total in 120 s. Agents
should use non-blocking `F_SETLK` with their own short retry, or the claim
primitives, instead.

**Kernel NFS server on an existing node.** A node switched from an earlier version
keeps its kernel nfsd running until the next reboot. Do not stop it there: on a host
that served clients this boot, stopping it can wedge uninterruptibly. Preflight, and
so the native preflight refuses while it listens on `*:2049` (the fleets' servers need
their own addresses), so the new version is deployed after a planned reboot:

1. Hold admission and stop every fleet (`multiplet node maintenance`, then
   wait until every fleet is observed stopped). The installer refuses while a fleet
   with VMs still uses the kernel server.
2. Install Ganesha masked: `sudo systemctl mask nfs-ganesha.service
   nfs-ganesha-lock.service`, then `sudo apt-get install --no-install-recommends
   nfs-ganesha nfs-ganesha-vfs`. Unmasked, the package scripts enable and start the
   whole-host server, which would take `*:2049` at the next boot.
3. `sudo systemctl disable nfs-server.service` (this does not stop it), then reboot.
4. If `nfs-server` is active again after the reboot (`systemctl is-active
   nfs-server`), something still wants it: the earlier `multiplet-host.service` has
   `Wants=nfs-server.service`, which starts it although it is disabled. Stopping it is
   safe only if it has served no client this boot: `sudo ls /proc/fs/nfsd/clients`
   lists nothing and `sudo cat /proc/fs/nfsd/exports` has only `#` lines (nothing
   exports to fleets until a fleet starts, and maintenance holds them). Then
   `sudo systemctl stop nfs-server.service` and `sudo systemctl mask
   nfs-server.service`. If it has clients, leave it and find what started it
   (`systemctl list-dependencies --reverse nfs-server.service`).
5. Deploy the new version (`install.sh`); its preflight must now pass (no listener
   on `*:2049`, no enabled `nfs-server`). The installer removes any dependency of
   Multiplet's units on `nfs-server.service` and masks the Ganesha units. Clear
   maintenance; fleets resume on their own servers.

## Stop, resume and recovery

A stop checkpoints the harness, runs `sync` in each guest and then kills its VMM, removes the fleet's network, and releases the allocation. Disks and volumes stay in place for `storage.hot_disk_retention_s` (default 8 h). While the hot disks remain on the node, `resume` boots the same disks and rebuilds the agents from their journals (a fleet whose runtime contract changed starts its agents again on the current runtime from its files). Once hot disks are released after the retention window, `resume` refuses with `run_archived` and the saved run can be mounted as a dataset into a new fleet instead. Processes and TCP connections inside guests do not survive. Every stop records its reason (node/api/SPEC.md, "Fleet view").

Every operation has an immutable ID and a frozen request. Host jobs keep their request, process identity, log and result under `<hostRoot>/jobs/`. A timed-out call is retried against the same job, never a new one. The host service removes a job's directory once its worker has ended and nothing in it changed for 7 days (`job_retention.JOB_KEEP_S`, checked hourly; never while a call holds the job's launch lock). Failed operations are retried a bounded number of times; then a failed start or build stops the fleet with its reason (`start_failed`, `build_failed`) and `resume` tries again, and a failed VM recovery of a degraded fleet waits for `multiplet node retry`. Observation finds dead VMs or harnesses and queues recovery from the existing disks and journals; repeated failures are kept as incidents.

After an unexpected host reboot, VM memory is lost; stopped fleets resume from disk. Command results lost in the crash are reported as uncertain rather than replayed.

## Data

Projects live under `<controlRoot>/projects/NAME/`. Files are kept indefinitely and are not redacted.

Agents' files in a volume belong to guest accounts with whatever mode the agent chose
(`mkstemp` makes 0600), so reading `projects/NAME/volumes/<name>` directly on the host
needs root. Read them through the node instead: its console holds no capability, and
the host service opens them for it, only inside the fleet's exports and never through
a symlink, FIFO or device (node/api/SPEC.md "Reading guest files"): `multiplet pull FLEET / -o DEST`
through a control plane copies a whole tree (`multiplet pull FLEET results/x.txt -o -`
one file), through the node API's `GET /node/v1/fleets/{id}/files` and `/files/content`. Stopped runs are archived asynchronously as versioned run datasets and can be inspected with `multiplet archive` (see [docs/storage.md](../../docs/storage.md)).

## Security status

A node is operator infrastructure, not a multi-tenant public service. Every Firecracker VMM runs under the jailer ([VM isolation](#vm-isolation-the-jailer)); the host service itself is privileged. Each fleet's disk use is capped by its XFS project quota ([Disk quotas](#disk-quotas)); there is no per-org storage cap on the node. Agent code runs inside guests, but no complete isolation audit has been done.

### VM isolation: the jailer

Every VM's Firecracker runs under the Firecracker jailer (`crates/resources/src/vms/jail.rs`); there is no unjailed mode, and a start without `jailer` in `platform.json` is refused. Per VM:

- **chroot** `<vm>/jail/firecracker/<id>/root`, rebuilt for every launch and removed at stop. It holds hard links to the guest kernel (staged once per fleet in `<workspace>/jail-assets`), the VM's drives and a chroot-relative copy of its configuration. The shared overlay image and the kernel are root's and mode 0644 (read-only to the VMM); the VM's own disk (`upper.ext4` or `root.ext4`) is the only file it can write (its uid's, 0600). The chroot is in the fleet's workspace, so it shares the disk's filesystem; it does not inherit an XFS project, so it can link both the image (the fleet's overhead project) and the disk (its tenant project).
- **uid/gid** leased from `jailIds` for as long as the VM's network link exists (`/run/multiplet-jail`), so no two live VMMs share one.
- **namespaces**: mount (the jailer's pivot_root), PID (`--new-pid-ns`; the VMM is PID 1 of its own) and network. The VM's namespace is named after its tap (`ip netns list`). The routed host-side link keeps the tap's name and every host rule, route and shaper; it is a veth whose inner end is joined to the VMM's `tap0` by tc mirred in both directions.
- **seccomp**: Firecracker's default filters (`grep Seccomp /proc/PID/status` shows 2).
- **cgroup**: the VM's leaf in `vm-pool/<domain>/<fleet>/<vm>`, with every memory and CPU control written before launch; the jailer is passed `--parent-cgroup` and no `--cgroup` values, so it only joins that leaf.

The API socket is `<chroot>/run/firecracker.socket`; the node opens it without following symlinks (the chroot root belongs to the VM's uid).

### Updating the controller fleet admission budget

A node whose `platform.json` has `capacity` admits against exactly that, the
same numbers host placement and the cgroup caps use; `init --cpu/--memory-mib/--max-vms`
are then ignored and `capacity-set` is refused. Change capacity by editing
`platform.json` and restarting the node services (hold admission first to stop
new starts). A queued fleet larger than the empty node waits with
`never fits node capacity: needs memoryMiB X > Y` in its `error` and the queue's
`waiting_for`. The rest of this section applies to nodes without platform
capacity (simulation and development states).

Such a node accepts authenticated administrator
commands `capacity` and `capacity-set`. They use the same admin `/v1/commands`
route and token as `hold`; the customer/node API token cannot write this budget.
The operator CLI uses `--state` locally (or callers can send the command JSON to `POST /v1/commands` with the admin bearer token):

```sh
multiplet node --state /path/to/control capacity
multiplet node --state /path/to/control capacity-set '{"cpu":64,"memoryMiB":131072,"vms":1024}'
```

`capacity-set` is a **full replacement** of the existing `capacity` setting, not a
patch: supply all three positive integers `cpu` (minimum 1), `memoryMiB`
(minimum 128), `vms` (minimum 1). Unknown fields, booleans, fractions, non-finite
numbers and missing fields fail without changing the setting or audit. Optional
`nodes` is a nonempty list of `{id,cpu,memoryMiB,vms}`; IDs are unique nonnegative
integers, node dimensions are nonnegative integers, and their sums must exactly
match the three totals. Omit `nodes` for the existing flat one-node model. Copy
all intended dimensions/node limits from the read result before replacing;
concurrent replacements are serialized, with the last committed replacement
winning. A changed value and one `capacity.changed` event containing `previous`
and `capacity` commit atomically under the admission/creation writer lock. An
identical replacement is a no-op, not another event. This requires no migration,
controller restart, host contact, or change to `init`.

Read/set returns `{capacity,committed,over_budget,over_by}`. Committed includes
running, starting and stopping reservations, widened by frozen uncertain
start/reconcile operations. Lowering below committed is allowed and reports the
excess; it does not evict, stop, kill, rewrite or resume a fleet. New starts or
growing reconciles wait until their full request fits. Already committed starts
and non-growing reconciles can finish/release. A long-lived reconciler rereads the
budget under the writer lock for each admission and freezes the operation's
reservation there; preparation and provider calls run outside that lock. Raising
the budget affects future decisions only. The queue's existing hold/run-next,
priority/FIFO, request idempotency, stopped intents and funded active-time lifetime
semantics remain. This command is not a persistent selected-ID campaign queue.

`GET /node/v1/capacity` keeps its existing free headroom fields and adds
`admission_budget` with that same read result. Free `vms` is not a physical live
VM count. Standalone image-build VMs use their separate build ledger
and host placement, outside this fleet admission budget/hold. Thus this is not a
whole-host physical-VM ceiling. A measured stage must prohibit new image builds
(use verified cached images) or separately account for auxiliary/build VMs and
uncertain physical release. Model-request admission limits are also separate.

For a future separately authorized budget change, hold admission, record the
exact previous budget and committed/physical allocations, replace the full
budget, verify the authenticated read and API headroom, then explicitly decide
whether to reopen admission. No setting is activated by shipping this source.
Rollback is another explicit full replacement of the recorded previous budget
while held, followed by an explicit admission decision; blindly restoring a
larger old cap can admit more work. Never use `init` on a populated state, raw SQL,
`maintenance` (which stops all running intent), or a management scheduler as the
update mechanism. Keep accepted specs, journals and user data intact.

When a full replacement removes NUMA node IDs that still hold committed fleet
placements, their reservations continue consuming the controller budget. Known
charges stay on surviving node IDs; unlocated committed charge in each dimension
is conservatively spread across current budget nodes. Frozen in-flight growth
not yet in the fleet record's placement is charged the same way. This is reservation
accounting, not a physical move or rewrite of a running placement. Per-node
headroom can be negative while a budget is exceeded; the API aggregate is clamped
to nonnegative global capacity minus committed resources as well as per-node
headroom. A stale larger placement can conservatively reduce reported room.
Flat/single-node budgets keep their existing aggregate accounting.

## Manual-stop fleet lifetime

New requests may explicitly use `lifetime: {mode: manual, finish: cold}`. No
seconds/warnings are allowed; the operator must stop these runs. Existing
finite (e.g. `3600s`) jobs, warnings and caps are unchanged. Cumulative active accounting
continues; stop excludes inactive time and resume keeps the same run identity.
Views label manual stop instead of a remaining-time countdown. No
controller/harness automatic ending messages are sent for this mode.
