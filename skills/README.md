# Fleet skills

Short instructions (about 100 tokens each) that teach a fleet's agents a coordination
convention using only the shell and `/shared`. No tools, services or harness changes.

| Skill | What it does |
|---|---|
| [claims.md](claims.md) | Take items from a shared list without two agents doing the same one: `mkdir` claims, a keep-alive `touch`, takeover of abandoned claims, atomic results. |
| [metrics.md](metrics.md) | Report measurements with `publish(kind="metric", data={...})` to the fleet outbox, so the viewer's Metrics page charts them (best so far, per agent, leaderboard) live and in the archive. |

Why these work: `/shared` (the fleet's default volume, of scope `fleet`) is one NFS
export of the host's directory (`sync`), and
`mkdir` and `rename` are decided atomically by the server, so exactly one agent wins
a race. `flock` is not used: an agent's shell command is its own process, so a lock
would not outlive the command.

## How to use these today

Today, skills are prompt snippets you copy into your fleet's `command` / `prompt` or seed into `/shared/skills/`. There is no automatic `skills:` fleet-file field yet.

- **Experimental (`claims.md`):** Validate on a small test fleet before relying on it for large runs; its timings assume 1–4 hour runs (keep alive every 10 minutes, abandoned after 30).

## Metrics: what the operator adds

`metrics.md` is the agents' side of `multiplet-metrics/v2` (the full, forgiving schema
is described in `spec/DATASETS.md`). Without the skill, one sentence in
the fleet's `command` is enough:

> Report every measurement with publish(kind="metric", data={"metric": "error_cm", "value": 9.8, "note": "what you tried"}).

To say which way is better, the unit, and a reference to beat (the Metrics page draws
it as a dashed line), have an agent publish a declaration, a metric entry without a value:

```
publish(kind="metric", data={"metric": "error_cm", "better": "lower", "unit": "cm", "reference": 8.47, "reference_label": "published baseline"})
```

Undeclared metrics get a direction guessed from their name (marked as a guess).
`multiplet view --live` shows records as they are written; `multiplet archive pack`
indexes them (`metrics` in `index.sqlite`) and marks them on the fleet map.
