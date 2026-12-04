#!/usr/bin/env bash
# story: SR-07 No Python or other interpreter in the product
# scope: open
# timeout: 300
source "$(dirname "$0")/lib.sh"
is_elf() { [[ $(head -c 4 "$1" 2>/dev/null | od -An -c | tr -d ' ') == 177ELF ]]; }
# The installed CLI and the release it belongs to.
if [[ -n $MP ]]; then
  real=$(readlink -f "$MP")
  if ! is_elf "$real" && head -1 "$real" 2>/dev/null | grep -q '^#!/bin/sh'; then
    target=$(sed -n -e "s/^exec '\\([^']*\\)' \"\\\$@\".*/\\1/p" -e 's/^exec "\([^"]*\)" "\$@".*/\1/p' "$real" | tail -1)
    if [[ -n $target && -x $target ]]; then
      ok "the PATH entry ($real) is a thin POSIX sh wrapper to $target"
      real=$(readlink -f "$target")
    fi
  fi
  is_elf "$real" && ok "the installed multiplet is a native binary" || bad "the installed multiplet ($real) is not a native binary"
  bin=$(dirname "$real")
  nonelf=$(for f in "$bin"/*; do [[ -x $f && -f $f ]] && ! is_elf "$f" && basename "$f"; done | tr '\n' ' ')
  [[ -z $nonelf ]] && ok "every executable beside it is native" || bad "interpreted executables in the release: $nonelf"
  if ! files=$(find "$bin/.." \( -name '*.py' -o -name '*.pyi' -o -name '*.pyc' -o -name '*.pyo' \) -printf '.'); then
    bad "could not inspect the release for Python files"
  elif [[ -n $files ]]; then
    bad "the release ships ${#files} Python files"
  else
    ok "the release ships no Python files"
  fi
else
  bad "no installed multiplet CLI to inspect"
fi
# The repository's entry points.
head -1 "$REPO_ROOT/multiplet" 2>/dev/null | grep -qE 'python|perl|ruby|node' && bad "the repository's ./multiplet launcher is a $(head -1 "$REPO_ROOT/multiplet" | sed 's/.*env //') script" || ok "./multiplet is not an interpreter script"
py=$(grep -nE '(^|[^#]*\s)(python3?|pip|uv pip|uv run)\b|python3-[a-z]' "$REPO_ROOT/install.sh" | grep -v '^\s*[0-9]*:\s*#' | head -3 | cut -c1-120)
[[ -z $py ]] && ok "install.sh installs and runs no Python" || bad "install.sh installs or runs Python: ${py//$'\n'/ | }"
if files=$(git -C "$REPO_ROOT" ls-files -- '*.py' '*.pyi' '*.pyc' '*.pyo' \
    ':(glob)**/pyproject.toml' ':(glob)**/uv.lock' ':(glob)**/requirements*.txt'); then
  if [[ -n $files ]]; then
    bad "$(wc -l <<<"$files") tracked Python source, bytecode or packaging files remain"
  else
    ok "no tracked Python source, bytecode or packaging files"
  fi
else
  bad "could not inspect the Git checkout for Python files"
fi
gap "install and every story on a machine with no Python or other runtime installed (needs such a machine)"
finish
