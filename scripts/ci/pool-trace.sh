#!/usr/bin/env bash
# Trace validation of the SSH connection pool (specs/SshPoolTrace.tla): is every recorded run in the
# given trace files a behaviour of specs/SshPool.tla?
#
#   scripts/ci/pool-trace.sh [--expect accept|reject] <trace.ndjson>...
#
# A trace file holds JSON lines written by the `pool-trace` cargo feature of nekoterm-core (env
# NEKOTERM_POOL_TRACE) or by hand (specs/traces/). Each pool and share key in it is one trace;
# scripts/ci/pool-trace.js turns it into the module PoolTraceData for TLC. With `--expect accept`
# (the default) the script fails if TLC finds a trace that no behaviour of the spec matches, and
# prints the first event that does not match (found by checking shorter and shorter prefixes). With
# `--expect reject` it fails if a trace is accepted (used on hand-written traces that must fail).
#
# TLC and its JRE come from scripts/ci/tlc.sh (pinned, cached). POOL_TRACE_JOBS: TLC runs at once
# (default 4). POOL_TRACE_KEEP=<dir>: keep the generated modules and TLC logs there.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
cd "$ROOT"

expect=accept
files=()
while [ "$#" -gt 0 ]; do
  case "$1" in
    --expect) expect=$2; shift 2 ;;
    -*) echo "usage: $0 [--expect accept|reject] <trace.ndjson>..." >&2; exit 2 ;;
    *) files+=("$1"); shift ;;
  esac
done
[ "${#files[@]}" -gt 0 ] || { echo "usage: $0 [--expect accept|reject] <trace.ndjson>..." >&2; exit 2; }
case "$expect" in accept|reject) ;; *) echo "pool-trace: --expect accept|reject" >&2; exit 2 ;; esac

if [ -z "${TLC_JAR:-}" ]; then
  eval "$(TLC_PRINT_ENV=1 bash scripts/ci/tlc.sh)"
fi
export TLC_JAVA TLC_JAR ROOT

work=$(mktemp -d)
trap 'if [ -n "${POOL_TRACE_KEEP:-}" ]; then rm -rf "$POOL_TRACE_KEEP"; cp -r "$work" "$POOL_TRACE_KEEP"; fi; rm -rf "$work"' EXIT
export work

# run_tlc <dir> <k>: TLC on the first k events of the trace module in <dir> (all when k is empty);
# prints accept, reject, or invariant:<name> / error.
run_tlc() {
  local dir=$1 k=${2:-} r
  r=$(mktemp -d "$dir/run.XXXXXX")
  cp "$ROOT/specs/SshPool.tla" "$ROOT/specs/SshPoolTrace.tla" "$ROOT/specs/SshPoolTrace.cfg" "$r/"
  if [ -n "$k" ]; then
    node "$ROOT/scripts/ci/pool-trace.js" prefix "$dir" "$k" > "$r/PoolTraceData.tla"
  else
    cp "$dir/PoolTraceData.tla" "$r/"
  fi
  local code=0 try
  # Exit 150 (the standard modules failed to parse) and exit 1 (TLC found its time-named state directory taken) each
  # happened once for no reason, with 4 TLCs at once: try again.
  for try in 1 2 3; do
    code=0
    (cd "$r" && timeout "${POOL_TRACE_TIMEOUT:-90}" "$TLC_JAVA" -XX:+UseSerialGC -Xmx1g -cp "$TLC_JAR" tlc2.TLC -workers 1 -deadlock \
      -metadir "$r/meta$try" -config SshPoolTrace.cfg SshPoolTrace </dev/null) > "$r/tlc.log" 2>&1 || code=$?
    { [ "$code" -eq 150 ] || [ "$code" -eq 1 ]; } || break
    sleep 2
  done
  if [ "$code" -eq 0 ]; then
    echo reject
  elif [ "$code" -eq 12 ]; then
    if grep -q 'Invariant TraceNotMatched is violated' "$r/tlc.log"; then
      echo accept
    else
      echo "invariant:$(grep -oE 'Invariant [A-Za-z]+ is violated' "$r/tlc.log" | head -1 | cut -d' ' -f2)"
    fi
  else
    echo "error:exit $code$([ "$code" -eq 124 ] && echo " (timeout)")"
  fi
  [ -n "${POOL_TRACE_KEEP:-}" ] || rm -rf "$r"/meta*
}
export -f run_tlc

