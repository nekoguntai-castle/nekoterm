#!/usr/bin/env bash
# Run the in-band transfer tests of nekoterm-core on a docker-socket runner:
#   * the unit tests of src/inband (protocol machines, detector, names, CRCs) and the trzsz
#     reference-tool checks that are `#[ignore]`d for plain `cargo test` because they need Docker;
#   * tests/inband_driver.rs and tests/inband_regress.rs (the driver against a scripted remote, no Docker),
#     tests/inband_sink.rs and tests/inband_sink2.rs (the filesystem sink) and tests/inband_fuzz.rs (every decoder against hostile input);
#   * tests/inband_random.rs (randomised pipe faults with a hash checker, no Docker);
#   * tests/inband_interop.rs against the real tools (lrzsz, trzsz) in a throwaway container
#     started by crates/nekoterm-core/tests/fixture/inband-fixture.sh, over a PTY and over SSH.
# Fails if the fixture cannot start, if any test is skipped (the tests skip, and pass, when
# NEKOTERM_INBAND_TESTS=skip; in CI that must be an error) or if no interop test ran at all.
#
# Same pattern as scripts/ci/telnet-tests.sh: the fixture runs with the docker-publish-all.sh
# wrapper as its runtime so its published port binds 0.0.0.0, we forward it to the job's own
# 127.0.0.1 with socat, and the tests call `inband-fixture.sh start` again, which finds the
# container running.
#
# Optional: INBAND_TEST_REPEAT=N runs the interop and random suites N more times and reports
# failures out of runs.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
# The fixture's container name must carry this run's id: without it two CI runs on one docker socket
# share a name, and one run's `stop` removes the other's container in the middle of its tests.
# shellcheck source=scripts/ci/fixture-id.sh
. "$ROOT/scripts/ci/fixture-id.sh"
FIXTURE=$ROOT/crates/nekoterm-core/tests/fixture/inband-fixture.sh
LOG=${INBAND_TEST_LOG:-$ROOT/target/inband-tests.log}

if [ ! -f "$FIXTURE" ]; then
  echo "inband-tests: $FIXTURE does not exist on this branch; nothing to run" >&2
  exit 0
fi

export NEKOTERM_FIXTURE_RUNTIME=$ROOT/scripts/ci/docker-publish-all.sh
mkdir -p "$ROOT/target"

stop() {
  bash "$FIXTURE" stop >/dev/null 2>&1 || true
  remove_fixture_volumes
}
trap stop EXIT
# A fixture left behind under the same name would be reused by `start` and might be unreachable
# from here. Always begin from nothing.
stop

env_out=$(bash "$FIXTURE" start) || { echo "inband-tests: fixture failed to start" >&2; exit 1; }
echo "$env_out" | grep -E '^(INBAND_SSH_PORT|INBAND_RUNTIME)'
ports=$(echo "$env_out" | sed -n 's/^INBAND_SSH_PORT=//p')
if [ -z "$ports" ]; then
  echo "inband-tests: the fixture did not report a port" >&2
  exit 1
fi
# shellcheck disable=SC2086
"$ROOT/scripts/ci/forward-ports.sh" $ports

# Without NEKOTERM_INBAND_TESTS=skip a missing fixture makes the tests fail instead of skip.
unset NEKOTERM_INBAND_TESTS

# Use --all-features so cargo reuses the single nekoterm-core build shared with ssh-tests.sh
# and telnet-tests.sh. Compile all targets up front (no-op when already pre-built by the job),
# then run five disjoint groups concurrently:
#   1. unit tests + trzsz reference tests (serialized on /tmp/* inside the container) + driver/sink/fuzz/random
#   2. inband_interop::xmodem_variants_download_and_upload_pty (sx/rx over PTY)
#   3. inband_interop::xmodem_variants_download_and_upload_ssh (sx/rx over SSH)
#   4. inband_interop::ymodem_batch_download_and_upload (sb/rb only, ~50 s)
#   5. remaining inband_interop tests in parallel (each test uses a unique work dir and cwd-scoped kills)
cargo test --release -p nekoterm-core --all-features \
  --lib \
  --test inband_suite --test inband_regress --test inband_interop \
  --no-run

