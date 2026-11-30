#!/usr/bin/env bash
# Unit tests for scripts/ci/e2e-run.sh: E2E_JOBS validation, worker_fixture_id slot naming and
# truncation/hash preservation, and cleanup isolation between concurrent runs.
# Needs no Docker daemon (uses a logging stub `docker` on PATH).
set -uo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
E2E_RUN=$ROOT/scripts/ci/e2e-run.sh
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
fail=0

check() { # check <label> <expected> <actual>
  if [ "$2" = "$3" ]; then
    echo "ok   $1"
  else
    echo "FAIL $1: expected [$2], got [$3]"
    fail=1
  fi
}

wid() { # wid <base_fid> <slot>
  env -i PATH="$PATH" bash -c '. "'"$E2E_RUN"'"; worker_fixture_id "$1" "$2"' _ "$1" "$2"
}

idof() { # idof VAR=VAL ...
  env -i PATH="$PATH" "$@" bash -c '. "'"$ROOT"'/scripts/ci/fixture-id.sh"; printf %s "${NEKOTERM_FIXTURE_ID:-}"'
}

# 1. E2E_JOBS validation.
for bad_jobs in 0 -1 abc ""; do
  if [ "$bad_jobs" = "" ]; then
    # Empty E2E_JOBS falls back to 1 (valid), tested via `check`.
    E2E_JOBS="" bash "$E2E_RUN" check >/dev/null 2>&1
    check "empty E2E_JOBS defaults to 1" 0 $?
  else
    E2E_JOBS="$bad_jobs" bash "$E2E_RUN" check >/dev/null 2>&1
    check "invalid E2E_JOBS='$bad_jobs' exits 2" 2 $?
  fi
done

# 2. worker_fixture_id formatting, length bounds, hash preservation, and slot uniqueness.
check "empty base id slot 1" "e2e-s1" "$(wid "" 1)"
check "empty base id slot 10" "e2e-s10" "$(wid "" 10)"
check "no-hyphen base id slot 2" "localid-s2" "$(wid "localid" 2)"

no_hyphen_40="abcdefghijklmnopqrstuvwxyz0123456789abcd"
nh_w10=$(wid "$no_hyphen_40" 10)
[ "${#nh_w10}" -le 40 ]
check "40-char no-hyphen base id stays <= 40 chars (slot 10)" 0 $?

