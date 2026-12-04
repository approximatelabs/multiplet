# The contract between a node and a control plane

A control plane (the hosted service, or anything else that drives nodes over the node link)
needs the fleet-file format, the node API's wire types and a few shared rules. It needs nothing
else of the node. This page says what that contract is, where it lives in code, and how it
changes.

## One crate: `multiplet-spec`

The contract is the `spec` crate (`crates/spec`, `multiplet_spec`). It already was the
one definition of the fleet file ("nothing else parses or validates fleet files"); the wire
types a control plane exchanges with a node now live there too. One crate rather than a new
`contract` crate beside it: a second crate would split one fact (what a node and a control
plane agree on) over two places, and every node crate already depends on `spec`.

Three more crates are shared and are not node code: `multiplet-core-verified` (zero-dependency
Verus-proved state machines and information-flow policy), `multiplet-kernel` (the error type,
`PublicText`/`OperatorText` visibility boundary, the clock, and the HTTP server a front end
runs on), and `multiplet-link` (what the two ends of a node's link agree on: its paths, its
protocol name, limits and times, the WebSocket connection both ends use (`link::websocket`),
the bytes a node signs, and the node's half: the dialer and the one-time join, which a control
plane's tests dial its hub with).

Rules for what goes in:

- Typed values, constants and pure functions: parsing, validation, normalization, lowering,
  sealing. No I/O beyond parsing bytes it is given: no files, sockets, clocks or processes.
- Its only product dependencies are the two leaves `kernel` (error type, clock) and `config`
  (the limits table, so a limit has one row). Nothing above them.
- The node implements the contract (imports it); a control plane depends on `spec` and on
  nothing else of the node.

| Module | Contract |
| --- | --- |
| `fleet`, `v1`, `yaml`, `names`, `units`, `volumes`, `seeds`, `inputs`, `endpoints`, `upgrade`, `bounds` | (a) Fleet file: parse, validate, normalize, lower to `v1`, naming, the pricing unit (`units::standard_units`), volumes, seeds, inputs, model endpoints and secret names. |
| `limits`, `limit_registry` | (a)/(c) Every limit, its default and hard maximum, a fleet's demand, org totals and reservations. |
| `wire` | (b) The node API: `API_VERSION`, `PREFIX`, the route table `ROUTES` (method, path, name). The node dispatches by it. |
| `errors::Code` | (b) The error codes of the node API's JSON envelope and their HTTP status. |
| `sealed` | (b) Secrets sealed to a node (`mps1` boxes) and values at rest (AES-GCM, bound). |
| `grants` | (b) Model-server grants sent over the link (`POST /node/v1/admission`): fields, checks, hold, decay, `SKEW_S`. |
| `phases`, `ids` | (c) Fleet states and phases (which hold machines, which serve), id formats (`uuid7`). |
| `datasets` | (d) The dataset and run-archive manifest format and its reader over blobs. |
| `hosted` | Shared constants external clients need at build time (unit sizing, default lifetime, build bounds). |

## Version

`wire::API_VERSION` is the contract's version (`/node/v1`, `fleet/v1`, `api_version` in
`GET /info`). Additive changes keep it: a new route, a new optional field, a new error code,
a new limit. Removing or renaming a route, field or code, or changing what one means, is a new
version with a new prefix; node and control plane move to it together. There are no
compatibility modes.

## Generated copies

Browser and API clients read the contract through one generated TypeScript file,
`spec/generated/contract.ts` (`export-spec typescript`: the phase table and shared
bounds). A test holds it to the code. A consumer copies it byte for byte and checks the copy
against the product commit it pins, in one check.
