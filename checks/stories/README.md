# User-story acceptance suite

One executable check per story in [`FEATURES.md`](../../FEATURES.md). A release, and every simplification, passes
only when this suite passes end to end.

Each check drives public surfaces only: the `multiplet` CLI, the HTTP API, fleet files, the run viewer's API, and what
a guest sees inside its VM (a VM startup script writes what it observes into a fleet volume, and the check reads it
back with `multiplet pull`). Checks create small fleets (one to eight agents on 512 MiB to 1 GiB VMs with short
lifetimes), track every fleet, dataset, secret and model name they create, and stop and delete them when they finish.
The suite is bash plus `multiplet`, `curl` and `jq`; it needs no other language runtime.

## Running

```bash
checks/stories/run.sh                       # every open story against the endpoint the CLI is logged in to
checks/stories/run.sh US-03 US-14           # chosen stories (id or file-name prefix)
checks/stories/run.sh --heavy               # also the heavy checks (thousands of VMs, long reference runs)
checks/stories/run.sh --jobs 8 --out DIR    # parallel checks; results in DIR
checks/stories/run.sh --list                # the stories and their scope
checks/stories/run.sh --allow-busy          # run even though other fleets are waiting for room
```

A single check also runs on its own: `bash checks/stories/US-02-validate.sh`.

The runner writes `DIR/results.json` (one record per story: id, title, scope, status, reason, seconds), a one-line
summary per story in `DIR/summary.txt`, and each check's log in `DIR/logs/`. Deletions that a check started but did
not see finish are completed by the runner at the end; any fleet still undeleted is listed in `results.json`. The exit
status is 0 when no story failed.

The runner refuses to start while the target has fleets waiting for room (`multiplet queue` is not empty), because
its checks would queue among other work. A check whose fleet stays queued anyway stops that fleet and reports `SKIP`
with the queue's reason.

## Verdicts

Every check ends with exactly one line:

- `PASS: ...`: every part of the story's check ran and held.
- `FAIL: ...`: at least one part failed. A command, route or fleet-file field the story needs that does not exist is a
  failure ("not implemented"), never a skip.
- `SKIP: ...`: the check could not run here, with the reason. When some parts ran, the reason starts with `partial:` and
  says which parts passed and which could not run (for example, a part that needs root on the node, a browser, or a
  second organization).

A check that ends without a verdict, or runs past its time limit, is reported as `FAIL`. A story is never reported as
passing on a partial run.

## Target

`checks/stories/run.sh` runs the `open` stories against the endpoint the installed CLI uses
(`multiplet login`, or `MULTIPLET_ENDPOINT` and `MULTIPLET_TOKEN_FILE`). On a single machine that is the node's own
public API.

What the target needs:

| Need | Used by | How to provide it |
|---|---|---|
| A logged-in CLI, `curl`, `jq` | every check | `multiplet login URL` |
| A model the endpoint serves | model-driven checks | the endpoint's `default` model, or `STORY_MODEL=NAME` |
| Root on the node that runs the fleets | hard-kill, memory pressure, storage search, traffic capture | `STORY_NODE_SHELL` (a command prefix that runs a shell command as root on that node, e.g. `sudo bash -c`) |
| A fresh Ubuntu VM with KVM | US-07 | `STORY_INSTALL_HOST` (ssh), `STORY_INSTALL_MODEL_URL`, `STORY_INSTALL_MODEL` |
| A new version to install | US-26, SR-08 | `STORY_UPGRADE_CMD` |
| A target the suite may fill | US-06, US-10, SR-06 | `STORY_ALLOW_FILL=1` (a dedicated test machine only) |
| A model endpoint the suite may stop | US-43 | `STORY_OUTAGE_MODEL`, `STORY_OUTAGE_STOP_CMD`, `STORY_OUTAGE_START_CMD` |
| A scripted model endpoint | US-44 | `STORY_SCRIPTED_MODEL` |
| A local model and egress capture | US-46 | `STORY_LOCAL_MODEL` and `STORY_NODE_SHELL` |
| A run saved by an older release | US-17 | `STORY_OLD_RUN` (an archive directory) |
| A headless browser | US-21, US-22 | `STORY_BROWSER` (Chromium), `STORY_DASHBOARD_URL` (on a single machine `http://127.0.0.1:8118/dashboard/#token=TOKEN`) |
| TLC | SR-01 | `STORY_TLC_JAR` (tla2tools.jar) and `java` |

