# Shared helpers for the user-story checks. Every check sources this file.
#
# A check drives only public surfaces: the `multiplet` CLI, the HTTP API, fleet files and
# what a guest sees (through VM startup scripts that write into a fleet volume). It ends by
# printing exactly one verdict line:
#
#   PASS: <what was verified>
#   FAIL: <what failed>
#   SKIP: <why it could not run here>
#
# A story passes only when every part of its check ran and held. A check that could run only
# some parts here (for example, the rest needs root on the node, a browser or a second org)
# reports SKIP with a reason starting "partial:" that names what passed and what did not run.
# Any failed part makes the story FAIL. A command or field the story needs that does not
# exist is a failure ("not implemented"), never a skip.
#
# Environment (set by run.sh, or by hand when running one check):
#   STORY_TARGET       local | hosted (default local)
#   STORY_HEAVY        1 to allow heavy checks
#   STORY_RUN          short run tag used in fleet display names (default: a timestamp)
#   STORY_STATE_DIR    where checks record what they created and what is still being deleted
#   STORY_MODEL        the model name model-driven checks use (default: default)
#   STORY_KEEP         1 to leave fleets in place (stopped) instead of deleting them
#   MULTIPLET_BIN      the CLI (default: multiplet on PATH, else the installed node's copy)
#   MULTIPLET_ENDPOINT / MULTIPLET_TOKEN_FILE   as for the CLI

set -uo pipefail

STORIES_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO_ROOT=$(cd "$STORIES_DIR/../.." && pwd)
STORY_FILE=$(basename "$0" .sh)
if [[ $STORY_FILE =~ ^((US|SR)-[0-9]+) ]]; then STORY_ID=${BASH_REMATCH[1]}; else STORY_ID=$STORY_FILE; fi
STORY_SLUG=$(tr 'A-Z' 'a-z' <<<"$STORY_ID")
: "${STORY_TARGET:=local}"
: "${STORY_HEAVY:=0}"
: "${STORY_RUN:=$(date -u +%m%d%H%M%S)}"
: "${STORY_STATE_DIR:=${TMPDIR:-/tmp}/multiplet-stories-$STORY_RUN}"
: "${STORY_MODEL:=default}"
: "${STORY_KEEP:=0}"
mkdir -p "$STORY_STATE_DIR"
TMP=$(mktemp -d "${TMPDIR:-/tmp}/story-$STORY_SLUG.XXXXXX")
: >"$TMP/fleets"; : >"$TMP/datasets"; : >"$TMP/models"; : >"$TMP/secrets"

log() { printf '%s %s\n' "$(date -u +%H:%M:%S)" "$*" >&2; }

