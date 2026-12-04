#!/usr/bin/env bash
# story: US-02 Validate before launching
# scope: open
# timeout: 300
source "$(dirname "$0")/lib.sh"
need_endpoint

max_cpu=$(jq -r '.limits.max_vm_cpu' "$TMP/limits.json")
[[ $max_cpu =~ ^[0-9]+$ ]] || fail "multiplet limits has no limits.max_vm_cpu"
over=$((max_cpu * 2))

# 1. A VM above the CPU limit: the error names the path and both numbers.
cat >"$TMP/over.yaml" <<EOF
apiVersion: fleet/v1
kind: Fleet
metadata: {name: $(fleet_name over)}
spec:
  command: Never launched.
  lifetime: {seconds: 60}
  agents:
    - {name: a, vm: {vcpu: $over, memoryMiB: 1024}}
EOF
out=$(mp validate "$TMP/over.yaml" 2>&1); rc=$?
((rc != 0)) && ok "an invalid file exits non-zero ($rc)" || bad "validate exited 0 for a VM with $over vCPUs"
jq -e '.valid == false' <<<"$out" >/dev/null 2>&1 || grep -q '"valid": false' <<<"$out" \
  && ok "valid: false" || bad "validate did not answer valid: false"
errs=$(grep -o '"errors": *\[[^]]*\]' <<<"$out" | head -1; jq -r '.errors[]?' <<<"$out" 2>/dev/null)
grep -q 'agents\[0\]\.vm\.vcpu\|agents\[0\].vm\|vcpu' <<<"$errs" && ok "the error names the field path" || bad "no field path in errors: ${errs:0:200}"
grep -q "$over" <<<"$errs" && grep -q "$max_cpu" <<<"$errs" && ok "the error gives the failing number and the limit ($over > $max_cpu)" \
  || bad "the error lacks the numbers $over and $max_cpu: ${errs:0:200}"

# 2. An unknown field is refused by name, never dropped.
cat >"$TMP/unknown.yaml" <<EOF
apiVersion: fleet/v1
kind: Fleet
metadata: {name: $(fleet_name unknown)}
spec:
  command: Never launched.
  lifetime: {seconds: 60}
  storyUnknownField: 1
  agents:
    - {name: a, vm: none}
EOF
out=$(mp validate "$TMP/unknown.yaml" 2>&1); rc=$?
((rc != 0)) && grep -q storyUnknownField <<<"$out" && ok "an unknown field is refused by name" || bad "unknown field not refused by name (exit $rc): ${out:0:200}"

# 3. A field the target cannot run is refused by name (published ports beyond the target's limit).
ports=$(jq -r '.limits.max_published_ports // 0' "$TMP/limits.json")
cat >"$TMP/publish.yaml" <<EOF
apiVersion: fleet/v1
kind: Fleet
metadata: {name: $(fleet_name publish)}
spec:
  command: Never launched.
  lifetime: {seconds: 60}
  vms:
    - {name: svc, memoryMiB: 512}
  agents:
    - {name: a, vm: {id: svc}}
  network:
    groups:
      svc:
        publish:
$(for i in $(seq 1 $((ports + 1))); do echo "          - {port: $((8000 + i)), hostIP: 192.0.2.10, hostPort: $((30000 + i))}"; done)
EOF
out=$(mp validate "$TMP/publish.yaml" 2>&1); rc=$?
((rc != 0)) && grep -qi 'publish\|ports' <<<"$out" && ok "more published ports than the target allows ($ports) is refused by name" \
  || bad "publishing $((ports + 1)) ports was not refused by name (exit $rc): ${out:0:200}"

# 4. A valid file validates and reports its plan.
cat >"$TMP/good.yaml" <<EOF
apiVersion: fleet/v1
kind: Fleet
metadata: {name: $(fleet_name good)}
spec:
  command: Never launched.
  lifetime: {seconds: 60}
  apps:
$(idle_app)
  agents:
    - {name: a, count: 2, vm: {memoryMiB: 512}, app: idle}
EOF
out=$(mp validate "$TMP/good.yaml" 2>&1); rc=$?
((rc == 0)) && jq -e '.valid == true and .summary.agents == 2' <<<"$out" >/dev/null 2>&1 \
  && ok "a valid file validates with a summary" || bad "a valid file did not validate (exit $rc): ${out:0:200}"

# 5. Nothing was created.
n=0; for l in over unknown publish good; do n=$((n + $(mp list --name "$(fleet_name $l)" 2>/dev/null | jq ".items | length"))); done
((n == 0)) && ok "no fleet was created (list --name finds none of the validated names)" || bad "validate created $n fleets"

# 6. Limits list limits, standard sizes and nameable models.
jq -e '.limits | length > 0' "$TMP/limits.json" >/dev/null && ok "limits lists limits" || bad "limits has no limits"
jq -e '.models | map(.name) | index("default")' "$TMP/limits.json" >/dev/null && ok "limits names the model 'default'" || bad "limits does not list the 'default' model"
if jq -e '.. | objects | select(has("sizes") or has("standard_sizes"))' "$TMP/limits.json" >/dev/null 2>&1; then
  ok "limits lists standard sizes"
else
  not_implemented "standard sizes in multiplet limits (no sizes field)"
fi

finish
