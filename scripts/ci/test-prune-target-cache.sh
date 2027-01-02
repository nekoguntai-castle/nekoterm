#!/usr/bin/env bash
# Unit tests for scripts/ci/prune-target-cache.sh.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
PRUNE=$ROOT/scripts/ci/prune-target-cache.sh
fail=0

TMP_DIR=$(mktemp -d)
cleanup() {
  rm -rf "$TMP_DIR"
}
trap cleanup EXIT

expect_absent() {
  local label=$1 path=$2
  if [ -e "$path" ] || [ -L "$path" ]; then
    echo "FAIL $label: expected $path to be removed"
    fail=1
  else
    echo "ok: removed $label"
  fi
}

expect_present() {
  local label=$1 path=$2
  if [ -e "$path" ]; then
    echo "ok: preserved $label"
  else
    echo "FAIL $label: expected $path to be preserved"
    fail=1
  fi
}

# 1. Missing args must fail with exit 2.
rc=0
bash "$PRUNE" >/dev/null 2>&1 || rc=$?
if [ "$rc" -eq 2 ]; then
  echo "ok: zero arguments exits with usage error (2)"
else
  echo "FAIL: zero arguments exited $rc, expected 2"
  fail=1
fi

# 2. Missing directory alone succeeds cleanly.
out=$(bash "$PRUNE" "$TMP_DIR/does-not-exist")
if printf '%s\n' "$out" | grep -q 'pruned 0 files'; then
  echo "ok: missing directory skipped safely"
else
  echo "FAIL: unexpected output for missing directory: $out"
  fail=1
fi

# 3. Build a realistic target tree across all supported profiles plus a second target dir.
T1=$TMP_DIR/target
T2=$TMP_DIR/target-update-hooks

mkdir -p "$T1/selftest" "$T1/e2e-out/gui" "$T1/doc" "$T1/ssh-fixture"
printf 'json\n' > "$T1/selftest/result.json"
printf 'png\n' > "$T1/e2e-out/gui/01.png"
printf 'html\n' > "$T1/doc/index.html"
printf 'key\n' > "$T1/ssh-fixture/id_ed25519"
printf 'aaaa1111\n' > "$T1/.ci-tree-stamp-russh"
printf 'bbbb2222\n' > "$T1/.ci-tree-stamp-crate-nekoterm-core"
printf 'cccc3333\n' > "$T1/.ci-tree-stamp-crate-nekoterm-store"

for prof in release ci-test ci-unit debug; do
  mkdir -p "$T1/$prof/deps"
  dd if=/dev/zero of="$T1/$prof/nekoterm" bs=1024 count=64 2>/dev/null
  printf 'exe\n' > "$T1/$prof/nekoterm.exe"
  printf 'setup\n' > "$T1/$prof/nekoterm-setup"
  printf 'setupexe\n' > "$T1/$prof/nekoterm-setup.exe"
  printf 'dwp\n' > "$T1/$prof/nekoterm.dwp"
  printf 'pdb\n' > "$T1/$prof/nekoterm.pdb"
  printf 'depinfo\n' > "$T1/$prof/nekoterm.d"
  printf 'setupdep\n' > "$T1/$prof/nekoterm-setup.d"

  dd if=/dev/zero of="$T1/$prof/deps/nekoterm-0123456789abcdef" bs=1024 count=64 2>/dev/null
  printf 'd\n' > "$T1/$prof/deps/nekoterm-0123456789abcdef.d"
  printf 'rlib\n' > "$T1/$prof/deps/nekoterm-0123456789abcdef.rlib"
  printf 'core-rlib\n' > "$T1/$prof/deps/libnekoterm_core-deadbeef01234567.rlib"
  printf 'store-rmeta\n' > "$T1/$prof/deps/libnekoterm_store-cafebabe89abcdef.rmeta"
  printf 'so\n' > "$T1/$prof/deps/libfoo-1234abcd.so"
  printf 'a\n' > "$T1/$prof/deps/libbar-5678ef01.a"
  printf 'core-test\n' > "$T1/$prof/deps/nekoterm_core-feedface12345678"
  printf 'store-test\n' > "$T1/$prof/deps/nekoterm_store-baadf00d87654321"
  printf 'nonhex\n' > "$T1/$prof/deps/nekoterm-nothex"
done

mkdir -p "$T2/ci-test/deps"
printf 'bin\n' > "$T2/ci-test/nekoterm"
printf 'testbin\n' > "$T2/ci-test/deps/nekoterm-abcdef0123456789"
printf 'core\n' > "$T2/ci-test/deps/libnekoterm_core-1111222233334444.rlib"
printf 'stamp\n' > "$T2/.ci-tree-stamp-crate-nekoterm-core"

out=$(bash "$PRUNE" "$T1" "$TMP_DIR/missing-mid" "$T2")
echo "$out"

