# Harness tool transport memory

Admission and harness cgroup enforcement share `placement.harness_memory_mib`:

```
0, with no agents
harnessBaseMiB + max(harnessFloorMiB, agents * agentOverheadMiB)
  + command_slots * toolTransportMiB, otherwise
```

Defaults are 1024 MiB base, 512 MiB floor, 16 MiB per agent and 32 MiB per
command slot. `harnessRuntime.execThreads` controls the slot count; absent,
it equals the agent count. `toolTransportMiB` is a guarantee sized to what a
transport (one VM command worker and one `ssh`) holds in steady state (roughly
12–15 MiB of anonymous memory per in-flight command), not to its worst case. A
single transport's worst case—a full 16 MiB capture with its durable result—is
about 136 MiB (`PEAK_TOOL_TRANSPORT_MIB`); those rare bursts share the base
allowance and the other slots' slack. Zero disables the term for simulations.

Placement records `harnessMemoryMiB`. Enforcement uses that recorded allocation
for `memory.max`, with `memory.swap.max = 0` and `memory.oom.group = 1`.
Changing configuration does not silently reduce an allocation already in use.
