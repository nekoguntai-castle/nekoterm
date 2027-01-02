#!/usr/bin/env bash
# Prune bloated final executables and throwaway test output directories from one or more
# Cargo target directories right before actions/cache/save so CI caches stay compact without
# discarding reusable libraries, metadata, unchanged core/store test binaries, or tree stamps.
#
# Usage: scripts/ci/prune-target-cache.sh <target_dir> [target_dir ...]
set -euo pipefail

if [ "$#" -lt 1 ]; then
  echo "usage: $0 <target_dir> [target_dir ...]" >&2
  exit 2
fi

export LC_ALL=C
shopt -s nullglob

pruned_files=0
pruned_bytes=0

file_size() {
  local sz
  sz=$(stat -c '%s' "$1" 2>/dev/null || stat -f '%z' "$1" 2>/dev/null || echo 0)
  printf '%s\n' "${sz:-0}"
}

remove_file() {
  local f=$1
  if [ ! -e "$f" ] && [ ! -L "$f" ]; then
    return 0
  fi
  if [ -d "$f" ] && [ ! -L "$f" ]; then
    return 0
  fi
  local sz=0
  if [ -f "$f" ] && [ ! -L "$f" ]; then
    sz=$(file_size "$f")
  fi
  rm -f "$f"
  pruned_files=$((pruned_files + 1))
  pruned_bytes=$((pruned_bytes + sz))
}

remove_tree() {
  local p=$1
  if [ ! -e "$p" ] && [ ! -L "$p" ]; then
    return 0
  fi
  if [ -d "$p" ] && [ ! -L "$p" ]; then
    local f sz
    while IFS= read -r -d '' f; do
      sz=$(file_size "$f")
      pruned_files=$((pruned_files + 1))
      pruned_bytes=$((pruned_bytes + sz))
    done < <(find "$p" -type f -print0 2>/dev/null || true)
    rm -rf "$p"
  else
    remove_file "$p"
  fi
}

for raw_dir in "$@"; do
  [ -n "$raw_dir" ] || continue
  dir=$raw_dir
  if [ "$dir" != "/" ]; then
    dir=${dir%/}
  fi
  [ -d "$dir" ] || continue

  for scratch in selftest e2e-out doc ssh-fixture; do
    remove_tree "$dir/$scratch"
  done

  for prof in release ci-test ci-unit debug; do
    prof_dir="$dir/$prof"
    [ -d "$prof_dir" ] || continue

    for bin in nekoterm nekoterm.exe nekoterm-setup nekoterm-setup.exe; do
      remove_file "$prof_dir/$bin"
    done

    for dbg in "$prof_dir"/*.dwp "$prof_dir"/*.pdb; do
      remove_file "$dbg"
    done

    deps_dir="$prof_dir/deps"
    if [ -d "$deps_dir" ]; then
      for f in "$deps_dir"/nekoterm-*; do
        [ -f "$f" ] || continue
        [ ! -L "$f" ] || continue
        base=${f##*/}
        if [[ "$base" =~ ^nekoterm-[0-9a-f]+$ ]]; then
          remove_file "$f"
        fi
      done

      # Sweep stale older-hash duplicates left behind across fallback cache restores.
      # Two hashes built during the same job (e.g. host + target or lib + test) have mtimes
      # within seconds of each other and are both kept; any older hash lagging the newest
      # hash for the same (stem, ext) by more than STALE_AGE_SECS (default 300s) is stale.
      if command -v python3 >/dev/null 2>&1; then
        stale_age=${PRUNE_STALE_HASH_AGE_SECS:-300}
        while IFS= read -r -d '' stale_f; do
          remove_file "$stale_f"
        done < <(python3 - "$deps_dir" "$stale_age" <<'PY'
import os, re, sys
deps_dir = sys.argv[1]
age = float(sys.argv[2])
pat = re.compile(r'^(.+?)-([0-9a-f]{16})(\..+)?$')
groups = {}
for name in os.listdir(deps_dir):
    m = pat.match(name)
    if not m:
        continue
    p = os.path.join(deps_dir, name)
    if not os.path.isfile(p) or os.path.islink(p):
        continue
    key = (m.group(1), m.group(3) or "")
    try:
        mt = os.path.getmtime(p)
    except OSError:
        continue
    groups.setdefault(key, []).append((mt, p))
for items in groups.values():
    if len(items) < 2:
        continue
    newest = max(mt for mt, _ in items)
    for mt, p in items:
        if newest - mt > age:
            sys.stdout.buffer.write(p.encode("utf-8", "surrogateescape") + b"\0")
PY
        )
      fi
    fi
  done
done

mb=$(awk -v b="$pruned_bytes" 'BEGIN { printf "%.1f", b / 1048576 }')
echo "prune-target-cache: pruned $pruned_files files (${mb} MiB) across: $*"
