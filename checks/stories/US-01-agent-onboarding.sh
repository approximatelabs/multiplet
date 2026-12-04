#!/usr/bin/env bash
# story: US-01 Agent-driven onboarding
# scope: open
# timeout: 1200
source "$(dirname "$0")/lib.sh"
need_endpoint
# The scripted client learns the commands from `multiplet --help` alone, then drives a fleet.
help=$(mp --help 2>&1)
for c in validate run watch message download; do grep -qE "^ +$c " <<<"$help" && ok "--help documents '$c'" || bad "--help does not document '$c'"; done
[[ -d $REPO_ROOT/docs ]] && ls "$REPO_ROOT/docs"/*.md >/dev/null 2>&1 && ok "docs/ is present" || bad "no docs/"
probe_script probe.sh <<'P'
mkdir -p /shared/results; head -c 50000 /dev/urandom >/shared/results/data.bin; echo "made by the fleet" >/shared/results/note.txt
( cd /shared && sha256sum results/data.bin results/note.txt ) >/shared/SHA256SUMS
P
cat >"$TMP/f.yaml" <<YAML
apiVersion: fleet/v1
kind: Fleet
metadata: {name: $(fleet_name onboard)}
spec:
  command: Wait.
  lifetime: {seconds: 600}
  apps:
$(idle_app)
  vms:
    - {name: box, memoryMiB: 512, startup: ./probe.sh}
  agents:
    - {name: a, vm: {id: box}, app: idle}
YAML
mp validate "$TMP/f.yaml" >/dev/null 2>&1 && ok "validate" || bad "validate failed"
launch_running "$TMP/f.yaml" onboard
F=$FLEET; ok "run"
timeout 20 "$MP" watch "$F" --interval 2 >"$TMP/w" 2>&1; grep -q running "$TMP/w" && ok "watch follows it" || bad "watch printed no running phase"
mp message --yes "$F" "hello from the onboarding script" | jq -e .request_id >/dev/null && ok "message" || bad "message failed"
probe_wait "$F" box 300 || fail "the fleet's files did not appear"
mp download "$F" -o "$TMP/dl" >/dev/null 2>&1
(cd "$TMP/dl" 2>/dev/null && sha256sum -c SHA256SUMS >/dev/null 2>&1) && ok "download: every file matches its checksum" || bad "downloaded files do not match SHA256SUMS"
# Optional MCP check when STORY_MCP_URL is configured.
if [[ -n ${STORY_MCP_URL:-} ]]; then
  mcp=$STORY_MCP_URL
  rpc() { curl -s -m 30 -X POST "$mcp" -H "Authorization: Bearer $(_token)" -H 'Content-Type: application/json' -H 'Accept: application/json, text/event-stream' -d "$1" | sed -n 's/^data: //p;/^{/p' | head -1; }
  rpc '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"story-check","version":"1"}}}' | jq -e .result.serverInfo >/dev/null && ok "MCP initialize" || bad "MCP initialize failed at $mcp"
  n=$(rpc '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' | jq '.result.tools | length' 2>/dev/null)
  ((n > 0)) && ok "MCP lists $n tools" || bad "MCP lists no tools"
  rpc "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{\"name\":\"get_fleet\",\"arguments\":{\"fleet_id\":\"$F\"}}}" | grep -q "$F" && ok "an MCP tool reads the fleet" || bad "MCP get_fleet did not return the fleet"
else
  ok "single-machine node has no built-in MCP server (skipped; set STORY_MCP_URL to test one)"
fi
finish
