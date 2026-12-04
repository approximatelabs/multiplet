# Host resource contract

The managed contract is explicit host configuration, independent of who rents
or owns the machine. Source implementation, applied limits, contention
qualification and live deployment are separate states. The API currently reports
`qualified: false`; installing this code does not certify a host or change its
existing layout.

`crates/resources/src/model.rs` defines quantities and validated host profiles.
`crates/resources/src/policy.rs` contains pure packing and queue policy. The Linux adapter
under `crates/resources/src/` owns the durable ledger, observation and
enforcement. Lifecycle code and the memory reclaimer use that same manager.

## Quantities and accounting

| Field | Meaning |
| --- | --- |
| `vcpu` | Guest execution width; must fit one scheduling domain |
| `cpuQuota` | Minimum logical CPU time under contention; defaults to `vcpu` |
| `cpuLimit` | Maximum CPU time; defaults to `vcpu` |
| `memoryMiB` | Guest RAM minimum |
| `memoryLimitMiB` | Greatest guest RAM permission policy may grant |
| `memoryGrantMiB` | Currently backed guest RAM permission, initially the minimum |
| observed memory | Sampled cgroup usage, independently of permission |

CPU minimums round **up** to 0.01 CPU; admission and weights use integer
centi-CPU arithmetic. A ceiling below that effective minimum is rejected.
Each physical NUMA pool is divided into disjoint scheduling domains of at most
100 logical CPUs (64 by default). Each domain has fleet children weighted by
the sum of their VM minimums, then VM leaves weighted by their own minimums.
This avoids equal fleet parents starving fleets with larger aggregate minimums.
Guest width, usable cpusets and inherited CPU bandwidth must support the profile.
This promises CPU time for runnable work, with ordinary Linux scheduling
variation; it does not promise instructions per second, real-time deadlines,
model capacity or filesystem latency.

The workload RAM budget `capacity.memoryMiB` covers both VM and harness trees.
The VM root receives that budget minus the sum of harness reservations. The
separate harness root receives exactly that sum. Per-VM VMM and cache allowances
are charged, along with a pool overhead allowance; remaining capacity can back
burst grants. Untouched minimum backing and unused burst permissions remain
owned. Total grant backing cannot exceed the budget even when usage is low.

`memory.min` protects admitted baselines through every managed ancestor.
`memory.high` controls pressure and `memory.max` bounds each granted footprint.
Swap and balloon auto-deflation are disabled in managed VMs. CPU pools for VMs,
harnesses and controller services are disjoint; generated systemd units put the
controller/reclaimer services on the control pool. Other host software and
inference services must be confined outside the worker pool by the operator.
The reserved host RAM allowance must cover those services as well.

A local model server's CPUs go in the optional `inferenceCpus` list (its
container's cpuset, e.g. `docker inspect -f '{{.HostConfig.CpusetCpus}}'`),
disjoint from the other three pools. To derive a contract around them, put the
list in platform.json `inferenceCpus` and remove `resourceContract`: deploy
derives control, harness and worker CPUs from the rest and caps `capacity.cpu`
at the worker pool. For example, on a 64-CPU host reserving 8 CPUs (`0-7`) for a
local model server leaves 2 control, 4 harness and 50 worker CPUs. Changing the
contract fails closed while allocations exist: apply it with no fleets running.

## Durable ownership and safe handoffs

`<hostRoot>/resources.sqlite` is the sole resource authority, using SQLite WAL
and full synchronization; there is no JSON copy. Keep the database, WAL and SHM together on local durable storage and
back them up using SQLite's backup interface while services run.
Controller admission deducts pool bookkeeping overhead once from the configured
workload budget; individual fleet reservations already include their VM cache
allowances.

CPU increases reserve before enforcement. Decreases retain the old charge until
actuation succeeds. Mixed changes hold a conservative per-domain envelope and
apply decreases first. Replaying an operation is idempotent; changed intent
cannot reuse its identity. A verified later fleet application supersedes earlier
partial intents. Stored placement exports cannot override ledger ownership.

VM replacement holds old/new overlap until old processes and their cgroup
charges are gone. Dead VMMs with charged cache still own their reservations.
Empty-group reclaim runs in a detached worker; a timeout never frees ownership.
An empty cgroup may retain kernel metadata and clean shared executable cache until
removal. Only zero anonymous/shared/dirty/writeback/socket pages permit a journaled
transfer into the measured, bounded parent pool; kernel rmdir also verifies that
no processes or children remain. Root memory caps and pool ownership continue to
apply. Missing accounting or insufficient pool headroom retains the charge.

