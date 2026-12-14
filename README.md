# Multiplet

**[multiplet.ai](https://multiplet.ai)** · **[Docs](https://multiplet.ai/docs/)** · **[Hosted Console](https://console.multiplet.ai/)** · **[Pricing](https://multiplet.ai/pricing/)**

Multiplet runs fleets of hundreds to thousands of LLM agents, each with its own VM, on any x86-64 Linux KVM machine (calling any OpenAI- or Anthropic-compatible model API) or GPU nodes with local serving (such as SGLang or vLLM), and delivers everything they produced.

This repository is everything needed to run fleets on your own machines (serving the public API directly on standalone nodes). The hosted service at [multiplet.ai](https://multiplet.ai) (accounts, billing, console and cloud machines) is built on this code and talks to nodes only through the node API over the link a node opens to it. See [ARCHITECTURE.md](ARCHITECTURE.md).

## Install

On Ubuntu 24.04 (x86-64) with KVM, at least 4 CPUs, 8 GiB of memory and 50 GiB of free disk (40 GiB on an existing XFS partition):

```bash
git clone https://github.com/approximatelabs/multiplet.git
cd multiplet
./install.sh
```

It installs Multiplet on this machine (15 to 45 minutes, mostly one image
build) and puts `multiplet` on your `PATH`. Then name a model server and run a fleet:

```bash
multiplet secret set my-key          # paste your model server's API key
multiplet model set my-model --url https://HOST/v1 --model MODEL_ID --key my-key
multiplet run examples/first-fleet.yaml --yes --watch
```

Any OpenAI-compatible server works (a hosted API, or vLLM, SGLang or Ollama on your network);
pass `--mode anthropic` for Anthropic Messages or `--mode responses` for OpenAI Responses
(with either mode, `--url` is optional and defaults to the provider's API).
[docs/install.md](docs/install.md) says what the installer does and changes, and what to do when
a step fails; [docs/configuration.md](docs/configuration.md) explains the choices in a node's
configuration.

## Layout

The Rust workspace lives at the repository root (`Cargo.toml`, `crates/*`).

| Path | What |
|---|---|
| `crates/spec/` | Fleet file parser and validator shared by the CLI, control plane and node. |
| `crates/archive/` | Pack, verify, search and restore run archives. [Data format](spec/DATASETS.md#run-versions). |
| `crates/viewer/`, `viewer/` | Browser viewer for a live fleet or an archive. The Rust service serves the pages from `viewer/static/`. |
| `crates/cli/` | The `multiplet` command ([CLI reference](docs/cli.md)). The checkout launcher is `./multiplet`. |
| `crates/node/`, `node/` | Node services and release tooling, the [node API and the public API it serves](node/api/SPEC.md), operator docs, guest boot scripts and Affordance apps. |
| `images/` | Fetch pinned Firecracker and the guest kernel, and build the golden VM image. |
| `spec/`, `checks/stories/` | Data formats, TLA+ models and acceptance checks. |
| `skills/` | Coordination conventions for fleets. |

Rules:
- Everything here runs standalone without requiring any hosted service.
- On a single machine the node serves the public API itself; only a control plane calls the node API.
- Keep deployment identifiers out of the repository. Put site-specific settings in the node's local `platform.json`.

The [execution authority operating guide](node/docs/execution-authority.txt) covers owned
constraints, execution permissions and causal receipts. The
[orchestration guide](node/docs/orchestration.txt) maps component responsibilities,
transaction ownership, lock ordering and reconciliation flow.

## Common commands

Builds and tests use the Rust toolchain pinned in `rust-toolchain.toml`.

```bash
./multiplet --help
./multiplet node --state STATE overview
cargo test --locked -p multiplet-spec
cargo test --locked -p multiplet-cli
cargo test --locked -p multiplet-node
checks/stories/run.sh --help
```

`export-spec` regenerates `spec/generated/contract.ts`, the contract for browser and API
clients: the fleet phase table and shared fleet bounds ([docs/contract.md](docs/contract.md)).

```bash
cargo run --quiet --locked -p multiplet-spec --bin export-spec -- typescript > spec/generated/contract.ts
```

Node details: `node/README.md`. Operations: `node/docs/operations.md`. Deleting a stopped fleet and verifying erasure: [docs/delete-fleet.md](docs/delete-fleet.md).

## Licence

Multiplet is source-available under the [Multiplet Source License](LICENSE). You may read, run, modify and
distribute it for your own work, at any scale, including commercially, without payment. Offering fleets as a
service to third parties needs an agreement with Approximate Labs Inc. once your organization and its affiliates
pass 10 million US dollars in revenue over any 12 months; below that, say prominently that the service is built on
Multiplet. The licence has the exact terms. Third-party attributions are in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

The agent runtime Multiplet runs, Affordance, is open source under the Apache License 2.0.
