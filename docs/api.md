# The node API: one layer

## The request path

1. A request arrives over the control-plane link (`nodecore::dialin`) or as a `/cp/v1` call the node
   forwards to itself (`node::public`). Both call `node::api::handle` (or `handle_encoded`, with the
   caller's Accept-Encoding and actor).
2. `api::handle` answers the configuration routes (`config_cmd`) and `/node/v1/usage` itself, then
   calls `handlers::handle`, which counts the request's time.
3. `handlers::dispatch` matches the route table (`multiplet_spec::wire::routes`), parses the query
   and body, opens the node for the state directory (`api::open` -> `api::Node`: the controller over
   `NodeEnv`) and takes the fleet's deletion fence.
4. `handlers::route` calls the route's handler, a plain function `h_x(&Node, &Params, &Value, ids...)`.
   It reads and writes node state directly: the store, run storage and guest files, the meter, the
   controller's own verbs. Answers of tenant routes (`TENANT_ROUTES`) pass `guarded`, which refuses
   one that shows an internal address of a guarded run.
5. Work that needs root or a VM goes through the one boundary: the controller's execution client
   (`NodeEnv` -> the host service socket). Guest-written files are read through it too
   (`api::NodeGuest`).
6. A failure becomes the wire error body in one place (`handlers::error_reply`): status, code, and a
   retry hint where the caller should retry shortly. Routes, bodies, status codes and error texts
   are those of `node/api/SPEC.md` and the story checks.

There are no handler traits. The traits that remain at this layer are boundaries of other crates:
`controller::effects` (the node environment, `NodeEnv`) and nodecore's (guest files, viewing,
transfers, datasets), which the node implements once.

## Tests

Route tests run through `node::api::handle` on a real temporary state directory
(`crates/node/tests/support/state.rs`): `TestNode::new()` opens a node as the services do, and a host
service on its socket answers the driver as the test needs: capabilities only, a given answer, or
`with_fleet_host()` (builds, starts, stops and messages succeed with their effect receipts, starts
and stops are metered, guest files are read as the host service reads them).
`node.tick()` is one reconciler tick of the real controller; `node.run(fleet)` ticks until running.

| File | Routes and behaviour |
|---|---|
| `node_api.rs`, `validate.rs`, `placement.rs`, `assets.rs` | health, losses, secrets, the log tail, admission, info, validation, placement, funding, withdraw, assets |
| `operations.rs`, `messages.rs` | operations and request replay (crash states written into the real store), messages and the outbox |
| `fleet_reads.rs`, `retirement.rs` | capacity, node metrics, builds and build logs, the fleet list and console index, agents, events, metrics, VMs, usage, OOM failures, execution evidence |
| `run_files.rs`, `run_views.rs` | volume files, transcripts, viewed images, the address guard, live and saved run views |
| `transfers.rs`, `archives.rs` | exports, dataset pulls and cache eviction, saved runs sealed and copied, storage |
| `routing.rs`, `handler_helpers.rs` | methods and unknown routes, the error answers, request helpers |

Unit tests of the metrics cache and the message intake's batch commit are in `crates/node/tests/unit/`
(included by `crates/node/src/handlers/`).