long1=$(idof GITHUB_RUN_ID=801 'GITHUB_JOB=integration-tests-with-a-very-long-name-linux-amd64' NEKOTERM_CI_MATRIX=ssh-1)
long2=$(idof GITHUB_RUN_ID=801 'GITHUB_JOB=integration-tests-with-a-very-long-name-linux-arm64' NEKOTERM_CI_MATRIX=ssh-1)
hash1=${long1##*-}
hash2=${long2##*-}
[ "${#long1}" -eq 40 ] && [ "$hash1" != "$hash2" ]
check "fixture-id produces 40-char colliding prefixes with distinct hashes" 0 $?

seen_ids=""
all_ok=0
for slot in $(seq 1 10); do
  w1=$(wid "$long1" "$slot")
  w2=$(wid "$long2" "$slot")
  if [ "${#w1}" -gt 40 ] || [ "${#w2}" -gt 40 ]; then
    echo "FAIL length > 40 at slot $slot: $w1 (${#w1}) / $w2 (${#w2})"
    all_ok=1
  fi
  if [ "${w1##*-}" != "$hash1" ] || [ "${w2##*-}" != "$hash2" ]; then
    echo "FAIL hash not preserved at slot $slot: $w1 / $w2"
    all_ok=1
  fi
  if [ "$w1" = "$w2" ]; then
    echo "FAIL colliding prefixes produced identical worker id at slot $slot: $w1"
    all_ok=1
  fi
  case "$seen_ids" in
    *"|$w1|"* | *"|$w2|"*)
      echo "FAIL duplicate worker id across slots: $w1 / $w2"
      all_ok=1
      ;;
  esac
  seen_ids="${seen_ids}|$w1|$w2|"
done
check "worker_fixture_id preserves hash, <= 40 chars, and distinct for slots 1..10 & colliding prefixes" 0 "$all_ok"

# 3. cleanup removes base + worker-slot containers/networks/volumes and leaves other runs untouched.
mkdir -p "$TMP/bin"
cat > "$TMP/bin/docker" <<'EOF'
#!/bin/sh
case "$1 ${2:-}" in
  "ps -a")
    printf '%s\n' \
      "nekoterm-fixture-${W1}-bastion" \
      "nekoterm-fixture-${W1}-inner" \
      "nekoterm-fixture-${W1}-bastion-mp" \
      "nekoterm-telnet-fixture-${W1}" \
      "nekoterm-fixture-${W2}-bastion" \
      "nekoterm-telnet-fixture-${W2}" \
      "nekoterm-fixture-${W10}-bastion" \
      "nekoterm-fixture-${OTHER_W1}-bastion" \
      "nekoterm-telnet-fixture-${OTHER_W1}" \
      "nekoterm-fixture-${OTHER_BASE}-bastion" \
      "nekoterm-fixture-ci-999-1-mssh-1-job-99999999-bastion" \
      "unrelated-container"
    exit 0
    ;;
  "network ls")
    printf '%s\n' \
      "nekoterm-fixture-${W1}-int" \
      "nekoterm-fixture-${W2}-int" \
      "nekoterm-fixture-${W10}-int" \
      "nekoterm-fixture-${OTHER_W1}-int" \
      "nekoterm-fixture-${OTHER_BASE}-int" \
      "bridge"
    exit 0
    ;;
  "volume ls")
    case " $* " in
      *" label=nekoterm-ci-run=${BASE_FID} "*)
        printf '%s\n' "nekoterm-ci-${BASE_FID}-0000000000000001"
        ;;
      *" label=nekoterm-ci=1 "*)
        printf '%s\n' \
          "nekoterm-ci-${W1}-1111111111111111" \
          "nekoterm-ci-${W2}-2222222222222222" \
          "nekoterm-ci-${W10}-aaaaaaaaaaaaaaaa" \
          "nekoterm-ci-${OTHER_W1}-3333333333333333" \
          "nekoterm-ci-${OTHER_BASE}-4444444444444444" \
          "other-unrelated-vol"
        ;;
    esac
    exit 0
    ;;
  "rm "* | "network rm" | "volume rm" | "rmi "*)
    echo "docker $*" >> "$STUB_LOG"
    exit 0
    ;;
  *)
    echo "docker $*" >> "$STUB_LOG"
    exit 0
    ;;
esac
EOF
chmod +x "$TMP/bin/docker"

w1=$(wid "$long1" 1)
w2=$(wid "$long1" 2)
w10=$(wid "$long1" 10)
other_w1=$(wid "$long2" 1)
STUB_LOG=$TMP/cleanup.log
: > "$STUB_LOG"

env -i PATH="$TMP/bin:$PATH" \
  STUB_LOG="$STUB_LOG" \
  BASE_FID="$long1" \
  W1="$w1" \
  W2="$w2" \
  W10="$w10" \
  OTHER_W1="$other_w1" \
  OTHER_BASE="$long2" \
  E2E_FIXTURES=1 \
  NEKOTERM_FIXTURE_ID="$long1" \
  NEKOTERM_FIXTURE_DIR="$TMP/ssh-fixture" \
  bash "$E2E_RUN" cleanup >/dev/null 2>&1
check "cleanup exits 0" 0 $?