Other settings: `STORY_KEEP=1` leaves fleets stopped instead of deleting them; `STORY_DELETE_WAIT` (seconds, default 30)
is how long a check waits for its own deletions before handing them to the runner; `STORY_DELETE_SWEEP` (default 1200)
bounds the runner's final deletions.

Heavy checks are marked `# heavy: yes` in their header and run only with `--heavy`: SR-04 (a 20-minute reference fleet)
and SR-06 (4,000 VMs). With `--heavy`, US-09 also builds an image past its disk bound, US-21 runs on 2,048 agents and
SR-03 starts and stops 1,000 agents.

## Writing a check

A check is `checks/stories/<ID>-<topic>.sh` with a header the runner reads:

```bash
#!/usr/bin/env bash
# story: US-99 Short title
# scope: open
# timeout: 900           # seconds
# heavy: yes             # optional
source "$(dirname "$0")/lib.sh"
need_endpoint            # or need_model, need_heavy
...
ok "part that held"; bad "part that failed"; not_implemented "missing surface"; gap "part that cannot run here"
finish
```

`lib.sh` has the helpers: `launch`/`launch_running` (tracked fleets with unique display names), `wait_phase`,
`wait_outbox`, `probe_script`/`probe_wait`/`pv` (guest probes), `fetch`, `api` (HTTP with the CLI's token),
`run_transcript`, `pull_run` (a saved run as a local directory) and the cleanup that runs on exit.

## Stories

| Id | Story | Scope |
|---|---|---|
| US-01 | Agent-driven onboarding | open |
| US-02 | Validate before launching | open |
| US-03 | Launch and watch | open |
| US-04 | Steer a live fleet | open |
| US-05 | Get the results | open |
| US-06 | Know why it waits | open |
| US-07 | One-command install, bring your own model | open |
| US-08 | Any fleet shape in one file | open |
| US-09 | Prepared images | open |
| US-10 | Guarantees and bursts | open |
| US-11 | Stop, and resume while the run is on its machine | open |
| US-12 | Lifetime, warnings, extend | open |
| US-14 | Delete in one command | open |
| US-15 | Datasets and mounts | open |
| US-16 | Every stop is a complete saved run | open |
| US-17 | Old runs stay usable | open |
| US-18 | Network policy | open |
| US-19 | Opt-in HTTPS interception | open |
| US-20 | Model endpoints: one data model | open |
| US-21 | Local dashboard | open |
| US-22 | Explore a finished run | open |
| US-23 | Accurate usage records | open |
| US-24 | Self-healing | open |
| US-25 | One place for every setting | open |
| US-26 | Upgrade with fleets running | open |
| US-37 | Know the fleet | open |
| US-38 | Message peers | open |
| US-39 | Wait and work in the background | open |
| US-40 | Shared files | open |
| US-41 | Publish results | open |
| US-42 | A real machine | open |
| US-43 | Model outages do not stop fleets | open |
| US-44 | Every tool call in a turn runs | open |
| US-45 | Operator stop switch | open |
| US-46 | With a local model, prompts stay on the machine | open |
| US-48 | Private egress through WireGuard tunnels | open (no check script yet; real-tunnel tests in `crates/network/tests/test_wireguard.rs`) |
| SR-01 | One owner per fact | system |
| SR-02 | Central configuration store | system |
| SR-03 | Performance | system |
| SR-04 | Overhead under 1% (heavy) | system |
| SR-05 | Isolation and leaks | system |
| SR-06 | VMs, cgroups, memory, network capacity (heavy) | system |
| SR-07 | No Python or other interpreter in the product | system |
| SR-08 | Live upgrade | system |
| SR-09 | Durability and visible failure | system |
