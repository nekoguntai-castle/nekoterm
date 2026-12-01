#!/usr/bin/env bash
# End-to-end self-test for the macOS packaging scripts (make-icon.sh,
# check-bin-version.sh, package.sh --verify-dmg) using tiny synthetic Mach-O
# binaries so it runs in seconds without compiling gpui.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
HOST_ARCH=$(uname -m)
case "$HOST_ARCH" in
  arm64)  ARCH="arm64"; WRONG_ARCH="x64" ;;
  x86_64) ARCH="x64";   WRONG_ARCH="arm64" ;;
  *)      echo "unsupported macOS arch: $HOST_ARCH" >&2; exit 1 ;;
esac

WORK=$(mktemp -d "${TMPDIR:-/tmp}/nekoterm-macos-test.XXXXXX")
trap 'rm -rf "$WORK"' EXIT

VER="0.1.0-rc.4"

# 1. Build a valid synthetic Mach-O stub for host arch.
cat >"$WORK/good.c" <<EOF
#include <stdio.h>
#include <string.h>
int main(int argc, char **argv) {
    if (argc == 2 && strcmp(argv[1], "--version") == 0) {
        puts("nekoterm ${VER}");
        return 0;
    }
    return 0;
}
EOF
cc "$WORK/good.c" -o "$WORK/nekoterm-good"

# 2. Build a stub containing NEKOTERM_UPDATE_TEST_BASE (must be refused by static scan).
cat >"$WORK/hooks.c" <<EOF
#include <stdio.h>
const char *hook_env = "NEKOTERM_UPDATE_TEST_BASE";
int main(void) {
    puts("nekoterm ${VER}");
    return hook_env[0] == 0;
}
EOF
cc "$WORK/hooks.c" -o "$WORK/nekoterm-hooks"

# 3. Build a stub reporting "test hooks" in --version (must be refused by dynamic check).
cat >"$WORK/hooks-dyn.c" <<EOF
#include <stdio.h>
int main(void) {
    puts("nekoterm ${VER} (update test hooks ON)");
    return 0;
}
EOF
cc "$WORK/hooks-dyn.c" -o "$WORK/nekoterm-hooks-dyn"

# 4. Build a stub reporting the wrong version.
cat >"$WORK/wrongver.c" <<EOF
#include <stdio.h>
int main(void) {
    puts("nekoterm 9.9.9");
    return 0;
}
EOF
cc "$WORK/wrongver.c" -o "$WORK/nekoterm-wrongver"

echo "==> check-bin-version.sh positive"
"$ROOT/scripts/macos/check-bin-version.sh" --bin "$WORK/nekoterm-good" --arch "$ARCH" --version "$VER"

echo "==> check-bin-version.sh rejects NEKOTERM_UPDATE_TEST_* static string"
if "$ROOT/scripts/macos/check-bin-version.sh" --bin "$WORK/nekoterm-hooks" --arch "$ARCH" --version "$VER" 2>/dev/null; then
  echo "FAIL: hooks binary should have been refused" >&2; exit 1
fi

echo "==> check-bin-version.sh rejects 'test hooks' dynamic output"
if "$ROOT/scripts/macos/check-bin-version.sh" --bin "$WORK/nekoterm-hooks-dyn" --arch "$ARCH" --version "$VER" --skip-static-scan 2>/dev/null; then
  echo "FAIL: dynamic hooks binary should have been refused" >&2; exit 1
fi

echo "==> check-bin-version.sh rejects version mismatch"
if "$ROOT/scripts/macos/check-bin-version.sh" --bin "$WORK/nekoterm-wrongver" --arch "$ARCH" --version "$VER" 2>/dev/null; then
  echo "FAIL: wrong-version binary should have been refused" >&2; exit 1
fi

echo "==> check-bin-version.sh rejects arch mismatch"
if "$ROOT/scripts/macos/check-bin-version.sh" --bin "$WORK/nekoterm-good" --arch "$WRONG_ARCH" --version "$VER" 2>/dev/null; then
  echo "FAIL: wrong-arch binary should have been refused" >&2; exit 1
fi

echo "==> make-icon.sh generates valid .icns"
"$ROOT/scripts/macos/make-icon.sh" --out "$WORK/NekoTerm.icns"
[ -s "$WORK/NekoTerm.icns" ] || { echo "FAIL: NekoTerm.icns missing or empty" >&2; exit 1; }
# Verify ICNS magic bytes ("icns").
MAGIC=$(head -c 4 "$WORK/NekoTerm.icns")
[ "$MAGIC" = "icns" ] || { echo "FAIL: bad icns magic '$MAGIC'" >&2; exit 1; }

echo "==> package.sh builds, ad-hoc signs, creates DMG, and verifies mount contents"
printf 'synthetic third-party notice\n' >"$WORK/THIRD-PARTY-RUST.txt"
"$ROOT/scripts/macos/package.sh" \
  --arch "$ARCH" \
  --bin "$WORK/nekoterm-good" \
  --version "$VER" \
  --icon "$WORK/NekoTerm.icns" \
  --notices "$WORK/THIRD-PARTY-RUST.txt" \
  --out-dir "$WORK/dist" \
  --verify-dmg

DMG="$WORK/dist/NekoTerm-${VER}-macos-${ARCH}.dmg"
[ -s "$DMG" ] || { echo "FAIL: DMG not created: $DMG" >&2; exit 1; }
[ -s "${DMG}.sha256" ] || { echo "FAIL: .sha256 not created" >&2; exit 1; }
(cd "$WORK/dist" && shasum -a 256 -c "NekoTerm-${VER}-macos-${ARCH}.dmg.sha256")

echo "OK: all macOS packaging self-tests passed"
