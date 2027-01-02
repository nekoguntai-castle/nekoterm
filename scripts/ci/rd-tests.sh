#!/usr/bin/env bash
# Run the real-server remote desktop tests of nekoterm-core (tests/vnc_real.rs, tests/rdp_real.rs)
# against the remote-desktop fixture on a docker-socket runner. Fails if the
# fixture cannot start, if a test is skipped, or if no test ran.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
# shellcheck source=scripts/ci/fixture-id.sh
. "$ROOT/scripts/ci/fixture-id.sh"
FIXTURE=$ROOT/crates/nekoterm-core/tests/fixture/rd-fixture.sh
LOG=${RD_TEST_LOG:-$ROOT/target/rd-tests.log}

export NEKOTERM_FIXTURE_RUNTIME=$ROOT/scripts/ci/docker-publish-all.sh
export NEKOTERM_RD_IMAGE="nekoterm-rd-fixture:${NEKOTERM_FIXTURE_ID:-ci}"
mkdir -p "$ROOT/target"

stop() {
  bash "$FIXTURE" stop >/dev/null 2>&1 || true
  docker rmi -f "$NEKOTERM_RD_IMAGE" >/dev/null 2>&1 || true
  remove_fixture_volumes
}
trap stop EXIT
stop

env_out=$(bash "$FIXTURE" start) || { echo "rd-tests: fixture failed to start" >&2; exit 1; }
ports=$(echo "$env_out" | sed -n -e 's/^TIGERVNC_PORT=//p' -e 's/^X11VNC_PORT=//p' -e 's/^XRDP_PORT=//p' -e 's/^SHADOW_PORT=//p')
# shellcheck disable=SC2086
"$ROOT/scripts/ci/forward-ports.sh" $ports

# Without NEKOTERM_RD_TESTS=skip a missing fixture makes the tests fail instead of skip.
unset NEKOTERM_RD_TESTS

profile=${NEKOTERM_DOCKER_PROFILE:-release}
if [ "$profile" = "release" ]; then
  profile_args=(--release)
else
  profile_args=(--profile "$profile")
fi

set +e
cargo test "${profile_args[@]}" -p nekoterm-core --all-features --test vnc_real --test rdp_real \
  --no-fail-fast -- --nocapture --test-threads 4 2>&1 | tee "$LOG"
status=${PIPESTATUS[0]}
set -e
[ "$status" -eq 0 ] || exit "$status"

if grep -E 'SKIPPED|^SKIP[: (]' "$LOG"; then
  echo "rd-tests: tests were skipped; the fixture must be available in CI" >&2
  exit 1
fi
ran=$(awk '/^test result: ok\./ { n += $4 } END { print n + 0 }' "$LOG")
if [ "$ran" -eq 0 ]; then
  echo "rd-tests: no test ran" >&2
  exit 1
fi
echo "rd-tests: $ran tests ran, none skipped"
