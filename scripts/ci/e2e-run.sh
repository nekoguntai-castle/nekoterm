#!/usr/bin/env bash
# Run the end-to-end scripts (scripts/e2e*.sh) of one CI group and fail the job if any of them fails.
#
#   scripts/ci/e2e-run.sh GROUP      run every script listed for GROUP in scripts/ci/e2e-groups.txt
#   scripts/ci/e2e-run.sh check      only verify that the group list and scripts/e2e*.sh agree
#   scripts/ci/e2e-run.sh cleanup    remove this run's fixture containers and volumes
#
# The binary and the test binary must be built before (cargo build --release -p nekoterm and
# cargo test --release -p nekoterm --no-run), so no script's time goes into compiling.
#
# A script counts as passed only if ALL of these hold:
#   - it exits 0 within E2E_SCRIPT_TIMEOUT seconds (default 1500);
#   - it printed at least one passing check ("ok:" or "PASS" at the start of a line): a script that
#     prints nothing and exits 0 is a failure;
#   - it printed no line starting with FAIL;
#   - it printed no line starting with "skip" (a check that did not run must not look like a pass).
# Every script of the group runs even after one failed; the exit status is non-zero if any did.
#
# With E2E_FIXTURES=1 (docker-socket runners) the fixtures use scripts/ci/docker-publish-all.sh as
# their container runtime (ports on the host, forwarded to the job's 127.0.0.1) and carry the run's
# id (scripts/ci/fixture-id.sh; the workflow sets NEKOTERM_CI_MATRIX to the group so concurrent
# groups of one run differ). Before and after every script this run's fixtures are removed, also when
# the job fails or is interrupted. Output goes to target/e2e-out/<script>/ (screenshots, app.log)
# and target/e2e-out/<script>.log; files over 5 MB are deleted afterwards so the artifact stays small.
set -uo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
GROUPS_FILE=$ROOT/scripts/ci/e2e-groups.txt
WORKFLOW=$ROOT/.forgejo/workflows/ci.yml
OUTROOT=$ROOT/target/e2e-out
SSH_FIXTURE=$ROOT/crates/nekoterm-core/tests/fixture/fixture.sh
TELNET_FIXTURE=$ROOT/crates/nekoterm-core/tests/fixture/telnet-fixture.sh

# entries GROUP SCRIPT [REASON...] without comments and blank lines
entries() { sed -e 's/#.*//' -e '/^[[:space:]]*$/d' "$GROUPS_FILE"; }

check_list() {
  local bad=0 f n g s
  for f in "$ROOT"/scripts/e2e*.sh; do
    n=$(basename "$f")
    c=$(entries | awk -v n="$n" '$2 == n' | wc -l)
    if [ "$c" -ne 1 ]; then
      echo "e2e-run: $n is listed $c times in scripts/ci/e2e-groups.txt (add one line: '<group> $n', or 'excluded $n <reason>')" >&2
      bad=1
    fi
  done
  while read -r g s _; do
    [ -f "$ROOT/scripts/$s" ] || { echo "e2e-run: $s is listed but scripts/$s does not exist" >&2; bad=1; }
    if [ "$g" = excluded ]; then
      [ -n "$(entries | awk -v s="$s" '$2 == s && $1 == "excluded" && NF > 2')" ] || { echo "e2e-run: excluded $s needs a reason" >&2; bad=1; }
    elif ! grep -qE "^[[:space:]]*-[[:space:]]*\{[^}]*group:[[:space:]]*$g[,[:space:]}]" "$WORKFLOW"; then
      echo "e2e-run: group '$g' (for $s) is not in the e2e matrix of $WORKFLOW" >&2
      bad=1
    fi
  done < <(entries)
  return $bad
}

fixtures_stop() {
  [ "${E2E_FIXTURES:-0}" = 1 ] || return 0
  bash "$SSH_FIXTURE" stop >/dev/null 2>&1 || true
  bash "$TELNET_FIXTURE" stop >/dev/null 2>&1 || true
  remove_fixture_volumes
}

if [ "${E2E_FIXTURES:-0}" = 1 ]; then
  # shellcheck source=scripts/ci/fixture-id.sh
  . "$ROOT/scripts/ci/fixture-id.sh"
  export NEKOTERM_FIXTURE_RUNTIME=$ROOT/scripts/ci/docker-publish-all.sh
  # Groups on one container host build the fixture images at the same time: a tag per run keeps one
  # group's build (or removal) from touching the image another group is starting containers from.
  export NEKOTERM_FIXTURE_IMAGE="nekoterm-sshd-fixture:${NEKOTERM_FIXTURE_ID:-e2e}"
  export NEKOTERM_TELNET_IMAGE="nekoterm-telnetd-fixture:${NEKOTERM_FIXTURE_ID:-e2e}"