# check_one <dir>: write <dir>/result (accept | reject:<first unmatched event> | other).
check_one() {
  local dir=$1 n lo hi mid res
  res=$(run_tlc "$dir")
  if [ "$res" != reject ]; then
    echo "$res" > "$dir/result"
    return 0
  fi
  # Prefix lo is matched, prefix hi is not: find the first event no behaviour matches.
  n=$(cat "$dir/.count")
  lo=0
  hi=$n
  while [ $((hi - lo)) -gt 1 ]; do
    mid=$(((lo + hi) / 2))
    res=$(run_tlc "$dir" "$mid")
    case "$res" in
      accept) lo=$mid ;;
      reject) hi=$mid ;;
      *) echo "$res (prefix $mid)" > "$dir/result"; return 0 ;;
    esac
  done
  echo "reject:$hi" > "$dir/result"
}
export -f check_one

total=0
bad=0
k=0
for f in "${files[@]}"; do
  k=$((k + 1))
  node scripts/ci/pool-trace.js split "$f" "$work/$k" | sed "s|^|$f: |"
  [ -s "$work/$k/skipped.txt" ] && sed "s|^|$f: skipped pool: |" "$work/$k/skipped.txt"
  while read -r n count label; do
    [ -n "$n" ] || continue
    echo "$count" > "$work/$k/$n/.count"
    echo "$work/$k/$n"
  done < "$work/$k/index.txt" > "$work/$k/dirs.txt"
  total=$((total + $(wc -l < "$work/$k/dirs.txt")))
done
cat "$work"/*/dirs.txt > "$work/all-dirs.txt" 2>/dev/null || : > "$work/all-dirs.txt"

t0=$(date +%s)
xargs -P "${POOL_TRACE_JOBS:-4}" -I{} bash -c 'check_one "$1"' _ {} < "$work/all-dirs.txt"
secs=$(( $(date +%s) - t0 ))

accepted=0
rejected=0
for d in $(cat "$work/all-dirs.txt"); do
  res=$(cat "$d/result" 2>/dev/null || echo "error:no result")
  label=$(awk -v n="$(basename "$d")" '$1 == n { print $3 }' "$(dirname "$d")/index.txt")
  count=$(cat "$d/.count")
  case "$res" in
    accept) accepted=$((accepted + 1)); echo "accepted: $label ($count events)" ;;
    reject:*)
      rejected=$((rejected + 1))
      first=${res#reject:}
      echo "rejected: $label ($count events): no behaviour of SshPool.tla matches event $first"
      node scripts/ci/pool-trace.js show "$d" "$first"
      ;;
    *)
      echo "FAIL: $label: TLC result $res"
      for l in "$d"/run.*/tlc.log; do [ -f "$l" ] && tail -30 "$l"; done
      bad=$((bad + 1))
      ;;
  esac
done
echo "pool-trace: $total trace(s) in ${secs}s: $accepted accepted, $rejected rejected, $bad failed to run"

if [ "$bad" -gt 0 ]; then exit 1; fi
if [ "$total" -eq 0 ]; then echo "FAIL: no trace to check" >&2; exit 1; fi
if [ "$expect" = accept ]; then
  [ "$rejected" -eq 0 ] || { echo "FAIL: $rejected trace(s) are not behaviours of SshPool.tla" >&2; exit 1; }
else
  [ "$accepted" -eq 0 ] || { echo "FAIL: $accepted trace(s) were accepted, expected rejection" >&2; exit 1; }
fi
exit 0
