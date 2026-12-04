#!/usr/bin/env bash
# story: US-09 Prepared images
# scope: open
# timeout: 2400
source "$(dirname "$0")/lib.sh"
need_endpoint
marker="story-$STORY_RUN-$RANDOM$RANDOM"
printf '#!/bin/sh\nset -e\necho "%s" >/opt/story-marker\necho "story setup ran for %s"\n' "$marker" "$marker" >"$TMP/setup.sh"

# 1. multiplet build prebuilds; multiplet image shows it.
out=$(mp build --yes --setup "$TMP/setup.sh" 2>&1); tag=$(jq -r '.tag // empty' <<<"$out" 2>/dev/null)
[[ $tag == img-* ]] || fail "multiplet build returned no tag: ${out:0:300}"
ok "multiplet build returned $tag"
end=$((SECONDS + 1200)); st=
while ((SECONDS < end)); do st=$(mp image "$tag" 2>/dev/null | jq -r '.status // empty'); [[ $st == built || $st == failed ]] && break; sleep 10; done
[[ $st == built ]] && ok "multiplet image shows it built" || fail "the build ended '$st': $(mp image "$tag" 2>&1 | jq -r '.error // empty' | head -c 200)"
again=$(mp build --yes --setup "$TMP/setup.sh" 2>&1)
jq -e --arg t "$tag" '.tag == $t and (.already_built == true or .enqueued == false)' <<<"$again" >/dev/null && ok "identical setup bytes reuse the tag" || bad "a second build did not reuse $tag: ${again:0:200}"

# 2. A fleet with the same images.NAME.setup uses the built image; a golden VM lacks the marker.
probe_script probe.sh <<'P'
say marker "$(cat /opt/story-marker 2>/dev/null || echo none)"
P
cat >"$TMP/f.yaml" <<YAML
apiVersion: fleet/v1
kind: Fleet
metadata: {name: $(fleet_name img)}
spec:
  command: Wait.
  lifetime: {seconds: 600}
  apps:
$(idle_app)
  images:
    prepared: {setup: ./setup.sh}
  vms:
    - {name: built, image: prepared, memoryMiB: 512, startup: ./probe.sh}
    - {name: plain, memoryMiB: 512, startup: ./probe.sh}
  agents:
    - {name: a, vm: {id: built}, app: idle}
YAML
launch_running "$TMP/f.yaml" img
F=$FLEET
img=$(fetch "$F" probe/built.txt >/dev/null; probe_wait "$F" built 300 && pv built marker)
[[ $img == "$marker" ]] && ok "a VM of the prepared image sees the setup's result" || bad "the prepared VM's marker is '$img'"
probe_wait "$F" plain 300; [[ $(pv plain marker) == none ]] && ok "a golden VM does not (the golden image is unchanged)" || bad "a golden VM has the setup's marker: $(pv plain marker)"
phases=$(status_json "$F" | jq -c '[.timings.last_build.phases[]?.name]')
[[ $phases == *reuse* ]] && ok "the fleet reused the prebuilt image (build phases $phases)" || bad "the fleet did not report reusing the image: $phases"
api GET "/fleets/$F/build-log" >"$TMP/bl.json"
grep -q "story setup ran for $marker" "$TMP/bl.json" && ok "the build log is readable and holds the setup's output" || bad "no readable build log: GET /fleets/ID/build-log answered HTTP $API_CODE and the CLI has no build-log command"

# 3. A build over its disk bound fails with that reason (writes about 50 GiB: heavy).
if [[ $STORY_HEAVY == 1 ]]; then
  printf '#!/bin/sh\n# %s\ndd if=/dev/zero of=/shared/fill bs=1M count=80000\n' "$marker" >"$TMP/big.sh"
  out=$(mp build --yes --setup "$TMP/big.sh" 2>&1); t2=$(jq -r '.tag // empty' <<<"$out")
  end=$((SECONDS + 1800)); while ((SECONDS < end)); do s=$(mp image "$t2" 2>/dev/null); [[ $(jq -r .status <<<"$s") == failed || $(jq -r .status <<<"$s") == built ]] && break; sleep 15; done
  jq -e '.status == "failed" and (.error | test("disk bound"))' <<<"$s" >/dev/null && ok "a build over its disk bound fails with that reason" || bad "the oversized build ended: $(jq -c '{status, error}' <<<"$s")"
else
  gap "a build over its disk bound (writes about 50 GiB; run with --heavy)"
fi
if node_root; then gap "golden image SHA-256 before and after (the golden image path is not scripted yet)"
else gap "the golden image's SHA-256 before and after needs root on the node (STORY_NODE_SHELL)"; fi
has_command config set && gap "image reclamation with a short policy is not scripted yet" || not_implemented "multiplet config set (a configured image reclamation policy)"
finish
