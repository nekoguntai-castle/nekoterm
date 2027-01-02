#!/usr/bin/env bash
# Unit tests for scripts/ci/setup-ci-build-env.sh.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
SCRIPT=$ROOT/scripts/ci/setup-ci-build-env.sh
BASH_BIN=${BASH:-/bin/bash}
fail=0

TMP_DIR=$(mktemp -d)
cleanup() {
  rm -rf "$TMP_DIR"
}
trap cleanup EXIT

make_fake_bin() {
  local dir=$1 name=$2 body=$3
  mkdir -p "$dir"
  cat > "$dir/$name" <<EOF
#!${BASH_BIN}
set -euo pipefail
$body
EOF
  chmod +x "$dir/$name"
}

assert_eq() {
  local label=$1 expected=$2 actual=$3
  if [ "$expected" = "$actual" ]; then
    echo "ok: $label"
  else
    echo "FAIL $label: expected [$expected], got [$actual]"
    fail=1
  fi
}

assert_empty() {
  local label=$1 actual=$2
  if [ -z "$actual" ]; then
    echo "ok: $label"
  else
    echo "FAIL $label: expected empty, got [$actual]"
    fail=1
  fi
}

assert_contains() {
  local label=$1 needle=$2 haystack=$3
  if printf '%s\n' "$haystack" | grep -qF -- "$needle"; then
    echo "ok: $label"
  else
    echo "FAIL $label: expected to find [$needle] in:"
    printf '%s\n' "$haystack"
    fail=1
  fi
}

assert_not_contains() {
  local label=$1 needle=$2 haystack=$3
  if printf '%s\n' "$haystack" | grep -qF -- "$needle"; then
    echo "FAIL $label: unexpected [$needle] found in:"
    printf '%s\n' "$haystack"
    fail=1
  else
    echo "ok: $label"
  fi
}

# 1. With fake mold (and ld.lld) on PATH -> prefers mold.
bin1=$TMP_DIR/bin1
make_fake_bin "$bin1" mold 'exit 0'
make_fake_bin "$bin1" ld.lld 'exit 0'
env1=$TMP_DIR/env1
: > "$env1"
out1=$(env -i PATH="$bin1" GITHUB_ENV="$env1" "$BASH_BIN" "$SCRIPT" --linker=fast --print 2>"$TMP_DIR/err1")
assert_eq "mold preferred in GITHUB_ENV" "RUSTFLAGS=-C link-arg=-fuse-ld=mold" "$(cat "$env1")"
assert_eq "mold preferred in --print" "export RUSTFLAGS='-C link-arg=-fuse-ld=mold'" "$out1"

# 2. Without mold, with fake ld.lld -> selects lld.
bin2=$TMP_DIR/bin2
make_fake_bin "$bin2" ld.lld 'exit 0'
env2=$TMP_DIR/env2
: > "$env2"
out2=$(env -i PATH="$bin2" GITHUB_ENV="$env2" "$BASH_BIN" "$SCRIPT" --linker=fast --print 2>"$TMP_DIR/err2")
assert_eq "lld fallback in GITHUB_ENV" "RUSTFLAGS=-C link-arg=-fuse-ld=lld" "$(cat "$env2")"
assert_eq "lld fallback in --print" "export RUSTFLAGS='-C link-arg=-fuse-ld=lld'" "$out2"

# 3. Without mold or ld.lld -> leaves RUSTFLAGS unchanged.
bin3=$TMP_DIR/bin3
mkdir -p "$bin3"
env3=$TMP_DIR/env3
: > "$env3"
out3=$(env -i PATH="$bin3" GITHUB_ENV="$env3" "$BASH_BIN" "$SCRIPT" --linker=fast --print 2>"$TMP_DIR/err3")
assert_empty "no fast linker leaves GITHUB_ENV empty" "$(cat "$env3")"
assert_empty "no fast linker leaves --print empty" "$out3"

# 4. With --linker=none -> does NOT modify RUSTFLAGS even when mold is present.
env4=$TMP_DIR/env4
: > "$env4"
out4=$(env -i PATH="$bin1" GITHUB_ENV="$env4" "$BASH_BIN" "$SCRIPT" --linker=none --print 2>"$TMP_DIR/err4")
assert_empty "--linker=none leaves GITHUB_ENV empty" "$(cat "$env4")"
assert_empty "--linker=none leaves --print empty" "$out4"