fi

case "${1:-}" in
  "") echo "usage: $0 GROUP|check|cleanup" >&2; exit 2 ;;
  check) check_list && echo "e2e-run: scripts/e2e*.sh and e2e-groups.txt agree"; exit $? ;;
  cleanup)
    fixtures_stop
    if [ "${E2E_FIXTURES:-0}" = 1 ]; then
      docker rmi -f "$NEKOTERM_FIXTURE_IMAGE" "$NEKOTERM_TELNET_IMAGE" >/dev/null 2>&1 || true
    fi
    exit 0 ;;
esac

GROUP=$1
check_list || exit 1
scripts=$(entries | awk -v g="$GROUP" '$1 == g { print $2 }')
[ -n "$scripts" ] || { echo "e2e-run: no script in group '$GROUP'" >&2; exit 1; }

# A short prefix in front of every line would hide the script's own output; keep it plain.
export DBUS_SESSION_BUS_ADDRESS=${DBUS_SESSION_BUS_ADDRESS:-unix:path=/nonexistent}
export VK_ICD_FILENAMES=${VK_ICD_FILENAMES:-$(ls /usr/share/vulkan/icd.d/lvp_icd*.json 2>/dev/null | head -1)}
[ -x "$ROOT/target/release/nekoterm" ] || { echo "e2e-run: target/release/nekoterm is not built" >&2; exit 1; }
# The binary must be the normal build: the update test hooks (a local server, an extra trusted key) must never
# be in what the scripts run (scripts/ci/check-no-test-hooks.sh is the gate for that).
case "$("$ROOT/target/release/nekoterm" --version 2>&1)" in
  *"test hooks"*) echo "e2e-run: target/release/nekoterm says it has the update test hooks; refusing to run" >&2; exit 1 ;;
esac

trap fixtures_stop EXIT
# Output of an earlier run (a restored cache) must not be mixed with this one.
rm -rf "$OUTROOT"
mkdir -p "$OUTROOT"
# Group time budget: no script is started after this many seconds (the job limit is 45 minutes, of which a
# cold build takes part). Scripts left over are listed as "not run" and count as a failure.
BUDGET=${E2E_GROUP_BUDGET:-1620}
T_START=$(date +%s)
summary=()
failed=0
for s in $scripts; do
  if [ $(($(date +%s) - T_START)) -ge "$BUDGET" ]; then
    failed=1
    summary+=("NOT RUN $s: the group's ${BUDGET}s budget was used up")
    continue
  fi
  name=${s%.sh}
  out=$OUTROOT/$name
  log=$OUTROOT/$name.log
  rm -rf "$out"
  fixtures_stop
  echo "::group::$s"
  echo "e2e-run: $s starts at $(date -u +%H:%M:%S)"
  t0=$(date +%s)
  timeout -k 30 "${E2E_SCRIPT_TIMEOUT:-1500}" bash "$ROOT/scripts/$s" "$out" 2>&1 | tee "$log"
  status=${PIPESTATUS[0]}
  secs=$(($(date +%s) - t0))
  echo "::endgroup::"
  fixtures_stop
  checks=$(grep -cE '^(ok:|PASS)' "$log")
  nfail=$(grep -cE '^FAIL' "$log")
  nskip=$(grep -cE '^skip' "$log")
  why=""
  [ "$status" -eq 0 ] || why="exit status $status"
  [ "$checks" -gt 0 ] || why="${why:+$why, }reported no checks"
  [ "$nfail" -eq 0 ] || why="${why:+$why, }$nfail FAIL line(s)"
  [ "$nskip" -eq 0 ] || why="${why:+$why, }$nskip skipped check(s)"
  if [ -n "$why" ]; then
    failed=1
    summary+=("FAILED  $s: $why ($checks ok, ${secs}s)")
    echo "e2e-run: FAILED $s: $why"
    grep -E '^(FAIL|skip)' "$log" | head -20
  else
    summary+=("passed  $s: $checks checks, ${secs}s")
  fi
  # The 300 MB download of e2e-sftp-browser and the like are not worth uploading.
  find "$out" -type f -size +5M -delete 2>/dev/null
  # Sockets, fifos and devices (X11 sockets, ssh agent sockets) cannot be uploaded as artifacts.
  find "$out" \( -type s -o -type p -o -type b -o -type c \) -delete 2>/dev/null
done

echo
echo "e2e-run: group $GROUP"
printf '  %s\n' "${summary[@]}"
exit $failed
