#!/usr/bin/env bash
# story: US-20 Model endpoints: one data model
# scope: open
# timeout: 1800
source "$(dirname "$0")/lib.sh"
need_endpoint
canary="mpkey$(head -c 10 /dev/urandom | od -An -tx1 | tr -d ' \n')"
c1=${canary:0:8}; c2=${canary:8}
sec=$(fleet_name key | cut -c1-60); mod=$(fleet_name ep | cut -c1-60)

# secret set | list | rm, model set | list | rm
printf '%s' "$canary" | mp secret set "$sec" >/dev/null 2>"$TMP/e" && { echo "$sec" >>"$TMP/secrets"; ok "secret set"; } || bad "secret set failed: $(head -c 160 "$TMP/e")"
l=$(mp secret list 2>&1)
grep -q "$sec" <<<"$l" && ok "secret list names it" || bad "secret list does not name it"
grep -q -- "$canary" <<<"$l" && bad "secret list shows the value" || ok "secret list never shows the value"
mp model set "$mod" --url https://example.com/v1 --model story-dead --key "$sec" --context 32768 >"$TMP/ms" 2>&1 && { echo "$mod" >>"$TMP/models"; ok "model set"; } || bad "model set failed: $(head -c 160 "$TMP/ms")"
l=$(mp model list 2>&1)
grep -q "$mod" <<<"$l" && ok "model list names it" || bad "model list does not name it"
grep -q -- "$canary" <<<"$l$(cat "$TMP/ms")" && bad "model set/list shows the key" || ok "model set/list never shows the key"
mp model set --help | grep -qiE 'chat.?format|template' && ok "an endpoint takes a chat format" || not_implemented "a chat format (template) on a model endpoint (multiplet model set has --tokenizer but no chat format)"
jq -e '.models[] | select(.name == "default")' "$TMP/limits.json" >/dev/null && ok "'default' is the operator-provided endpoint" || bad "no 'default' model"
mp limits | jq -e --arg m "$mod" '.models[] | select(.name == $m)' >/dev/null && ok "a new endpoint is nameable at once (no restart)" || bad "the new endpoint is not in limits"

# The hybrid example: a named model and an inline endpoint with a secret key in one fleet.
sed -e "s|url: https://models.example.com/v1|url: https://example.com/v1|" -e "s|secret: planner-key|secret: $sec|" -e 's/seconds: 1200/seconds: 300/' \
  "$REPO_ROOT/node/examples/hybrid.yaml" >"$TMP/hybrid.yaml"
v=$(mp validate "$TMP/hybrid.yaml" 2>&1)
jq -e '.valid' <<<"$v" >/dev/null 2>&1 && ok "node/examples/hybrid.yaml validates (named and inline models mixed)" \
  || not_implemented "mixing models in one fleet on this target (hybrid.yaml): $(jq -r '.errors[0]? // empty' <<<"$v" 2>/dev/null | head -c 160)"

# A canary key on an endpoint that fails: the key appears nowhere afterwards.
probe_script probe.sh <<EOF2
C="$c1"; C="\${C}$c2"
say files "\$(sudo grep -rIl --exclude-dir=proc --exclude-dir=sys --exclude-dir=dev -- "\$C" / 2>/dev/null | head -5 | tr '\n' ' ')"
say env "\$(sudo sh -c 'cat /proc/[0-9]*/environ 2>/dev/null' | tr '\0' '\n' | grep -c -- "\$C")"
EOF2
cat >"$TMP/f.yaml" <<YAML
apiVersion: fleet/v1
kind: Fleet
metadata: {name: $(fleet_name leak)}
spec:
  command: Say hello.
  model: $mod
  lifetime: {seconds: 600}
  vms:
    - {name: box, memoryMiB: 512, startup: ./probe.sh}
  agents:
    - {name: a, vm: {id: box}}
YAML
launch_running "$TMP/f.yaml" leak
F=$FLEET
probe_wait "$F" box 300 || fail "probe did not run"
[[ -z $(pv box files) ]] && ok "the key is in no VM file" || bad "the key is in VM files: $(pv box files)"
[[ $(pv box env) == 0 ]] && ok "the key is in no VM environment" || bad "the key is in a VM process environment"
sleep 30
ev=$(mp logs "$F" 2>/dev/null)
grep -qiE 'model|provider|endpoint|backoff|backing' <<<"$(jq -r 'select(.kind | test("model|agent|incident")) | tostring' <<<"$ev" 2>/dev/null)" \
  && ok "the endpoint failure is visible in the fleet's events" || bad "no visible sign of the failing endpoint in the events"
stop_fleet "$F"; wait_stopped "$F" || bad "stop did not finish"
{ cat "$TMP/f.yaml"; status_json "$F"; mp logs "$F"; mp outbox "$F"; run_transcript "$F" a; } >"$TMP/views" 2>&1
grep -q -- "$canary" "$TMP/views" && bad "the key appears in the fleet file, status, events, outbox or transcript" || ok "the key is in no fleet file, status, event, outbox entry or transcript"
if pull_run "$F" 1 "$TMP/run"; then
  grep -rIl -- "$canary" "$TMP/run" >/dev/null 2>&1 && bad "the key is in the saved run" || ok "the key is in no file of the saved run"
else
  bad "could not fetch the saved run to search it"
fi
finish
