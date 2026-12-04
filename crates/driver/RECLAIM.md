# Memory reclaim: one tier

The promise (FEATURES.md US-10, SR-06): each VM keeps its guarantee (`memoryMiB`) and may
burst up to `memoryLimitMiB` while the host has room. A VM that will not give burst
memory back in time is killed and restarted at its guarantee, and a VM killed
`reclaim.restart_limit` times stays at its guarantee.

## Mechanism

A VM boots with `memoryLimitMiB` of RAM and a balloon holding it at its guarantee. Its
**grant** is what the balloon leaves it: `limit - balloon target`. The resource ledger
(`resources::Manager`) keeps every grant: it backs grants from the workload pool, sets
the VM's cgroup cap to its grant, refuses a grant the pool cannot back, and settles a
smaller grant once the balloon has reached it. Admission backs guarantees only; burst is
lent from what the pool has left.

## One pass (every `reclaim.interval_s`)

1. Measure: host MemAvailable (less cache that `memory.min` protects), the VM pool cap's
   room, each VM's resident memory and balloon, and from the ledger the pool MiB waiting
   fleets need (`owed`) and what lending may still grant (`lend room`).
2. Settle grants whose balloon reached its target; report each reclaim that landed
   (`vm.memory_reclaimed`, the agents are told when memory they used was taken).
3. `decide` (pure, `decide.rs`) turns those numbers into balloon targets and kills:
   - **Short** when host room < `reclaim.floor_mib` (raised by a waiting start's headroom
     demand) or the pool cap is reached, or when fleets are owed pool MiB. Reclaim until
     `floor + reclaim.hysteresis_mib`: first grant a VM is not using (free for it to give),
     then burst it uses, the VM with the most burst in use first. Never below a guarantee.
   - A reclaim that has not landed within `reclaim.deadline_s` while the node is still
     short: kill that VM and restart it at its guarantee (most burst first, only as many
     as the shortfall needs). No longer short: hold the balloon where it got.
   - **Not short**, no demand waiting, and host room above `floor + hysteresis`: lend to
     VMs using nearly all of their grant (unused < grant / 8), fullest first, each up to
     its limit, within the lend room. VMs held at their guarantee get nothing. When the
     lend room cannot cover them, take back grant other VMs are not using.
4. Apply: each target through `Manager::burst` (fence, ledger, cgroup, balloon PATCH);
   kills in a thread beside the loop. Write `memreclaim/state.json`.

## State kept

- Per VM (`vms/<id>/memory.json`): the reclaim in flight (`pending`: when, balloon target,
  resident before, cause), `preemptions` (memory kills), the last guest OOM count seen,
  counters for usage reports (`reclaims`, `reclaimed_mib_total`, `burst_mib_s`,
  `ballooned_mib_s`, last sample) and the VMM it is about. Fields of older files that are
  no longer read are ignored.
- Per node (`memreclaim/state.json`): the last pass's time and host summary.
- In memory: kill threads in flight; each VMM's last oom_score_adj.
