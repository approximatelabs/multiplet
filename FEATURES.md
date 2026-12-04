# Multiplet features

This is the list of what Multiplet must do. It is the product contract.

- **Stories are locked.** Each story names behaviour at a public surface: a CLI command, an API route, a fleet-file
  field, a dashboard view, or what an agent sees in its VM.
- **Internals are free.** State layout, processes, storage formats and line count are not part of the contract.
  Simplify them as far as the stories allow.
- **A story changes only by an explicit product decision.** Adding, removing or weakening a
  story or its check needs an explicit decision recorded alongside the change. Until then, the story stands.
- **Every release must pass the acceptance suite in `checks/stories/`.** The suite runs each automated story's check end to end,
  through public surfaces only; stories requiring external provider infrastructure (such as US-48) are verified manually.

## Scope

- `open`: the single-machine manager in this repository. It takes a fleet file, runs it on this machine's Firecracker
  VMs, and gives a local dashboard to launch, view, monitor and control the fleets. The operator configures the LLM
  endpoint.

Stories in this document describe the `open` product surface and must hold on every standalone machine (and any
external control plane built on top of it). The **local dashboard** is the browser view served by the single-machine
manager. Story IDs are stable identifiers and are not renumbered when a story is retired or moved.

---

## 1. User stories

### A. A person using their own coding agent

**US-01. Agent-driven onboarding.** As a person, I can give my coding agent one message (endpoint, key, docs URL), so
that it learns Multiplet and does the work.
Check: a scripted client that uses only `multiplet --help` and `docs/` validates, runs, watches, messages and downloads
a fleet, and the downloaded files match their checksums. When an MCP server is configured (`STORY_MCP_URL`), it lists
its tools and performs one action.
Scope: `open`

**US-02. Validate before launching.** As a person or agent, I can check a fleet file against real limits before
launching, so that mistakes cost nothing.
Check: `multiplet validate FILE` (`POST /v1/validate`) reports each error with its path and the failing numbers, and
the fleet list is unchanged afterwards. `multiplet limits` lists limits, standard sizes and nameable models. A field
the target cannot run is refused by name, never dropped.
Scope: `open`

**US-03. Launch and watch.** As a person or agent, I can launch a fleet file in one command and follow it to the end,
so that a run needs no hand-holding.
Check: `multiplet run FILE --watch` returns an id and shows phase, agents up and stage times (submitted, built,
admitted, booted, first model call). `list`, `status`, `watch` and `logs --follow` work by id or display name. `watch`
exits non-zero on a failure stop.
Scope: `open`

**US-04. Steer a live fleet.** As a person or agent, I can broadcast, message chosen agents and collect replies, so
that I can redirect a running fleet.
Check: `multiplet message FLEET TEXT [--to A B]` reaches exactly the targets; `ask` prints replies as they arrive and
who has not answered; `outbox --follow` and `replies` read the same log. Send N messages, kill the manager and the
harness with `SIGKILL` right after the acknowledgements, restart: all N appear in the recipients' transcripts, once
each.
Scope: `open`

**US-05. Get the results.** As a person or agent, I can list, read and download every file the fleet made in its
volumes and saved runs, running or stopped, so that I get everything the agents made.
Check: record file hashes on a running fleet. `multiplet files`, `pull` and `download [--tar]` return them while it
runs. Stop the fleet, wait until its hot disks have been packed and removed locally (US-11): the same commands return
the same hashes from the saved run. A repeat `download` transfers only changes and verifies checksums. (Raw VM disk
images are captured when `archive.disks` is set to `true` in `platform.json`; default `false`.)
Scope: `open`

**US-06. Know why it waits.** As a person or agent, I can see a queued fleet's position, reason and rough ETA, so that
waiting is never a mystery.
Check: fill the machine, then launch one more fleet: `multiplet queue` lists waiting fleets in start order, each with a
reason (memory, disk, build, VM slots) and an ETA. `multiplet prioritize` reorders my own queued fleets, and the start
order follows.
Scope: `open`

