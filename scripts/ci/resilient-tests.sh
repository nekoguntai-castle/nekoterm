#!/usr/bin/env bash
# Run the Mosh and Eternal Terminal tests of nekoterm-core (tests/resilient_start.rs, tests/mosh.rs, tests/et.rs)
# against the resilient fixture on a docker-socket runner. Fails if the fixture cannot start, if a test is skipped or
# if no test ran. The same pattern as scripts/ci/telnet-tests.sh; the UDP range is forwarded by the fixture itself.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
# shellcheck source=scripts/ci/fixture-id.sh
. "$ROOT/scripts/ci/fixture-id.sh"
FIXTURE=$ROOT/crates/nekoterm-core/tests/fixture/resilient-fixture.sh
LOG=${RESILIENT_TEST_LOG:-$ROOT/target/resilient-tests.log}

export NEKOTERM_FIXTURE_RUNTIME=$ROOT/scripts/ci/docker-publish-all.sh
# Preserve digest-pinned pre-baked registry image when provided by CI.
export NEKOTERM_RESILIENT_IMAGE="${NEKOTERM_RESILIENT_IMAGE:-nekoterm-resilient-fixture:${NEKOTERM_FIXTURE_ID:-ci}}"
mkdir -p "$ROOT/target"

stop() {
  bash "$FIXTURE" stop >/dev/null 2>&1 || true
  remove_fixture_volumes
  case "${NEKOTERM_RESILIENT_IMAGE:-}" in
    *@sha256:*) ;;
    ?*) docker rmi -f "$NEKOTERM_RESILIENT_IMAGE" >/dev/null 2>&1 || true ;;
  esac
}
trap stop EXIT
stop

env_out=$(bash "$FIXTURE" start) || { echo "resilient-tests: fixture failed to start" >&2; exit 1; }
ports=$(echo "$env_out" | sed -n -e 's/^PORT_SSH=//p' -e 's/^PORT_ET=//p')
# shellcheck disable=SC2086
"$ROOT/scripts/ci/forward-ports.sh" $ports

# Without NEKOTERM_RESILIENT_TESTS=skip a missing fixture makes the tests fail instead of skip.
unset NEKOTERM_RESILIENT_TESTS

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
  (
    st=0
    cd "$ROOT/crates/nekoterm-core"
    export CARGO_MANIFEST_DIR="$ROOT/crates/nekoterm-core"
    export CARGO_PKG_NAME="nekoterm-core"
    for name in resilient_start mosh et; do
      exe=$(python3 "$ROOT/scripts/ci/lookup-test-bin.py" "$ARTIFACTS_JSON" test "$name") || { st=1; continue; }
      echo "     Running tests/$name ($exe)"
      "$exe" --nocapture --test-threads 4 || st=1
    done
    exit "$st"
  ) 2>&1 | tee "$LOG"
  status=${PIPESTATUS[0]}
else
  cargo test "${profile_args[@]}" -p nekoterm-core "${feature_args[@]}" --test resilient_start --test mosh --test et \
    --no-fail-fast -- --nocapture --test-threads 4 2>&1 | tee "$LOG"
  status=${PIPESTATUS[0]}
fi
set -e
[ "$status" -eq 0 ] || exit "$status"

if grep -E 'SKIPPED|^SKIP[: (]' "$LOG"; then
  echo "resilient-tests: tests were skipped; the fixture must be available in CI" >&2
  exit 1
fi
ran=$(awk '/^test result: ok\./ { n += $4 } END { print n + 0 }' "$LOG")
if [ "$ran" -eq 0 ]; then
  echo "resilient-tests: no test ran" >&2
  exit 1
fi
echo "resilient-tests: $ran tests ran, none skipped"
