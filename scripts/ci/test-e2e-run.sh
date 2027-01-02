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
      "nekoterm-rd-fixture-${W1}" \
      "nekoterm-fixture-${W2}-bastion" \
      "nekoterm-telnet-fixture-${W2}" \
      "nekoterm-fixture-${W10}-bastion" \
      "nekoterm-fixture-${OTHER_W1}-bastion" \
      "nekoterm-telnet-fixture-${OTHER_W1}" \
      "nekoterm-rd-fixture-${OTHER_W1}" \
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
  "nekoterm-rd-fixture-${long1}" \
  "nekoterm-ci-${long1}-0000000000000001" \
  "nekoterm-fixture-${w1}-bastion" \
  "nekoterm-fixture-${w1}-inner" \
  "nekoterm-fixture-${w1}-bastion-mp" \
  "nekoterm-telnet-fixture-${w1}" \
  "nekoterm-rd-fixture-${w1}" \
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

# 8. NEKOTERM_FIXTURE_MODERN_ONLY=1 in fixture.sh generates minimal keys/config and skips inner/mp/extra ports.
SSH_FIXTURE=$ROOT/crates/nekoterm-core/tests/fixture/fixture.sh
mkdir -p "$TMP/mod-bin"
MOD_DIR=$TMP/mod-fixture
MOD_RT_LOG=$TMP/mod-rt.log
MOD_KG_LOG=$TMP/mod-kg.log
: > "$MOD_RT_LOG"
: > "$MOD_KG_LOG"

cat > "$TMP/mod-bin/ssh-keygen" <<'EOF'
#!/bin/sh
echo "ssh-keygen $*" >> "$MOD_KG_LOG"
out="" sign="" last=""
while [ $# -gt 0 ]; do
  case "$1" in
    -f) out=$2; shift 2 ;;
    -s) sign=$2; shift 2 ;;
    *) last=$1; shift ;;
  esac
done
if [ -n "$sign" ] && [ -n "$last" ]; then
  printf 'CERT %s\n' "$last" > "${last%.pub}-cert.pub"
  exit 0
fi
[ -n "$out" ] || exit 1
printf 'PRIVATE %s\n' "$out" > "$out"
printf 'ssh-ed25519 AAAA %s\n' "$out" > "${out}.pub"
EOF
chmod +x "$TMP/mod-bin/ssh-keygen"

cat > "$TMP/mod-bin/fake-rt" <<'EOF'
#!/bin/sh
echo "rt $*" >> "$MOD_RT_LOG"
case "$1" in
  image) exit 0 ;;
  inspect) exit 1 ;;
  port)
    [ "$3" = "2201/tcp" ] && { echo "127.0.0.1:32201"; exit 0; }
    exit 1
    ;;
  exec)
    echo "deadbeef"
    exit 0
    ;;
  *) exit 0 ;;
esac
EOF
chmod +x "$TMP/mod-bin/fake-rt"

env -i PATH="$TMP/mod-bin:$PATH" \
  MOD_RT_LOG="$MOD_RT_LOG" \
  MOD_KG_LOG="$MOD_KG_LOG" \
  NEKOTERM_FIXTURE_MODERN_ONLY=1 \
  NEKOTERM_FIXTURE_REUSE_IMAGE=1 \
  NEKOTERM_FIXTURE_ID=modtest \
  NEKOTERM_FIXTURE_DIR="$MOD_DIR" \
  NEKOTERM_FIXTURE_RUNTIME="$TMP/mod-bin/fake-rt" \
  bash -c '. "'"$SSH_FIXTURE"'"; start_containers'
check "NEKOTERM_FIXTURE_MODERN_ONLY=1 start_containers exits 0" 0 $?

[ -f "$MOD_DIR/keys/id_ed25519" ] && [ -f "$MOD_DIR/bastion/hostkeys/ssh_host_ed25519_key" ] && [ -f "$MOD_DIR/bastion/sshd_2201.conf" ] && [ -f "$MOD_DIR/bastion/authorized_keys" ]
check "modern-only creates ed25519 client/host keys, authorized_keys, and sshd_2201.conf" 0 $?

