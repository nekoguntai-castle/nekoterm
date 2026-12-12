#!/bin/bash
# A normal build must never contain the update test hooks (a local server, an extra trusted key, plain
# http to loopback). The hooks are a cargo feature (`update-test-hooks`) that nothing in the workspace turns
# on by itself; this check verifies that either:
#   - `--check-features`: `cargo metadata --format-version 1 --locked` reports no workspace member with
#     `test-hooks`, `update-test-hooks` or `pool-trace` enabled (plus control checks that turning them on IS detected), or
#   - full build mode (`--release|--debug|--profile <name>`): builds the workspace the documented way, tests
#     and benches included (`cargo build --workspace --all-targets`), and fails if `nekoterm --version` says
#     it has the hooks.
#
#   scripts/ci/check-no-test-hooks.sh [--check-features|--release|--debug|--profile <name>]
#
# Skip the control check with NEKOTERM_SKIP_HOOKS_CONTROL=1.
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
export PATH="$HOME/.cargo/bin:$PATH"
cd "$ROOT"

usage() {
  echo "usage: $0 [--check-features|--release|--debug|--profile <name>]" >&2
}

map_profile() {
  local p=$1
  case "$p" in
    dev|test)
      PROFILE_ARGS=(--profile "$p")
      DIR=debug
      ;;
    release)
      PROFILE_ARGS=(--release)
      DIR=release
      ;;
    *)
      PROFILE_ARGS=(--profile "$p")
      DIR=$p
      ;;
  esac
}

extract_enabled_hook_features() {
  # Reads `cargo metadata --format-version 1 --locked ...` JSON from stdin and prints
  # sorted unique `<pkg_name>:<feature>` lines for workspace members that have
  # `test-hooks`, `update-test-hooks` or `pool-trace` enabled. Exits non-zero if metadata is invalid
  # or contains 0 workspace members.
  if command -v python3 >/dev/null 2>&1 && python3 -c 'import json,sys' >/dev/null 2>&1; then
    python3 -c '
import json, sys
m = json.load(sys.stdin)
ws = set(m.get("workspace_members") or [])
if not ws:
    sys.stderr.write("FAIL: cargo metadata returned 0 workspace_members\n")
    sys.exit(1)
names = {p["id"]: p["name"] for p in (m.get("packages") or [])}
nodes = (m.get("resolve") or {}).get("nodes") or []
if not nodes:
    sys.stderr.write("FAIL: cargo metadata returned no resolve.nodes\n")
    sys.exit(1)
hits = set()
for node in nodes:
    nid = node.get("id")
    if nid not in ws:
        continue
    pkg = names.get(nid, nid)
    for feat in (node.get("features") or []):
        if feat in ("test-hooks", "update-test-hooks", "pool-trace"):
            hits.add(f"{pkg}:{feat}")
for h in sorted(hits):
    print(h)
'
  elif command -v node >/dev/null 2>&1 && node -e 'process.exit(0)' >/dev/null 2>&1; then
    node -e '
const fs = require("fs");
const m = JSON.parse(fs.readFileSync(0, "utf8"));
const ws = new Set(m.workspace_members || []);
if (ws.size === 0) {
  process.stderr.write("FAIL: cargo metadata returned 0 workspace_members\n");
  process.exit(1);
}
const names = Object.fromEntries((m.packages || []).map(p => [p.id, p.name]));
const nodes = (m.resolve && m.resolve.nodes) || [];
if (nodes.length === 0) {
  process.stderr.write("FAIL: cargo metadata returned no resolve.nodes\n");
  process.exit(1);
}
const hits = new Set();
for (const node of nodes) {
  if (!ws.has(node.id)) continue;
  const pkg = names[node.id] || node.id;
  for (const feat of (node.features || [])) {
    if (feat === "test-hooks" || feat === "update-test-hooks" || feat === "pool-trace") {
      hits.add(`${pkg}:${feat}`);
    }
  }
}
for (const h of [...hits].sort()) {
  process.stdout.write(h + "\n");
}
'
  else
    echo "FAIL: neither python3 nor node is available to parse cargo metadata JSON" >&2
    return 1
  fi
}

