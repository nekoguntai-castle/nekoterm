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

# Baked sysroot auto-detection, XWIN_CACHE_DIR override, and VERIFIED_SHA256 fast-path / fail-closed.
PIN_FILE="$ROOT/scripts/ci/xwin-sysroot.sha256"
PINNED_URL=$(sed -n 's/^url[[:space:]][[:space:]]*//p' "$PIN_FILE" | head -n1 | tr -d '[:space:]')
PINNED_SHA=$(grep -E '^[0-9a-f]{64}[[:space:]]*$' "$PIN_FILE" | head -n1 | tr -d '[:space:]')
BAKED="$TMP/baked"
for a in aarch64 x86_64; do
  mkdir -p "$BAKED/windows-msvc-sysroot/windows-msvc-sysroot/lib/$a-unknown-windows-msvc"
  touch "$BAKED/windows-msvc-sysroot/windows-msvc-sysroot/lib/$a-unknown-windows-msvc/kernel32.lib"
done
mkdir -p "$BAKED/windows-msvc-sysroot/windows-msvc-sysroot/include"
touch "$BAKED/windows-msvc-sysroot/windows-msvc-sysroot/include/windows.h" "$BAKED/windows-msvc-sysroot/windows-msvc-sysroot/include/Windows.h"
printf '%s\n' "$PINNED_URL" >"$BAKED/windows-msvc-sysroot/DONE"
printf '%s\n' "$PINNED_SHA" >"$BAKED/windows-msvc-sysroot/VERIFIED_SHA256"

# Explicit XWIN_CACHE_DIR must still override the baked SDK and enforce the licence gate.
env XWIN_CACHE_DIR="$TMP/override" CROSS_BAKED_XWIN_DIR="$BAKED" CROSS_GATE_ONLY=1 NEKOTERM_ACCEPT_MS_SDK_LICENSE= \
  bash "$SCRIPT" aarch64-pc-windows-msvc >"$TMP/out" 2>&1; got=$?
if [ "$got" -ne 2 ]; then
  echo "FAIL: explicit XWIN_CACHE_DIR overrides baked SDK and refuses empty cache (exit $got, wanted 2)"; sed 's/^/    /' "$TMP/out"; fail=1
else
  echo "ok:   explicit XWIN_CACHE_DIR overrides baked SDK and enforces licence gate"
fi

# Explicitly empty XWIN_CACHE_DIR must also not auto-select the baked SDK.
mkdir -p "$TMP/empty-xdg"
env XWIN_CACHE_DIR="" XDG_CACHE_HOME="$TMP/empty-xdg" CROSS_BAKED_XWIN_DIR="$BAKED" CROSS_GATE_ONLY=1 NEKOTERM_ACCEPT_MS_SDK_LICENSE= \
  bash "$SCRIPT" aarch64-pc-windows-msvc >"$TMP/out" 2>&1; got=$?
if [ "$got" -ne 2 ]; then
  echo "FAIL: explicitly empty XWIN_CACHE_DIR does not fall back to baked SDK (exit $got, wanted 2)"; sed 's/^/    /' "$TMP/out"; fail=1
else
  echo "ok:   explicitly empty XWIN_CACHE_DIR does not fall back to baked SDK"
fi

# Stub all tools ahead of PATH so we exercise the verification path without running real cargo-xwin.
STUB_BIN="$TMP/stub-bin"; mkdir -p "$STUB_BIN"
for t in cargo-xwin clang lld-link llvm-lib rustup; do
  printf '#!/bin/sh\nexit 0\n' >"$STUB_BIN/$t"; chmod +x "$STUB_BIN/$t"
done
cat >"$STUB_BIN/cargo" <<'EOF'
#!/bin/sh
printf '%s\n' "${XWIN_CACHE_DIR:-}" >"${STUB_XWIN_ENV_OUT:?}"
exit 0
EOF
chmod +x "$STUB_BIN/cargo"

env -u XWIN_CACHE_DIR CROSS_BAKED_XWIN_DIR="$BAKED" NEKOTERM_ACCEPT_MS_SDK_LICENSE= \
  STUB_XWIN_ENV_OUT="$TMP/cargo-xwin-env" PATH="$STUB_BIN:$PATH" \
  bash "$SCRIPT" aarch64-pc-windows-msvc >"$TMP/out" 2>&1; got=$?
