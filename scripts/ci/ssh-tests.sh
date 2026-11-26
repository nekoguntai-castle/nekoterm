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

# `--tests` also builds the telnet Docker tests (default features); they run for real in
# scripts/ci/telnet-tests.sh, which has the port forwarding they need.
export NEKOTERM_TELNET_TESTS=skip

set +e
cargo test --release -p nekoterm-core --features ssh --tests --no-fail-fast -- --nocapture 2>&1 | tee "$LOG"
status=${PIPESTATUS[0]}
set -e
[ "$status" -eq 0 ] || exit "$status"

if grep -E 'SKIPPED|^SKIP:' "$LOG"; then
  echo "ssh-tests: tests were skipped; the fixture must be available in CI" >&2
  exit 1
fi
# Guard against the SSH test binaries compiling to nothing (feature off, renamed).
ran=$(awk '/Running tests\/ssh_/ { ssh = 1; next } /Running / { ssh = 0 }
  ssh && /^test result: ok\./ { n += $4 } END { print n + 0 }' "$LOG")
if [ "$ran" -eq 0 ]; then
  echo "ssh-tests: no SSH integration test ran" >&2
  exit 1
fi
echo "ssh-tests: $ran SSH tests ran, none skipped"