### B. The operator of a single machine

**US-07. One-command install, bring your own model.** As an operator, I can install on a clean Linux machine with KVM
in one command and point it at my own LLM endpoint, so that I run a fleet the same day.
Check: on a fresh Ubuntu VM, `./install.sh` finishes and puts `multiplet` on `PATH`; after `multiplet model set`,
`multiplet run examples/first-fleet.yaml --yes --watch` runs and stops cleanly. No model server is installed. A step
made to fail says what failed and how to retry. The installed docs explain every configuration key in terms an agent
can use to choose a value (what it does, when to raise or lower it): every key in `multiplet config list` has such an
entry.
Scope: `open`

**US-08. Any fleet shape in one file.** As an operator, I can declare mixed VM sizes and images, explicit agent-to-VM
bindings (one per VM, several per VM, none), per-group prompts and apps, inline app overrides, agentless service VMs
and how agents are named in one `fleet/v1` file, so that one format serves every kind of fleet.
Check: `node/examples/heterogeneous.yaml` launches; `/fleet/vms.json` and `/fleet/agents.json` show each size, image
and binding as declared; an ambiguous binding fails validation. A group's `naming` takes `ids`, `common-names`,
`famous-names`, `random-readable`, `random-hex`, or `random-any` (and `spec.agents[].members` gives an explicit member list); the names in `/fleet/agents.json`
follow the chosen mode and are the same on every launch of the same file. The file is a launch configuration: a running
fleet is never reverted to match it.
Scope: `open`

**US-09. Prepared images.** As an operator, I can give a VM group a setup script that runs once, with internet, on the
golden image, so that VMs boot ready and builds are reused.
Check: `images.NAME.setup` builds once per content; identical inputs reuse the tag; `multiplet build` prebuilds and
`multiplet image TAG` shows it; build logs are readable; a build over its disk bound fails with that reason. The golden
image's SHA-256 is the same before and after a build and a run. Built images are reclaimed by a configured policy
(SR-02): with the policy set to a short age, an unused image is removed, an image a running or stopped fleet needs is
kept, and a later launch rebuilds a removed one.
Scope: `open`

**US-10. Guarantees and bursts.** As an operator, I can give each VM guaranteed CPU and memory plus higher burst
limits, so that small agents pack densely and burst when the machine is idle.
Check: `vcpu`, `cpuQuota`, `cpuLimit`, `memoryMiB` and `memoryLimitMiB` hold: a fleet starts only when its whole
guarantee fits; CPU bursts to `cpuLimit` when free; under a memory-pressure load, burst memory is reclaimed and no VM
drops below its guarantee. If burst memory cannot be reclaimed in time, the VM may be killed: it restarts at its
guarantee, its agents are told, the event is recorded as overhead, and its burst limit is lowered so the same workload
cannot cause kill after kill. `multiplet capacity` shows the operator budget, held and free.
Scope: `open`

**US-11. Stop, and resume while the run is on its machine.** As an operator, I can stop a fleet and resume it later, so that
the same agents continue with their files, notes and harness state.
Check: `multiplet stop FLEET` ends `stopped` with the run saved. Stop drains agents at their next turn boundary within
a bounded wait, then stops the VMs. The command has no modes. A stopped fleet's disks stay on the machine for a
configured time (default 8 h), then are packed to storage and removed locally once the
copy verifies. While the disks are local `multiplet resume` brings back the same agent ids, a sentinel file on a VM disk, and an
agent that recalls its earlier turns. After setting that time short and confirming the local disks are gone, `resume` is
refused with the reason `run_archived`: the saved run is then mounted into a new fleet as a dataset (US-17). Users see only
two states: running and stopped.
Resume does not replay the whole run: a run with ten times as many turns resumes in at most twice the time. After a
runtime change, resume tries; if it cannot, it fails with a named reason (`lifetime_spent`, `runtime_incompatible`,
`dataset_deleted`, `run_deleted`, `run_archived`) and the run stays browsable.
Scope: `open`

