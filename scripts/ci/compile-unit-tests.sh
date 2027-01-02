#!/usr/bin/env bash
# Compile non-Docker workspace unit and integration test binaries for CI `test` and `warm-test`,
# writing Cargo `--message-format=json` lines to the requested output path (or /dev/null if omitted).
#
# Skips:
#   - `nekoterm` integration tests (explicitly guarded to only `non_unicode_arg`, which runs in
#     `build` against the already-built GUI binary so `test` avoids compiling a duplicate
#     282 MiB `libnekoterm.rlib` + 176 MiB `nekoterm` binary; adding any other file under
#     `crates/nekoterm/tests/` fails loudly here so nothing is ever silently dropped);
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
    python3 "$ROOT/scripts/ci/lookup-test-bin.py" --render-errors "$tmp_err" || true
    rm -f "$tmp_err"
    return 1
  fi
  cat "$tmp_err" >> "$OUT"
  rm -f "$tmp_err"
}

# 1. All workspace library and binary unit-test targets (nekoterm [[bin]] has test = false).
run_cargo cargo test --profile "$PROFILE" --workspace --lib --bins

# Inspect workspace integration test targets once via cargo metadata so newly added integration
# tests in ANY crate are automatically compiled and never silently skipped.
meta_json=$(mktemp)
trap 'rm -f "$meta_json" ${TMP_OUT:+"$TMP_OUT"}' EXIT
cargo metadata --format-version 1 --no-deps > "$meta_json"

# Guard: crates/nekoterm/tests/ must only contain non_unicode_arg (covered in `build`).
python3 - "$meta_json" <<'PY'
import json, sys
with open(sys.argv[1], encoding="utf-8") as f:
    meta = json.load(f)
for p in meta["packages"]:
    if p["name"] == "nekoterm":
        tests = sorted(t["name"] for t in p["targets"] if "test" in t["kind"])
        unexpected = [t for t in tests if t != "non_unicode_arg"]
        if unexpected:
            sys.stderr.write(
                "FAIL: unexpected integration test(s) in crates/nekoterm/tests/: "
                + ", ".join(unexpected)
                + "\ncompile-unit-tests.sh skips nekoterm --tests; either move them to a unit/core test or compile them explicitly.\n"
            )
            sys.exit(1)
PY

# 2. All integration tests for every non-core, non-nekoterm workspace crate that has any.
other_pkgs=()
while IFS= read -r pkg; do
  [ -n "$pkg" ] || continue
  other_pkgs+=(-p "$pkg")
done < <(
  python3 - "$meta_json" <<'PY'
import json, sys
with open(sys.argv[1], encoding="utf-8") as f:
    meta = json.load(f)
for p in meta["packages"]:
    if p["name"] in ("nekoterm", "nekoterm-core"):
        continue
    if any("test" in t["kind"] for t in p["targets"]):
        print(p["name"])
PY
)
if [ "${#other_pkgs[@]}" -gt 0 ]; then
  run_cargo cargo test --profile "$PROFILE" "${other_pkgs[@]}" --tests
fi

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
  python3 - "$meta_json" <<'PY'
import json, sys
with open(sys.argv[1], encoding="utf-8") as f:
    meta = json.load(f)
for p in meta["packages"]:
    if p["name"] == "nekoterm-core":
        for t in p["targets"]:
            if "test" in t["kind"]:
                print(t["name"])
PY
)

if [ "${#core_test_args[@]}" -gt 0 ]; then
  # Keep default features enabled alongside CORE_FEATS to match step 1 (--workspace) exactly
  # so Cargo reuses libnekoterm_core.rlib with zero recompilation.
  run_cargo cargo test --profile "$PROFILE" -p nekoterm-core --features "$CORE_FEATS" "${core_test_args[@]}"
fi
