#!/usr/bin/env bash
# story: US-19 Opt-in HTTPS interception
# scope: open
# timeout: 1500
source "$(dirname "$0")/lib.sh"
need_endpoint
probe_script probe.sh <<'P'
[ -s /fleet/egress-ca.pem ] && say ca yes || say ca no
say code "$(curl -s -o /dev/null -m 20 -w '%{http_code}' https://example.com/story-capture-check 2>/dev/null | head -c 3)"
say issuer "$(echo | timeout 20 openssl s_client -connect example.com:443 -servername example.com -proxy "${https_proxy#http://}" 2>/dev/null | openssl x509 -noout -issuer 2>/dev/null || echo | timeout 20 openssl s_client -connect example.com:443 -servername example.com 2>/dev/null | openssl x509 -noout -issuer 2>/dev/null)"
say curl_issuer "$(curl -sv -o /dev/null -m 20 https://example.com/ 2>&1 | grep -m1 'issuer:' | sed 's/.*issuer: //')"
P
mk() { cat <<YAML
apiVersion: fleet/v1
kind: Fleet
metadata: {name: x}
spec:
  command: Wait.
  lifetime: {seconds: 600}
  apps:
$(idle_app)
  vms:
    - {name: box, memoryMiB: 512, startup: ./probe.sh}
  agents:
    - {name: a, vm: {id: box}, app: idle}
  network:
    default: {egress: internet$1}
YAML
}
mk ", capture: requests" >"$TMP/req.yaml"; mk ", capture: content" >"$TMP/con.yaml"; mk "" >"$TMP/def.yaml"
declare -A F
for k in req con def; do launch "$TMP/$k.yaml" $k && F[$k]=$FLEET || bad "$k fleet refused: $(tail -c 200 <<<"$LAUNCH_ERR")"; done
for k in req con def; do
  [[ -n ${F[$k]:-} ]] || continue
  wait_running "${F[$k]}" && probe_wait "${F[$k]}" box 300 || { bad "$k probe did not run"; continue; }
  cp "$TMP/probe-box.txt" "$TMP/p-$k"
  api GET "/fleets/${F[$k]}/view/live/api/file?path=network/egress/requests.jsonl" >"$TMP/r-$k"; echo "$API_CODE" >"$TMP/code-$k"
done
g() { grep -m1 "^$2=" "$TMP/p-$1" 2>/dev/null | cut -d= -f2-; }
for k in req con; do
  [[ -s $TMP/p-$k ]] || continue
  [[ $(g $k ca) == yes ]] && ok "capture $k: /fleet/egress-ca.pem exists" || bad "capture $k: no /fleet/egress-ca.pem"
  [[ $(g $k code) == 404 || $(g $k code) == 200 ]] && ok "capture $k: HTTPS through the proxy is trusted in the VM" || bad "capture $k: curl https got $(g $k code)"
  if [[ $(cat "$TMP/code-$k") == 200 ]] && grep -q 'story-capture-check' "$TMP/r-$k"; then ok "capture $k: the request is in the egress request log"
  else bad "capture $k: the request is not in a readable egress request log (HTTP $(cat "$TMP/code-$k"))"; fi
done
if [[ -s $TMP/r-con ]]; then
  grep -q '"content"' "$TMP/r-con" && ok "capture content: the request record has a body" || bad "capture content: no body recorded"
fi
if [[ -s $TMP/p-def ]]; then
  [[ $(g def ca) == no ]] && ok "default: no proxy CA in the VM" || bad "default capture has a proxy CA"
  iss=$(g def curl_issuer)
  [[ -n $iss ]] && ! grep -qi 'multiplet\|mitm' <<<"$iss" && ok "default: curl sees the site's real certificate ($iss)" || bad "default: certificate issuer '$iss'"
  grep -q 'story-capture-check' "$TMP/r-def" && bad "default: the request was logged" || ok "default: no request logged"
fi
finish