if printf '%s\n' "$out" | grep -Eq 'prune-target-cache: pruned [1-9][0-9]* files \([0-9]+\.[0-9]+ MiB\)'; then
  echo "ok: summary reports pruned file count and MiB"
else
  echo "FAIL: unexpected summary output: $out"
  fail=1
fi

expect_absent "selftest dir" "$T1/selftest"
expect_absent "e2e-out dir" "$T1/e2e-out"
expect_absent "doc dir" "$T1/doc"
expect_absent "ssh-fixture dir" "$T1/ssh-fixture"

expect_present ".ci-tree-stamp-russh" "$T1/.ci-tree-stamp-russh"
expect_present ".ci-tree-stamp-crate-nekoterm-core" "$T1/.ci-tree-stamp-crate-nekoterm-core"
expect_present ".ci-tree-stamp-crate-nekoterm-store" "$T1/.ci-tree-stamp-crate-nekoterm-store"

for prof in release ci-test ci-unit debug; do
  expect_absent "$prof/nekoterm" "$T1/$prof/nekoterm"
  expect_absent "$prof/nekoterm.exe" "$T1/$prof/nekoterm.exe"
  expect_absent "$prof/nekoterm-setup" "$T1/$prof/nekoterm-setup"
  expect_absent "$prof/nekoterm-setup.exe" "$T1/$prof/nekoterm-setup.exe"
  expect_absent "$prof/nekoterm.dwp" "$T1/$prof/nekoterm.dwp"
  expect_absent "$prof/nekoterm.pdb" "$T1/$prof/nekoterm.pdb"
  expect_absent "$prof/deps/nekoterm-<hex>" "$T1/$prof/deps/nekoterm-0123456789abcdef"

  expect_present "$prof/nekoterm.d" "$T1/$prof/nekoterm.d"
  expect_present "$prof/nekoterm-setup.d" "$T1/$prof/nekoterm-setup.d"
  expect_present "$prof/deps/nekoterm-<hex>.d" "$T1/$prof/deps/nekoterm-0123456789abcdef.d"
  expect_present "$prof/deps/nekoterm-<hex>.rlib" "$T1/$prof/deps/nekoterm-0123456789abcdef.rlib"
  expect_present "$prof/deps/libnekoterm_core.rlib" "$T1/$prof/deps/libnekoterm_core-deadbeef01234567.rlib"
  expect_present "$prof/deps/libnekoterm_store.rmeta" "$T1/$prof/deps/libnekoterm_store-cafebabe89abcdef.rmeta"
  expect_present "$prof/deps/libfoo.so" "$T1/$prof/deps/libfoo-1234abcd.so"
  expect_present "$prof/deps/libbar.a" "$T1/$prof/deps/libbar-5678ef01.a"
  expect_present "$prof/deps/nekoterm_core-<hex>" "$T1/$prof/deps/nekoterm_core-feedface12345678"
  expect_present "$prof/deps/nekoterm_store-<hex>" "$T1/$prof/deps/nekoterm_store-baadf00d87654321"
  expect_present "$prof/deps/nekoterm-nothex" "$T1/$prof/deps/nekoterm-nothex"
done

expect_absent "T2 ci-test/nekoterm" "$T2/ci-test/nekoterm"
expect_absent "T2 ci-test/deps/nekoterm-<hex>" "$T2/ci-test/deps/nekoterm-abcdef0123456789"
expect_present "T2 ci-test/deps/libnekoterm_core.rlib" "$T2/ci-test/deps/libnekoterm_core-1111222233334444.rlib"
expect_present "T2 .ci-tree-stamp-crate-nekoterm-core" "$T2/.ci-tree-stamp-crate-nekoterm-core"

# 4. Stale duplicate-hash sweeping: older hash (>300s behind newest) is pruned, while
#    a concurrent hash built in the same job (<300s behind newest) is preserved.
T3=$TMP_DIR/target-stale
mkdir -p "$T3/ci-unit/deps"
printf 'old\n' > "$T3/ci-unit/deps/libnekoterm_core-1111111111111111.rlib"
printf 'new1\n' > "$T3/ci-unit/deps/libnekoterm_core-2222222222222222.rlib"
printf 'new2\n' > "$T3/ci-unit/deps/libnekoterm_core-3333333333333333.rlib"
touch -d '2020-01-01T00:00:00Z' "$T3/ci-unit/deps/libnekoterm_core-1111111111111111.rlib"
bash "$PRUNE" "$T3" >/dev/null
expect_absent "stale duplicate-hash rlib (>300s older)" "$T3/ci-unit/deps/libnekoterm_core-1111111111111111.rlib"
expect_present "newest duplicate-hash rlib #1" "$T3/ci-unit/deps/libnekoterm_core-2222222222222222.rlib"
expect_present "same-build duplicate-hash rlib #2 (<300s)" "$T3/ci-unit/deps/libnekoterm_core-3333333333333333.rlib"

exit "$fail"