[ ! -e "$MOD_DIR/keys/id_rsa" ] && [ ! -e "$MOD_DIR/keys/id_ecdsa" ] && [ ! -e "$MOD_DIR/keys/ca" ] \
  && [ ! -e "$MOD_DIR/bastion/ca.pub" ] && [ ! -e "$MOD_DIR/bastion/sshd_2202.conf" ] \
  && [ ! -e "$MOD_DIR/bastion/sshd_2204.conf" ] && [ ! -d "$MOD_DIR/inner" ] && [ ! -d "$MOD_DIR/mp" ]
check "modern-only omits RSA/ECDSA/CA/extra sshd confs/inner/mp dirs" 0 $?

check "modern-only invokes ssh-keygen exactly twice" "2" "$(wc -l < "$MOD_KG_LOG" | tr -d ' ')"
if grep -qE -- '-t (rsa|ecdsa)' "$MOD_KG_LOG"; then
  echo "FAIL modern-only invoked rsa/ecdsa keygen"
  fail=1
else
  echo "ok   modern-only skips rsa and ecdsa keygens"
fi

grep -q '^HostKey /etc/fixture-ssh/ssh_host_ed25519_key$' "$MOD_DIR/bastion/sshd_2201.conf" \
  && ! grep -qE 'ssh_host_rsa_key|ssh_host_ecdsa_key|TrustedUserCAKeys' "$MOD_DIR/bastion/sshd_2201.conf"
check "modern-only sshd_2201.conf references only ed25519 hostkey and omits TrustedUserCAKeys" 0 $?

grep -q -- '-p 127.0.0.1::2201 ' "$MOD_RT_LOG" \
  && ! grep -qE '127\.0\.0\.1::220[2-5]|network create|network connect|modtest-inner|modtest-bastion-mp' "$MOD_RT_LOG"
check "modern-only runs only bastion on 2201 without inner, bastion-mp, or internal network" 0 $?

MOD_ENV=$(env -i PATH="$TMP/mod-bin:$PATH" \
  MOD_RT_LOG="$MOD_RT_LOG" \
  NEKOTERM_FIXTURE_MODERN_ONLY=1 \
  NEKOTERM_FIXTURE_ID=modtest \
  NEKOTERM_FIXTURE_DIR="$MOD_DIR" \
  NEKOTERM_FIXTURE_RUNTIME="$TMP/mod-bin/fake-rt" \
  bash "$SSH_FIXTURE" env)
check "modern-only env exits 0" 0 $?
printf '%s\n' "$MOD_ENV" | grep -qx 'PORT_MODERN=32201' \
  && printf '%s\n' "$MOD_ENV" | grep -qx 'BASTION_CONTAINER=nekoterm-fixture-modtest-bastion' \
  && printf '%s\n' "$MOD_ENV" | grep -qx 'INNER_CONTAINER=' \
  && printf '%s\n' "$MOD_ENV" | grep -qx 'MP_CONTAINER=' \
  && printf '%s\n' "$MOD_ENV" | grep -qx 'PORT_LEGACY=' \
  && printf '%s\n' "$MOD_ENV" | grep -qx 'PORT_PK_KBD=' \
  && printf '%s\n' "$MOD_ENV" | grep -qx 'PORT_KBD=' \
  && printf '%s\n' "$MOD_ENV" | grep -qx 'PORT_CERT=' \
  && printf '%s\n' "$MOD_ENV" | grep -qx 'PORT_KBD_MULTI='
check "modern-only env prints PORT_MODERN and empty values for skipped ports/containers" 0 $?

