# Node health: `/healthz` and `/metrics`

A Multiplet node exposes two lightweight, unauthenticated endpoints on its loopback admin port
(`127.0.0.1:8118` by default) for liveness checks and Prometheus scraping, plus an on-demand
summary report at `GET /health` (`GET /node/v1/health` over a control-plane link, and
`multiplet node health`). Nothing runs in a background health-polling thread.

## `GET /healthz`

Answers whether the node service can operate, in constant time (no per-fleet scans).

- **HTTP `200`**: `status` is `"ok"` (empty `reasons`) or `"degraded"` (one or more reasons).
- **HTTP `503`**: `status` is `"down"` when the node's SQLite database cannot be read.

Response shape:

```json
{
  "service": "multiplet",
  "status": "degraded",
  "reasons": [
    {
      "check": "model.unreachable",
      "key": "default",
      "severity": "critical",
      "detail": "model default: its endpoint does not answer (...)"
    }
  ]
}
```

### Checks and recorded warnings

| Check | Severity | Meaning |
|---|---|---|
| `database` | critical | The node SQLite database did not answer a read within the store's busy timeout. |
| `service.host` | critical | The root host service socket (`multiplet-host`) did not accept a connection. |
| `memory.reclaimer` | critical | Burst-RAM reclaim is enabled and the reclaimer has not completed a pass within `3 × interval_s` (at least 30 s). |
| `model.unreachable` | critical (`default`), warning (other named models) | A named model's endpoint did not accept a TCP connection (same cached 10 s probe as `info.models[].healthy`). |
| `model.platform_refusal` | critical | A platform model profile has an open provider refusal (`401`/`402`/`403`/unknown-model `404`). |
| `config.refused` | warning | One or more configuration store values failed to apply. |
| `storage.image_store` | warning | The last image-store eviction pass found the store over budget with every image held. |
| `effects_log.damaged`, `effects_log.torn_tail` | warning | Corrupted or torn bytes were quarantined in the effects log since the service started. |

## `GET /metrics`

Serves counters, gauges, and histograms in Prometheus text exposition format (`text/plain; version=0.0.4`), updated inline where events occur. Over a control-plane link, `GET /node/v1/metrics` returns `{"content_type": "text/plain; version=0.0.4", "text": "..."}`.

The complete metric catalogue lives in [`crates/kernel/src/metrics.rs`](../crates/kernel/src/metrics.rs). Labels are strictly bounded: no label ever names a fleet or agent (`multiplet_model_output_tokens_total` carries a `model` label for the fleet's model name), and each metric keeps at most 64 label sets.

### Key metric families

- **Fleets and stages**: `multiplet_fleets{phase}`, `multiplet_fleet_stage_seconds{stage}`
- **Operations**: `multiplet_operations_total{kind,status}`, `multiplet_operation_seconds{kind}`
- **Model calls and throughput**: `multiplet_model_calls_total{outcome}`, `multiplet_model_call_seconds`, `multiplet_model_output_tokens_total{model}`
- **Events**: `multiplet_events_total{kind}` (counts fleet events such as `vm.out_of_memory`, `incident.agent_lost`, `incident.memory_reclaim`, `fleet.capacity_wait`, `lifetime.exhausted`)
- **API and upkeep**: `multiplet_api_request_seconds{route}`, `multiplet_api_faults_total{route}`, `multiplet_upkeep_failures_total{task}`, `multiplet_writer_lock_slow_total{event=wait|hold}`
- **Memory and storage**: `multiplet_vm_slice_memory_bytes`, `multiplet_vm_slice_memory_max_bytes`, `multiplet_database_bytes`, `multiplet_database_free_bytes`, `multiplet_image_store_bytes`, `multiplet_image_store_limit_bytes`, `multiplet_image_store_full`, `multiplet_effects_log_quarantined_total{reason}`

## `GET /health` and `multiplet node health`

`GET /health` (admin bearer token), `GET /node/v1/health` (over the control-plane link), and `multiplet node health` assemble an on-demand report combining:

- `signals`: the `/healthz` reasons in `{id, key, severity, summary, source}` form.
- `packing`: current capacity, committed reservations, active fleets, queued fleets (`waited_s` and `reason`), and per-model in-flight/queued harness counts and output token rates.
- `lifecycle_authority`: `local` or `control-plane` mode and any unowned fleets.
- `process`: node service start timestamp.

## Alerting and external telemetry

Alerting lives outside the node. Build alert rules over `/metrics` and fleet events (`GET /node/v1/fleets/{id}/events` and `GET /node/v1/losses`):

- **Per-fleet incidents** (`vm.out_of_memory`, `incident.agent_lost`, `incident.memory_reclaim`, `fleet.stage` with `slow: true`) are recorded as fleet events and tallied in `multiplet_events_total{kind}`.
- **Model server internals** (KV-cache utilization, inference server queue depth) should be scraped directly from the model server's own `/metrics` endpoint.
- **Host and unit health** (systemd restarts, host CPU/memory pressure, cgroup stats) should be collected with standard host/systemd/cgroup exporters.
