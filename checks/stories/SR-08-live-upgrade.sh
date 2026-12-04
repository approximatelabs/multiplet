#!/usr/bin/env bash
# story: SR-08 Live upgrade
# scope: open
# timeout: 3600
source "$(dirname "$0")/lib.sh"
# The US-26 check and the harness runtime pin.
if [[ -n ${STORY_UPGRADE_CMD:-} ]]; then
  bash "$STORIES_DIR/US-26-upgrade-with-fleets-running.sh" >"$TMP/us26.log" 2>&1
  v=$(grep -E '^(PASS|FAIL|SKIP)' "$TMP/us26.log" | tail -1)
  case $v in PASS*) ok "US-26: ${v#PASS: }" ;; FAIL*) bad "US-26: ${v#FAIL: }" ;; *) gap "US-26: ${v#SKIP: }" ;; esac
else
  gap "US-26 needs STORY_UPGRADE_CMD"
fi
lock=$REPO_ROOT/node/runtime/affordance.lock.json
[[ -r $lock ]] && jq -e '.upstream_commit // .commit' "$lock" >/dev/null 2>&1 && ok "the harness runtime pin exists" || bad "no readable harness runtime pin"
gap "the pin following upstream main needs network access to the upstream repository"
finish