env -i PATH="$TMP/mod-bin:$PATH" \
  MOD_RT_LOG="$MOD_RT_LOG" \
  NEKOTERM_FIXTURE_MODERN_ONLY=1 \
  NEKOTERM_FIXTURE_ID=modtest \
  NEKOTERM_FIXTURE_DIR="$MOD_DIR" \
  NEKOTERM_FIXTURE_RUNTIME="$TMP/mod-bin/fake-rt" \
  bash "$SSH_FIXTURE" stop
check "modern-only stop exits 0" 0 $?
[ ! -d "$MOD_DIR" ]
check "modern-only stop removes fixture dir" 0 $?

# 8b. Mode transitions in fixture.sh: modern -> full recreates bastion in full mode;
#     full -> modern reuses the running full bastion without clobbering $DIR/bastion.
STATE_DIR=$TMP/mod-state
TRANS_DIR=$TMP/mod-trans
TRANS_RT_LOG=$TMP/mod-trans-rt.log
TRANS_KG_LOG=$TMP/mod-trans-kg.log
mkdir -p "$STATE_DIR"
: > "$TRANS_RT_LOG"
: > "$TRANS_KG_LOG"

cat > "$TMP/mod-bin/stateful-rt" <<'EOF'
#!/bin/sh
echo "rt $*" >> "$TRANS_RT_LOG"
cmd=$1
shift
case "$cmd" in
  image) exit 0 ;;
  network)
    sub=$1; shift
    if [ "$sub" = "inspect" ]; then
      [ -f "$STATE_DIR/net.$1" ] && exit 0 || exit 1
    elif [ "$sub" = "create" ]; then
      # last arg is network name
      for last in "$@"; do :; done
      : > "$STATE_DIR/net.$last"
      exit 0
    elif [ "$sub" = "rm" ]; then
      for a in "$@"; do rm -f "$STATE_DIR/net.$a"; done
      exit 0
    fi
    exit 0
    ;;
  inspect)
    fmt=""
    if [ "$1" = "-f" ]; then fmt=$2; shift 2; fi
    name=$1
    [ -f "$STATE_DIR/ctr.$name" ] || exit 1
    case "$fmt" in
      *State.Running*) echo "true" ;;
      *nekoterm-fixture-mode*) cat "$STATE_DIR/ctr.$name" ;;
    esac
    exit 0
    ;;
  run)
    name="" mode=""
    while [ $# -gt 0 ]; do
      case "$1" in
        --name) name=$2; shift 2 ;;
        --label)
          case "$2" in
            nekoterm-fixture-mode=*) mode=${2#nekoterm-fixture-mode=} ;;
          esac
          shift 2
          ;;
        *) shift ;;
      esac
    done
    [ -n "$name" ] && printf '%s\n' "$mode" > "$STATE_DIR/ctr.$name"
    exit 0
    ;;
  rm)
    for a in "$@"; do
      case "$a" in
        -*) ;;
        *) rm -f "$STATE_DIR/ctr.$a" ;;
      esac
    done
    exit 0
    ;;
  *) exit 0 ;;
esac
EOF
chmod +x "$TMP/mod-bin/stateful-rt"

# Step A: start in modern-only mode -> labels bastion as modern.
env -i PATH="$TMP/mod-bin:$PATH" \
  STATE_DIR="$STATE_DIR" \
  TRANS_RT_LOG="$TRANS_RT_LOG" \
  MOD_KG_LOG="$TRANS_KG_LOG" \
  NEKOTERM_FIXTURE_MODERN_ONLY=1 \
  NEKOTERM_FIXTURE_REUSE_IMAGE=1 \
  NEKOTERM_FIXTURE_ID=transtest \
  NEKOTERM_FIXTURE_DIR="$TRANS_DIR" \
  NEKOTERM_FIXTURE_RUNTIME="$TMP/mod-bin/stateful-rt" \
  bash -c '. "'"$SSH_FIXTURE"'"; start_containers'
check "mode transition A: modern-only start_containers exits 0" 0 $?
check "mode transition A: bastion labeled modern" "modern" "$(cat "$STATE_DIR/ctr.nekoterm-fixture-transtest-bastion")"

