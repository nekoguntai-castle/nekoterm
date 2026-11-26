#!/bin/bash
# Test of fixture-id.sh: two CI runs / jobs get different fixture ids and so different container
# and volume names; a local run (no CI variables) gets none and keeps the checkout-derived name;
# an id the caller set is kept; and the volume cleanup selects exactly this run's volumes.
# Needs no docker (the docker commands are replaced by a logging stub).
set -uo pipefail
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
fail=0
check() { # check <label> <expected> <actual>
  if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: expected [$2], got [$3]"; fail=1; fi
}
idof() { env -i PATH="$PATH" "$@" bash -c '. "'"$ROOT"'/scripts/ci/fixture-id.sh"; printf %s "${NEKOTERM_FIXTURE_ID:-}"'; }

a=$(idof GITHUB_RUN_ID=101 GITHUB_RUN_ATTEMPT=1 GITHUB_JOB=test)
b=$(idof GITHUB_RUN_ID=102 GITHUB_RUN_ATTEMPT=1 GITHUB_JOB=test)
c=$(idof GITHUB_RUN_ID=101 GITHUB_RUN_ATTEMPT=1 GITHUB_JOB=docker)
d=$(idof GITHUB_RUN_ID=101 GITHUB_RUN_ATTEMPT=2 GITHUB_JOB=test)
case "$a" in ci-101-1-test-[0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]) r=0 ;; *) r=1 ;; esac
check "run, attempt and job in the id, then a hash" 0 $r
[ "$a" != "$b" ] && [ "$a" != "$c" ] && [ "$a" != "$d" ] && [ "$b" != "$c" ]; check "runs, jobs and attempts differ" 0 $?
check "no CI variables: no id (the fixture derives its own from the checkout)" "" "$(idof FOO=1)"
check "an id set by the caller is kept" "mine" "$(idof NEKOTERM_FIXTURE_ID=mine GITHUB_RUN_ID=5)"
odd=$(idof GITHUB_RUN_ID=7 'GITHUB_JOB=My Job/X')
case "$odd" in ci-7-1-my-job-x-[0-9a-f]*) r=0 ;; *) r=1 ;; esac
check "odd job names are made safe" 0 $r
check "the id is only [a-z0-9-]" "" "$(printf %s "$odd" | tr -d 'a-z0-9-')"
# Names that look alike once made safe still get different ids (the hash covers the raw text).
[ "$(idof GITHUB_RUN_ID=7 'GITHUB_JOB=My Job')" != "$(idof GITHUB_RUN_ID=7 'GITHUB_JOB=my-job')" ]; check "\"My Job\" and \"my-job\" differ" 0 $?
# Two long job names that are the same for the first 40 characters (truncation) differ.
long1=$(idof GITHUB_RUN_ID=8 'GITHUB_JOB=integration-tests-with-a-very-long-name-linux-amd64')
long2=$(idof GITHUB_RUN_ID=8 'GITHUB_JOB=integration-tests-with-a-very-long-name-linux-arm64')
[ "$long1" != "$long2" ]; check "long job names that collide when truncated differ" 0 $?
[ "${#long1}" -le 40 ]; check "the id fits a container name (<= 40)" 0 $?
# A matrix / job index separates jobs of one name.
m0=$(idof GITHUB_RUN_ID=9 GITHUB_JOB=test GITHUB_JOB_INDEX=0)
m1=$(idof GITHUB_RUN_ID=9 GITHUB_JOB=test GITHUB_JOB_INDEX=1)
mx=$(idof GITHUB_RUN_ID=9 GITHUB_JOB=test NEKOTERM_CI_MATRIX=linux-arm64)
plain=$(idof GITHUB_RUN_ID=9 GITHUB_JOB=test)
[ "$m0" != "$m1" ] && [ "$m0" != "$plain" ] && [ "$mx" != "$plain" ]; check "a matrix index makes the id differ" 0 $?
# Stable: the same inputs give the same id.
[ "$m0" = "$(idof GITHUB_RUN_ID=9 GITHUB_JOB=test GITHUB_JOB_INDEX=0)" ]; check "the id is stable" 0 $?

# The cleanup removes this run's volumes by its own label, or the shared label without an id.
mkdir -p "$TMP/bin"
cat > "$TMP/bin/docker" <<'EOF'
#!/bin/sh
echo "docker $*" >> "$STUB_LOG"
[ "$1 $2" = "volume ls" ] && echo vol-x
exit 0
EOF
chmod +x "$TMP/bin/docker"
STUB_LOG=$TMP/log1; : > "$STUB_LOG"
env -i PATH="$TMP/bin:$PATH" STUB_LOG="$STUB_LOG" GITHUB_RUN_ID=101 GITHUB_JOB=test bash -c '. "'"$ROOT"'/scripts/ci/fixture-id.sh"; remove_fixture_volumes'
id101=$(idof GITHUB_RUN_ID=101 GITHUB_JOB=test)
check "cleanup with an id filters by the run's label" "docker volume ls -q --filter label=nekoterm-ci-run=$id101" "$(sed -n 1p "$STUB_LOG")"
STUB_LOG=$TMP/log2; : > "$STUB_LOG"
env -i PATH="$TMP/bin:$PATH" STUB_LOG="$STUB_LOG" bash -c '. "'"$ROOT"'/scripts/ci/fixture-id.sh"; remove_fixture_volumes'
check "cleanup without an id keeps the old shared label" "docker volume ls -q --filter label=nekoterm-ci=1" "$(sed -n 1p "$STUB_LOG")"

# The wrapper names and labels its volumes with the id (checked on the text it would run).
STUB_LOG=$TMP/log3; : > "$STUB_LOG"
mkdir -p "$TMP/src"
env -i PATH="$TMP/bin:$PATH" STUB_LOG="$STUB_LOG" NEKOTERM_FIXTURE_ID=ci-9-1-test bash "$ROOT/scripts/ci/docker-publish-all.sh" run -v "$TMP/src:/x:ro" img >/dev/null 2>&1
grep -q 'volume create --label nekoterm-ci=1 --label nekoterm-ci-run=ci-9-1-test nekoterm-ci-ci-9-1-test-' "$STUB_LOG"; check "wrapper volumes carry the run id" 0 $?
STUB_LOG=$TMP/log4; : > "$STUB_LOG"
env -i PATH="$TMP/bin:$PATH" STUB_LOG="$STUB_LOG" bash "$ROOT/scripts/ci/docker-publish-all.sh" run -v "$TMP/src:/x:ro" img >/dev/null 2>&1
grep -q 'volume create --label nekoterm-ci=1 nekoterm-ci-[0-9a-f]\{16\}$' "$STUB_LOG"; check "wrapper volumes without an id keep the old name" 0 $?
exit $fail
