#!/usr/bin/env bash
# story: US-18 Network policy
# scope: open
# timeout: 2400
source "$(dirname "$0")/lib.sh"
need_endpoint
hdr() { cat <<YAML
apiVersion: fleet/v1
kind: Fleet
metadata: {name: x}
spec:
  command: Wait.
  lifetime: {seconds: 900}
  apps:
$(idle_app)
YAML
}
# --- egress: none, internet, allowlist, bandwidth cap
probe_script egress.sh <<'P'
code() { local r c; r=$(curl -s -o /dev/null -m 20 -w "%{http_code}:%{http_connect}" "$1" 2>/dev/null); c=${r%%:*}; [ "$c" = 000 ] && c=${r##*:}; echo "${c:-000}"; }
say ip "$(hostname -I | awk '{print $1}')"
say example "$(code https://example.com/)"
say iana "$(code https://www.iana.org/)"
t0=$(date +%s%N); bytes=$(curl -s -m 60 -o /dev/null -w '%{size_download}' 'https://speed.cloudflare.com/__down?bytes=6000000' 2>/dev/null || echo 0)
say down_kbps "$(( ${bytes%.*} * 8 * 1000000 / ( $(date +%s%N) - t0 + 1 ) ))"
P
{ hdr; cat <<YAML
  vms:
    - {name: none, memoryMiB: 512, startup: ./egress.sh}
    - {name: inet, memoryMiB: 512, startup: ./egress.sh}
    - {name: allow, memoryMiB: 512, startup: ./egress.sh}
    - {name: slow, memoryMiB: 512, startup: ./egress.sh}
  agents:
    - {name: a, vm: {id: none}, app: idle}
  network:
    default: {egress: none}
    groups:
      inet: {egress: internet}
      allow: {egress: {allow: [example.com]}}
      slow: {egress: internet, bandwidthMbps: {down: 8, up: 4}}
YAML
} >"$TMP/egress.yaml"
v=$(mp validate "$TMP/egress.yaml" 2>&1)
if ! jq -e '.valid' <<<"$v" >/dev/null 2>&1; then
  errs=$(jq -r '.errors[]?' <<<"$v" 2>/dev/null)
  grep -qi 'allow' <<<"$errs" && not_implemented "egress allowlist on this target: $(grep -i allow <<<"$errs" | head -1)"
  grep -qi 'up' <<<"$errs" && not_implemented "bandwidthMbps.up on this target: $(grep -i 'up' <<<"$errs" | head -1)"
  sed -i -e '/allow: {egress: {allow/d' -e 's/, up: 4}/}/' -e '/name: allow,/d' "$TMP/egress.yaml"
fi
if launch "$TMP/egress.yaml" egress && wait_running "$FLEET"; then
  E=$FLEET
  probe_wait "$E" none 300 && { [[ $(pv none example) == 000 ]] && ok "egress none: no internet" || bad "egress none reached example.com ($(pv none example))"; }
  probe_wait "$E" inet 300 && { [[ $(pv inet example) == 200 ]] && ok "egress internet reaches example.com" || bad "egress internet got $(pv inet example)"; }
  if grep -q 'name: allow' "$TMP/egress.yaml"; then
    probe_wait "$E" allow 300 && { [[ $(pv allow example) == 200 && $(pv allow iana) == 403 ]] && ok "allowlist: example.com 200, unlisted host 403" || bad "allowlist: example.com $(pv allow example), iana $(pv allow iana)"; }
  fi
  probe_wait "$E" slow 300 && { k=$(pv slow down_kbps); ((k > 0 && k <= 11000)) && ok "bandwidthMbps.down 8 caps downloads (${k} kbit/s)" || bad "download rate under an 8 Mbit/s cap: ${k} kbit/s"; }
  # The egress log: every connection made above.
  api GET "/fleets/$E/view/live/api/file?path=network/connections.log" >"$TMP/conn"
  if [[ $API_CODE == 200 ]] && grep -q "src=$(pv inet ip) .*dport=443" "$TMP/conn"; then ok "the egress connection log records the test's connections"
  else bad "the egress connection log is not readable through the fleet's run view (HTTP $API_CODE: $(head -c 120 "$TMP/conn"))"; fi
  stop_fleet "$E"
else
  bad "egress fleet did not run: $(tail -c 200 <<<"$LAUNCH_ERR")"
fi

# --- peers and expose inside one fleet, and isolation between fleets
probe_script server.sh <<'P'
nohup node -e "require('http').createServer((q, s) => s.end('ok')).listen(8080)" >/dev/null 2>&1 &
say ip "$(hostname -I | awk '{print $1}')"
P
probe_script peers.sh <<'P'
sleep 10
for t in server other; do
  ip=$(tr '{' '\n' </fleet/vms.json | grep "\"id\":\"$t\"" | sed 's/.*"ip":"\([^"]*\)".*/\1/')
  say "to_$t" "$(curl -s -o /dev/null -m 5 -w '%{http_code}' http://$ip:8080/ 2>/dev/null | head -c 3)"
done
P
{ hdr; cat <<YAML
  vms:
    - {name: server, memoryMiB: 512, startup: ./server.sh}
    - {name: other, memoryMiB: 512, startup: ./server.sh}
    - {name: client, memoryMiB: 512, startup: ./peers.sh}
  agents:
    - {name: a, vm: {id: client}, app: idle}
  network:
    default: {peers: none}
    groups:
      server: {expose: [{port: 8080, to: [client]}]}
YAML
} >"$TMP/peers.yaml"
# A plain fleet with a server, for the cross-fleet test when per-group policy is refused.
{ hdr; cat <<YAML
  vms:
    - {name: server, memoryMiB: 512, startup: ./server.sh}
  agents:
    - {name: a, vm: {id: server}, app: idle}
YAML
} >"$TMP/plain.yaml"
v=$(mp validate "$TMP/peers.yaml" 2>&1)
if jq -e '.valid' <<<"$v" >/dev/null 2>&1; then
  launch "$TMP/peers.yaml" peers && wait_running "$FLEET" || fail "peers fleet did not run: $(tail -c 200 <<<"$LAUNCH_ERR")"
  P=$FLEET
  probe_wait "$P" client 300 && { [[ $(pv client to_server) == 200 && $(pv client to_other) == 000 ]] && ok "peers none plus expose: the client reaches only the exposed port" || bad "client to server $(pv client to_server), to other $(pv client to_other)"; }
else
  not_implemented "per-group peers and expose on this target: $(jq -r '.errors[0]? // empty' <<<"$v" 2>/dev/null)"
  launch "$TMP/plain.yaml" plain && wait_running "$FLEET" || fail "server fleet did not run"
  P=$FLEET
fi
probe_wait "$P" server 300 || fail "server probe did not run"
sip=$(pv server ip)
probe_script cross.sh <<P2
sleep 5
say cross "\$(curl -s -o /dev/null -m 5 -w '%{http_code}' http://$sip:8080/ 2>/dev/null | head -c 3)"
P2
{ hdr; cat <<YAML
  vms:
    - {name: outsider, memoryMiB: 512, startup: ./cross.sh}
  agents:
    - {name: a, vm: {id: outsider}, app: idle}
YAML
} >"$TMP/cross.yaml"
if launch "$TMP/cross.yaml" cross && wait_running "$FLEET" && probe_wait "$FLEET" outsider 300; then
  [[ $(pv outsider cross) == 000 ]] && ok "a second fleet cannot reach the first fleet's VM ($sip)" || bad "a second fleet reached the first fleet's server at $sip (HTTP $(pv outsider cross))"
else
  bad "the cross-fleet probe did not run"
fi

# --- publish
ports=$(jq -r '.limits.max_published_ports // 0' "$TMP/limits.json")
if ((ports == 0)); then not_implemented "publish: this target allows 0 published ports (limits.max_published_ports)"
else gap "publish needs one of the node's publish addresses (STORY_PUBLISH_IP) to test"; fi
finish