**US-12. Lifetime, warnings, extend.** As an operator, I can give a fleet a finite lifetime with warnings, or manual
stop, and extend it, so that runs end on time or run until stopped.
Check: `lifetime: {seconds, warnings: [600, 60]}` warns every agent and stops at the end; expiry reads as an ordinary
stop and raises no alert; an expired fleet resumes only after `multiplet extend`. In `fleet/v1` via the CLI, omitting
`lifetime` defaults to `manual` (`lifetime: {mode: manual}` runs until stopped); raw HTTP `POST /cp/v1/fleets` without `lifetime` or `lifetime_s` defaults to 3600 s.
Scope: `open`

**US-14. Delete in one command.** As an operator, I can permanently delete a stopped fleet and all its data, so that
nothing private of it remains.
Check: plant a canary string in a volume file, a VM disk, a prompt, a message and a fleet secret; stop the fleet.
`multiplet delete FLEET --dry-run` lists what would go; `--yes` removes files, disks, volumes, agent transcripts and
state, journals, model captures, logs, egress logs, the fleet's secrets and every saved run, and returns a receipt.
Afterwards status is `404 deleted`, and a search of the machine's Multiplet storage finds the canary nowhere. Only a
small tombstone (fleet id, deleted) and content-free usage totals remain. A running fleet is refused ("stop it first"); a saved
run another fleet depends on is refused, naming the dependents.
Scope: `open`

**US-15. Datasets and mounts.** As an operator, I can push directories as versioned datasets and mount several named
volumes, seeded from a dataset, read-only or writable, fleet-wide or per VM, so that inputs are reusable and `/shared`
is only the default. Git and URL seeds are not supported: the node fetches nothing for a seed;
to seed from a repository or a download, push it as a dataset.
Check: `multiplet dataset push|pull|list|show|tag|rm` work, and an interrupted push or pull continues where it stopped;
`storage.NAME.{mount, seed, access, scope}` mounts each as declared; no `storage` gives one writable `/shared`; a fleet
file that names a git or URL seed is refused at validation with a message to push a dataset instead. Deleting a
dataset or version names any queued, running or stopped fleet that uses it and refuses the deletion.
Scope: `open`

**US-16. Every stop is a complete saved run.** As an operator, I can inspect a stopped run's full record from the CLI,
so that I have every volume file, transcript and model call.
Check: stop a fleet twice, changing one file in between. `multiplet archive
ls|tree|du|cat|grep|calls|diff|pull|verify` pass on both stops, once while the machine copy exists and once after it is
gone. The saved run contains every volume, agent transcript and model call (plus raw VM disks when
`archive.disks` is set to `true` in `platform.json`; default `false`); `calls` lists each model request with tokens, decoded with the run's own
tokenizer(s); `diff` between the two stops shows only the changed file. On a single machine saved runs are kept forever
unless configured otherwise. How a saved run is stored is internal.
Scope: `open`

**US-17. Old runs stay usable.** As an operator, I can browse any old run, mount it into a new fleet, or register a
fleet's volume as a dataset, so that past work is never stranded.
Check: a run saved by an older release opens in `multiplet view` and the run API without error; a seed
`{dataset: NAME@REF}` naming a saved run mounts it in a new fleet, where its files match their hashes;
`multiplet dataset from-fleet` registers a fleet's volume.
Scope: `open`

**US-18. Network policy.** As an operator, I can give each fleet its own network and set per group which peers it
reaches, which ports it exposes, no internet / full internet / an allowlist, and bandwidth caps, so that agents
collaborate safely.
Check: two fleets on one machine cannot reach each other; `network.default` and `network.groups` set `peers`, `expose`,
`egress: none | internet | {allow: [hosts]}` and `bandwidthMbps {down, up}`; a non-listed host gets `403`; every
outbound connection made in the test appears in the egress log; `publish` opens a port to the operator.
Scope: `open`