# Step B: upgrade modern -> full on the same fixture id -> must remove modern bastion and recreate in full mode.
: > "$TRANS_RT_LOG"
env -i PATH="$TMP/mod-bin:$PATH" \
  STATE_DIR="$STATE_DIR" \
  TRANS_RT_LOG="$TRANS_RT_LOG" \
  MOD_KG_LOG="$TRANS_KG_LOG" \
  NEKOTERM_FIXTURE_MODERN_ONLY=0 \
  NEKOTERM_FIXTURE_REUSE_IMAGE=1 \
  NEKOTERM_FIXTURE_ID=transtest \
  NEKOTERM_FIXTURE_DIR="$TRANS_DIR" \
  NEKOTERM_FIXTURE_RUNTIME="$TMP/mod-bin/stateful-rt" \
  bash -c '. "'"$SSH_FIXTURE"'"; start_containers'
check "mode transition B (modern -> full): start_containers exits 0" 0 $?
check "mode transition B (modern -> full): bastion recreated with mode=full" "full" "$(cat "$STATE_DIR/ctr.nekoterm-fixture-transtest-bastion")"
grep -q 'rt rm -f nekoterm-fixture-transtest-bastion' "$TRANS_RT_LOG" \
  && grep -q -- '--label nekoterm-fixture-mode=full' "$TRANS_RT_LOG" \
  && grep -q -- '-p 127.0.0.1::2202' "$TRANS_RT_LOG" \
  && grep -q 'rt network connect --alias bastion nekoterm-fixture-transtest-int nekoterm-fixture-transtest-bastion' "$TRANS_RT_LOG" \
  && [ -f "$STATE_DIR/ctr.nekoterm-fixture-transtest-inner" ] \
  && [ -f "$STATE_DIR/ctr.nekoterm-fixture-transtest-bastion-mp" ]
check "mode transition B (modern -> full): recreated bastion with 2201..2205, NET_INT, inner, and bastion-mp" 0 $?

# Step C: full -> modern on the same fixture id -> must reuse running full bastion and NOT clobber $DIR/bastion.
: > "$TRANS_RT_LOG"
: > "$TRANS_KG_LOG"
env -i PATH="$TMP/mod-bin:$PATH" \
  STATE_DIR="$STATE_DIR" \
  TRANS_RT_LOG="$TRANS_RT_LOG" \
  MOD_KG_LOG="$TRANS_KG_LOG" \
  NEKOTERM_FIXTURE_MODERN_ONLY=1 \
  NEKOTERM_FIXTURE_REUSE_IMAGE=1 \
  NEKOTERM_FIXTURE_ID=transtest \
  NEKOTERM_FIXTURE_DIR="$TRANS_DIR" \
  NEKOTERM_FIXTURE_RUNTIME="$TMP/mod-bin/stateful-rt" \
  bash -c '. "'"$SSH_FIXTURE"'"; start_containers'
check "mode transition C (full -> modern): start_containers exits 0" 0 $?
! grep -qE '^rt (rm|run|build) ' "$TRANS_RT_LOG"
check "mode transition C (full -> modern): reuses running full bastion without rm/run/build" 0 $?
[ ! -s "$TRANS_KG_LOG" ] \
  && [ -f "$TRANS_DIR/bastion/sshd_2202.conf" ] \
  && [ -f "$TRANS_DIR/bastion/ca.pub" ] \
  && [ "$(cat "$STATE_DIR/ctr.nekoterm-fixture-transtest-bastion")" = "full" ]
check "mode transition C (full -> modern): does not clobber bastion configs/ca.pub or mode label" 0 $?