WORK=$(mktemp -d)
cleanup_work() { rm -rf "$WORK"; stop; }
trap cleanup_work EXIT

: >"$LOG"
set +e
(
  cargo test --release -p nekoterm-core --all-features --lib inband --no-fail-fast -- --nocapture
  s1=$?
  cargo test --release -p nekoterm-core --all-features --lib inband::trzsz --no-fail-fast -- --ignored --nocapture --test-threads 1
  s2=$?
  cargo test --release -p nekoterm-core --all-features \
    --test inband_suite --test inband_regress --no-fail-fast -- --nocapture
  s3=$?
  [ "$s1" -eq 0 ] && [ "$s2" -eq 0 ] && [ "$s3" -eq 0 ]
) >"$WORK/1-core.log" 2>&1 &
pid1=$!

cargo test --release -p nekoterm-core --all-features --test inband_interop \
  --no-fail-fast -- xmodem_variants_download_and_upload_pty --exact --nocapture >"$WORK/2-xmodem-pty.log" 2>&1 &
pid2=$!

cargo test --release -p nekoterm-core --all-features --test inband_interop \
  --no-fail-fast -- xmodem_variants_download_and_upload_ssh --exact --nocapture >"$WORK/3-xmodem-ssh.log" 2>&1 &
pid3=$!

cargo test --release -p nekoterm-core --all-features --test inband_interop \
  --no-fail-fast -- ymodem_batch_download_and_upload --exact --nocapture >"$WORK/4-ymodem.log" 2>&1 &
pid4=$!

cargo test --release -p nekoterm-core --all-features --test inband_interop \
  --no-fail-fast -- --skip xmodem_variants_download_and_upload_pty --skip xmodem_variants_download_and_upload_ssh --skip ymodem_batch_download_and_upload --nocapture --test-threads 6 >"$WORK/5-interop.log" 2>&1 &
pid5=$!

wait "$pid1"; st1=$?
wait "$pid2"; st2=$?
wait "$pid3"; st3=$?
wait "$pid4"; st4=$?
wait "$pid5"; st5=$?
set -e

cat "$WORK/1-core.log" "$WORK/2-xmodem-pty.log" "$WORK/3-xmodem-ssh.log" "$WORK/4-ymodem.log" "$WORK/5-interop.log" | tee "$LOG"
status=0
for st in "$st1" "$st2" "$st3" "$st4" "$st5"; do
  [ "$st" -eq 0 ] || status="$st"
done
[ "$status" -eq 0 ] || exit "$status"
if grep -E 'test result: FAILED' "$LOG"; then
  echo "inband-tests: failures" >&2
  exit 1
fi

if grep -E 'SKIPPED|^SKIP[: (]' "$LOG"; then
  echo "inband-tests: tests were skipped; the fixture must be available in CI" >&2
  exit 1
fi
# Guard against the interop binary compiling to nothing (feature off, renamed, cfg'd out).
ran=$(awk '/Running tests\/inband_interop/ { t = 1; next } /Running / { t = 0 }
  t && /^test result: ok\./ { n += $4 } END { print n + 0 }' "$LOG")
if [ "$ran" -eq 0 ]; then
  echo "inband-tests: no in-band interop test ran" >&2
  exit 1
fi

repeat=${INBAND_TEST_REPEAT:-0}
failed=0
for i in $(seq 1 "$repeat"); do
  if ! cargo test --release -p nekoterm-core --all-features --test inband_interop --test inband_suite -- --test-threads 1 >"$ROOT/target/inband-repeat.log" 2>&1; then
    failed=$((failed + 1))
    echo "inband-tests: repeat $i failed" >&2
    grep -E '^test .*FAILED|panicked' "$ROOT/target/inband-repeat.log" | head -n 20 >&2
  fi
done
if [ "$repeat" -gt 0 ]; then
  echo "inband-tests: the interop and random suites failed $failed of $repeat repeats"
  [ "$failed" -eq 0 ] || exit 1
fi
echo "inband-tests: $ran in-band interop tests ran, none skipped"