**US-19. Opt-in HTTPS interception.** As an operator, I can turn on HTTPS interception for a group, so that every
internet request (and optionally its body) is recorded in the fleet's storage.
Check: `capture: requests | content` routes the group through the fleet proxy, whose CA is at `/fleet/egress-ca.pem`
and trusted in the VMs; an HTTPS `curl` from a VM appears in the egress request log (with body under `content`). Under
the default `capture: connections`, the same `curl` sees the site's real certificate and no request is logged.
Scope: `open`

**US-20. Model endpoints: one data model.** As an operator, I can define an endpoint once (URL, model id, optional key,
tokenizer, chat format) or inline in the fleet file, and assign it per agent group, so that fleets can mix models and
keys never leak.
Check: `multiplet model set|list|rm` and `multiplet secret set|list|rm`; `model: NAME` and
`model: {url, model, key: {secret: S}}` mix in one fleet (`node/examples/hybrid.yaml`). The name `default` is the
operator-provided endpoint. A single machine has one local scope, and secrets are redacted wherever they are shown. Set
a canary string as an endpoint key, force an endpoint error, stop the fleet: the canary appears in no fleet file, saved
run, log, VM filesystem or VM environment. A new endpoint is usable without a restart. An unreachable endpoint is
handled as in US-43.
Scope: `open`

**US-21. Local dashboard.** As an operator, I can open a local dashboard for every fleet on my machine, so that I can
launch, view, monitor and control them.
Check: a scripted browser, on a 2,048-agent fleet. The dashboard lists fleets; pasting a fleet file validates it, shows
the errors or the plan, and launches it on confirm. A fleet page shows per-agent state (decoding, queued for model,
tool, waiting, backing off), tokens/s, the live map with message lines, transcripts, searchable channel and direct
messages, files, VM CPU/RAM against reservation, events, a time split of workload / model wait / Multiplet overhead,
and stop, resume, extend, message and delete actions that take effect. First render is under 2 s; filter, search, pan
and zoom respond in under 1 s; the browser console shows no errors; displayed counts and metrics equal the usage and
outbox APIs.
Scope: `open`

**US-22. Explore a finished run.** As an operator, I can replay a finished run, so that I see who did what, when, with
whom.
Check: a scripted browser, on a 2,048-agent saved run. `multiplet view ARCHIVE` (same pages in the local dashboard)
shows a replay canvas where dragging pans, the wheel zooms both axes and the speed control changes playback rate;
per-agent decoding/waiting/tool lanes; DMs drawn distinct from channels; file and message search that finds a planted
string; usage; charts of agent-published metrics. Counts equal the saved run's records; interactions respond in under
1 s with no browser console errors.
Scope: `open`

**US-23. Accurate usage records.** As an operator, I can read exact usage per fleet, so that every resource is
accounted for.
Check: the usage API and the saved run give, per agent and fleet: every model request (model, input/cached/output
tokens, latency), every tool call, measured CPU-seconds and RAM over time per VM, VM sizes, reservations held, each
start and stop with its cause, and Multiplet overhead. A script that sums the raw records reproduces every total.
Scope: `open`

**US-24. Self-healing.** As an operator, I can rely on a crashed VM or harness being restarted and reattached while the
rest continue, so that one failure doesn't end a run.
Check: killing one VM mid-run brings it back with the same agent and disk while the other agents keep taking turns; an
agent made to crash repeatedly is replaced by a fresh one and an incident is recorded; unrecovered state is kept in the
saved run.
Scope: `open`

**US-25. One place for every setting.** As an operator, I can see and change every tunable (retention, hot-disk time,
image reclamation, limits, quotas, timeouts, reserves) in one configuration store and preview a change, so that
behaviour is never controlled by knobs scattered through the code.
Check: `multiplet config list` shows every documented key with value, default, range and effect.
`multiplet config set KEY VALUE --dry-run` names the fleets that would wait, stop or be refused and changes nothing;
without `--dry-run` the change takes effect on the running system. Credentials the CLI reads from the user's
environment are not tunables. See SR-02.
Scope: `open`

