#!/usr/bin/env bash
# Two-phase helper to avoid rebuilding unchanged third_party/<crate> trees and
# self-contained internal crates (crates/nekoterm-store, crates/nekoterm-core,
# which have no external include_str!/include_bytes! outside their own directories)
# after actions/checkout resets file mtimes to `now` on CI cache hits:
#   restore [target_dir ...]   run BEFORE Cargo; backdates matching tracked crate
#                              compile inputs (Cargo.toml, build.rs if present, src/**)
#                              to 2020-01-01T00:00:00Z only when every target dir has a
#                              matching stamp, otherwise clears mismatched stamps and
#                              leaves source mtimes untouched.
#   stamp   [target_dir ...]   run AFTER Cargo succeeds; writes combined HEAD object
#                              stamps for clean tracked crate compile inputs.
#
# Tracking only compile inputs (Cargo.toml, build.rs, src/) matches the workflow
# hashFiles(...) inputs so edits to tests/ or README.md do not invalidate cached
# library mtimes.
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

  cur_parts=()
  short_sig=""
  for rel in Cargo.toml build.rs src; do
    if obj=$(git rev-parse --verify "HEAD:$d/$rel" 2>/dev/null); then
      cur_parts+=("$rel=$obj")
      short_sig="${short_sig:+$short_sig,}$rel=${obj:0:8}"
    fi
  done

  if [ "${#cur_parts[@]}" -eq 0 ]; then
    continue
  fi
  cur_tree=$(IFS=';'; printf '%s' "${cur_parts[*]}")

  if [ -n "$(git status --porcelain -- "$d/Cargo.toml" "$d/build.rs" "$d/src")" ]; then
    for t in "${targets[@]}"; do
      rm -f "$t/$stamp_name"
    done
    echo "restore-third-party-mtime: dirty $d (stamps cleared)"
    continue
  fi

  has_file=0
  if [ -f "$d/Cargo.toml" ] || [ -f "$d/build.rs" ]; then
    has_file=1
  elif [ -d "$d/src" ] && [ -n "$(find "$d/src" -type f -print -quit)" ]; then
    has_file=1
  fi
  if [ "$has_file" -eq 0 ]; then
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
      touch_files=()
      [ -f "$d/Cargo.toml" ] && touch_files+=("$d/Cargo.toml")
      [ -f "$d/build.rs" ] && touch_files+=("$d/build.rs")
      if [ "${#touch_files[@]}" -gt 0 ]; then
        touch -d "$FIXED_MTIME" "${touch_files[@]}"
      fi
      if [ -d "$d/src" ]; then
        find "$d/src" -type f -exec touch -d "$FIXED_MTIME" {} +
      fi
      echo "restore-third-party-mtime: restored $d ($short_sig)"
    else
      echo "restore-third-party-mtime: mismatch $d ($short_sig; left checkout mtime)"
    fi
  else
    for t in "${targets[@]}"; do
      mkdir -p "$t"
      printf '%s\n' "$cur_tree" > "$t/$stamp_name"
    done
    echo "restore-third-party-mtime: stamped $d ($short_sig)"
  fi
done