# 5a. Preserves existing RUSTFLAGS when appending linker flag.
env5a=$TMP_DIR/env5a
: > "$env5a"
out5a=$(env -i PATH="$bin1" RUSTFLAGS="-C debuginfo=1" GITHUB_ENV="$env5a" "$BASH_BIN" "$SCRIPT" --linker=fast --print 2>"$TMP_DIR/err5a")
assert_eq "preserves existing RUSTFLAGS in GITHUB_ENV" "RUSTFLAGS=-C debuginfo=1 -C link-arg=-fuse-ld=mold" "$(cat "$env5a")"
assert_eq "preserves existing RUSTFLAGS in --print" "export RUSTFLAGS='-C debuginfo=1 -C link-arg=-fuse-ld=mold'" "$out5a"

# 5b. Preserves existing RUSTFLAGS without duplicating -fuse-ld=.
env5b=$TMP_DIR/env5b
: > "$env5b"
out5b=$(env -i PATH="$bin1" RUSTFLAGS="-C debuginfo=1 -C link-arg=-fuse-ld=lld" GITHUB_ENV="$env5b" "$BASH_BIN" "$SCRIPT" --linker=fast --print 2>"$TMP_DIR/err5b")
assert_empty "does not duplicate -fuse-ld= in GITHUB_ENV" "$(cat "$env5b")"
assert_empty "does not duplicate -fuse-ld= in --print" "$out5b"

# 5c. --print shell quoting round-trips single quotes, spaces, and literal $VAR safely under eval.
raw_rf_5c="a'b \$VAR c"
out5c=$(env -i PATH="$bin1" RUSTFLAGS="$raw_rf_5c" "$BASH_BIN" "$SCRIPT" --linker=fast --print 2>"$TMP_DIR/err5c")
eval_rf_5c=$("$BASH_BIN" -c 'VAR=EXPANDED_WRONG; eval "$1"; printf "%s" "$RUSTFLAGS"' _ "$out5c")
assert_eq "--print eval round-trips single quotes, spaces, and literal \$VAR" "$raw_rf_5c -C link-arg=-fuse-ld=mold" "$eval_rf_5c"

# 6. With SCCACHE_WEBDAV_ENDPOINT empty or whitespace -> leaves RUSTC_WRAPPER unset even if sccache exists.
bin6=$TMP_DIR/bin6
sccache_log6=$TMP_DIR/sccache6.log
make_fake_bin "$bin6" sccache "echo called >> '$sccache_log6'; exit 0"
env6=$TMP_DIR/env6
: > "$env6"
env -i PATH="$bin6" SCCACHE_WEBDAV_ENDPOINT="" GITHUB_ENV="$env6" "$BASH_BIN" "$SCRIPT" --linker=none >/dev/null 2>&1
assert_empty "empty SCCACHE_WEBDAV_ENDPOINT leaves GITHUB_ENV empty" "$(cat "$env6")"
assert_eq "empty SCCACHE_WEBDAV_ENDPOINT never calls sccache" "0" "$([ -f "$sccache_log6" ] && echo 1 || echo 0)"

env6b=$TMP_DIR/env6b
: > "$env6b"
env -i PATH="$bin6" SCCACHE_WEBDAV_ENDPOINT="   " GITHUB_ENV="$env6b" "$BASH_BIN" "$SCRIPT" --linker=none >/dev/null 2>&1
assert_empty "whitespace SCCACHE_WEBDAV_ENDPOINT leaves GITHUB_ENV empty" "$(cat "$env6b")"
assert_eq "whitespace SCCACHE_WEBDAV_ENDPOINT never calls sccache" "0" "$([ -f "$sccache_log6" ] && echo 1 || echo 0)"

# 7. With SCCACHE_WEBDAV_ENDPOINT set but sccache missing -> leaves RUSTC_WRAPPER unset and exits 0.
env7=$TMP_DIR/env7
: > "$env7"
rc7=0
env -i PATH="$bin3" SCCACHE_WEBDAV_ENDPOINT="https://cache.example.invalid/sccache" GITHUB_ENV="$env7" "$BASH_BIN" "$SCRIPT" --linker=none >/dev/null 2>&1 || rc7=$?
assert_eq "missing sccache exits 0" "0" "$rc7"
assert_empty "missing sccache leaves GITHUB_ENV empty" "$(cat "$env7")"

