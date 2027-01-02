#!/usr/bin/env bash
# Run the Docker-backed telnet integration tests of nekoterm-core (tests/telnet_docker.rs,
# against busybox telnetd in a throwaway container started by
# crates/nekoterm-core/tests/fixture/telnet-fixture.sh) on a docker-socket runner.
# Fails if the fixture cannot start, if any test is skipped (the tests skip, and pass, when the
# fixture is unavailable; in CI that must be an error) or if no test ran at all.
#
# Same pattern as scripts/ci/ssh-tests.sh (see scripts/ci/docker-publish-all.sh):
#   1. the fixture runs with the docker-publish-all.sh wrapper as its runtime, so its published
#      port binds 0.0.0.0 on the host instead of the host's 127.0.0.1 (rootless podman: the job
#      container cannot reach the host's loopback; the image is built from the fixture's own
#      Dockerfile with `docker build`, no host bind mounts are used);
#   2. we start the fixture here, read the published port and forward it to the job's own
#      127.0.0.1 with socat;
#   3. the tests call `telnet-fixture.sh start` again, which finds the container running and
#      reuses it (same port).
#
# Optional: TELNET_TEST_REPEAT=N runs the 256-byte-values test N more times (flake hunting).
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
# shellcheck source=scripts/ci/fixture-id.sh
. "$ROOT/scripts/ci/fixture-id.sh"
FIXTURE=$ROOT/crates/nekoterm-core/tests/fixture/telnet-fixture.sh
LOG=${TELNET_TEST_LOG:-$ROOT/target/telnet-tests.log}

if [ ! -f "$FIXTURE" ]; then
  echo "telnet-tests: $FIXTURE does not exist on this branch; nothing to run" >&2
  exit 0
fi

export NEKOTERM_FIXTURE_RUNTIME=$ROOT/scripts/ci/docker-publish-all.sh
# Preserve digest-pinned pre-baked registry image when provided by CI; otherwise isolate per run.
export NEKOTERM_TELNET_IMAGE="${NEKOTERM_TELNET_IMAGE:-nekoterm-telnetd-fixture:${NEKOTERM_FIXTURE_ID:-ci}}"
mkdir -p "$ROOT/target"

stop() {
  bash "$FIXTURE" stop >/dev/null 2>&1 || true
  remove_fixture_volumes
  case "${NEKOTERM_TELNET_IMAGE:-}" in
    *@sha256:*) ;;
    ?*) docker rmi -f "$NEKOTERM_TELNET_IMAGE" >/dev/null 2>&1 || true ;;
  esac
}
trap stop EXIT
# A fixture left behind under the same name (an earlier attempt of this job, an interrupted job, or one started with another
# runtime whose port is published on the host's loopback only) would be reused by `start` and
# be unreachable from here. Always begin from nothing.
stop

env_out=$(bash "$FIXTURE" start) || { echo "telnet-tests: fixture failed to start" >&2; exit 1; }
echo "$env_out" | grep -E '^(TELNET_PORT|FIXTURE_RUNTIME)'
ports=$(echo "$env_out" | sed -n 's/^TELNET_PORT=//p')
if [ -z "$ports" ]; then
  echo "telnet-tests: the fixture did not report a port" >&2
  exit 1
fi
# shellcheck disable=SC2086
"$ROOT/scripts/ci/forward-ports.sh" $ports

# Without NEKOTERM_TELNET_TESTS=skip a missing fixture makes the tests fail instead of skip.
unset NEKOTERM_TELNET_TESTS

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

ARTIFACTS_JSON=${NEKOTERM_DOCKER_ARTIFACTS_JSON:-}
set +e
if [ -n "$ARTIFACTS_JSON" ] && [ -r "$ARTIFACTS_JSON" ]; then
  exe=$(python3 "$ROOT/scripts/ci/lookup-test-bin.py" "$ARTIFACTS_JSON" test telnet_docker)
  status=$?
  if [ "$status" -eq 0 ]; then
    (
      echo "     Running tests/telnet_docker ($exe)"
      cd "$ROOT/crates/nekoterm-core"
      export CARGO_MANIFEST_DIR="$ROOT/crates/nekoterm-core"
      export CARGO_PKG_NAME="nekoterm-core"
      "$exe" --nocapture --test-threads 4
    ) 2>&1 | tee "$LOG"
    status=${PIPESTATUS[0]}
  fi
else
  cargo test "${profile_args[@]}" -p nekoterm-core "${feature_args[@]}" --test telnet_docker --no-fail-fast -- --nocapture --test-threads 4 2>&1 | tee "$LOG"
  status=${PIPESTATUS[0]}
fi
set -e
[ "$status" -eq 0 ] || exit "$status"

if grep -E 'SKIPPED|^SKIP[: (]' "$LOG"; then
  echo "telnet-tests: tests were skipped; the fixture must be available in CI" >&2
  exit 1
fi
# Guard against the test binary compiling to nothing (feature off, renamed, cfg'd out).
ran=$(awk '/Running tests\/telnet_docker/ { t = 1; next } /Running / { t = 0 }
  t && /^test result: ok\./ { n += $4 } END { print n + 0 }' "$LOG")
if [ "$ran" -eq 0 ]; then
  echo "telnet-tests: no telnet integration test ran" >&2
  exit 1
fi

repeat=${TELNET_TEST_REPEAT:-0}
failed=0
for i in $(seq 1 "$repeat"); do
  if [ -n "$ARTIFACTS_JSON" ] && [ -r "$ARTIFACTS_JSON" ] && [ -n "${exe:-}" ]; then
    (cd "$ROOT/crates/nekoterm-core" && CARGO_MANIFEST_DIR="$ROOT/crates/nekoterm-core" CARGO_PKG_NAME="nekoterm-core" \
      "$exe" all_256_byte_values --test-threads 1) >"$ROOT/target/telnet-repeat.log" 2>&1
    rc=$?
  else
    cargo test "${profile_args[@]}" -p nekoterm-core "${feature_args[@]}" --test telnet_docker all_256_byte_values -- --test-threads 1 >"$ROOT/target/telnet-repeat.log" 2>&1
    rc=$?
  fi
  if [ "$rc" -ne 0 ]; then
    failed=$((failed + 1))
    echo "telnet-tests: repeat $i failed" >&2
    tail -n 20 "$ROOT/target/telnet-repeat.log" >&2
  fi
done
if [ "$repeat" -gt 0 ]; then
  echo "telnet-tests: all_256_byte_values failed $failed of $repeat repeats"
  [ "$failed" -eq 0 ] || exit 1
fi
echo "telnet-tests: $ran telnet tests ran, none skipped"