**US-26. Upgrade with fleets running.** As an operator, I can upgrade Multiplet while a fleet runs, so that upgrades
never cost a run.
Check: start a fleet, install a new version; agents keep taking turns across the upgrade (for a harness-runtime change,
the fleet is resumed and continues); each step is timed and reported.
Scope: `open`

**US-43. Model outages do not stop fleets.** As an operator, I can restart or lose a model server while fleets run, so
that a model outage costs time, not runs.
Check: stop the model endpoint mid-run for several minutes. The fleet stays running; its agents retry with backoff and
show as backing off in the dashboard and in `status`; no agent is replaced and nothing is stopped. Start the endpoint
again: every agent takes its next turn without any command.
Scope: `open`

**US-45. Operator stop switch.** As an operator, I can stop or cut off any fleet at once and freeze the queue, so that
I can protect the machine.
Check: one command stops a named fleet immediately, with its run saved. One command cuts a fleet off from its model
endpoint: its agents show as backing off and no further model request is made. One command freezes the queue: running
fleets continue, new and queued fleets wait with a reason that says the queue is frozen (US-06), and unfreezing starts them in
order.
Scope: `open`

**US-46. With a local model, prompts stay on the machine.** As an operator, I can run fleets on a model served on my
own machine or network, so that no prompt or reply reaches a third party I did not configure.
Check: with only a local endpoint configured and agent egress set to `none`, run a fleet whose prompts contain a canary
string while recording the host's outbound traffic: the manager and its services open no connection beyond the
configured endpoint, and the canary appears in no outbound payload.
Scope: `open`

**US-48. Private egress through WireGuard tunnels.** As an operator, I can point one node configuration key at a
directory of my provider's WireGuard client configs, so that each fleet's internet traffic (DNS included) leaves through
a random set of those tunnels, only through the fleet's egress proxy, never by my machine's own address, and keeps flowing
when a tunnel dies.
Check (verified manually with external WireGuard provider configs; no automated story script in `checks/stories/`): with `network.wireguard_dir` set, start a fleet of internet VMs (plain `internet`): its `network.wireguard` event
shows the tunnels requested and healthy (up to 250 per fleet, matching `network.wireguard_per_fleet`), and each VM resolves names and fetches an HTTPS what-is-my-ip
service, which returns that VM's tunnel address (VMs on different tunnels see different addresses), and each DNS query
and connection is in the fleet's connection log with its tunnel. ICMP and UDP other than DNS from a VM are refused.
With `network.wireguard_route_table` set, the tunnels' own packets leave by that table's interface. Drop one tunnel's
server traffic while a VM uses it: that VM's next request succeeds through another of the fleet's tunnels within about
2.5 s, and the dead tunnel is replaced at the next periodic check. A start attempts at most the requested tunnels plus a
bounded few, and the node at most `network.wireguard_handshakes_per_min`. With no healthy tunnel the VM's traffic fails
with a clear error; at no point does any VM traffic leave by the machine's own address. A new fleet in a former fleet's
address slot is never affected by that fleet's teardown. After the fleet stops or is deleted, none of its links or tables
remain.
Scope: `open`

### C. The agents inside a fleet

**US-37. Know the fleet.** As an agent, I can read who I am, the goal, that I am one of N, my resources, my peers'
names, IPs and VMs, and the models, volumes and network rules, so that the fleet organises itself without preset roles.
Check: in a VM, `/fleet/fleet.json`, `agents.json`, `vms.json`, `volumes.json` and `README.md` exist, refuse writes,
refresh on every start, and match the fleet file. An agent's first prompt contains the shared goal and its own group's
prompt, and no other group's.
Scope: `open`