# ---------------------------------------------------------------- verdicts
OKS=(); BADS=(); GAPS=(); API_CODE=; PHASE=; STATUS=
ok()  { OKS+=("$1"); log "ok: $1"; }
bad() { BADS+=("$1"); log "BAD: $1"; }
gap() { GAPS+=("$1"); log "not exercised: $1"; }
# expect DESCRIPTION COMMAND...: run the command; record the part as ok or bad.
expect() { local d=$1; shift; if "$@" >/dev/null 2>&1; then ok "$d"; else bad "$d"; fi; }
_verdict_printed=0
_say() { _verdict_printed=1; printf '%s\n' "$1"; }
pass() { _say "PASS: $*"; exit 0; }
fail() { _say "FAIL: $*"; exit 1; }
skip() { _say "SKIP: $*"; exit 3; }
# finish: the verdict from the recorded parts.
finish() {
  local IFS=';'
  if ((${#BADS[@]})); then
    fail "$(printf '%s; ' "${BADS[@]}" | sed 's/; $//') (${#OKS[@]} other parts passed)"
  elif ((${#GAPS[@]})); then
    skip "partial: ${#OKS[@]} parts passed; could not run here: $(printf '%s; ' "${GAPS[@]}" | sed 's/; $//')"
  elif ((${#OKS[@]})); then
    pass "${#OKS[@]} parts verified: $(printf '%s; ' "${OKS[@]}" | sed 's/; $//')"
  else
    fail "the check recorded no result"
  fi
}

# ---------------------------------------------------------------- CLI and API
if [[ -n ${MULTIPLET_BIN:-} ]]; then MP=$MULTIPLET_BIN
elif command -v multiplet >/dev/null 2>&1; then MP=$(command -v multiplet)
elif [[ -x /data/multiplet/app/bin/multiplet ]]; then MP=/data/multiplet/app/bin/multiplet
else MP=; fi
CONFIG_DIR=${XDG_CONFIG_HOME:-$HOME/.config}/multiplet
: "${MULTIPLET_TOKEN_FILE:=}"
TOKEN_FILE=${MULTIPLET_TOKEN_FILE:-$CONFIG_DIR/token}

_token() {
  [[ -r $TOKEN_FILE ]] || return 1
  local t; t=$(cat "$TOKEN_FILE")
  if [[ ${t:0:1} == '{' ]]; then jq -r .token <<<"$t"; else printf '%s' "$t" | tr -d '[:space:]'; fi
}
# The endpoint: MULTIPLET_ENDPOINT, else `multiplet login`'s, else the stored token's origin.
_endpoint() {
  if [[ -n ${MULTIPLET_ENDPOINT:-} ]]; then printf '%s' "$MULTIPLET_ENDPOINT"; return; fi
  local e=; [[ -r $CONFIG_DIR/config.json ]] && e=$(jq -r '.endpoint // empty' "$CONFIG_DIR/config.json" 2>/dev/null)
  if [[ -z $e && -r $TOKEN_FILE && $(head -c1 "$TOKEN_FILE") == '{' ]]; then
    e=$(jq -r '.origin // empty' "$TOKEN_FILE")
  fi
  printf '%s' "$e"
}
ENDPOINT=$(_endpoint)
[[ -n $ENDPOINT ]] && export MULTIPLET_ENDPOINT=$ENDPOINT
mp() { "$MP" "$@"; }

# The API prefix: /v1 at a public v1 root, /cp/v1 on a standalone node or control plane.
API_PREFIX=${STORY_API_PREFIX:-}
_api_prefix() {
  [[ -n $API_PREFIX ]] && return
  local tok; tok=$(_token) || return
  if [[ $(curl -s -o /dev/null -w '%{http_code}' -m 20 -H "Authorization: Bearer $tok" "$ENDPOINT/v1/limits") == 200 ]]; then
    API_PREFIX=/v1
  else
    API_PREFIX=/cp/v1
  fi
}
# api METHOD PATH [JSON-BODY]: sets API_CODE and writes the body to $TMP/api.body (also printed).
api() {
  _api_prefix
  local m=$1 p=$2 data=${3:-} tok; tok=$(_token)
  local args=(-sS -m 60 -o "$TMP/api.body" -w '%{http_code}' -X "$m" -H "Authorization: Bearer $tok")
  [[ -n $data ]] && args+=(-H 'Content-Type: application/json' --data "$data")
  API_CODE=$(curl "${args[@]}" "$ENDPOINT$API_PREFIX$p" 2>"$TMP/api.err") || API_CODE=000
  cat "$TMP/api.body" 2>/dev/null
}
is_hosted() { _api_prefix; [[ $API_PREFIX == /v1 ]]; }

# ---------------------------------------------------------------- preconditions
need_cli() {
  [[ -n $MP && -x $MP ]] || skip "no multiplet CLI found (set MULTIPLET_BIN or put multiplet on PATH)"
}
need_endpoint() {
  need_cli
  [[ -n $ENDPOINT ]] || skip "no endpoint configured (multiplet login, or MULTIPLET_ENDPOINT)"
  _token >/dev/null || skip "no token file at $TOKEN_FILE"
  local i
  for i in 1 2 3 4 5 6; do mp limits >"$TMP/limits.json" 2>"$TMP/limits.err" && return 0; sleep 10; done
  skip "endpoint unreachable for a minute: $(head -c 200 "$TMP/limits.err")"
}
need_model() {
  need_endpoint
  jq -e --arg m "$STORY_MODEL" '.models[]? | select(.name == $m)' "$TMP/limits.json" >/dev/null \
    || skip "model '$STORY_MODEL' is not offered by this endpoint (multiplet limits); set STORY_MODEL"
}
need_heavy() { [[ $STORY_HEAVY == 1 ]] || skip "heavy check: run with --heavy"; }

# ---------------------------------------------------------------- fleets
fleet_name() { printf 'st-%s-%s-%s' "$STORY_RUN" "$STORY_SLUG" "${1:-f}"; }
# launch FILE [LABEL] [extra run args...]: sets FLEET (and LAUNCH_OUT, LAUNCH_ERR).
launch() {
  local file=$1 label=${2:-f}; shift 2 2>/dev/null || shift $#
  local name; name=$(fleet_name "$label")
  FLEET=
  if LAUNCH_OUT=$(mp run --yes --name "$name" "$@" "$file" 2>"$TMP/launch.err"); then
    FLEET=$(jq -r '.fleet_id // empty' <<<"$LAUNCH_OUT" 2>/dev/null | head -1)
  fi
  LAUNCH_ERR=$(cat "$TMP/launch.err")
  [[ -n $FLEET ]] || return 1
  echo "$FLEET" >>"$TMP/fleets"
  echo "$FLEET $name $STORY_ID" >>"$STORY_STATE_DIR/created"
  log "launched $name = $FLEET"
}
track_fleet() { echo "$1" >>"$TMP/fleets"; echo "$1 ${2:-} $STORY_ID" >>"$STORY_STATE_DIR/created"; }
status_json() { mp status "$1" 2>/dev/null; }
phase_of() { status_json "$1" | jq -r '.phase // "unknown"'; }
# wait_phase FLEET REGEX [TIMEOUT]: 0 when the phase matches, 2 when it stopped instead, 1 on timeout.
wait_phase() {
  local f=$1 want=$2 t=${3:-300} end=$((SECONDS + ${3:-300})) p s
  while ((SECONDS < end)); do
    s=$(status_json "$f"); p=$(jq -r '.phase // "unknown"' <<<"$s" 2>/dev/null)
    PHASE=$p; STATUS=$s
    [[ $p =~ ^($want)$ ]] && return 0
    [[ $p == stopped && ! stopped =~ ^($want)$ ]] && return 2
    sleep 3
  done
  return 1
}
wait_running() { wait_phase "$1" running "${2:-420}"; }
wait_stopped() { wait_phase "$1" stopped "${2:-300}"; }
stop_fleet() { mp stop --yes "$1" >/dev/null 2>"$TMP/stop.err"; }
# launch_running FILE LABEL: launch and wait for running, or end the check with FAIL.
launch_running() {
  launch "$@" || fail "launch refused: $(tail -c 400 <<<"$LAUNCH_ERR")"
  wait_running "$FLEET" && return 0
  if [[ $PHASE == queued ]]; then
    local why; why=$(mp queue 2>/dev/null | jq -r --arg f "$FLEET" '.items[]? | select(.fleet_id == $f) | .reason' | head -c 200)
    stop_fleet "$FLEET"
    skip "the target is busy: the fleet stayed queued (${why:-no reason given}); rerun when the target has room"
  fi
  fail "fleet $FLEET did not reach running (phase $PHASE): $(jq -c '{stop, error}' <<<"$STATUS" 2>/dev/null | head -c 300)"
}
# wait_outbox FLEET JQ-SELECT [TIMEOUT]: wait for an outbox entry matching the jq filter.
wait_outbox() {
  local f=$1 sel=$2 end=$((SECONDS + ${3:-180}))
  while ((SECONDS < end)); do
    mp outbox "$f" >"$TMP/outbox.jsonl" 2>/dev/null
    jq -ec "select($sel)" "$TMP/outbox.jsonl" >/dev/null 2>&1 && return 0
    sleep 4
  done
  return 1
}
# fetch FLEET PATH [VOLUME]: print a file of a writable volume (empty and 1 if absent).
fetch() {
  local args=("$1" "$2" -o - --volume "${3:-shared}")
  mp pull "${args[@]}" 2>/dev/null
}
# wait_file FLEET PATH [TIMEOUT] [VOLUME]: wait until a file exists in a writable volume.
wait_file() {
  local end=$((SECONDS + ${3:-240}))
  while ((SECONDS < end)); do
    fetch "$1" "$2" "${4:-}" >"$TMP/wait_file" && [[ -s $TMP/wait_file ]] && return 0
    sleep 4
  done
  return 1
}

# A model-free agent app: it idles until stopped, so infrastructure checks spend no model calls.
idle_app() {
  cat <<'EOF'
    idle:
      kind: agent
      entry: Main
      code: |
        export function Main() {
          const [count, setCount] = useState(0, "count");
          useEvent("message", () => setCount(count + 1));
          return <box>{count}</box>;
        }
EOF
}

# probe_script NAME: start a guest probe script (body read from stdin) that writes key=value
# lines to /shared/probe/<vm>.txt and then /shared/probe/<vm>.done. The VM id is the
# entry of /fleet/vms.json with this guest's address.
probe_script() {
  {
    cat <<'EOF'
#!/bin/bash
set +e
# Startup units do not read PAM: take the proxy settings agents get from /etc/environment.
[ -r /etc/environment ] && { set -a; . /etc/environment; set +a; }
ip4=$(hostname -I 2>/dev/null | awk '{print $1}')
VM=$(tr '{' '\n' </fleet/vms.json | grep "\"ip\":\"$ip4\"" | sed 's/.*"id":"\([^"]*\)".*/\1/' | head -1)
[ -n "$VM" ] || VM=$(hostname)
BOOT=$(( $(cat /var/tmp/story-boots 2>/dev/null || echo 0) + 1 ))
echo $BOOT >/var/tmp/story-boots; sync
OUT=/shared/probe/$VM.txt
mkdir -p /shared/probe
: >"$OUT.tmp"
say() { printf '%s=%s\n' "$1" "$2" >>"$OUT.tmp"; }
EOF
    cat
    cat <<'EOF'
say boot "$BOOT"
cp "$OUT.tmp" "/shared/probe/$VM.b$BOOT.txt"
mv "$OUT.tmp" "$OUT"
date +%s >"/shared/probe/$VM.b$BOOT.done"
date +%s >/shared/probe/$VM.done
# Keep the startup unit alive while anything the probe started in the background runs.
wait
EOF
  } >"$TMP/$1"
  chmod +x "$TMP/$1"
}
# probe_wait FLEET VM [TIMEOUT] [VOLUME] [BOOT]: wait for a VM's probe (of boot BOOT, counted on the
# VM's own disk) and load it into $TMP/probe-VM.txt.
probe_wait() {
  local s=; [[ -n ${5:-} ]] && s=.b$5
  wait_file "$1" "probe/$2$s.done" "${3:-240}" "${4:-}" || return 1
  fetch "$1" "probe/$2$s.txt" "${4:-}" >"$TMP/probe-$2.txt"
}
# pv VM KEY: a probe value.
pv() { grep -m1 "^$2=" "$TMP/probe-$1.txt" 2>/dev/null | cut -d= -f2-; }

# ---------------------------------------------------------------- cleanup
cleanup() {
  local rc=$?
  if ((!_verdict_printed)); then
    printf 'FAIL: the check ended (exit %s) without a verdict\n' "$rc"
  fi
  local f
  if [[ -s $TMP/fleets ]]; then
    sort -u "$TMP/fleets" >"$TMP/fleets.u"
    while read -r f; do mp stop --yes "$f" >/dev/null 2>&1; done <"$TMP/fleets.u"
    while read -r f; do
      wait_phase "$f" 'stopped|deleted|unknown' 240 >/dev/null 2>&1
      if [[ $STORY_KEEP == 1 ]]; then log "cleanup: kept $f (stopped)"; continue; fi
      if timeout "${STORY_DELETE_WAIT:-30}" "$MP" delete --yes "$f" >/dev/null 2>&1; then
        log "cleanup: deleted $f"
      else
        echo "$f" >>"$STORY_STATE_DIR/pending-deletes"
        log "cleanup: deletion of $f still running; run.sh finishes it"
      fi
    done <"$TMP/fleets.u"
  fi
  while read -r f; do [[ -n $f ]] && mp dataset rm "$f" --yes >/dev/null 2>&1; done <"$TMP/datasets"
  while read -r f; do [[ -n $f ]] && mp model rm "$f" >/dev/null 2>&1; done <"$TMP/models"
  while read -r f; do [[ -n $f ]] && mp secret rm "$f" >/dev/null 2>&1; done <"$TMP/secrets"
  rm -rf "$TMP"
}
trap cleanup EXIT

# ---------------------------------------------------------------- more helpers
# not_implemented DESCRIPTION: a surface the story needs does not exist.
not_implemented() { bad "not implemented: $1"; }
# has_command WORDS...: the CLI has this (sub)command.
has_command() { mp "$@" --help >/dev/null 2>&1; }
# node_root: true when STORY_NODE_SHELL can run commands as root on the node that runs this
# target's fleets (for example "sudo bash -c" on a single machine). Never on the hosted target.
node_root() { [[ -n ${STORY_NODE_SHELL:-} && $STORY_TARGET != hosted ]]; }
on_node() { eval "$STORY_NODE_SHELL \"\$1\""; }
# transcript FLEET AGENT: the agent's transcript tail (JSON or text), via the API.
transcript() { api GET "/fleets/$1/agents/$2/transcript?tail_bytes=65536"; }
# browser_dom URL OUT: load a page in headless Chromium (STORY_BROWSER); sets BROWSER_MS and
# writes the DOM to OUT and the browser console to OUT.console.
browser_dom() {
  [[ -n ${STORY_BROWSER:-} && -x ${STORY_BROWSER:-} ]] || return 2
  local t0=$SECONDS start; start=$(date +%s%N)
  timeout 60 "$STORY_BROWSER" --headless=new --disable-gpu --no-sandbox --enable-logging=stderr --v=0 \
    --virtual-time-budget=10000 --dump-dom "$1" >"$2" 2>"$2.console"
  BROWSER_MS=$((($(date +%s%N) - start) / 1000000))
}
browser_console_errors() { grep -c 'CONSOLE.*\(ERROR\|Uncaught\)\|"severity": "error"' "$1.console" 2>/dev/null || true; }

# run_transcript FLEET AGENT [SOURCE]: the run viewer's transcript of an agent (every model
# call with its prompt messages and reply), from the live run or a saved run number.
run_transcript() { api GET "/fleets/$1/view/${3:-default}/api/map/transcript?agent=$2"; }
# register_run FLEET N NAME: register stop N's saved run as dataset NAME, waiting while the run
# is still being saved to storage.
register_run() {
  local end=$((SECONDS + ${STORY_SAVE_WAIT:-300})) out
  while ((SECONDS < end)); do
    out=$(timeout 900 "$MP" dataset from-fleet "$1" --run "$2" --name "$3" 2>"$TMP/reg.err")
    if jq -e '.digest // .use' <<<"$out" >/dev/null 2>&1; then echo "$3" >>"$TMP/datasets"; return 0; fi
    grep -qi 'no saved run version\|saving\|packing\|still' "$TMP/reg.err" || break
    sleep 15
  done
  REG_ERR=$(tail -c 300 "$TMP/reg.err"); return 1
}
# pull_run FLEET N DIR: fetch stop N's saved run into DIR (through a dataset registration).
pull_run() {
  local name; name=$(fleet_name "run$2-$RANDOM" | cut -c1-60)
  register_run "$1" "$2" "$name" || return 1
  timeout 900 "$MP" dataset pull "$name@latest" "$3" >/dev/null 2>"$TMP/pull.err" || { REG_ERR=$(tail -c 300 "$TMP/pull.err"); return 1; }
}
# wait_saved FLEET [TIMEOUT]: wait until the fleet's newest stop is a saved run source; sets
# SAVED_SOURCE and SAVED_AFTER (seconds waited).
wait_saved() {
  local t0=$SECONDS end=$((SECONDS + ${2:-600}))
  SAVED_SOURCE=
  while ((SECONDS < end)); do
    api GET "/fleets/$1/view" >"$TMP/view.json"
    SAVED_SOURCE=$(jq -r '[.sources[]? | select(.kind == "archive" and .state == "saved") | .source] | last // empty' "$TMP/view.json" 2>/dev/null)
    [[ -n $SAVED_SOURCE ]] && { SAVED_AFTER=$((SECONDS - t0)); return 0; }
    sleep 5
  done
  SAVED_AFTER=$((SECONDS - t0)); return 1
}
