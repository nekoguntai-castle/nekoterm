#!/usr/bin/env bash
# Two-phase helper to avoid rebuilding unchanged third_party/<crate> trees and
# self-contained internal crates (crates/nekoterm-store, crates/nekoterm-core,
# which have no external include_str!/include_bytes! outside their own directories)
# after actions/checkout resets file mtimes to `now` on CI cache hits:
#   restore [target_dir ...]   run BEFORE Cargo; backdates matching tracked crate
#                              trees to 2020-01-01T00:00:00Z only when every target
#                              dir has a matching stamp, otherwise clears mismatched
#                              stamps and leaves source mtimes untouched.
#   stamp   [target_dir ...]   run AFTER Cargo succeeds; writes HEAD:<dir> tree hash
#                              stamps for clean tracked crate dirs.
#
# Usage: scripts/ci/restore-third-party-mtime.sh <restore|stamp> [target_dir ...]
set -euo pipefail

FIXED_MTIME="2020-01-01T00:00:00Z"

usage() {
  echo "usage: $0 <restore|stamp> [target_dir ...]" >&2
}

if [ "$#" -lt 1 ]; then
  usage
  exit 2
fi

cmd=$1
shift
case "$cmd" in
  restore|stamp) ;;
  *)
    usage
    exit 2
    ;;
esac

if ! command -v git >/dev/null 2>&1; then
  echo "restore-third-party-mtime: git not found; skipping"
  exit 0
fi

if ! git rev-parse --is-inside-work-tree >/dev/null 2>&1; then
  echo "restore-third-party-mtime: not a git work tree; skipping"
  exit 0
fi

orig_pwd=$PWD
repo_root=$(git rev-parse --show-toplevel 2>/dev/null || true)

if [ "$#" -eq 0 ]; then
  raw_targets=("target")
else
  raw_targets=("$@")
fi

targets=()
for t in "${raw_targets[@]}"; do
  [ -n "$t" ] || continue
  if [[ "$t" == /* ]] || [[ "$t" =~ ^[A-Za-z]: ]]; then
    targets+=("$t")
  else
    targets+=("$orig_pwd/$t")
  fi
done

if [ "${#targets[@]}" -eq 0 ]; then
  echo "restore-third-party-mtime: no non-empty target directories; skipping"
  exit 0
fi

if [ -n "$repo_root" ]; then
  cd "$repo_root"
fi

export LC_ALL=C
shopt -s nullglob

entries=()
if [ -d third_party ]; then
  for raw_d in third_party/*/; do
    [ -d "$raw_d" ] || continue
    d=${raw_d%/}
    entries+=("$d:.ci-tree-stamp-${d#third_party/}")
  done
fi
for c in crates/nekoterm-store crates/nekoterm-core; do
  [ -d "$c" ] || continue
  entries+=("$c:.ci-tree-stamp-crate-${c#crates/}")
done

if [ "${#entries[@]}" -eq 0 ]; then
  echo "restore-third-party-mtime: no matching crate directories; skipping"
  exit 0
fi

for entry in "${entries[@]}"; do
  d=${entry%%:*}
  stamp_name=${entry#*:}

  if ! cur_tree=$(git rev-parse --verify "HEAD:$d" 2>/dev/null); then
    continue
  fi

  if [ -n "$(git status --porcelain -- "$d")" ]; then
    for t in "${targets[@]}"; do
      rm -f "$t/$stamp_name"
    done
    echo "restore-third-party-mtime: dirty $d (stamps cleared)"
    continue
  fi

  if [ -z "$(find "$d" -type f -print -quit)" ]; then
    continue
  fi

  if [ "$cmd" = "restore" ]; then
    all_match=1
    checked=0
    for t in "${targets[@]}"; do
      checked=$((checked + 1))
      stamp="$t/$stamp_name"
      if [ ! -f "$stamp" ] || [ "$(tr -d '\r\n' < "$stamp" 2>/dev/null || true)" != "$cur_tree" ]; then
        all_match=0
        rm -f "$stamp"
      fi
    done

    if [ "$checked" -gt 0 ] && [ "$all_match" -eq 1 ]; then
      find "$d" -type f -exec touch -d "$FIXED_MTIME" {} +
      echo "restore-third-party-mtime: restored $d (tree ${cur_tree:0:12})"
    else
      echo "restore-third-party-mtime: mismatch $d (tree ${cur_tree:0:12}; left checkout mtime)"
    fi
  else
    for t in "${targets[@]}"; do
      mkdir -p "$t"
      printf '%s\n' "$cur_tree" > "$t/$stamp_name"
    done
    echo "restore-third-party-mtime: stamped $d (tree ${cur_tree:0:12})"
  fi
done
