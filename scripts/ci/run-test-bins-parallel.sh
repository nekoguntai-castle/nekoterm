#!/usr/bin/env bash
# Run compiled Cargo test executables from `--message-format=json` in parallel.
#
# Usage:
#   cargo test --profile ci-test --workspace --no-run --message-format=json > artifacts.json
#   TEST_JOBS=4 scripts/ci/run-test-bins-parallel.sh artifacts.json
#   scripts/ci/run-test-bins-parallel.sh -     # or omit argument to read from stdin
set -euo pipefail

usage() {
  echo "usage: $0 [artifacts.json|-]" >&2
}

if [ "$#" -gt 1 ]; then
  usage
  exit 2
fi

INPUT=${1:--}
if [ "$INPUT" != "-" ] && [ ! -r "$INPUT" ]; then
  echo "run-test-bins-parallel: cannot read input '$INPUT'" >&2
  exit 2
fi

TEST_JOBS=${TEST_JOBS:-4}
case "$TEST_JOBS" in
  '' | *[!0-9]*)
    echo "run-test-bins-parallel: TEST_JOBS must be a positive integer (got '$TEST_JOBS')" >&2
    exit 2
    ;;
esac
if [ "$TEST_JOBS" -lt 1 ]; then
  echo "run-test-bins-parallel: TEST_JOBS must be a positive integer (got '$TEST_JOBS')" >&2
  exit 2
fi

WORK=$(mktemp -d)
active_pids=()
active_idxs=()
active_names=()
active_outs=()
active_rcs=()

