# Multiplet architecture

Multiplet runs fleets of AI agents. Each agent gets its own Linux VM; agents talk to models, message each other and share files; when the run ends you get a run folder with everything they made.

**One fleet file, one command, one API, whether you run it yourself or on multiplet.ai.** The hosted service adds accounts, billing and cloud machines on top of this source-available node and protocol.

## Repositories

`multiplet` (this repository, source-available under the Multiplet Source License; see `LICENSE`) is everything needed to run fleets on your own machines. The hosted
service at multiplet.ai (accounts, API keys, MCP, console, credits, hosted scheduling and cloud machines) is a
separate, private codebase built on this one. It talks to nodes only through the node API, over the link a node opens to it.

## Layout of `multiplet`

The Rust implementation is in `crates/`.

| Crates | Responsibility |
| --- | --- |
| `spec` | The contract between a node and a control plane (`docs/contract.md`): the fleet file (schema, parser, validation), the node API's routes and error codes, sealed secrets, grants, phases and limits. |
| `archive`, `viewer` | Stored run versions and views of a live or archived run. Browser assets are in `viewer/static/`. |
| `cli` | The `multiplet` command and its operator groups. |
| `node`, `nodecore`, `controller`, `link`, and host crates | Node services, lifecycle ([docs/lifecycle.md](docs/lifecycle.md)), Firecracker VMs, networking, storage and the Affordance harness, plus the node's half of the control-plane link (`crates/link`: WebSocket dialer, Ed25519 challenge-response), sealed secrets and presigned transfers, the node API layer ([docs/api.md](docs/api.md); contract in `node/api/SPEC.md`), and the node's `/healthz` and `/metrics` (`docs/health.md`). |

`node/` holds the node guides, guest boot scripts, Affordance apps and the upstream pin.
`spec/` holds the data formats, generated phase table and TLA+ models. `images/` contains the
guest image builder and Firecracker fetcher. Acceptance checks live in `checks/stories/`.

## Rules

- Everything here runs standalone without requiring any hosted service.
- A single machine serves the public API (`/cp/v1`, node/api/SPEC.md "Public API") from its node, on its loopback listener with the node's admin token: users and the CLI call it. Only a control plane calls the node API, and only over the connection the node opens to it: a node joined to one (`multiplet node join`) dials in over one WebSocket and exposes no port for it.
- Each node has exactly one lifecycle authority (node/api/SPEC.md "Lifecycle authority"): `local`, the standalone node, whose operator creates and runs fleets with `multiplet node --state <dir>` (`multiplet-node --state <dir>`) or its loopback HTTP API (`POST /v1/commands` and `/cp/v1`); or `control-plane`, the managed node (`<state>/link.json`, written by `multiplet node join`), where only the linked control plane creates and runs fleets and the local CLI and admin endpoint keep read and ops commands only. One table, `crates/nodecore/src/lifecycle_authority.rs`, classifies every verb; one function decides.
- A fleet names its model (a named model: one its organization registered at the control plane, or one the node provides and maps to an endpoint) or writes an OpenAI-compatible endpoint inline in the fleet file (node/api/SPEC.md "Model endpoints"); a node refuses endpoint addresses on its own or private networks unless its operator allows them, and serves only the orgs its worker grant lists.
- The fleet file is defined once, in the `spec` crate. Nothing else parses or validates fleet files.
- No deployment specifics in code: hosts, addresses and paths live in a node's `platform.json`.
- One public fleet file format (`fleet/v1`), lowered internally to a normalized representation.
- The agent runtime is Affordance (published separately), pinned by commit and used unmodified. Multiplet behaviour lives in Affordance apps under `node/apps/`.