# Expected removals (base + worker slots 1, 2, 10).
for expected_target in \
  "nekoterm-fixture-${long1}-bastion" \
  "nekoterm-fixture-${long1}-int" \
  "nekoterm-telnet-fixture-${long1}" \
  "nekoterm-ci-${long1}-0000000000000001" \
  "nekoterm-fixture-${w1}-bastion" \
  "nekoterm-fixture-${w1}-inner" \
  "nekoterm-fixture-${w1}-bastion-mp" \
  "nekoterm-telnet-fixture-${w1}" \
  "nekoterm-fixture-${w2}-bastion" \
  "nekoterm-telnet-fixture-${w2}" \
  "nekoterm-fixture-${w10}-bastion" \
  "nekoterm-fixture-${w1}-int" \
  "nekoterm-fixture-${w2}-int" \
  "nekoterm-fixture-${w10}-int" \
  "nekoterm-ci-${w1}-1111111111111111" \
  "nekoterm-ci-${w2}-2222222222222222" \
  "nekoterm-ci-${w10}-aaaaaaaaaaaaaaaa"
do
  grep -qF "$expected_target" "$STUB_LOG"
  check "cleanup removes $expected_target" 0 $?
done

# Other runs and unrelated resources must NEVER be touched (even with colliding 26-char prefix).
untouched_ok=0
for forbidden in \
  "$other_w1" \
  "$long2" \
  "ci-999-1-mssh-1-job-99999999" \
  "unrelated-container" \
  "bridge" \
  "other-unrelated-vol"
do
  if grep -qF "$forbidden" "$STUB_LOG"; then
    echo "FAIL cleanup touched forbidden target [$forbidden]"
    untouched_ok=1
  fi
done
check "cleanup leaves other runs and unrelated resources untouched" 0 "$untouched_ok"

# 4. cleanup also handles a no-hyphen manual NEKOTERM_FIXTURE_ID.
nh_base="localrun"
nh_w1=$(wid "$nh_base" 1)
nh_other=$(wid "localother" 1)
STUB_LOG2=$TMP/cleanup2.log
: > "$STUB_LOG2"

env -i PATH="$TMP/bin:$PATH" \
  STUB_LOG="$STUB_LOG2" \
  BASE_FID="$nh_base" \
  W1="$nh_w1" \
  W2="unused-w2" \
  W10="unused-w10" \
  OTHER_W1="$nh_other" \
  OTHER_BASE="localother" \
  E2E_FIXTURES=1 \
  NEKOTERM_FIXTURE_ID="$nh_base" \
  NEKOTERM_FIXTURE_DIR="$TMP/ssh-fixture2" \
  bash "$E2E_RUN" cleanup >/dev/null 2>&1
check "cleanup with no-hyphen id exits 0" 0 $?
grep -qF "nekoterm-fixture-${nh_w1}-bastion" "$STUB_LOG2"
check "cleanup with no-hyphen id removes worker container" 0 $?
if grep -qF "$nh_other" "$STUB_LOG2"; then
  echo "FAIL no-hyphen cleanup touched $nh_other"
  fail=1
else
  echo "ok   no-hyphen cleanup leaves other run untouched"
fi

# 5. cleanup with empty BASE_FID removes e2e-s* worker slots.
STUB_LOG3=$TMP/cleanup3.log
: > "$STUB_LOG3"
env -i PATH="$TMP/bin:$PATH" \
  STUB_LOG="$STUB_LOG3" \
  BASE_FID="" \
  W1="e2e-s1" \
  W2="e2e-s2" \
  W10="e2e-s10" \
  OTHER_W1="other-s1" \
  OTHER_BASE="other" \
  E2E_FIXTURES=1 \
  NEKOTERM_FIXTURE_DIR="$TMP/ssh-fixture3" \
  bash "$E2E_RUN" cleanup >/dev/null 2>&1
