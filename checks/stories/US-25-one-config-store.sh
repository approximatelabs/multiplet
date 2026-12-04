#!/usr/bin/env bash
# story: US-25 One place for every setting
# scope: open
# timeout: 300
source "$(dirname "$0")/lib.sh"
need_cli
if has_command config list; then
  out=$(mp config list 2>&1) || bad "multiplet config list failed: ${out:0:200}"
  for k in hot retention image; do
    grep -qi "$k" <<<"$out" && ok "config list has a $k key" || bad "config list has no $k key"
  done
  jq -e '[.. | objects | select(has("value") and has("default"))] | length > 0' <<<"$out" >/dev/null 2>&1 \
    && ok "config list gives value and default" || bad "config list lacks value/default columns"
else
  not_implemented "multiplet config list"
fi
if has_command config set; then
  mp config set --help 2>&1 | grep -q -- --dry-run && ok "config set has --dry-run" || bad "config set has no --dry-run"
  # A harmless live key: how often agents' last prompts are re-read for the cache estimate.
  k=admission.cache_observe_s
  was=$(mp config get "$k" 2>/dev/null | jq -c .value); v0=$(mp config list 2>/dev/null | jq .version)
  if [[ -z $was || -z $v0 ]]; then
    bad "config get $k / config list gave no JSON value and version"
  else
    new=$(jq -n "$was + 7")
    dry=$(mp config set "$k" "$new" --dry-run 2>&1)
    if grep -q 'nothing changed' <<<"$dry" && grep -qE "^$k: .* -> " <<<"$dry" && grep -qE 'no fleet would|^fleet ' <<<"$dry" \
       && [[ $(mp config list | jq .version) == "$v0" ]]; then
      ok "config set --dry-run gives the delta and the fleets it would affect, and changes nothing"
    else
      bad "config set --dry-run: ${dry:0:200}"
    fi
    out=$(mp config set "$k" "$new" --reason "story US-25" 2>&1)
    if mp config get "$k" | jq -e --argjson n "$new" '.value == $n' >/dev/null && [[ $(mp config list | jq .version) == "$((v0 + 1))" ]]; then
      ok "config set changes the key as a new version"
    else
      bad "config set did not change $k: ${out:0:200}"
    fi
    mp config get "$k" | jq -e --argjson w "$was" '.default == $w' >/dev/null && back=default || back=$was
    mp config set "$k" "$back" --reason "story US-25: restored" >/dev/null 2>&1 || bad "could not restore $k to $was"
  fi
else
  not_implemented "multiplet config set KEY VALUE [--dry-run]"
fi
finish
