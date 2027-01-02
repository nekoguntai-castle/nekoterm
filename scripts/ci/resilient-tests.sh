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
export NEKOTERM_RESILIENT_IMAGE="nekoterm-resilient-fixture:${NEKOTERM_FIXTURE_ID:-ci}"
mkdir -p "$ROOT/target"

stop() {
  bash "$FIXTURE" stop >/dev/null 2>&1 || true
  remove_fixture_volumes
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

set +e
cargo test "${profile_args[@]}" -p nekoterm-core --all-features --test resilient_start --test mosh --test et \
  --no-fail-fast -- --nocapture --test-threads 4 2>&1 | tee "$LOG"
status=${PIPESTATUS[0]}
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
