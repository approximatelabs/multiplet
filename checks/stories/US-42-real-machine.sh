#!/usr/bin/env bash
# story: US-42 A real machine
# scope: open
# timeout: 900
source "$(dirname "$0")/lib.sh"
need_endpoint

# A canary endpoint key, kept as a secret: it must never reach the VM or the agent's views.
canary="mpcanary$(head -c 12 /dev/urandom | od -An -tx1 | tr -d ' \n')"
c1=${canary:0:14}; c2=${canary:14}
secret=$(fleet_name key | tr -c 'a-z0-9\n-' '-' | cut -c1-60)
if printf '%s' "$canary" | mp secret set "$secret" >/dev/null 2>"$TMP/secret.err"; then
  echo "$secret" >>"$TMP/secrets"; have_secret=1
else
  have_secret=0; bad "multiplet secret set failed: $(head -c 200 "$TMP/secret.err")"
fi

probe_script probe.sh <<EOF
say nproc "\$(nproc)"
say memtotal_kib "\$(awk '/MemTotal/ {print \$2}' /proc/meminfo)"
sudo -n true && say sudo yes || say sudo no
for t in uv node python3 cargo rustc; do
  p=\$(command -v \$t || ls /usr/local/bin/\$t /usr/local/cargo/bin/\$t /home/agent/.cargo/bin/\$t /root/.cargo/bin/\$t /opt/*/bin/\$t 2>/dev/null | head -1)
  if [ -z "\$p" ]; then say "tool_\$t" missing
  elif v=\$("\$p" --version 2>&1); then say "tool_\$t" "ok \$(echo "\$v" | head -1)"
  else say "tool_\$t" "fails: \$(echo "\$v" | head -1)"; fi
done
keys=\$(sudo find /root /home /etc /var /tmp /run /opt -xdev -type f \\( -name id_rsa -o -name id_ed25519 -o -name id_ecdsa -o -name id_dsa \\) 2>/dev/null | tr "\\n" " ")
say private_key_files "\${keys:-none}"
pk=\$(sudo grep -rIlE -- "^-----BEGIN ([A-Z]+ )?PRIVATE KEY-----\$" /root /home /etc /var /tmp /run /fleet /shared 2>/dev/null | grep -v "^/etc/ssh/ssh_host_\\|^/var/lib/multiplet/startup/" | tr "\\n" " ")
say private_key_text "\${pk:-none}"
C="$c1"; C="\${C}$c2"
hit=\$(sudo grep -rIl --exclude-dir=proc --exclude-dir=sys --exclude-dir=dev -- "\$C" / 2>/dev/null | head -5 | tr '\n' ' ')
say canary_files "\${hit:-none}"
envhit=\$(sudo sh -c 'cat /proc/[0-9]*/environ 2>/dev/null' | tr '\0' '\n' | grep -c -- "\$C")
say canary_env "\$envhit"
EOF

cat >"$TMP/fleet.yaml" <<EOF
apiVersion: fleet/v1
kind: Fleet
metadata: {name: $(fleet_name vm)}
spec:
  command: Wait.
  lifetime: {seconds: 600}
  model: {url: https://example.com/v1, model: story-canary-model, context: 32768, key: {secret: $secret}}
  apps:
$(idle_app)
  vms:
    - {name: box, vcpu: 2, memoryMiB: 1024, startup: ./probe.sh}
  agents:
    - {name: a, vm: {id: box}, app: idle}
EOF
((have_secret)) || sed -i '/^  model: {url/d' "$TMP/fleet.yaml"
if ! launch "$TMP/fleet.yaml" vm; then
  if grep -qi 'not supported\|unsupported' <<<"$LAUNCH_ERR"; then
    not_implemented "a fleet whose model endpoint key is a secret: $(tail -c 200 <<<"$LAUNCH_ERR")"
    sed -i '/^  model: {url/d' "$TMP/fleet.yaml"; have_secret=0
    launch "$TMP/fleet.yaml" vm2 || fail "launch refused: $LAUNCH_ERR"
  else
    fail "launch refused: $(tail -c 300 <<<"$LAUNCH_ERR")"
  fi
fi
wait_running "$FLEET" || fail "fleet did not reach running (phase $PHASE)"
probe_wait "$FLEET" box 300 || fail "the guest probe did not finish"

[[ $(pv box nproc) == 2 ]] && ok "the guest sees 2 vCPUs" || bad "the guest sees $(pv box nproc) vCPUs, declared 2"
mem=$(pv box memtotal_kib); mem=$((${mem:-0} / 1024))
((mem >= 900 && mem <= 1024)) && ok "the guest sees ${mem} MiB of 1024" || bad "the guest sees ${mem} MiB, declared 1024"
[[ $(pv box sudo) == yes ]] && ok "sudo works" || bad "sudo does not work"
for t in uv node python3 cargo rustc; do
  v=$(pv box "tool_$t")
  [[ $v == ok* ]] && ok "$t runs (${v#ok })" || bad "$t does not run as the agent user: ${v:-no answer}"
done
[[ $(pv box private_key_files) == none && $(pv box private_key_text) == none ]] && ok "no private key files in the guest" \
  || bad "private keys found in the guest: $(pv box private_key_files) $(pv box private_key_text)"
if ((have_secret)); then
  [[ $(pv box canary_files) == none ]] && ok "the endpoint key canary is in no guest file" || bad "the endpoint key canary is in guest files: $(pv box canary_files)"
  [[ $(pv box canary_env) == 0 ]] && ok "the endpoint key canary is in no guest environment" || bad "the endpoint key canary is in a guest process environment"
  { status_json "$FLEET"; mp logs "$FLEET"; mp outbox "$FLEET"; transcript "$FLEET" a; } >"$TMP/views" 2>&1
  grep -q -- "$canary" "$TMP/views" && bad "the endpoint key canary appears in the fleet's status, events, outbox or transcript" \
    || ok "the endpoint key canary is in no fleet view (status, events, outbox, transcript)"
fi
gap "management SSH key and host secret canaries need root on the node (STORY_NODE_SHELL)"
finish