check "cleanup with empty BASE_FID exits 0" 0 $?
grep -qF "nekoterm-fixture-e2e-s1-bastion" "$STUB_LOG3"
check "empty BASE_FID cleanup removes e2e-s1 container" 0 $?
grep -qF "nekoterm-fixture-e2e-s1-int" "$STUB_LOG3"
check "empty BASE_FID cleanup removes e2e-s1 network" 0 $?
if grep -qF "nekoterm-fixture-other-s1" "$STUB_LOG3" || grep -qF "nekoterm-telnet-fixture-other-s1" "$STUB_LOG3"; then
  echo "FAIL empty BASE_FID cleanup touched other-s1 container/network"
  fail=1
else
  echo "ok   empty BASE_FID cleanup leaves other runs' containers and networks untouched"
fi

# 6. cleanup escapes regex metacharacters (e.g. dots) in manual NEKOTERM_FIXTURE_ID.
dot_base="run.1"
dot_w1=$(wid "$dot_base" 1)
dot_other=$(wid "runX1" 1)
STUB_LOG4=$TMP/cleanup4.log
: > "$STUB_LOG4"
env -i PATH="$TMP/bin:$PATH" \
  STUB_LOG="$STUB_LOG4" \
  BASE_FID="$dot_base" \
  W1="$dot_w1" \
  W2="unused-w2" \
  W10="unused-w10" \
  OTHER_W1="$dot_other" \
  OTHER_BASE="runX1" \
  E2E_FIXTURES=1 \
  NEKOTERM_FIXTURE_ID="$dot_base" \
  NEKOTERM_FIXTURE_DIR="$TMP/ssh-fixture4" \
  bash "$E2E_RUN" cleanup >/dev/null 2>&1
check "cleanup with dotted id exits 0" 0 $?
grep -qF "nekoterm-fixture-${dot_w1}-bastion" "$STUB_LOG4"
check "dotted id cleanup removes own worker container" 0 $?
if grep -qF "$dot_other" "$STUB_LOG4"; then
  echo "FAIL dotted id cleanup matched regex wildcard target $dot_other"
  fail=1
else
  echo "ok   dotted id cleanup escapes regex metacharacters"
fi

# 7. check_list() accepts dedicated run: step, rejects commented-out lines and reserved groups.
cp "$ROOT/scripts/ci/e2e-groups.txt" "$TMP/groups.txt"
cp "$ROOT/.forgejo/workflows/ci.yml" "$TMP/ci.yml"

E2E_GROUPS_FILE="$TMP/groups.txt" E2E_WORKFLOW="$TMP/ci.yml" bash "$E2E_RUN" check >/dev/null 2>&1
check "check_list accepts real ci.yml (dedicated e2e-gui run: step)" 0 $?

sed 's|run: scripts/ci/e2e-run.sh gui|# run: scripts/ci/e2e-run.sh gui|' "$TMP/ci.yml" > "$TMP/ci_commented.yml"
E2E_GROUPS_FILE="$TMP/groups.txt" E2E_WORKFLOW="$TMP/ci_commented.yml" bash "$E2E_RUN" check >/dev/null 2>&1
[ $? -ne 0 ]
check "check_list rejects commented-out e2e-run.sh gui line" 0 $?

awk '!/^gui[[:space:]]/{print; next} {sub(/^gui/, "check"); print}' "$TMP/groups.txt" > "$TMP/groups_check.txt"
E2E_GROUPS_FILE="$TMP/groups_check.txt" E2E_WORKFLOW="$TMP/ci.yml" bash "$E2E_RUN" check >/dev/null 2>&1
[ $? -ne 0 ]
check "check_list rejects reserved group 'check'" 0 $?

awk '!/^gui[[:space:]]/{print; next} {sub(/^gui/, "cleanup"); print}' "$TMP/groups.txt" > "$TMP/groups_cleanup.txt"
E2E_GROUPS_FILE="$TMP/groups_cleanup.txt" E2E_WORKFLOW="$TMP/ci.yml" bash "$E2E_RUN" check >/dev/null 2>&1
[ $? -ne 0 ]
check "check_list rejects reserved group 'cleanup'" 0 $?

exit $fail
