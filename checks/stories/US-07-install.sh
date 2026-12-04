#!/usr/bin/env bash
# story: US-07 One-command install, bring your own model
# scope: open
# timeout: 3600
source "$(dirname "$0")/lib.sh"
# The full check installs on a fresh Ubuntu VM reachable as STORY_INSTALL_HOST (ssh), then runs
# the first-fleet example against STORY_INSTALL_MODEL_URL / STORY_INSTALL_MODEL (and an optional
# key in STORY_INSTALL_MODEL_KEY_FILE).

[[ -x $REPO_ROOT/install.sh ]] && ok "install.sh is present and executable" || bad "install.sh is missing"
bash -n "$REPO_ROOT/install.sh" && ok "install.sh parses" || bad "install.sh has a syntax error"
"$REPO_ROOT/install.sh" --help >/dev/null 2>&1 && ok "install.sh --help" || bad "install.sh --help fails"
grep -Eq 'sglang|vllm|ollama' <(grep -v '^ *#' "$REPO_ROOT/install.sh" | grep -Ei 'apt-get|pip|install ') \
  && bad "install.sh installs a model server" || ok "install.sh installs no model server"

# Every configuration key is explained in the docs.
if [[ -n $MP ]] && has_command config list; then
  keys=$(mp config list 2>/dev/null | jq -r '.. | objects | .key? // .name? // empty' 2>/dev/null | sort -u)
  missing=$(for k in $keys; do grep -rq -- "$k" "$REPO_ROOT/docs" || echo "$k"; done | head -5 | tr '\n' ' ')
  [[ -n $keys && -z $missing ]] && ok "every key of multiplet config list is documented in docs/" || bad "config keys without docs: ${missing:-no keys listed}"
else
  not_implemented "multiplet config list (the docs cannot be checked against it)"
fi

if [[ -n ${STORY_INSTALL_HOST:-} ]]; then
  h=$STORY_INSTALL_HOST
  repo_url=${STORY_INSTALL_REPO:-https://github.com/approximatelabs/multiplet.git}
  ssh "$h" "rm -rf multiplet && git clone --depth 1 '$repo_url' multiplet" || fail "could not clone $repo_url on $h"
  t0=$SECONDS
  ssh "$h" 'cd multiplet && ./install.sh --yes' >"$TMP/install.log" 2>&1 && ok "install.sh finished in $((SECONDS - t0)) s" || bad "install.sh failed: $(tail -c 300 "$TMP/install.log")"
  ssh "$h" 'bash -lc "command -v multiplet"' >/dev/null && ok "multiplet is on PATH" || bad "multiplet is not on PATH after install"
  ssh "$h" 'pgrep -a -f "sglang|vllm|ollama"' >/dev/null && bad "a model server is running after install" || ok "no model server installed"
  if [[ -n ${STORY_INSTALL_MODEL_URL:-} ]]; then
    k=; if [[ -n ${STORY_INSTALL_MODEL_KEY_FILE:-} ]]; then ssh "$h" 'bash -lc "multiplet secret set story-key"' <"$STORY_INSTALL_MODEL_KEY_FILE" >/dev/null; k="--key story-key"; fi
    ssh "$h" "bash -lc 'multiplet model set my-model --url $STORY_INSTALL_MODEL_URL --model ${STORY_INSTALL_MODEL:-model} $k'" >/dev/null && ok "multiplet model set" || bad "multiplet model set failed"
    ssh "$h" 'bash -lc "cd multiplet && timeout 1500 multiplet run examples/first-fleet.yaml --yes --watch"' >"$TMP/first.log" 2>&1 \
      && ok "examples/first-fleet.yaml ran and stopped cleanly" || bad "first fleet did not finish cleanly: $(tail -c 300 "$TMP/first.log")"
  else
    gap "first fleet on the fresh install needs STORY_INSTALL_MODEL_URL"
  fi
  gap "a step made to fail (no fault-injection switch in install.sh yet)"
else
  gap "a fresh Ubuntu VM with KVM (STORY_INSTALL_HOST) for the install, the first fleet and a failing step"
fi
finish