# 8. With SCCACHE_WEBDAV_ENDPOINT set and fake sccache succeeding -> enables sccache and never leaks secrets.
bin8=$TMP_DIR/bin8
sccache_log8=$TMP_DIR/sccache8.log
make_fake_bin "$bin8" mold 'exit 0'
make_fake_bin "$bin8" sccache "printf 'args=%s idle=%s ep=%s\n' \"\$*\" \"\${SCCACHE_IDLE_TIMEOUT:-}\" \"\${SCCACHE_WEBDAV_ENDPOINT:-}\" >> '$sccache_log8'; exit 0"
env8=$TMP_DIR/env8
: > "$env8"
secret_user="test-webdav-user-991"
secret_pass="test-webdav-pass-427"
out8=$(env -i PATH="$bin8" \
  SCCACHE_WEBDAV_ENDPOINT="https://cache.example.invalid/sccache" \
  SCCACHE_WEBDAV_USERNAME="$secret_user" \
  SCCACHE_WEBDAV_PASSWORD="$secret_pass" \
  GITHUB_ENV="$env8" \
  "$BASH_BIN" "$SCRIPT" --linker=fast 2>"$TMP_DIR/err8")
env8_text=$(cat "$env8")
err8_text=$(cat "$TMP_DIR/err8")
log8_text=$(cat "$sccache_log8")
assert_contains "sccache sets RUSTFLAGS" "RUSTFLAGS=-C link-arg=-fuse-ld=mold" "$env8_text"
assert_contains "sccache sets RUSTC_WRAPPER" "RUSTC_WRAPPER=sccache" "$env8_text"
assert_contains "sccache sets SCCACHE_IDLE_TIMEOUT=0" "SCCACHE_IDLE_TIMEOUT=0" "$env8_text"
assert_contains "sccache sets SCCACHE_IGNORE_SERVER_IO_ERROR=1" "SCCACHE_IGNORE_SERVER_IO_ERROR=1" "$env8_text"
assert_contains "sccache --start-server received SCCACHE_IDLE_TIMEOUT=0" "args=--start-server idle=0 ep=https://cache.example.invalid/sccache" "$log8_text"
assert_contains "sccache --zero-stats called" "args=--zero-stats" "$log8_text"
assert_not_contains "GITHUB_ENV never contains username" "$secret_user" "$env8_text"
assert_not_contains "GITHUB_ENV never contains password" "$secret_pass" "$env8_text"
assert_not_contains "GITHUB_ENV never contains SCCACHE_WEBDAV_USERNAME key" "SCCACHE_WEBDAV_USERNAME" "$env8_text"
assert_not_contains "GITHUB_ENV never contains SCCACHE_WEBDAV_PASSWORD key" "SCCACHE_WEBDAV_PASSWORD" "$env8_text"
assert_not_contains "stdout never contains username" "$secret_user" "$out8"
assert_not_contains "stdout never contains password" "$secret_pass" "$out8"
assert_not_contains "stderr never contains username" "$secret_user" "$err8_text"
assert_not_contains "stderr never contains password" "$secret_pass" "$err8_text"

# 8b. Leading/trailing whitespace around SCCACHE_WEBDAV_ENDPOINT is trimmed before calling sccache.
sccache_log8b=$TMP_DIR/sccache8b.log
bin8b=$TMP_DIR/bin8b
make_fake_bin "$bin8b" sccache "printf 'args=%s ep=[%s]\n' \"\$*\" \"\${SCCACHE_WEBDAV_ENDPOINT:-}\" >> '$sccache_log8b'; exit 0"
env8b=$TMP_DIR/env8b
: > "$env8b"
env -i PATH="$bin8b" \
  SCCACHE_WEBDAV_ENDPOINT="  https://cache.example.invalid/sccache  " \
  GITHUB_ENV="$env8b" \
  "$BASH_BIN" "$SCRIPT" --linker=none >/dev/null 2>&1
assert_contains "trimmed SCCACHE_WEBDAV_ENDPOINT passed to sccache --start-server" \
  "args=--start-server ep=[https://cache.example.invalid/sccache]" "$(cat "$sccache_log8b")"
assert_contains "trimmed endpoint activates RUSTC_WRAPPER=sccache" "RUSTC_WRAPPER=sccache" "$(cat "$env8b")"
assert_contains "trimmed endpoint sets SCCACHE_IGNORE_SERVER_IO_ERROR=1" "SCCACHE_IGNORE_SERVER_IO_ERROR=1" "$(cat "$env8b")"

