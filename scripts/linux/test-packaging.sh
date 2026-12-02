#!/usr/bin/env bash
# End-to-end self-test for the Linux packaging scripts (check-bin-version.sh,
# package.sh --verify-tar) using tiny synthetic ELF binaries so it runs in seconds
# without compiling gpui.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
HOST_ARCH=$(uname -m)
case "$HOST_ARCH" in
  x86_64)  ARCH="x64";   WRONG_ARCH="arm64" ;;
  aarch64) ARCH="arm64"; WRONG_ARCH="x64" ;;
  *)       echo "unsupported Linux arch: $HOST_ARCH" >&2; exit 1 ;;
esac

WORK=$(mktemp -d "${TMPDIR:-/tmp}/nekoterm-linux-test.XXXXXX")
trap 'rm -rf "$WORK"' EXIT

VER="0.1.0-rc.6"

# 1. Build a valid synthetic ELF stub for host arch.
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
"$ROOT/scripts/linux/check-bin-version.sh" --bin "$WORK/nekoterm-good" --arch "$ARCH" --version "$VER"

echo "==> check-bin-version.sh rejects NEKOTERM_UPDATE_TEST_* static string"
if "$ROOT/scripts/linux/check-bin-version.sh" --bin "$WORK/nekoterm-hooks" --arch "$ARCH" --version "$VER" 2>/dev/null; then
  echo "FAIL: hooks binary should have been refused" >&2; exit 1
fi

echo "==> check-bin-version.sh rejects 'test hooks' dynamic output"
if "$ROOT/scripts/linux/check-bin-version.sh" --bin "$WORK/nekoterm-hooks-dyn" --arch "$ARCH" --version "$VER" --skip-static-scan 2>/dev/null; then
  echo "FAIL: dynamic hooks binary should have been refused" >&2; exit 1
fi

echo "==> check-bin-version.sh rejects version mismatch"
if "$ROOT/scripts/linux/check-bin-version.sh" --bin "$WORK/nekoterm-wrongver" --arch "$ARCH" --version "$VER" 2>/dev/null; then
  echo "FAIL: wrong-version binary should have been refused" >&2; exit 1
fi

echo "==> check-bin-version.sh rejects arch mismatch"
if "$ROOT/scripts/linux/check-bin-version.sh" --bin "$WORK/nekoterm-good" --arch "$WRONG_ARCH" --version "$VER" 2>/dev/null; then
  echo "FAIL: wrong-arch binary should have been refused" >&2; exit 1
fi

echo "==> package.sh rejects missing flag value with exit 2"
RC=0
"$ROOT/scripts/linux/package.sh" --arch 2>/dev/null || RC=$?
if [ "$RC" -ne 2 ]; then
  echo "FAIL: package.sh --arch without value should exit 2 (got $RC)" >&2; exit 1
fi

echo "==> package.sh creates tarball and verifies contents"
printf 'synthetic third-party notice\n' >"$WORK/THIRD-PARTY-RUST.txt"
"$ROOT/scripts/linux/package.sh" \
  --arch "$ARCH" \
  --bin "$WORK/nekoterm-good" \
  --version "$VER" \
  --notices "$WORK/THIRD-PARTY-RUST.txt" \
  --out-dir "$WORK/dist" \
  --verify-tar

TAR="$WORK/dist/NekoTerm-${VER}-linux-${ARCH}.tar.gz"
[ -s "$TAR" ] || { echo "FAIL: tarball not created: $TAR" >&2; exit 1; }
[ -s "${TAR}.sha256" ] || { echo "FAIL: .sha256 not created" >&2; exit 1; }
(cd "$WORK/dist" && sha256sum -c "NekoTerm-${VER}-linux-${ARCH}.tar.gz.sha256")

# Verify expected archive paths.
LIST=$(tar -tzf "$TAR")
for want in \
  "nekoterm-${VER}-linux-${ARCH}/nekoterm" \
  "nekoterm-${VER}-linux-${ARCH}/install-manifest.txt" \
  "nekoterm-${VER}-linux-${ARCH}/README.txt" \
  "nekoterm-${VER}-linux-${ARCH}/assets/nekoterm-url-handler.desktop" \
  "nekoterm-${VER}-linux-${ARCH}/assets/shell-integration/nekoterm.bash" \
  "nekoterm-${VER}-linux-${ARCH}/licenses/NekoTerm-LICENSE.txt" \
  "nekoterm-${VER}-linux-${ARCH}/licenses/THIRD-PARTY-RUST.txt"
do
  printf '%s\n' "$LIST" | grep -qxF "$want" || { echo "FAIL: missing '$want' in tarball" >&2; exit 1; }
done

echo "OK: all Linux packaging self-tests passed"
