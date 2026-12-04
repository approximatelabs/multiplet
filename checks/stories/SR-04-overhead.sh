#!/usr/bin/env bash
# story: SR-04 Overhead under 1%
# scope: open
# heavy: yes
# timeout: 3600
source "$(dirname "$0")/lib.sh"
need_model
# The reference fleet: the first-fleet example for 20 minutes.
sed -e "s/model: my-model/model: $STORY_MODEL/" -e 's/seconds: 900/seconds: 1200/' "$REPO_ROOT/examples/first-fleet.yaml" >"$TMP/ref.yaml"
launch_running "$TMP/ref.yaml" ref
F=$FLEET
wait_stopped "$F" 1800 || { stop_fleet "$F"; wait_stopped "$F"; }
sleep 30
s=$(status_json "$F")
m=$(jq -r '.multiplet_seconds' <<<"$s"); a=$(jq -r '.active_seconds' <<<"$s"); n=$(jq -r '.agents' <<<"$s")
pct=$(jq -n --argjson m "$m" --argjson a "$a" --argjson n "$n" '($m / ($a * $n)) * 100')
jq -n --argjson p "$pct" '$p < 1' | grep -q true && ok "Multiplet overhead is ${pct}% of agent time" || bad "Multiplet overhead is ${pct}% of agent time (multiplet_seconds $m over $n agents x $a s)"
api GET "/usage?fleet_id=$F" >"$TMP/u"
grep -q 'untraced' "$TMP/u" && ok "untraced time is reported" || bad "the usage API does not report untraced time"
finish