# 9. With SCCACHE_WEBDAV_ENDPOINT set and fake sccache --start-server failing -> warns, degrades gracefully, exits 0.
bin9=$TMP_DIR/bin9
make_fake_bin "$bin9" mold 'exit 0'
make_fake_bin "$bin9" sccache 'echo "simulated connection error" >&2; exit 1'
env9=$TMP_DIR/env9
: > "$env9"
rc9=0
out9=$(env -i PATH="$bin9" \
  SCCACHE_WEBDAV_ENDPOINT="https://cache.example.invalid/sccache" \
  SCCACHE_WEBDAV_USERNAME="$secret_user" \
  SCCACHE_WEBDAV_PASSWORD="$secret_pass" \
  GITHUB_ENV="$env9" \
  "$BASH_BIN" "$SCRIPT" --linker=fast 2>"$TMP_DIR/err9") || rc9=$?
env9_text=$(cat "$env9")
err9_text=$(cat "$TMP_DIR/err9")
assert_eq "failed sccache --start-server still exits 0" "0" "$rc9"
assert_eq "failed sccache still sets linker RUSTFLAGS only" "RUSTFLAGS=-C link-arg=-fuse-ld=mold" "$env9_text"
assert_not_contains "failed sccache leaves RUSTC_WRAPPER unset" "RUSTC_WRAPPER" "$env9_text"
assert_not_contains "failed sccache leaves SCCACHE_IDLE_TIMEOUT unset" "SCCACHE_IDLE_TIMEOUT" "$env9_text"
assert_not_contains "failed sccache leaves SCCACHE_IGNORE_SERVER_IO_ERROR unset" "SCCACHE_IGNORE_SERVER_IO_ERROR" "$env9_text"
assert_contains "failed sccache logs warning to stderr" "warning: sccache --start-server failed" "$err9_text"
assert_not_contains "failed sccache stderr never contains password" "$secret_pass" "$err9_text"
assert_not_contains "failed sccache stdout never contains password" "$secret_pass" "$out9"

# 10. Unknown argument -> fails non-zero.
rc10=0
env -i PATH="$bin3" "$BASH_BIN" "$SCRIPT" --linker=bogus >/dev/null 2>&1 || rc10=$?
if [ "$rc10" -ne 0 ]; then
  echo "ok: unknown argument rejected (exit $rc10)"
else
  echo "FAIL: unknown argument unexpectedly exited 0"
  fail=1
fi

# 11. --threads=<N> sets RUSTC_BOOTSTRAP=1 and appends -Z threads=<N> without duplicating.
env11=$TMP_DIR/env11
: > "$env11"
out11=$(env -i PATH="$bin1" GITHUB_ENV="$env11" "$BASH_BIN" "$SCRIPT" --linker=fast --threads=8 --print 2>"$TMP_DIR/err11")
env11_text=$(cat "$env11")
assert_contains "--threads=8 sets RUSTC_BOOTSTRAP=1" "RUSTC_BOOTSTRAP=1" "$env11_text"
assert_contains "--threads=8 combines linker and -Z threads=8" "RUSTFLAGS=-C link-arg=-fuse-ld=mold -Z threads=8" "$env11_text"
assert_contains "--threads=8 --print exports RUSTC_BOOTSTRAP" "export RUSTC_BOOTSTRAP='1'" "$out11"

env11b=$TMP_DIR/env11b
: > "$env11b"
env -i PATH="$bin1" RUSTFLAGS="-Z threads=4" GITHUB_ENV="$env11b" "$BASH_BIN" "$SCRIPT" --linker=none --threads=8 >/dev/null 2>&1
env11b_text=$(cat "$env11b")
assert_contains "existing -Z threads=4 still sets RUSTC_BOOTSTRAP=1" "RUSTC_BOOTSTRAP=1" "$env11b_text"
assert_not_contains "does not duplicate -Z threads=" "RUSTFLAGS=" "$env11b_text"

rc11c=0
env -i PATH="$bin3" "$BASH_BIN" "$SCRIPT" --threads=0 >/dev/null 2>&1 || rc11c=$?
if [ "$rc11c" -ne 0 ]; then
  echo "ok: --threads=0 rejected (exit $rc11c)"
else
  echo "FAIL: --threads=0 unexpectedly exited 0"
  fail=1
fi

rc11d=0
env -i PATH="$bin3" "$BASH_BIN" "$SCRIPT" --threads=00 >/dev/null 2>&1 || rc11d=$?
if [ "$rc11d" -ne 0 ]; then
  echo "ok: --threads=00 rejected (exit $rc11d)"
else
  echo "FAIL: --threads=00 unexpectedly exited 0"
  fail=1
fi

exit "$fail"