RAM growth reserves backing before raising permissions. Revocation records a
target while keeping the old grant charged. The reclaimer requires
fresh balloon progress, observed cgroup usage, and successful lower cap readback
before releasing backing. A queued minimum publishes reclaim demand even below
ordinary memory-pressure thresholds; it also fences new burst growth. The ledger reports
what every waiting fleet together is owed (the pool shortfall of their
allocations beside the others, less grants already being returned), and the
reclaimer's one decision takes that back, unused grant first; it revokes in
parallel across VMs of one fleet and settles every returned grant of a pass in
one ledger write;
a start waits in place for up to 30 s while that shortfall shrinks, and its
`booted` stage reports the wait as `reclaim_wait_s`. A VM that misses the
reclaimer's deadline while the node is short is restarted at its guarantee;
the ledger never releases bytes by itself. Kernel OOM preference does not penalize a managed VM merely
because its configuration permits borrowing.

Root budget transfers lower and verify the donor before raising the recipient.
Usage is checked again after the cap write. Potentially blocking memory-limit
shrinks run in per-object fenced workers, with bounded waiting in the manager.
After timeout, later writers wait for the original PID/start-time/boot identity
to exit. An inherited file lock also fences a crash before the PID receipt is
written. They do not issue a conflicting write. Pending writes and retirement
retain charges; a stuck kernel operation can prevent progress on that object
without holding the host allocation lock indefinitely. Runtime worker fences
live in the service's private `XDG_RUNTIME_DIR`, or `/run` if unset, and survive
daemon restarts. A machine reboot removes both runtime fences and old cgroups.

Queue admission retains priority/FIFO and explicit operator controls. After
eight successful bypasses or 60 seconds, an eligible older request gets the
next admission turn. State survives controller restart. Impossible total shapes,
building jobs and unavailable inference dependencies do not reserve that turn.
`resource_queue_policy` in controller settings may override `maxBypass` and
`maxWaitS`. Existing non-preemptible allocations can still prevent a start
indefinitely; bounded bypass is not a universal launch deadline.

## Configuration and observation

`node/examples/resource-contract.json` is a **fragment** for a six-logical-CPU,
64-GiB host: four worker CPUs, one harness CPU, one control CPU, 56 GiB workload
RAM and 8 GiB host/service RAM. Merge it into a complete platform configuration
and choose CPU IDs from the actual topology. It is not an attested sizing result.
`minimumGuestMemoryMiB` defaults to a conservative 512 MiB; lower values require
an image/runtime that boots at that allowance. The node refuses smaller minima
than the profile rather than spending an unfunded temporary boot allowance.

Native execution requires the current resource profile. Missing configuration
is reported as unconfigured and cannot start work. Only the current domain
hierarchy is actuated. Changing a profile with active allocations fails closed;
there is no automatic layout or resource-profile conversion.
Inherited cpuset/bandwidth or memory loss blocks new enforcement as degraded
capacity. The controller cannot restore resources removed by the provider.
Unknown populated or charged cgroups block activation until their ownership is
recovered explicitly. Missing journal entries do not make live processes free.

Driver observation includes a fleet-scoped `resources` extension: requested and
effective CPU minimums, ceilings, current RAM grants, observed usage and sample
times, reservation/enforcement generations, pending operations, revocations and
retiring VM count. Private paths and other fleet records are omitted. Node
`GET /node/v1/info` advertises the mode; fleet GET exposes the last observed
`resource_contract` with `observed_at` and `stale` (60 seconds, or inactive).
These are observations, not a billing-rate change or a fresh reservation.

## Qualification and activation

Before offering guarantees on a new host/image, use a drained disposable KVM
host to test real guest boot at minima, simultaneous wakeups, every CPU domain,
unequal VM regroupings, harness/control saturation, balloon failure and delayed
return, revocation preemption, cache residency, resize overlap, and daemon crash
at each transition boundary. Also remove ancestor capacity and interrupt storage
and inference dependencies. Check cgroup limits, guest state, ledger generations
and delivered CPU time together. Use measured overhead and image minimums from
that campaign; preserve its receipts. Existing live incident hosts are unsuitable
for these synthetic contention tests. This implementation does not deploy or
certify a host automatically.