**US-38. Message peers.** As an agent, I can message a peer, broadcast, and create, list, join, leave and post to
channels, so that the fleet coordinates.
Check: a DM arrives with the recipient's next turn, sender stamped by the runtime; everyone starts in the full-fleet
channel unless it is off; `apps.channels` rules (size, modulo, members) give the declared membership;
`permissions.default.message: none` removes messaging.
Scope: `open`

**US-39. Wait and work in the background.** As an agent, I can run long work in the background and wait on a timer,
process or file event, every wait bounded, so that I don't burn turns polling.
Check: the 60 s command cap is stated to the agent; background processes outlive it. A wait is an explicit "idle until
something interrupts me": PID, file and timer waits return on their event or at their bound (at most 30 min), and an
incoming message always ends a wait and arrives as the next turn. Messages never interrupt tool calls, thinking or any
other normal work: a message sent during a long tool call is delivered with the next turn, after the call returns. A
timer set before a stop fires after resume at its original remaining time, not early.
Scope: `open`

**US-40. Shared files.** As an agent, I can read and write the fleet's shared volumes and read mounted datasets, so
that we share plans, inputs and products.
Check: a file one agent writes in `/shared` is readable by every other agent within a second; read-only mounts refuse
writes; filling one volume gives `ENOSPC` to its writers while writes to other volumes and VM disks succeed; the same
holds with more than 4,000 agents on one volume. VM-less agents have no files.
Scope: `open`

**US-41. Publish results.** As an agent, I can publish results, metrics and replies to the fleet outbox, so that the
people steering the fleet see them.
Check: `publish` appends an entry with runtime-stamped author, kind, text, data and file paths; `reply_to` replies show
in `multiplet replies`; killing the harness during a burst of publishes leaves each acknowledged entry in the outbox
exactly once; `tools.publish: false` removes the tool.
Scope: `open`

**US-42. A real machine.** As an agent, I get my own Linux VM with sudo, the declared resources, Python/uv, Node and
Rust tooling, and no management credentials, so that I work as a developer would.
Check: in the VM, CPU and memory match the declared size; `sudo` works; the toolchains run. Plant canary values as the
management SSH key, a host secret and an endpoint key: none is found in the VM's filesystem, environment or the agent's
context.
Scope: `open`

**US-44. Every tool call in a turn runs.** As an agent, I can make several tool calls in one turn, so that I work in
batches instead of one call per model request.
Check: a model reply containing several tool calls (driven from a scripted endpoint) leads to every call being run and
every result returned in the next request, in order. The transcript and the usage records show each call.
Scope: `open`

---

## 2. System requirements

**SR-01. One owner per fact.** Each fact (fleet state, placement, usage, allowance, phase) has one writer and one
canonical record. Everything else derives from append-only logs. There is one control authority, never distributed.
Every state machine is named and stored. The TLA+ models in `spec/tla/` stay aligned with behaviour: a change to a
state machine changes its model in the same release. The release gate runs the TLA+ configurations, the small ones first, within 90 minutes.
Check: snapshot the public output of `list`, `status`, `queue`, usage and `archive`; stop the services; delete every
derived cache and index, leaving only the logs; restart: the same output returns, byte for byte. The TLA+ models check
clean, and the state transitions recorded during the acceptance run are transitions the models allow.

**SR-02. Central configuration store.** Every tunable lives in one store with its default, limits and effect
documented. Changes are versioned and can be dry-run with a delta. The store's keys include:

- hot-disk retention: how long a stopped fleet's disks stay on the machine before they are packed and removed locally.
  Default 8 h.
- saved-run retention: how long saved runs are kept. Default forever on a single machine.
- built-image reclamation: when an unused built image is removed (US-09).

Check: the US-25 check. In addition, a lint in the build fails on any configuration read outside the store.

**SR-03. Performance.** Measured on real fleets, from the CLI, and reported every release.

Release gates. A release that misses one fails. Gates only tighten.