# 9. evaluate_script(): deferred .xwd -> .png conversion on failure, .xwd deletion on pass.
mkdir -p "$TMP/py-bin" "$TMP/eval-fail" "$TMP/eval-pass"
PY_LOG=$TMP/py-batch.log
: > "$PY_LOG"
cat > "$TMP/py-bin/python3" <<'EOF'
#!/bin/sh
echo "python3 $*" >> "$PY_LOG"
if [ "${2:-}" = "--batch" ] && [ -d "${3:-}" ]; then
  for f in "$3"/*.xwd; do
    [ -e "$f" ] || continue
    printf 'PNG-DATA' > "${f%.xwd}.png"
    rm -f "$f"
  done
fi
exit 0
EOF
chmod +x "$TMP/py-bin/python3"

# Failing script with deferred .xwd: must invoke xwd2png.py --batch and produce .png.
printf 'ok: one\nFAIL: boom\n' > "$TMP/eval-fail.log"
printf 'FAKE-XWD' > "$TMP/eval-fail/01-shot.xwd"
env -i PATH="$TMP/py-bin:$PATH" PY_LOG="$PY_LOG" \
  bash -c '. "'"$E2E_RUN"'"; evaluate_script e2e-demo.sh "'"$TMP/eval-fail"'" "'"$TMP/eval-fail.log"'" 1 3 "'"$TMP/eval-fail.res"'"'
check "evaluate_script (failed) exits 0" 0 $?
grep -q -- "xwd2png.py --batch $TMP/eval-fail" "$PY_LOG"
check "evaluate_script (failed) invokes xwd2png.py --batch on output dir" 0 $?
[ -f "$TMP/eval-fail/01-shot.png" ] && [ ! -e "$TMP/eval-fail/01-shot.xwd" ]
check "evaluate_script (failed) converts deferred .xwd to .png and removes .xwd" 0 $?
check "evaluate_script (failed) records script_failed=1" "1" "$(sed -n 1p "$TMP/eval-fail.res")"

# Passing script with deferred .xwd: must NOT invoke python3 and must delete .xwd.
: > "$PY_LOG"
printf 'ok: one\n' > "$TMP/eval-pass.log"
printf 'FAKE-XWD' > "$TMP/eval-pass/01-shot.xwd"
printf 'KEEP-PNG' > "$TMP/eval-pass/02-asserted.png"
env -i PATH="$TMP/py-bin:$PATH" PY_LOG="$PY_LOG" \
  bash -c '. "'"$E2E_RUN"'"; evaluate_script e2e-demo.sh "'"$TMP/eval-pass"'" "'"$TMP/eval-pass.log"'" 0 2 "'"$TMP/eval-pass.res"'"'
check "evaluate_script (passed) exits 0" 0 $?
[ ! -s "$PY_LOG" ]
check "evaluate_script (passed) skips xwd2png.py --batch completely" 0 $?
[ ! -e "$TMP/eval-pass/01-shot.xwd" ] && [ ! -e "$TMP/eval-pass/01-shot.png" ] && [ -f "$TMP/eval-pass/02-asserted.png" ]
check "evaluate_script (passed) deletes deferred .xwd without touching asserted .png" 0 $?
check "evaluate_script (passed) records script_failed=0" "0" "$(sed -n 1p "$TMP/eval-pass.res")"

# 10. LP_NUM_THREADS default and override in configure_e2e_env().
FAKE_ROOT=$TMP/fake-root
mkdir -p "$FAKE_ROOT/target/release" "$FAKE_ROOT/target/update-hooks/release" "$FAKE_ROOT/scripts/ci"
cp "$ROOT/scripts/ci/e2e-groups.txt" "$FAKE_ROOT/scripts/ci/e2e-groups.txt"
lp_default=$(env -i PATH="$PATH" bash -c '. "'"$E2E_RUN"'"; ROOT="'"$FAKE_ROOT"'"; configure_e2e_env; printf %s "$LP_NUM_THREADS"')
check "configure_e2e_env sets default LP_NUM_THREADS=2" "2" "$lp_default"
lp_override=$(env -i PATH="$PATH" LP_NUM_THREADS=4 bash -c '. "'"$E2E_RUN"'"; ROOT="'"$FAKE_ROOT"'"; configure_e2e_env; printf %s "$LP_NUM_THREADS"')
check "configure_e2e_env preserves explicit LP_NUM_THREADS" "4" "$lp_override"

# 11. NEKOTERM_UPDATE_FIXTURE_BIN detection prefers target/release over target/update-hooks/release.
cat > "$FAKE_ROOT/target/update-hooks/release/nekoterm-update-fixture" <<'EOF'
#!/bin/sh
exit 0
EOF
chmod +x "$FAKE_ROOT/target/update-hooks/release/nekoterm-update-fixture"
fix_fallback=$(env -i PATH="$PATH" bash -c '. "'"$E2E_RUN"'"; ROOT="'"$FAKE_ROOT"'"; configure_e2e_env; printf %s "${NEKOTERM_UPDATE_FIXTURE_BIN:-}"')
check "NEKOTERM_UPDATE_FIXTURE_BIN falls back to target/update-hooks/release" "$FAKE_ROOT/target/update-hooks/release/nekoterm-update-fixture" "$fix_fallback"

cat > "$FAKE_ROOT/target/release/nekoterm-update-fixture" <<'EOF'
#!/bin/sh
exit 0
EOF
chmod +x "$FAKE_ROOT/target/release/nekoterm-update-fixture"
fix_primary=$(env -i PATH="$PATH" bash -c '. "'"$E2E_RUN"'"; ROOT="'"$FAKE_ROOT"'"; configure_e2e_env; printf %s "${NEKOTERM_UPDATE_FIXTURE_BIN:-}"')
check "NEKOTERM_UPDATE_FIXTURE_BIN prefers target/release" "$FAKE_ROOT/target/release/nekoterm-update-fixture" "$fix_primary"

# 12. check_nekoterm_test_hooks accepts both test hooks and update test hooks, refuses normal builds.
cat > "$FAKE_ROOT/target/release/nekoterm" <<'EOF'
#!/bin/sh
echo "nekoterm 0.1.0"
EOF
chmod +x "$FAKE_ROOT/target/release/nekoterm"
env -i PATH="$PATH" bash -c '. "'"$E2E_RUN"'"; ROOT="'"$FAKE_ROOT"'"; check_nekoterm_test_hooks "$ROOT/target/release/nekoterm"' >/dev/null 2>&1
[ $? -ne 0 ]
check "check_nekoterm_test_hooks refuses build without test hooks" 0 $?

cat > "$FAKE_ROOT/target/release/nekoterm" <<'EOF'
#!/bin/sh
echo "nekoterm 0.1.0 (test hooks ON (this is not a release build))"
EOF
chmod +x "$FAKE_ROOT/target/release/nekoterm"
env -i PATH="$PATH" bash -c '. "'"$E2E_RUN"'"; ROOT="'"$FAKE_ROOT"'"; check_nekoterm_test_hooks "$ROOT/target/release/nekoterm"' >/dev/null 2>&1
check "check_nekoterm_test_hooks accepts test-hooks build" 0 $?

cat > "$FAKE_ROOT/target/release/nekoterm" <<'EOF'
#!/bin/sh
echo "nekoterm 0.1.0 (update test hooks ON (this is not a release build))"
EOF
chmod +x "$FAKE_ROOT/target/release/nekoterm"
env -i PATH="$PATH" bash -c '. "'"$E2E_RUN"'"; ROOT="'"$FAKE_ROOT"'"; check_nekoterm_test_hooks "$ROOT/target/release/nekoterm"' >/dev/null 2>&1
check "check_nekoterm_test_hooks accepts update-test-hooks build" 0 $?

# 13. run_script_cmd sets NEKOTERM_BIN for e2e-update.sh and unsets NEKOTERM_UPDATE_TEST_* for other scripts.
cat > "$FAKE_ROOT/scripts/e2e-update.sh" <<'EOF'
#!/usr/bin/env bash
printf '%s|%s\n' "${NEKOTERM_BIN:-}" "${NEKOTERM_UPDATE_TEST_BASE:-}" > "$1/update.env"
EOF
cat > "$FAKE_ROOT/scripts/e2e-other.sh" <<'EOF'
#!/usr/bin/env bash
printf '%s|%s|%s|%s|%s|%s\n' \
  "${NEKOTERM_UPDATE_TEST_BASE:-}" \
  "${NEKOTERM_UPDATE_TEST_KEY:-}" \
  "${NEKOTERM_UPDATE_TEST_TARGET:-}" \
  "${NEKOTERM_UPDATE_TEST_DELAY_MS:-}" \
  "${NEKOTERM_UPDATE_TEST_INSTALLER_LOG:-}" \
  "${NEKOTERM_UPDATE_TEST_INSTALLER_FAIL:-}" > "$1/other.env"
EOF
mkdir -p "$TMP/run-out"

# When target/release/nekoterm has update test hooks and target/update-hooks/release/nekoterm is absent:
env -i PATH="$PATH" NEKOTERM_UPDATE_TEST_BASE="http://127.0.0.1:1234" \
  bash -c '. "'"$E2E_RUN"'"; ROOT="'"$FAKE_ROOT"'"; GROUPS_FILE="'"$FAKE_ROOT"'/scripts/ci/e2e-groups.txt"; run_script_cmd e2e-update.sh "'"$TMP/run-out"'"'
check "run_script_cmd e2e-update.sh exits 0 (release update-hooks bin)" 0 $?
check "run_script_cmd e2e-update.sh uses target/release/nekoterm when it has update test hooks" \
  "$FAKE_ROOT/target/release/nekoterm|http://127.0.0.1:1234" "$(cat "$TMP/run-out/update.env")"

# When target/update-hooks/release/nekoterm exists, it takes precedence for e2e-update.sh:
cat > "$FAKE_ROOT/target/update-hooks/release/nekoterm" <<'EOF'
#!/bin/sh
echo "nekoterm 0.1.0 (update test hooks ON (this is not a release build))"
EOF
chmod +x "$FAKE_ROOT/target/update-hooks/release/nekoterm"
env -i PATH="$PATH" NEKOTERM_UPDATE_TEST_BASE="http://127.0.0.1:5678" \
  bash -c '. "'"$E2E_RUN"'"; ROOT="'"$FAKE_ROOT"'"; GROUPS_FILE="'"$FAKE_ROOT"'/scripts/ci/e2e-groups.txt"; run_script_cmd e2e-update.sh "'"$TMP/run-out"'"'
check "run_script_cmd e2e-update.sh prefers target/update-hooks/release/nekoterm when present" \
  "$FAKE_ROOT/target/update-hooks/release/nekoterm|http://127.0.0.1:5678" "$(cat "$TMP/run-out/update.env")"

# For any non-update script, all NEKOTERM_UPDATE_TEST_* variables are unset:
env -i PATH="$PATH" \
  NEKOTERM_UPDATE_TEST_BASE="http://127.0.0.1:9999" \
  NEKOTERM_UPDATE_TEST_KEY="key" \
  NEKOTERM_UPDATE_TEST_TARGET="windows-x64" \
  NEKOTERM_UPDATE_TEST_DELAY_MS="100" \
  NEKOTERM_UPDATE_TEST_INSTALLER_LOG="/tmp/inst.log" \
  NEKOTERM_UPDATE_TEST_INSTALLER_FAIL="1" \
  bash -c '. "'"$E2E_RUN"'"; ROOT="'"$FAKE_ROOT"'"; GROUPS_FILE="'"$FAKE_ROOT"'/scripts/ci/e2e-groups.txt"; run_script_cmd e2e-other.sh "'"$TMP/run-out"'"'
check "run_script_cmd non-update script exits 0" 0 $?
check "run_script_cmd unsets all NEKOTERM_UPDATE_TEST_* vars for non-update scripts" \
  "|||||" "$(cat "$TMP/run-out/other.env")"

exit $fail
