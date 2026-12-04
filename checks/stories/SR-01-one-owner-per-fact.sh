#!/usr/bin/env bash
# story: SR-01 One owner per fact
# scope: open
# timeout: 5400
source "$(dirname "$0")/lib.sh"
# Run TLA+ configurations with TLC.
# Needs STORY_TLC_JAR (tla2tools.jar) and java.
tla=$REPO_ROOT/spec/tla
if [[ -n ${STORY_TLC_JAR:-} && -r ${STORY_TLC_JAR:-} ]] && command -v java >/dev/null; then
  # Cap each model at 1800 s and leave time for the story to report unfinished checks.
  # Liveness checking needs ample JVM heap (75% of RAM). Within the 90-minute story budget,
  # run smaller configurations first (by spec size, then configuration complexity) so slower
  # models cannot starve smaller ones.
  budget_end=$((SECONDS + 5400 - 300))
  for base in $(for cfg in "$tla"/*.cfg; do
      b=$(basename "$cfg" .cfg); [[ $b == *Bug ]] && continue
      m=${b%%[._]*}; [[ -r $tla/$m.tla ]] && echo "$(wc -c <"$tla/$m.tla") $(tr -cd _ <<<"$b" | wc -c) $b"
    done | sort -n -k1,1 -k2,2 | cut -d' ' -f3); do
    model=${base%%[._]*}
    left=$((budget_end - SECONDS)); ((left > 1800)) && left=1800
    if ((left < 60)); then bad "TLC: $base not checked: the story's 90 minutes ran out"; continue; fi
    if (cd "$tla" && timeout "$left" java -XX:+UseParallelGC -XX:MaxRAMPercentage=75 -cp "$STORY_TLC_JAR" tlc2.TLC -workers auto -config "$base.cfg" "$model.tla" >"$TMP/tlc-$base.log" 2>&1) \
       && grep -q 'No error has been found' "$TMP/tlc-$base.log"; then ok "TLC: $base checks clean"
    elif ! grep -q "Finished in" "$TMP/tlc-$base.log"; then bad "TLC: $base did not finish within ${left}s: $(grep "states left on queue" "$TMP/tlc-$base.log" | tail -1 | cut -c1-120)"
    else bad "TLC: $base does not check clean: $(grep -m1 -i 'error' "$TMP/tlc-$base.log")"; fi
  done
else
  gap "TLC (set STORY_TLC_JAR to tla2tools.jar) to check the models in spec/tla"
fi
gap "matching the transitions recorded in an acceptance run against the models (no transition export exists yet)"
if node_root; then
  gap "dropping every derived cache and index and rebuilding (the derived-state layout is not scripted yet)"
else
  gap "dropping every derived cache and rebuilding needs root on the node (STORY_NODE_SHELL)"
fi
finish