- Submission to fully running: under 60 s for a small fleet (the first-fleet example).
- 1,000 agents up in under 2 min, and down in under 2 min.
- One host runs 4,000 tiny VMs.
- A stop is saved in under 1 min.
- Routine API and dashboard responses under 1 s.

Direction. Reported every release; not gates yet.

- Submission to fully running in under 20 s.
- Boot under 60 s at every scale.
- 10,000 harness agents and 100,000 channel messages per hour.
- Tests, gates and a full deploy in 30 s.
- Any wait over 60 s anywhere in the system is a target for optimization.

Check: `multiplet run --watch`, `stop` and the usage API give each gate's number on the reference runs; the release
report lists gates and direction numbers next to the previous release's.

**SR-04. Overhead under 1%.** Multiplet-owned time (scheduling, boot, stop, reclaim waits and kills, harness render) is
under 1% of agent time.
Check: on the reference fleet, the usage API gives Multiplet overhead under 1% of total agent time, and untraced time
under 1% of total agent time.

**SR-05. Isolation and leaks.** Fleets are isolated from each other (network, volumes, processes). A leak raises an
error where it starts instead of being stripped later. Secrets are encrypted at rest and never enter saved runs, logs
or VMs. People get everything their agents made and did, and nothing about the machines underneath. How this is
enforced is internal.
Check: two fleets on one machine, each with planted canary files, processes, secrets and prompts: from inside one
fleet's VMs and through every command and API scoped to it, nothing of the other is reachable or visible, and no
planted secret appears in any saved run, log or VM.

**SR-06. VMs, cgroups, memory, network capacity.** Every VM runs under the Firecracker jailer. Limits nest host →
Multiplet → VM pool → fleet → VM. Harness and control run in their own trees. The host's remote-access services and the
operator's terminals are never starved. Burst memory is reclaimed by ballooning without breaking guarantees, and the
reclaimer is correct and fast under pressure. When burst memory cannot be ballooned back in time, the reclaimer may
kill the VM: it restarts at its guarantee, its agents are told, the event is recorded as overhead, and its burst limit
is lowered after a kill so the same command cannot loop kill after kill. The strategy may evolve; the guarantees may
not. One host runs at least 4,000 tiny VMs (the default `/16` lease pool provides 112 concurrent fleet network slots; smaller per-fleet subnets are a future scaling option if more concurrent fleets per host are needed), and fleet address ranges cannot collide
with the host's by construction. Orphan VMs are removed.
Check: a 4,000-VM run; a memory-pressure test in which no VM goes under its guarantee, a remote login to the host stays
responsive, and no VM is killed twice for the same cause; an address-allocation test over the host's own ranges; a VM
process started outside any fleet is removed.

**SR-07. No Python or other interpreter in the product.** Installer, CLI, control plane, node services and viewer need
no Python and no other language interpreter. The installer's shell script, KVM, Firecracker and systemd are fine. What
agents run in their VMs is theirs.
Check: the product checkout has no tracked Python sources, bytecode or packaging files, and
the assembled release ships no Python sources or bytecode. Install and every story pass on
a machine with no Python or other language runtime installed.

**SR-08. Live upgrade.** An upgrade never stops running fleets. A harness-runtime change may need a resume, which then
succeeds or fails with a named reason. The pinned harness runtime follows its upstream main.
Check: US-26.

**SR-09. Durability and visible failure.** Journals never fail for lack of space. Saving a run is automatic and
survives interruption. A remote copy is verified before the local one is deleted. Acknowledged messages survive a
crash. Missing state never gives a silently empty answer.
Check: hard-kill the machine (`SIGKILL` of every service, or power-off of a test VM) during a save and right after a
message is acknowledged; after restart `multiplet archive verify` passes and the message is delivered. Fill the journal
disk: writes are refused upstream with a reason and no journal entry is lost. Start the manager against a missing or
corrupt state path: it exits non-zero with an explicit error and creates no empty database.