cleanup() {
  local p
  for p in "${active_pids[@]+"${active_pids[@]}"}"; do
    kill "$p" 2>/dev/null || true
  done
  for p in "${active_pids[@]+"${active_pids[@]}"}"; do
    wait "$p" 2>/dev/null || true
  done
  rm -rf "$WORK"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

extract_artifacts() {
  local src=$1
  if command -v python3 >/dev/null 2>&1 && python3 -c 'import json,os,sys' >/dev/null 2>&1; then
    local py_script
    py_script=$(cat <<'PY'
import json
import os
import sys

def pkg_name_from(pkg_id, manifest_dir, target_name):
    if pkg_id:
        if "#" in pkg_id:
            tail = pkg_id.split("#", 1)[1]
            if "@" in tail:
                name = tail.split("@", 1)[0]
                if name:
                    return name
            if manifest_dir:
                base = os.path.basename(manifest_dir.rstrip("/\\"))
                if base:
                    return base
        elif " " in pkg_id:
            first = pkg_id.split()[0]
            if first:
                return first
        else:
            return pkg_id
    return target_name or ""

def priority(target_name, pkg_name):
    n = (target_name or "").lower()
    p = (pkg_name or "").lower()
    if n in ("inband_suite", "sftp_suite", "keychain_unlock", "keychain_split"):
        return 0
    if n in ("keychain_hang", "nekoterm_store") or p == "nekoterm-store":
        return 1
    if n == "nekoterm_core" or p == "nekoterm-core":
        return 2
    if n == "nekoterm" or p == "nekoterm":
        return 3
    for kw in ("keychain", "store", "core", "ssh", "sftp", "update", "telnet", "inband"):
        if kw in n or kw in p:
            return 4
    return 5

stream = sys.stdin if sys.argv[1] == "-" else open(sys.argv[1], "r", encoding="utf-8", errors="replace")
seen = set()
items = []
idx = 0
with stream:
    for raw in stream:
        line = raw.strip()
        if not line.startswith("{"):
            continue
        try:
            d = json.loads(line)
        except Exception:
            continue
        if not isinstance(d, dict):
            continue
        if d.get("reason") != "compiler-artifact":
            continue
        prof = d.get("profile")
        if not isinstance(prof, dict) or prof.get("test") is not True:
            continue
        exe = d.get("executable")
        if not isinstance(exe, str) or not exe:
            continue
        if exe in seen:
            continue
        seen.add(exe)
        manifest_path = d.get("manifest_path")
        manifest_dir = ""
        if isinstance(manifest_path, str) and manifest_path:
            manifest_dir = os.path.dirname(manifest_path) or "."
        elif isinstance(d.get("manifest_dir"), str) and d.get("manifest_dir"):
            manifest_dir = d.get("manifest_dir")
        else:
            manifest_dir = os.path.dirname(exe) or "."
        target = d.get("target")
        target_name = ""
        if isinstance(target, dict) and isinstance(target.get("name"), str):
            target_name = target["name"]
        if not target_name:
            target_name = os.path.basename(exe)
        pkg_id = d.get("package_id") if isinstance(d.get("package_id"), str) else ""
        pkg_name = pkg_name_from(pkg_id, manifest_dir, target_name)
        items.append((priority(target_name, pkg_name), idx, manifest_dir, target_name, pkg_name, exe))
        idx += 1

items.sort(key=lambda t: (t[0], t[1]))
for _, _, manifest_dir, target_name, pkg_name, exe in items:
    sys.stdout.write(f"{manifest_dir}\x1f{target_name}\x1f{pkg_name}\x1f{exe}\n")
PY
)
    python3 -c "$py_script" "$src"
  elif command -v node >/dev/null 2>&1 && node -e 'process.exit(0)' >/dev/null 2>&1; then
    local js_script
    js_script=$(cat <<'JS'
const fs = require("fs");
const path = require("path");

function pkgNameFrom(pkgId, manifestDir, targetName) {
  if (pkgId) {
    const hashIdx = pkgId.indexOf("#");
    if (hashIdx !== -1) {
      const tail = pkgId.slice(hashIdx + 1);
      const atIdx = tail.indexOf("@");
      if (atIdx !== -1) {
        const name = tail.slice(0, atIdx);
        if (name) return name;
      }
      if (manifestDir) {
        const base = path.basename(manifestDir.replace(/[\\/]+$/, ""));
        if (base) return base;
      }
    } else if (pkgId.includes(" ")) {
      const first = pkgId.trim().split(/\s+/)[0];
      if (first) return first;
    } else {
      return pkgId;
    }
  }
  return targetName || "";
}

function priority(targetName, pkgName) {
  const n = (targetName || "").toLowerCase();
  const p = (pkgName || "").toLowerCase();
  if (
    n === "inband_suite" ||
    n === "sftp_suite" ||
    n === "keychain_unlock" ||
    n === "keychain_split"
  ) {
    return 0;
  }
  if (n === "keychain_hang" || n === "nekoterm_store" || p === "nekoterm-store") return 1;
  if (n === "nekoterm_core" || p === "nekoterm-core") return 2;
  if (n === "nekoterm" || p === "nekoterm") return 3;
  for (const kw of ["keychain", "store", "core", "ssh", "sftp", "update", "telnet", "inband"]) {
    if (n.includes(kw) || p.includes(kw)) return 4;
  }
  return 5;
}

const src = process.env.ARTIFACTS_SRC || "-";
const content = src === "-" ? fs.readFileSync(0, "utf8") : fs.readFileSync(src, "utf8");
const seen = new Set();
const items = [];
let idx = 0;

for (const raw of content.split(/\r?\n/)) {
  const line = raw.trim();
  if (!line.startsWith("{")) continue;
  let d;
  try {
    d = JSON.parse(line);
  } catch {
    continue;
  }
  if (!d || typeof d !== "object" || Array.isArray(d)) continue;
  if (d.reason !== "compiler-artifact") continue;
  if (!d.profile || d.profile.test !== true) continue;
  const exe = d.executable;
  if (typeof exe !== "string" || !exe) continue;
  if (seen.has(exe)) continue;
  seen.add(exe);

  let manifestDir = "";
  if (typeof d.manifest_path === "string" && d.manifest_path) {
    manifestDir = path.dirname(d.manifest_path);
  } else if (typeof d.manifest_dir === "string" && d.manifest_dir) {
    manifestDir = d.manifest_dir;
  } else {
    manifestDir = path.dirname(exe);
  }

  let targetName = "";
  if (d.target && typeof d.target.name === "string" && d.target.name) {
    targetName = d.target.name;
  } else {
    targetName = path.basename(exe);
  }

  const pkgId = typeof d.package_id === "string" ? d.package_id : "";
  const pkgName = pkgNameFrom(pkgId, manifestDir, targetName);
  items.push([priority(targetName, pkgName), idx++, manifestDir, targetName, pkgName, exe]);
}

items.sort((a, b) => (a[0] - b[0]) || (a[1] - b[1]));
for (const it of items) {
  process.stdout.write(`${it[2]}\x1f${it[3]}\x1f${it[4]}\x1f${it[5]}\n`);
}
JS
)
    ARTIFACTS_SRC="$src" node -e "$js_script"
  else
    echo "run-test-bins-parallel: neither python3 nor node is available to parse Cargo JSON" >&2
    exit 1
  fi
}

ARTIFACTS_LIST=$WORK/artifacts.tsv
extract_artifacts "$INPUT" > "$ARTIFACTS_LIST"

if [ ! -s "$ARTIFACTS_LIST" ]; then
  echo "run-test-bins-parallel: no test executables found in input" >&2
  exit 1
fi

remove_active_at() {
  local pos=$1 i
  local new_pids=() new_idxs=() new_names=() new_outs=() new_rcs=()
  for ((i = 0; i < ${#active_pids[@]}; i++)); do
    [ "$i" -eq "$pos" ] && continue
    new_pids+=("${active_pids[$i]}")
    new_idxs+=("${active_idxs[$i]}")
    new_names+=("${active_names[$i]}")
    new_outs+=("${active_outs[$i]}")
    new_rcs+=("${active_rcs[$i]}")
  done
  active_pids=("${new_pids[@]+"${new_pids[@]}"}")
  active_idxs=("${new_idxs[@]+"${new_idxs[@]}"}")
  active_names=("${new_names[@]+"${new_names[@]}"}")
  active_outs=("${new_outs[@]+"${new_outs[@]}"}")
  active_rcs=("${new_rcs[@]+"${new_rcs[@]}"}")
}

failed=0
fail_count=0
total=0

reap_one_worker() {
  [ "${#active_pids[@]}" -gt 0 ] || return 0
  local done_pid="" pos=-1 i name out_file rc_file rc dur
  if [ "${BASH_VERSINFO[0]}" -gt 5 ] || { [ "${BASH_VERSINFO[0]}" -eq 5 ] && [ "${BASH_VERSINFO[1]}" -ge 1 ]; }; then
    wait -n -p done_pid "${active_pids[@]}" || true
    for ((i = 0; i < ${#active_pids[@]}; i++)); do
      if [ "${active_pids[$i]}" = "$done_pid" ]; then
        pos=$i
        break
      fi
    done
  fi
  if [ "$pos" -lt 0 ]; then
    while [ "$pos" -lt 0 ]; do
      for ((i = 0; i < ${#active_rcs[@]}; i++)); do
        if [ -f "${active_rcs[$i]}" ] || ! kill -0 "${active_pids[$i]}" 2>/dev/null; then
          pos=$i
          break
        fi
      done
      [ "$pos" -ge 0 ] || sleep 0.1
    done
    wait "${active_pids[$pos]}" 2>/dev/null || true
  fi

  name=${active_names[$pos]}
  out_file=${active_outs[$pos]}
  rc_file=${active_rcs[$pos]}

  rc=1
  dur=0
  if [ -f "$rc_file" ]; then
    {
      IFS= read -r rc || rc=1
      IFS= read -r dur || dur=0
    } < "$rc_file"
    rm -f "$rc_file"
  fi

  echo "=== $name (exit $rc, ${dur}s) ==="
  if [ -f "$out_file" ]; then
    cat "$out_file"
    rm -f "$out_file"
  fi

  if [ "$rc" -ne 0 ]; then
    failed=1
    fail_count=$((fail_count + 1))
  fi
  remove_active_at "$pos"
}

T_START=$(date +%s)
idx=0

while IFS=$'\x1f' read -r manifest_dir target_name pkg_name exe; do
  [ -n "$exe" ] || continue
  while [ "${#active_pids[@]}" -ge "$TEST_JOBS" ]; do
    reap_one_worker
  done

  idx=$((idx + 1))
  total=$((total + 1))
  out_file="$WORK/out.$idx"
  rc_file="$WORK/rc.$idx"

  (
    t0=$(date +%s)
    rc=0
    {
      cd "$manifest_dir" || exit 1
      export CARGO_MANIFEST_DIR="$manifest_dir"
      if [ -n "$pkg_name" ]; then
        export CARGO_PKG_NAME="$pkg_name"
      fi
      "$exe"
    } >"$out_file" 2>&1 || rc=$?
    dur=$(($(date +%s) - t0))
    printf '%s\n%s\n' "$rc" "$dur" >"$rc_file.tmp"
    mv -f "$rc_file.tmp" "$rc_file"
    exit 0
  ) &

  active_pids+=($!)
  active_idxs+=("$idx")
  active_names+=("$target_name")
  active_outs+=("$out_file")
  active_rcs+=("$rc_file")
done < "$ARTIFACTS_LIST"

while [ "${#active_pids[@]}" -gt 0 ]; do
  reap_one_worker
done

total_dur=$(($(date +%s) - T_START))
echo "run-test-bins-parallel: $total ran, $fail_count failed (${total_dur}s)"
exit "$failed"
