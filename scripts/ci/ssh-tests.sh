#!/usr/bin/env bash
# Run the SSH integration tests of nekoterm-core against the throwaway OpenSSH
# containers started by crates/nekoterm-core/tests/fixture/fixture.sh, on a
# docker-socket runner. Fails if the fixture cannot start or if any test prints
# SKIPPED (the tests skip, and pass, when the fixture is unavailable; in CI that
# must be an error).
#
# How the job reaches the containers (see scripts/ci/docker-publish-all.sh):
#   1. the fixture runs with the docker-publish-all.sh wrapper as its runtime so
#      its published ports bind 0.0.0.0 on the host instead of host 127.0.0.1;
#   2. we start the fixture here, read the published ports and forward each one
#      to the job's own 127.0.0.1 with socat, where the tests connect;
#   3. the tests call `fixture.sh start` again, which finds the containers
#      running and reuses them (same ports).
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
# shellcheck source=scripts/ci/fixture-id.sh
. "$ROOT/scripts/ci/fixture-id.sh"
FIXTURE=$ROOT/crates/nekoterm-core/tests/fixture/fixture.sh
LOG=${SSH_TEST_LOG:-$ROOT/target/ssh-tests.log}

if [ ! -f "$FIXTURE" ]; then
  echo "ssh-tests: $FIXTURE does not exist on this branch; nothing to run" >&2
  exit 0
fi

export NEKOTERM_FIXTURE_RUNTIME=$ROOT/scripts/ci/docker-publish-all.sh
export NEKOTERM_FIXTURE_DIR=${NEKOTERM_FIXTURE_DIR:-$ROOT/target/ssh-fixture}
if [[ "${NEKOTERM_FIXTURE_IMAGE:-}" == *@sha256:* ]]; then
  export NEKOTERM_FIXTURE_REUSE_IMAGE=1
fi
mkdir -p "$ROOT/target"

stop() {
  bash "$FIXTURE" stop >/dev/null 2>&1 || true
  remove_fixture_volumes
}
trap stop EXIT
# A fixture left behind under the same name (an earlier attempt of this job, an interrupted job, or one started with another
# runtime whose port is published on the host's loopback only) would be reused by `start` and
# be unreachable from here. Always begin from nothing.
stop

env_out=$(bash "$FIXTURE" start) || { echo "ssh-tests: fixture failed to start" >&2; exit 1; }
echo "$env_out" | grep -E '^(PORT_|FIXTURE_RUNTIME)'
ports=$(echo "$env_out" | sed -n 's/^PORT_[A-Z_0-9]*=//p')
"$ROOT/scripts/ci/forward-ports.sh" $ports

# Run every nekoterm-core integration test binary that uses the SSH Docker fixture (`fx!(`),
# excluding benchmarks and in-band tests (handled by inband-tests.sh). Non-fixture unit and
# integration tests already run in the `test` job. Using --all-features keeps one unified
# nekoterm-core build across ssh-tests.sh, telnet-tests.sh and inband-tests.sh.
test_names=()
test_args=()
while IFS= read -r name; do
  case "$name" in
    common | inband_* | et | mosh | resilient_* | perf_benches | *_bench | *_bench_*) continue ;;
  esac
  test_names+=("$name")
  test_args+=(--test "$name")
done < <(
  grep -rl 'fx!(' "$ROOT"/crates/nekoterm-core/tests/ \
    | sed -En 's|.*crates/nekoterm-core/tests/([^/.]+)(/.*\|\.rs)$|\1|p' \
    | LC_ALL=C sort -u
)

if [ "${#test_args[@]}" -eq 0 ]; then
  echo "ssh-tests: found no SSH fixture test targets" >&2
  exit 1
fi

profile=${NEKOTERM_DOCKER_PROFILE:-release}
if [ "$profile" = "release" ]; then
  profile_args=(--release)
else
  profile_args=(--profile "$profile")
fi

if [ -n "${NEKOTERM_DOCKER_FEATURES:-}" ]; then
  feature_args=(--no-default-features --features "$NEKOTERM_DOCKER_FEATURES")
else
  feature_args=(--all-features)
fi

WORK=$(mktemp -d)
cleanup_work() { rm -rf "$WORK"; stop; }
trap cleanup_work EXIT

ARTIFACTS_JSON=${NEKOTERM_DOCKER_ARTIFACTS_JSON:-}
if [ -z "$ARTIFACTS_JSON" ] || [ ! -r "$ARTIFACTS_JSON" ]; then
  ARTIFACTS_JSON=$WORK/artifacts.json
  # Pre-compile all SSH test binaries once, then run each binary concurrently in its own process
  # (their container files/markers are disjoint, and ssh_leaks checks process-local FDs/tasks).
  if ! cargo test "${profile_args[@]}" -p nekoterm-core "${feature_args[@]}" "${test_args[@]}" --no-run --message-format=json >"$ARTIFACTS_JSON"; then
    python3 "$ROOT/scripts/ci/lookup-test-bin.py" --render-errors "$ARTIFACTS_JSON" || true
    exit 1
  fi
fi

: >"$LOG"
pids=()
set +e
for name in "${test_names[@]}"; do
  # Cap per-binary concurrency so parallel binaries do not oversubscribe the
  # shared bastion/inner sshd daemons (direct binary execution avoids cargo target-lock contention).
  threads=2
  [ "$name" = "ssh_docker" ] && threads=3
  (
    exe=$(python3 "$ROOT/scripts/ci/lookup-test-bin.py" "$ARTIFACTS_JSON" test "$name") || exit 1
    echo "     Running tests/$name ($exe)"
    cd "$ROOT/crates/nekoterm-core"
    export CARGO_MANIFEST_DIR="$ROOT/crates/nekoterm-core"
    export CARGO_PKG_NAME="nekoterm-core"
    "$exe" --nocapture --test-threads "$threads"
  ) >"$WORK/$name.log" 2>&1 &
  pids+=($!)
done

status=0
for pid in "${pids[@]}"; do
  wait "$pid"
  st=$?
  [ "$st" -eq 0 ] || status="$st"
done
set -e

logs=()
for name in "${test_names[@]}"; do
  logs+=("$WORK/$name.log")
done
cat "${logs[@]}" | tee "$LOG"
[ "$status" -eq 0 ] || exit "$status"
if grep -E 'test result: FAILED' "$LOG"; then
  echo "ssh-tests: failures" >&2
  exit 1
fi

if grep -E 'SKIPPED|^SKIP:' "$LOG"; then
  echo "ssh-tests: tests were skipped; the fixture must be available in CI" >&2
  exit 1
fi
for name in "${test_names[@]}"; do
  b_ran=$(awk '/Running tests\/ssh_/ { ssh = 1; next } /Running / { ssh = 0 }
    ssh && /^test result: ok\./ { n += $4 } END { print n + 0 }' "$WORK/$name.log")
  if [ "$b_ran" -eq 0 ]; then
    echo "ssh-tests: no SSH integration test ran in $name" >&2
    exit 1
  fi
done
# Guard against the SSH test binaries compiling to nothing (feature off, renamed).
ran=$(awk '/Running tests\/ssh_/ { ssh = 1; next } /Running / { ssh = 0 }
  ssh && /^test result: ok\./ { n += $4 } END { print n + 0 }' "$LOG")
if [ "$ran" -eq 0 ]; then
  echo "ssh-tests: no SSH integration test ran" >&2
  exit 1
fi
echo "ssh-tests: $ran SSH tests ran, none skipped"
