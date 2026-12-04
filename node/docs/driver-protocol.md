# Execution driver contract

The controller never touches VMs itself. It calls an execution driver configured when initializing the node (`multiplet node init --platform FILE`). Submission YAML cannot supply a host command or replace the driver.

The node sends each JSON driver request over a Unix socket (`<hostRoot>/control.sock`) to the root `multiplet-host` service, which dispatches it through the driver crate and returns a JSON response. The transport timeout is 300 seconds; an unreachable socket, protocol failure, or timeout returns `Unavailable` and the controller retries later. Long operations run as detached jobs under `<hostRoot>/jobs/<operation-id>/`, so restarting either service does not interrupt them.

## Capabilities

The capability handshake has no fleet context:

```json
{"protocol":"fleet-driver/v1alpha1","operation":"capabilities"}
```

```json
{"capabilities":["cold_stop","message","wait_state","setup_internet","network_isolation","connection_logging","internet","proxy_capture","bandwidth_limit","observe","coordination","agent_apps","app_config"],
 "models":[{"name":"default","model":"example-model","backend":"local-sglang"}]}
```

`cold_stop` is required for admission. A spec that asks for internet, proxy capture, a bandwidth cap, burst memory, `spec.network` switches or channels (`apps.session.config.channels`), or any `apps.<name>.config` needs the matching `internet`, `proxy_capture`, `bandwidth_limit`, `memory_burst`, `coordination` or `app_config` capability. `observe` enables health observation, `agent_models` accepts agents on several named models in one fleet (`agents[].model`; a driver without it refuses such a fleet), and `models` lists the named models the node provides (`name` as a fleet writes it, `model` the upstream model id; endpoints stay on the node). The host driver advertises `memory_burst` only when the node's memory reclaimer is enabled. Advertising a capability is a driver guarantee; the handshake does not verify enforcement. Capabilities are cached for a short time.

## Lifecycle requests

### Stop evidence

Harness checkpoint `complete` records natural application completion. A controller
stop normally leaves it false after quiescing work and durably persisting the
harness state. Checkpoint durability and guest disk-flush confirmation are separate.

The host captures each attempted guest flush in memory before VMM teardown and
adds `sync_attempt` to the stop VM result; nothing of it is written to disk. Schema version 1 records VM ID, lifecycle operation ID,
VMM PID/start-ticks/boot identity, start/end epoch seconds, monotonic duration,
eight-second timeout and wall-clock deadline, status, error class/errno, nullable
return code, exact marker-line presence, and sanitized UTF-8 stderr tail (at most
2048 bytes, with a truncation flag). Direct VM stop callers outside a fleet stop may have
a null operation ID. No command arguments, exception message or stdout body are
retained. Sanitization removes terminal escape sequences and non-printing control
characters; it is not a general secret classifier.

Statuses are `confirmed`, `nonzero_exit`, `missing_marker`, `timeout` or `error`.
Only a zero exit status plus an exact `MULTIPLET_SYNCED` line confirms the flush;
the fixed remote command emits that line only after `sync` exits successfully.
Exit 255 is retained without assuming whether SSH or the remote command failed.
Timeouts can retain a partial marker but never confirm the flush. Failed/unknown
flushes still proceed to VM teardown, without retry. The existing `sync_confirmed`,
`stop_mode` and `at` fields keep their meanings. Old receipts remain readable and
their missing typed detail cannot be reconstructed. Kill-only/already-stopped
paths do not fabricate flush attempts. Existing receipt-write failure handling
is unchanged.

Each lifecycle request carries an immutable normalized spec and a stable 32-hex-digit operation ID:

```json
{
  "protocol": "fleet-driver/v1alpha1",
  "operation_id": "d7c093831d824e08954f8ae0b221c979",
  "operation": "stop",
  "generation": 4,
  "workspace": "/absolute/controller-state/projects/example",
  "fleet_uid": "4f1c...",
  "spec": {"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"name":"example"},"spec":"FULL NORMALIZED SPEC OBJECT"},
  "payload": {"strategy":"cold"},
  "policy": {}
}
```

The spec above is abbreviated; real requests contain the complete object. `policy` is the frozen policy object stored with the project.