run_check_features() {
  local meta_out hits
  meta_out=$(cargo metadata --format-version 1 --locked)
  hits=$(printf '%s' "$meta_out" | extract_enabled_hook_features)
  if [ -n "$hits" ]; then
    echo "FAIL: default workspace resolution enables test hook features:"
    printf '%s\n' "$hits" | sed 's/^/  /'
    exit 1
  fi
  echo "default workspace features: none of test-hooks/update-test-hooks/pool-trace enabled"

  if [ "${NEKOTERM_SKIP_HOOKS_CONTROL:-0}" != 1 ]; then
    local upd_meta upd_hits th_meta th_hits
    upd_meta=$(cargo metadata --format-version 1 --locked --features nekoterm/update-test-hooks)
    upd_hits=$(printf '%s' "$upd_meta" | extract_enabled_hook_features)
    if ! printf '%s\n' "$upd_hits" | grep -qxF "nekoterm:update-test-hooks" \
      || ! printf '%s\n' "$upd_hits" | grep -qxF "nekoterm-core:update-test-hooks"; then
      echo "FAIL: control check (--features nekoterm/update-test-hooks) did not detect both nekoterm and nekoterm-core:"
      printf '%s\n' "$upd_hits" | sed 's/^/  /'
      exit 1
    fi
    echo "control (nekoterm/update-test-hooks): detected nekoterm + nekoterm-core"

    th_meta=$(cargo metadata --format-version 1 --locked --features nekoterm/test-hooks)
    th_hits=$(printf '%s' "$th_meta" | extract_enabled_hook_features)
    if ! printf '%s\n' "$th_hits" | grep -qxF "nekoterm:test-hooks"; then
      echo "FAIL: control check (--features nekoterm/test-hooks) did not detect nekoterm:test-hooks:"
      printf '%s\n' "$th_hits" | sed 's/^/  /'
      exit 1
    fi
    echo "control (nekoterm/test-hooks): detected nekoterm"

    local pt_meta pt_hits
    pt_meta=$(cargo metadata --format-version 1 --locked --features nekoterm-core/pool-trace)
    pt_hits=$(printf '%s' "$pt_meta" | extract_enabled_hook_features)
    if ! printf '%s\n' "$pt_hits" | grep -qxF "nekoterm-core:pool-trace"; then
      echo "FAIL: control check (--features nekoterm-core/pool-trace) did not detect nekoterm-core:pool-trace:"
      printf '%s\n' "$pt_hits" | sed 's/^/  /'
      exit 1
    fi
    echo "control (nekoterm-core/pool-trace): detected nekoterm-core"
  fi

  echo "OK: no test hooks enabled in default workspace features"
}

MODE=build
PROFILE_ARGS=(--release)
DIR=release
case "${1:-}" in
  "")
    [ "$#" -eq 0 ] || { usage; exit 2; }
    if [ -n "${NEKOTERM_TEST_PROFILE:-}" ]; then
      map_profile "$NEKOTERM_TEST_PROFILE"
    fi
    ;;
  --check-features)
    [ "$#" -eq 1 ] || { usage; exit 2; }
    MODE=features
    ;;
  --release)
    [ "$#" -eq 1 ] || { usage; exit 2; }
    PROFILE_ARGS=(--release)
    DIR=release
    ;;
  --debug)
    [ "$#" -eq 1 ] || { usage; exit 2; }
    PROFILE_ARGS=()
    DIR=debug
    ;;
  --profile)
    [ "$#" -eq 2 ] && [ -n "${2:-}" ] || { usage; exit 2; }
    map_profile "$2"
    ;;
  *)
    usage
    exit 2
    ;;
esac

if [ "$MODE" = "features" ]; then
  run_check_features
  exit 0
fi

cargo build "${PROFILE_ARGS[@]+"${PROFILE_ARGS[@]}"}" --workspace --all-targets
EXE=""; case "$(uname -s)" in MINGW*|MSYS*|CYGWIN*) EXE=".exe" ;; esac
BIN="${CARGO_TARGET_DIR:-$ROOT/target}/$DIR/nekoterm$EXE"
[ -x "$BIN" ] || { echo "FAIL: $BIN was not built"; exit 1; }
V=$("$BIN" --version 2>&1) || { echo "FAIL: $BIN --version failed: $V"; exit 1; }
echo "all-targets build: $V"
case "$V" in
  *"test hooks"*) echo "FAIL: the workspace build has the update test hooks ON"; exit 1 ;;
esac

# The pool trace (cargo feature `pool-trace`) names its output file in an environment variable: a
# normal binary must not contain that name.
if grep -aq 'NEKOTERM_POOL_TRACE' "$BIN"; then
  echo "FAIL: the workspace build contains the pool trace (NEKOTERM_POOL_TRACE)"
  exit 1
fi

if [ "${NEKOTERM_SKIP_HOOKS_CONTROL:-0}" != 1 ]; then
  HT="${NEKOTERM_HOOKS_TARGET:-$ROOT/target/update-hooks}"
  CARGO_TARGET_DIR="$HT" cargo build "${PROFILE_ARGS[@]+"${PROFILE_ARGS[@]}"}" -p nekoterm --features update-test-hooks
  C=$("$HT/$DIR/nekoterm$EXE" --version 2>&1)
  echo "feature build:    $C"
  case "$C" in
    *"test hooks"*) ;;
    *) echo "FAIL: the control build does not say 'test hooks': this check could not fail"; exit 1 ;;
  esac
fi
echo "OK: no test hooks in a normal build"
