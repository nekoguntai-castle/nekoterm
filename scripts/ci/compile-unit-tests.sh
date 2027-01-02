#!/usr/bin/env bash
# Compile non-Docker workspace unit and integration test binaries for CI `test` and `warm-test`,
# writing Cargo `--message-format=json` lines to the requested output path (or /dev/null if omitted).
#
# Skips:
#   - `nekoterm` integration tests (`non_unicode_arg` runs in `build` against the GUI binary so
#     `test` avoids compiling a duplicate 282 MiB `libnekoterm.rlib` + 176 MiB `nekoterm` binary);
#   - Docker-only / benchmark `nekoterm-core` integration test binaries (compiled and run in `docker`).
#
# Usage: scripts/ci/compile-unit-tests.sh [artifacts.json]
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
cd "$ROOT"

OUT=${1:-}
PROFILE=${NEKOTERM_TEST_PROFILE:-ci-unit}
TMP_OUT=""
if [ -z "$OUT" ]; then
  TMP_OUT=$(mktemp)
  trap 'rm -f "$TMP_OUT"' EXIT
  OUT=$TMP_OUT
else
  : > "$OUT"
fi

run_cargo() {
  local tmp_err
  tmp_err=$(mktemp)
  if ! "$@" --no-run --message-format=json > "$tmp_err"; then
    python3 - "$tmp_err" <<'PY' || true
import json, sys
with open(sys.argv[1], encoding="utf-8", errors="replace") as f:
    for l in f:
        if l.startswith("{"):
            try:
                d = json.loads(l)
            except ValueError:
                continue
            if d.get("reason") == "compiler-message":
                m = d.get("message", {}).get("rendered")
                if m:
                    sys.stderr.write(m)
PY
    rm -f "$tmp_err"
    return 1
  fi
  cat "$tmp_err" >> "$OUT"
  rm -f "$tmp_err"
}

# 1. All workspace library and binary unit-test targets (nekoterm [[bin]] has test = false).
run_cargo cargo test --profile "$PROFILE" --workspace --lib --bins

# 2. All nekoterm-store integration tests (none require Docker).
run_cargo cargo test --profile "$PROFILE" -p nekoterm-store --tests

# 3. Dynamically discover all non-Docker nekoterm-core integration test targets so newly added
#    unit/integration tests are automatically included without compiling skipped Docker suites.
CORE_FEATS=$(bash "$ROOT/scripts/ci/core-features.sh")
docker_tests=$(
  {
    grep -rl 'fx!(' crates/nekoterm-core/tests/ 2>/dev/null \
      | sed -En 's|.*crates/nekoterm-core/tests/([^/.]+)(/.*\|\.rs)$|\1|p'
    printf '%s\n' telnet_docker inband_interop resilient_start mosh et update_flow update_fixture perf_benches
  } | LC_ALL=C sort -u
)

core_test_args=()
while IFS= read -r tname; do
  [ -n "$tname" ] || continue
  case "$tname" in
    *_bench | *_bench_*) continue ;;
  esac
  if printf '%s\n' "$docker_tests" | grep -qxF "$tname"; then
    continue
  fi
  core_test_args+=(--test "$tname")
done < <(
  cargo metadata --format-version 1 --no-deps | python3 -c '
import json, sys
for p in json.load(sys.stdin)["packages"]:
    if p["name"] == "nekoterm-core":
        for t in p["targets"]:
            if "test" in t["kind"]:
                print(t["name"])
'
)

if [ "${#core_test_args[@]}" -gt 0 ]; then
  # Keep default features enabled alongside CORE_FEATS to match step 1 (--workspace) exactly
  # so Cargo reuses libnekoterm_core.rlib with zero recompilation.
  run_cargo cargo test --profile "$PROFILE" -p nekoterm-core --features "$CORE_FEATS" "${core_test_args[@]}"
fi
