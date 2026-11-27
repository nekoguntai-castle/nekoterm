#!/bin/bash
# Test of the licence gate in cross-windows.sh: a cache that holds one architecture must
# not let a run for the other, not yet downloaded one pass without the explicit opt-in.
# Uses a fake cache directory; downloads nothing and compiles nothing.
set -uo pipefail
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
SCRIPT="$ROOT/scripts/ci/cross-windows.sh"
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
fail=0

mkarch() { mkdir -p "$TMP/windows-msvc-sysroot/windows-msvc-sysroot/lib/$1-unknown-windows-msvc"; touch "$TMP/windows-msvc-sysroot/windows-msvc-sysroot/lib/$1-unknown-windows-msvc/kernel32.lib" "$TMP/windows-msvc-sysroot/DONE"; }
run() { # run <expected exit> <label> [env assignments...] -- targets...
  local want=$1 label=$2; shift 2
  local envs=()
  while [ "$1" != "--" ]; do envs+=("$1"); shift; done
  shift
  env XWIN_CACHE_DIR="$TMP" CROSS_GATE_ONLY=1 NEKOTERM_ACCEPT_MS_SDK_LICENSE= "${envs[@]}" bash "$SCRIPT" "$@" >"$TMP/out" 2>&1
  local got=$?
  if [ "$got" -ne "$want" ]; then
    echo "FAIL: $label (exit $got, wanted $want)"; sed 's/^/    /' "$TMP/out"; fail=1
  else
    echo "ok:   $label"
  fi
}

# The gate runs after the tool check; give it stand-ins when the real tools are missing.
BIN="$TMP/bin"; mkdir -p "$BIN"
for t in cargo cargo-xwin clang lld-link llvm-lib rustup; do
  command -v "$t" >/dev/null 2>&1 || { printf '#!/bin/sh\nexit 0\n' >"$BIN/$t"; chmod +x "$BIN/$t"; }
done
export PATH="$PATH:$BIN"

run 2 "empty cache refuses" -- aarch64-pc-windows-msvc
mkarch aarch64
run 0 "aarch64 cache passes for aarch64" -- aarch64-pc-windows-msvc
run 2 "aarch64 cache refuses x86_64 (not downloaded yet)" -- x86_64-pc-windows-msvc
run 2 "aarch64 cache refuses the default pair" --
run 0 "explicit opt-in lets a missing architecture through" NEKOTERM_ACCEPT_MS_SDK_LICENSE=1 -- x86_64-pc-windows-msvc
mkarch x86_64
run 0 "both architectures cached: the default pair passes" --
# a half-downloaded architecture (empty library directory) does not count
rm -f "$TMP/windows-msvc-sysroot/windows-msvc-sysroot/lib/x86_64-unknown-windows-msvc/kernel32.lib"
run 2 "a partial x86_64 cache refuses" -- x86_64-pc-windows-msvc


# Sysroot checksum (verify-xwin-sysroot.sh): matches, mismatches, bootstrap with no value.
VERIFY="$ROOT/scripts/ci/verify-xwin-sysroot.sh"
S="$TMP/sys"; mkdir -p "$S/include" "$S/lib"
echo a >"$S/include/windows.h"; echo b >"$S/lib/kernel32.lib"
vcheck() { # vcheck <expected exit> <label> <checksum file>
  bash "$VERIFY" "$S" "$3" >"$TMP/out" 2>&1; local got=$?
  if [ "$got" -ne "$1" ]; then echo "FAIL: $2 (exit $got, wanted $1)"; sed 's/^/    /' "$TMP/out"; fail=1; else echo "ok:   $2"; fi
}
printf '# comment only\n' >"$TMP/none.sha256"
vcheck 1 "no recorded checksum fails" "$TMP/none.sha256"
grep -Eq '^ +[0-9a-f]{64}$' "$TMP/out" || { echo "FAIL: bootstrap run did not print the value"; fail=1; }
{ echo '# c'; grep -E '^ +[0-9a-f]{64}$' "$TMP/out" | tr -d ' '; } >"$TMP/good.sha256"
vcheck 0 "recorded checksum matches" "$TMP/good.sha256"
ln -s windows.h "$S/include/link.h"
vcheck 0 "a symlink (the Windows.h fix) does not change the hash" "$TMP/good.sha256"
echo c >"$S/lib/extra.lib"
vcheck 1 "an added file is a mismatch" "$TMP/good.sha256"
# An empty or missing sysroot is a setup error, never a value to record.
E="$TMP/empty"; mkdir -p "$E"
bash "$VERIFY" "$E" "$TMP/none.sha256" >"$TMP/out" 2>&1; got=$?
if [ "$got" -ne 2 ]; then echo "FAIL: an empty sysroot is refused (exit $got, wanted 2)"; fail=1; else echo "ok:   an empty sysroot is refused"; fi
bash "$VERIFY" "$TMP/does-not-exist" "$TMP/none.sha256" >"$TMP/out" 2>&1; got=$?
if [ "$got" -ne 2 ]; then echo "FAIL: a missing sysroot is refused (exit $got, wanted 2)"; fail=1; else echo "ok:   a missing sysroot is refused"; fi

[ "$fail" -eq 0 ] && echo "test-cross-gate: OK"
exit "$fail"
