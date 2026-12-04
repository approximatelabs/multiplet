#!/usr/bin/env bash
# Run the user-story acceptance suite.
#
#   checks/stories/run.sh [--heavy] [--jobs N] [--out DIR] [--list] [--allow-busy] [STORY...]
#
# STORY filters by id or file-name prefix (US-03, US-0, SR-, launch). With no filter every
# story runs against the endpoint the installed CLI uses. Heavy checks (thousands of VMs,
# long reference runs) run only with --heavy. Writes DIR/results.json and
# DIR/logs/<story>.log, and prints one line per story. Exit status: 0 when no story failed,
# 1 otherwise.
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
target=local heavy=0 jobs=4 out= list=0 allow_busy=0 filters=()
while (($#)); do
  case $1 in
    --heavy) heavy=1 ;;
    --jobs) jobs=$2; shift ;;
    --out) out=$2; shift ;;
    --list) list=1 ;;
    --allow-busy) allow_busy=1 ;;
    -h|--help) sed -n '2,10p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    -*) echo "run.sh: unknown option $1" >&2; exit 2 ;;
    *) filters+=("$1") ;;
  esac
  shift
done
for tool in jq curl; do command -v $tool >/dev/null || { echo "run.sh: needs $tool" >&2; exit 2; }; done

header() { sed -n "s/^# $2: *//p" "$1" | head -1; }
stories=()
for f in "$here"/US-*.sh "$here"/SR-*.sh; do
  [[ -e $f ]] || continue
  name=$(basename "$f" .sh)
  if ((${#filters[@]})); then
    hit=0; for p in "${filters[@]}"; do [[ $name == "$p"* || $name == *"$p"* ]] && hit=1; done
    ((hit)) || continue
  fi
  stories+=("$f")
done
if ((list)); then
  for f in "${stories[@]}"; do printf '%-7s %-12s %s\n' "$(basename "$f" .sh | cut -d- -f1-2)" "$(header "$f" scope)" "$(header "$f" story)"; done
  exit 0
fi
((${#stories[@]})) || { echo "run.sh: no story matches ${filters[*]}" >&2; exit 2; }

# Do not queue behind (or ahead of) other work: a target with fleets waiting for room is busy.
if ((!allow_busy)); then
  waiting=$(bash -c 'source "$1"; _verdict_printed=1; mp queue 2>/dev/null | jq ".items | length" 2>/dev/null' x "$here/lib.sh")
  if [[ $waiting =~ ^[0-9]+$ ]] && ((waiting > 0)); then
    echo "run.sh: the target has $waiting fleet(s) waiting for room; checks would queue among them. Rerun later, or pass --allow-busy." >&2
    exit 2
  fi
fi

run_tag=$(date -u +%m%d%H%M)
out=${out:-$PWD/story-results-$run_tag}
mkdir -p "$out/logs" "$out/verdicts"
export STORY_TARGET=$target STORY_HEAVY=$heavy STORY_RUN=$run_tag STORY_STATE_DIR=$out/state
mkdir -p "$STORY_STATE_DIR"
started=$(date -u +%Y-%m-%dT%H:%M:%SZ) t0=$SECONDS

# run_one FILE: run a check and write its verdict record.
run_one() {
  local f=$1 name id scope title limit status reason s0 rc line
  name=$(basename "$f" .sh); id=$(cut -d- -f1-2 <<<"$name")
  scope=$(header "$f" scope); title=$(header "$f" story)
  limit=$(header "$f" timeout); limit=${limit:-900}
  s0=$SECONDS
  if [[ $(header "$f" heavy) == yes && $heavy == 0 ]]; then
    status=SKIP reason="heavy check: run with --heavy"
  else
    timeout -k 30 "$limit" bash "$f" >"$out/logs/$name.log" 2>&1; rc=$?
    line=$(grep -E '^(PASS|FAIL|SKIP)(:|$)' "$out/logs/$name.log" | tail -1)
    if [[ -n $line ]]; then
      status=${line%%:*}; reason=${line#*: }; [[ $reason == "$line" ]] && reason=
    elif ((rc == 124 || rc == 137)); then
      status=FAIL reason="timed out after ${limit}s"
    else
      status=FAIL reason="exited $rc without a verdict"
    fi
  fi
  jq -n --arg id "$id" --arg file "$name.sh" --arg title "$title" --arg scope "$scope" \
    --arg status "$status" --arg reason "$reason" --argjson seconds $((SECONDS - s0)) \
    '{id: $id, file: $file, title: $title, scope: $scope, status: $status, reason: $reason, seconds: $seconds,
      partial: ($reason | startswith("partial:"))}' >"$out/verdicts/$id.json"
  printf '%-6s %-4s %5ss  %s\n' "$id" "$status" $((SECONDS - s0)) "${reason:0:220}"
}

running=0
for f in "${stories[@]}"; do
  run_one "$f" &
  ((++running >= jobs)) && { wait -n; ((running--)); }
done
wait

# Deletions a check started but did not see finish: finish them here, in parallel.
pending=()
[[ -s $STORY_STATE_DIR/pending-deletes ]] && mapfile -t pending < <(sort -u "$STORY_STATE_DIR/pending-deletes")
leftover=()
if ((${#pending[@]})); then
  echo "finishing ${#pending[@]} deletions..." >&2
  for f in "${pending[@]}"; do
    ( bash -c 'source "$1"; _verdict_printed=1; timeout "${STORY_DELETE_SWEEP:-1200}" "$MP" delete --yes "$2"' sweep "$here/lib.sh" "$f" >/dev/null 2>&1 || echo "$f" >>"$STORY_STATE_DIR/undeleted" ) &
  done
  wait
  [[ -s $STORY_STATE_DIR/undeleted ]] && mapfile -t leftover <"$STORY_STATE_DIR/undeleted"
fi

finished=$(date -u +%Y-%m-%dT%H:%M:%SZ)
jq -s --arg target "$target" --argjson heavy $heavy --arg started "$started" --arg finished "$finished" \
  --argjson seconds $((SECONDS - t0)) --argjson undeleted "$(printf '%s\n' "${leftover[@]}" | jq -R . | jq -sc 'map(select(. != ""))')" \
  '{target: $target, heavy: ($heavy == 1), started_at: $started, finished_at: $finished, seconds: $seconds,
    counts: (group_by(.status) | map({key: .[0].status, value: length}) | from_entries),
    undeleted_fleets: $undeleted, stories: sort_by(.id)}' "$out"/verdicts/*.json >"$out/results.json"
echo
jq -r '.stories[] | "\(.id)\t\(.status)\t\(.seconds)s\t\(.reason)"' "$out/results.json" | sort -V | cut -c1-260 >"$out/summary.txt"
cat "$out/summary.txt"
jq -r '"\n\(.counts | to_entries | map("\(.key) \(.value)") | join(", ")) in \(.seconds)s; results: '"$out"'/results.json" + (if (.undeleted_fleets|length) > 0 then "\nfleets still being deleted: \(.undeleted_fleets|join(" "))" else "" end)' "$out/results.json"
jq -e '.counts.FAIL // 0 | . == 0' "$out/results.json" >/dev/null
