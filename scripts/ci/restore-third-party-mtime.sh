#!/usr/bin/env bash
# Two-phase helper to avoid rebuilding unchanged third_party/<crate> trees and
# self-contained internal crates (crates/nekoterm-store, crates/nekoterm-core,
# crates/nekoterm-report, crates/nekoterm-term-core, crates/nekoterm-ipc,
# crates/nekoterm-ui, which have no external include_str!/include_bytes! outside
# their own directories)
# after actions/checkout resets file mtimes to `now` on CI cache hits:
#   restore [target_dir ...]   run BEFORE Cargo; backdates matching tracked crate
#                              compile inputs (Cargo.toml, build.rs if present, src/**)
#                              to 2020-01-01T00:00:00Z only when every target dir has a
#                              matching stamp, otherwise clears mismatched stamps and
#                              leaves source mtimes untouched. Integration test trees
#                              (crates/nekoterm-store/tests, crates/nekoterm-core/tests)
#                              are tracked under separate independent stamps so edits to
#                              tests/ do not invalidate Cargo.toml/src/ stamps.
#   stamp   [target_dir ...]   run AFTER Cargo succeeds; writes combined HEAD object
#                              stamps for clean tracked crate compile inputs and tests.
#
# Note: crates/nekoterm-setup and crates/nekoterm-seed are intentionally excluded
# because they include files outside their own directories (e.g. ../../LICENSE,
# ../nekoterm/windows/*, ../../nekoterm/Cargo.toml).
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

has_any=0
if [ -d third_party ]; then
  for raw_d in third_party/*/; do
    [ -d "$raw_d" ] || continue
    has_any=1
    break
  done
fi
if [ "$has_any" -eq 0 ]; then
  for c in crates/nekoterm-store crates/nekoterm-core crates/nekoterm-report crates/nekoterm-term-core crates/nekoterm-ipc crates/nekoterm-ui; do
    if [ -d "$c" ]; then
      has_any=1
      break
    fi
  done
fi

if [ "$has_any" -eq 0 ]; then
  echo "restore-third-party-mtime: no matching crate directories; skipping"
  exit 0
fi

process_entry() {
  local d=$1 stamp_name=$2 label=$3
  shift 3
  local rels=("$@")
  local cur_parts=() short_sig="" rel obj
  local status_paths=()

  for rel in "${rels[@]}"; do
    status_paths+=("$d/$rel")
    if obj=$(git rev-parse --verify "HEAD:$d/$rel" 2>/dev/null); then
      cur_parts+=("$rel=$obj")
      short_sig="${short_sig:+$short_sig,}$rel=${obj:0:8}"
    fi
  done

  if [ "${#cur_parts[@]}" -eq 0 ]; then
    return 0
  fi
  local cur_tree
  cur_tree=$(IFS=';'; printf '%s' "${cur_parts[*]}")

  if [ -n "$(git status --porcelain -- "${status_paths[@]}")" ]; then
    local t
    for t in "${targets[@]}"; do
      rm -f "$t/$stamp_name"
    done
    echo "restore-third-party-mtime: dirty $label (stamps cleared)"
    return 0
  fi

  local has_file=0
  for rel in "${rels[@]}"; do
    if [ -f "$d/$rel" ]; then
      has_file=1
      break
    elif [ -d "$d/$rel" ] && [ -n "$(find "$d/$rel" -type f -print -quit)" ]; then
      has_file=1
      break
    fi
  done
  if [ "$has_file" -eq 0 ]; then
    return 0
  fi

  if [ "$cmd" = "restore" ]; then
    local all_match=1 checked=0 t stamp
    for t in "${targets[@]}"; do
      checked=$((checked + 1))
      stamp="$t/$stamp_name"
      if [ ! -f "$stamp" ] || [ "$(tr -d '\r\n' < "$stamp" 2>/dev/null || true)" != "$cur_tree" ]; then
        all_match=0
        rm -f "$stamp"
      fi
    done

    if [ "$checked" -gt 0 ] && [ "$all_match" -eq 1 ]; then
      local touch_files=()
      for rel in "${rels[@]}"; do
        if [ -f "$d/$rel" ]; then
          touch_files+=("$d/$rel")
        elif [ -d "$d/$rel" ]; then
          find "$d/$rel" -type f -exec touch -d "$FIXED_MTIME" {} +
        fi
      done
      if [ "${#touch_files[@]}" -gt 0 ]; then
        touch -d "$FIXED_MTIME" "${touch_files[@]}"
      fi
      echo "restore-third-party-mtime: restored $label ($short_sig)"
    else
      echo "restore-third-party-mtime: mismatch $label ($short_sig; left checkout mtime)"
    fi
  else
    local t
    for t in "${targets[@]}"; do
      mkdir -p "$t"
      printf '%s\n' "$cur_tree" > "$t/$stamp_name"
    done
    echo "restore-third-party-mtime: stamped $label ($short_sig)"
  fi
}

if [ -d third_party ]; then
  for raw_d in third_party/*/; do
    [ -d "$raw_d" ] || continue
    d=${raw_d%/}
    process_entry "$d" ".ci-tree-stamp-${d#third_party/}" "$d" Cargo.toml build.rs src
  done
fi
for c in crates/nekoterm-store crates/nekoterm-core crates/nekoterm-report crates/nekoterm-term-core crates/nekoterm-ipc crates/nekoterm-ui; do
  [ -d "$c" ] || continue
  name=${c#crates/}
  process_entry "$c" ".ci-tree-stamp-crate-$name" "$c" Cargo.toml build.rs src
  process_entry "$c" ".ci-tree-stamp-crate-tests-$name" "$c/tests" tests
done