if [ "$got" -ne 0 ] || ! grep -qF "cross-windows: using pre-verified baked Windows sysroot ($PINNED_SHA)" "$TMP/out" \
   || [ "$(cat "$TMP/cargo-xwin-env" 2>/dev/null)" != "$BAKED" ]; then
  echo "FAIL: baked sysroot fast-path + XWIN_CACHE_DIR export (exit $got)"; sed 's/^/    /' "$TMP/out"; fail=1
else
  echo "ok:   baked sysroot fast-path succeeds without hashing and exports XWIN_CACHE_DIR"
fi

# Mismatched VERIFIED_SHA256 must fail closed (falls through to verify-xwin-sysroot.sh).
printf '0000000000000000000000000000000000000000000000000000000000000000\n' >"$BAKED/windows-msvc-sysroot/VERIFIED_SHA256"
env -u XWIN_CACHE_DIR CROSS_BAKED_XWIN_DIR="$BAKED" NEKOTERM_ACCEPT_MS_SDK_LICENSE= \
  STUB_XWIN_ENV_OUT="$TMP/cargo-xwin-env" PATH="$STUB_BIN:$PATH" \
  bash "$SCRIPT" aarch64-pc-windows-msvc >"$TMP/out" 2>&1; got=$?
if [ "$got" -ne 2 ]; then
  echo "FAIL: mismatched VERIFIED_SHA256 fails closed (exit $got, wanted 2)"; sed 's/^/    /' "$TMP/out"; fail=1
else
  echo "ok:   mismatched VERIFIED_SHA256 fails closed"
fi

# Absent VERIFIED_SHA256 must fail closed.
rm -f "$BAKED/windows-msvc-sysroot/VERIFIED_SHA256"
env -u XWIN_CACHE_DIR CROSS_BAKED_XWIN_DIR="$BAKED" NEKOTERM_ACCEPT_MS_SDK_LICENSE= \
  STUB_XWIN_ENV_OUT="$TMP/cargo-xwin-env" PATH="$STUB_BIN:$PATH" \
  bash "$SCRIPT" aarch64-pc-windows-msvc >"$TMP/out" 2>&1; got=$?
if [ "$got" -ne 2 ]; then
  echo "FAIL: absent VERIFIED_SHA256 fails closed (exit $got, wanted 2)"; sed 's/^/    /' "$TMP/out"; fail=1
else
  echo "ok:   absent VERIFIED_SHA256 fails closed"
fi

# CROSS_VERIFY_SYSROOT=force must bypass the fast-path even when VERIFIED_SHA256 matches.
printf '%s\n' "$PINNED_SHA" >"$BAKED/windows-msvc-sysroot/VERIFIED_SHA256"
env -u XWIN_CACHE_DIR CROSS_BAKED_XWIN_DIR="$BAKED" CROSS_VERIFY_SYSROOT=force NEKOTERM_ACCEPT_MS_SDK_LICENSE= \
  STUB_XWIN_ENV_OUT="$TMP/cargo-xwin-env" PATH="$STUB_BIN:$PATH" \
  bash "$SCRIPT" aarch64-pc-windows-msvc >"$TMP/out" 2>&1; got=$?
if [ "$got" -ne 2 ]; then
  echo "FAIL: CROSS_VERIFY_SYSROOT=force bypasses fast-path (exit $got, wanted 2)"; sed 's/^/    /' "$TMP/out"; fail=1
else
  echo "ok:   CROSS_VERIFY_SYSROOT=force bypasses fast-path"
fi

# Target selection via CROSS_TARGETS and --target, plus rejecting unknown targets.
TSEL="$TMP/tsel"
mkdir -p "$TSEL/windows-msvc-sysroot/windows-msvc-sysroot/lib/aarch64-unknown-windows-msvc"
touch "$TSEL/windows-msvc-sysroot/windows-msvc-sysroot/lib/aarch64-unknown-windows-msvc/kernel32.lib" \
  "$TSEL/windows-msvc-sysroot/DONE"

env XWIN_CACHE_DIR="$TSEL" CROSS_GATE_ONLY=1 NEKOTERM_ACCEPT_MS_SDK_LICENSE= CROSS_TARGETS="aarch64-pc-windows-msvc" \
  bash "$SCRIPT" >"$TMP/out" 2>&1; got=$?
if [ "$got" -ne 0 ]; then
  echo "FAIL: CROSS_TARGETS single cached target passes (exit $got, wanted 0)"; sed 's/^/    /' "$TMP/out"; fail=1
else
  echo "ok:   CROSS_TARGETS single cached target passes"
fi