| Operation | Payload | Required effect |
| --- | --- | --- |
| `build` | `{tags, build, internet, sizing}` | Produce each image: run `setup.sh` once in a build VM of the given `sizing` for the names in `build`, reuse the content-addressed store copy for the rest, and record the image identity |
| `start` | `{"resume": bool}` | Provision or restore the complete allocation; on resume, load saved agents with the fleet's runtime and keep their identities. A fleet whose pinned runtime is gone or speaks another contract starts its agents again on the current runtime from the run folder's files and disks (no harness checkpoint) |
| `reconcile` | `{}` | Converge current membership and bindings from the spec; cancelling an agent's wait does not kill processes on its VM |
| `stop` | `{"strategy": "cold"}` | Fence new work, drain through the current turn within a bounded wait, stop the VMs, save consistent storage and agent state, then release the allocation |
| `recover` | `{"observation"}` | Restart what the observation found broken (VM processes, the harness) from the existing disks and journals |
| `message` | `{"targets", "text"}` | Durably enqueue the message once for the fixed recipient set and wake their waits |

The runtime cancels unfinished work after 150 seconds. At 180 seconds the node ends the checkpoint wait and uses the agent journals for recovery if needed.

Images with setup scripts need `setup_internet`: the build VM has internet even when the fleet's network denies it.

## Responses

A completed operation echoes the operation ID and reports the resulting state:

```json
{"operation_id":"d7c093831d824e08954f8ae0b221c979","status":"stopped"}
```

`start` and `reconcile` must report `running`; `stop` must report `stopped`; the others may report either. Success means the effect is durably recorded, not merely queued.

An operation that is still running returns `{"operation_id": "...", "status": "pending", "detail": "..."}`. The controller repeats the same request later; the driver must return the job's result once it finishes and never start the effect twice.

Errors are `{"error": "...", "code": "..."}`:

- `not_resumable`: the fleet cannot be started on this node's runtime, not even from its files (the from-files start above failed for a reason of the runtime). Return it only after releasing any live allocation from the failed start while keeping the saved data. The controller stops the fleet with reason `runtime_incompatible`.
- `capacity`: the fleet does not fit right now. The controller puts it back in the queue.
- `provider_failure`, or no code: the attempt failed. The controller records an `incident.operation_failed` (critical once retries are spent) and retries a bounded number of times before it requires an explicit retry.

An invalid response is treated like a failed, uncertain attempt.

## Observation

The native driver adds a fleet-scoped `resources` observation extension and a
`resource_contract` capability descriptor. These distinguish unconfigured/managed
mode, requested and effective minima, backed grants, ceilings, retiring
allocations and verified enforcement generation. `qualified:false` is explicit;
a written limit does not prove delivered service. See [resource contract](resource-contract.md).

With the `observe` capability the controller polls each running fleet that has no lifecycle operation in progress:

```json
{"protocol":"fleet-driver/v1alpha1","operation":"observe","workspace":"...","spec":{...},"fleet_uid":"...","memory_after_seq":0}
```

The response (`contracts.Observation`) has `at`, `healthy`, `issues`, `failed_agents`, `vms` and `runtime_alive`, and `memory_ledger`: the memory reclaimer's records after `memory_after_seq`, which the controller turns into fleet events. Issues queue a `recover` operation, unless `revoked` names why the host revoked the fleet's execution (its guard's stop for the current epoch, or the allowance spent; `authority.revoked`): the host then stops the VMs and harness itself, and the fleet is stopping, not failing.

## Rules for drivers

The driver must persist deduplication state with each effect. If it completes an operation or delivers a message and then loses its reply, repeating the same operation must return the receipt without repeating the effect. New intent may arrive while the controller is uncertain; a replay still uses the original spec and generation. Reusing an operation ID with different input is an error.

Do not track or terminate background processes by agent. Removing or rebinding an agent cancels its wait and leaves its processes and files on a surviving VM. A fresh replacement for an agent that could not be recovered reuses its healthy home VM, with its files and jobs. Removing a VM is a separate operation.

Resume is best effort with the currently installed version. There is no requirement to keep old harness binaries or migrate old app state.

The controller serializes mutations and driver calls on one host. A distributed driver would need fencing epochs or leases in addition to operation IDs, so that an obsolete worker cannot keep changing a fleet after another takes over; the filesystem locks do not provide that across machines.
