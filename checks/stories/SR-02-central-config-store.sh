#!/usr/bin/env bash
# story: SR-02 Central configuration store
# scope: open
# timeout: 300
source "$(dirname "$0")/lib.sh"
# The US-25 check, the required keys, and a build lint that refuses configuration read outside
# the store.
need_cli
if has_command config list; then
  out=$(mp config list 2>&1)
  for k in 'hot' 'retention' 'image'; do grep -qi "$k" <<<"$out" && ok "store has a $k key" || bad "store has no $k key"; done
else
  not_implemented "multiplet config list (the store's keys: hot-disk retention 8 h, saved-run retention, image reclamation)"
fi
# The lint: a check in the repository that fails on configuration read outside the store.
if grep -rlqE 'config.?lint|env::var.*outside|configuration read outside' "$REPO_ROOT/checks" --exclude-dir=stories 2>/dev/null; then
  ok "a configuration lint exists"
else
  not_implemented "a build lint that fails on configuration read outside the store"
fi
# Evidence: environment reads in the product sources (crates/*/src; tests and build scripts
# are not the product) of variables outside the lint's allowlist. The allowlist, with the reason
# for each group (CLI credentials, the operating system and terminal, the inherited environment of
# the runtime, release build inputs, a parent process's handoffs), is ENV_ALLOWED
# in crates/config/tests/lint.rs: one list, which the lint enforces at build time.
lint=$REPO_ROOT/crates/config/tests/lint.rs
allowed=$(sed -n '/^const ENV_ALLOWED/,/^];/p' "$lint" | grep -oE '"[A-Z0-9_]+"' | tr -d '"')
if [[ -z $allowed ]]; then
  bad "no ENV_ALLOWED list in $lint"
else
  names=$(grep -rhoE 'env::var(_os)?\("[A-Z0-9_]+"\)' "$REPO_ROOT"/crates/*/src --include=*.rs 2>/dev/null \
    | sed 's/.*("\(.*\)")/\1/' | sort -u | grep -vxF -f <(echo "$allowed") | tr '\n' ' ')
  [[ -z $names ]] && ok "no environment reads in the product besides the allowlisted ($(wc -w <<<"$allowed") names)" \
    || bad "environment variables read in the product outside the allowlist: $names"
fi
finish
