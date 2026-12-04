# ExecutionTarget Specification

`ExecutionTarget` is the single backend-neutral boundary between Multiplet's fleet
lifecycle controller (`multiplet-controller`) and any concrete execution substrate that
runs, observes, and persists agent fleets.

Contract types live in [`kernel::target`](../crates/kernel/src/target.rs); the trait and
the local Firecracker adapter live in [`controller::target`](../crates/controller/src/target.rs).

---

## Design Goals

1. **One seam for all substrates.** Adding a cloud sandbox backend (Modal, E2B, Fly, etc.)
   or a Kubernetes backend (Kata / gVisor / standard pods) requires implementing ONE trait
   (`ExecutionTarget`), not wiring into Firecracker, cgroups, TAP devices, or `hostbase`.
2. **Typed contracts, zero untyped JSON envelopes.** Every operation input (`Operation`),
   result (`OperationResult`), capability receipt (`Capabilities` / `TargetCapabilities`),
   and health snapshot (`Observation`) is strongly typed.
3. **Explicit capability negotiation.** Optional host features (burst memory ballooning,
   live export volume mounts, snapshots, WireGuard egress) are declared in
   `TargetCapabilities` so the controller rejects unsupported fleet specs deterministically
   at validation/admission time rather than failing mid-boot.
4. **Strict authority & idempotency preservation.** Every lifecycle `Operation` carries its
   frozen `permission` epoch and idempotency key; a target MUST respect supersession and
   never launch work under a stale epoch.
5. **Typed information-flow safety.** Raw target/host diagnostics stay in
   `kernel::OperatorText`; tenant-facing failure reasons cross out strictly as
   `kernel::PublicText` via audited scrubbing.

---

## Target Kinds & Feature Matrix

| Capability / Feature | `TargetKind::FirecrackerHost` | `TargetKind::Sandbox` | `TargetKind::Kubernetes` |
|---|---|---|---|
| Fleet lifecycle (`start`, `stop`, `reconcile`, `recover`, `message`, `clone`) | Required | Required | Required |
| Live observation (`observe` -> `Observation`) | Required | Required | Required |
| Async job wakeups (`watch`) | Supported | Supported (webhook/poll) | Supported (watch/informer) |
| `egress` (`EgressMode`) | `WireGuard` (local host tunnel pool) | `ProviderNative` (cloud sandbox egress) | `ProviderNative` (cluster egress/NAT) |
| `supports_burst_memory` (`memoryLimitMiB > memoryMiB`) | `true` (virtio-balloon + `memreclaim`) | `false` (default) | `false` (default) |
| `supports_live_volume_mount` (read stopped volumes in-place) | `true` (loop/ext4 root mount) | `false` (object-store/API fetch) | Optional (`PVC` attach) |
| `supports_snapshots` (VM/volume checkpointing) | `true` | Backend-dependent | Backend-dependent |
| `storage` (`Archive`, `Release`, `Restore`, `Status`) | Host storage runner | Remote object-store sync | CSI / object-store sync |

Targets advertise their exact feature set through `ExecutionTarget::target_capabilities()`.
Any fleet spec requesting a feature not supported by the target (e.g. burst memory on a
sandbox target) is rejected before placement with a deterministic `Unsupported` error.

---

## Trait Contract (`controller::target::ExecutionTarget`)

```rust
pub trait ExecutionTarget: Send + Sync {
    fn kind(&self) -> TargetKind;
    fn target_capabilities(&self) -> Result<TargetCapabilities>;
    fn advertised(&self) -> Result<Capabilities>;
    fn observe(&self, request: &Observe) -> Result<Observation>;
    fn execute(&self, request: &Operation) -> std::result::Result<OperationResult, DriverError>;
    fn watch(&self, request: &Operation, fleet: &str);
    fn storage(&self, action: StorageAction, work: &Path, key: &str) -> kernel::Result<StorageAnswer>;
    fn mount_exports(&self, work: &Path) -> kernel::Result<BTreeMap<String, String>>;
    fn release_exports(&self, work: &Path) -> Box<dyn FnOnce() + Send>;
}
```

### Method Semantics & Error Rules

1. **`execute(&self, request: &Operation)`**
   - **Idempotent on `request.operation_id`**: re-submitting an identical operation must not
     spawn duplicate VMs/sandboxes or lose the previous receipt.
   - **Epoch fencing**: if the target detects a newer stop/epoch, it MUST return
     `OperationResult { disposition: Some("superseded"), .. }` or `DriverError` with a
     `PermissionStale` / `GateRefused` error rather than starting the fleet.
   - **Error classification**:
     - Transient substrate/capacity issues (`Capacity`, `Unavailable`, `HostTimeout`) return
       retriable errors so the controller parks/requeues the fleet without losing data.
     - Permanent spec/capability refusals (`Unsupported`, `BootMemory`, `Refused`) fail
       deterministically without infinite retry loops.
2. **`observe(&self, request: &Observe) -> Result<Observation>`**
   - Read-only and side-effect-free with respect to desired fleet membership.
   - Must report actual runtime liveness (never infer liveness solely from a recorded PID
     or desired state).
   - Must emit finite timestamps (`observed_at`).
3. **`storage` / `mount_exports` / `release_exports`**
   - On targets where `supports_live_volume_mount == false`, `mount_exports` returns a map
     explaining unavailability or an empty map if volumes are served out-of-band, and
     `release_exports` returns a no-op closure.
   - On `FirecrackerHost`, `FirecrackerTarget<'a, T>` delegates directly to the host
     driver's `Backend + OperationDriver + ColdStore + Exports` implementation with zero
     runtime overhead.
   - Any non-Firecracker backend implementing `ExecutionTarget` plugs directly into
     `Controller::over_target(store, target)` via `TargetAdapter<T>`, requiring zero
     Firecracker or Linux host driver code.

---

## Conformance Checklist for New Targets

Any new backend (e.g. `SandboxTarget`, `KubernetesTarget`) must pass:
1. **Capabilities round-trip:** `target_capabilities()` accurately reflects supported
   features and agrees with `advertised()`.
2. **Supersession safety:** A `Start` operation with an older epoch never leaves live
   compute running after a `Stop` at a newer epoch.
3. **Observation honesty:** `observe()` reports stopped/exited workloads accurately after
   an out-of-band crash without mutating desired state.
4. **Error boundary:** No raw backend endpoints, host paths, or credentials leak into
   `PublicText` failure reasons; operator diagnostics stay in `OperatorText`.
5. **Cleanup completeness:** After `Stop` completes, `observe()` reports zero held compute
   resources (satisfying the Verus `core_verified::fleet_phase` invariant "nothing held is
   dropped").