env XWIN_CACHE_DIR="$TSEL" CROSS_GATE_ONLY=1 NEKOTERM_ACCEPT_MS_SDK_LICENSE= CROSS_TARGETS="x86_64-pc-windows-msvc" \
  bash "$SCRIPT" >"$TMP/out" 2>&1; got=$?
if [ "$got" -ne 2 ]; then
  echo "FAIL: CROSS_TARGETS missing arch refuses (exit $got, wanted 2)"; sed 's/^/    /' "$TMP/out"; fail=1
else
  echo "ok:   CROSS_TARGETS missing arch refuses"
fi

env XWIN_CACHE_DIR="$TSEL" CROSS_GATE_ONLY=1 NEKOTERM_ACCEPT_MS_SDK_LICENSE= CROSS_TARGETS="aarch64-pc-windows-msvc x86_64-pc-windows-msvc" \
  bash "$SCRIPT" >"$TMP/out" 2>&1; got=$?
if [ "$got" -ne 2 ]; then
  echo "FAIL: CROSS_TARGETS multi-target refuses uncached arch (exit $got, wanted 2)"; sed 's/^/    /' "$TMP/out"; fail=1
else
  echo "ok:   CROSS_TARGETS multi-target refuses uncached arch"
fi

env XWIN_CACHE_DIR="$TSEL" CROSS_GATE_ONLY=1 NEKOTERM_ACCEPT_MS_SDK_LICENSE= \
  bash "$SCRIPT" --target aarch64-pc-windows-msvc >"$TMP/out" 2>&1; got=$?
if [ "$got" -ne 0 ]; then
  echo "FAIL: --target single cached target passes (exit $got, wanted 0)"; sed 's/^/    /' "$TMP/out"; fail=1
else
  echo "ok:   --target single cached target passes"
fi

env XWIN_CACHE_DIR="$TSEL" CROSS_GATE_ONLY=1 NEKOTERM_ACCEPT_MS_SDK_LICENSE= \
  bash "$SCRIPT" --target=x86_64-pc-windows-msvc >"$TMP/out" 2>&1; got=$?
if [ "$got" -ne 2 ]; then
  echo "FAIL: --target= uncached arch refuses (exit $got, wanted 2)"; sed 's/^/    /' "$TMP/out"; fail=1
else
  echo "ok:   --target= uncached arch refuses"
fi

# Positional/--target overrides CROSS_TARGETS, and unknown targets are rejected even with license opt-in.
env XWIN_CACHE_DIR="$TSEL" CROSS_GATE_ONLY=1 NEKOTERM_ACCEPT_MS_SDK_LICENSE=1 CROSS_TARGETS="bogus-target" \
  bash "$SCRIPT" --target aarch64-pc-windows-msvc >"$TMP/out" 2>&1; got=$?
if [ "$got" -ne 0 ]; then
  echo "FAIL: --target overrides CROSS_TARGETS (exit $got, wanted 0)"; sed 's/^/    /' "$TMP/out"; fail=1
else
  echo "ok:   --target overrides CROSS_TARGETS"
fi

for bad_label_args in \
  "positional unknown target|bogus-pc-windows-msvc" \
  "--target unknown target|--target bogus-pc-windows-msvc" \
  "--target= empty|--target=" \
  "--target missing value|--target"
do
  label=${bad_label_args%%|*}
  args_str=${bad_label_args#*|}
  # shellcheck disable=SC2086
  env XWIN_CACHE_DIR="$TSEL" CROSS_GATE_ONLY=1 NEKOTERM_ACCEPT_MS_SDK_LICENSE=1 \
    bash "$SCRIPT" $args_str >"$TMP/out" 2>&1; got=$?
  if [ "$got" -ne 2 ]; then
    echo "FAIL: $label should exit 2 (got $got)"; sed 's/^/    /' "$TMP/out"; fail=1
  else
    echo "ok:   rejects $label"
  fi
done

env XWIN_CACHE_DIR="$TSEL" CROSS_GATE_ONLY=1 NEKOTERM_ACCEPT_MS_SDK_LICENSE=1 CROSS_TARGETS="aarch64-pc-windows-msvc bogus-target" \
  bash "$SCRIPT" >"$TMP/out" 2>&1; got=$?
if [ "$got" -ne 2 ]; then
  echo "FAIL: CROSS_TARGETS with unknown target should exit 2 (got $got)"; sed 's/^/    /' "$TMP/out"; fail=1
else
  echo "ok:   rejects CROSS_TARGETS with unknown target"
fi

[ "$fail" -eq 0 ] && echo "test-cross-gate: OK"
exit "$fail"
